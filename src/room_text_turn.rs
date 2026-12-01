// SPDX-License-Identifier: Apache-2.0
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use chrono::{Duration, Utc};
use jsonschema::Resource;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

use crate::{
    Actor, ActorRole, NewEvent, RoomEvent,
    conversation_context::{canonical_context_bytes, freeze_context},
    conversation_protocol::ConversationError,
    conversation_store::ConversationPolicy,
    store::{StoreError, append_event_in_transaction, lock_room, prior_request, record_request},
};

pub const PROFILE: &str = "thought-khoral.room-text-turn.v1";
pub const PI_AGENT_ID: Uuid = Uuid::from_u128(0x74686f756768746b_686f72616c000005);
const MAX_BYTES: usize = 65_536;
const MAX_RECORDS: usize = 256;

static VALIDATORS: LazyLock<HashMap<&'static str, jsonschema::Validator>> = LazyLock::new(|| {
    let schema: Value = serde_json::from_str(include_str!(
        "../contracts/room-text-turn-v1/profile.schema.json"
    ))
    .expect("pinned room text-turn schema");
    let id = schema["$id"].as_str().expect("schema ID");
    ["submit", "accepted", "input", "result"]
        .into_iter()
        .map(|name| {
            let reference = json!({"$ref": format!("{id}#/$defs/{name}")});
            let validator = jsonschema::draft202012::options()
                .should_validate_formats(true)
                .with_resources(std::iter::once((
                    id.to_owned(),
                    Resource::from_contents(schema.clone()),
                )))
                .build(&reference)
                .expect("pinned room text-turn validator");
            (name, validator)
        })
        .collect()
});

#[derive(Debug)]
pub enum Error {
    Forbidden,
    Invalid,
    Conflict,
    Busy,
    Expired,
    ContextTooLarge,
    NotFound,
    Context(ConversationError),
    Store(StoreError),
    Database(sqlx::Error),
}

impl From<StoreError> for Error {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

/// Admission for the dedicated fixture room and exact authenticated human IDs.
#[derive(Clone, Debug)]
pub struct Admission {
    room: Uuid,
    humans: HashSet<Uuid>,
}

impl Admission {
    pub fn new(room: Uuid, humans: impl IntoIterator<Item = Uuid>) -> Self {
        Self {
            room,
            humans: humans.into_iter().collect(),
        }
    }

    pub(crate) fn parse(input: &str) -> Option<Self> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Config {
            room_id: Uuid,
            human_ids: Vec<Uuid>,
        }
        let config: Config = serde_json::from_str(input).ok()?;
        let count = config.human_ids.len();
        let admission = Self::new(config.room_id, config.human_ids);
        if count == 0
            || count > 32
            || admission.humans.len() != count
            || admission.room.is_nil()
            || admission.humans.contains(&Uuid::nil())
        {
            return None;
        }
        Some(admission)
    }
}

pub struct Reservation {
    pub accepted: Value,
    pub prompt: Option<RoomEvent>,
}

pub struct Claim {
    pub token: Uuid,
    pub input: Value,
}

pub struct Completion {
    pub reply_id: Option<Uuid>,
    pub event: Option<RoomEvent>,
}

pub struct TextTurnStore {
    pool: PgPool,
    admission: Option<Admission>,
}

impl TextTurnStore {
    pub fn new(pool: PgPool, admission: Option<Admission>) -> Self {
        Self { pool, admission }
    }

    fn check_admission(&self, room: Uuid, human: Uuid) -> Result<(), Error> {
        match &self.admission {
            Some(admission) if admission.room == room && admission.humans.contains(&human) => {
                Ok(())
            }
            _ => Err(Error::Forbidden),
        }
    }

    pub async fn reserve(&self, actor: &Actor, request: &Value) -> Result<Reservation, Error> {
        validate("submit", request)?;
        let room = id(request, "roomId")?;
        let request_id = id(request, "requestId")?;
        self.check_admission(room, actor.id)?;
        if actor.role != ActorRole::Human {
            return Err(Error::Forbidden);
        }

        let mut tx = self.pool.begin().await?;
        lock_room(&mut tx, room).await?;
        let now = Utc::now();
        let authority = chrono::DateTime::from_timestamp(actor.expires_at, 0)
            .filter(|expiry| *expiry > now)
            .ok_or(Error::Forbidden)?;
        let expires = authority.min(now + Duration::seconds(120));
        let fingerprint = json!({"profile":PROFILE,"requesterId":actor.id,"request":request});
        if let Some((prior, _)) = prior_request(&mut tx, room, request_id).await? {
            if prior != fingerprint {
                return Err(Error::Conflict);
            }
            let row = sqlx::query("SELECT task_id, trigger_event_id FROM room_text_turns WHERE room_id=$1 AND request_id=$2")
                .bind(room).bind(request_id).fetch_optional(&mut *tx).await?.ok_or(Error::Conflict)?;
            return Ok(Reservation {
                accepted: accepted(room, row.get("task_id"), row.get("trigger_event_id")),
                prompt: None,
            });
        }

        expire(&mut tx, room, now).await?;
        let busy: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM room_text_turns WHERE room_id=$1 AND state IN ('reserved','running'))")
            .bind(room).fetch_one(&mut *tx).await?;
        if busy {
            return Err(Error::Busy);
        }

