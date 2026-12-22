//! The whole-stack update to the newest release, as one fixed sequence: backup, fast-forward
//! the platform checkout to the release tag, fetch the matching nabsctl, `nabsctl update`
//! (which waits for health). On failure the previous checkout and images come back.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use serde::Serialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{Agent, Change, Operation, Reason, Record, record, unix_ms};
use crate::{
    backup,
    docker::free_bytes,
    release,
    stack::{
        self, IMAGES, Selection, Stack,
        maintenance::{Step, Update},
    },
};

const NABSCTL_URL: &str =
    "https://github.com/notbs-org/platform/releases/download/nabsctl-latest/nabsctl";
/// Free space the backup and the new images need at least.
const MIN_FREE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const UPDATE_TIMEOUT: Duration = Duration::from_secs(45 * 60);
const DOWNLOAD_TIMEOUT: &str = "300";
/// `history` names whole-stack operations with this service ID.
pub(super) const STACK: &str = "stack";

/// What an update to `to` would change, for the confirmation.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(super) struct Plan {
    from: Option<String>,
    to: String,
    /// Images whose reference changes.
    images: Vec<&'static str>,
    /// compose.yaml or files under infrastructure/ change.
    configuration_changed: bool,
    /// nabsctl itself changes.
    nabsctl_changed: bool,
}

impl Agent {
    /// The release is the newest one the agent found itself, newer than the installed one.
    fn target(&self, deployment_id: Uuid, wanted: &str) -> Result<(Stack, Selection), Reason> {
        let (stack, selection) = self.open()?;
        if deployment_id != stack.deployment_id {
            return Err(Reason::TargetDenied);
        }
        if selection.build {
            return Err(Reason::TargetDenied);
        }
        let latest = self.latest.lock().ok().and_then(|latest| latest.clone());
        match latest {
            Some(latest)
                if latest == wanted && release::newer(&latest, selection.release.as_deref()) =>
            {
                Ok((stack, selection))
            }
            _ => Err(Reason::NoChange),
        }
    }

    pub(super) fn release_plan(&self, deployment_id: Uuid, wanted: &str) -> Result<Plan, Reason> {
        let (stack, selection) = self.target(deployment_id, wanted)?;
        let lock = release::lock_text(&stack.platform, wanted)
            .and_then(|text| stack::parse_lock(&text).ok())
            .ok_or(Reason::HostUnavailable)?;
        let images = IMAGES
            .iter()
            .map(|(name, _, _)| *name)
            .filter(|name| {
                lock.get(name).cloned().flatten().as_ref()
                    != selection.images.get(&stack::variable(name))
            })
            .collect();
        let changed = git(
            &stack.platform,
            &[
                "diff",
                "--name-only",
                "HEAD",
                &format!("refs/tags/{wanted}"),
            ],
        )
        .ok_or(Reason::HostUnavailable)?;
        let changed: Vec<&str> = changed.lines().collect();
        Ok(Plan {
            from: selection.release,
            to: wanted.to_owned(),
            images,
            configuration_changed: changed
                .iter()
                .any(|path| path.starts_with("compose") || path.starts_with("infrastructure/")),
            nabsctl_changed: changed.iter().any(|path| path.starts_with("crates/")),
        })
    }

