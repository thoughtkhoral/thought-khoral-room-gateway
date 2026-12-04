use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State},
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
    room_skills::SkillAdmissions,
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
        .route(
            "/internal/v2/room-skill-tasks/{task_id}/complete",
            post(crate::room_skill_completion::complete)
                .layer(DefaultBodyLimit::max(MAX_PACKET_BYTES)),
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
    let Some(token) = lease_token(&headers) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match leased_packet(&state, task_id, token).await {
        Ok(Some(packet)) => packet_response(packet),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

pub(super) fn lease_token(headers: &HeaderMap) -> Option<Uuid> {
    headers.get(LEASE_TOKEN_HEADER)?.to_str().ok()?.parse().ok()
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
        "SELECT * FROM room_skill_tasks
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
    let allowed = task.is_admitted(&mut tx, &admissions).await?;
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
    let Some(lease) = lock_leased_task(&mut tx, task_id, lease_token, false).await? else {
        return Ok(None);
    };
    if !lease.task.is_admitted(&mut tx, &admissions).await? {
        let event = lease
            .task
            .close_failed(&mut tx, "authorization_revoked")
            .await?;
        tx.commit().await?;
        state.publish(event);
        return Ok(None);
    }
    let packet = lease.task.packet(&mut tx, lease.expires_at).await?;
    tx.commit().await?;
    Ok(packet.map(|packet| json!({"packet": packet, "leaseToken": lease_token})))
}

pub(super) struct LeasedTask {
    pub task: Task,
    pub expires_at: DateTime<Utc>,
    pub terminal: bool,
}

// Take the room lock before the task row so completion and dispatch share one lock order.
pub(super) async fn lock_leased_task(
    tx: &mut Transaction<'_, Postgres>,
    task_id: Uuid,
    lease_token: Uuid,
    include_terminal: bool,
) -> Result<Option<LeasedTask>, StoreError> {
    let room_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT room_id FROM room_skill_tasks WHERE task_id = $1 AND lease_token = $2",
    )
    .bind(task_id)
    .bind(lease_token)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(room_id) = room_id else {
        return Ok(None);
    };
    lock_room(tx, room_id).await?;
    let Some(row) = sqlx::query(
        "SELECT * FROM room_skill_tasks WHERE task_id = $1 AND lease_token = $2
           AND ((state = 'running' AND lease_expires_at > clock_timestamp())
                OR ($3 AND state IN ('succeeded', 'failed')))
         FOR UPDATE",
    )
    .bind(task_id)
    .bind(lease_token)
    .bind(include_terminal)
    .fetch_optional(&mut **tx)
    .await?
    else {
        return Ok(None);
    };
    Ok(Some(LeasedTask {
        task: Task::from_row(task_id, room_id, &row)?,
        expires_at: row.try_get("lease_expires_at")?,
        terminal: row.try_get::<&str, _>("state")? != "running",
    }))
}

#[derive(Clone, Copy)]
struct TaskLink {
    parent_id: Uuid,
    request_id: Uuid,
    source_id: Uuid,
}

impl TaskLink {
    fn add_to(self, value: &mut Value) {
        value["parentTaskId"] = json!(self.parent_id);
        value["delegationRequestId"] = json!(self.request_id);
        value["sourceEventId"] = json!(self.source_id);
    }
}

pub(super) struct Task {
    pub task_id: Uuid,
    pub room_id: Uuid,
    pub requester_id: Uuid,
    pub agent_id: Uuid,
    pub skill_id: String,
    input: String,
    pub revision: i64,
    link: Option<TaskLink>,
}

impl Task {
    fn from_row(task_id: Uuid, room_id: Uuid, row: &PgRow) -> Result<Self, StoreError> {
        let link = match row.try_get::<Option<Uuid>, _>("parent_task_id")? {
            Some(parent_id) => Some(TaskLink {
                parent_id,
                request_id: row.try_get("delegation_request_id")?,
                source_id: row.try_get("source_event_id")?,
            }),
            None => None,
        };
        Ok(Self {
            task_id,
            room_id,
            requester_id: row.try_get("requester_id")?,
            agent_id: row.try_get("agent_id")?,
            skill_id: row.try_get("skill_id")?,
            input: String::from_utf8(row.try_get("input")?)
                .map_err(|_| StoreError::InvalidAgentTask)?,
            revision: row.try_get("context_revision")?,
            link,
        })
    }

    pub(super) fn is_root(&self) -> bool {
        self.link.is_none()
    }

    pub(super) async fn is_admitted(
        &self,
        connection: &mut PgConnection,
        admissions: &SkillAdmissions,
    ) -> Result<bool, StoreError> {
        if !admissions.allows(
            self.room_id,
            self.agent_id,
            self.requester_id,
            &self.skill_id,
        ) {
            return Ok(false);
        }
        let Some(link) = self.link else {
            return Ok(true);
        };
        let source: Option<Uuid> = sqlx::query_scalar(
            "SELECT agent_id FROM room_skill_tasks WHERE task_id = $1 AND room_id = $2
               AND requester_id = $3 AND parent_task_id IS NULL
               AND skill_id = 'request-summary' AND state = 'succeeded'",
        )
        .bind(link.parent_id)
        .bind(self.room_id)
        .bind(self.requester_id)
        .fetch_optional(connection)
        .await?;
        Ok(source.is_some_and(|source| {
            self.skill_id == "summarize-context"
                && admissions.allows_delegation(
                    self.room_id,
                    self.requester_id,
                    source,
                    self.agent_id,
                )
        }))
    }

    pub(super) async fn packet(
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
        if let Some(link) = self.link {
            link.add_to(&mut packet);
        }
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
        if source_id.to_string() != self.input
            || self.link.is_some_and(|link| link.source_id != source_id)
        {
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

    pub(super) fn event_payload(&self) -> Value {
        let mut payload = json!({
            "taskId": self.task_id, "agentId": self.agent_id, "skillId": self.skill_id,
        });
        if let Some(link) = self.link {
            link.add_to(&mut payload);
        }
        payload
    }

    pub(super) async fn close_failed(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        code: &str,
    ) -> Result<RoomEvent, StoreError> {
        let mut payload = self.event_payload();
        payload["code"] = json!(code);
        let event = append_event_in_transaction(
            tx,
            NewEvent {
                room_id: self.room_id,
                request_id: Uuid::new_v4(),
                event_type: "agent.skill.failed".to_owned(),
                actor_id: self.agent_id,
                actor_role: "agent".to_owned(),
                actor_display_name: None,
                payload,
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
