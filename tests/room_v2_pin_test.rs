use std::{fs, path::Path};

use jsonschema::Resource;
use serde_json::Value;
use sha2::{Digest, Sha256};

const ROOM_V2_LOCK_SHA256: &str =
    "cd703f54acaa7f209e6bdbe9bfdaf7b5ed019bd5c5112e7e89976a82df1aaf3d";

fn load_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn room_v2_pin_has_verified_release_provenance_and_payload() {
    let contracts = Path::new(env!("CARGO_MANIFEST_DIR")).join("contracts");
    let release = contracts.join("n2n.room.v2");
    let lock_bytes = fs::read(release.join("lock.json")).unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(&lock_bytes)),
        ROOM_V2_LOCK_SHA256
    );
    let lock: Value = serde_json::from_slice(&lock_bytes).unwrap();
    assert_eq!(lock["tag"], "n2n-room-v2.0.0");
    assert_eq!(lock["commit"], "dc62294477dbcb0dfc6ad671911db7269d59c08a");
    assert_eq!(
        lock["archiveSha256"],
        "a0fd477d00fff69431556adf51993b86c1ee00629cc43122d11f0ba3751be1f9"
    );
    for (path, digest) in lock["files"].as_object().unwrap() {
        let bytes = fs::read(release.join(path)).unwrap();
        assert_eq!(
            format!("{:x}", Sha256::digest(bytes)),
            digest.as_str().unwrap(),
            "{path}"
        );
    }

    let retained = contracts.join("n2n.room.v1");
    let schemas = [
        retained.join("schemas/envelope.schema.json"),
        retained.join("schemas/rpc.schema.json"),
        retained.join("schemas/room-event.schema.json"),
        release.join("schemas/room-v2/envelope.schema.json"),
        release.join("schemas/room-v2/rpc.schema.json"),
    ];
    let resources = schemas.iter().map(|path| {
        let schema = load_json(path);
        let id = schema["$id"].as_str().unwrap().to_owned();
        (id, Resource::from_contents(schema))
    });
    let event_schema = load_json(&release.join("schemas/room-v2/room-event.schema.json"));
    let validator = jsonschema::draft202012::options()
        .should_validate_formats(true)
        .with_resources(resources)
        .build(&event_schema)
        .unwrap();
    let retained_event = retained.join("fixtures/events/valid/agent-task-summary-succeeded.json");
    validator.validate(&load_json(&retained_event)).unwrap();
    for (kind, expected) in [("valid", true), ("invalid", false)] {
        let fixtures = release.join("fixtures/room-v2/events").join(kind);
        for fixture in fs::read_dir(fixtures).unwrap() {
            let path = fixture.unwrap().path();
            let event = load_json(&path);
            assert_eq!(validator.is_valid(&event), expected, "{}", path.display());
        }
    }
}
