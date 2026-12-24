//! The self-hosted stack: `nabsctl init` generates its secrets and `nabsctl up` starts
//! the single `compose.yaml` with the images pinned in `images.lock`.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::{self, File},
    io::{self, Read},
    net::IpAddr,
    path::{Path, PathBuf, absolute},
    process::{Command, ExitStatus, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use time::OffsetDateTime;
use uuid::{Uuid, uuid};

use crate::config::{DeploymentConfig, private};

mod access;
mod demo;
pub mod deploy;
mod generate;
pub mod maintenance;

pub use access::AccessCommand;
pub use demo::{Applied, DemoReport, demo_data};
pub use generate::ExpiringCertificate;

/// The demo's second company (the English machine builder), next to the installation's own in
/// the same tenant. It sorts after every generated organization (see `Company::generate`), so
/// the Workspace offers the installation's company first.
const DEMO_SECOND_ORGANIZATION: Uuid = uuid!("b7c41e2a-5d3f-4c8e-9a61-2f0d8e7c5b39");
/// The demo's third company (the bookstore); it sorts last.
const DEMO_THIRD_ORGANIZATION: Uuid = uuid!("c4d9a3f6-1e27-4b85-b0c3-7a5e2d9f6b14");
const REALM: &str = "nabs";
/// The Workspace UI accepts only this client ID.
const CLIENT: &str = "nabs-workspace";
const AUDIENCE: &str = "nabs";
const GATEWAY_HOST: &str = "model-gateway.nabs.internal";
/// The proxy serves the Keycloak administration console only on this port, published on
/// loopback unless `nabsctl up --expose-keycloak-admin`.
pub const KEYCLOAK_ADMIN_PORT: u16 = 8444;
const LOOPBACK: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
const STATE: &str = "stack";
const SCHEMA_VERSION: u32 = 1;
const LOCK_LIMIT: u64 = 16 * 1024;
const BUILD_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
const PULL_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Error)]
pub enum StackError {
    #[error(
        "the host name must be a lowercase DNS name with at least one dot, such as nabs.localhost or erp.example.com"
    )]
    InvalidHost,
    #[error("the deployment directory path must not contain quotes, colons or line breaks")]
    UnsupportedPath,
    #[error("no stack has been generated; run nabsctl init first")]
    NotInitialized,
    #[error(
        "the stack was generated for {0}; its host, port and listen address cannot change. To start over, run nabsctl down --volumes and then remove the deployment directory. This deletes all data, and that directory also holds the backups: copy them elsewhere first"
    )]
    Conflict(String),
    #[error("the stack directory is incomplete, not private or was changed by hand")]
    UnsafeState,
    #[error("this deployment holds a signed Master Data install; use a separate --root")]
    LegacyInstall,
    #[error("{0} is missing; run nabsctl in the platform directory or pass --platform-dir")]
    MissingPlatformFile(&'static str),
    #[error("images.lock line {0} is not NAME=REFERENCE@sha256:DIGEST for a known image")]
    InvalidLock(usize),
    #[error(
        "images not published yet: {0}. For development, build them with --build-from BACKEND_CHECKOUT and --ui-from UI_CHECKOUT"
    )]
    Unpublished(String),
    #[error("{0} is not a checkout of the {1} repository")]
    InvalidCheckout(String, &'static str),
    #[error("the system random number generator is unavailable")]
    Random,
    #[error("cannot create the local certificates")]
    Certificate,
    #[error("cannot encode the stack configuration")]
    Encode,
    #[error("Docker is not installed or is not on PATH")]
    DockerMissing,
    #[error("docker compose {0} failed; see its output above")]
    Compose(&'static str),
    #[error("docker compose {0} timed out")]
    Timeout(&'static str),
    #[error("cannot access the stack files ({0})")]
    Io(io::ErrorKind),
    #[error("{0}")]
    Refused(String),
    #[error("Registry did not answer; start the stack with nabsctl up and try again")]
    RegistryUnavailable,
    #[error(
        "the company already has data of its own; demo data is loaded only into an empty company"
    )]
    CompanyNotEmpty,
    #[error("demo data needs Sales and Inventory; start them with nabsctl up --profile all")]
    ProfilesMissing,
    #[error("users file: {0}")]
    UsersFile(String),
    #[error(
        "reset deletes every database and document, so it works only on a deployment created with nabsctl init --disposable; this one is not"
    )]
    NotDisposable,
    #[error("reset not confirmed: the host name was not typed; nothing was deleted")]
    NotConfirmed,
}

impl From<io::Error> for StackError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

/// The installation's company scope; the NATS subjects carry the same tenant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Company {
    pub tenant: Uuid,
    pub organization: Uuid,
}

impl Company {
    /// The company of every installation from before `init` generated its IDs. Their data
    /// carries these, so they stay.
    const SHARED: Self = Self {
        tenant: uuid!("ddcae139-c1e8-47d2-8b48-349cb6f30ce5"),
        organization: uuid!("3e793fb5-75a7-45f6-8f66-45a58fcec674"),
    };

    fn shared() -> Self {
        Self::SHARED
    }

