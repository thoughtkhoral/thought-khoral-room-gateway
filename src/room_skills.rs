use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::{
    auth::{Actor, ActorRole},
    protocol::SkillInvoke,
    store::{NewEvent, RoomEvent, StoreError, append_event_in_transaction},
};

pub(crate) fn agent_display_name(agent_id: Uuid) -> &'static str {
    if agent_id == crate::agent_service::REFERENCE_AGENT_ID {
        "Reference Agent"
    } else {
        "Brief Agent"
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq)]
#[serde(rename_all = "kebab-case")]
enum Skill {
    PublishBrief,
    RequestSummary,
    SummarizeContext,
}

impl Skill {
    fn as_str(self) -> &'static str {
        match self {
            Self::PublishBrief => "publish-brief",
            Self::RequestSummary => "request-summary",
            Self::SummarizeContext => "summarize-context",
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SkillGrant {
    room_id: Uuid,
    agent_id: Uuid,
    requester_ids: Vec<Uuid>,
    skills: Vec<Skill>,
}

#[derive(Clone, Debug, Default)]
pub struct SkillAdmissions {
    grants: HashMap<(Uuid, Uuid, Uuid), Vec<Skill>>,
    delegations: HashSet<(Uuid, Uuid, Uuid)>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DelegationGrant {
    room_id: Uuid,
    source_agent_id: Uuid,
    target_agent_id: Uuid,
}

impl SkillAdmissions {
    pub fn parse(input: &str) -> Option<Self> {
        let grants: Vec<SkillGrant> = serde_json::from_str(input).ok()?;
        let mut indexed = HashMap::new();
        for grant in grants {
            if grant.room_id.is_nil()
                || grant.agent_id.is_nil()
                || grant.requester_ids.is_empty()
                || grant.requester_ids.iter().any(Uuid::is_nil)
                || !unique(&grant.requester_ids)
                || grant.skills.is_empty()
                || !unique(&grant.skills)
            {
                return None;
            }
            for requester_id in grant.requester_ids {
                let key = (grant.room_id, grant.agent_id, requester_id);
                if indexed.insert(key, grant.skills.clone()).is_some() {
                    return None;
                }
            }
        }
        Some(Self {
            grants: indexed,
            delegations: HashSet::new(),
        })
    }

    pub fn with_delegations(mut self, input: &str) -> Option<Self> {
        let grants: Vec<DelegationGrant> = serde_json::from_str(input).ok()?;
        let mut delegations = HashSet::new();
        for grant in grants {
            if grant.room_id.is_nil()
                || grant.source_agent_id.is_nil()
                || grant.target_agent_id.is_nil()
                || grant.source_agent_id == grant.target_agent_id
                || !delegations.insert((
                    grant.room_id,
                    grant.source_agent_id,
                    grant.target_agent_id,
                ))
            {
                return None;
            }
        }
        self.delegations = delegations;
        Some(self)
    }

    pub(crate) fn allows(&self, room: Uuid, agent: Uuid, requester: Uuid, skill: &str) -> bool {
        self.grants
            .get(&(room, agent, requester))
            .is_some_and(|skills| skills.iter().any(|granted| granted.as_str() == skill))
    }

    pub(crate) fn roster(&self, room: Uuid, requester: &Actor) -> Vec<(Uuid, Vec<&'static str>)> {
        if requester.role != ActorRole::Human {
            return Vec::new();
        }
        let mut roster = self
            .grants
            .iter()
            .filter_map(|(&(room_id, agent_id, requester_id), skills)| {
                (room_id == room && requester_id == requester.id).then(|| {
                    (
                        agent_id,
                        skills.iter().copied().map(Skill::as_str).collect(),
                    )
                })
            })
            .collect::<Vec<_>>();
        roster.sort_unstable_by_key(|(agent_id, _)| *agent_id);
        roster
    }

    pub(crate) fn allows_delegation(
        &self,
        room: Uuid,
        requester: Uuid,
        source: Uuid,
        target: Uuid,
    ) -> bool {
        self.delegations.contains(&(room, source, target))
            && self.allows(room, source, requester, "request-summary")
            && self.allows(room, target, requester, "summarize-context")
    }
}

fn unique<T: Eq + std::hash::Hash>(values: &[T]) -> bool {
    values.iter().collect::<HashSet<_>>().len() == values.len()
}

pub(crate) fn fingerprint(request: &SkillInvoke, requester_id: Uuid) -> Value {
    json!({
        "method": "agent.skill.invoke",
        "contractVersion": request.contract_version,
        "requestId": request.request_id,
        "roomId": request.room_id,
        "occurredAt": request.occurred_at,
        "requesterId": requester_id,
        "agentId": request.agent_id,
        "skillId": request.skill_id,
        "inputSha256": format!("{:x}", Sha256::digest(request.input.as_bytes())),
    })
}

/// The caller holds the room lock and records the receipt in the same transaction.
pub(crate) async fn enqueue(
    transaction: &mut Transaction<'_, Postgres>,
    actor: &Actor,
    request: &SkillInvoke,
) -> Result<(Uuid, RoomEvent), StoreError> {
    let task_id = Uuid::new_v4();
    let event = append_event_in_transaction(
        transaction,
        NewEvent {
            room_id: request.room_id,
            request_id: request.request_id,
            event_type: "agent.skill.requested".to_owned(),
            actor_id: actor.id,
            actor_role: actor.role.as_str().to_owned(),
            actor_display_name: Some(actor.display_name.clone()),
            payload: json!({
                "taskId": task_id,
                "agentId": request.agent_id,
                "skillId": request.skill_id,
            }),
            occurred_at: chrono::Utc::now(),
        },
    )
    .await?;
    sqlx::query(
        "INSERT INTO room_skill_tasks (
            task_id, room_id, request_id, requested_event_id, requester_id, agent_id,
            skill_id, input, context_revision, state
        ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'queued')",
    )
    .bind(task_id)
    .bind(request.room_id)
    .bind(request.request_id)
    .bind(event.event_id)
    .bind(actor.id)
    .bind(request.agent_id)
    .bind(&request.skill_id)
    .bind(request.input.as_bytes())
    .bind(event.sequence)
    .execute(&mut **transaction)
    .await?;
    Ok((task_id, event))
}
