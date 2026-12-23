//! The host agent: Diagnostics asks it over a Unix socket to restart, update or roll
//! back one service of this installation. It serves one request at a time.

mod release_update;

use std::{
    cell::Cell,
    fs::{self, Permissions},
    io::{self, Read},
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    backup, docker, release,
    stack::maintenance::Maintenance,
    stack::{self, IMAGES, Selection, Stack, StackError},
};

/// The user of the Diagnostics image; only it may talk to the agent.
pub const DIAGNOSTICS_UID: u32 = 10001;
const SOCKET: &str = "agent.sock";
const HISTORY: &str = "agent-history.json";
const MAX_HISTORY: usize = 50;
const MAX_REQUEST: usize = 4096;
const PREVIEW_MS: u64 = 60_000;
const WAIT_TIMEOUT: u64 = 300;
const PULL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MODEL_TIMEOUT: Duration = Duration::from_secs(60);
/// How often the agent fetches platform main to look for a newer release.
const RELEASE_CHECK: Duration = Duration::from_secs(10 * 60);

/// The services offered one at a time, named like their image in images.lock. Diagnostics
/// (which would replace itself), Keycloak and the one-shot jobs follow `nabsctl update`.
const SERVICES: [&str; 8] = [
    "master-data",
    "registry",
    "documents",
    "ui",
    "sales",
    "procurement",
    "inventory",
    "manufacturing",
];

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    #[default]
    Restart,
    Update,
    Rollback,
    /// The whole stack to a newer release (`update_release`).
    ReleaseUpdate,
}