    /// New random IDs. The organization starts with 0 to 7, so it sorts before the demo's
    /// other companies.
    fn generate() -> Self {
        let mut organization = Uuid::new_v4().into_bytes();
        organization[0] &= 0x7f;
        Self {
            tenant: Uuid::new_v4(),
            organization: Uuid::from_bytes(organization),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Install {
    schema_version: u32,
    pub host: String,
    pub port: u16,
    pub listen: IpAddr,
    pub admin_subject: Uuid,
    #[serde(default = "Company::shared")]
    pub company: Company,
}

/// Operator choices for `nabsctl init`; `None` keeps the stored or default value.
#[derive(Default)]
pub struct InitOptions {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub listen: Option<IpAddr>,
    /// The first-login password of `admin` (temporary); generated when `None`.
    pub admin_password: Option<String>,
}

#[derive(Serialize)]
pub struct InitReport {
    pub action: &'static str,
    pub url: String,
    pub admin_user: &'static str,
    pub admin_password_file: PathBuf,
    pub ca_certificate: PathBuf,
    pub directory: PathBuf,
}

fn origin(host: &str, port: u16) -> String {
    match port {
        443 => format!("https://{host}"),
        port => format!("https://{host}:{port}"),
    }
}

/// The Workspace UI requires a dotted HTTPS host; `*.localhost` resolves to loopback.
pub fn valid_host(host: &str) -> bool {
    let labels: Vec<&str> = host.split('.').collect();
    host.len() <= 253
        && labels.len() >= 2
        && labels.iter().all(|label| {
            (1..=63).contains(&label.len())
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
        && labels
            .last()
            .is_some_and(|tld| tld.starts_with(|c: char| c.is_ascii_lowercase()))
}

fn report(action: &'static str, dir: &Path, install: &Install) -> InitReport {
    InitReport {
        action,
        url: origin(&install.host, install.port),
        admin_user: "admin",
        admin_password_file: dir.join("admin-password"),
        ca_certificate: dir.join("tls/ca.pem"),
        directory: dir.to_path_buf(),
    }
}

/// Generate the stack once into `ROOT/stack`. The deployment root must already exist.
pub fn init(root: &Path, options: &InitOptions) -> Result<InitReport, StackError> {
    let root = DeploymentConfig::normalize_root(root).map_err(|_| StackError::UnsafeState)?;
    let dir = root.join(STATE);
    let text = dir.to_str().ok_or(StackError::UnsupportedPath)?;
    if text.contains(['\'', ':', '\n', '\r']) {
        return Err(StackError::UnsupportedPath);
    }
    if let Some(existing) = read_install(&dir)? {
        return unchanged(&dir, existing, options);
    }
    let host = options
        .host
        .clone()
        .unwrap_or_else(|| "nabs.localhost".to_owned());
    if !valid_host(&host) {
        return Err(StackError::InvalidHost);
    }
    let install = Install {
        schema_version: SCHEMA_VERSION,
        host,
        port: options.port.unwrap_or(443),
        listen: options
            .listen
            .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        admin_subject: generate::subject(),
        company: Company::generate(),
    };
    let pending = tempfile::Builder::new()
        .prefix(".stack-")
        .tempdir_in(&root)?;
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(pending.path(), fs::Permissions::from_mode(0o700))?;
    }
    generate::populate(
        pending.path(),
        &install,
        &dir,
        options.admin_password.as_deref(),
    )?;
    match fs::rename(pending.path(), &dir) {
        Ok(()) => {
            File::open(&root)?.sync_all()?;
            Ok(report("created", &dir, &install))
        }
        // A concurrent init won; report its stack if the settings agree.
        Err(_) if dir.exists() => {
            let existing = read_install(&dir)?.ok_or(StackError::UnsafeState)?;
            unchanged(&dir, existing, options)
        }
        Err(error) => Err(error.into()),
    }
}

fn unchanged(
    dir: &Path,
    existing: Install,
    options: &InitOptions,
) -> Result<InitReport, StackError> {
    let differs = options
        .host
        .as_ref()
        .is_some_and(|host| *host != existing.host)
        || options.port.is_some_and(|port| port != existing.port)
        || options
            .listen
            .is_some_and(|listen| listen != existing.listen);
    if differs {
        return Err(StackError::Conflict(origin(&existing.host, existing.port)));
    }
    Ok(report("unchanged", dir, &existing))
}

fn read_private(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, StackError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && private(&metadata) => {}
        Ok(_) => return Err(StackError::UnsafeState),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let mut data = Vec::new();
    File::open(path)?.take(limit + 1).read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        return Err(StackError::UnsafeState);
    }
    Ok(Some(data))
}

fn read_install(dir: &Path) -> Result<Option<Install>, StackError> {
    match fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.is_dir() && private(&metadata) => {}
        Ok(_) => return Err(StackError::UnsafeState),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let data = read_private(&dir.join("install.json"), 4096)?.ok_or(StackError::UnsafeState)?;
    let install: Install = serde_json::from_slice(&data).map_err(|_| StackError::UnsafeState)?;
    if install.schema_version != SCHEMA_VERSION || !valid_host(&install.host) {
        return Err(StackError::UnsafeState);
    }
    Ok(Some(install))
}

/// Optional groups of business owners on top of the core.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StackProfile {
    Sales,
    Purchasing,
    Inventory,
    Manufacturing,
    Diagnostics,
    All,
}

impl StackProfile {
    const BUSINESS: [Self; 5] = [
        Self::Sales,
        Self::Purchasing,
        Self::Inventory,
        Self::Manufacturing,
        Self::Diagnostics,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Sales => "sales",
            Self::Purchasing => "purchasing",
            Self::Inventory => "inventory",
            Self::Manufacturing => "manufacturing",
            Self::Diagnostics => "diagnostics",
            Self::All => "all",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Backend(&'static str),
    Ui,
    Published,
}

/// Every image in images.lock: name, selecting profile (None = core), source and
/// the service in compose.build.yaml that builds it.
pub(crate) const IMAGES: [(&str, Option<StackProfile>, Source); 11] = [
    ("master-data", None, Source::Backend("master-data")),
    ("registry", None, Source::Backend("registry")),
    ("documents", None, Source::Backend("documents")),
    ("article-delivery", None, Source::Backend("delivery-init")),
    ("ui", None, Source::Ui),
    ("keycloak", None, Source::Published),
    ("sales", Some(StackProfile::Sales), Source::Backend("sales")),
    (
        "procurement",
        Some(StackProfile::Purchasing),
        Source::Backend("procurement"),
    ),
    (
        "inventory",
        Some(StackProfile::Inventory),
        Source::Backend("inventory"),
    ),
    (
        "manufacturing",
        Some(StackProfile::Manufacturing),
        Source::Backend("manufacturing"),
    ),
    (
        "diagnostics",
        Some(StackProfile::Diagnostics),
        Source::Backend("diagnostics"),
    ),
];

/// Images of images.lock that only `deploy/compose.yaml` uses (Coolify, Portainer): optional,
/// and `nabsctl up` never starts them.
pub(crate) const DEPLOY_IMAGES: [&str; 1] = ["nabs-init"];

pub(crate) fn variable(name: &str) -> String {
    format!("NABS_IMAGE_{}", name.to_ascii_uppercase().replace('-', "_"))
}

fn local_tag(name: &str) -> String {
    format!("nabs-local/{name}:dev")
}

fn valid_reference(reference: &str) -> bool {
    let Some((repository, digest)) = reference.split_once("@sha256:") else {
        return false;
    };
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && !repository.is_empty()
        && repository.contains('/')
        && repository.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'.' | b'/' | b'_' | b'-' | b':')
        })
}

/// Parse images.lock: every image of `nabsctl` exactly once and those of `deploy/compose.yaml`
/// at most once, each pinned by digest or empty.
pub fn parse_lock(text: &str) -> Result<BTreeMap<&'static str, Option<String>>, StackError> {
    let mut images = BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let invalid = StackError::InvalidLock(index + 1);
        let (name, value) = line
            .split_once('=')
            .ok_or(StackError::InvalidLock(index + 1))?;
        let known = IMAGES
            .iter()
            .map(|(known, _, _)| *known)
            .chain(DEPLOY_IMAGES)
            .find(|known| *known == name.trim())
            .ok_or(StackError::InvalidLock(index + 1))?;
        let value = value.trim();
        let reference = match value {
            "" => None,
            value if valid_reference(value) => Some(value.to_owned()),
            _ => return Err(invalid),
        };
        if images.insert(known, reference).is_some() {
            return Err(invalid);
        }
    }
    if IMAGES.iter().any(|(name, _, _)| !images.contains_key(name)) {
        return Err(StackError::InvalidLock(text.lines().count() + 1));
    }
    Ok(images)
}

