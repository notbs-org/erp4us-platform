use std::os::unix::fs::PermissionsExt;

use serde_json::Value;

use super::*;

const LOCK: &str = include_str!("../../../../images.lock");

fn root() -> (tempfile::TempDir, PathBuf) {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("deployment");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    (parent, root)
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn hosts_follow_the_workspace_origin_rule() {
    for host in ["nabs.localhost", "nabs.example.com", "a-1.b2.test"] {
        assert!(valid_host(host), "{host}");
    }
    for host in [
        "localhost",
        "Erp.example.com",
        "-nabs.example.com",
        "nabs..example.com",
        "nabs.example.com.",
        "nabs.example.1com",
        "nabs_1.example.com",
        "127.0.0.1",
    ] {
        assert!(!valid_host(host), "{host}");
    }
}

#[test]
fn committed_lock_lists_every_image_and_pins_keycloak() {
    let lock = parse_lock(LOCK).unwrap();
    assert!(IMAGES.iter().all(|(name, _, _)| lock.contains_key(name)));
    assert!(lock["keycloak"].as_deref().is_some_and(valid_reference));
}

#[test]
fn lock_rejects_tags_unknown_and_duplicate_images() {
    let all = |extra: &str| {
        let mut text = IMAGES
            .iter()
            .map(|(name, _, _)| format!("{name}=\n"))
            .collect::<String>();
        text.push_str(extra);
        text
    };
    let digest = "a".repeat(64);
    let pinned = format!("ghcr.io/notbs-org/x@sha256:{digest}");
    assert!(parse_lock(&all("")).is_ok());
    assert!(parse_lock(&all("ui=x\n")).is_err());
    assert!(parse_lock(&all("unknown=\n")).is_err());
    assert!(parse_lock(&all(&format!("ui={pinned}\n"))).is_err());
    let replaced = all("").replace("ui=\n", &format!("ui={pinned}\n"));
    assert_eq!(parse_lock(&replaced).unwrap()["ui"], Some(pinned.clone()));
    let tagged = all("").replace("ui=\n", "ui=ghcr.io/notbs-org/x:latest\n");
    assert!(parse_lock(&tagged).is_err());
    assert!(parse_lock("ui=\n").is_err());
    // The deploy file's own images are optional, once at most.
    let deploy = all(&format!("nabs-init={pinned}\n"));
    assert_eq!(
        parse_lock(&deploy).unwrap()["nabs-init"],
        Some(pinned.clone())
    );
    assert!(parse_lock(&format!("{deploy}nabs-init=\n")).is_err());
}

#[test]
fn init_writes_a_private_complete_stack_once() {
    let (_parent, root) = root();
    let created = init(&root, &InitOptions::default()).unwrap();
    assert_eq!(created.action, "created");
    assert_eq!(created.url, "https://nabs.localhost");
    let dir = root.join(STATE);
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&dir.join("secrets")), 0o700);
    for private in ["compose.env", "admin-password", "install.json"] {
        assert_eq!(mode(&dir.join(private)), 0o600, "{private}");
    }
    let env = fs::read_to_string(dir.join("compose.env")).unwrap();
    for name in generate_names() {
        let line = env
            .lines()
            .find(|line| line.starts_with(&format!("{name}=")))
            .unwrap_or_else(|| panic!("{name} missing"));
        assert_eq!(line.len(), name.len() + 1 + 64, "{name}");
    }
    assert!(env.contains("NABS_ORIGIN=https://nabs.localhost\n"));
    assert!(env.contains("NABS_LISTEN=127.0.0.1\n"));

    let install: Install =
        serde_json::from_slice(&fs::read(dir.join("install.json")).unwrap()).unwrap();
    let policy: Value =
        serde_json::from_slice(&fs::read(dir.join("identity-policy.json")).unwrap()).unwrap();
    assert_eq!(policy["issuer"], "https://nabs.localhost/realms/nabs");
    assert_eq!(policy["audience"], AUDIENCE);
    assert_eq!(
        policy["principals_file"],
        "/etc/nabs/principals/principals.json"
    );
    let admin = &policy["principals"][install.admin_subject.to_string()];
    let permissions = admin["grants"][0]["permissions"].as_array().unwrap();
    for needed in [
        "master-data.article.register",
        "documents.upload",
        "sales.quotation.issue",
        "procurement.purchase-order.issue",
        "inventory.purchase-receipt.post",
        "sales.order.dispatch",
    ] {
        assert!(permissions.iter().any(|p| p == needed), "{needed}");
    }
    assert_eq!(fs::read(dir.join("secrets/mail.json")).unwrap(), b"");
    let analysis: Value =
        serde_json::from_slice(&fs::read(dir.join("mail-analysis.json")).unwrap()).unwrap();
    assert_eq!(analysis["model"], "fast");
    assert_eq!(analysis["endpoint"]["connect_host"], "model-gateway");
    let embedding: Value =
        serde_json::from_slice(&fs::read(dir.join("embedding.json")).unwrap()).unwrap();
    assert_eq!(embedding["model"], "embedding");
    assert_eq!(embedding["endpoint"], analysis["endpoint"]);
    // Documents learns the vector size unless compose.env names it.
    assert!(embedding.get("dimensions").is_none());
    let mut env = fs::read_to_string(dir.join("compose.env")).unwrap();
    env.push_str("NABS_EMBEDDING_DIMENSIONS=1536\n");
    fs::write(dir.join("compose.env"), &env).unwrap();
    generate::keys(&dir).unwrap();
    let sized: Value =
        serde_json::from_slice(&fs::read(dir.join("embedding.json")).unwrap()).unwrap();
    assert_eq!(sized["dimensions"], 1536);
    fs::write(dir.join("compose.env"), env.replace("=1536", "=many")).unwrap();
    assert!(matches!(generate::keys(&dir), Err(StackError::Refused(_))));
    fs::write(dir.join("compose.env"), env.replace("=1536", "=")).unwrap();
    // No model until the operator configures a provider: the assistant is off.
    let models = || -> Value {
        serde_json::from_slice(&fs::read(dir.join("workspace-models.json")).unwrap()).unwrap()
    };
    assert!(models().get("model").is_none());
    assert_eq!(models()["documents"], "127.0.0.1:8100");
    assert!(!generate::model_settings(&dir, install.company, false).unwrap());
    // A provider brings the model settings; edits stay.
    assert!(!generate::model_settings(&dir, install.company, true).unwrap());
    assert_eq!(models()["model"]["routes"]["assistant"], "assistant");
    // The defaults of an early file grow; an edited value stays.
    let current = models();
    let mut early = current.clone();
    early["model"]["calls_per_minute"] = Value::from(12);
    early["model"]["assistant"] = serde_json::json!(
        {"limits": {"max_request_tokens": 36864, "session_token_limit": 262_144}});
    for profile in ["assistant", "reasoning"] {
        early["model"]["profiles"][profile]["openai"]["max_input_tokens"] = Value::from(8192);
    }
    fs::write(dir.join("workspace-models.json"), early.to_string()).unwrap();
    assert!(!generate::model_settings(&dir, install.company, true).unwrap());
    assert_eq!(models(), current);
    let mut edited = models();
    edited["model"]["calls_per_minute"] = Value::from(3);
    fs::write(dir.join("workspace-models.json"), edited.to_string()).unwrap();
    assert!(!generate::model_settings(&dir, install.company, true).unwrap());
    assert_eq!(models()["model"]["calls_per_minute"], 3);
    // A file from before several companies could share the models keeps its company.
    let own = install.company.organization.to_string();
    let mut single = models();
    single["model"]["scope"] =
        serde_json::json!({"tenant": install.company.tenant, "organization": own});
    fs::write(dir.join("workspace-models.json"), single.to_string()).unwrap();
    assert!(!generate::model_settings(&dir, install.company, true).unwrap());
    assert_eq!(
        models()["model"]["scope"],
        serde_json::json!({"tenant": install.company.tenant, "organizations": [own]})
    );
    // The demo's other companies share the one configuration, once.
    let others = [DEMO_SECOND_ORGANIZATION, DEMO_THIRD_ORGANIZATION];
    assert!(generate::share_models(&dir, &others).unwrap());
    assert!(!generate::share_models(&dir, &others).unwrap());
    assert_eq!(
        models()["model"]["scope"]["organizations"],
        serde_json::json!([own, others[0], others[1]])
    );
    // Without the provider again they go, once, and the file stays readable by the services.
    assert!(generate::model_settings(&dir, install.company, false).unwrap());
    assert!(!generate::model_settings(&dir, install.company, false).unwrap());
    assert!(models().get("model").is_none());
    assert!(!generate::share_models(&dir, &others).unwrap());
    assert_eq!(mode(&dir.join("workspace-models.json")), 0o644);
    assert_eq!(mode(&dir.join("mail-analysis.json")), 0o644);
    // An installation from before the mail analysis gets it; an edited one stays.
    fs::remove_file(dir.join("mail-analysis.json")).unwrap();
    generate::keys(&dir).unwrap();
    let again: Value =
        serde_json::from_slice(&fs::read(dir.join("mail-analysis.json")).unwrap()).unwrap();
    assert_eq!(again, analysis);
    fs::write(dir.join("mail-analysis.json"), b"{}").unwrap();
    generate::keys(&dir).unwrap();
    assert_eq!(fs::read(dir.join("mail-analysis.json")).unwrap(), b"{}");
    for name in ["documents-mail.key", "procurement-intake.key"] {
        let key = dir.join("secrets").join(name);
        assert_eq!(fs::read(&key).unwrap().len(), 32);
        let before = fs::read(&key).unwrap();
        generate::keys(&dir).unwrap();
        assert_eq!(fs::read(&key).unwrap(), before, "an existing key stays");
        fs::remove_file(&key).unwrap();
        generate::keys(&dir).unwrap();
        assert_eq!(fs::read(&key).unwrap().len(), 32);
    }

    let realm: Value =
        serde_json::from_slice(&fs::read(dir.join("secrets/keycloak-realm.json")).unwrap())
            .unwrap();
    let password = fs::read_to_string(dir.join("admin-password")).unwrap();
    let user = &realm["users"][0];
    assert_eq!(user["id"], install.admin_subject.to_string());
    assert_eq!(user["credentials"][0]["value"], password.trim());
    assert_eq!(user["credentials"][0]["temporary"], true);
    assert_eq!(
        user["requiredActions"],
        serde_json::json!(["UPDATE_PASSWORD"])
    );
    let client = &realm["clients"][0];
    assert_eq!(client["clientId"], CLIENT);
    assert_eq!(client["publicClient"], true);
    assert_eq!(client["directAccessGrantsEnabled"], false);
    assert_eq!(
        client["redirectUris"][0],
        "https://nabs.localhost/auth/callback"
    );
    let oidc: Value =
        serde_json::from_slice(&fs::read(dir.join("demo-oidc.json")).unwrap()).unwrap();
    assert_eq!(oidc["workspaceOrigin"], "https://nabs.localhost");

    let site = fs::read_to_string(dir.join("tls/site.pem")).unwrap();
    assert_eq!(site.matches("BEGIN CERTIFICATE").count(), 2);
    assert!(
        fs::read_to_string(dir.join("secrets/site.key"))
            .unwrap()
            .contains("PRIVATE KEY")
    );
    assert!(!dir.join("tls/ca.key").exists());

    let before = fs::read(dir.join("compose.env")).unwrap();
    let again = init(&root, &InitOptions::default()).unwrap();
    assert_eq!(again.action, "unchanged");
    assert_eq!(fs::read(dir.join("compose.env")).unwrap(), before);
    let other = InitOptions {
        host: Some("nabs.example.com".to_owned()),
        ..InitOptions::default()
    };
    assert!(matches!(init(&root, &other), Err(StackError::Conflict(_))));
    assert_eq!(
        fs::read_dir(&root).unwrap().count(),
        1,
        "no temporary directories remain"
    );
}

