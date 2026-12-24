#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_nabsctl");

fn cli(root: &Path) -> Command {
    let mut command = Command::new(BIN);
    command.args(["--output", "json", "--root"]).arg(root);
    command
}

fn run(root: &Path, args: &[&str]) -> Output {
    cli(root).args(args).output().unwrap()
}

fn result(output: Output) -> Value {
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(output.stderr.is_empty());
    serde_json::from_slice(&output.stdout).unwrap()
}

fn failure(output: Output, status: i32, code: &str) -> Value {
    assert_eq!(output.status.code(), Some(status));
    assert!(output.stdout.is_empty());
    let body: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(body["code"], code);
    body
}

fn target() -> (tempfile::TempDir, PathBuf) {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("deployment");
    (parent, root)
}

#[test]
fn plan_does_not_create_files_and_init_is_idempotent() {
    let (_parent, root) = target();
    let plan = result(run(&root, &["init", "--dry-run"]));
    assert_eq!(plan["action"], "would_create");
    assert_eq!(plan["channel"], "stable");
    assert!(plan["deployment_id"].is_null());
    assert!(!root.exists());
    failure(
        run(&root.join("nested"), &["init", "--dry-run"]),
        6,
        "invalid_config",
    );

    let created = result(run(&root, &["init"]));
    assert_eq!(created["action"], "created");
    let config_file = root.join("deployment.json");
    assert_eq!(
        fs::metadata(&root).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&config_file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let original = fs::read(&config_file).unwrap();

    let repeated = result(run(&root, &["init"]));
    assert_eq!(repeated["action"], "unchanged");
    assert_eq!(repeated["deployment_id"], created["deployment_id"]);
    assert_eq!(fs::read(config_file).unwrap(), original);
    let config = result(run(&root, &["config", "show"]));
    assert_eq!(config["deployment_id"], created["deployment_id"]);
    assert_eq!(config["profile"], "production");
    assert_eq!(config["channel"], "stable");
    assert_eq!(result(run(&root, &["config", "validate"]))["valid"], true);
    let platform = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    let status = result(run(&root, &["--platform-dir", platform, "status"]));
    assert_eq!(status["started"], false);
}

#[test]
fn milestone_and_channel_flags_are_gone() {
    let (_parent, root) = target();
    for flag in ["--profile", "--channel"] {
        let output = run(&root, &["init", flag, "demo"]);
        assert_eq!(output.status.code(), Some(2), "{flag}");
    }
    assert!(!root.exists());
    failure(run(&root, &["config", "validate"]), 7, "not_initialized");
    for removed in ["install", "release", "runtime-versions"] {
        assert_eq!(run(&root, &[removed]).status.code(), Some(2), "{removed}");
    }
}

#[test]
fn concurrent_initializations_agree_on_one_identity() {
    let (_parent, root) = target();
    let spawn = || {
        cli(&root)
            .arg("init")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let one = spawn();
    let two = spawn();
    let one = result(one.wait_with_output().unwrap());
    let two = result(two.wait_with_output().unwrap());
    assert_eq!(one["deployment_id"], two["deployment_id"]);
    assert_ne!(one["action"], two["action"]);
}

#[test]
fn unsafe_files_and_unrecognized_values_are_not_returned() {
    let (parent, root) = target();
    let sibling = parent.path().join("outside");
    fs::create_dir(&sibling).unwrap();
    symlink(&sibling, &root).unwrap();
    failure(run(&root, &["init"]), 6, "invalid_config");
    failure(run(&root.join("."), &["init"]), 6, "invalid_config");
    assert_eq!(fs::read_dir(sibling).unwrap().count(), 0);
    fs::remove_file(&root).unwrap();

    result(run(&root, &["init"]));
    let config_file = root.join("deployment.json");
    let mut malformed: Value = serde_json::from_slice(&fs::read(&config_file).unwrap()).unwrap();
    malformed["private_example"] = serde_json::json!("must-not-appear-in-output");
    fs::write(&config_file, malformed.to_string()).unwrap();
    let error = failure(run(&root, &["config", "show"]), 6, "invalid_config");
    assert!(!error.to_string().contains("must-not-appear"));
    assert!(!error.to_string().contains("private_example"));
    fs::set_permissions(&config_file, fs::Permissions::from_mode(0o644)).unwrap();
    let error = failure(run(&root, &["config", "show"]), 6, "invalid_config");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("private regular file")
    );
}

#[test]
fn doctor_uses_the_local_daemon_and_redacts_process_output() {
    let (parent, root) = target();
    result(run(&root, &["init"]));
    let docker = parent.path().join("docker");
    fs::write(
        &docker,
        "#!/bin/sh\n\
         case \"$1 $2 $3\" in\n\
           'compose version --short') exit 0 ;;\n\
           '--host unix:///var/run/docker.sock version')\n\
             test -z \"${DOCKER_CONTEXT-}${DOCKER_HOST-}\" || exit 2\n\
             if test -n \"${FAIL_DAEMON-}\"; then\n\
               printf '%s\\n' 'synthetic secret diagnostic' >&2\n\
               exit 1\n\
             fi ;;\n\
           *) exit 2 ;;\n\
         esac\n",
    )
    .unwrap();
    fs::set_permissions(docker, fs::Permissions::from_mode(0o700)).unwrap();
    let mut command = cli(&root);
    command
        .arg("doctor")
        .env("PATH", parent.path())
        .env("DOCKER_CONTEXT", "ignored")
        .env("DOCKER_HOST", "ignored");
    let healthy = result(command.output().unwrap());
    assert_eq!(healthy["local_docker"], "reachable");
    let error = failure(
        command.env("FAIL_DAEMON", "1").output().unwrap(),
        9,
        "docker_daemon_unavailable",
    );
    assert!(!error.to_string().contains("synthetic secret"));
}

#[test]
fn init_warns_and_doctor_refuses_when_docker_or_compose_is_too_old() {
    let (parent, root) = target();
    let docker = parent.path().join("docker");
    fs::write(
        &docker,
        "#!/bin/sh\n\
         case \"$1 $2 $3\" in\n\
           'compose version --short') echo \"$COMPOSE\" ;;\n\
           '--host unix:///var/run/docker.sock version') echo \"$ENGINE\" ;;\n\
           *) exit 2 ;;\n\
         esac\n",
    )
    .unwrap();
    fs::set_permissions(docker, fs::Permissions::from_mode(0o700)).unwrap();
    let with = |args: &[&str], compose: &str, engine: &str| {
        cli(&root)
            .args(args)
            .env("PATH", parent.path())
            .env("COMPOSE", compose)
            .env("ENGINE", engine)
            .output()
            .unwrap()
    };
    let warned = |output: Output, text: &str| {
        result(output)["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning.as_str().unwrap().contains(text))
    };
    let plan = with(&["init", "--dry-run"], "2.21.0", "24.0.7");
    assert!(warned(plan, "Docker Compose 2.21.0 is too old"));
    // The old engine does not stop init; a later one finds nothing to do.
    let created = with(&["init"], "2.22.0", "23.0.6");
    assert!(warned(created, "Docker Engine 23.0.6 is too old"));
    let again = result(with(&["init"], "2.22.0", "23.0.6"));
    assert_eq!(again["warnings"], serde_json::json!([]));

    failure(with(&["doctor"], "2.21.0", "24.0.7"), 9, "compose_too_old");
    failure(with(&["doctor"], "2.22.0", "23.0.6"), 9, "docker_too_old");
    result(with(&["doctor"], "v2.30.1", "29.1.0"));
}

#[test]
fn reset_works_only_on_deployments_created_disposable() {
    let (_parent, root) = target();
    result(run(&root, &["init"]));
    // Not disposable: refused with and without --yes, before anything is asked or touched.
    for args in [&["reset", "--yes"][..], &["reset"][..]] {
        failure(run(&root, args), 11, "reset_refused");
    }
    // --disposable cannot be added to an existing deployment.
    failure(
        run(&root, &["init", "--disposable"]),
        8,
        "deployment_conflict",
    );
    assert_eq!(result(run(&root, &["config", "show"]))["disposable"], false);

    let (_parent, demo) = target();
    assert_eq!(
        result(run(&demo, &["init", "--disposable"]))["disposable"],
        true
    );
    assert_eq!(result(run(&demo, &["init"]))["action"], "unchanged");
    assert_eq!(result(run(&demo, &["config", "show"]))["disposable"], true);
    // Without --yes the host name must be typed; a wrong answer deletes nothing.
    let mut child = cli(&demo)
        .args([
            "--platform-dir",
            concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
            "reset",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    writeln!(child.stdin.take().unwrap(), "not-the-host").unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(11));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.starts_with("This deletes every database"),
        "{stderr}"
    );
    let last = stderr.lines().last().unwrap();
    let error: Value = serde_json::from_str(&last[last.find('{').unwrap()..]).unwrap();
    assert_eq!(error["code"], "reset_refused");
}
