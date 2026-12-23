//! `nabsctl deploy-init`: the one-shot service of `deploy/compose.yaml`, for platforms that
//! start the stack from the Git repository themselves (Coolify, Portainer) instead of
//! `nabsctl up`.
//!
//! It runs `init` (once) and the settings part of `update` (every start) on a deployment
//! directory in a named volume, then places the files each service mounts into that service's
//! own configuration volumes: release files from the platform checkout baked into its image,
//! generated files from the deployment directory and, for services that take secrets in their
//! environment, an `env` file with only those values and the `run.sh` that applies them. No
//! secret ever reaches the Compose file, the platform's settings or a log.

use std::{
    fs::{self, DirBuilder},
    io,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

use serde::Serialize;

use super::{InitOptions, STATE, Selection, StackError, StackProfile, env_value, generate, origin};
use crate::config::{Channel, DeploymentConfig, Profile};

/// Starts a service of `deploy/compose.yaml` with its generated settings: every `[[NAME]]` of the
/// names in `env`, in the arguments and in the variables `NABS_EXPAND` lists, becomes the value
/// `env` gives it. Only the generated values are substituted; the values are plain tokens.
pub const RUN_SCRIPT: &str = r#"#!/bin/sh
# Written by nabsctl deploy-init. Starts the service with the settings nabsctl generated:
# [[NAME]] in the arguments and in the variables NABS_EXPAND lists becomes the value from env.
set -eu
. "${0%/*}/env"
expand() {
	text=$1
	for name in $NABS_NAMES; do
		eval "value=\$$name"
		done_part=
		while :; do
			case $text in
			*"[[$name]]"*)
				done_part=$done_part${text%%"[[$name]]"*}$value
				text=${text#*"[[$name]]"}
				;;
			*) break ;;
			esac
		done
		text=$done_part$text
	done
	printf '%s' "$text"
}
count=$#
while [ "$count" -gt 0 ]; do
	arg=$1
	shift
	case $arg in *'[['*) arg=$(expand "$arg") ;; esac
	set -- "$@" "$arg"
	count=$((count - 1))
done
for variable in ${NABS_EXPAND:-}; do
	eval "template=\${$variable-}"
	value=$(expand "$template")
	export "$variable=$value"
done
unset NABS_EXPAND
exec "$@"
"#;

/// Where the platform files are in the init image (`deploy/Dockerfile`).
pub const PLATFORM_DIR: &str = "/platform";
/// The deployment directory inside the `nabs-state` volume.
pub const ROOT: &str = "/var/lib/nabs/deployment";
/// Where the init service mounts each configuration volume, by volume name.
pub const CONFIG_DIR: &str = "/var/lib/nabs-config";

/// Where a placed file or tree comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// The deployment directory (`stack/` of the root): generated settings and secrets.
    Stack(PathBuf),
    /// The platform checkout of this release.
    Platform(PathBuf),
}

/// One thing to place into a configuration volume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Placement {
    /// `VOLUME/NAME=stack:PATH` or `VOLUME/NAME=platform:PATH`
    File {
        volume: String,
        name: PathBuf,
        source: Source,
    },
    /// `VOLUME=stack:DIR` or `VOLUME=platform:DIR`: the whole directory.
    Tree { volume: String, source: Source },
    /// `VOLUME/DIR`: an empty directory, the mount point of another volume.
    Dir { volume: String, name: PathBuf },
    /// `VOLUME=NAME,NAME`: `env` with these generated values and `run.sh`.
    Env { volume: String, names: Vec<String> },
}

fn relative(text: &str) -> Option<PathBuf> {
    let path = PathBuf::from(text);
    let plain = !text.is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)));
    plain.then_some(path)
}

fn volume(text: &str) -> Option<String> {
    let valid = !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    valid.then(|| text.to_owned())
}

fn source(text: &str) -> Option<Source> {
    if let Some(path) = text.strip_prefix("stack:") {
        return relative(path).map(Source::Stack);
    }
    text.strip_prefix("platform:")
        .and_then(relative)
        .map(Source::Platform)
}

fn split_volume(text: &str) -> Option<(String, Option<PathBuf>)> {
    match text.split_once('/') {
        Some((name, path)) => Some((volume(name)?, Some(relative(path)?))),
        None => Some((volume(text)?, None)),
    }
}

impl Placement {
    fn invalid(text: &str) -> StackError {
        StackError::Refused(format!("deploy-init: cannot place {text:?}"))
    }

