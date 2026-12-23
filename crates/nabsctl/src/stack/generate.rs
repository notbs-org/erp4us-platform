//! Secrets, certificates and configuration of a new self-hosted stack.
//!
//! Everything is written into a fresh private directory that the caller renames into
//! place, so an interrupted or concurrent `nabsctl init` never leaves a partial stack.

use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose, SerialNumber,
};
use serde::Serialize;
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;
use x509_parser::pem::{Pem, parse_x509_pem};

use super::{AUDIENCE, CLIENT, Company, GATEWAY_HOST, Install, REALM, StackError, origin};

const ADMINISTRATOR: &str = include_str!("../../../../infrastructure/identity/administrator.json");
/// Observer bundle that the local Registry approval names (as in the former local overlay).
const OBSERVER_BUNDLE: &str = "6fb0e873737e7b680753891a7f805288de5b5bdd78c04d3e57434e6037f017bb";
/// Owner passwords and broker credentials, all random and only in compose.env.
const PASSWORDS: [&str; 25] = [
    "MONGO_ROOT_PASSWORD",
    "MASTER_DATA_DB_PASSWORD",
    "REGISTRY_DB_PASSWORD",
    "DOCUMENTS_DB_PASSWORD",
    "RECEIPTS_DB_PASSWORD",
    "SALES_DB_PASSWORD",
    "INVENTORY_DB_PASSWORD",
    "PROCUREMENT_DB_PASSWORD",
    "MANUFACTURING_DB_PASSWORD",
    "NATS_ADMIN_PASSWORD",
    "NATS_RELAY_PASSWORD",
    "NATS_RECEIPTS_PASSWORD",
    "NATS_REPLAY_PASSWORD",
    "NATS_CONFIG_READER_PASSWORD",
    "NATS_DIAGNOSTICS_PASSWORD",
    "NATS_SALES_RELAY_PASSWORD",
    "NATS_SALES_INVENTORY_PASSWORD",
    "NATS_INVENTORY_PASSWORD",
    "NATS_INVENTORY_RELAY_PASSWORD",
    "NATS_PROCUREMENT_PASSWORD",
    "NATS_PROCUREMENT_RELAY_PASSWORD",
    "NATS_DOCUMENTS_RELAY_PASSWORD",
    "KEYCLOAK_ADMIN_PASSWORD",
    "KEYCLOAK_DB_PASSWORD",
    // Registry's Keycloak client for user management; identity-setup gives it to Keycloak.
    "KEYCLOAK_USERS_CLIENT_SECRET",
];
/// Where Registry writes each user's roles as principals; every owner reads it (see
/// nabs-identity `principals_file`).
const PRINCIPALS_FILE: &str = "/etc/nabs/principals/principals.json";
/// Containers run as other users and read their bind-mounted files directly; the
/// private (0700) stack directory keeps them from other local users.
const MOUNTED: u32 = 0o644;
const PRIVATE: u32 = 0o600;
/// The company mailboxes Documents reads (`NABS_DOCUMENTS_MAIL_FILE`); holds passwords.
const MAIL_FILE: &str = "mail.json";
/// Documents' mail analysis: the gateway's fast route and a monthly token limit. Used once a
/// model provider is configured (see compose.yaml); the operator may edit it.
const MAIL_ANALYSIS_FILE: &str = "mail-analysis.json";
/// Documents' search embeddings: the gateway's `embedding` route. Used once the operator's
/// model provider configuration has that route (see compose.yaml); written on every start.
const EMBEDDING_FILE: &str = "embedding.json";
/// The key that seals mailbox passwords set in Administration
/// (`NABS_DOCUMENTS_MAIL_KEY_FILE`); 32 random bytes, never replaced once written.
const MAIL_KEY: &str = "documents-mail.key";
/// The key Documents and Procurement both read to sign and check the hand-off of supplier
/// e-invoices from received mail (`NABS_DOCUMENTS_PROCUREMENT_INTAKE_KEY_FILE`,
/// `NABS_PROCUREMENT_MAIL_INTAKE_KEY_FILE`); 32 random bytes.
const INTAKE_KEY: &str = "procurement-intake.key";