#[test]
fn certificates_are_reported_30_days_before_they_expire_and_renewed_under_a_new_ca() {
    let (_parent, root) = root();
    init(&root, &InitOptions::default()).unwrap();
    let dir = root.join(STATE);
    let read = |name: &str| fs::read_to_string(dir.join(name)).unwrap();
    let now = OffsetDateTime::now_utc();
    let names = |days: i64| -> Vec<(&str, bool)> {
        generate::expiring(&dir, now + time::Duration::days(days))
            .iter()
            .map(|certificate| (certificate.name, certificate.expired))
            .collect()
    };
    assert!(names(794).is_empty());
    assert_eq!(names(796), [("site", false), ("model gateway", false)]);
    assert_eq!(names(826), [("site", true), ("model gateway", true)]);

    let files = [
        "tls/ca.pem",
        "tls/site.pem",
        "tls/model-gateway.pem",
        "secrets/site.key",
        "secrets/model-gateway-tls.key",
    ];
    let before = files.map(read);
    assert!(!generate::renew(&dir, "nabs.localhost").unwrap());
    for (name, old) in files.iter().zip(&before) {
        assert_ne!(read(name), *old, "{name}");
        assert_eq!(mode(&dir.join(name)), 0o644, "{name}");
    }
    assert!(read("tls/site.pem").ends_with(&read("tls/ca.pem")));

    // A renewal that stopped halfway is not taken for the operator's own certificate.
    fs::write(dir.join("tls/ca.pem"), &before[0]).unwrap();
    assert!(!generate::renew(&dir, "nabs.localhost").unwrap());
    assert!(read("tls/site.pem").ends_with(&read("tls/ca.pem")));

    // The operator's own site certificate stays; the gateway's is still renewed.
    let own = rcgen::generate_simple_self_signed(["nabs.localhost".to_owned()]).unwrap();
    fs::write(dir.join("tls/site.pem"), own.cert.pem()).unwrap();
    let key = read("secrets/site.key");
    let gateway = read("tls/model-gateway.pem");
    assert!(generate::renew(&dir, "nabs.localhost").unwrap());
    assert_eq!(read("tls/site.pem"), own.cert.pem());
    assert_eq!(read("secrets/site.key"), key);
    assert_ne!(read("tls/model-gateway.pem"), gateway);
}

