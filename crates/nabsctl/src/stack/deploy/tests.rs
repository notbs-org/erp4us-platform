use std::{collections::BTreeSet, fs, os::unix::fs::PermissionsExt, path::PathBuf};

use super::compose::generate;
use super::{Placement, RUN_SCRIPT, Settings, run};
use crate::stack::{InitOptions, env_value, init};

const COMPOSE: &str = include_str!("../../../../../compose.yaml");
const LOCK: &str = include_str!("../../../../../images.lock");

fn platform() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The names `nabsctl init` writes into compose.env with a generated value.
fn runtime() -> BTreeSet<String> {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("deployment");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    init(&root, &InitOptions::default()).unwrap();
    let env = fs::read_to_string(root.join("stack/compose.env")).unwrap();
    env.lines()
        .filter_map(|line| line.split_once('=').map(|(name, _)| name.trim().to_owned()))
        .filter(|name| !name.starts_with('#'))
        .filter(|name| {
            !["NABS_STATE", "NABS_HOST", "NABS_PORT", "NABS_LISTEN"].contains(&name.as_str())
        })
        .inspect(|name| assert!(env_value(&env, name).is_some()))
        .collect()
}

#[test]
fn deploy_compose_is_generated_from_compose_and_images_lock() {
    let generated = generate(COMPOSE, LOCK, &platform(), &runtime()).unwrap();
    let path = platform().join("deploy/compose.yaml");
    if std::env::var_os("NABS_WRITE_DEPLOY").is_some() {
        fs::write(&path, &generated).unwrap();
    }
    let committed = fs::read_to_string(&path).unwrap_or_default();
    assert!(
        committed == generated,
        "deploy/compose.yaml is not current; run NABS_WRITE_DEPLOY=1 cargo test -p nabsctl deploy_compose"
    );
}

/// With its pin in images.lock, nabs-init runs the published image; without one, or with an
/// empty one, the platform builds it from the repository.
#[test]
fn deploy_compose_runs_the_pinned_init_image() {
    let runtime = runtime();
    let image = format!(
        "ghcr.io/notbs-org/nabs-init:{}@sha256:{}",
        "c".repeat(40),
        "d".repeat(64)
    );
    let unpinned: String = LOCK
        .lines()
        .filter(|line| !line.starts_with("nabs-init="))
        .map(|line| format!("{line}\n"))
        .collect();
    let init = |lock: &str| {
        let text = generate(COMPOSE, lock, &platform(), &runtime).unwrap();
        let document: yaml_serde::Value = yaml_serde::from_str(&text).unwrap();
        document["services"]["nabs-init"].clone()
    };
    let pinned = init(&format!("{unpinned}nabs-init={image}\n"));
    assert_eq!(pinned["image"].as_str(), Some(image.as_str()));
    assert!(pinned.get("build").is_none() && pinned.get("pull_policy").is_none());
    for lock in [unpinned.clone(), format!("{unpinned}nabs-init=\n")] {
        let built = init(&lock);
        assert!(built.get("image").is_none());
        assert_eq!(
            built["build"]["dockerfile"].as_str(),
            Some("deploy/Dockerfile")
        );
    }
}

fn deployment() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("deployment");
    let config = parent.path().join("config");
    for volume in ["config-a-etc-nabs", "config-a-opt-nabs", "config-b-themes"] {
        fs::create_dir_all(config.join(volume)).unwrap();
    }
    (parent, root, config)
}

fn placements() -> Vec<Placement> {
    vec![
        Placement::file("config-a-etc-nabs/identity-policy.json=stack:identity-policy.json").unwrap(),
        Placement::file("config-a-etc-nabs/entity-owners.json=platform:infrastructure/local-services/documents-entity-owners.json").unwrap(),
        Placement::tree("config-b-themes=platform:infrastructure/keycloak/themes/nabs-v1").unwrap(),
        Placement::dir("config-a-etc-nabs/principals").unwrap(),
        Placement::env("config-a-opt-nabs=MONGO_ROOT_PASSWORD,NABS_ORIGIN").unwrap(),
    ]
}

fn settings(password: Option<&str>) -> Settings {
    Settings {
        host: "erp.example.com".to_owned(),
        port: 443,
        admin_password: password.map(str::to_owned),
    }
}