    /// Runs the fixed sequence; the reply follows its outcome. After a verified update the
    /// agent exits so that its service manager starts the new nabsctl.
    pub(super) fn update_release(
        &self,
        actor_id: Uuid,
        deployment_id: Uuid,
        wanted: &str,
    ) -> Reason {
        let (stack, selection) = match self.target(deployment_id, wanted) {
            Ok(target) => target,
            Err(reason) => return reason,
        };
        if free_bytes(&stack.dir).is_none_or(|free| free < MIN_FREE_BYTES) {
            return Reason::InsufficientSpace;
        }
        let Ok(hold) = Update::begin(
            &stack,
            actor_id.to_string(),
            &[Step::Backup, Step::Download, Step::Services],
        ) else {
            return Reason::HostUnavailable;
        };
        let mut reason = self.run_update(&stack, wanted, &hold);
        let failure = match reason {
            Reason::UpdateVerified => None,
            Reason::RolledBack => Some("Update rolled back. / Update zurückgesetzt."),
            Reason::RecoveryRequired => Some(
                "Update failed. Recovery required. / Update fehlgeschlagen. Wiederherstellung erforderlich.",
            ),
            _ => Some(
                "Update stopped during preparation. / Update bei der Vorbereitung abgebrochen.",
            ),
        };
        if hold.finish(failure).is_err() {
            reason = Reason::RecoveryRequired;
        }
        super::log(json_event(
            actor_id,
            selection.release.as_deref(),
            wanted,
            reason,
        ));
        if let Ok(at_unix_ms) = unix_ms() {
            record(
                &stack,
                Record {
                    at_unix_ms,
                    actor_id,
                    service_id: STACK.to_owned(),
                    operation: Operation::ReleaseUpdate,
                    change: selection.release.map(|from| Change {
                        from,
                        to: wanted.to_owned(),
                    }),
                    outcome: reason,
                },
            );
        }
        if reason == Reason::UpdateVerified {
            self.restart.set(true);
        }
        reason
    }

    fn run_update(&self, stack: &Stack, wanted: &str, hold: &Update) -> Reason {
        let platform = &stack.platform;
        if backup::create(&self.root, platform).is_err() {
            return Reason::HostUnavailable;
        }
        hold.step(Step::Download);
        let Some(previous) = git(platform, &["rev-parse", "HEAD"]) else {
            return Reason::HostUnavailable;
        };
        let previous = previous.trim().to_owned();
        // Nothing has changed if the checkout cannot fast-forward (local commits or edits).
        if git(
            platform,
            &[
                "merge",
                "--ff-only",
                "--quiet",
                &format!("refs/tags/{wanted}"),
            ],
        )
        .is_none()
        {
            return Reason::HostUnavailable;
        }
        let updated = download_nabsctl(&stack.dir)
            .is_some_and(|nabsctl| nabsctl_update(&nabsctl, &self.root, platform))
            && release::checkout(platform).as_deref() == Some(wanted);
        if updated {
            return Reason::UpdateVerified;
        }
        hold.rollback();
        let current = std::env::current_exe().ok();
        let restored = git(platform, &["reset", "--keep", "--quiet", &previous]).is_some()
            && current.is_some_and(|nabsctl| nabsctl_update(&nabsctl, &self.root, platform));
        if restored {
            Reason::RolledBack
        } else {
            Reason::RecoveryRequired
        }
    }
}

fn json_event(actor: Uuid, from: Option<&str>, to: &str, outcome: Reason) -> serde_json::Value {
    serde_json::json!({
        "event": "release_update",
        "actor_id": actor,
        "from": from,
        "to": to,
        "outcome": outcome,
    })
}

fn git(platform: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(platform)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten()
}

/// The nabsctl published with platform main, checked against its published SHA-256.
fn download_nabsctl(dir: &Path) -> Option<PathBuf> {
    let bin = dir.join("bin");
    fs::create_dir_all(&bin).ok()?;
    let fetch = |url: &str| {
        Command::new("curl")
            .args([
                "-fsSL",
                "--proto",
                "=https",
                "--max-time",
                DOWNLOAD_TIMEOUT,
                url,
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::inherit())
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| output.stdout)
    };
    let binary = fetch(NABSCTL_URL)?;
    let expected = String::from_utf8(fetch(&format!("{NABSCTL_URL}.sha256"))?).ok()?;
    let digest: String = Sha256::digest(&binary)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if expected.split_whitespace().next() != Some(digest.as_str()) {
        return None;
    }
    let path = bin.join("nabsctl");
    let pending = tempfile::NamedTempFile::new_in(&bin).ok()?;
    fs::write(pending.path(), binary).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(pending.path(), fs::Permissions::from_mode(0o755)).ok()?;
    }
    pending.persist(&path).ok()?;
    Some(path)
}

fn nabsctl_update(nabsctl: &Path, root: &Path, platform: &Path) -> bool {
    let mut command = Command::new(nabsctl);
    command
        .env("NABSCTL_AGENT_UPDATE", "1")
        .arg("--root")
        .arg(root)
        .arg("--platform-dir")
        .arg(platform)
        .arg("update");
    stack::run(command, "update", UPDATE_TIMEOUT).is_ok()
}