/// Where `up` takes the images from; checkouts select the development fallback.
pub struct UpOptions {
    pub profiles: Vec<StackProfile>,
    pub backend: Option<PathBuf>,
    pub ui: Option<PathBuf>,
    pub wait_timeout: u64,
    /// Publish the Keycloak administration console on the listen address, not only on loopback.
    pub expose_keycloak_admin: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selection {
    pub(crate) images: BTreeMap<String, String>,
    pub(crate) build: bool,
    pub(crate) profiles: Vec<String>,
    /// The image each service ran before the host agent last updated or rolled it back.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) previous: BTreeMap<String, String>,
    /// The checkouts of a development build, so that `update` builds from them again.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    sources: BTreeMap<String, PathBuf>,
    /// The last `up` published the Keycloak administration console on the listen address.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) expose_keycloak_admin: bool,
    /// The release (`YYYY.MM.DD.N`) the images came from; none for a development build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) release: Option<String>,
}

impl Selection {
    fn purchasing(&self) -> bool {
        self.profiles
            .iter()
            .any(|p| p == StackProfile::Purchasing.name())
    }

    fn workspace_config_name(&self) -> &'static str {
        if self.purchasing() {
            "workspace-purchasing.json"
        } else {
            "workspace-core.json"
        }
    }
}

#[derive(Serialize)]
pub struct UpReport {
    /// The running release; none for a development build or a checkout between releases.
    pub release: Option<String>,
    pub url: String,
    pub profiles: Vec<StackProfile>,
    pub built: Vec<&'static str>,
    pub admin_user: &'static str,
    pub admin_password_file: PathBuf,
    pub ca_certificate: PathBuf,
    /// Certificates to renew soon.
    pub expiring_certificates: Vec<ExpiringCertificate>,
    /// Administration endpoints outside the Workspace and where they are reachable.
    pub admin_endpoints: Vec<AdminEndpoint>,
    /// This start removed the assistant's model settings: no model provider is configured, so
    /// the test model no longer runs and the assistant is off (once).
    pub assistant_switched_off: bool,
}

/// An administration endpoint the stack publishes.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct AdminEndpoint {
    pub name: &'static str,
    pub url: String,
    /// The address its port is bound to.
    pub listen: IpAddr,
    /// Reachable from other hosts (bound to a non-loopback address).
    pub exposed: bool,
}

impl Install {
    /// Where the Keycloak administration console port is bound for this selection.
    fn keycloak_admin_listen(&self, expose: bool) -> IpAddr {
        if expose { self.listen } else { LOOPBACK }
    }

    pub(crate) fn admin_endpoints(&self, expose_keycloak_admin: bool) -> Vec<AdminEndpoint> {
        let listen = self.keycloak_admin_listen(expose_keycloak_admin);
        vec![AdminEndpoint {
            name: "Keycloak administration console",
            url: format!("{}/admin/", origin(&self.host, KEYCLOAK_ADMIN_PORT)),
            listen,
            exposed: !listen.is_loopback(),
        }]
    }
}

pub(crate) struct Stack {
    pub(crate) dir: PathBuf,
    install: Install,
    pub(crate) deployment_id: Uuid,
    disposable: bool,
    pub(crate) project: String,
    pub(crate) platform: PathBuf,
}

/// The value compose.env gives `name`, if it names it.
fn env_value<'a>(env: &'a str, name: &str) -> Option<&'a str> {
    env.lines()
        .find_map(|line| line.trim().strip_prefix(name)?.strip_prefix('='))
        .map(str::trim)
}

/// Whether the operator's model provider configuration (LiteLLM YAML) has the `embedding` route.
fn has_embedding_route(provider: &str) -> bool {
    provider.lines().any(|line| {
        let line = line.trim();
        let line = line.strip_prefix("- ").unwrap_or(line).trim_start();
        line.strip_prefix("model_name:")
            .is_some_and(|name| name.trim().trim_matches(['"', '\'']) == "embedding")
    })
}

/// Documents' model features that nabsctl switches on, as (variable, settings file): mail
/// analysis once compose.env names a model provider (`NABS_MODEL_GATEWAY_CONFIG`), search
/// embeddings once that provider configuration (`provider`) has the `embedding` route. A
/// variable that compose.env sets itself wins: `off` switches the feature off, a path turns
/// it on also with the test model.
fn model_features(env: &str, provider: Option<&str>) -> Vec<(&'static str, &'static str)> {
    let configured =
        env_value(env, "NABS_MODEL_GATEWAY_CONFIG").is_some_and(|path| !path.is_empty());
    [
        (
            "DOCUMENTS_MAIL_ANALYSIS_CONFIG",
            "/etc/nabs/mail-analysis.json",
            configured,
        ),
        (
            "DOCUMENTS_EMBEDDING_CONFIG",
            "/etc/nabs/embedding.json",
            configured && provider.is_some_and(has_embedding_route),
        ),
    ]
    .into_iter()
    .filter(|(name, _, on)| *on && env_value(env, name).is_none())
    .map(|(name, path, _)| (name, path))
    .collect()
}

