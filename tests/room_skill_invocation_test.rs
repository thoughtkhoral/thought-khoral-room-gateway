mod support;

use serde_json::{Value, json};
use thought_khoral_room_gateway::room_skills::SkillAdmissions;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{
        client::IntoClientRequest,
        http::{HeaderValue, header},
    },
};
use uuid::Uuid;

use support::{TestServer, TestSocket, common_params, join, recv_json, rpc, send_json};

async fn connect_v2(server: &TestServer, token: &str) -> TestSocket {
    let mut request = server.ws_url().into_client_request().unwrap();
    request.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
    );
    request.headers_mut().insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_static("n2n.room.v2"),
    );
    connect_async(request).await.unwrap().0
}

async fn receive(socket: &mut TestSocket) -> Value {
    loop {
        let message = recv_json(socket).await;
        if message["method"] != "room.participants.updated" {
            return message;
        }
    }
}

fn invocation(room: Uuid, agent: Uuid) -> Value {
    let mut params = common_params(Uuid::new_v4(), room);
    params["contractVersion"] = json!("n2n.room.v2");
    params["agentId"] = json!(agent);
    params["skillId"] = json!("publish-brief");
    params["input"] = json!("A bounded request");
    rpc("invoke", "agent.skill.invoke", params)
}

#[test]
fn operator_configuration_rejects_ambiguous_grants() {
    let human = Uuid::new_v4();
    let grant = json!({"roomId": Uuid::new_v4(), "agentId": Uuid::new_v4(),
        "requesterIds": [human], "skills": ["publish-brief"]});
    assert!(SkillAdmissions::parse(&json!([grant]).to_string()).is_some());
    assert!(SkillAdmissions::parse(&json!([grant, grant]).to_string()).is_none());
    let mut another_human = grant.clone();
    another_human["requesterIds"] = json!([Uuid::new_v4()]);
    another_human["skills"] = json!(["request-summary"]);
    assert!(SkillAdmissions::parse(&json!([grant, another_human]).to_string()).is_some());
    for (field, invalid) in [
        ("requesterIds", json!([])),
        ("requesterIds", json!([human, human])),
        ("skills", json!(["publish-brief", "publish-brief"])),
        ("skills", json!(["another-skill"])),
        ("agentId", json!(Uuid::nil())),
    ] {
        let mut invalid_grant = grant.clone();
        invalid_grant[field] = invalid;
        assert!(SkillAdmissions::parse(&json!([invalid_grant]).to_string()).is_none());
    }
}

#[tokio::test]
async fn invocation_requires_v2_joined_human_and_operator_admission() {
    let server = TestServer::start_isolated().await;
    let room = Uuid::new_v4();
    let agent = Uuid::new_v4();
    let human = Uuid::new_v4();
    let summary_requester = Uuid::new_v4();
    let token = server.token(human, "human");
    let mut v1 = server.connect(&token).await;
    let mut v2 = connect_v2(&server, &token).await;
    let request = invocation(room, agent);
    join(&mut v1, room, None).await;
    send_json(&mut v1, request.clone()).await;
    assert_eq!(receive(&mut v1).await["error"]["code"], -32601);
    join(&mut v2, room, None).await;
    send_json(&mut v2, request.clone()).await;
    assert_eq!(receive(&mut v2).await["error"]["code"], -32003);

    let policy = json!([
        {"roomId": room, "agentId": agent, "requesterIds": [human],
            "skills": ["publish-brief"]},
        {"roomId": room, "agentId": agent, "requesterIds": [summary_requester],
            "skills": ["request-summary"]},
    ]);
    server
        .state
        .configure_room_skills(SkillAdmissions::parse(&policy.to_string()).unwrap())
        .await;
    let mut unjoined = connect_v2(&server, &token).await;
    send_json(&mut unjoined, request.clone()).await;
    assert_eq!(receive(&mut unjoined).await["error"]["code"], -32003);
    let mut outsider = connect_v2(&server, &server.token(Uuid::new_v4(), "human")).await;
    join(&mut outsider, room, None).await;
    send_json(&mut outsider, request.clone()).await;
    assert_eq!(receive(&mut outsider).await["error"]["code"], -32003);
    let mut workload = connect_v2(&server, &server.token(human, "agent")).await;
    join(&mut workload, room, None).await;
    send_json(&mut workload, request.clone()).await;
    assert_eq!(receive(&mut workload).await["error"]["code"], -32003);

    let mut different_skill = request.clone();
    different_skill["params"]["skillId"] = json!("request-summary");
    send_json(&mut v2, different_skill.clone()).await;
    assert_eq!(receive(&mut v2).await["error"]["code"], -32003);
    let mut different_agent = request.clone();
    different_agent["params"]["agentId"] = json!(Uuid::new_v4());
    send_json(&mut v2, different_agent).await;
    assert_eq!(receive(&mut v2).await["error"]["code"], -32003);
    let mut caller_override = request;
    caller_override["params"]["requesterId"] = json!(human);
    send_json(&mut v2, caller_override).await;
    assert_eq!(receive(&mut v2).await["error"]["code"], -32600);
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM room_skill_tasks), (SELECT COUNT(*) FROM room_events)",
    )
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0));

    let mut summary_socket = connect_v2(&server, &server.token(summary_requester, "human")).await;
    join(&mut summary_socket, room, None).await;
    send_json(&mut summary_socket, invocation(room, agent)).await;
    assert_eq!(receive(&mut summary_socket).await["error"]["code"], -32003);
    send_json(&mut summary_socket, different_skill).await;
    assert!(receive(&mut summary_socket).await["result"]["taskId"].is_string());
}