        let prompt = append_event_in_transaction(
            &mut tx,
            NewEvent {
                room_id: room,
                request_id,
                event_type: "message.created".into(),
                actor_id: actor.id,
                actor_role: "human".into(),
                actor_display_name: Some(actor.display_name.clone()),
                payload: public_message(&request["text"]),
                occurred_at: now,
            },
        )
        .await?;
        let task = Uuid::new_v4();
        let policy = ConversationPolicy {
            max_records: MAX_RECORDS,
            max_context_bytes: MAX_BYTES,
            ..ConversationPolicy::default()
        };
        // A baseline has no native bindings. The nil conversation has no prior receipts.
        let context = freeze_context(&mut tx, room, Uuid::nil(), 0, 0, prompt.sequence, &policy)
            .await
            .map_err(|error| match error {
                ConversationError::ContextTooLarge => Error::ContextTooLarge,
                error => Error::Context(error),
            })?;
        let mut input = json!({
            "profileVersion":PROFILE,"roomId":room,"agentId":PI_AGENT_ID,"taskId":task,
            "triggerEventId":prompt.event_id,"requesterId":actor.id,"expiresAt":expires,
            "revision":prompt.sequence,"entries":context["entries"],"decisions":context["activeDecisions"],
        });
        let bytes = canonical_context_bytes(&input).map_err(|_| Error::Invalid)?;
        input["contextDigest"] = json!(format!("{:x}", Sha256::digest(bytes)));
        if serde_json::to_vec(&input)
            .map_err(|_| Error::Invalid)?
            .len()
            > MAX_BYTES
        {
            return Err(Error::ContextTooLarge);
        }
        validate("input", &input)?;
        let response = accepted(room, task, prompt.event_id);
        validate("accepted", &response)?;