/// Create the mail key, the intake key and the mail analysis settings of an installation that
/// lacks them; an existing key stays, since the stored mailbox passwords cannot be read without
/// the mail key, and existing settings stay as the operator left them. The embedding settings
/// are written each time from compose.env (`NABS_EMBEDDING_DIMENSIONS`, optional).
pub(super) fn keys(dir: &Path) -> Result<(), StackError> {
    if fs::symlink_metadata(dir.join(MAIL_ANALYSIS_FILE)).is_err() {
        write_json(dir, MAIL_ANALYSIS_FILE, &mail_analysis(), MOUNTED)?;
    }
    let env = fs::read_to_string(dir.join("compose.env")).unwrap_or_default();
    let dimensions = super::env_value(&env, "NABS_EMBEDDING_DIMENSIONS")
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .parse::<std::num::NonZeroU16>()
                .map_err(|_| StackError::Refused(format!(
                    "NABS_EMBEDDING_DIMENSIONS in compose.env must be a vector size such as 1024, not {value}"
                )))
        })
        .transpose()?;
    let mut data =
        serde_json::to_vec_pretty(&embedding(dimensions)).map_err(|_| StackError::Encode)?;
    data.push(b'\n');
    replace(dir, EMBEDDING_FILE, &data, MOUNTED)?;
    let secrets = dir.join("secrets");
    for name in [MAIL_KEY, INTAKE_KEY] {
        if fs::symlink_metadata(secrets.join(name)).is_ok() {
            continue;
        }
        let mut key = [0; 32];
        getrandom::fill(&mut key).map_err(|_| StackError::Random)?;
        write(&secrets, name, &key, MOUNTED)?;
    }
    Ok(())
}

pub(super) fn random_hex(bytes: usize) -> Result<String, StackError> {
    let mut buffer = vec![0; bytes];
    getrandom::fill(&mut buffer).map_err(|_| StackError::Random)?;
    Ok(hex::encode(buffer))
}

fn write(dir: &Path, name: &str, data: &[u8], mode: u32) -> Result<(), StackError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(dir.join(name))?;
    file.write_all(data)?;
    file.sync_all()?;
    Ok(())
}

fn write_json(dir: &Path, name: &str, value: &Value, mode: u32) -> Result<(), StackError> {
    let mut data = serde_json::to_vec_pretty(value).map_err(|_| StackError::Encode)?;
    data.push(b'\n');
    write(dir, name, &data, mode)
}

fn private_dir(path: &Path) -> Result<(), StackError> {
    DirBuilder::new().mode(0o700).create(path)?;
    Ok(())
}

/// Every generated compose.env setting with a new value; passwords are random.
fn settings(install: &Install, state: &Path) -> Result<Vec<(&'static str, String)>, StackError> {
    let mut settings = vec![
        ("NABS_STATE", format!("'{}'", state.display())),
        ("NABS_HOST", install.host.clone()),
        ("NABS_ORIGIN", origin(&install.host, install.port)),
        ("NABS_LISTEN", install.listen.to_string()),
        ("NABS_PORT", install.port.to_string()),
        ("DOCUMENTS_S3_KEY_ID", format!("GK{}", random_hex(12)?)),
        ("ARTICLE_IMAGES_S3_KEY_ID", format!("GK{}", random_hex(12)?)),
    ];
    for name in PASSWORDS {
        settings.push((name, random_hex(32)?));
    }
    Ok(settings)
}

/// Replace `dir/name` atomically with `data` in `mode`.
fn replace(dir: &Path, name: &str, data: &[u8], mode: u32) -> Result<(), StackError> {
    let pending = tempfile::Builder::new()
        .prefix(".update-")
        .permissions(fs::Permissions::from_mode(mode))
        .tempfile_in(dir)?;
    fs::write(pending.path(), data)?;
    pending.as_file().sync_all()?;
    pending
        .persist(dir.join(name))
        .map_err(|error| StackError::from(error.error))?;
    Ok(())
}