#[test]
fn every_installation_has_its_own_company_and_an_older_one_keeps_the_shared_ids() {
    let companies = [(); 2].map(|()| {
        let (_parent, root) = root();
        init(&root, &InitOptions::default()).unwrap();
        let dir = root.join(STATE);
        let Install {
            company,
            admin_subject,
            ..
        } = read_install(&dir).unwrap().unwrap();
        let json = |name: &str| -> Value {
            serde_json::from_slice(&fs::read(dir.join(name)).unwrap()).unwrap()
        };
        let tenant = company.tenant.to_string();
        let organization = company.organization.to_string();
        let policy = json("identity-policy.json");
        let grant = &policy["principals"][admin_subject.to_string()]["grants"][0];
        assert_eq!(grant["tenant_id"], tenant);
        assert_eq!(grant["organization_id"], organization);
        let approval = json("approval.json");
        assert_eq!(approval["tenantId"], tenant);
        assert_eq!(approval["organizationId"], organization);
        generate::model_settings(&dir, company, true).unwrap();
        assert_eq!(
            json("workspace-models.json")["model"]["scope"],
            serde_json::json!({"tenant": tenant, "organizations": [organization]})
        );
        // Running init again keeps the company.
        init(&root, &InitOptions::default()).unwrap();
        assert_eq!(read_install(&dir).unwrap().unwrap().company, company);

        // An installation from before the generated IDs has no company in install.json.
        let mut older = json("install.json");
        older.as_object_mut().unwrap().remove("company").unwrap();
        fs::write(dir.join("install.json"), older.to_string()).unwrap();
        let older = read_install(&dir).unwrap().unwrap().company;
        assert_eq!(older, Company::SHARED);
        company
    });
    let ids = companies.map(|company| [company.tenant, company.organization]);
    let distinct: std::collections::BTreeSet<Uuid> = ids.into_iter().flatten().collect();
    assert_eq!(distinct.len(), 4);
}