/// The Compose profiles of the model services and the services each starts.
const MODEL_SERVICES: [(&str, &str); 3] = [
    ("model", "model-gateway"),
    ("model", "registry-ledger"),
    ("model-mock", "model-mock"),
];

/// The model profiles to start: `model` (the gateway and the budget ledger) once compose.env
/// names a model provider (`NABS_MODEL_GATEWAY_CONFIG`), and `model-mock` too when that
/// configuration routes to the test model, which only tests and development choose
/// (`infrastructure/local-services/models.mock.yaml`). Without a provider there is no model:
/// the assistant is off and says so, and the test model never answers real users.
fn model_profiles(env: &str, provider: Option<&str>) -> Vec<&'static str> {
    if !env_value(env, "NABS_MODEL_GATEWAY_CONFIG").is_some_and(|path| !path.is_empty()) {
        return Vec::new();
    }
    let mock = provider.is_some_and(|text| text.contains("//model-mock:"));
    let mut profiles = vec!["model"];
    if mock {
        profiles.push("model-mock");
    }
    profiles
}

impl Stack {
    pub(crate) fn open(root: &Path, platform: &Path) -> Result<Self, StackError> {
        let config = DeploymentConfig::load(root).map_err(|_| StackError::NotInitialized)?;
        let root = DeploymentConfig::normalize_root(root).map_err(|_| StackError::UnsafeState)?;
        if ["installed.release", "install.intent"]
            .iter()
            .any(|name| root.join(name).exists())
        {
            return Err(StackError::LegacyInstall);
        }
        let dir = root.join(STATE);
        let install = read_install(&dir)?.ok_or(StackError::NotInitialized)?;
        read_private(&dir.join("compose.env"), 16 * 1024)?.ok_or(StackError::UnsafeState)?;
        let platform = absolute(platform)?;
        for name in ["compose.yaml", "compose.build.yaml", "images.lock"] {
            if !platform.join(name).is_file() {
                return Err(StackError::MissingPlatformFile(name));
            }
        }
        Ok(Self {
            dir,
            install,
            disposable: config.disposable(),
            deployment_id: config.deployment_id(),
            project: format!("nabs-{}", config.deployment_id().simple()),
            platform,
        })
    }

    /// The text of images.lock, the release manifest.
    pub(crate) fn lock_text(&self) -> Result<String, StackError> {
        let mut text = String::new();
        File::open(self.platform.join("images.lock"))?
            .take(LOCK_LIMIT)
            .read_to_string(&mut text)
            .map_err(|_| StackError::InvalidLock(0))?;
        Ok(text)
    }