pub(super) struct Refreshed {
    pub(super) added: Vec<&'static str>,
    pub(super) policy_updated: bool,
}

/// Keep the original sign-in file usable by older Workspace images on rollback.
/// Different mount names make Compose recreate the UI when purchasing changes.
/// A `disposable` deployment is a demo: there a guided flow may fill in and save by itself.
pub(super) fn workspace_config(
    dir: &Path,
    selection: &super::Selection,
    disposable: bool,
) -> Result<(), StackError> {
    let path = dir.join("demo-oidc.json");
    if !fs::symlink_metadata(&path)?.is_file() {
        return Err(StackError::UnsafeState);
    }
    let bytes = super::read_limited(&path, 4096)?.ok_or(StackError::UnsafeState)?;
    let mut config: serde_json::Map<String, Value> =
        serde_json::from_slice(&bytes).map_err(|_| StackError::UnsafeState)?;
    // Notifications and list preferences are always on in this release.
    for finished in ["workspaceNotifications", "workspacePreferences"] {
        config.remove(finished);
    }
    if selection.purchasing() {
        config.entry("workspaceAttention").or_insert(json!(true));
    } else {
        config.remove("workspaceAttention");
    }
    if disposable {
        config.insert("workspaceDemo".to_owned(), json!(true));
    } else {
        config.remove("workspaceDemo");
    }
    let data = serde_json::to_vec(&config).map_err(|_| StackError::Encode)?;
    if data.len() > 4096 {
        return Err(StackError::UnsafeState);
    }
    replace(dir, selection.workspace_config_name(), &data, MOUNTED)
}