#[test]
fn workspace_settings_follow_the_profile_and_keep_rollback_sign_in() {
    use crate::config::{Channel, Profile};
    let (_parent, root) = root();
    DeploymentConfig::init(&root, Profile::Production, Channel::Stable, false, false).unwrap();
    init(&root, &InitOptions::default()).unwrap();
    let platform = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let stack = Stack::open(&root, &platform).unwrap();
    let mut selection = stack.selection().unwrap();
    let read = |s: &Selection| -> Value {
        let command = stack.compose(s);
        let name = command
            .get_envs()
            .find(|(key, _)| *key == "NABS_WORKSPACE_CONFIG")
            .and_then(|(_, value)| value)
            .unwrap();
        let config = fs::read(stack.dir.join(name)).unwrap();
        serde_json::from_slice(&config).unwrap()
    };
    let original = read(&selection);
    generate::workspace_config(&stack.dir, &selection, false).unwrap();
    let core = read(&selection);
    assert_eq!(
        core.as_object().unwrap().keys().collect::<Vec<_>>(),
        [
            "clientId",
            "issuer",
            "workspaceAssistant",
            "workspaceOrigin"
        ]
    );
    selection.profiles.push("purchasing".to_owned());
    generate::workspace_config(&stack.dir, &selection, false).unwrap();
    let purchasing = read(&selection);
    assert_eq!(purchasing["issuer"], original["issuer"]);
    assert_eq!(purchasing["workspaceAttention"], true);
    assert_eq!(purchasing.as_object().unwrap().len(), 5);
    // Only a throwaway demo lets guided flows save by themselves.
    generate::workspace_config(&stack.dir, &selection, true).unwrap();
    assert_eq!(read(&selection)["workspaceDemo"], true);
    generate::workspace_config(&stack.dir, &selection, false).unwrap();
    assert_eq!(read(&selection), purchasing);
    let mut previous = selection.clone();
    previous
        .images
        .insert(variable("procurement"), local_tag("procurement"));
    assert_eq!(read(&previous), original);
    selection.profiles.clear();
    assert_eq!(read(&selection), core);
    selection.images.insert(variable("ui"), local_tag("ui"));
    assert_eq!(read(&selection), original);
    selection.sources.insert("NABS_UI_DIR".into(), root);
    assert_eq!(read(&selection), core);
}