#[tokio::test]
async fn authorized_invocation_commits_one_task_and_replays_the_requester_bound_receipt() {
    let server = TestServer::start_isolated().await;
    let room = Uuid::new_v4();
    let agent = Uuid::new_v4();
    let human = Uuid::new_v4();
    let other_human = Uuid::new_v4();
    let token = server.token(human, "human");
    let policy = json!([{"roomId": room, "agentId": agent, "requesterIds": [human, other_human],
        "skills": ["publish-brief", "request-summary", "summarize-context"]}]);
    server
        .state
        .configure_room_skills(SkillAdmissions::parse(&policy.to_string()).unwrap())
        .await;
    let mut caller = connect_v2(&server, &token).await;
    let mut retry = connect_v2(&server, &token).await;
    join(&mut caller, room, None).await;
    join(&mut retry, room, None).await;
    let request = invocation(room, agent);
    tokio::join!(
        send_json(&mut caller, request.clone()),
        send_json(&mut retry, request.clone())
    );
    let mut receipts = Vec::new();
    for socket in [&mut caller, &mut retry] {
        let messages = [receive(socket).await, receive(socket).await];
        let receipt = messages
            .iter()
            .find(|message| message["id"] == "invoke")
            .unwrap();
        let event = messages
            .iter()
            .find(|message| message["eventType"] == "agent.skill.requested")
            .unwrap();
        assert_eq!(event["actor"]["id"], json!(human));
        assert_eq!(
            event["payload"],
            json!({
                "taskId": receipt["result"]["taskId"], "agentId": agent, "skillId": "publish-brief"
            })
        );
        receipts.push(receipt["result"].clone());
    }
    assert_eq!(receipts[0], receipts[1]);
    let task_id: Uuid = serde_json::from_value(receipts[0]["taskId"].clone()).unwrap();
    let stored: (Uuid, String, Vec<u8>, String) = sqlx::query_as(
        "SELECT requester_id, skill_id, input, state FROM room_skill_tasks WHERE task_id = $1",
    )
    .bind(task_id)
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert_eq!(
        stored,
        (
            human,
            "publish-brief".into(),
            b"A bounded request".to_vec(),
            "queued".into()
        )
    );
    let mut different_content = request.clone();
    different_content["params"]["input"] = json!("Changed");
    send_json(&mut retry, different_content).await;
    assert_eq!(receive(&mut retry).await["error"]["code"], -32012);
    let mut other = connect_v2(&server, &server.token(other_human, "human")).await;
    join(&mut other, room, None).await;
    send_json(&mut other, request.clone()).await;
    assert_eq!(receive(&mut other).await["error"]["code"], -32012);
    let counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM room_skill_tasks),
        (SELECT COUNT(*) FROM room_events), (SELECT COUNT(*) FROM agent_tasks)",
    )
    .fetch_one(&server.pool)
    .await
    .unwrap();
    assert_eq!(counts, (1, 1, 0));
    server
        .state
        .configure_room_skills(SkillAdmissions::default())
        .await;
    send_json(&mut caller, request).await;
    assert_eq!(receive(&mut caller).await["error"]["code"], -32003);
}

#[tokio::test]
async fn invocation_persists_each_admitted_skill_and_preserves_wire_valid_input() {
    let server = TestServer::start_isolated().await;
    let room = Uuid::new_v4();
    let human = Uuid::new_v4();
    let brief_agent = Uuid::new_v4();
    let reference_agent = Uuid::new_v4();
    let policy = json!([
        {"roomId": room, "agentId": brief_agent, "requesterIds": [human],
            "skills": ["publish-brief", "request-summary"]},
        {"roomId": room, "agentId": reference_agent, "requesterIds": [human],
            "skills": ["summarize-context"]}
    ]);
    server
        .state
        .configure_room_skills(SkillAdmissions::parse(&policy.to_string()).unwrap())
        .await;
    let mut socket = connect_v2(&server, &server.token(human, "human")).await;
    join(&mut socket, room, None).await;

    let source_id = Uuid::new_v4().to_string();
    for (agent, skill, input) in [
        (brief_agent, "publish-brief", "Example\0brief λ"),
        (brief_agent, "request-summary", &source_id),
        (reference_agent, "summarize-context", &source_id),
    ] {
        let mut request = invocation(room, agent);
        request["params"]["skillId"] = json!(skill);
        request["params"]["input"] = json!(input);
        request["params"]["occurredAt"] = json!("9999-12-31T23:59:59-01:00");
        send_json(&mut socket, request).await;
        let receipt = receive(&mut socket).await;
        assert_eq!(receipt["id"], "invoke");
        let task_id: Uuid = serde_json::from_value(receipt["result"]["taskId"].clone())
            .unwrap_or_else(|_| panic!("expected task receipt: {receipt}"));
        let event = receive(&mut socket).await;
        assert_eq!(event["payload"]["taskId"], json!(task_id));
        assert_eq!(event["payload"]["skillId"], skill);
        let recorded_at: chrono::DateTime<chrono::Utc> =
            serde_json::from_value(event["occurredAt"].clone()).unwrap();
        assert!((chrono::Utc::now() - recorded_at).num_seconds().abs() < 60);
        let stored: (Uuid, String, Vec<u8>, i64) = sqlx::query_as(
            "SELECT agent_id, skill_id, input, context_revision FROM room_skill_tasks WHERE task_id = $1",
        ).bind(task_id).fetch_one(&server.pool).await.unwrap();
        assert_eq!(stored.0, agent);
        assert_eq!(stored.1, skill);
        assert_eq!(stored.2, input.as_bytes());
        assert_eq!(json!(stored.3), event["sequence"]);
    }
}