/// Bring an existing stack directory to this release: append the generated settings that
/// compose.env lacks (existing values stay) and give the generated administrator the
/// permissions of `administrator` (the release's administrator.json) and name the managed
/// principals file. Other principals of the identity policy stay as they are; once Registry
/// has written the managed file, it replaces them.
pub(super) fn refresh(
    dir: &Path,
    install: &Install,
    administrator: &[u8],
) -> Result<Refreshed, StackError> {
    let mut env = fs::read_to_string(dir.join("compose.env"))?;
    let present: Vec<&str> = env
        .lines()
        .filter_map(|line| line.split_once('=').map(|(name, _)| name.trim()))
        .collect();
    let missing: Vec<(&'static str, String)> = settings(install, dir)?
        .into_iter()
        .filter(|(name, _)| !present.contains(name))
        .collect();
    if !missing.is_empty() {
        if !env.ends_with('\n') {
            env.push('\n');
        }
        for (name, value) in &missing {
            env.push_str(&format!("{name}={value}\n"));
        }
        replace(dir, "compose.env", env.as_bytes(), PRIVATE)?;
    }

    // Installations from before mail get the empty mailbox file the compose file mounts.
    let secrets = dir.join("secrets");
    if !secrets.join(MAIL_FILE).exists() {
        write(&secrets, MAIL_FILE, b"", MOUNTED)?;
    }

    let mut administrator: Value =
        serde_json::from_slice(administrator).map_err(|_| StackError::UnsafeState)?;
    let permissions = administrator["permissions"].take();
    let platform = administrator["platform_permissions"].take();
    if !permissions.is_array() || !platform.is_array() {
        return Err(StackError::UnsafeState);
    }
    let text = fs::read(dir.join("identity-policy.json"))?;
    let mut policy: Value = serde_json::from_slice(&text).map_err(|_| StackError::UnsafeState)?;
    let principal = policy["principals"]
        .get_mut(install.admin_subject.to_string())
        .ok_or(StackError::UnsafeState)?;
    if principal["grants"].get(0).is_none() {
        return Err(StackError::UnsafeState);
    }
    let policy_updated = principal["grants"][0]["permissions"] != permissions
        || principal["platform_permissions"] != platform
        || policy["principals_file"] != PRINCIPALS_FILE;
    if policy_updated {
        let principal = &mut policy["principals"][install.admin_subject.to_string()];
        principal["grants"][0]["permissions"] = permissions;
        principal["platform_permissions"] = platform;
        policy["principals_file"] = Value::from(PRINCIPALS_FILE);
        let mut data = serde_json::to_vec_pretty(&policy).map_err(|_| StackError::Encode)?;
        data.push(b'\n');
        replace(dir, "identity-policy.json", &data, MOUNTED)?;
    }
    Ok(Refreshed {
        added: missing.into_iter().map(|(name, _)| name).collect(),
        policy_updated,
    })
}

/// Fill the empty private directory `dir` with a complete stack for `install`.
pub(super) fn populate(
    dir: &Path,
    install: &Install,
    state: &Path,
    admin_password: Option<&str>,
) -> Result<(), StackError> {
    let secrets = dir.join("secrets");
    let tls = dir.join("tls");
    private_dir(&secrets)?;
    private_dir(&tls)?;
    let origin = origin(&install.host, install.port);

    let mut env = String::from(
        "# Generated by nabsctl init. Private: every service password of this installation.\n",
    );
    for (name, value) in settings(install, state)? {
        env.push_str(&format!("{name}={value}\n"));
    }
    write(dir, "compose.env", env.as_bytes(), PRIVATE)?;

    for name in [
        "documents-s3-key",
        "article-images-s3-key",
        "garage-admin-token",
    ] {
        write(&secrets, name, random_hex(32)?.as_bytes(), MOUNTED)?;
    }
    let admin_token = fs::read_to_string(secrets.join("garage-admin-token"))?;
    let garage = format!(
        "metadata_dir = \"/var/lib/garage/meta\"\ndata_dir = \"/var/lib/garage/data\"\n\
         db_engine = \"sqlite\"\nreplication_factor = 1\nrpc_bind_addr = \"127.0.0.1:3901\"\n\
         rpc_public_addr = \"127.0.0.1:3901\"\nrpc_secret = \"{}\"\n\n[s3_api]\n\
         s3_region = \"garage\"\napi_bind_addr = \"0.0.0.0:3900\"\n\n[admin]\n\
         api_bind_addr = \"0.0.0.0:3903\"\nadmin_token = \"{admin_token}\"\n",
        random_hex(32)?
    );
    write(&secrets, "garage.toml", garage.as_bytes(), MOUNTED)?;
    write(
        &secrets,
        "model-gateway.key",
        format!("sk-{}\n", random_hex(24)?).as_bytes(),
        MOUNTED,
    )?;
    // Empty until an operator configures a real model provider.
    write(&secrets, "model-provider.key", b"", MOUNTED)?;
    // Empty: mail is off until an operator lists the company mailboxes here.
    write(&secrets, MAIL_FILE, b"", MOUNTED)?;
    keys(dir)?;
    certificates(dir, &install.host, true)?;

    let password = match admin_password {
        Some(password) => password.to_owned(),
        None => random_hex(16)?,
    };
    write(
        dir,
        "admin-password",
        format!("{password}\n").as_bytes(),
        PRIVATE,
    )?;
    write_json(
        &secrets,
        "keycloak-realm.json",
        &realm(install, &origin, &password),
        MOUNTED,
    )?;
    write_json(
        dir,
        "identity-policy.json",
        &identity_policy(install, &origin)?,
        MOUNTED,
    )?;
    write_json(dir, "workspace-models.json", &workspace_models(), MOUNTED)?;
    write_json(
        dir,
        "approval.json",
        &json!({
            "publisherId": "nabs:self-hosted-assistant",
            "bundleSha256": OBSERVER_BUNDLE,
            "tenantId": install.company.tenant,
            "organizationId": install.company.organization,
            "operatorActorId": install.admin_subject,
        }),
        MOUNTED,
    )?;
    write_json(
        dir,
        "demo-oidc.json",
        &json!({
            "issuer": format!("{origin}/realms/{REALM}"),
            "clientId": CLIENT,
            "workspaceOrigin": origin,
            "workspaceAssistant": true,
        }),
        MOUNTED,
    )?;
    write_json(
        dir,
        "install.json",
        &serde_json::to_value(install).map_err(|_| StackError::Encode)?,
        PRIVATE,
    )
}

fn validity(params: &mut CertificateParams, days: i64) -> Result<(), StackError> {
    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::days(1);
    params.not_after = now + Duration::days(days);
    let mut serial = [0; 16];
    getrandom::fill(&mut serial).map_err(|_| StackError::Random)?;
    serial[0] &= 0x7f;
    params.serial_number = Some(SerialNumber::from_slice(&serial));
    Ok(())
}

fn server(
    names: Vec<String>,
    issuer: &CertifiedIssuer<'_, KeyPair>,
) -> Result<(String, String), StackError> {
    let mut params = CertificateParams::new(names).map_err(|_| StackError::Certificate)?;
    // Apple platforms reject server certificates valid for more than 825 days.
    validity(&mut params, 825)?;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    let key = KeyPair::generate().map_err(|_| StackError::Certificate)?;
    let certificate = params
        .signed_by(&key, issuer)
        .map_err(|_| StackError::Certificate)?;
    Ok((certificate.pem(), key.serialize_pem()))
}

/// How the subject of every generated CA starts.
const LOCAL_CA: &str = "NABS local CA";

/// A local CA for the site and the model gateway. Its key is never stored: renewing a
/// certificate means a new CA, which keeps a stolen backup from minting new ones. Without
/// `site`, the site keeps the certificate it has.
fn certificates(dir: &Path, host: &str, site: bool) -> Result<(), StackError> {
    let (secrets, tls) = (&dir.join("secrets"), &dir.join("tls"));
    let mut params = CertificateParams::default();
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, format!("{LOCAL_CA} for {host}"));
    params.distinguished_name = name;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    validity(&mut params, 3650)?;
    let key = KeyPair::generate().map_err(|_| StackError::Certificate)?;
    let ca = CertifiedIssuer::self_signed(params, key).map_err(|_| StackError::Certificate)?;
    if site {
        let (site, site_key) = server(vec![host.to_owned()], &ca)?;
        let chain = format!("{site}{}", ca.pem());
        replace(tls, "site.pem", chain.as_bytes(), MOUNTED)?;
        replace(secrets, "site.key", site_key.as_bytes(), MOUNTED)?;
    }
    let (gateway, gateway_key) =
        server(vec![GATEWAY_HOST.to_owned(), "127.0.0.1".to_owned()], &ca)?;
    replace(tls, "model-gateway.pem", gateway.as_bytes(), MOUNTED)?;
    replace(
        secrets,
        "model-gateway-tls.key",
        gateway_key.as_bytes(),
        MOUNTED,
    )?;
    replace(tls, "ca.der", ca.der(), MOUNTED)?;
    replace(tls, "ca.pem", ca.pem().as_bytes(), MOUNTED)
}

