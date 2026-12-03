mod support;

use serde_json::{Value, json};
use support::{TestServer, common_params, join, recv_json, rpc, send_json};
use thought_khoral_room_gateway::room_text_turn::{Admission, PI_AGENT_ID, PROFILE};
use uuid::Uuid;

const SUBMIT: &str = "/api/room-text-turns/v1/turns";
const CLAIM: &str = "/internal/room-text-turns/v1/claim";
const PI_AUD: &str = "thought-khoral-pi-room-broker";
const PI_CLIENT: &str = "thought-khoral-pi-mediator";

async fn call(
    server: &TestServer,
    method: &str,
    path: &str,
    token: &str,
    lease: Option<Uuid>,
    body: Option<Value>,
) -> (u16, Value) {
    server
        .internal_json(method, path, Some(token), lease, body)
        .await
}

#[tokio::test]
async fn pi_workload_is_distinct_and_result_is_lease_bound() {
    let server = TestServer::start_isolated().await;
    let room = Uuid::new_v4();
    let alice = Uuid::new_v4();
    let bob = Uuid::new_v4();
    let req = json!({"profileVersion":PROFILE,"roomId":room,"requestId":Uuid::new_v4(),
        "agentId":PI_AGENT_ID,"delivery":"room","text":"Reply to the fixture"});
    let human = server.token(alice, "human");
    let other = server.token(Uuid::new_v4(), "human");
    let old_workload = server.agent_gateway_token(
        "thought-khoral-room-gateway",
        "thought-khoral-agent-gateway",
    );
    let wrong_client = server.agent_gateway_token(PI_AUD, "thought-khoral-agent-gateway");
    let wrong_aud = server.agent_gateway_token("thought-khoral-room-gateway", PI_CLIENT);
    let workload = server.agent_gateway_token(PI_AUD, PI_CLIENT);
    assert_eq!(
        call(&server, "POST", SUBMIT, &human, None, Some(req.clone()))
            .await
            .0,
        403
    );

    server
        .state
        .configure_text_turns(Some(Admission::new(room, [alice, bob])))
        .await;
    assert_eq!(
        call(&server, "POST", SUBMIT, &other, None, Some(req.clone()))
            .await
            .0,
        403
    );
    let mut targeted = req.clone();
    targeted["delivery"] = json!("mentioned");
    assert_eq!(
        call(&server, "POST", SUBMIT, &human, None, Some(targeted))
            .await
            .0,
        400
    );
    for token in [&human, &old_workload, &wrong_aud] {
        assert_eq!(call(&server, "POST", CLAIM, token, None, None).await.0, 401);
    }
    assert_eq!(
        call(&server, "POST", CLAIM, &wrong_client, None, None)
            .await
            .0,
        403
    );
    let mut socket = server.connect(&human).await;
    join(&mut socket, room, None).await;
    let mut ordinary = common_params(Uuid::new_v4(), room);
    ordinary["text"] = json!("An ordinary mention of @pi-agent");
    send_json(&mut socket, rpc("ordinary", "chat.send", ordinary)).await;
    assert_eq!(recv_json(&mut socket).await["eventType"], "message.created");
    assert_eq!(
        call(&server, "POST", CLAIM, &workload, None, None).await.0,
        204
    );

    let (status, accepted) = call(&server, "POST", SUBMIT, &human, None, Some(req)).await;
    assert_eq!(status, 202);
    let prompt = recv_json(&mut socket).await;
    assert_eq!(prompt["eventId"], accepted["triggerEventId"]);
    let task = accepted["taskId"].as_str().unwrap();
    let task_path = format!("/api/room-text-turns/v1/rooms/{room}/tasks/{task}");
    assert_eq!(
        call(&server, "GET", &task_path, &other, None, None).await.0,
        403
    );
    assert_eq!(
        call(
            &server,
            "GET",
            &task_path,
            &server.token(bob, "human"),
            None,
            None
        )
        .await
        .1["state"],
        "reserved"
    );
    let (status, claim) = call(&server, "POST", CLAIM, &workload, None, None).await;
    assert_eq!(status, 200);
    let lease = Uuid::parse_str(claim["leaseToken"].as_str().unwrap()).unwrap();
    let authority = format!("/internal/room-text-turns/v1/tasks/{task}/authority");
    let result_path = format!("/internal/room-text-turns/v1/tasks/{task}/result");
    assert_eq!(
        call(
            &server,
            "GET",
            &authority,
            &workload,
            Some(Uuid::new_v4()),
            None
        )
        .await
        .0,
        403
    );
    assert_eq!(
        call(&server, "GET", &authority, &workload, Some(lease), None)
            .await
            .0,
        204
    );

    server
        .state
        .configure_text_turns(Some(Admission::new(room, [bob])))
        .await;
    assert_eq!(
        call(&server, "GET", &authority, &workload, Some(lease), None)
            .await
            .0,
        403
    );
    server
        .state
        .configure_text_turns(Some(Admission::new(room, [alice, bob])))
        .await;
    let result = json!({"profileVersion":PROFILE,"roomId":room,"taskId":task,
        "agentId":PI_AGENT_ID,"contextDigest":claim["input"]["contextDigest"],
        "status":"completed","text":"Mock Pi reply"});
    let (status, receipt) = call(
        &server,
        "POST",
        &result_path,
        &workload,
        Some(lease),
        Some(result.clone()),
    )
    .await;
    assert_eq!(status, 200);
    let reply = recv_json(&mut socket).await;
    assert_eq!(reply["eventId"], receipt["replyEventId"]);
    assert_eq!(reply["actor"]["id"], json!(PI_AGENT_ID));
    assert_eq!(
        call(
            &server,
            "POST",
            &result_path,
            &workload,
            Some(lease),
            Some(result)
        )
        .await,
        (200, receipt.clone())
    );
    let view = call(&server, "GET", &task_path, &human, None, None).await.1;
    assert_eq!(view["replyEventId"], receipt["replyEventId"]);
    assert_eq!(view["state"], "completed");
    assert!(view.get("leaseToken").is_none() && view.get("input").is_none());
}

#[tokio::test]
async fn admission_is_visible_only_to_a_human_in_the_configured_fixture_room() {
    let server = TestServer::start_isolated().await;
    let room = Uuid::new_v4();
    let actor = Uuid::new_v4();
    let path = format!("/api/room-text-turns/v1/rooms/{room}/admission");
    let human = server.token(actor, "human");
    assert_eq!(call(&server, "GET", &path, &human, None, None).await.0, 403);
    server
        .state
        .configure_text_turns(Some(Admission::new(room, [actor])))
        .await;
    assert_eq!(
        call(&server, "GET", &path, &human, None, None).await,
        (
            200,
            json!({"profileVersion":PROFILE,"roomId":room,"agentId":PI_AGENT_ID,"displayName":"Pi Agent"})
        )
    );
    for token in [
        server.token(actor, "agent"),
        server.token(Uuid::new_v4(), "human"),
    ] {
        assert_eq!(call(&server, "GET", &path, &token, None, None).await.0, 403);
    }
}