#[test]
fn custom_port_is_part_of_every_origin() {
    let (_parent, root) = root();
    let options = InitOptions {
        host: Some("nabs.example.com".to_owned()),
        port: Some(8443),
        listen: Some("0.0.0.0".parse().unwrap()),
        admin_password: None,
    };
    assert_eq!(
        init(&root, &options).unwrap().url,
        "https://nabs.example.com:8443"
    );
    let dir = root.join(STATE);
    let policy: Value =
        serde_json::from_slice(&fs::read(dir.join("identity-policy.json")).unwrap()).unwrap();
    assert_eq!(
        policy["issuer"],
        "https://nabs.example.com:8443/realms/nabs"
    );
    let env = fs::read_to_string(dir.join("compose.env")).unwrap();
    assert!(env.contains("NABS_PORT=8443\n") && env.contains("NABS_LISTEN=0.0.0.0\n"));
}

#[test]
fn invalid_hosts_leave_nothing_behind() {
    let (_parent, root) = root();
    let options = InitOptions {
        host: Some("localhost".to_owned()),
        ..InitOptions::default()
    };
    assert!(matches!(
        init(&root, &options),
        Err(StackError::InvalidHost)
    ));
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
}

fn generate_names() -> Vec<&'static str> {
    vec![
        "MONGO_ROOT_PASSWORD",
        "KEYCLOAK_ADMIN_PASSWORD",
        "KEYCLOAK_DB_PASSWORD",
        "NATS_ADMIN_PASSWORD",
        "DOCUMENTS_DB_PASSWORD",
    ]
}