/// Whether the operator put another certificate in place of the generated one, whose chain
/// ends with a local CA. The CA's name tells, not `ca.pem`: an interrupted renewal leaves
/// the two different, and running it again must repair that.
fn own_site(dir: &Path) -> Result<bool, StackError> {
    let chain = fs::read(dir.join("tls/site.pem"))?;
    Ok(!Pem::iter_from_buffer(&chain).flatten().any(|pem| {
        pem.parse_x509().is_ok_and(|certificate| {
            certificate
                .subject()
                .iter_common_name()
                .any(|name| name.as_str().is_ok_and(|name| name.starts_with(LOCAL_CA)))
        })
    }))
}

/// Issue new certificates under a new local CA. Returns whether the site keeps the
/// operator's own certificate.
pub(super) fn renew(dir: &Path, host: &str) -> Result<bool, StackError> {
    let own = own_site(dir)?;
    certificates(dir, host, !own)?;
    Ok(own)
}

/// Warn this long before a certificate expires.
const RENEWAL_NOTICE: Duration = Duration::days(30);

/// A certificate of the stack that expires within 30 days or has expired.
#[derive(Debug, Serialize)]
pub struct ExpiringCertificate {
    pub name: &'static str,
    /// The day (UTC) it expires, `YYYY-MM-DD`.
    pub expires_on: String,
    pub expired: bool,
    /// The operator's own certificate, which `nabsctl renew-certificates` leaves alone.
    pub own: bool,
}

