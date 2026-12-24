//! The presence of on.json is the switch. Only public information goes in it.
use super::{Stack, StackError, operator_uid, read_limited, read_private};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    path::{Path, PathBuf},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

#[derive(Debug, Serialize, Deserialize)]
pub struct Notice {
    pub on: bool,
    pub revision: Uuid,
    pub reason: String,
    pub started_at: i64,
    pub expected_end: Option<String>,
}

impl Notice {
    /// When it started, in the form `--until` takes.
    pub fn started(&self) -> String {
        OffsetDateTime::from_unix_timestamp(self.started_at)
            .ok()
            .and_then(|at| at.format(&Rfc3339).ok())
            .unwrap_or_default()
    }
}

#[derive(Debug, Serialize)]
pub struct Status {
    #[serde(flatten)]
    pub notice: Notice,
    pub started_by: String,
}

/// What the maintenance page shows of a running update. Public like the notice: only the
/// step and the names of the services, no versions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Progress {
    pub steps: Vec<Step>,
    pub step: Step,
    /// The update failed and the previous release comes back.
    pub rollback: bool,
    pub services: BTreeMap<String, ServiceState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Step {
    Backup,
    Download,
    Services,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ServiceState {
    Waiting,
    Starting,
    Ready,
}

const PROGRESS: &str = "progress.json";

/// The containers of the project as `docker ps` prints them, by service. `before` holds the
/// containers from before the update: those still wait for their turn.
pub(crate) fn service_states(
    listing: &str,
    before: &BTreeMap<String, String>,
) -> BTreeMap<String, ServiceState> {
    let mut states: BTreeMap<_, _> = before
        .keys()
        .map(|service| (service.clone(), ServiceState::Waiting))
        .collect();
    for (service, id, status) in containers(listing) {
        // A created container waits for the services it depends on.
        let state = if status == "Created" || before.get(service).is_some_and(|old| old == id) {
            ServiceState::Waiting
        } else if status.starts_with("Exited (0)")
            || status.starts_with("Up") && (status.contains("(healthy)") || !status.contains('('))
        {
            ServiceState::Ready
        } else {
            ServiceState::Starting
        };
        states.insert(service.to_owned(), state);
    }
    states
}

/// Service, container ID and status of each line.
pub(crate) fn containers(listing: &str) -> impl Iterator<Item = (&str, &str, &str)> {
    listing.lines().filter_map(|line| {
        let mut fields = line.splitn(3, '\t');
        Some((fields.next()?, fields.next()?, fields.next()?)).filter(|(name, ..)| !name.is_empty())
    })
}

pub(crate) fn publish(path: &Path, value: &impl Serialize) -> Result<(), StackError> {
    let pending = tempfile::NamedTempFile::new_in(path.parent().ok_or(StackError::UnsafeState)?)?;
    serde_json::to_writer(pending.as_file(), value).map_err(|_| StackError::Encode)?;
    #[cfg(unix)]
    if path.extension().is_some_and(|ext| ext == "json") {
        use std::os::unix::fs::PermissionsExt;
        pending
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
    }
    pending.persist(path).map_err(|error| error.error)?;
    Ok(())
}

pub(crate) struct Maintenance(PathBuf);

pub(crate) struct HoldLock(File);

impl Drop for HoldLock {
    fn drop(&mut self) {
        // A concurrent process spawn can briefly retain the descriptor until exec.
        // Release ownership explicitly instead of waiting for the last close.
        let _ = self.0.unlock();
    }
}

/// Only the outer update owns the hold. Its child updates (including rollback)
/// must not reopen access just because their own health check succeeded.
pub(crate) struct Update {
    switch: Maintenance,
    _lock: HoldLock,
    state: Status,
    manual: bool,
}

impl Update {
    pub(crate) fn begin(stack: &Stack, actor: String, steps: &[Step]) -> Result<Self, StackError> {
        let switch = Maintenance::open(stack)?;
        let lock = switch.lock()?;
        let previous = switch.status()?;
        let manual = previous.is_some();
        let state = match previous {
            Some(status) => status,
            None => switch.on(actor, "System update / Systemaktualisierung", None)?,
        };
        switch.end_progress()?;
        if let Some(&step) = steps.first() {
            switch.publish_progress(&Progress {
                steps: steps.to_vec(),
                step,
                rollback: false,
                services: BTreeMap::new(),
            })?;
        }
        Ok(Self {
            switch,
            _lock: lock,
            state,
            manual,
        })
    }

    pub(crate) fn step(&self, step: Step) {
        self.switch.step(step, false);
    }

    pub(crate) fn rollback(&self) {
        self.switch.step(Step::Download, true);
    }

    pub(crate) fn finish(mut self, failure: Option<&str>) -> Result<(), StackError> {
        self.switch.end_progress()?;
        if let Some(reason) = failure {
            self.state.notice.reason = reason.into();
            self.state.notice.expected_end = None;
            self.state.notice.revision = Uuid::new_v4();
            publish(&self.switch.0.join("on.json"), &self.state.notice)?;
        } else if !self.manual {
            self.switch.off()?;
        }
        Ok(())
    }
}

impl Maintenance {
    /// A single service never sets on.json. The workspace polls the notice across sessions.
    pub(crate) fn service(&self, service: Option<&str>) -> Result<(), StackError> {
        let path = self.0.join("service.json");
        if let Some(id) = service {
            publish(&path, &serde_json::json!({"on":false, "service":id}))?;
        } else if path.try_exists()? {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    fn progress(&self) -> Option<Progress> {
        let data = read_limited(&self.0.join(PROGRESS), 16 * 1024).ok()??;
        serde_json::from_slice(&data).ok()
    }

    fn publish_progress(&self, progress: &Progress) -> Result<(), StackError> {
        publish(&self.0.join(PROGRESS), progress)
    }

    fn end_progress(&self) -> Result<(), StackError> {
        match fs::remove_file(self.0.join(PROGRESS)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// Only for people to look at, so a failed write never stops an update. Without an update
    /// there is nothing to show.
    pub(crate) fn step(&self, step: Step, rollback: bool) {
        if let Some(mut progress) = self.progress() {
            progress.step = step;
            progress.rollback |= rollback;
            progress.services.clear();
            let _ = self.publish_progress(&progress);
        }
    }

    pub(crate) fn services(&self, services: BTreeMap<String, ServiceState>) {
        if let Some(mut progress) = self.progress()
            && progress.services != services
        {
            progress.services = services;
            let _ = self.publish_progress(&progress);
        }
    }

    pub(crate) fn release(&self, release: Option<&str>) -> Result<(), StackError> {
        publish(
            &self.0.join("release.json"),
            &serde_json::json!({"release": release.unwrap_or_default()}),
        )
    }

    pub(crate) fn open(stack: &Stack) -> Result<Self, StackError> {
        let dir = stack.dir.join("maintenance");
        fs::create_dir_all(&dir)?;
        if !fs::symlink_metadata(&dir)?.is_dir() {
            return Err(StackError::UnsafeState);
        }
        Ok(Self(dir))
    }

    pub(crate) fn lock(&self) -> Result<HoldLock, StackError> {
        let lock = File::open(&self.0)?;
        lock.try_lock().map_err(|_| {
            StackError::Refused("An update or maintenance change is in progress.".into())
        })?;
        Ok(HoldLock(lock))
    }

    pub(crate) fn status(&self) -> Result<Option<Status>, StackError> {
        let Some(data) = read_limited(&self.0.join("on.json"), 4096)? else {
            return Ok(None);
        };
        let notice = serde_json::from_slice(&data).map_err(|_| StackError::UnsafeState)?;
        let actor = read_private(&self.0.join("actor"), 128)?.ok_or(StackError::UnsafeState)?;
        let started_by = serde_json::from_slice(&actor).map_err(|_| StackError::UnsafeState)?;
        Ok(Some(Status { notice, started_by }))
    }

    pub(crate) fn on(
        &self,
        actor: String,
        reason: &str,
        until: Option<String>,
    ) -> Result<Status, StackError> {
        let now = OffsetDateTime::now_utc();
        if reason.trim().is_empty()
            || reason.chars().count() > 200
            || reason.chars().any(char::is_control)
        {
            return Err(StackError::Refused(
                "Give a public reason of 1–200 characters.".into(),
            ));
        }
        if let Some(end) = &until
            && !OffsetDateTime::parse(end, &Rfc3339).is_ok_and(|at| at > now)
        {
            return Err(StackError::Refused(
                "Use a future timestamp with time zone, e.g. 2030-01-02T18:00:00+01:00.".into(),
            ));
        }
        let notice = Notice {
            on: true,
            revision: Uuid::new_v4(),
            reason: reason.trim().into(),
            started_at: now.unix_timestamp(),
            expected_end: until,
        };
        publish(&self.0.join("actor"), &actor)?;
        publish(&self.0.join("on.json"), &notice)?;
        Ok(Status {
            notice,
            started_by: actor,
        })
    }

    pub(crate) fn off(&self) -> Result<(), StackError> {
        self.end_progress()?;
        if self.0.join("on.json").try_exists()? {
            fs::remove_file(self.0.join("on.json"))?;
            fs::remove_file(self.0.join("actor"))?;
        }
        Ok(())
    }
}

pub enum Command {
    On(String, Option<String>),
    Off,
    Status,
}

pub fn run(root: &Path, platform: &Path, command: Command) -> Result<Option<Status>, StackError> {
    let switch = Maintenance::open(&Stack::open(root, platform)?)?;
    if matches!(command, Command::Status) {
        return switch.status();
    }
    let _lock = switch.lock()?;
    if let Command::On(reason, until) = command {
        if switch.status()?.is_some() {
            return Err(StackError::Refused("Maintenance is already on.".into()));
        }
        return switch
            .on(format!("uid:{}", operator_uid()), &reason, until)
            .map(Some);
    }
    switch.off()?;
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn services_wait_start_and_become_ready() {
        let before = BTreeMap::from([
            ("sales".to_owned(), "old1".to_owned()),
            ("mongo".to_owned(), "old2".to_owned()),
            ("inventory".to_owned(), "old3".to_owned()),
        ]);
        let states = service_states(
            "sales\told1\tUp 2 days (healthy)\nmongo\tnew2\tUp 9 seconds (healthy)\n\
             ui\tnew4\tUp 2 seconds (health: starting)\nmongo-init\tnew5\tExited (0) 1 second ago\n\
             nats\tnew6\tExited (1) 1 second ago\nsales-relay\tnew7\tUp 3 seconds\n\
             registry\tnew8\tCreated\n",
            &before,
        );
        assert_eq!(
            serde_json::to_value(states).unwrap(),
            serde_json::json!({
                "inventory": "waiting", "mongo": "ready", "mongo-init": "ready", "nats": "starting",
                "registry": "waiting",
                "sales": "waiting", "sales-relay": "ready", "ui": "starting",
            })
        );
    }

    #[test]
    fn progress_is_shown_only_during_an_update() {
        let dir = tempfile::tempdir().unwrap();
        let switch = Maintenance(dir.path().into());
        switch.step(Step::Services, false);
        assert!(switch.progress().is_none());
        switch
            .publish_progress(&Progress {
                steps: vec![Step::Backup, Step::Download, Step::Services],
                step: Step::Backup,
                rollback: false,
                services: BTreeMap::new(),
            })
            .unwrap();
        switch.step(Step::Download, true);
        switch.step(Step::Services, false);
        switch.services(BTreeMap::from([("ui".to_owned(), ServiceState::Ready)]));
        let progress = switch.progress().unwrap();
        assert!(progress.rollback && progress.step == Step::Services);
        assert_eq!(progress.services.len(), 1);
        switch.end_progress().unwrap();
        switch.end_progress().unwrap();
        assert!(switch.progress().is_none());
    }

    #[test]
    fn public_notice_excludes_the_actor_and_an_estimate_never_reopens_access() {
        let dir = tempfile::tempdir().unwrap();
        let switch = Maintenance(dir.path().into());
        assert!(switch.on("operator".into(), " ", None).is_err());
        assert!(
            switch
                .on("operator".into(), "Restore", Some("yesterday".into()))
                .is_err()
        );
        assert!(switch.status().unwrap().is_none());
        switch
            .on(
                "operator".into(),
                "Restore",
                Some("2099-01-02T18:00:00Z".into()),
            )
            .unwrap();
        let public = fs::read_to_string(dir.path().join("on.json")).unwrap();
        assert!(!public.contains("operator"));
        let status = switch.status().unwrap().unwrap();
        assert_eq!(status.started_by, "operator");
        assert_eq!(status.notice.reason, "Restore");
        let start = Notice {
            started_at: 1_798_084_800,
            ..status.notice
        };
        assert_eq!(start.started(), "2026-12-24T04:00:00Z");
        switch.off().unwrap();
        assert!(switch.status().unwrap().is_none());
    }
}