#[test]
fn deploy_init_creates_the_secrets_once_and_places_every_file() {
    let (_parent, root, config) = deployment();
    let platform = platform();
    let created = run(
        &root,
        &platform,
        &config,
        &settings(Some("first-password-1")),
        &placements(),
    )
    .unwrap();
    assert_eq!(created.action, "created");
    assert_eq!(created.url, "https://erp.example.com");
    let stack = root.join("stack");
    let env = fs::read_to_string(stack.join("compose.env")).unwrap();
    let realm = fs::read_to_string(stack.join("secrets/keycloak-realm.json")).unwrap();
    assert!(realm.contains("\"value\": \"first-password-1\""));
    assert!(realm.contains("\"temporary\": true"));
    assert!(realm.contains("\"UPDATE_PASSWORD\""));
    let models: serde_json::Value =
        serde_json::from_slice(&fs::read(stack.join("workspace-models.json")).unwrap()).unwrap();
    assert!(models.get("model").is_none(), "the assistant has no model");
    assert!(models.get("documents").is_some());
    assert_eq!(
        fs::read(config.join("config-a-etc-nabs/identity-policy.json")).unwrap(),
        fs::read(stack.join("identity-policy.json")).unwrap()
    );
    assert!(
        config
            .join("config-a-etc-nabs/entity-owners.json")
            .is_file()
    );
    assert!(config.join("config-a-etc-nabs/principals").is_dir());
    assert!(
        config
            .join("config-b-themes/login/theme.properties")
            .is_file()
    );
    let values = fs::read_to_string(config.join("config-a-opt-nabs/env")).unwrap();
    let password = env_value(&env, "MONGO_ROOT_PASSWORD").unwrap();
    assert!(values.contains(&format!("MONGO_ROOT_PASSWORD='{password}'\n")));
    assert!(values.contains("NABS_ORIGIN='https://erp.example.com'\n"));
    assert!(
        !values.contains("KEYCLOAK_ADMIN_PASSWORD"),
        "only the service's own values"
    );
    assert!(stack.join("workspace-purchasing.json").is_file());

    // Every later start keeps the secrets; the first password is no longer needed.
    let again = run(&root, &platform, &config, &settings(None), &placements()).unwrap();
    assert_eq!(again.action, "unchanged");
    assert_eq!(fs::read_to_string(stack.join("compose.env")).unwrap(), env);
    assert_eq!(
        fs::read_to_string(config.join("config-a-opt-nabs/env")).unwrap(),
        values
    );

    let mut moved = settings(None);
    moved.host = "other.example.com".to_owned();
    let refused = run(&root, &platform, &config, &moved, &placements()).unwrap_err();
    assert!(refused.to_string().contains("cannot change"), "{refused}");
    assert_eq!(fs::read_to_string(stack.join("compose.env")).unwrap(), env);
}

#[test]
fn deploy_init_needs_a_first_password_and_the_mounted_volumes() {
    let (_parent, root, config) = deployment();
    let platform = platform();
    for password in [None, Some("short"), Some("admin")] {
        let refused = run(
            &root,
            &platform,
            &config,
            &settings(password),
            &placements(),
        )
        .unwrap_err();
        assert!(
            refused.to_string().contains("NABS_ADMIN_PASSWORD"),
            "{refused}"
        );
        assert!(!root.join("stack").exists());
    }
    let missing = [Placement::env("config-z-opt-nabs=MONGO_ROOT_PASSWORD").unwrap()];
    let refused = run(
        &root,
        &platform,
        &config,
        &settings(Some("first-password-1")),
        &missing,
    )
    .unwrap_err();
    assert!(refused.to_string().contains("not mounted"), "{refused}");
    for invalid in [
        "../x/y=stack:compose.env",
        "v/a=stack:../x",
        "v/a=/etc/passwd",
        "v=stack:x",
    ] {
        assert!(Placement::file(invalid).is_err(), "{invalid}");
    }
    assert!(Placement::env("v=lower").is_err());
}

