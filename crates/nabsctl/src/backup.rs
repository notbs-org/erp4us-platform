//! Back up and restore a whole installation: the stack directory with its secrets, every
//! data volume and the release manifest (images.lock) it ran with.
//!
//! A backup stops the stack briefly so that the volumes are consistent, archives them
//! through the stack's own MongoDB image and starts the stack again. A restore only goes
//! into an empty deployment of the same release, so it never overwrites data.

use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, File},
    io::{self, Read},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;
use time::OffsetDateTime;

use crate::{
    config::{Channel, ConfigError, DeploymentConfig, Profile},
    stack::{self, Stack, StackError},
};

const MANIFEST: &str = "backup.json";
const SCHEMA_VERSION: u32 = 1;
const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(4 * 60 * 60);
const WAIT_TIMEOUT: u64 = 600;

#[derive(Debug, Error)]
pub enum BackupError {
    #[error(transparent)]
    Stack(#[from] StackError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("the backup is damaged or incomplete: {0}")]
    Integrity(String),
    #[error(
        "the backup was made with another images.lock; check out the platform revision of the backup (its images.lock is in the bundle) and restore again"
    )]
    DifferentRelease,
    #[error("restore needs an empty deployment: {0} already exists")]
    TargetNotEmpty(String),
    #[error("docker {0} failed; see its output above")]
    Docker(&'static str),
    #[error("the Compose model has no {0}")]
    Model(&'static str),
    #[error("cannot access the backup ({0})")]
    Io(io::ErrorKind),
}

impl From<io::Error> for BackupError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

/// `backup.json`: what the bundle holds and the SHA-256 of every file.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    schema_version: u32,
    pub created_at: String,
    pub images_lock_sha256: String,
    pub profiles: Vec<String>,
    /// Compose volume name → archive file.
    pub volumes: BTreeMap<String, String>,
    pub files: BTreeMap<String, String>,
}

#[derive(Serialize)]
pub struct BackupReport {
    pub bundle: PathBuf,
    pub volumes: Vec<String>,
}

#[derive(Serialize)]
pub struct RestoreReport {
    pub volumes: Vec<String>,
    pub up: stack::UpReport,
}

fn digest(path: &Path) -> Result<String, BackupError> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 1 << 16];
    loop {
        let size = file.read(&mut buffer)?;
        if size == 0 {
            return Ok(hex::encode(hasher.finalize()));
        }
        hasher.update(&buffer[..size]);
    }
}

fn run(command: Command, operation: &'static str) -> Result<(), BackupError> {
    stack::run(command, operation, ARCHIVE_TIMEOUT).map_err(|error| match error {
        StackError::Compose(_) | StackError::Timeout(_) => BackupError::Docker(operation),
        error => error.into(),
    })
}

/// A docker command whose stdout is a file (archive out) or whose stdin is one (in).
fn archive(
    mut command: Command,
    file: File,
    out: bool,
    operation: &'static str,
) -> Result<(), BackupError> {
    if out {
        command.stdout(Stdio::from(file)).stdin(Stdio::null());
    } else {
        command
            .stdin(Stdio::from(file))
            .stdout(Stdio::from(io::stderr()));
    }
    let status = command
        .stderr(Stdio::inherit())
        .status()
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => BackupError::Stack(StackError::DockerMissing),
            kind => BackupError::Io(kind),
        })?;
    status
        .success()
        .then_some(())
        .ok_or(BackupError::Docker(operation))
}