/// The certificates to renew soon. An unreadable one is left to the service that uses it,
/// which names the problem when it starts.
pub(super) fn expiring(dir: &Path, now: OffsetDateTime) -> Vec<ExpiringCertificate> {
    [("site", "site.pem"), ("model gateway", "model-gateway.pem")]
        .into_iter()
        .filter_map(|(name, file)| {
            let data = fs::read(dir.join("tls").join(file)).ok()?;
            let (_, pem) = parse_x509_pem(&data).ok()?;
            let end = pem.parse_x509().ok()?.validity().not_after.to_datetime();
            (end - now <= RENEWAL_NOTICE).then(|| ExpiringCertificate {
                name,
                expires_on: end.date().to_string(),
                expired: end <= now,
                own: name == "site" && own_site(dir).unwrap_or(false),
            })
        })
        .collect()
}

fn realm(install: &Install, origin: &str, password: &str) -> Value {
    json!({
        "realm": REALM,
        "displayName": "Not Another Business System",
        "enabled": true,
        "sslRequired": "external",
        "registrationAllowed": false,
        "resetPasswordAllowed": false,
        "rememberMe": false,
        "loginWithEmailAllowed": true,
        "duplicateEmailsAllowed": false,
        "bruteForceProtected": true,
        "loginTheme": "nabs-v1",
        "accessTokenLifespan": 900,
        "passwordPolicy": "length(12) and notUsername",
        "clients": [{
            "clientId": CLIENT,
            "name": "Not Another Business System Workspace",
            "protocol": "openid-connect",
            "publicClient": true,
            "standardFlowEnabled": true,
            "implicitFlowEnabled": false,
            "directAccessGrantsEnabled": false,
            "redirectUris": [format!("{origin}/auth/callback")],
            "webOrigins": [origin],
            "attributes": {
                "pkce.code.challenge.method": "S256",
                "post.logout.redirect.uris": format!("{origin}/local-access"),
            },
            "protocolMappers": [{
                "name": "NABS audience",
                "protocol": "openid-connect",
                "protocolMapper": "oidc-audience-mapper",
                "config": {
                    "included.custom.audience": AUDIENCE,
                    "access.token.claim": "true",
                    "id.token.claim": "false",
                },
            }],
        }],
        "users": [{
            "id": install.admin_subject,
            "username": "admin",
            "enabled": true,
            "firstName": "System",
            "lastName": "Administrator",
            "email": format!("admin@{}", install.host),
            "emailVerified": true,
            // An import does not add the default roles; without them Keycloak refuses the
            // person's programs a lasting connection (offline_access).
            "realmRoles": [format!("default-roles-{REALM}")],
            // The first password works once; Keycloak asks for a new one at first login. A realm
            // import does not turn `temporary` into the required action, so name it.
            "credentials": [{"type": "password", "value": password, "temporary": true}],
            "requiredActions": ["UPDATE_PASSWORD"],
        }],
    })
}

fn identity_policy(install: &Install, origin: &str) -> Result<Value, StackError> {
    let mut administrator: Value =
        serde_json::from_str(ADMINISTRATOR).map_err(|_| StackError::Encode)?;
    let permissions = administrator["permissions"].take();
    let platform = administrator["platform_permissions"].take();
    if !permissions.is_array() || !platform.is_array() {
        return Err(StackError::Encode);
    }
    let mut principals = serde_json::Map::new();
    principals.insert(
        install.admin_subject.to_string(),
        json!({
            "actor_id": install.admin_subject,
            "grants": [{
                "tenant_id": install.company.tenant,
                "organization_id": install.company.organization,
                "permissions": permissions,
            }],
            "platform_permissions": platform,
        }),
    );
    Ok(json!({
        "issuer": format!("{origin}/realms/{REALM}"),
        "audience": AUDIENCE,
        "principals": principals,
        "principals_file": PRINCIPALS_FILE,
    }))
}