    pub(crate) fn lock(&self) -> Result<BTreeMap<&'static str, Option<String>>, StackError> {
        parse_lock(&self.lock_text()?)
    }

    pub(crate) fn save(&self, selection: &Selection) -> Result<(), StackError> {
        let data = serde_json::to_vec_pretty(selection).map_err(|_| StackError::Encode)?;
        let pending = tempfile::NamedTempFile::new_in(&self.dir)?;
        fs::write(pending.path(), data)?;
        pending
            .persist(self.dir.join("selection.json"))
            .map_err(|error| StackError::from(error.error))?;
        Ok(())
    }

    /// The directory of the host agent's socket, mounted into Diagnostics.
    pub(crate) fn agent_dir(&self) -> Result<PathBuf, StackError> {
        let dir = self.dir.join("agent");
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            // Diagnostics runs as another user and must reach the socket.
            builder.mode(0o711);
        }
        match builder.create(&dir) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error.into()),
            _ => Ok(dir),
        }
    }

    /// The image selection of the last `up`, or the lock with local placeholders.
    pub(crate) fn selection(&self) -> Result<Selection, StackError> {
        if let Some(data) = read_private(&self.dir.join("selection.json"), 16 * 1024)? {
            return serde_json::from_slice(&data).map_err(|_| StackError::UnsafeState);
        }
        let images = self
            .lock()?
            .into_iter()
            .map(|(name, reference)| (variable(name), reference.unwrap_or_else(|| local_tag(name))))
            .collect();
        Ok(Selection {
            images,
            build: false,
            profiles: Vec::new(),
            previous: BTreeMap::new(),
            sources: BTreeMap::new(),
            expose_keycloak_admin: false,
            release: None,
        })
    }

    fn workspace_config(&self, selection: &Selection) -> &'static str {
        // An older UI rejects unknown sign-in fields. Keep its original mount
        // for independent image rollbacks and before the first full start.
        let name = selection.workspace_config_name();
        let fallback = "demo-oidc.json";
        let Ok(lock) = self.lock() else {
            return fallback;
        };
        let selected = |service: &str, source: &str| {
            let Some(image) = selection.images.get(&variable(service)) else {
                return false;
            };
            lock[service].as_ref() == Some(image)
                || (selection.sources.contains_key(source) && *image == local_tag(service))
        };
        let config = self.dir.join(name).symlink_metadata();
        if config.is_ok_and(|m| m.is_file())
            && selected("ui", "NABS_UI_DIR")
            && selected("registry", "NABS_BACKEND_DIR")
            && (!selection.purchasing() || selected("procurement", "NABS_BACKEND_DIR"))
        {
            name
        } else {
            fallback
        }
    }

    pub(crate) fn compose(&self, selection: &Selection) -> Command {
        use sha2::{Digest, Sha256};
        // Recreate the proxy for changed bind-mounted configuration, not each release.
        let mut proxy = Sha256::new();
        for file in ["Caddyfile", "maintenance.html"] {
            if let Ok(bytes) = fs::read(self.platform.join("infrastructure/proxy").join(file)) {
                proxy.update(bytes);
            }
        }
        if let Ok(bytes) = fs::read(self.dir.join("tls/site.pem")) {
            proxy.update(bytes);
        }
        let mut command = Command::new("docker");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("COMPOSE_") {
                command.env_remove(name);
            }
        }
        command
            .arg("compose")
            .arg("--project-directory")
            .arg(&self.platform)
            .arg("--project-name")
            .arg(&self.project)
            .arg("--file")
            .arg(self.platform.join("compose.yaml"));
        if selection.build {
            command
                .arg("--file")
                .arg(self.platform.join("compose.build.yaml"));
        }
        command
            .arg("--env-file")
            .arg(self.dir.join("compose.env"))
            // Diagnostics checks the host agent's deployment and user.
            .env("NABS_DEPLOYMENT_ID", self.deployment_id.to_string())
            .env("NABS_OPERATOR_UID", operator_uid().to_string())
            .env("NABS_PROFILES", selection.profiles.join(","))
            .env("NABS_PROXY_REVISION", hex::encode(proxy.finalize()))
            .env("NABS_WORKSPACE_CONFIG", self.workspace_config(selection))
            .env(
                "NABS_KEYCLOAK_ADMIN_LISTEN",
                self.install
                    .keycloak_admin_listen(selection.expose_keycloak_admin)
                    .to_string(),
            )
            .envs(&selection.images)
            .envs(&selection.sources);
        // Recreate Registry when its model settings change.
        let models = fs::read(self.dir.join("workspace-models.json")).unwrap_or_default();
        command.env("NABS_MODELS_REVISION", hex::encode(Sha256::digest(models)));
        let (env, provider) = self.model_provider();
        for (name, path) in model_features(&env, provider.as_deref()) {
            command.env(name, path);
        }
        for profile in selection
            .profiles
            .iter()
            .map(String::as_str)
            .chain(model_profiles(&env, provider.as_deref()))
        {
            command.args(["--profile", profile]);
        }
        command
    }

    /// compose.env and the text of the operator's model provider configuration, if any.
    fn model_provider(&self) -> (String, Option<String>) {
        let env = fs::read_to_string(self.dir.join("compose.env")).unwrap_or_default();
        let provider = self
            .model_provider_config(&env)
            .and_then(|path| fs::read_to_string(path).ok());
        (env, provider)
    }

    /// Stop and remove the model services whose profile is off, such as the test model and
    /// gateway of an installation from before it needed a provider: Compose leaves the
    /// containers of a profile that is no longer selected running.
    fn remove_model_services(&self, selection: &Selection) -> Result<(), StackError> {
        let (env, provider) = self.model_provider();
        let on = model_profiles(&env, provider.as_deref());
        let off: Vec<&str> = MODEL_SERVICES
            .iter()
            .filter(|(profile, _)| !on.contains(profile))
            .map(|(_, service)| *service)
            .collect();
        if off.is_empty() {
            return Ok(());
        }
        let mut command = self.compose(selection);
        for (profile, _) in MODEL_SERVICES {
            command.args(["--profile", profile]);
        }
        command.args(["rm", "--stop", "--force"]).args(off);
        run(command, "rm", Duration::from_secs(300))
    }

    /// The operator's model provider configuration (`NABS_MODEL_GATEWAY_CONFIG`; a relative
    /// path is relative to the platform checkout, as for Compose).
    fn model_provider_config(&self, env: &str) -> Option<PathBuf> {
        env_value(env, "NABS_MODEL_GATEWAY_CONFIG")
            .filter(|path| !path.is_empty())
            .map(|path| self.platform.join(path))
    }

    /// Service, ID and status of the stack's containers, one per line; empty if unknown.
    fn containers(&self) -> String {
        Command::new("docker")
            .args(["ps", "--all", "--filter"])
            .arg(format!("label=com.docker.compose.project={}", self.project))
            .args([
                "--format",
                "{{.Label \"com.docker.compose.service\"}}\t{{.ID}}\t{{.Status}}",
            ])
            .stderr(Stdio::null())
            .output()
            .ok()
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .unwrap_or_default()
    }

    /// Whether the stack has containers, running or stopped.
    fn has_containers(&self, selection: &Selection) -> Result<bool, StackError> {
        let output = self
            .compose(selection)
            .args(["ps", "--all", "--quiet"])
            .stderr(Stdio::inherit())
            .output()
            .map_err(|error| match error.kind() {
                io::ErrorKind::NotFound => StackError::DockerMissing,
                kind => StackError::Io(kind),
            })?;
        if !output.status.success() {
            return Err(StackError::Compose("ps"));
        }
        Ok(!output.stdout.trim_ascii().is_empty())
    }

    /// The entry point carries no application data and must keep serving the notice.
    pub(crate) fn services_except_proxy(
        &self,
        selection: &Selection,
    ) -> Result<Vec<String>, StackError> {
        let output = self
            .compose(selection)
            .args(["config", "--services"])
            .output()?;
        let list = String::from_utf8(output.stdout).map_err(|_| StackError::Compose("config"))?;
        let services: Vec<_> = list
            .lines()
            .filter(|name| *name != "proxy")
            .map(String::from)
            .collect();
        if !output.status.success()
            || services.is_empty()
            || !list.lines().any(|name| name == "proxy")
        {
            return Err(StackError::Compose("config"));
        }
        Ok(services)
    }
}

fn checkout(path: &Path, marker: &str, repository: &'static str) -> Result<PathBuf, StackError> {
    let path = absolute(path)?;
    if !path.join(marker).is_file() {
        return Err(StackError::InvalidCheckout(
            path.display().to_string(),
            repository,
        ));
    }
    Ok(path)
}

/// Run a Compose command with its output shown to the operator on standard error.
pub(crate) fn run(
    command: Command,
    operation: &'static str,
    timeout: Duration,
) -> Result<(), StackError> {
    run_watched(command, operation, timeout, || {})
}

/// The same, calling `watch` every second while the command runs.
fn run_watched(
    mut command: Command,
    operation: &'static str,
    timeout: Duration,
    mut watch: impl FnMut(),
) -> Result<(), StackError> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::from(io::stderr()))
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => StackError::DockerMissing,
            kind => StackError::Io(kind),
        })?;
    let started = Instant::now();
    let mut watched = started;
    loop {
        if let Some(status) = child.try_wait()? {
            return match status.success() {
                true => Ok(()),
                false => Err(StackError::Compose(operation)),
            };
        }
        if started.elapsed() > timeout {
            crate::docker::kill_process_group(&mut child)?;
            child.wait()?;
            return Err(StackError::Timeout(operation));
        }
        if watched.elapsed() >= Duration::from_secs(1) {
            watch();
            watched = Instant::now();
        }
        sleep(Duration::from_millis(100));
    }
}

