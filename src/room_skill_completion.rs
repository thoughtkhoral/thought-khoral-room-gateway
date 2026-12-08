use std::{collections::HashSet, sync::LazyLock};

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::{
    room_skill_dispatch::{Task, lease_token, lock_leased_task},
    rooms::GatewayState,
    store::{NewEvent, RoomEvent, StoreError, append_event_in_transaction},
};

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Completion {
    update_id: Uuid,
    task_id: Uuid,
    room_id: Uuid,
    agent_id: Uuid,
    context_revision: i64,
    context_digest: String,
    outcome: Outcome,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum Outcome {
    Succeeded {
        text: String,
        citations: Vec<Uuid>,
        #[serde(default, deserialize_with = "deserialize_delegation")]
        delegation: Option<Delegation>,
    },
    Failed {
        code: FailureCode,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum FailureCode {
    InvalidTaskInput,
    ExecutionFailed,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Delegation {
    request_id: Uuid,
    target_agent_id: Uuid,
    skill_id: String,
    source_event_id: Uuid,
}

fn deserialize_delegation<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Delegation>, D::Error> {
    static VALIDATOR: LazyLock<jsonschema::Validator> = LazyLock::new(|| {
        let schema: Value = serde_json::from_str(include_str!(
            "../contracts/n2n.room.v2/schemas/agent-delegation-v1/delegation.schema.json"
        ))
        .expect("the pinned delegation schema must be JSON");
        jsonschema::draft202012::options()
            .should_validate_formats(true)
            .build(&schema)
            .expect("the pinned delegation schema must compile")
    });
    let value = Value::deserialize(deserializer)?;
    if !VALIDATOR.is_valid(&value) {
        return Err(serde::de::Error::custom(
            "invalid agent-delegation.v1 request",
        ));
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

impl Outcome {
    fn delegation(&self) -> Option<&Delegation> {
        match self {
            Self::Succeeded { delegation, .. } => delegation.as_ref(),
            Self::Failed { .. } => None,
        }
    }

    fn terminal_payload(
        &self,
        task: &Task,
        packet: &Value,
    ) -> Option<(&'static str, &'static str, Value)> {
        let mut payload = task.event_payload();
        match self {
            Self::Succeeded {
                text, citations, ..
            } => {
                let events = packet["events"].as_array()?;
                let cited: HashSet<_> = citations.iter().collect();
                if text.is_empty()
                    || text.chars().count() > 8_000
                    || text.contains('\0')
                    || citations.len() > 100
                    || citations.len() != cited.len()
                    || citations
                        .iter()
                        .any(|citation| !contains_source(events, *citation))
                {
                    return None;
                }
                payload["text"] = json!(text);
                payload["citations"] = json!(citations);
                Some(("succeeded", "agent.skill.succeeded", payload))
            }
            Self::Failed { code } => {
                payload["code"] = json!(code);
                Some(("failed", "agent.skill.failed", payload))
            }
        }
    }
}

fn contains_source(events: &[Value], source: Uuid) -> bool {
    let source = source.to_string();
    events.iter().any(|event| event["eventId"] == source)
}

fn digest_json(value: &impl Serialize) -> Result<Vec<u8>, CompletionError> {
    let bytes = serde_json::to_vec(value).map_err(|_| CompletionError::Invalid)?;
    Ok(Sha256::digest(bytes).to_vec())
}

pub(super) async fn complete(
    State(state): State<GatewayState>,
    Path(task_id): Path<Uuid>,
    headers: HeaderMap,
    Json(request): Json<Completion>,
) -> Response {
    let Some(token) = lease_token(&headers) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match record_completion(&state, task_id, token, request).await {
        Ok(receipt) => Json(receipt).into_response(),
        Err(error) => error.status().into_response(),
    }
}

enum CompletionError {
    Missing,
    Conflict,
    Invalid,
    Storage,
}

impl CompletionError {
    fn status(self) -> StatusCode {
        match self {
            Self::Missing => StatusCode::NOT_FOUND,
            Self::Conflict => StatusCode::CONFLICT,
            Self::Invalid => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl From<StoreError> for CompletionError {
    fn from(_: StoreError) -> Self {
        Self::Storage
    }
}

impl From<sqlx::Error> for CompletionError {
    fn from(_: sqlx::Error) -> Self {
        Self::Storage
    }
}

async fn record_completion(
    state: &GatewayState,
    task_id: Uuid,
    token: Uuid,
    request: Completion,
) -> Result<Value, CompletionError> {
    let admissions = state.room_skill_admissions().await;
    let mut tx = state.pool().begin().await?;
    let lease = lock_leased_task(&mut tx, task_id, token, true)
        .await?
        .ok_or(CompletionError::Missing)?;
    let task = lease.task;
    if request.task_id != task_id
        || request.room_id != task.room_id
        || request.agent_id != task.agent_id
        || request.context_revision != task.revision
    {
        return Err(CompletionError::Conflict);
    }
    if !task.is_admitted(&mut tx, &admissions).await? {
        if !lease.terminal {
            let event = task.close_failed(&mut tx, "authorization_revoked").await?;
            tx.commit().await?;
            state.publish(event);
        }
        return Err(CompletionError::Missing);
    }

    let fingerprint = digest_json(&request)?;
    let delegation_fingerprint = request.outcome.delegation().map(digest_json).transpose()?;
    if lease.terminal {
        let (update_id, context_digest, recorded, recorded_delegation, receipt): (
            Uuid,
            String,
            Vec<u8>,
            Option<Vec<u8>>,
            Value,
        ) = sqlx::query_as(
            "SELECT update_id, context_digest, fingerprint, delegation_fingerprint, receipt
             FROM room_skill_completions WHERE task_id = $1",
        )
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(CompletionError::Missing)?;
        let rebuilt_delegation = update_id != request.update_id
            && context_digest == request.context_digest
            && delegation_fingerprint.is_some()
            && recorded_delegation == delegation_fingerprint;
        if recorded != fingerprint && !rebuilt_delegation {
            return Err(CompletionError::Conflict);
        }
        if let Some(delegation) = request.outcome.delegation()
            && receipt["delegation"]["status"] == "accepted"
            && !admissions.allows_delegation(
                task.room_id,
                task.requester_id,
                task.agent_id,
                delegation.target_agent_id,
            )
        {
            return Err(CompletionError::Missing);
        }
        tx.commit().await?;
        return Ok(receipt);
    }
    let packet = task
        .packet(&mut tx, lease.expires_at)
        .await?
        .ok_or(CompletionError::Invalid)?;
    if packet["canonicalSha256"] != request.context_digest {
        return Err(CompletionError::Conflict);
    }
    let (terminal_state, kind, payload) = request
        .outcome
        .terminal_payload(&task, &packet)
        .ok_or(CompletionError::Invalid)?;
    let still_live: bool = sqlx::query_scalar("SELECT $1::timestamptz > clock_timestamp()")
        .bind(lease.expires_at)
        .fetch_one(&mut *tx)
        .await?;
    if !still_live {
        return Err(CompletionError::Missing);
    }
    let terminal = append_event_in_transaction(
        &mut tx,
        NewEvent {
            room_id: task.room_id,
            request_id: request.update_id,
            event_type: kind.to_owned(),
            actor_id: task.agent_id,
            actor_role: "agent".to_owned(),
            actor_display_name: None,
            payload,
            occurred_at: Utc::now(),
        },
    )
    .await?;
    let mut child_event = None;
    let delegation_receipt = if let Some(delegation) = request.outcome.delegation() {
        if task.is_root()
            && task.skill_id == "request-summary"
            && admissions.allows_delegation(
                task.room_id,
                task.requester_id,
                task.agent_id,
                delegation.target_agent_id,
            )
            && packet["events"]
                .as_array()
                .is_some_and(|events| contains_source(events, delegation.source_event_id))
        {
            let (child_id, event) = queue_child(&mut tx, &task, delegation).await?;
            child_event = Some(event);
            Some(json!({"status": "accepted", "taskId": child_id}))
        } else {
            Some(json!({"status": "denied", "code": "delegation_denied"}))
        }
    } else {
        None
    };
    let mut receipt = json!({"taskId": task.task_id, "eventId": terminal.event_id});
    if let Some(delegation_receipt) = delegation_receipt {
        receipt["delegation"] = delegation_receipt;
    }
    sqlx::query(
        "UPDATE room_skill_tasks SET state = $2, updated_at = clock_timestamp() WHERE task_id = $1",
    )
    .bind(task_id)
    .bind(terminal_state)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO room_skill_completions
         (task_id, update_id, context_digest, fingerprint, delegation_fingerprint, receipt)
         VALUES ($1,$2,$3,$4,$5,$6)",
    )
    .bind(task_id)
    .bind(request.update_id)
    .bind(&request.context_digest)
    .bind(fingerprint)
    .bind(delegation_fingerprint)
    .bind(&receipt)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    state.publish(terminal);
    if let Some(event) = child_event {
        state.publish(event);
    }
    Ok(receipt)
}

async fn queue_child(
    tx: &mut Transaction<'_, Postgres>,
    parent: &Task,
    delegation: &Delegation,
) -> Result<(Uuid, RoomEvent), StoreError> {
    let task_id = Uuid::new_v4();
    let request_id = Uuid::new_v4();
    let event = append_event_in_transaction(tx, NewEvent {
        room_id: parent.room_id,
        request_id,
        event_type: "agent.skill.requested".to_owned(),
        actor_id: parent.agent_id,
        actor_role: "agent".to_owned(),
        actor_display_name: None,
        payload: json!({
            "taskId": task_id, "agentId": delegation.target_agent_id, "skillId": delegation.skill_id,
            "parentTaskId": parent.task_id, "delegationRequestId": delegation.request_id,
            "sourceEventId": delegation.source_event_id,
        }),
        occurred_at: Utc::now(),
    }).await?;
    sqlx::query(
        "INSERT INTO room_skill_tasks (
            task_id, room_id, request_id, requested_event_id, requester_id, agent_id,
            skill_id, input, context_revision, parent_task_id, delegation_request_id,
            source_event_id, state
         ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,'queued')",
    )
    .bind(task_id)
    .bind(parent.room_id)
    .bind(request_id)
    .bind(event.event_id)
    .bind(parent.requester_id)
    .bind(delegation.target_agent_id)
    .bind(&delegation.skill_id)
    .bind(delegation.source_event_id.to_string().as_bytes())
    .bind(event.sequence)
    .bind(parent.task_id)
    .bind(delegation.request_id)
    .bind(delegation.source_event_id)
    .execute(&mut **tx)
    .await?;
    Ok((task_id, event))
}