/// The Workspace settings: the owners Registry asks, and no model. `model_settings` adds the
/// assistant's model once the operator configures a provider.
fn workspace_models() -> Value {
    json!({
        "master_data": "127.0.0.1:8080",
        "manufacturing": "127.0.0.1:8090",
        "sales": "127.0.0.1:8092",
        "inventory": "127.0.0.1:8093",
        "procurement": "127.0.0.1:8094",
        "documents": "127.0.0.1:8100",
    })
}

/// The input the assistant's models are expected to accept, in tokens.
const CONTEXT: u32 = 32_768;

/// The models in the Workspace settings: the gateway's routes, prices and budget, for the
/// companies listed in `scope`. How much one question may use is Registry's default.
fn assistant_model(company: Company) -> Value {
    let profile = |model: &str, context: u32, input: u64, output: u64| {
        json!({
            "capability": "text",
            "json_mode": true,
            "openai": {
                "endpoint": {
                    "origin": format!("https://{GATEWAY_HOST}:4000"),
                    "connect_ip": "127.0.0.1",
                    "ca_file": "/etc/nabs/model-gateway-ca.der",
                },
                "model": model,
                "max_input_tokens": context,
                "secret_file": "/run/nabs/model-gateway.key",
            },
            "cost": {"metered": {
                "input_micro_eur_per_million": input,
                "output_micro_eur_per_million": output,
            }},
        })
    };
    json!({
        "scope": {"tenant": company.tenant, "organizations": [company.organization]},
        "egress": "trusted_https",
        "calls_per_minute": 60,
        "routes": {"assistant": "assistant", "reasoning": "reasoning", "fast": "fast"},
        "profiles": {
            "assistant": profile("assistant", CONTEXT, 100_000, 300_000),
            "reasoning": profile("reasoning", CONTEXT, 150_000, 650_000),
            "fast": profile("fast", 8192, 100_000, 300_000),
        },
        "assistant": {},
        "budget": {
            "monthly_limit_micro_eur": 20_000_000,
            "ledger_file": "/var/lib/nabs/model-ledger.json",
        },
    })
}

/// Let the assistant's model in `workspace-models.json` follow the operator's model provider
/// (`provider`): without one the model settings go, so Registry answers that the assistant is
/// off instead of asking a model (also `deploy-init`: the deploy file has no model); with one, missing
/// settings come back with the defaults and edited ones stay. Returns whether settings went.
pub(super) fn model_settings(
    dir: &Path,
    company: Company,
    provider: bool,
) -> Result<bool, StackError> {
    let mut config = read_models(dir)?;
    if provider && let Some(model) = config.get_mut("model") {
        raise_old_defaults(model);
    }
    let removed = match (provider, config.contains_key("model")) {
        (false, true) => config.remove("model").is_some(),
        (true, false) => config
            .insert("model".to_owned(), assistant_model(company))
            .is_some(),
        // Files from before several companies could share the models name a single one.
        (true, true) => match config["model"]["scope"].as_object_mut() {
            Some(scope) => {
                if let Some(organization) = scope.remove("organization") {
                    scope.insert("organizations".to_owned(), json!([organization]));
                }
                false
            }
            None => return Ok(false),
        },
        _ => return Ok(false),
    };
    write_models(dir, &config)?;
    Ok(removed)
}

/// Early files kept the assistant so small that a question with several reads ran out of room.
/// Values the operator changed stay.
fn raise_old_defaults(model: &mut Value) {
    if model["calls_per_minute"] == 12 {
        model["calls_per_minute"] = 60.into();
    }
    let old = json!({"limits": {"max_request_tokens": 36864, "session_token_limit": 262_144}});
    if model["assistant"] != old {
        return;
    }
    model["assistant"] = json!({});
    for profile in ["assistant", "reasoning"] {
        if let Some(context) = model["profiles"][profile]["openai"].get_mut("max_input_tokens")
            && *context == 8192
        {
            *context = CONTEXT.into();
        }
    }
}

