mod support;

use chrono::{Duration, Utc};
use serde_json::{Value, json};
use thought_khoral_room_gateway::{
    Actor, ActorRole, NewEvent, append_event, events_after,
    room_text_turn::{Admission, Error, PI_AGENT_ID, PROFILE, TextTurnStore},
};
use uuid::Uuid;

fn human() -> Actor {
    Actor {
        id: Uuid::new_v4(),
        role: ActorRole::Human,
        display_name: "Fixture Human".into(),
        expires_at: (Utc::now() + Duration::minutes(5)).timestamp(),
    }
}

fn submission(room: Uuid) -> Value {
    json!({"profileVersion":PROFILE, "requestId":Uuid::new_v4(),"roomId":room,
           "agentId":PI_AGENT_ID,"delivery":"room","text":"Summarize the fixture"})
}

#[tokio::test]
async fn public_transcript_and_exactly_one_reply() {
    let server = support::TestServer::start_isolated().await;
    let room = Uuid::new_v4();
    let other_room = Uuid::new_v4();
    let alice = human();
    let bob = human();
    let store = TextTurnStore::new(
        server.pool.clone(),
        Some(Admission::new(room, [alice.id, bob.id])),
    );
    for (room_id, delivery, text, audience) in [
        (room, "room", "public canary", vec![]),
        (room, "mentioned", "private canary", vec![bob.id]),
        (other_room, "room", "cross-room canary", vec![]),
    ] {
        let private = !audience.is_empty();
        let mentions = if private {
            json!([{"type":"participant","id":bob.id,"token":"bob-human"}])
        } else {
            json!([])
        };
        let event = append_event(&server.pool, NewEvent {
            room_id, request_id: Uuid::new_v4(), event_type: "message.created".into(),
            actor_id: alice.id, actor_role: "human".into(), actor_display_name: None,
            payload: json!({"text":text,"delivery":delivery,"mentions":mentions,"audienceIds":audience}),
            occurred_at: Utc::now(),
        }).await.unwrap();
        sqlx::query("INSERT INTO decisions(decision_id,room_id,status,title,summary,source_event_ids) VALUES ($1,$2,'active',$3,$3,$4)")
            .bind(Uuid::new_v4()).bind(room).bind(text).bind(vec![event.event_id])
            .execute(&server.pool).await.unwrap();
    }

    let req = submission(room);
    let (accepted, duplicate) =
        tokio::join!(store.reserve(&alice, &req), store.reserve(&alice, &req));
    let accepted = accepted.unwrap();
    let duplicate = duplicate.unwrap();
    assert_eq!(accepted.accepted, duplicate.accepted);
    assert_ne!(accepted.prompt.is_some(), duplicate.prompt.is_some());
    assert_eq!(
        store.reserve(&alice, &req).await.unwrap().accepted,
        accepted.accepted
    );
    assert!(matches!(
        store.reserve(&bob, &submission(room)).await,
        Err(Error::Busy)
    ));
    assert!(matches!(
        store.reserve(&human(), &submission(room)).await,
        Err(Error::Forbidden)
    ));
    assert!(matches!(
        store.reserve(&alice, &submission(other_room)).await,
        Err(Error::Forbidden)
    ));

    let task = Uuid::parse_str(accepted.accepted["taskId"].as_str().unwrap()).unwrap();
    let claim = store.claim().await.unwrap().unwrap();
    assert_eq!(claim.input["taskId"], json!(task));
    assert_eq!(claim.input["entries"].as_array().unwrap().len(), 2);
    assert_eq!(claim.input["entries"][0]["text"], "public canary");
    assert_eq!(claim.input["decisions"].as_array().unwrap().len(), 1);
    assert_eq!(claim.input["decisions"][0]["summary"], "public canary");
    assert_eq!(
        claim.input["entries"][1]["eventId"],
        accepted.accepted["triggerEventId"]
    );
    let mut result = json!({"profileVersion":PROFILE, "roomId":room, "taskId":task,
        "agentId":PI_AGENT_ID, "contextDigest":claim.input["contextDigest"],"status":"completed","text":"Pi result"});
    assert!(matches!(
        store.complete(task, Uuid::new_v4(), &result).await,
        Err(Error::Forbidden)
    ));
    let (published, replay) = tokio::join!(
        store.complete(task, claim.token, &result),
        store.complete(task, claim.token, &result)
    );
    let published = published.unwrap();
    let replay = replay.unwrap();
    assert_eq!(published.reply_id, replay.reply_id);
    assert_ne!(published.event.is_some(), replay.event.is_some());
    result["text"] = json!("changed reply");
    assert!(matches!(
        store.complete(task, claim.token, &result).await,
        Err(Error::Conflict)
    ));
    let events = events_after(&server.pool, room, 0).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.actor_id == PI_AGENT_ID)
            .count(),
        1
    );

    store.reserve(&bob, &submission(room)).await.unwrap();
    let next = store.claim().await.unwrap().unwrap();
    assert!(
        next.input["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["text"] == "Pi result")
    );
}

#[tokio::test]
async fn expired_authority_and_disabled_profile_never_publish() {
    let server = support::TestServer::start_isolated().await;
    let room = Uuid::new_v4();
    let alice = human();
    let request = submission(room);
    let disabled = TextTurnStore::new(server.pool.clone(), None);
    assert!(matches!(
        disabled.reserve(&alice, &request).await,
        Err(Error::Forbidden)
    ));
    let enabled = TextTurnStore::new(server.pool.clone(), Some(Admission::new(room, [alice.id])));
    enabled.reserve(&alice, &request).await.unwrap();
    let claim = enabled.claim().await.unwrap().unwrap();
    let task = Uuid::parse_str(claim.input["taskId"].as_str().unwrap()).unwrap();
    let result = json!({"profileVersion":PROFILE, "roomId":room,"taskId":task,
        "agentId":PI_AGENT_ID,"contextDigest":claim.input["contextDigest"],"status":"completed","text":"Pi result"});
    assert!(matches!(
        disabled.complete(task, claim.token, &result).await,
        Err(Error::Forbidden)
    ));
    sqlx::query("UPDATE room_text_turns SET expires_at=CURRENT_TIMESTAMP - interval '1 second'")
        .execute(&server.pool)
        .await
        .unwrap();
    assert!(matches!(
        enabled.complete(task, claim.token, &result).await,
        Err(Error::Expired)
    ));
    assert_eq!(events_after(&server.pool, room, 0).await.unwrap().len(), 1);
    assert!(enabled.reserve(&alice, &submission(room)).await.is_ok());
}
