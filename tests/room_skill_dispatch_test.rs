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

fn completion(packet: &Value, text: &str, citations: Value) -> Value {
    let packet = &packet["packet"];
    json!({
        "updateId": Uuid::new_v4(), "taskId": packet["taskId"], "roomId": packet["roomId"],
        "agentId": packet["agentId"], "contextRevision": packet["contextRevision"],
        "contextDigest": packet["canonicalSha256"],
        "outcome": {"status": "succeeded", "text": text, "citations": citations}
    })
}

async fn complete(server: &TestServer, claim: &Value, bearer: &str, body: Value) -> (u16, Value) {
    let task = claim["packet"]["taskId"].as_str().unwrap();
    let token = claim["leaseToken"].as_str().unwrap().parse().unwrap();
    server
        .internal_json(
            "POST",
            &format!("/internal/v2/room-skill-tasks/{task}/complete"),
            Some(bearer),
            Some(token),
            Some(body),
        )
        .await
}

#[tokio::test]
async fn completion_validates_issued_context_and_replays_one_terminal_receipt() {
    let server = TestServer::start_isolated().await;
    let (room, human, agent) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    server
        .state
        .configure_room_skills(admissions(room, human, agent, &["publish-brief"]))
        .await;
    let task = queue(
        &server,
        room,
        human,
        agent,
        "publish-brief",
        "Room material",
    )
    .await;
    let mediator = server.agent_gateway_token(AUDIENCE, CLIENT);
    let (status, lease) = claim(&server, agent, Some(&mediator)).await;
    assert_eq!(status, 200);
    let body = completion(&lease, "Published brief", json!([]));
    let mut wrong_digest = body.clone();
    wrong_digest["contextDigest"] = json!("a".repeat(64));
    assert_eq!(
        complete(&server, &lease, &mediator, wrong_digest).await.0,
        409
    );
    let mut outside = body.clone();
    outside["outcome"]["citations"] = json!([Uuid::new_v4()]);
    assert_eq!(complete(&server, &lease, &mediator, outside).await.0, 422);
    let (status, receipt) = complete(&server, &lease, &mediator, body.clone()).await;
    assert_eq!(status, 200);
    assert_eq!(receipt["taskId"], json!(task));
    assert!(receipt["delegation"].is_null());
    sqlx::query("UPDATE room_skill_tasks SET lease_expires_at = NOW() - INTERVAL '1 second' WHERE task_id = $1")
        .bind(task).execute(&server.pool).await.unwrap();
    assert_eq!(
        complete(&server, &lease, &mediator, body.clone()).await,
        (200, receipt)
    );
    let mut changed = body;
    changed["outcome"]["text"] = json!("Changed");
    assert_eq!(complete(&server, &lease, &mediator, changed).await.0, 409);
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM room_events
        WHERE room_id = $1 AND event_type = 'agent.skill.succeeded'",
    )
    .bind(room)
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert_eq!(count, 1);

    let input = "Room material with U+0000: \0";
    let task = queue(&server, room, human, agent, "publish-brief", input).await;
    let (status, lease) = claim(&server, agent, Some(&mediator)).await;
    assert_eq!(status, 200);
    assert_eq!(lease["packet"]["input"], input);
    let mut fallback = completion(&lease, input, json!([]));
    assert_eq!(
        complete(&server, &lease, &mediator, fallback.clone())
            .await
            .0,
        422
    );
    fallback["outcome"] = json!({"status": "failed", "code": "execution_failed"});
    let (status, receipt) = complete(&server, &lease, &mediator, fallback).await;
    assert_eq!(status, 200);
    assert_eq!(receipt["taskId"], json!(task));
    let payload: Value = sqlx::query_scalar("SELECT payload FROM room_events WHERE event_id = $1")
        .bind(
            receipt["eventId"]
                .as_str()
                .unwrap()
                .parse::<Uuid>()
                .unwrap(),
        )
        .fetch_one(&server.pool)
        .await
        .unwrap();
    assert_eq!(
        payload,
        json!({"taskId": task, "agentId": agent, "skillId": "publish-brief", "code": "execution_failed"})
    );
}