/// Let `organizations` of the installation's tenant use the configured models too. Returns
/// whether the settings changed; without a model there is nothing to share.
pub(super) fn share_models(dir: &Path, organizations: &[Uuid]) -> Result<bool, StackError> {
    let mut config = read_models(dir)?;
    let Some(model) = config.get_mut("model") else {
        return Ok(false);
    };
    let listed = model["scope"]["organizations"]
        .as_array_mut()
        .ok_or(StackError::UnsafeState)?;
    let before = listed.len();
    for organization in organizations {
        let organization = json!(organization);
        if !listed.contains(&organization) {
            listed.push(organization);
        }
    }
    let changed = listed.len() != before;
    if changed {
        write_models(dir, &config)?;
    }
    Ok(changed)
}

const MODELS: &str = "workspace-models.json";

fn read_models(dir: &Path) -> Result<serde_json::Map<String, Value>, StackError> {
    let bytes =
        super::read_limited(&dir.join(MODELS), 64 * 1024)?.ok_or(StackError::UnsafeState)?;
    serde_json::from_slice(&bytes).map_err(|_| StackError::UnsafeState)
}

fn write_models(dir: &Path, config: &serde_json::Map<String, Value>) -> Result<(), StackError> {
    let mut data = serde_json::to_vec_pretty(config).map_err(|_| StackError::Encode)?;
    data.push(b'\n');
    replace(dir, MODELS, &data, MOUNTED)
}

/// Documents reaches the gateway by its service name on the model network; TLS checks the
/// gateway's certificate against the install's CA.
fn mail_analysis() -> Value {
    json!({
        "endpoint": {
            "origin": format!("https://{GATEWAY_HOST}:4000"),
            "connect_host": "model-gateway",
            "ca_file": "/etc/nabs/model-gateway-ca.der",
        },
        "model": "fast",
        "secret_file": "/run/nabs/model-gateway.key",
        "json_mode": true,
        "max_input_tokens": 4096,
        "max_output_tokens": 512,
        "monthly_token_limit": 5_000_000,
        "calls_per_minute": 10,
        "timeout_seconds": 20,
    })
}

/// Documents' search embeddings through the gateway's `embedding` route, reached like the mail
/// analysis. Without `dimensions`, Documents takes the vector size from the model's answers.
fn embedding(dimensions: Option<std::num::NonZeroU16>) -> Value {
    let mut settings = json!({
        "endpoint": {
            "origin": format!("https://{GATEWAY_HOST}:4000"),
            "connect_host": "model-gateway",
            "ca_file": "/etc/nabs/model-gateway-ca.der",
        },
        "model": "embedding",
        "max_input_tokens": 8192,
        "secret_file": "/run/nabs/model-gateway.key",
    });
    if let Some(dimensions) = dimensions {
        settings["dimensions"] = Value::from(dimensions.get());
    }
    settings
}

/// The model routes before they had neutral names, and their names now.
const RENAMED_ROUTES: [(&str, &str); 3] = [
    ("erp-assistant", "assistant"),
    ("erp-reasoning", "reasoning"),
    ("erp-fast", "fast"),
];

/// Give the model routes their neutral names in `files` (the operator's model provider
/// configuration and the generated model settings); returns the files that changed.
pub(super) fn rename_routes(files: &[PathBuf]) -> Result<Vec<PathBuf>, StackError> {
    let mut changed = Vec::new();
    for path in files {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        let renamed = RENAMED_ROUTES
            .iter()
            .fold(text.clone(), |text, (old, new)| text.replace(old, new));
        if renamed != text {
            // Writing in place keeps the file's owner and mode.
            fs::write(path, renamed)?;
            changed.push(path.clone());
        }
    }
    Ok(changed)
}

/// A new administrator subject; Keycloak keeps it as the user ID.
pub(super) fn subject() -> Uuid {
    Uuid::new_v4()
}