/// The stack's Compose model: its volumes (Compose name → Docker name) and MongoDB image.
fn model(
    stack: &Stack,
    selection: &stack::Selection,
) -> Result<(BTreeMap<String, String>, String), BackupError> {
    let mut command = stack.compose(selection);
    command.args(["config", "--format", "json"]);
    let output = command
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => BackupError::Stack(StackError::DockerMissing),
            kind => BackupError::Io(kind),
        })?;
    if !output.status.success() {
        return Err(BackupError::Docker("compose config"));
    }
    let model: Value =
        serde_json::from_slice(&output.stdout).map_err(|_| BackupError::Model("readable model"))?;
    let image = model["services"]["mongo"]["image"]
        .as_str()
        .ok_or(BackupError::Model("mongo service"))?
        .to_owned();
    let volumes = model["volumes"]
        .as_object()
        .ok_or(BackupError::Model("volumes"))?
        .iter()
        .map(|(key, volume)| {
            let name = volume["name"]
                .as_str()
                .ok_or(BackupError::Model("volume name"))?;
            Ok((key.clone(), name.to_owned()))
        })
        .collect::<Result<_, BackupError>>()?;
    Ok((volumes, image))
}

fn tar_container(image: &str, volume: &str, args: &[&str]) -> Command {
    let mut command = Command::new("docker");
    command
        .args([
            "run",
            "--rm",
            "-i",
            "--network",
            "none",
            "--entrypoint",
            "tar",
            "-v",
        ])
        .arg(format!("{volume}:/data"))
        .arg(image)
        .args(["-C", "/data", "--numeric-owner"])
        .args(args);
    command
}

fn timestamp() -> String {
    let now = OffsetDateTime::now_utc();
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    )
}

/// Stop the stack, archive the stack directory and every volume into a new bundle under
/// `ROOT/backups`, start the stack again and record the SHA-256 of every file.
pub fn create(root: &Path, platform: &Path) -> Result<BackupReport, BackupError> {
    let stack = Stack::open(root, platform)?;
    let selection = stack.selection()?;
    let (volumes, image) = model(&stack, &selection)?;
    let lock = stack.lock_text()?;
    let backups = stack
        .dir
        .parent()
        .ok_or(BackupError::Stack(StackError::UnsafeState))?
        .join("backups");
    DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&backups)?;
    let bundle = backups.join(timestamp());
    DirBuilder::new().mode(0o700).create(&bundle)?;
    fs::write(bundle.join("images.lock"), &lock)?;

    let mut stop = stack.compose(&selection);
    stop.arg("stop")
        .args(stack.services_except_proxy(&selection)?);
    run(stop, "compose stop")?;
    let archived = (|| {
        let mut files = BTreeMap::new();
        let mut command = Command::new("tar");
        command
            .arg("-C")
            .arg(
                stack
                    .dir
                    .parent()
                    .ok_or(BackupError::Stack(StackError::UnsafeState))?,
            )
            // A restored installation must not inherit an in-flight update.
            .args(["--exclude=stack/maintenance", "-cf", "-", "stack"]);
        archive(
            command,
            File::create(bundle.join("stack.tar"))?,
            true,
            "tar of the stack directory",
        )?;
        for (key, name) in &volumes {
            let file = format!("volume-{key}.tar");
            let output = File::create(bundle.join(&file))?;
            archive(
                tar_container(&image, name, &["-cf", "-", "."]),
                output,
                true,
                "volume archive",
            )?;
            files.insert(key.clone(), file);
        }
        Ok::<_, BackupError>(files)
    })();
    // Start again even if archiving failed, then report the first error.
    let started = stack.start_selected(&selection, WAIT_TIMEOUT, false);
    let archived = archived?;
    started?;

    let mut files = BTreeMap::new();
    for name in ["images.lock", "stack.tar"]
        .into_iter()
        .map(str::to_owned)
        .chain(archived.values().cloned())
    {
        files.insert(name.clone(), digest(&bundle.join(&name))?);
    }
    let manifest = Manifest {
        schema_version: SCHEMA_VERSION,
        created_at: timestamp(),
        images_lock_sha256: hex::encode(Sha256::digest(lock.as_bytes())),
        profiles: selection.profiles.clone(),
        volumes: archived,
        files,
    };
    let data = serde_json::to_vec_pretty(&manifest).map_err(|_| StackError::Encode)?;
    fs::write(bundle.join(MANIFEST), data)?;
    for name in fs::read_dir(&bundle)? {
        File::open(name?.path())?.sync_all()?;
    }
    File::open(&bundle)?.sync_all()?;
    Ok(BackupReport {
        bundle,
        volumes: manifest.volumes.into_keys().collect(),
    })
}

