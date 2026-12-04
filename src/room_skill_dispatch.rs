use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header::CACHE_CONTROL},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Postgres, Row, Transaction, postgres::PgRow};
use uuid::Uuid;

use crate::{
    agent_service::LEASE_TOKEN_HEADER,
    conversation_context::canonical_context_bytes,
    rooms::GatewayState,
    store::{
        AGENT_TASK_LEASE_DURATION, NewEvent, RoomEvent, StoreError, append_event_in_transaction,
        lock_room, room_event_from_row,
    },
};

const MAX_PACKET_BYTES: usize = 128 * 1024;

pub(crate) fn routes() -> Router<GatewayState> {
    Router::new()
        .route(
            "/internal/v2/room-skill-tasks/claim/{agent_id}",
            post(claim),
        )
        .route(
            "/internal/v2/room-skill-tasks/{task_id}/context",
            get(context),
        )
}

async fn claim(State(state): State<GatewayState>, Path(agent_id): Path<Uuid>) -> Response {
    match claim_task(&state, agent_id).await {
        Ok(Some(packet)) => packet_response(packet),
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn context(
    State(state): State<GatewayState>,
    Path(task_id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let Some(token) = headers
        .get(LEASE_TOKEN_HEADER)
        .and_then(|header| header.to_str().ok())
        .and_then(|token| Uuid::parse_str(token).ok())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match leased_packet(&state, task_id, token).await {
        Ok(Some(packet)) => packet_response(packet),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn packet_response(packet: Value) -> Response {
    ([(CACHE_CONTROL, "no-store")], Json(packet)).into_response()
}

async fn claim_task(state: &GatewayState, agent_id: Uuid) -> Result<Option<Value>, StoreError> {
    let admissions = state.room_skill_admissions().await;
    let mut tx = state.pool().begin().await?;
    // Serialize claims per agent. Room mutations take the room lock before a task row lock.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 2))")
        .bind(agent_id)
        .execute(&mut *tx)
        .await?;
    let candidate: Option<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT task_id, room_id FROM room_skill_tasks WHERE agent_id = $1
         AND (state = 'queued' OR (state = 'running' AND lease_expires_at <= clock_timestamp()))
         ORDER BY created_at, task_id LIMIT 1",
    )
    .bind(agent_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((task_id, room_id)) = candidate else {
        return Ok(None);
    };
    lock_room(&mut tx, room_id).await?;
    let Some(row) = sqlx::query(
        "SELECT requester_id, agent_id, skill_id, input, context_revision FROM room_skill_tasks
         WHERE task_id = $1
           AND (state = 'queued' OR (state = 'running' AND lease_expires_at <= clock_timestamp()))
         FOR UPDATE",
    )
    .bind(task_id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(None);
    };
    let task = Task::from_row(task_id, room_id, &row)?;
    let allowed = admissions.allows(room_id, agent_id, task.requester_id, &task.skill_id);
    let lease_token = Uuid::new_v4();
    let issued_at: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    let expires_at = issued_at + AGENT_TASK_LEASE_DURATION;
    let packet = if allowed {
        task.packet(&mut tx, expires_at).await?
    } else {
        None
    };
    if let Some(packet) = packet {
        sqlx::query(
            "UPDATE room_skill_tasks SET state = 'running', lease_token = $2,
             lease_expires_at = $3, updated_at = clock_timestamp() WHERE task_id = $1",
        )
        .bind(task_id)
        .bind(lease_token)
        .bind(expires_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(Some(json!({"packet": packet, "leaseToken": lease_token})));
    }
    let code = if allowed {
        "invalid_task_input"
    } else {
        "authorization_revoked"
    };
    let event = task.close_failed(&mut tx, code).await?;
    tx.commit().await?;
    state.publish(event);
    Ok(None)
}

async fn leased_packet(
    state: &GatewayState,
    task_id: Uuid,
    lease_token: Uuid,
) -> Result<Option<Value>, StoreError> {
    let admissions = state.room_skill_admissions().await;
    let mut tx = state.pool().begin().await?;
    let room_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT room_id FROM room_skill_tasks WHERE task_id = $1 AND state = 'running'
           AND lease_token = $2 AND lease_expires_at > clock_timestamp()",
    )
    .bind(task_id)
    .bind(lease_token)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(room_id) = room_id else {
        return Ok(None);
    };
    lock_room(&mut tx, room_id).await?;
    let Some(row) = sqlx::query(
        "SELECT requester_id, agent_id, skill_id, input, context_revision, lease_expires_at
         FROM room_skill_tasks WHERE task_id = $1 AND state = 'running'
           AND lease_token = $2 AND lease_expires_at > clock_timestamp() FOR UPDATE",
    )
    .bind(task_id)
    .bind(lease_token)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(None);
    };
    let task = Task::from_row(task_id, room_id, &row)?;
    if !admissions.allows(
        task.room_id,
        task.agent_id,
        task.requester_id,
        &task.skill_id,
    ) {
        let event = task.close_failed(&mut tx, "authorization_revoked").await?;
        tx.commit().await?;
        state.publish(event);
        return Ok(None);
    }
    let expires_at = row.try_get("lease_expires_at")?;
    let packet = task.packet(&mut tx, expires_at).await?;
    tx.commit().await?;
    Ok(packet.map(|packet| json!({"packet": packet, "leaseToken": lease_token})))
}

struct Task {
    task_id: Uuid,
    room_id: Uuid,
    requester_id: Uuid,
    agent_id: Uuid,
    skill_id: String,
    input: String,
    revision: i64,
}

impl Task {
    fn from_row(task_id: Uuid, room_id: Uuid, row: &PgRow) -> Result<Self, StoreError> {
        Ok(Self {
            task_id,
            room_id,
            requester_id: row.try_get("requester_id")?,
            agent_id: row.try_get("agent_id")?,
            skill_id: row.try_get("skill_id")?,
            input: String::from_utf8(row.try_get("input")?)
                .map_err(|_| StoreError::InvalidAgentTask)?,
            revision: row.try_get("context_revision")?,
        })
    }

    async fn packet(
        &self,
        connection: &mut PgConnection,
        expires_at: DateTime<Utc>,
    ) -> Result<Option<Value>, StoreError> {
        let events = match self.skill_id.as_str() {
            "publish-brief" => Vec::new(),
            "request-summary" | "summarize-context" => {
                let Some(brief) = self.selected_brief(connection).await? else {
                    return Ok(None);
                };
                vec![brief.to_wire_value()]
            }
            _ => return Ok(None),
        };
        let mut packet = json!({
            "taskId": self.task_id, "roomId": self.room_id, "requesterId": self.requester_id,
            "agentId": self.agent_id, "skillId": self.skill_id, "input": self.input,
            "contextRevision": self.revision, "issuedAt": expires_at - AGENT_TASK_LEASE_DURATION,
            "expiresAt": expires_at, "events": events,
        });
        let Ok(bytes) = canonical_context_bytes(&packet) else {
            return Ok(None);
        };
        if bytes.len() > MAX_PACKET_BYTES {
            return Ok(None);
        }
        packet["canonicalSha256"] = json!(format!("{:x}", Sha256::digest(bytes)));
        Ok(Some(packet))
    }

    async fn selected_brief(
        &self,
        connection: &mut PgConnection,
    ) -> Result<Option<RoomEvent>, StoreError> {
        let Ok(source_id) = Uuid::parse_str(&self.input) else {
            return Ok(None);
        };
        if source_id.to_string() != self.input {
            return Ok(None);
        }
        sqlx::query(
            "SELECT event_id, room_id, sequence, request_id, event_type,
                    actor_id, actor_role, actor_display_name, payload, occurred_at
             FROM room_events WHERE event_id = $1 AND room_id = $2 AND sequence <= $3
               AND event_type = 'agent.skill.succeeded' AND actor_role = 'agent'
               AND payload->>'skillId' = 'publish-brief' AND payload->>'agentId' = actor_id::text
               AND (payload->>'delivery' IS NULL OR payload->>'delivery' = 'room')
               AND (payload->'audienceIds' IS NULL OR payload->'audienceIds' = '[]'::jsonb)",
        )
        .bind(source_id)
        .bind(self.room_id)
        .bind(self.revision)
        .fetch_optional(connection)
        .await?
        .map(room_event_from_row)
        .transpose()
    }

    async fn close_failed(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        code: &str,
    ) -> Result<RoomEvent, StoreError> {
        let event = append_event_in_transaction(
            tx,
            NewEvent {
                room_id: self.room_id,
                request_id: Uuid::new_v4(),
                event_type: "agent.skill.failed".to_owned(),
                actor_id: self.agent_id,
                actor_role: "agent".to_owned(),
                actor_display_name: None,
                payload: json!({
                    "taskId": self.task_id, "agentId": self.agent_id,
                    "skillId": self.skill_id, "code": code,
                }),
                occurred_at: Utc::now(),
            },
        )
        .await?;
        sqlx::query(
            "UPDATE room_skill_tasks SET state = 'failed', lease_token = NULL,
             lease_expires_at = NULL, updated_at = clock_timestamp() WHERE task_id = $1",
        )
        .bind(self.task_id)
        .execute(&mut **tx)
        .await?;
        Ok(event)
    }
}