#[test]
fn every_compose_variable_is_generated() {
    let compose = include_str!("../../../../compose.yaml");
    let (_parent, root) = root();
    init(&root, &InitOptions::default()).unwrap();
    let env = fs::read_to_string(root.join(STATE).join("compose.env")).unwrap();
    let mut rest = compose;
    while let Some(start) = rest.find("${") {
        rest = &rest[start + 2..];
        let end = rest.find(['}', ':', '-']).unwrap();
        let name = &rest[..end];
        let optional = name.starts_with("NABS_MODEL_")
            || name == "NABS_DOCUMENTS_MAIL_FILE"
            || name.starts_with("NABS_IMAGE_")
            // Set by nabsctl for every Compose call.
            || name == "NABS_DEPLOYMENT_ID"
            || name == "NABS_OPERATOR_UID"
            || name == "NABS_PROFILES"
            || name == "COMPOSE_PROFILES"
            || name == "NABS_KEYCLOAK_ADMIN_LISTEN"
            || name == "NABS_PROXY_REVISION"
            || name == "NABS_MODELS_REVISION"
            || name == "NABS_WORKSPACE_CONFIG"
            || name == "NABS_HEALTH%%/*"
            || name == "NABS_HEALTH#*/";
        assert!(
            optional || env.contains(&format!("\n{name}=")),
            "{name} is not generated"
        );
    }
    for (name, _, _) in IMAGES {
        assert!(
            compose.contains(&format!("${{{}:?", variable(name))),
            "{name}"
        );
    }
}