/// Start the core and the selected profiles, pulling pinned images (or building them
/// from checkouts), and wait until every service with a health check is healthy.
pub fn up(root: &Path, platform: &Path, options: &UpOptions) -> Result<UpReport, StackError> {
    let stack = Stack::open(root, platform)?;
    start(&stack, options, false)
}

/// Pull or build the selected images and start them; `recreate` also replaces running
/// containers whose image did not change, so that changed bind-mounted files apply.
fn start(stack: &Stack, options: &UpOptions, recreate: bool) -> Result<UpReport, StackError> {
    // Installations from before mailbox settings in Administration or the e-invoice
    // hand-off get their keys here.
    generate::keys(&stack.dir)?;
    let (env, provider) = stack.model_provider();
    let model = !model_profiles(&env, provider.as_deref()).is_empty();
    let assistant_switched_off =
        generate::model_settings(&stack.dir, stack.install.company, model)?;
    let lock = stack.lock()?;
    let backend = options
        .backend
        .as_deref()
        .map(|path| checkout(path, "services/master-data/Dockerfile", "core"))
        .transpose()?;
    let ui = options
        .ui
        .as_deref()
        .map(|path| checkout(path, "Dockerfile", "ui"))
        .transpose()?;
    let mut profiles = options.profiles.clone();
    if profiles.contains(&StackProfile::All) {
        profiles = StackProfile::BUSINESS.to_vec();
    }
    profiles.sort();
    profiles.dedup();

    let mut images = BTreeMap::new();
    let mut builds = Vec::new();
    let mut pinned = Vec::new();
    let mut missing = Vec::new();
    for (name, profile, source) in IMAGES {
        let selected = profile.is_none_or(|profile| profiles.contains(&profile));
        let build = match source {
            Source::Backend(service) if backend.is_some() => Some(service),
            Source::Ui if ui.is_some() => Some("ui"),
            _ => None,
        };
        let reference = match (build, &lock[name]) {
            (Some(service), _) => {
                if selected {
                    builds.push(service);
                }
                local_tag(name)
            }
            (None, Some(reference)) => {
                if selected {
                    pinned.push(reference.clone());
                }
                reference.clone()
            }
            (None, None) => {
                if selected {
                    missing.push(name);
                }
                local_tag(name)
            }
        };
        images.insert(variable(name), reference);
    }
    if !missing.is_empty() {
        return Err(StackError::Unpublished(missing.join(", ")));
    }
    let mut sources = BTreeMap::new();
    if let Some(path) = &backend {
        sources.insert("NABS_BACKEND_DIR".to_owned(), path.clone());
    }
    if let Some(path) = &ui {
        sources.insert("NABS_UI_DIR".to_owned(), path.clone());
    }
    let selection = Selection {
        release: builds
            .is_empty()
            .then(|| crate::release::checkout(&stack.platform))
            .flatten(),
        images,
        build: !builds.is_empty(),
        profiles: profiles.iter().map(|p| p.name().to_owned()).collect(),
        previous: BTreeMap::new(),
        sources,
        expose_keycloak_admin: options.expose_keycloak_admin,
    };
    generate::workspace_config(&stack.dir, &selection, stack.disposable)?;
    stack.save(&selection)?;

    if !builds.is_empty() {
        let mut command = stack.compose(&selection);
        command.arg("build").args(&builds);
        run(command, "build", BUILD_TIMEOUT)?;
    }
    // Locally built images are shared by services without their own `build:` (for
    // example registry-ledger), so pull only what is not present yet.
    let mut command = stack.compose(&selection);
    command.args([
        "pull",
        "--ignore-buildable",
        "--policy",
        "missing",
        "--quiet",
    ]);
    run(command, "pull", PULL_TIMEOUT)?;
    // With a build overlay, `--ignore-buildable` also skips the services pinned in
    // images.lock, so pull those by digest explicitly.
    if selection.build {
        for reference in &pinned {
            let mut command = Command::new("docker");
            command.args(["pull", "--quiet", reference.as_str()]);
            run(command, "pull", PULL_TIMEOUT)?;
        }
    }
    stack.remove_model_services(&selection)?;
    stack.start_selected(&selection, options.wait_timeout, recreate)?;
    Ok(UpReport {
        release: selection.release,
        url: origin(&stack.install.host, stack.install.port),
        profiles,
        built: builds,
        admin_user: "admin",
        admin_password_file: stack.dir.join("admin-password"),
        ca_certificate: stack.dir.join("tls/ca.pem"),
        expiring_certificates: generate::expiring(&stack.dir, OffsetDateTime::now_utc()),
        admin_endpoints: stack.install.admin_endpoints(options.expose_keycloak_admin),
        assistant_switched_off,
    })
}

/// Stop and remove the containers of every profile; data volumes stay unless `volumes`.
impl Stack {
    /// `docker compose up` of an already pulled or built selection, waiting for health.
    pub(crate) fn start_selected(
        &self,
        selection: &Selection,
        wait_timeout: u64,
        recreate: bool,
    ) -> Result<(), StackError> {
        self.agent_dir()?;
        let switch = maintenance::Maintenance::open(self)?;
        let wait = wait_timeout.to_string();
        let mut command = self.compose(selection);
        let args = [
            "up",
            "--detach",
            "--no-build",
            "--pull",
            "never",
            "--remove-orphans",
            "--wait",
            "--wait-timeout",
            &wait,
        ];
        let timeout = Duration::from_secs(wait_timeout.saturating_add(300));
        command.args(args);
        if recreate {
            let services = self.services_except_proxy(selection)?;
            command.arg("--force-recreate").args(&services);
            let before: BTreeMap<_, _> = maintenance::containers(&self.containers())
                .filter(|(service, ..)| services.iter().any(|name| name == service))
                .map(|(service, id, _)| (service.to_owned(), id.to_owned()))
                .collect();
            switch.step(maintenance::Step::Services, false);
            run_watched(command, "up", timeout, || {
                let mut states = maintenance::service_states(&self.containers(), &before);
                states.remove("proxy");
                switch.services(states);
            })?;
            // Reconcile the proxy last, without forcing a restart on every release.
            command = self.compose(selection);
            command.args(args).args(["--no-deps", "proxy"]);
        }
        run(command, "up", timeout)?;
        switch.release(selection.release.as_deref())
    }
}

