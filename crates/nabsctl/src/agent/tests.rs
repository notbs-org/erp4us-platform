use std::{
    io::Write,
    net::Shutdown,
    os::unix::{fs::PermissionsExt, net::UnixStream},
};

use super::*;
use crate::{
    config::{Channel, DeploymentConfig, Profile},
    stack::{InitOptions, init},
};

const PLATFORM: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

fn deployment() -> (tempfile::TempDir, PathBuf) {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("deployment");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, Permissions::from_mode(0o700)).unwrap();
    DeploymentConfig::init(&root, Profile::Production, Channel::Stable, false, false).unwrap();
    init(&root, &InitOptions::default()).unwrap();
    (parent, root)
}

fn ask(socket: &Path, request: &str) -> Value {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    stream.shutdown(Shutdown::Write).unwrap();
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).unwrap();
    serde_json::from_slice(&reply).unwrap()
}

#[test]
fn update_owns_access_through_recovery_and_respects_a_manual_hold() {
    use stack::maintenance::{Maintenance, Update};
    let (_parent, root) = deployment();
    let stack = Stack::open(&root, Path::new(PLATFORM)).unwrap();
    let switch = Maintenance::open(&stack).unwrap();
    let begin = || Update::begin(&stack, "operator".into(), &[]).unwrap();
    let update = begin();
    assert!(switch.status().unwrap().is_some());
    assert!(switch.lock().is_err());
    update.finish(None).unwrap();
    assert!(switch.status().unwrap().is_none());
    begin().finish(Some("Rolled back")).unwrap();
    let held = switch.status().unwrap().unwrap().notice;
    assert_eq!(held.reason, "Rolled back");
    begin().finish(None).unwrap();
    assert_eq!(
        switch.status().unwrap().unwrap().notice.revision,
        held.revision
    );
}