    pub fn file(text: &str) -> Result<Self, StackError> {
        let (target, from) = text.split_once('=').ok_or_else(|| Self::invalid(text))?;
        match (split_volume(target), source(from)) {
            (Some((volume, Some(name))), Some(source)) => Ok(Self::File {
                volume,
                name,
                source,
            }),
            _ => Err(Self::invalid(text)),
        }
    }

    pub fn tree(text: &str) -> Result<Self, StackError> {
        let (target, from) = text.split_once('=').ok_or_else(|| Self::invalid(text))?;
        match (split_volume(target), source(from)) {
            (Some((volume, None)), Some(source)) => Ok(Self::Tree { volume, source }),
            _ => Err(Self::invalid(text)),
        }
    }

    pub fn dir(text: &str) -> Result<Self, StackError> {
        match split_volume(text) {
            Some((volume, Some(name))) => Ok(Self::Dir { volume, name }),
            _ => Err(Self::invalid(text)),
        }
    }

    pub fn env(text: &str) -> Result<Self, StackError> {
        let (target, names) = text.split_once('=').ok_or_else(|| Self::invalid(text))?;
        let names: Vec<String> = names.split(',').map(str::to_owned).collect();
        let valid = names.iter().all(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        });
        match split_volume(target) {
            Some((volume, None)) if valid => Ok(Self::Env { volume, names }),
            _ => Err(Self::invalid(text)),
        }
    }
}

/// What the platform passes in from its settings (`NABS_HOST`, `NABS_PORT`,
/// `NABS_ADMIN_PASSWORD`).
pub struct Settings {
    pub host: String,
    pub port: u16,
    pub admin_password: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DeployReport {
    /// `created` on the first start, `unchanged` afterwards.
    pub action: &'static str,
    pub url: String,
    pub admin_user: &'static str,
    /// Generated settings a newer release added to the existing deployment.
    pub added_settings: Vec<&'static str>,
    pub placed: usize,
}

/// Keycloak's password policy of the realm: at least 12 characters, not the user name.
fn valid_password(password: &str) -> bool {
    password.chars().count() >= 12 && password != "admin"
}

/// Initialize once, bring the settings to this release and place every service's files.
pub fn run(
    root: &Path,
    platform: &Path,
    config: &Path,
    settings: &Settings,
    placements: &[Placement],
) -> Result<DeployReport, StackError> {
    if !super::valid_host(&settings.host) {
        return Err(StackError::Refused(
            "NABS_HOST must be the host name users open, such as erp.example.com".to_owned(),
        ));
    }
    let normalized = DeploymentConfig::normalize_root(root).map_err(|_| StackError::UnsafeState)?;
    let created = super::read_install(&normalized.join(STATE))?.is_none();
    let admin_password = match settings.admin_password.as_deref() {
        _ if !created => None,
        Some(password) if valid_password(password) => Some(password.to_owned()),
        Some(_) => {
            return Err(StackError::Refused(
                "NABS_ADMIN_PASSWORD must have at least 12 characters".to_owned(),
            ));
        }
        None => {
            return Err(StackError::Refused(
                "set NABS_ADMIN_PASSWORD to a first password for the user admin (at least 12 characters; you choose your own at the first sign-in)".to_owned(),
            ));
        }
    };
    DeploymentConfig::init(root, Profile::Production, Channel::Stable, false, false)
        .map_err(|error| StackError::Refused(error.to_string()))?;
    let options = InitOptions {
        host: Some(settings.host.clone()),
        port: Some(settings.port),
        listen: None,
        admin_password,
    };
    let report = super::init(root, &options).map_err(|error| match error {
        StackError::Conflict(url) => StackError::Refused(format!(
            "this installation was set up for {url}; NABS_HOST and NABS_PORT cannot change. Set them back, or start a new installation with new volumes"
        )),
        error => error,
    })?;
    let dir = report.directory.clone();
    let install = super::read_install(&dir)?.ok_or(StackError::UnsafeState)?;

    // The settings part of `nabsctl update`: new generated values, the release's
    // administrator permissions and the keys newer releases need.
    let administrator = super::read_limited(
        &platform.join("infrastructure/identity/administrator.json"),
        64 * 1024,
    )?
    .ok_or(StackError::MissingPlatformFile(
        "infrastructure/identity/administrator.json",
    ))?;
    let refreshed = generate::refresh(&dir, &install, &administrator)?;
    generate::keys(&dir)?;
    // Every business area runs, Purchasing included.
    let selection = Selection {
        images: Default::default(),
        build: false,
        profiles: StackProfile::BUSINESS
            .iter()
            .map(|profile| profile.name().to_owned())
            .collect(),
        previous: Default::default(),
        sources: Default::default(),
        expose_keycloak_admin: false,
        release: None,
    };
    generate::workspace_config(&dir, &selection, false)?;
    // The deploy file has no model: the assistant is off rather than answering from a test model.
    generate::model_settings(&dir, install.company, false)?;
    let maintenance = dir.join("maintenance");
    if !maintenance.is_dir() {
        DirBuilder::new().mode(0o755).create(&maintenance)?;
    }

    let env = fs::read_to_string(dir.join("compose.env"))?;
    for placement in placements {
        place(&dir, platform, config, &env, placement)?;
    }
    Ok(DeployReport {
        action: report.action,
        url: origin(&install.host, install.port),
        admin_user: "admin",
        added_settings: refreshed.added,
        placed: placements.len(),
    })
}

fn source_path(stack: &Path, platform: &Path, source: &Source) -> PathBuf {
    match source {
        Source::Stack(path) => stack.join(path),
        Source::Platform(path) => platform.join(path),
    }
}

fn volume_dir(config: &Path, volume: &str) -> Result<PathBuf, StackError> {
    let dir = config.join(volume);
    if !fs::symlink_metadata(&dir).is_ok_and(|metadata| metadata.is_dir()) {
        return Err(StackError::Refused(format!(
            "deploy-init: the volume {volume} is not mounted"
        )));
    }
    Ok(dir)
}

fn create_dirs(path: &Path) -> Result<(), StackError> {
    DirBuilder::new().recursive(true).mode(0o755).create(path)?;
    Ok(())
}

/// Replace `path` atomically with `data`, readable by the service's own user.
fn put(path: &Path, data: &[u8], mode: u32) -> Result<(), StackError> {
    let parent = path.parent().ok_or(StackError::UnsafeState)?;
    create_dirs(parent)?;
    let pending = tempfile::Builder::new()
        .prefix(".deploy-")
        .permissions(fs::Permissions::from_mode(mode))
        .tempfile_in(parent)?;
    fs::write(pending.path(), data)?;
    pending.as_file().sync_all()?;
    pending
        .persist(path)
        .map_err(|error| StackError::from(error.error))?;
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> Result<(), StackError> {
    create_dirs(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            put(&target, &fs::read(entry.path())?, 0o644)?;
        }
    }
    Ok(())
}

/// A generated value as `env` holds it: plain tokens only, so `run.sh` substitutes them
/// verbatim.
fn plain(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b":/._-".contains(&byte))
}