/// What `update` changed: generated values it added, whether the administrator's
/// permissions changed, and the images that now differ from the last start.
#[derive(Serialize)]
pub struct UpdateReport {
    pub added_settings: Vec<&'static str>,
    pub administrator_permissions_updated: bool,
    /// Model settings in which the routes got their neutral names (once).
    pub renamed_model_routes: Vec<PathBuf>,
    pub changed_images: Vec<String>,
    pub up: UpReport,
}

/// Bring an installation to the platform checkout it runs from: add generated settings a
/// newer compose.yaml needs (existing ones stay), give the administrator the permissions of
/// the current release, then start the remembered profiles from images.lock (or the
/// remembered checkouts) and recreate every container so changed configuration applies.
pub fn update(root: &Path, platform: &Path, wait_timeout: u64) -> Result<UpdateReport, StackError> {
    let stack = Stack::open(root, platform)?;
    if std::env::var_os("NABSCTL_AGENT_UPDATE").is_some()
        && maintenance::Maintenance::open(&stack)?.status()?.is_some()
    {
        return apply_update(&stack, wait_timeout);
    }
    let hold = maintenance::Update::begin(
        &stack,
        format!("uid:{}", operator_uid()),
        &[maintenance::Step::Download, maintenance::Step::Services],
    )?;
    let result = apply_update(&stack, wait_timeout);
    hold.finish(result.as_ref().err().map(
        |_| "Update failed. Check the installation. / Update fehlgeschlagen. Installation prüfen.",
    ))?;
    result
}

fn apply_update(stack: &Stack, wait_timeout: u64) -> Result<UpdateReport, StackError> {
    let previous = stack.selection()?;
    let administrator = stack
        .platform
        .join("infrastructure/identity/administrator.json");
    let administrator = read_limited(&administrator, 64 * 1024)?.ok_or(
        StackError::MissingPlatformFile("infrastructure/identity/administrator.json"),
    )?;
    let refreshed = generate::refresh(&stack.dir, &stack.install, &administrator)?;
    // Once: the model routes got neutral names (erp-assistant is now assistant, ...).
    let env = fs::read_to_string(stack.dir.join("compose.env")).unwrap_or_default();
    let mut model_files = vec![
        stack.dir.join("workspace-models.json"),
        stack.dir.join("mail-analysis.json"),
    ];
    model_files.extend(stack.model_provider_config(&env));
    let renamed_model_routes = generate::rename_routes(&model_files)?;
    let up = start(
        stack,
        &remembered(&previous, &previous.profiles, wait_timeout),
        true,
    )?;
    let current = stack.selection()?;
    let changed_images = current
        .images
        .iter()
        .filter(|(name, reference)| previous.images.get(*name) != Some(*reference))
        .map(|(name, _)| {
            name.trim_start_matches("NABS_IMAGE_")
                .to_ascii_lowercase()
                .replace('_', "-")
        })
        .collect();
    Ok(UpdateReport {
        added_settings: refreshed.added,
        administrator_permissions_updated: refreshed.policy_updated,
        renamed_model_routes,
        changed_images,
        up,
    })
}

/// What `renew-certificates` changed.
#[derive(Serialize)]
pub struct RenewReport {
    /// The new local CA; browsers that trusted the old one must trust it.
    pub ca_certificate: PathBuf,
    /// The site has the operator's own certificate, which stays.
    pub own_site_certificate: bool,
    /// The containers were recreated with the new certificates; without containers the next
    /// `up` uses them.
    pub restarted: bool,
}

/// Issue new certificates for the site and the model gateway under a new local CA and
/// recreate the existing containers, which read them only when they start.
pub fn renew_certificates(
    root: &Path,
    platform: &Path,
    wait_timeout: u64,
) -> Result<RenewReport, StackError> {
    let stack = Stack::open(root, platform)?;
    let selection = stack.selection()?;
    let containers = stack.has_containers(&selection)?;
    let hold = maintenance::Update::begin(
        &stack,
        format!("uid:{}", operator_uid()),
        &[maintenance::Step::Services],
    )?;
    let result = generate::renew(&stack.dir, &stack.install.host).and_then(|own| {
        if containers {
            stack.start_selected(&selection, wait_timeout, true)?;
        }
        Ok(RenewReport {
            ca_certificate: stack.dir.join("tls/ca.pem"),
            own_site_certificate: own,
            restarted: containers,
        })
    });
    hold.finish(result.as_ref().err().map(
        |_| "Certificate renewal failed. Check the installation. / Zertifikatserneuerung fehlgeschlagen. Installation prüfen.",
    ))?;
    result
}

/// The images that run another reference than their release names: services updated or
/// rolled back on their own from the admin panel. Empty when the release is unknown.
pub(crate) fn deviations(platform: &Path, selection: &Selection) -> Vec<&'static str> {
    let Some(lock) = selection
        .release
        .as_deref()
        .and_then(|name| crate::release::lock_text(platform, name))
    else {
        return Vec::new();
    };
    let Ok(lock) = parse_lock(&lock) else {
        return Vec::new();
    };
    lock.into_iter()
        .filter(|(name, reference)| {
            reference.as_ref().is_some_and(|reference| {
                selection
                    .images
                    .get(&variable(name))
                    .is_some_and(|installed| installed != reference)
            })
        })
        .map(|(name, _)| name)
        .collect()
}

/// What `status` shows: the running release and what differs from it.
#[derive(Serialize)]
pub struct StatusReport {
    pub url: String,
    /// False until the first `nabsctl up`.
    pub started: bool,
    /// The release the stack was started with; none for a development build.
    pub release: Option<String>,
    /// The release of the platform checkout when it differs: `nabsctl update` installs it.
    pub checkout_release: Option<String>,
    pub profiles: Vec<String>,
    pub development_build: bool,
    /// Images updated or rolled back on their own, so they differ from the release.
    pub differs_from_release: Vec<&'static str>,
    /// Certificates to renew soon.
    pub expiring_certificates: Vec<ExpiringCertificate>,
}