#[test]
fn refresh_adds_missing_settings_and_the_release_permissions_and_keeps_the_rest() {
    let (_parent, root) = root();
    init(&root, &InitOptions::default()).unwrap();
    let dir = root.join(STATE);
    let install = read_install(&dir).unwrap().unwrap();
    let env = fs::read_to_string(dir.join("compose.env")).unwrap();
    // An installation from before the releases that added a NATS password and the user
    // management client.
    let older: String = env
        .lines()
        .filter(|line| {
            !line.starts_with("NATS_SALES_RELAY_PASSWORD=")
                && !line.starts_with("KEYCLOAK_USERS_CLIENT_SECRET=")
        })
        .map(|line| format!("{line}\n"))
        .collect();
    fs::write(dir.join("compose.env"), &older).unwrap();
    let mut policy: Value =
        serde_json::from_slice(&fs::read(dir.join("identity-policy.json")).unwrap()).unwrap();
    let admin = install.admin_subject.to_string();
    policy["principals"][&admin]["grants"][0]["permissions"] =
        serde_json::json!(["sales.order.read"]);
    policy.as_object_mut().unwrap().remove("principals_file");
    policy["principals"]["4d8e2f6a-1c3b-4e5d-9a7f-0b2c4d6e8f10"] =
        serde_json::json!({"actor_id": "4d8e2f6a-1c3b-4e5d-9a7f-0b2c4d6e8f10", "grants": []});
    fs::write(dir.join("identity-policy.json"), policy.to_string()).unwrap();

    let administrator = include_bytes!("../../../../infrastructure/identity/administrator.json");
    let refreshed = generate::refresh(&dir, &install, administrator).unwrap();
    assert_eq!(
        refreshed.added,
        ["NATS_SALES_RELAY_PASSWORD", "KEYCLOAK_USERS_CLIENT_SECRET"]
    );
    assert!(refreshed.policy_updated);
    let env = fs::read_to_string(dir.join("compose.env")).unwrap();
    assert!(env.starts_with(&older), "existing values stay");
    assert_eq!(env.lines().count(), older.lines().count() + 2);
    assert_eq!(mode(&dir.join("compose.env")), 0o600);
    let policy: Value =
        serde_json::from_slice(&fs::read(dir.join("identity-policy.json")).unwrap()).unwrap();
    let permissions = policy["principals"][&admin]["grants"][0]["permissions"]
        .as_array()
        .unwrap();
    assert!(
        permissions
            .iter()
            .any(|p| p == "inventory.stock-correction.write")
    );
    // Registry's managed principals take over once it has written them.
    assert_eq!(
        policy["principals_file"],
        "/etc/nabs/principals/principals.json"
    );
    assert!(permissions.iter().any(|p| p == "registry.users.manage"));
    assert_eq!(
        policy["principals"]["4d8e2f6a-1c3b-4e5d-9a7f-0b2c4d6e8f10"]["grants"],
        serde_json::json!([])
    );
    assert_eq!(mode(&dir.join("identity-policy.json")), 0o644);

    // A second refresh has nothing to do.
    let again = generate::refresh(&dir, &install, administrator).unwrap();
    assert!(again.added.is_empty() && !again.policy_updated);
}

#[test]
fn keycloak_admin_console_stays_on_loopback_unless_exposed() {
    let install = Install {
        schema_version: SCHEMA_VERSION,
        host: "nabs.example.com".into(),
        port: 443,
        listen: "0.0.0.0".parse().unwrap(),
        admin_subject: Uuid::from_u128(1),
        company: Company::SHARED,
    };
    let [loopback] = &install.admin_endpoints(false)[..] else {
        panic!("one admin endpoint");
    };
    assert_eq!(loopback.url, "https://nabs.example.com:8444/admin/");
    assert_eq!(loopback.listen, LOOPBACK);
    assert!(!loopback.exposed);
    let [exposed] = &install.admin_endpoints(true)[..] else {
        panic!("one admin endpoint");
    };
    assert_eq!(exposed.listen, install.listen);
    assert!(exposed.exposed);
    // Exposing on a loopback-only installation still reaches loopback only.
    let local = Install {
        listen: LOOPBACK,
        ..install
    };
    assert!(!local.admin_endpoints(true)[0].exposed);

    let compose = include_str!("../../../../compose.yaml");
    assert!(compose.contains("\"${NABS_KEYCLOAK_ADMIN_LISTEN:-127.0.0.1}:8444:8444\""));
    let caddy = include_str!("../../../../infrastructure/proxy/Caddyfile");
    assert!(caddy.contains(
        "@identity path /realms/nabs /realms/nabs/* /resources/* /.well-known/oauth-authorization-server/realms/nabs\n"
    ));
}

#[test]
fn reset_needs_a_disposable_deployment_and_the_typed_host() {
    let host = "demo.example.com";
    let never = || -> Option<String> { panic!("must not ask") };
    // Not disposable: refused whatever the flags, without asking.
    assert!(matches!(
        confirm_reset(false, true, host, never),
        Err(StackError::NotDisposable)
    ));
    assert!(matches!(
        confirm_reset(false, false, host, never),
        Err(StackError::NotDisposable)
    ));
    // Disposable: --yes skips the question; otherwise the host name must be typed.
    assert!(confirm_reset(true, true, host, never).is_ok());
    assert!(confirm_reset(true, false, host, || Some(format!("{host}\n"))).is_ok());
    for typed in [
        Some("yes".to_owned()),
        Some("demo.example".to_owned()),
        None,
    ] {
        assert!(matches!(
            confirm_reset(true, false, host, || typed),
            Err(StackError::NotConfirmed)
        ));
    }
}