#[test]
fn the_agent_lists_releases_and_refuses_foreign_or_malformed_requests_without_docker() {
    let (_parent, root) = deployment();
    let socket = root.join("stack/agent").join(SOCKET);
    let uid = stack::operator_uid();
    std::thread::spawn({
        let root = root.clone();
        move || {
            eprintln!(
                "serve: {:?}",
                listen(&root, Path::new(PLATFORM), uid, false)
            )
        }
    });
    let started = Instant::now();
    while !socket.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "agent did not listen"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        fs::metadata(root.join("stack/agent"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o711
    );

    // Without selected profiles only the core services are offered.
    let releases = ask(&socket, r#"{"operation":"releases"}"#);
    let services = releases["services"].as_array().unwrap();
    let ids: Vec<_> = services
        .iter()
        .map(|row| row["service_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["master-data", "registry", "documents", "ui"]);
    assert_eq!(releases["history"], json!([]));
    assert_eq!(releases["available_release"], Value::Null);
    let components = releases["components"].as_array().unwrap();
    assert!(components.contains(&json!({"id": "nats", "version": "2.12.15"})));
    assert!(
        components
            .iter()
            .any(|component| component["id"] == "mongodb")
    );
    for row in services {
        assert_eq!(row["previous"], Value::Null);
        assert!(row.as_object().unwrap().contains_key("available"));
    }

    let foreign = json!({"operation": "snapshot", "target": {
        "deployment_id": Uuid::from_u128(7), "service_id": "master-data"}});
    assert_eq!(
        ask(&socket, &foreign.to_string()),
        json!({"state": "not_started", "reason": "target_denied"})
    );
    // A whole-stack update needs a newer release the agent found itself, and a confirmation.
    let deployment = Stack::open(&root, Path::new(PLATFORM))
        .unwrap()
        .deployment_id;
    let maintenance = |change: Value| {
        ask(
            &socket,
            &json!({"operation":"maintenance","actor_id":Uuid::from_u128(9),
            "change":change,"expires_at_unix_ms":unix_ms().unwrap()+15_000})
            .to_string(),
        )
    };
    let on = json!({"deployment_id":deployment, "on":true,"reason":"Restore"});
    assert_eq!(maintenance(on.clone()), json!({"on":true}));
    let off = json!({"deployment_id":deployment, "on":false, "revision":
        serde_json::from_slice::<Value>(&fs::read(root.join("stack/maintenance/on.json")).unwrap()).unwrap()["revision"]});
    assert_eq!(maintenance(off.clone()), json!({"on":false}));
    assert_eq!(maintenance(on), json!({"on":true}));
    assert_eq!(maintenance(off)["reason"], "state_changed");
    let plan = json!({"operation": "release_plan", "deployment_id": deployment,
                      "release": "2099.1.1.1"});
    assert_eq!(
        ask(&socket, &plan.to_string()),
        json!({"state": "not_started", "reason": "no_change"})
    );
    let foreign = json!({"operation": "release_plan", "deployment_id": Uuid::from_u128(7),
                         "release": "2099.1.1.1"});
    assert_eq!(
        ask(&socket, &foreign.to_string()),
        json!({"state": "not_started", "reason": "target_denied"})
    );
    let unconfirmed = json!({"operation": "update_release", "actor_id": Uuid::from_u128(9),
                             "deployment_id": deployment, "release": "2099.1.1.1",
                             "confirm_update": false});
    assert_eq!(
        ask(&socket, &unconfirmed.to_string()),
        json!({"state": "not_started", "reason": "confirmation_required"})
    );
    let confirmed = json!({"operation": "update_release", "actor_id": Uuid::from_u128(9),
                           "deployment_id": deployment, "release": "2099.1.1.1",
                           "confirm_update": true});
    assert_eq!(
        ask(&socket, &confirmed.to_string()),
        json!({"state": "not_started", "reason": "no_change"})
    );
    for invalid in [
        "not json".to_owned(),
        json!({"operation": "restart_all"}).to_string(),
        json!({"operation": "releases", "command": "rm"}).to_string(),
        " ".repeat(MAX_REQUEST + 1),
    ] {
        assert_eq!(
            ask(&socket, &invalid),
            json!({"state": "not_started", "reason": "invalid_request"}),
            "{invalid}"
        );
    }
}

#[test]
fn only_offered_services_of_running_profiles_and_valid_previews_are_accepted() {
    let mut selection: Selection = serde_json::from_value(json!({
        "images": {}, "build": false, "profiles": ["sales", "diagnostics"]
    }))
    .unwrap();
    let offered_now: Vec<_> = offered(&selection).collect();
    assert_eq!(
        offered_now,
        ["master-data", "registry", "documents", "ui", "sales"]
    );
    selection.profiles.clear();
    assert!(!offered(&selection).any(|service| service == "sales"));

    let now = 1_000_000;
    assert!(valid_at(now + PREVIEW_MS, now));
    assert!(!valid_at(now, now));
    assert!(!valid_at(now + PREVIEW_MS + 1, now));

    let lines = b"{\"ID\":\"a\",\"State\":\"running\"}\n{\"ID\":\"b\",\"State\":\"exited\"}\n";
    assert_eq!(containers(lines).unwrap().len(), 2);
    assert_eq!(containers(b"[{\"ID\":\"a\"}]").unwrap().len(), 1);
    assert!(containers(b"").unwrap().is_empty());

    let (_parent, root) = deployment();
    let stack = Stack::open(&root, Path::new(PLATFORM)).unwrap();
    for index in 0..MAX_HISTORY + 2 {
        record(
            &stack,
            Record {
                at_unix_ms: index as u64,
                actor_id: Uuid::from_u128(1),
                service_id: "sales".into(),
                operation: Operation::Update,
                change: None,
                outcome: Reason::UpdateVerified,
            },
        );
    }
    let kept = history(&stack);
    assert_eq!(kept.len(), MAX_HISTORY);
    assert_eq!(kept[0].at_unix_ms, MAX_HISTORY as u64 + 1);
    assert_eq!(
        fs::metadata(stack.dir.join(HISTORY))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    assert_eq!(
        serde_json::to_value(Reason::RolledBack.reply()).unwrap(),
        json!({"state": "rolled_back", "reason": "rolled_back"})
    );
}
