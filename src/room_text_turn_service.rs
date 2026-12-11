// SPDX-License-Identifier: Apache-2.0
use axum::{
    Extension, Json, Router,
    body::to_bytes,
    extract::{Path, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    Actor, ActorRole, GatewayState,
    auth::WorkloadAuthenticationError,
    conversation_service::parse_strict_json,
    room_text_turn::{Error, PROFILE},
};

const WORKLOAD_AUDIENCE: &str = "thought-khoral-pi-room-broker";
const WORKLOAD_CLIENT: &str = "thought-khoral-pi-mediator";
const LEASE_HEADER: &str = "x-thought-khoral-lease-token";

pub(crate) fn routes(state: GatewayState) -> Router<GatewayState> {
    let browser = Router::new()
        .route("/turns", post(submit))
        .route("/rooms/{room}/admission", get(admission))
        .route("/rooms/{room}/tasks/{task}", get(task_view))
        .layer(middleware::from_fn_with_state(state.clone(), browser_auth));
    let worker = Router::new()
        .route("/claim", post(claim))
        .route("/tasks/{task}/authority", get(authority))
        .route("/tasks/{task}/result", post(result))
        .layer(middleware::from_fn_with_state(state, worker_auth));
    Router::new()
        .nest("/api/room-text-turns/v1", browser)
        .nest("/internal/room-text-turns/v1", worker)
}

fn header_value<'a>(request: &'a Request, key: &str) -> Option<&'a str> {
    let mut values = request.headers().get_all(key).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

fn problem(status: StatusCode, code: &'static str) -> Response {
    no_store((status, Json(json!({"profileVersion":PROFILE,"code":code}))).into_response())
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, code) = match self {
            Self::Forbidden => (StatusCode::FORBIDDEN, "forbidden"),
            Self::Invalid => (StatusCode::BAD_REQUEST, "invalid_request"),
            Self::Conflict => (StatusCode::CONFLICT, "binding_conflict"),
            Self::Busy => (StatusCode::CONFLICT, "busy"),
            Self::Expired => (StatusCode::GONE, "expired"),
            Self::NotFound => (StatusCode::NOT_FOUND, "unknown_task"),
            Self::ContextTooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "context_too_large"),
            _ => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
        };
        problem(status, code)
    }
}

async fn browser_auth(
    State(state): State<GatewayState>,
    mut request: Request,
    next: Next,
) -> Response {
    if request.headers().contains_key(header::ORIGIN)
        && !header_value(&request, "origin")
            .is_some_and(|origin| state.websocket_policy().allows_origin(origin))
    {
        return Error::Forbidden.into_response();
    }
    match state
        .auth()
        .authenticate_bearer(header_value(&request, "authorization"))
    {
        Some(actor) if actor.role == ActorRole::Human => {
            request.extensions_mut().insert(actor);
            no_store(next.run(request).await)
        }
        Some(_) => Error::Forbidden.into_response(),
        None => problem(StatusCode::UNAUTHORIZED, "authentication_required"),
    }
}

async fn worker_auth(State(state): State<GatewayState>, request: Request, next: Next) -> Response {
    if request.headers().contains_key(header::ORIGIN) {
        return Error::Forbidden.into_response();
    }
    match state.auth().authenticate_workload_bearer(
        header_value(&request, "authorization"),
        WORKLOAD_AUDIENCE,
        WORKLOAD_CLIENT,
    ) {
        Ok(()) => no_store(next.run(request).await),
        Err(WorkloadAuthenticationError::Unauthenticated) => {
            problem(StatusCode::UNAUTHORIZED, "authentication_required")
        }
        Err(WorkloadAuthenticationError::Forbidden) => Error::Forbidden.into_response(),
    }
}

fn canonical_uuid(value: &str) -> Result<Uuid, Error> {
    let id = value.parse::<Uuid>().map_err(|_| Error::Invalid)?;
    if id.to_string() == value {
        Ok(id)
    } else {
        Err(Error::Invalid)
    }
}

fn lease(request: &Request) -> Result<Uuid, Error> {
    header_value(request, LEASE_HEADER)
        .and_then(|value| canonical_uuid(value).ok())
        .ok_or(Error::Forbidden)
}

fn no_query(request: &Request) -> Result<(), Error> {
    if request.uri().query().is_none() {
        Ok(())
    } else {
        Err(Error::Invalid)
    }
}

async fn json_body(request: Request) -> Result<Value, Error> {
    no_query(&request)?;
    if header_value(&request, "content-type")
        .and_then(|value| value.split(';').next().map(str::trim))
        != Some("application/json")
    {
        return Err(Error::Invalid);
    }
    let bytes = to_bytes(request.into_body(), 131_072)
        .await
        .map_err(|_| Error::Invalid)?;
    parse_strict_json(&bytes).map_err(|_| Error::Invalid)
}

async fn submit(
    State(state): State<GatewayState>,
    Extension(actor): Extension<Actor>,
    request: Request,
) -> Result<impl IntoResponse, Error> {
    let input = json_body(request).await?;
    let reserved = state.text_turns().await.reserve(&actor, &input).await?;
    if let Some(prompt) = reserved.prompt {
        state.publish(prompt);
    }
    Ok((StatusCode::ACCEPTED, Json(reserved.accepted)))
}

async fn admission(
    State(state): State<GatewayState>,
    Extension(actor): Extension<Actor>,
    Path(room): Path<String>,
    request: Request,
) -> Result<Json<Value>, Error> {
    no_query(&request)?;
    Ok(Json(
        state
            .text_turns()
            .await
            .admission(&actor, canonical_uuid(&room)?)?,
    ))
}

async fn task_view(
    State(state): State<GatewayState>,
    Extension(actor): Extension<Actor>,
    Path((room, task)): Path<(String, String)>,
    request: Request,
) -> Result<Json<Value>, Error> {
    no_query(&request)?;
    let view = state
        .text_turns()
        .await
        .view(&actor, canonical_uuid(&room)?, canonical_uuid(&task)?)
        .await?;
    Ok(Json(view))
}

async fn claim(State(state): State<GatewayState>, request: Request) -> Result<Response, Error> {
    no_query(&request)?;
    if !to_bytes(request.into_body(), 0)
        .await
        .map_err(|_| Error::Invalid)?
        .is_empty()
    {
        return Err(Error::Invalid);
    }
    match state.text_turns().await.claim().await? {
        Some(claim) => {
            Ok(Json(json!({"leaseToken":claim.token,"input":claim.input})).into_response())
        }
        None => Ok(StatusCode::NO_CONTENT.into_response()),
    }
}

async fn authority(
    State(state): State<GatewayState>,
    Path(task): Path<String>,
    request: Request,
) -> Result<StatusCode, Error> {
    no_query(&request)?;
    state
        .text_turns()
        .await
        .authority(canonical_uuid(&task)?, lease(&request)?)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn result(
    State(state): State<GatewayState>,
    Path(task): Path<String>,
    request: Request,
) -> Result<Json<Value>, Error> {
    let task = canonical_uuid(&task)?;
    let token = lease(&request)?;
    let candidate = json_body(request).await?;
    let completion = state
        .text_turns()
        .await
        .complete(task, token, &candidate)
        .await?;
    if let Some(event) = completion.event {
        state.publish(event);
    }
    Ok(Json(
        json!({"taskId":task,"replyEventId":completion.reply_id}),
    ))
}