#[test]
fn model_features_follow_the_model_provider() {
    let embedding_route = "model_list:\n  - model_name: fast\n  - model_name: embedding\n";
    let features = |env: &str, provider: Option<&str>| -> Vec<&str> {
        model_features(env, provider)
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    };
    assert!(features("NABS_LISTEN=127.0.0.1\n", Some(embedding_route)).is_empty());
    assert!(features("NABS_MODEL_GATEWAY_CONFIG=\n", None).is_empty());
    let provider = "NABS_MODEL_GATEWAY_CONFIG=/srv/models.yaml\n";
    assert_eq!(
        model_features(provider, Some("  - model_name: fast\n")),
        [(
            "DOCUMENTS_MAIL_ANALYSIS_CONFIG",
            "/etc/nabs/mail-analysis.json"
        )]
    );
    // Embeddings only with the provider's embedding route.
    assert_eq!(
        model_features(provider, Some(embedding_route))[1],
        ("DOCUMENTS_EMBEDDING_CONFIG", "/etc/nabs/embedding.json")
    );
    assert!(has_embedding_route("- model_name: \"embedding\"\n"));
    assert!(!has_embedding_route("  - model_name: embedding-large\n"));
    // compose.env decides when it says so: off, or on with the test model.
    assert_eq!(
        features(
            &format!(
                "{provider}DOCUMENTS_MAIL_ANALYSIS_CONFIG=off\nDOCUMENTS_EMBEDDING_CONFIG=off\n"
            ),
            Some(embedding_route)
        ),
        Vec::<&str>::new()
    );
    assert!(
        features(
            "NABS_MODEL_GATEWAY_CONFIG_X=/a\n# NABS_MODEL_GATEWAY_CONFIG=/b\n",
            Some(embedding_route)
        )
        .is_empty()
    );
}

#[test]
fn the_test_model_runs_only_when_chosen() {
    let mock = include_str!("../../../../infrastructure/local-services/models.mock.yaml");
    let example =
        include_str!("../../../../infrastructure/local-services/models.provider.example.yaml");
    assert!(model_profiles("NABS_LISTEN=127.0.0.1\n", None).is_empty());
    assert!(model_profiles("NABS_MODEL_GATEWAY_CONFIG=\n", Some(mock)).is_empty());
    let provider = "NABS_MODEL_GATEWAY_CONFIG=/srv/models.yaml\n";
    assert_eq!(model_profiles(provider, Some(example)), ["model"]);
    assert_eq!(
        model_profiles(provider, Some(mock)),
        ["model", "model-mock"]
    );
    assert_eq!(model_profiles(provider, None), ["model"]);
    let profiles: Vec<_> = MODEL_SERVICES.iter().map(|(profile, _)| *profile).collect();
    assert!(
        model_profiles(provider, Some(mock))
            .iter()
            .all(|p| profiles.contains(p))
    );
}

#[test]
fn update_renames_the_model_routes_once() {
    let dir = tempfile::tempdir().unwrap();
    let provider = dir.path().join("models.yaml");
    fs::write(
        &provider,
        "model_list:\n  - model_name: erp-assistant\n  - model_name: erp-fast\n",
    )
    .unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o600)).unwrap();
    let missing = dir.path().join("mail-analysis.json");
    let files = [provider.clone(), missing];
    assert_eq!(
        generate::rename_routes(&files).unwrap(),
        std::slice::from_ref(&provider)
    );
    assert_eq!(
        fs::read_to_string(&provider).unwrap(),
        "model_list:\n  - model_name: assistant\n  - model_name: fast\n"
    );
    assert_eq!(mode(&provider), 0o600);
    assert!(generate::rename_routes(&files).unwrap().is_empty());
}