#[tokio::test]
async fn pinned_delegation_vectors_allocate_one_linked_child_and_prevent_another_hop() {
    let server = TestServer::start_isolated().await;
    let fixture: Value = serde_json::from_str(include_str!(
        "../contracts/n2n.room.v2/fixtures/room-v2/scenarios/delegation-bindings.json"
    ))
    .unwrap();
    let delegation: Value = serde_json::from_str(include_str!(
        "../contracts/n2n.room.v2/fixtures/agent-delegation-v1/valid/summary-request.json"
    ))
    .unwrap();
    let id = |value: &Value| value.as_str().unwrap().parse::<Uuid>().unwrap();
    let room = id(&fixture["parent"]["roomId"]);
    let human = id(&fixture["parent"]["requesterId"]);
    let source = id(&fixture["parent"]["agentId"]);
    let target = id(&delegation["targetAgentId"]);
    let grants = json!([
        {"roomId": room, "agentId": source, "requesterIds": [human], "skills": ["request-summary"]},
        {"roomId": room, "agentId": target, "requesterIds": [human], "skills": ["summarize-context"]}
    ]);
    let routes = json!([{"roomId": room, "sourceAgentId": source, "targetAgentId": target}]);
    server
        .state
        .configure_room_skills(
            SkillAdmissions::parse(&grants.to_string())
                .unwrap()
                .with_delegations(&routes.to_string())
                .unwrap(),
        )
        .await;
    let brief = event(
        &server,
        room,
        "agent.skill.succeeded",
        "agent",
        source,
        json!({
            "taskId": Uuid::new_v4(), "agentId": source, "skillId": "publish-brief",
            "text": "Source brief", "citations": []
        }),
    )
    .await;
    let parent = queue(
        &server,
        room,
        human,
        source,
        "request-summary",
        &brief.event_id.to_string(),
    )
    .await;
    let mediator = server.agent_gateway_token(AUDIENCE, CLIENT);
    let (status, source_lease) = claim(&server, source, Some(&mediator)).await;
    assert_eq!(status, 200);
    let mut body = completion(&source_lease, "Delegating summary", json!([brief.event_id]));
    body["outcome"]["delegation"] = delegation;
    body["outcome"]["delegation"]["sourceEventId"] = json!(brief.event_id);
    for attempt in fixture["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|attempt| attempt["bindingChanges"].is_object())
    {
        let mut mismatched = body.clone();
        for (key, value) in attempt["bindingChanges"].as_object().unwrap() {
            mismatched[key] = value.clone();
        }
        assert_eq!(
            complete(&server, &source_lease, &mediator, mismatched)
                .await
                .0,
            409
        );
    }
    let (one, two) = tokio::join!(
        complete(&server, &source_lease, &mediator, body.clone()),
        complete(&server, &source_lease, &mediator, body.clone()),
    );
    assert_eq!(one, two);
    assert_eq!(one.0, 200);
    assert_eq!(one.1["delegation"]["status"], "accepted");
    let child = id(&one.1["delegation"]["taskId"]);
    let mut rebuilt = body.clone();
    rebuilt["updateId"] = json!(Uuid::new_v4());
    rebuilt["outcome"]["text"] = json!("Rebuilt parent proposal");
    assert_eq!(
        complete(&server, &source_lease, &mediator, rebuilt).await,
        one
    );
    let mut conflicting_parent = body.clone();
    conflicting_parent["outcome"]["text"] = json!("Conflicting parent proposal");
    assert_eq!(
        complete(&server, &source_lease, &mediator, conflicting_parent)
            .await
            .0,
        409
    );
    let changed_source = &fixture["attempts"][2]["requestChanges"]["sourceEventId"];
    let mut conflict = body.clone();
    conflict["outcome"]["delegation"]["sourceEventId"] = changed_source.clone();
    assert_eq!(
        complete(&server, &source_lease, &mediator, conflict)
            .await
            .0,
        409
    );
    let mut second_key = body.clone();
    second_key["outcome"]["delegation"]["requestId"] = json!(Uuid::new_v4());
    assert_eq!(
        complete(&server, &source_lease, &mediator, second_key)
            .await
            .0,
        409
    );
    let (status, target_lease) = claim(&server, target, Some(&mediator)).await;
    assert_eq!(status, 200);
    let packet = &target_lease["packet"];
    assert_eq!(packet["taskId"], json!(child));
    assert_eq!(packet["parentTaskId"], json!(parent));
    assert_eq!(packet["sourceEventId"], json!(brief.event_id));
    assert_eq!(packet["events"], json!([brief.to_wire_value()]));
    let mut result = completion(
        &target_lease,
        "Summary of the brief",
        json!([brief.event_id]),
    );
    result["outcome"]["delegation"] = body["outcome"]["delegation"].clone();
    let (status, receipt) = complete(&server, &target_lease, &mediator, result).await;
    assert_eq!(status, 200);
    assert_eq!(
        receipt["delegation"],
        json!({"status": "denied", "code": "delegation_denied"})
    );
    let children: Vec<Uuid> =
        sqlx::query_scalar("SELECT task_id FROM room_skill_tasks WHERE parent_task_id IS NOT NULL")
            .fetch_all(&server.pool)
            .await
            .unwrap();
    assert_eq!(children, [child]);
    let events: Vec<(String, Uuid, Value)> = sqlx::query_as(
        "SELECT event_type, actor_id, payload
        FROM room_events WHERE room_id = $1 AND payload->>'taskId' = $2 ORDER BY sequence",
    )
    .bind(room)
    .bind(child.to_string())
    .fetch_all(&server.pool)
    .await
    .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(
        (&*events[0].0, events[0].1),
        ("agent.skill.requested", source)
    );
    assert_eq!(
        (&*events[1].0, events[1].1),
        ("agent.skill.succeeded", target)
    );
    for (_, _, payload) in events {
        assert_eq!(payload["parentTaskId"], json!(parent));
        assert_eq!(payload["sourceEventId"], json!(brief.event_id));
        assert_eq!(
            payload["delegationRequestId"],
            body["outcome"]["delegation"]["requestId"]
        );
    }
}

#[tokio::test]
async fn denied_delegation_creates_no_child_and_revoked_child_receives_no_packet() {
    let server = TestServer::start_isolated().await;
    let (room, human, source, target) = (
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
        Uuid::new_v4(),
    );
    let grants = json!([
        {"roomId": room, "agentId": source, "requesterIds": [human], "skills": ["request-summary"]},
        {"roomId": room, "agentId": target, "requesterIds": [human], "skills": ["summarize-context"]}
    ]);
    let direct = SkillAdmissions::parse(&grants.to_string()).unwrap();
    let routes = json!([{"roomId": room, "sourceAgentId": source, "targetAgentId": target}]);
    server
        .state
        .configure_room_skills(
            direct
                .clone()
                .with_delegations(&routes.to_string())
                .unwrap(),
        )
        .await;
    let brief = event(
        &server,
        room,
        "agent.skill.succeeded",
        "agent",
        source,
        json!({
            "taskId": Uuid::new_v4(), "agentId": source, "skillId": "publish-brief",
            "text": "Source brief", "citations": []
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
            "text": "Private material", "delivery": "mentioned",
            "mentions": [{"type": "participant", "id": target, "token": "target"}],
            "audienceIds": [human, target]
        }),
    )
    .await;
    let mediator = server.agent_gateway_token(AUDIENCE, CLIENT);
    queue(
        &server,
        room,
        human,
        source,
        "request-summary",
        &brief.event_id.to_string(),
    )
    .await;
    let (status, first_lease) = claim(&server, source, Some(&mediator)).await;
    assert_eq!(status, 200);
    let mut body = completion(&first_lease, "Parent result", json!([brief.event_id]));
    body["outcome"]["delegation"] = json!({"requestId": Uuid::new_v4(), "targetAgentId": target,
        "skillId": "summarize-context", "sourceEventId": private.event_id});
    let (status, denied) = complete(&server, &first_lease, &mediator, body).await;
    assert_eq!(status, 200);
    assert_eq!(
        denied["delegation"],
        json!({"status": "denied", "code": "delegation_denied"})
    );
    assert_eq!(
        claim(&server, target, Some(&mediator)).await,
        (204, Value::Null)
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM room_skill_tasks WHERE parent_task_id IS NOT NULL",
    )
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert_eq!(count, 0);

    let parent = queue(
        &server,
        room,
        human,
        source,
        "request-summary",
        &brief.event_id.to_string(),
    )
    .await;
    let (status, lease) = claim(&server, source, Some(&mediator)).await;
    assert_eq!(status, 200);
    let mut body = completion(&lease, "Parent result", json!([brief.event_id]));
    body["outcome"]["delegation"] = json!({"requestId": Uuid::new_v4(), "targetAgentId": target,
        "skillId": "summarize-context", "sourceEventId": brief.event_id});
    let (status, receipt) = complete(&server, &lease, &mediator, body.clone()).await;
    assert_eq!(status, 200);
    assert_eq!(receipt["delegation"]["status"], "accepted");
    server.state.configure_room_skills(direct).await;
    assert_eq!(complete(&server, &lease, &mediator, body).await.0, 404);
    assert_eq!(
        claim(&server, target, Some(&mediator)).await,
        (204, Value::Null)
    );
    let failure: Value = sqlx::query_scalar(
        "SELECT payload FROM room_events
        WHERE event_type = 'agent.skill.failed' AND payload->>'taskId' = $1",
    )
    .bind(receipt["delegation"]["taskId"].as_str().unwrap())
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert_eq!(failure["code"], "authorization_revoked");
    assert_eq!(failure["parentTaskId"], json!(parent));
    assert_eq!(failure["sourceEventId"], json!(brief.event_id));
    assert!(failure.get("text").is_none());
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