/// When the newest complete bundle in this folder was made: `backup.json` is written last.
pub(crate) fn latest(backups: &Path) -> Option<SystemTime> {
    fs::read_dir(backups)
        .ok()?
        .filter_map(|bundle| {
            fs::metadata(bundle.ok()?.path().join(MANIFEST))
                .ok()?
                .modified()
                .ok()
        })
        .max()
}

/// Check that the bundle is complete and unchanged; reads files only, never Docker.
pub fn verify(bundle: &Path) -> Result<Manifest, BackupError> {
    let mut data = Vec::new();
    File::open(bundle.join(MANIFEST))
        .map_err(|_| BackupError::Integrity(format!("{MANIFEST} is missing")))?
        .take(1 << 20)
        .read_to_end(&mut data)?;
    let manifest: Manifest = serde_json::from_slice(&data)
        .map_err(|_| BackupError::Integrity(format!("{MANIFEST} is not readable")))?;
    let safe =
        |name: &str| !name.is_empty() && !name.starts_with('.') && !name.contains(['/', '\\']);
    if manifest.schema_version != SCHEMA_VERSION
        || !manifest.files.contains_key("images.lock")
        || !manifest.files.contains_key("stack.tar")
        || manifest.files.keys().any(|name| !safe(name))
        || manifest
            .volumes
            .values()
            .any(|file| !manifest.files.contains_key(file))
    {
        return Err(BackupError::Integrity(format!("{MANIFEST} is not valid")));
    }
    for (name, expected) in &manifest.files {
        let actual = digest(&bundle.join(name))
            .map_err(|_| BackupError::Integrity(format!("{name} is missing")))?;
        if actual != *expected {
            return Err(BackupError::Integrity(format!("{name} changed")));
        }
    }
    if manifest.files["images.lock"] != manifest.images_lock_sha256 {
        return Err(BackupError::Integrity("images.lock changed".into()));
    }
    Ok(manifest)
}

