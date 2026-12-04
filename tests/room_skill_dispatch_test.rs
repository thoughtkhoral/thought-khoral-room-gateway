mod support;

use chrono::Utc;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::{AUDIENCE, TestServer};
use thought_khoral_room_gateway::{
    NewEvent, RoomEvent, append_event, room_skills::SkillAdmissions,
};
use uuid::Uuid;

const CLIENT: &str = "thought-khoral-agent-gateway";

async fn event(
    server: &TestServer,
    room: Uuid,
    kind: &str,
    role: &str,
    actor: Uuid,
    payload: Value,
) -> RoomEvent {
    append_event(
        &server.pool,
        NewEvent {
            room_id: room,
            request_id: Uuid::new_v4(),
            event_type: kind.to_owned(),
            actor_id: actor,
            actor_role: role.to_owned(),
            actor_display_name: None,
            payload,
            occurred_at: Utc::now(),
        },
    )
    .await
    .unwrap()
}

async fn queue(
    server: &TestServer,
    room: Uuid,
    requester: Uuid,
    agent: Uuid,
    skill: &str,
    input: &str,
) -> Uuid {
    let task = Uuid::new_v4();
    let requested = event(
        server,
        room,
        "agent.skill.requested",
        "human",
        requester,
        json!({"taskId": task, "agentId": agent, "skillId": skill}),
    )
    .await;
    sqlx::query(
        "INSERT INTO room_skill_tasks (task_id, room_id, request_id, requested_event_id,
        requester_id, agent_id, skill_id, input, context_revision, state)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,'queued')",
    )
    .bind(task)
    .bind(room)
    .bind(requested.request_id)
    .bind(requested.event_id)
    .bind(requester)
    .bind(agent)
    .bind(skill)
    .bind(input.as_bytes())
    .bind(requested.sequence)
    .execute(&server.pool)
    .await
    .unwrap();
    task
}

fn admissions(room: Uuid, requester: Uuid, agent: Uuid, skills: &[&str]) -> SkillAdmissions {
    SkillAdmissions::parse(
        &json!([{
            "roomId": room, "agentId": agent, "requesterIds": [requester], "skills": skills
        }])
        .to_string(),
    )
    .unwrap()
}

async fn claim(server: &TestServer, agent: Uuid, bearer: Option<&str>) -> (u16, Value) {
    server
        .internal_json(
            "POST",
            &format!("/internal/v2/room-skill-tasks/claim/{agent}"),
            bearer,
            None,
            None,
        )
        .await
}

async fn context(server: &TestServer, task: Uuid, bearer: &str, lease: Uuid) -> (u16, Value) {
    server
        .internal_json(
            "GET",
            &format!("/internal/v2/room-skill-tasks/{task}/context"),
            Some(bearer),
            Some(lease),
            None,
        )
        .await
}

#[tokio::test]
async fn claim_returns_one_bounded_packet_and_lease_recovery_preserves_its_revision() {
    let server = TestServer::start_isolated().await;
    let (room, human, agent) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    server
        .state
        .configure_room_skills(admissions(room, human, agent, &["summarize-context"]))
        .await;
    let source_agent = Uuid::new_v4();
    let brief = event(
        &server,
        room,
        "agent.skill.succeeded",
        "agent",
        source_agent,
        json!({
            "taskId": Uuid::new_v4(), "agentId": source_agent, "skillId": "publish-brief",
            "text": "Public brief", "citations": []
        }),
    )
    .await;
    let hidden = event(
        &server,
        room,
        "message.created",
        "human",
        human,
        json!({
            "text": "private marker", "delivery": "mentioned",
            "mentions": [{"type": "participant", "id": agent, "token": "recipient"}],
            "audienceIds": [human, agent]
        }),
    )
    .await;
    let task = queue(
        &server,
        room,
        human,
        agent,
        "summarize-context",
        &brief.event_id.to_string(),
    )
    .await;
    event(
        &server,
        room,
        "message.created",
        "human",
        human,
        json!({"text": "later"}),
    )
    .await;

    let mediator = server.agent_gateway_token(AUDIENCE, CLIENT);
    assert_eq!(claim(&server, agent, None).await.0, 401);
    let wrong_workload = server.agent_gateway_token(AUDIENCE, "another-worker");
    assert_eq!(claim(&server, agent, Some(&wrong_workload)).await.0, 403);
    assert_eq!(claim(&server, Uuid::new_v4(), Some(&mediator)).await.0, 204);
    let (one, two) = tokio::join!(
        claim(&server, agent, Some(&mediator)),
        claim(&server, agent, Some(&mediator))
    );
    let ((status, response), (empty, _)) = if one.0 == 200 { (one, two) } else { (two, one) };
    assert_eq!((status, empty), (200, 204));
    let packet = &response["packet"];
    assert_eq!(packet["taskId"], json!(task));
    assert_eq!(packet["agentId"], json!(agent));
    assert_eq!(packet["requesterId"], json!(human));
    assert_eq!(packet["roomId"], json!(room));
    assert_eq!(packet["contextRevision"], hidden.sequence + 1);
    assert_eq!(packet["events"], json!([brief.to_wire_value()]));
    assert!(!response.to_string().contains("private marker"));
    let mut preimage = packet.clone();
    let digest = preimage
        .as_object_mut()
        .unwrap()
        .remove("canonicalSha256")
        .unwrap();
    let canonical =
        thought_khoral_room_gateway::conversation_context::canonical_context_bytes(&preimage)
            .unwrap();
    assert_eq!(digest, json!(format!("{:x}", Sha256::digest(canonical))));
    let lease: Uuid = serde_json::from_value(response["leaseToken"].clone()).unwrap();
    assert_eq!(
        context(&server, task, &mediator, Uuid::new_v4()).await.0,
        404
    );
    assert_eq!(
        context(&server, task, &mediator, lease).await,
        (200, response.clone())
    );

    sqlx::query("UPDATE room_skill_tasks SET lease_expires_at = NOW() - INTERVAL '1 second' WHERE task_id = $1")
        .bind(task).execute(&server.pool).await.unwrap();
    assert_eq!(context(&server, task, &mediator, lease).await.0, 404);
    let (status, reclaimed) = claim(&server, agent, Some(&mediator)).await;
    assert_eq!(status, 200);
    assert_ne!(reclaimed["leaseToken"], json!(lease));
    assert_eq!(reclaimed["packet"]["taskId"], json!(task));
    assert_eq!(reclaimed["packet"]["events"], packet["events"]);
    assert_eq!(
        reclaimed["packet"]["contextRevision"],
        packet["contextRevision"]
    );
    assert_eq!(context(&server, task, &mediator, lease).await.0, 404);
}