impl Operation {
    fn is_restart(&self) -> bool {
        *self == Self::Restart
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Target {
    deployment_id: Uuid,
    service_id: String,
    #[serde(default, skip_serializing_if = "Operation::is_restart")]
    operation: Operation,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Change {
    from: String,
    to: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Running,
    Exited,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    revision: Uuid,
    state: State,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    change: Option<Change>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Preview {
    preview_id: Uuid,
    target: Target,
    snapshot: Snapshot,
    expires_at_unix_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Dispatch {
    actor_id: Uuid,
    preview: Preview,
    confirm_restart: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MaintenanceChange {
    deployment_id: Uuid,
    on: bool,
    reason: Option<String>,
    revision: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Maintenance {
        actor_id: Uuid,
        change: MaintenanceChange,
        expires_at_unix_ms: u64,
    },
    Snapshot {
        target: Target,
    },
    Releases {},
    Host {},
    Execute {
        dispatch: Dispatch,
    },
    ReleasePlan {
        deployment_id: Uuid,
        release: String,
    },
    UpdateRelease {
        actor_id: Uuid,
        deployment_id: Uuid,
        release: String,
        confirm_update: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    InvalidRequest,
    ConfirmationRequired,
    /// Too little free disk space for the backup and the new images.
    InsufficientSpace,
    TargetDenied,
    PreviewGone,
    StateChanged,
    HostUnavailable,
    NoChange,
    RecoveryRequired,
    RestartVerified,
    UpdateVerified,
    RolledBack,
}

impl Reason {
    fn reply(self) -> Reply {
        let state = match self {
            Self::RestartVerified => "restarted",
            Self::UpdateVerified => "updated",
            Self::RolledBack => "rolled_back",
            Self::RecoveryRequired => "recovery_required",
            _ => "not_started",
        };
        Reply::Progress {
            state,
            reason: self,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct Release {
    service_id: &'static str,
    installed: String,
    available: Option<String>,
    previous: Option<String>,
    differs_from_release: bool,
}

/// A third-party part of the stack and its version.
#[derive(Debug, PartialEq, Eq, Serialize)]
struct Component {
    id: &'static str,
    version: String,
}

/// What the admin panel shows of the machine; what cannot be read is absent.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
struct Host {
    disk_free_bytes: Option<u64>,
    disk_total_bytes: Option<u64>,
    memory_available_bytes: Option<u64>,
    memory_total_bytes: Option<u64>,
    last_backup_at_unix_ms: Option<u64>,
}

impl Host {
    fn read(stack: &Stack) -> Self {
        let disk = docker::storage_dir().map_or_else(|| stack.dir.clone(), PathBuf::from);
        let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
        Self {
            disk_free_bytes: docker::free_bytes(&disk),
            disk_total_bytes: docker::total_bytes(&disk),
            memory_available_bytes: docker::memory(&meminfo, "MemAvailable:"),
            memory_total_bytes: docker::memory(&meminfo, "MemTotal:"),
            last_backup_at_unix_ms: stack
                .dir
                .parent()
                .and_then(|root| backup::latest(&root.join("backups")))
                .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                .and_then(|age| u64::try_from(age.as_millis()).ok()),
        }
    }
}

/// One operation the agent ran, kept for the admin panel.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    at_unix_ms: u64,
    actor_id: Uuid,
    service_id: String,
    operation: Operation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    change: Option<Change>,
    outcome: Reason,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Reply {
    Maintenance {
        on: bool,
    },
    Snapshot(Snapshot),
    Host(Host),
    ReleasePlan(release_update::Plan),
    Releases {
        services: Vec<Release>,
        history: Vec<Record>,
        release: Option<String>,
        /// A newer release on platform main; absent when the host could not check.
        available_release: Option<String>,
        whats_new: Vec<release::Notes>,
        components: Vec<Component>,
    },
    Progress {
        state: &'static str,
        reason: Reason,
    },
}

struct Agent {
    root: PathBuf,
    platform: PathBuf,
    /// The newest release on platform main at the last check; none if it failed.
    latest: Arc<Mutex<Option<String>>>,
    /// Set after a verified release update: the agent exits so that the new nabsctl starts.
    restart: Cell<bool>,
}

/// The services of one image and what the agent knows about them.
struct Subject {
    stack: Stack,
    selection: Selection,
    service: &'static str,
    variable: String,
}

impl Agent {
    fn open(&self) -> Result<(Stack, Selection), Reason> {
        let stack = Stack::open(&self.root, &self.platform).map_err(|_| Reason::HostUnavailable)?;
        let selection = stack.selection().map_err(|_| Reason::HostUnavailable)?;
        Ok((stack, selection))
    }

    fn handle(&self, request: Request) -> Result<Reply, Reason> {
        match request {
            Request::Maintenance {
                actor_id,
                change,
                expires_at_unix_ms,
            } => {
                if actor_id.is_nil() || !valid_at(expires_at_unix_ms, unix_ms()?) {
                    return Err(Reason::InvalidRequest);
                }
                let (stack, _) = self.open()?;
                if change.deployment_id != stack.deployment_id {
                    return Err(Reason::TargetDenied);
                }
                let switch = Maintenance::open(&stack).map_err(|_| Reason::HostUnavailable)?;
                let _lock = switch.lock().map_err(|_| Reason::StateChanged)?;
                let current = switch.status().map_err(|_| Reason::HostUnavailable)?;
                match (change.on, change.reason, change.revision) {
                    (true, Some(reason), None) if current.is_none() => {
                        switch.on(actor_id.to_string(), &reason, None).map_err(
                            |error| match error {
                                StackError::Refused(_) => Reason::InvalidRequest,
                                _ => Reason::HostUnavailable,
                            },
                        )?;
                    }
                    (false, None, Some(revision))
                        if current.is_some_and(|s| s.notice.revision == revision) =>
                    {
                        switch.off().map_err(|_| Reason::RecoveryRequired)?;
                    }
                    _ => return Err(Reason::StateChanged),
                }
                log(json!({"event":"maintenance", "actor_id":actor_id, "on":change.on}));
                Ok(Reply::Maintenance { on: change.on })
            }
            Request::Releases {} => {
                let (stack, selection) = self.open()?;
                let latest = self.latest.lock().ok().and_then(|latest| latest.clone());
                let installed = selection.release.clone();
                let available_release =
                    latest.filter(|latest| release::newer(latest, installed.as_deref()));
                Ok(Reply::Releases {
                    services: releases(&stack, &selection)?,
                    history: history(&stack),
                    whats_new: release::notes(
                        &stack.platform,
                        installed.as_deref(),
                        available_release.as_deref(),
                    ),
                    components: components(&stack, &selection),
                    release: installed,
                    available_release,
                })
            }
            Request::Host {} => Ok(Reply::Host(Host::read(&self.open()?.0))),
            Request::Snapshot { target } => {
                let subject = self.subject(&target)?;
                Ok(Reply::Snapshot(subject.snapshot(target.operation)?))
            }
            Request::Execute { dispatch } => self.execute(dispatch).map(Reason::reply),
            Request::ReleasePlan {
                deployment_id,
                release,
            } => self
                .release_plan(deployment_id, &release)
                .map(Reply::ReleasePlan),
            Request::UpdateRelease {
                actor_id,
                deployment_id,
                release,
                confirm_update,
            } => {
                if !confirm_update {
                    return Err(Reason::ConfirmationRequired);
                }
                if actor_id.is_nil() {
                    return Err(Reason::InvalidRequest);
                }
                Ok(self
                    .update_release(actor_id, deployment_id, &release)
                    .reply())
            }
        }
    }

    fn subject(&self, target: &Target) -> Result<Subject, Reason> {
        let (stack, selection) = self.open()?;
        if target.deployment_id != stack.deployment_id {
            return Err(Reason::TargetDenied);
        }
        let service = offered(&selection)
            .find(|service| *service == target.service_id)
            .ok_or(Reason::TargetDenied)?;
        // A development build has no published image to move between.
        if selection.build && !target.operation.is_restart() {
            return Err(Reason::TargetDenied);
        }
        Ok(Subject {
            variable: stack::variable(service),
            stack,
            selection,
            service,
        })
    }

    fn execute(&self, dispatch: Dispatch) -> Result<Reason, Reason> {
        if !dispatch.confirm_restart {
            return Err(Reason::ConfirmationRequired);
        }
        let preview = dispatch.preview;
        if dispatch.actor_id.is_nil() || preview.preview_id.is_nil() {
            return Err(Reason::InvalidRequest);
        }
        if !valid_at(preview.expires_at_unix_ms, unix_ms()?) {
            return Err(Reason::PreviewGone);
        }
        let operation = preview.target.operation;
        let subject = self.subject(&preview.target)?;
        if subject.snapshot(operation)? != preview.snapshot {
            return Err(Reason::StateChanged);
        }
        let switch = Maintenance::open(&subject.stack).map_err(|_| Reason::HostUnavailable)?;
        let _lock = switch.lock().map_err(|_| Reason::StateChanged)?;
        switch
            .service(Some(subject.service))
            .map_err(|_| Reason::HostUnavailable)?;
        let reason = match &preview.snapshot.change {
            None => subject.restart(),
            Some(change) => subject.replace(change),
        };
        switch.service(None).map_err(|_| Reason::RecoveryRequired)?;
        eprintln!(
            "{}",
            json!({
                "event": "service_operation",
                "actor_id": dispatch.actor_id,
                "preview_id": preview.preview_id,
                "service": subject.service,
                "operation": operation,
                "change": preview.snapshot.change,
                "outcome": reason,
            })
        );
        record(
            &subject.stack,
            Record {
                at_unix_ms: unix_ms()?,
                actor_id: dispatch.actor_id,
                service_id: subject.service.to_owned(),
                operation,
                change: preview.snapshot.change,
                outcome: reason,
            },
        );
        Ok(reason)
    }
}

/// The latest operations, newest first; an unreadable file counts as empty.
fn history(stack: &Stack) -> Vec<Record> {
    fs::read(stack.dir.join(HISTORY))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn record(stack: &Stack, entry: Record) {
    let mut entries = history(stack);
    entries.insert(0, entry);
    entries.truncate(MAX_HISTORY);
    let saved = serde_json::to_vec(&entries).ok().and_then(|data| {
        let pending = tempfile::NamedTempFile::new_in(&stack.dir).ok()?;
        fs::write(pending.path(), data).ok()?;
        pending.persist(stack.dir.join(HISTORY)).ok()
    });
    if saved.is_none() {
        eprintln!("{}", json!({"event": "history_not_saved"}));
    }
}

fn offered(selection: &Selection) -> impl Iterator<Item = &'static str> + '_ {
    IMAGES.into_iter().filter_map(|(name, profile, _)| {
        let running =
            profile.is_none_or(|profile| selection.profiles.iter().any(|p| p == profile.name()));
        (running && SERVICES.contains(&name)).then_some(name)
    })
}

fn releases(stack: &Stack, selection: &Selection) -> Result<Vec<Release>, Reason> {
    let lock = stack.lock().map_err(|_| Reason::HostUnavailable)?;
    let deviations = stack::deviations(&stack.platform, selection);
    offered(selection)
        .map(|service| {
            let variable = stack::variable(service);
            Ok(Release {
                service_id: service,
                installed: selection
                    .images
                    .get(&variable)
                    .cloned()
                    .ok_or(Reason::HostUnavailable)?,
                available: lock.get(service).cloned().flatten(),
                previous: selection.previous.get(&variable).cloned(),
                differs_from_release: deviations.contains(&service),
            })
        })
        .collect()
}

/// Keycloak from its image label, MongoDB and NATS from their tags in compose.yaml.
fn components(stack: &Stack, selection: &Selection) -> Vec<Component> {
    let compose = fs::read_to_string(stack.platform.join("compose.yaml")).unwrap_or_default();
    let tagged = |image: &str| {
        compose.lines().find_map(|line| {
            let (_, rest) = line.split_once(&format!(" {image}:"))?;
            let version: String = rest
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            (!version.is_empty()).then_some(version)
        })
    };
    let keycloak = selection
        .images
        .get(&stack::variable("keycloak"))
        .and_then(|reference| {
            let output = Command::new("docker")
                .args([
                    "image",
                    "inspect",
                    "--format",
                    "{{index .Config.Labels \"org.opencontainers.image.version\"}}",
                    reference,
                ])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()?;
            let label = String::from_utf8(output.stdout).ok()?;
            let version = label.trim().split('-').next()?.to_owned();
            (output.status.success()
                && !version.is_empty()
                && version.len() <= 32
                && version.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
            .then_some(version)
        });
    [
        ("keycloak", keycloak),
        ("mongodb", tagged("mongo")),
        ("nats", tagged("nats")),
    ]
    .into_iter()
    .filter_map(|(id, version)| {
        Some(Component {
            id,
            version: version?,
        })
    })
    .collect()
}

impl Subject {
    fn installed(&self) -> Result<&String, Reason> {
        self.selection
            .images
            .get(&self.variable)
            .ok_or(Reason::HostUnavailable)
    }

    fn change(&self, operation: Operation) -> Result<Option<Change>, Reason> {
        let installed = self.installed()?;
        let to = match operation {
            Operation::Restart => return Ok(None),
            Operation::Update => self
                .stack
                .lock()
                .map_err(|_| Reason::HostUnavailable)?
                .remove(self.service)
                .flatten(),
            Operation::Rollback => self.selection.previous.get(&self.variable).cloned(),
            Operation::ReleaseUpdate => return Err(Reason::InvalidRequest),
        };
        match to {
            Some(to) if to != *installed => Ok(Some(Change {
                from: installed.clone(),
                to,
            })),
            _ => Err(Reason::NoChange),
        }
    }

    /// The Compose services that run this image.
    fn services(&self) -> Result<Vec<String>, Reason> {
        let installed = self.installed()?;
        let mut command = self.stack.compose(&self.selection);
        command.args(["config", "--format", "json"]);
        let model: Value =
            serde_json::from_slice(&output(command)?).map_err(|_| Reason::HostUnavailable)?;
        let services: Vec<String> = model["services"]
            .as_object()
            .ok_or(Reason::HostUnavailable)?
            .iter()
            .filter(|(_, service)| service["image"].as_str() == Some(installed.as_str()))
            .map(|(name, _)| name.clone())
            .collect();
        match services.is_empty() {
            true => Err(Reason::TargetDenied),
            false => Ok(services),
        }
    }

    fn snapshot(&self, operation: Operation) -> Result<Snapshot, Reason> {
        let change = self.change(operation)?;
        let services = self.services()?;
        let mut command = self.stack.compose(&self.selection);
        command
            .args(["ps", "--all", "--format", "json"])
            .args(&services);
        let containers = containers(&output(command)?)?;
        let running = !containers.is_empty()
            && containers
                .iter()
                .all(|container| container["State"].as_str() == Some("running"));
        // The revision covers the selection, every container and the operation, so any
        // change in between makes the confirmation stale.
        let mut hash = Sha256::new();
        hash.update(serde_json::to_vec(&self.selection).map_err(|_| Reason::HostUnavailable)?);
        for container in &containers {
            for key in ["ID", "State", "Image"] {
                hash.update(container[key].as_str().unwrap_or_default());
                hash.update([0]);
            }
        }
        hash.update(format!("{operation:?}"));
        let revision =
            Uuid::from_slice(&hash.finalize()[..16]).map_err(|_| Reason::HostUnavailable)?;
        Ok(Snapshot {
            revision,
            state: if running {
                State::Running
            } else {
                State::Exited
            },
            change,
        })
    }

    fn up(&self, selection: &Selection, services: &[String], recreate: bool) -> bool {
        let wait = WAIT_TIMEOUT.to_string();
        let mut command = self.stack.compose(selection);
        command.args([
            "up",
            "--detach",
            "--no-build",
            "--no-deps",
            "--pull",
            "never",
            "--wait",
            "--wait-timeout",
            &wait,
        ]);
        if recreate {
            command.arg("--force-recreate");
        }
        command.args(services);
        stack::run(command, "up", Duration::from_secs(WAIT_TIMEOUT + 120)).is_ok()
    }

    fn restart(&self) -> Reason {
        match self.services() {
            Ok(services) if self.up(&self.selection, &services, true) => Reason::RestartVerified,
            Ok(_) => Reason::RecoveryRequired,
            Err(reason) => reason,
        }
    }

    /// Move the image's services to `change.to`; if they do not become healthy, return
    /// them to `change.from`.
    fn replace(&self, change: &Change) -> Reason {
        let Ok(services) = self.services() else {
            return Reason::HostUnavailable;
        };
        let mut next = self.selection.clone();
        next.images.insert(self.variable.clone(), change.to.clone());
        next.previous
            .insert(self.variable.clone(), change.from.clone());
        let mut pull = self.stack.compose(&next);
        pull.args(["pull", "--quiet"]).args(&services);
        // Nothing has changed until the new image is on the host.
        if stack::run(pull, "pull", PULL_TIMEOUT).is_err() || self.stack.save(&next).is_err() {
            return Reason::HostUnavailable;
        }
        if self.up(&next, &services, false) {
            return Reason::UpdateVerified;
        }
        if self.stack.save(&self.selection).is_ok() && self.up(&self.selection, &services, false) {
            Reason::RolledBack
        } else {
            Reason::RecoveryRequired
        }
    }
}

fn output(mut command: Command) -> Result<Vec<u8>, Reason> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|_| Reason::HostUnavailable)?;
    let mut stdout = Vec::new();
    child
        .stdout
        .take()
        .ok_or(Reason::HostUnavailable)?
        .take(4 * 1024 * 1024)
        .read_to_end(&mut stdout)
        .map_err(|_| Reason::HostUnavailable)?;
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().map_err(|_| Reason::HostUnavailable)? {
            return status
                .success()
                .then_some(stdout)
                .ok_or(Reason::HostUnavailable);
        }
        if started.elapsed() > MODEL_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Reason::HostUnavailable);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `docker compose ps --format json` prints an array or one object per line, by version.
fn containers(bytes: &[u8]) -> Result<Vec<Value>, Reason> {
    if let Ok(Value::Array(items)) = serde_json::from_slice(bytes) {
        return Ok(items);
    }
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
        .map(|line| serde_json::from_slice(line).map_err(|_| Reason::HostUnavailable))
        .collect()
}

fn log(event: Value) {
    eprintln!("{event}");
}

fn unix_ms() -> Result<u64, Reason> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .ok_or(Reason::HostUnavailable)
}

fn valid_at(expires_at_unix_ms: u64, now: u64) -> bool {
    (1..=PREVIEW_MS).contains(&expires_at_unix_ms.saturating_sub(now))
}

fn read_request(stream: &mut UnixStream) -> Result<Request, Reason> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut bytes = Vec::new();
    let mut chunk = [0; 1024];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Reason::InvalidRequest);
        }
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|_| Reason::InvalidRequest)?;
        let size = stream
            .read(&mut chunk)
            .map_err(|_| Reason::InvalidRequest)?;
        if size == 0 {
            return serde_json::from_slice(&bytes).map_err(|_| Reason::InvalidRequest);
        }
        if bytes.len() + size > MAX_REQUEST {
            return Err(Reason::InvalidRequest);
        }
        bytes.extend_from_slice(&chunk[..size]);
    }
}

/// Serve Diagnostics (connections from `peer_uid` only) on `ROOT/stack/agent/agent.sock`
/// until the process ends.
pub fn serve(root: &Path, platform: &Path, peer_uid: u32) -> Result<(), StackError> {
    listen(root, platform, peer_uid, true)
}

/// Check platform main for a newer release now and then every ten minutes, in the background.
fn check_releases(platform: PathBuf, latest: Arc<Mutex<Option<String>>>) {
    std::thread::spawn(move || {
        loop {
            let found = release::fetch_latest(&platform);
            if let Ok(mut latest) = latest.lock() {
                *latest = found;
            }
            std::thread::sleep(RELEASE_CHECK);
        }
    });
}

fn listen(
    root: &Path,
    platform: &Path,
    peer_uid: u32,
    check_updates: bool,
) -> Result<(), StackError> {
    let stack = Stack::open(root, platform)?;
    let socket = stack.agent_dir()?.join(SOCKET);
    Maintenance::open(&stack)?.service(None)?;
    match fs::symlink_metadata(&socket) {
        Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(&socket)?,
        Ok(_) => return Err(StackError::UnsafeState),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let listener = UnixListener::bind(&socket)?;
    // The directory is private to the stack; the peer check below admits Diagnostics only.
    fs::set_permissions(&socket, Permissions::from_mode(0o666))?;
    eprintln!(
        "{}",
        json!({"event": "agent_listening", "socket": socket, "peer_uid": peer_uid})
    );
    let agent = Agent {
        root: root.to_path_buf(),
        platform: stack.platform.clone(),
        latest: Arc::default(),
        restart: Cell::new(false),
    };
    if check_updates {
        check_releases(stack.platform.clone(), Arc::clone(&agent.latest));
    }
    for connection in listener.incoming() {
        let Ok(mut stream) = connection else {
            continue;
        };
        let admitted = rustix::net::sockopt::socket_peercred(&stream)
            .is_ok_and(|peer| peer.uid.as_raw() == peer_uid);
        if !admitted {
            continue;
        }
        let reply = read_request(&mut stream)
            .and_then(|request| agent.handle(request))
            .unwrap_or_else(Reason::reply);
        // A disconnected client cannot cancel an operation that has run.
        if stream
            .set_write_timeout(Some(Duration::from_secs(1)))
            .is_ok()
        {
            let _ = serde_json::to_writer(&stream, &reply);
        }
        if agent.restart.get() {
            eprintln!("{}", json!({"event": "agent_restart_for_release"}));
            return Ok(());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