        record_request(
            &mut tx,
            room,
            request_id,
            fingerprint,
            std::slice::from_ref(&prompt),
        )
        .await?;
        sqlx::query("INSERT INTO room_text_turns (task_id,room_id,request_id,requester_id,trigger_event_id,expires_at,frozen_input,state) VALUES ($1,$2,$3,$4,$5,$6,$7,'reserved')")
            .bind(task).bind(room).bind(request_id).bind(actor.id).bind(prompt.event_id)
            .bind(expires).bind(input).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(Reservation {
            accepted: response,
            prompt: Some(prompt),
        })
    }

    /// This internal store is called only after workload authentication by a service adapter.
    pub async fn claim(&self) -> Result<Option<Claim>, Error> {
        let admission = self.admission.as_ref().ok_or(Error::Forbidden)?;
        let room = admission.room;
        let mut tx = self.pool.begin().await?;
        lock_room(&mut tx, room).await?;
        expire(&mut tx, room, Utc::now()).await?;
        let humans: Vec<_> = admission.humans.iter().copied().collect();
        let token = Uuid::new_v4();
        let input: Option<Value> = sqlx::query_scalar(
            "UPDATE room_text_turns SET state='running', lease_token=$2
             WHERE room_id=$1 AND state='reserved' AND requester_id=ANY($3)
             RETURNING frozen_input",
        )
        .bind(room)
        .bind(token)
        .bind(humans)
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(input.map(|input| Claim { token, input }))
    }

    pub fn admission(&self, actor: &Actor, room: Uuid) -> Result<Value, Error> {
        self.check_admission(room, actor.id)?;
        if actor.role != ActorRole::Human || actor.expires_at <= Utc::now().timestamp() {
            return Err(Error::Forbidden);
        }
        Ok(
            json!({"profileVersion":PROFILE,"roomId":room,"agentId":PI_AGENT_ID,"displayName":"Pi Agent"}),
        )
    }

    pub async fn view(&self, actor: &Actor, room: Uuid, task: Uuid) -> Result<Value, Error> {
        self.admission(actor, room)?;
        let row = sqlx::query(
            "SELECT CASE WHEN state IN ('reserved','running') AND expires_at<=CURRENT_TIMESTAMP
                    THEN 'expired' ELSE state END AS state, trigger_event_id, reply_event_id,
                    result->>'code' AS failure
             FROM room_text_turns WHERE room_id=$1 AND task_id=$2",
        )
        .bind(room)
        .bind(task)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::NotFound)?;
        Ok(json!({
            "profileVersion":PROFILE, "roomId":room, "taskId":task, "agentId":PI_AGENT_ID,
            "state": row.get::<String,_>("state"),
            "triggerEventId": row.get::<Uuid,_>("trigger_event_id"),
            "replyEventId": row.get::<Option<Uuid>,_>("reply_event_id"),
            "failure": row.get::<Option<String>,_>("failure"),
        }))
    }

    pub async fn authority(&self, task: Uuid, token: Uuid) -> Result<(), Error> {
        let room = self.admission.as_ref().ok_or(Error::Forbidden)?.room;
        let row = sqlx::query(
            "SELECT requester_id, state, expires_at FROM room_text_turns
             WHERE room_id=$1 AND task_id=$2 AND lease_token=$3",
        )
        .bind(room)
        .bind(task)
        .bind(token)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::Forbidden)?;
        self.check_admission(room, row.get("requester_id"))?;
        if row.get::<chrono::DateTime<Utc>, _>("expires_at") <= Utc::now() {
            return Err(Error::Expired);
        }
        if row.get::<&str, _>("state") != "running" {
            return Err(Error::Conflict);
        }
        Ok(())
    }

    pub async fn complete(
        &self,
        task: Uuid,
        token: Uuid,
        result: &Value,
    ) -> Result<Completion, Error> {
        validate("result", result)?;
        let room = self.admission.as_ref().ok_or(Error::Forbidden)?.room;
        let mut tx = self.pool.begin().await?;
        lock_room(&mut tx, room).await?;
        let row =
            sqlx::query("SELECT * FROM room_text_turns WHERE room_id=$1 AND task_id=$2 FOR UPDATE")
                .bind(room)
                .bind(task)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(Error::Forbidden)?;
        self.check_admission(room, row.get("requester_id"))?;
        if row.get::<Option<Uuid>, _>("lease_token") != Some(token) {
            return Err(Error::Forbidden);
        }
        let input: Value = row.get("frozen_input");
        if ["taskId", "roomId", "agentId", "contextDigest"]
            .into_iter()
            .any(|field| result[field] != input[field])
        {
            return Err(Error::Conflict);
        }
        if let Some(prior) = row.get::<Option<Value>, _>("result") {
            return if prior == *result {
                Ok(Completion {
                    reply_id: row.get("reply_event_id"),
                    event: None,
                })
            } else {
                Err(Error::Conflict)
            };
        }
        let now = Utc::now();
        if row.get::<chrono::DateTime<Utc>, _>("expires_at") <= now {
            return Err(Error::Expired);
        }
        if row.get::<&str, _>("state") != "running" {
            return Err(Error::Conflict);
        }
        let event = if result["status"] == "completed" {
            Some(
                append_event_in_transaction(
                    &mut tx,
                    NewEvent {
                        room_id: room,
                        request_id: row.get("request_id"),
                        event_type: "message.created".into(),
                        actor_id: PI_AGENT_ID,
                        actor_role: "agent".into(),
                        actor_display_name: Some("Pi Agent".into()),
                        payload: public_message(&result["text"]),
                        occurred_at: now,
                    },
                )
                .await?,
            )
        } else {
            None
        };
        let reply_id = event.as_ref().map(|event| event.event_id);
        sqlx::query(
            "UPDATE room_text_turns SET state=$2, result=$3, reply_event_id=$4 WHERE task_id=$1",
        )
        .bind(task)
        .bind(if event.is_some() {
            "completed"
        } else {
            "failed"
        })
        .bind(result)
        .bind(reply_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Completion { reply_id, event })
    }
}

fn id(input: &Value, key: &str) -> Result<Uuid, Error> {
    input[key]
        .as_str()
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or(Error::Invalid)
}

fn accepted(room: Uuid, task: Uuid, trigger: Uuid) -> Value {
    json!({"profileVersion":PROFILE,"agentId":PI_AGENT_ID,"roomId":room,"taskId":task,"triggerEventId":trigger})
}

fn public_message(text: &Value) -> Value {
    json!({"text":text,"delivery":"room","mentions":[],"audienceIds":[]})
}

fn validate(name: &str, value: &Value) -> Result<(), Error> {
    if VALIDATORS[name].is_valid(value) {
        Ok(())
    } else {
        Err(Error::Invalid)
    }
}

async fn expire(
    tx: &mut Transaction<'_, Postgres>,
    room: Uuid,
    now: chrono::DateTime<Utc>,
) -> Result<(), Error> {
    sqlx::query("UPDATE room_text_turns SET state='expired' WHERE room_id=$1 AND state IN ('reserved','running') AND expires_at<=$2")
        .bind(room).bind(now).execute(&mut **tx).await?;
    Ok(())
}