/// Restore a verified bundle into the empty deployment `root` (a new one if it does not
/// exist yet) running the same images.lock, then start it with the backed-up profiles.
pub fn restore(root: &Path, platform: &Path, bundle: &Path) -> Result<RestoreReport, BackupError> {
    let manifest = verify(bundle)?;
    let lock = fs::read(platform.join("images.lock"))
        .map_err(|_| StackError::MissingPlatformFile("images.lock"))?;
    if hex::encode(Sha256::digest(&lock)) != manifest.images_lock_sha256 {
        return Err(BackupError::DifferentRelease);
    }
    match DeploymentConfig::load(root) {
        Ok(_) => {}
        Err(ConfigError::NotInitialized) => {
            DeploymentConfig::init(root, Profile::Production, Channel::Stable, false, false)?;
        }
        Err(error) => return Err(error.into()),
    }
    let root = DeploymentConfig::normalize_root(root)?;
    let target = root.join("stack");
    if target.exists() {
        return Err(BackupError::TargetNotEmpty(target.display().to_string()));
    }

    let pending = tempfile::Builder::new()
        .prefix(".restore-")
        .tempdir_in(&root)?;
    let mut command = Command::new("tar");
    command.arg("-C").arg(pending.path()).args(["-xpf", "-"]);
    archive(
        command,
        File::open(bundle.join("stack.tar"))?,
        false,
        "tar of the stack directory",
    )?;
    let restored = pending.path().join("stack");
    let env = fs::read_to_string(restored.join("compose.env"))?;
    let state = format!("NABS_STATE='{}'", target.display());
    let env: String = env
        .lines()
        .map(|line| match line.starts_with("NABS_STATE=") {
            true => format!("{state}\n"),
            false => format!("{line}\n"),
        })
        .collect();
    fs::write(restored.join("compose.env"), env)?;
    fs::rename(&restored, &target)?;
    File::open(&root)?.sync_all()?;

    let stack = Stack::open(&root, platform)?;
    let selection = stack.selection()?;
    let (volumes, image) = model(&stack, &selection)?;
    for (key, file) in &manifest.volumes {
        let name = volumes
            .get(key)
            .ok_or(BackupError::Model("volume of the backup"))?;
        let exists = Command::new("docker")
            .args(["volume", "inspect", name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success();
        if exists {
            return Err(BackupError::TargetNotEmpty(format!("volume {name}")));
        }
        let mut create = Command::new("docker");
        create
            .args(["volume", "create", "--label"])
            .arg(format!("com.docker.compose.project={}", stack.project))
            .arg("--label")
            .arg(format!("com.docker.compose.volume={key}"))
            .arg(name);
        run(create, "volume create")?;
        archive(
            tar_container(&image, name, &["-xpf", "-"]),
            File::open(bundle.join(file))?,
            false,
            "volume restore",
        )?;
    }
    let up = stack::start_profiles(&stack, &manifest.profiles, WAIT_TIMEOUT)?;
    Ok(RestoreReport {
        volumes: manifest.volumes.into_keys().collect(),
        up,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundle() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let lock = b"ui=\n";
        fs::write(dir.path().join("images.lock"), lock).unwrap();
        fs::write(dir.path().join("stack.tar"), b"stack").unwrap();
        fs::write(dir.path().join("volume-mongo-data.tar"), b"data").unwrap();
        let files = ["images.lock", "stack.tar", "volume-mongo-data.tar"]
            .into_iter()
            .map(|name| (name.to_owned(), digest(&dir.path().join(name)).unwrap()))
            .collect();
        let manifest = Manifest {
            schema_version: SCHEMA_VERSION,
            created_at: "20261215T120000Z".into(),
            images_lock_sha256: hex::encode(Sha256::digest(lock)),
            profiles: vec!["sales".into()],
            volumes: [("mongo-data".to_owned(), "volume-mongo-data.tar".to_owned())].into(),
            files,
        };
        fs::write(
            dir.path().join(MANIFEST),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        dir
    }

    #[test]
    fn the_latest_backup_is_the_newest_complete_one() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(latest(&dir.path().join("backups")), None);
        // Stopped halfway: archives without the manifest.
        fs::create_dir(dir.path().join("20261216T120000Z")).unwrap();
        assert_eq!(latest(dir.path()), None);
        let made = SystemTime::UNIX_EPOCH + Duration::from_secs(1_765_800_000);
        for (name, at) in [("older", made - Duration::from_secs(60)), ("newer", made)] {
            fs::create_dir(dir.path().join(name)).unwrap();
            let manifest = File::create(dir.path().join(name).join(MANIFEST)).unwrap();
            manifest.set_modified(at).unwrap();
        }
        assert_eq!(latest(dir.path()), Some(made));
    }

    #[test]
    fn a_complete_bundle_verifies_and_any_damage_is_named() {
        let dir = bundle();
        let manifest = verify(dir.path()).unwrap();
        assert_eq!(manifest.profiles, ["sales"]);

        fs::write(dir.path().join("volume-mongo-data.tar"), b"dat4").unwrap();
        let Err(BackupError::Integrity(reason)) = verify(dir.path()) else {
            panic!("a changed archive must fail");
        };
        assert_eq!(reason, "volume-mongo-data.tar changed");

        let dir = bundle();
        fs::remove_file(dir.path().join("stack.tar")).unwrap();
        assert!(matches!(verify(dir.path()), Err(BackupError::Integrity(_))));

        let dir = bundle();
        let mut manifest: Value =
            serde_json::from_slice(&fs::read(dir.path().join(MANIFEST)).unwrap()).unwrap();
        manifest["files"]["../outside"] = "0".repeat(64).into();
        fs::write(dir.path().join(MANIFEST), manifest.to_string()).unwrap();
        assert!(matches!(verify(dir.path()), Err(BackupError::Integrity(_))));
    }
}