#[test]
fn run_script_substitutes_only_the_generated_values() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("run.sh"), RUN_SCRIPT).unwrap();
    fs::write(
        dir.path().join("env"),
        "NABS_NAMES='SECRET ORIGIN'\nSECRET='a1b2'\nORIGIN='https://erp.example.com'\n",
    )
    .unwrap();
    let output = std::process::Command::new("/bin/sh")
        .arg(dir.path().join("run.sh"))
        .args([
            "/bin/sh",
            "-c",
            "printf '%s|' \"$@\" \"$URI\" \"$PLAIN\" \"${SECRET-unset}\"",
            "sh",
        ])
        .args([
            "--hostname=[[ORIGIN]]",
            "x[[SECRET]]y[[SECRET]]",
            "[[OTHER]]",
            "$${SECRET} two",
        ])
        .env("URI", "mongodb://app:[[SECRET]]@mongo")
        .env("PLAIN", "[[SECRET]]")
        .env("NABS_EXPAND", "URI")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "--hostname=https://erp.example.com|xa1b2ya1b2|[[OTHER]]|$${SECRET} two|mongodb://app:a1b2@mongo|[[SECRET]]|unset|"
    );
}

/// What a platform reads from the generated file: no host paths, no secrets, pinned images,
/// only the proxy published and on loopback by default, everything after nabs-init.
#[test]
fn deploy_compose_needs_no_host_files_and_holds_no_secrets() {
    let text = fs::read_to_string(platform().join("deploy/compose.yaml")).unwrap();
    let document: yaml_serde::Value = yaml_serde::from_str(&text).unwrap();
    let declared: BTreeSet<&str> = document["volumes"]
        .as_mapping()
        .unwrap()
        .keys()
        .map(|key| key.as_str().unwrap())
        .collect();
    let runtime = runtime();
    let mut lock: BTreeSet<String> = LOCK
        .lines()
        .filter(|line| !line.starts_with('#') && !line.starts_with("diagnostics="))
        .filter_map(|line| line.split_once('=').map(|(_, image)| image.to_owned()))
        .collect();
    for (name, service) in document["services"].as_mapping().unwrap() {
        let name = name.as_str().unwrap();
        assert!(
            !name.starts_with("model-"),
            "no model service, no test model: {name}"
        );
        let service = service.as_mapping().unwrap();
        for volume in service
            .get("volumes")
            .and_then(|v| v.as_sequence())
            .into_iter()
            .flatten()
        {
            let source = volume.as_str().unwrap().split(':').next().unwrap();
            assert!(declared.contains(source), "{name} mounts {source}");
        }
        if name == "nabs-init" {
            // The pinned init image, or until there is one, a build from this repository.
            match service.get("image").and_then(|image| image.as_str()) {
                Some(image) => assert!(lock.remove(image), "nabs-init: {image}"),
                None => assert!(service.contains_key("build")),
            }
            continue;
        }
        let image = service["image"].as_str().unwrap();
        assert!(
            image.contains("@sha256:") && !image.contains('$'),
            "{name}: {image}"
        );
        lock.remove(image);
        assert!(service["depends_on"].get("nabs-init").is_some(), "{name}");
        assert_eq!(service.contains_key("ports"), name == "proxy", "{name}");
    }
    assert!(
        lock.is_empty(),
        "images.lock images not in the deploy file: {lock:?}"
    );
    for port in document["services"]["proxy"]["ports"]
        .as_sequence()
        .unwrap()
    {
        assert!(
            port.as_str()
                .unwrap()
                .starts_with("${NABS_LISTEN:-127.0.0.1}:")
        );
    }
    let mut asked = BTreeSet::new();
    let mut rest = text.as_str();
    while let Some(index) = rest.find('$') {
        rest = &rest[index..];
        if let Some(after) = rest.strip_prefix("$$") {
            rest = after;
            continue;
        }
        if let Some(after) = rest.strip_prefix("${") {
            let name: String = after
                .chars()
                .take_while(|char| char.is_ascii_alphanumeric() || *char == '_')
                .collect();
            asked.insert(name);
        }
        rest = &rest[1..];
    }
    let expected: BTreeSet<String> = [
        "NABS_ADMIN_PASSWORD",
        "NABS_HOST",
        "NABS_HTTPS_PORT",
        "NABS_HTTP_PORT",
        "NABS_LISTEN",
        "NABS_PORT",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(asked, expected, "the platform asks only for these settings");
    assert!(runtime.iter().all(|name| !expected.contains(name)));
    assert!(!text.contains("NABS_STATE") && !text.contains(" ./"));
    for name in &runtime {
        assert!(
            !text.contains(&format!("{{{name}")),
            "{name} must come from run.sh"
        );
    }
}