fn place(
    stack: &Path,
    platform: &Path,
    config: &Path,
    env: &str,
    placement: &Placement,
) -> Result<(), StackError> {
    match placement {
        Placement::File {
            volume,
            name,
            source,
        } => {
            let target = volume_dir(config, volume)?.join(name);
            let data = fs::read(source_path(stack, platform, source)).map_err(|error| {
                if error.kind() == io::ErrorKind::NotFound {
                    StackError::Refused(format!("deploy-init: {source:?} is missing"))
                } else {
                    error.into()
                }
            })?;
            put(&target, &data, 0o644)
        }
        Placement::Tree { volume, source } => copy_tree(
            &source_path(stack, platform, source),
            &volume_dir(config, volume)?,
        ),
        Placement::Dir { volume, name } => create_dirs(&volume_dir(config, volume)?.join(name)),
        Placement::Env { volume, names } => {
            let dir = volume_dir(config, volume)?;
            let mut text = format!(
                "# Written by nabsctl deploy-init: the generated values this service uses.\nNABS_NAMES='{}'\n",
                names.join(" ")
            );
            for name in names {
                let value = env_value(env, name)
                    .map(|value| value.trim_matches('\''))
                    .filter(|value| plain(value))
                    .ok_or_else(|| {
                        StackError::Refused(format!(
                            "deploy-init: the deployment has no plain value for {name}"
                        ))
                    })?;
                text.push_str(&format!("{name}='{value}'\n"));
            }
            put(&dir.join("env"), text.as_bytes(), 0o644)?;
            put(&dir.join("run.sh"), RUN_SCRIPT.as_bytes(), 0o755)
        }
    }
}

#[cfg(test)]
mod compose;
#[cfg(test)]
mod tests;