#[tokio::test]
async fn withdrawn_grants_and_ineligible_sources_close_without_disclosing_context() {
    let server = TestServer::start_isolated().await;
    let (room, human, agent) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let mediator = server.agent_gateway_token(AUDIENCE, CLIENT);
    let policy = admissions(room, human, agent, &["publish-brief", "request-summary"]);
    server.state.configure_room_skills(policy.clone()).await;
    let running = queue(
        &server,
        room,
        human,
        agent,
        "publish-brief",
        "Private invocation input",
    )
    .await;
    let (status, response) = claim(&server, agent, Some(&mediator)).await;
    assert_eq!(status, 200);
    assert_eq!(response["packet"]["events"], json!([]));
    let lease: Uuid = serde_json::from_value(response["leaseToken"].clone()).unwrap();
    let revoked = queue(
        &server,
        room,
        human,
        agent,
        "publish-brief",
        "Revoked input",
    )
    .await;
    server
        .state
        .configure_room_skills(SkillAdmissions::default())
        .await;
    assert_eq!(context(&server, running, &mediator, lease).await.0, 404);
    assert_eq!(claim(&server, agent, Some(&mediator)).await.0, 204);

    server.state.configure_room_skills(policy).await;
    assert_eq!(context(&server, running, &mediator, lease).await.0, 404);
    let foreign_agent = Uuid::new_v4();
    let foreign = event(
        &server,
        Uuid::new_v4(),
        "agent.skill.succeeded",
        "agent",
        foreign_agent,
        json!({
            "taskId": Uuid::new_v4(), "agentId": foreign_agent, "skillId": "publish-brief",
            "text": "Foreign secret", "citations": []
        }),
    )
    .await;
    let private = event(
        &server,
        room,
        "message.created",
        "human",
        human,
        json!({
            "text": "Targeted secret", "delivery": "mentioned",
            "mentions": [{"type": "participant", "id": agent, "token": "recipient"}],
            "audienceIds": [human, agent]
        }),
    )
    .await;
    let mut denied = vec![
        (revoked, "publish-brief", "authorization_revoked"),
        (running, "publish-brief", "authorization_revoked"),
    ];
    for source in [foreign.event_id, private.event_id, Uuid::new_v4()] {
        let task = queue(
            &server,
            room,
            human,
            agent,
            "request-summary",
            &source.to_string(),
        )
        .await;
        denied.push((task, "request-summary", "invalid_task_input"));
        assert_eq!(
            claim(&server, agent, Some(&mediator)).await,
            (204, Value::Null)
        );
    }
    let later_task = queue(
        &server,
        room,
        human,
        agent,
        "request-summary",
        &Uuid::new_v4().to_string(),
    )
    .await;
    let later_brief = event(
        &server,
        room,
        "agent.skill.succeeded",
        "agent",
        agent,
        json!({
            "taskId": Uuid::new_v4(), "agentId": agent, "skillId": "publish-brief",
            "text": "Valid brief after the frozen revision", "citations": []
        }),
    )
    .await;
    sqlx::query("UPDATE room_skill_tasks SET input = $2 WHERE task_id = $1")
        .bind(later_task)
        .bind(later_brief.event_id.to_string().as_bytes())
        .execute(&server.pool)
        .await
        .unwrap();
    denied.push((later_task, "request-summary", "invalid_task_input"));
    assert_eq!(
        claim(&server, agent, Some(&mediator)).await,
        (204, Value::Null)
    );
    for (task, skill, code) in denied {
        let state: String =
            sqlx::query_scalar("SELECT state FROM room_skill_tasks WHERE task_id = $1")
                .bind(task)
                .fetch_one(&server.pool)
                .await
                .unwrap();
        assert_eq!(state, "failed");
        let payload: Value = sqlx::query_scalar(
            "SELECT payload FROM room_events WHERE room_id = $1
            AND event_type = 'agent.skill.failed' AND payload->>'taskId' = $2",
        )
        .bind(room)
        .bind(task.to_string())
        .fetch_one(&server.pool)
        .await
        .unwrap();
        assert_eq!(
            payload,
            json!({"taskId": task, "agentId": agent, "skillId": skill, "code": code})
        );
    }
}