/// The release the installation runs, read without touching the stack or the network.
pub fn status(root: &Path, platform: &Path) -> Result<StatusReport, StackError> {
    let stack = Stack::open(root, platform)?;
    let selection = stack.selection()?;
    let checkout = crate::release::checkout(&stack.platform);
    Ok(StatusReport {
        url: origin(&stack.install.host, stack.install.port),
        started: stack.dir.join("selection.json").try_exists()?,
        checkout_release: checkout.filter(|name| Some(name) != selection.release.as_ref()),
        differs_from_release: deviations(&stack.platform, &selection),
        expiring_certificates: generate::expiring(&stack.dir, OffsetDateTime::now_utc()),
        release: selection.release,
        profiles: selection.profiles,
        development_build: selection.build,
    })
}

/// The options of the last start: its checkouts and the given profile names.
fn remembered(selection: &Selection, profiles: &[String], wait_timeout: u64) -> UpOptions {
    UpOptions {
        profiles: profiles
            .iter()
            .filter_map(|name| {
                StackProfile::BUSINESS
                    .into_iter()
                    .find(|profile| profile.name() == name)
            })
            .collect(),
        backend: selection.sources.get("NABS_BACKEND_DIR").cloned(),
        ui: selection.sources.get("NABS_UI_DIR").cloned(),
        wait_timeout,
        expose_keycloak_admin: selection.expose_keycloak_admin,
    }
}

/// Start a restored stack with the profiles it was backed up with.
pub(crate) fn start_profiles(
    stack: &Stack,
    profiles: &[String],
    wait_timeout: u64,
) -> Result<UpReport, StackError> {
    let selection = stack.selection()?;
    start(
        stack,
        &remembered(&selection, profiles, wait_timeout),
        false,
    )
}

fn read_limited(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, StackError> {
    let mut data = Vec::new();
    match File::open(path) {
        Ok(file) => file.take(limit + 1).read_to_end(&mut data)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if data.len() as u64 > limit {
        return Err(StackError::UnsafeState);
    }
    Ok(Some(data))
}

pub fn down(root: &Path, platform: &Path, volumes: bool) -> Result<(), StackError> {
    let stack = Stack::open(root, platform)?;
    let mut selection = stack.selection()?;
    selection.profiles = vec!["*".to_owned()];
    let mut command = stack.compose(&selection);
    command.args(["down", "--remove-orphans"]);
    if volumes {
        command.arg("--volumes");
    }
    run(command, "down", Duration::from_secs(600))
}

/// Whether `reset` may go on: only on a disposable deployment, and there either with `yes`
/// or after the operator typed the host name (`ask` is called only then).
pub fn confirm_reset(
    disposable: bool,
    yes: bool,
    host: &str,
    ask: impl FnOnce() -> Option<String>,
) -> Result<(), StackError> {
    if !disposable {
        return Err(StackError::NotDisposable);
    }
    if yes {
        return Ok(());
    }
    match ask() {
        Some(typed) if typed.trim() == host => Ok(()),
        _ => Err(StackError::NotConfirmed),
    }
}

/// The host name users open; `reset` asks the operator to type it.
pub fn host(root: &Path, platform: &Path) -> Result<String, StackError> {
    Ok(Stack::open(root, platform)?.install.host)
}

/// Delete the data volumes of a disposable deployment and start the remembered profiles
/// again on empty data; `.nabs/` (settings, secrets, TLS, deployment ID) and what the AI models
/// cost this month stay, so a nightly reset does not renew the budget. The caller checks
/// [`confirm_reset`] first.
pub fn reset(root: &Path, platform: &Path, wait_timeout: u64) -> Result<UpReport, StackError> {
    let config = DeploymentConfig::load(root).map_err(|_| StackError::NotInitialized)?;
    if !config.disposable() {
        return Err(StackError::NotDisposable);
    }
    let stack = Stack::open(root, platform)?;
    let selection = stack.selection()?;
    down(root, platform, false)?;
    let volumes = data_volumes(&stack.project)?;
    if !volumes.is_empty() {
        let mut command = Command::new("docker");
        command.args(["volume", "rm"]).args(volumes);
        run(command, "volume rm", Duration::from_secs(600))?;
    }
    start_profiles(&stack, &selection.profiles, wait_timeout)
}

/// The Docker volumes Compose created for `project`, without the models' cost ledger.
fn data_volumes(project: &str) -> Result<Vec<String>, StackError> {
    let output = Command::new("docker")
        .args(["volume", "ls", "--filter"])
        .arg(format!("label=com.docker.compose.project={project}"))
        .args([
            "--format",
            "{{.Label \"com.docker.compose.volume\"}}\t{{.Name}}",
        ])
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(StackError::Compose("volume ls"));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(volume, _)| *volume != "registry-ledger")
        .map(|(_, name)| name.to_owned())
        .collect())
}

/// Manage users and roles of the installation's company through the running Registry.
pub fn access(
    root: &Path,
    platform: &Path,
    command: &AccessCommand,
) -> Result<serde_json::Value, StackError> {
    let stack = Stack::open(root, platform)?;
    let mut answer = access::run(&stack, command)?;
    if let Some(token) = answer["invitation"]["token"].as_str() {
        let origin = origin(&stack.install.host, stack.install.port);
        answer["invitation"]["link"] = format!("{origin}/invitation#{token}").into();
    }
    Ok(answer)
}

/// Run any `docker compose` subcommand against the stack (logs, ps, exec, ...).
pub fn passthrough(
    root: &Path,
    platform: &Path,
    args: &[OsString],
) -> Result<ExitStatus, StackError> {
    let stack = Stack::open(root, platform)?;
    let selection = stack.selection()?;
    let mut command = stack.compose(&selection);
    command.args(args);
    command.status().map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => StackError::DockerMissing,
        kind => StackError::Io(kind),
    })
}

#[cfg(test)]
mod tests;

/// The user that runs nabsctl and the host agent.
pub(crate) fn operator_uid() -> u32 {
    #[cfg(unix)]
    {
        rustix::process::geteuid().as_raw()
    }
    #[cfg(not(unix))]
    {
        0
    }
}
