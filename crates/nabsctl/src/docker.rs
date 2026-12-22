//! Local Docker access: the `doctor` probe, the host requirements and bounded child processes.

use std::{
    fs,
    io::{self, Read},
    path::Path,
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

use thiserror::Error;

const LOCAL_HOST: &str = "unix:///var/run/docker.sock";
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// `docker compose pull --policy` came with 2.22.
const MIN_COMPOSE: (u32, u32) = (2, 22);
const MIN_ENGINE: (u32, u32) = (24, 0);
const GIB: u64 = 1024 * 1024 * 1024;
const MIN_MEMORY_GIB: u64 = 8;
/// For a new installation: the images, the volumes and a first backup.
const MIN_DISK_GB: u64 = 20;

#[derive(Debug, Error)]
pub enum ProbeError {
    #[error("Docker is not installed or is not on PATH")]
    DockerMissing,
    #[error("the Docker Compose plugin is not available")]
    ComposeUnavailable,
    #[error("Docker Compose {0} is too old; install the Compose plugin 2.22 or newer")]
    ComposeTooOld(String),
    #[error("Docker Engine {0} is too old; install 24 or newer")]
    EngineTooOld(String),
    #[error("the local Docker daemon at /var/run/docker.sock is not reachable")]
    DaemonUnavailable,
    #[error("Docker did not answer in time")]
    Timeout,
    #[error("cannot run Docker ({0})")]
    Io(io::ErrorKind),
}

/// Check tooling and access, not whether an ERP stack is installed or healthy.
pub fn probe_local() -> Result<(), ProbeError> {
    let compose =
        probe(&["compose", "version", "--short"])?.ok_or(ProbeError::ComposeUnavailable)?;
    if older(&compose, MIN_COMPOSE) {
        return Err(ProbeError::ComposeTooOld(compose));
    }
    let engine = probe(&[
        "--host",
        LOCAL_HOST,
        "version",
        "--format",
        "{{.Server.Version}}",
    ])?
    .ok_or(ProbeError::DaemonUnavailable)?;
    if older(&engine, MIN_ENGINE) {
        return Err(ProbeError::EngineTooOld(engine));
    }
    Ok(())
}

/// What this host lacks for a new installation, one sentence each. What cannot be read is
/// not reported.
pub fn missing_requirements() -> Vec<String> {
    let mut missing = Vec::new();
    match probe_local() {
        Ok(()) => {
            if let Some(dir) = storage_dir() {
                missing.extend(low_disk(&dir, free_bytes(Path::new(&dir))));
            }
        }
        Err(error) => missing.push(error.to_string()),
    }
    let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    missing.extend(low_memory(&meminfo));
    missing
}

/// Where Docker keeps images and data.
pub(crate) fn storage_dir() -> Option<String> {
    probe(&[
        "--host",
        LOCAL_HOST,
        "info",
        "--format",
        "{{.DockerRootDir}}",
    ])
    .ok()?
}

fn low_disk(dir: &str, free: Option<u64>) -> Option<String> {
    let free = free? / 1_000_000_000;
    (free < MIN_DISK_GB).then(|| {
        format!(
            "only {free} GB are free in {dir}, where Docker keeps images and data; {MIN_DISK_GB} GB are recommended"
        )
    })
}

/// One line of /proc/meminfo in bytes.
pub(crate) fn memory(meminfo: &str, name: &str) -> Option<u64> {
    let kib: u64 = meminfo
        .lines()
        .find_map(|line| line.strip_prefix(name))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    Some(kib * 1024)
}

/// The kernel and firmware keep part of the installed memory, so a host with 8 GiB reports less.
fn low_memory(meminfo: &str) -> Option<String> {
    let bytes = memory(meminfo, "MemTotal:")?;
    (bytes < (MIN_MEMORY_GIB - 1) * GIB).then(|| {
        format!(
            "this host has {:.1} GiB of memory; {MIN_MEMORY_GIB} GiB are recommended",
            bytes as f64 / GIB as f64
        )
    })
}

/// Whether a version such as `2.21.0`, `v2.21.0-desktop.1` or `24.0.7+ds1` is below
/// `minimum`. One that names no numbers, such as a development build, passes.
fn older(version: &str, minimum: (u32, u32)) -> bool {
    let mut numbers = version
        .trim_start_matches('v')
        .split(|c: char| !c.is_ascii_digit())
        .map(str::parse::<u32>);
    match (numbers.next(), numbers.next()) {
        (Some(Ok(major)), Some(Ok(minor))) => (major, minor) < minimum,
        _ => false,
    }
}

pub(crate) fn free_bytes(path: &Path) -> Option<u64> {
    df("avail", path)
}

pub(crate) fn total_bytes(path: &Path) -> Option<u64> {
    df("size", path)
}

fn df(column: &str, path: &Path) -> Option<u64> {
    let output = Command::new("df")
        .args([&format!("--output={column}"), "-B1"])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8(output.stdout)
        .ok()?
        .lines()
        .nth(1)?
        .trim()
        .parse()
        .ok()
}

/// The first line `docker ARGS` prints, or none when it fails.
fn probe(args: &[&str]) -> Result<Option<String>, ProbeError> {
    let mut command = Command::new("docker");
    command
        .env_remove("DOCKER_CONTEXT")
        .env_remove("DOCKER_HOST")
        .env_remove("DOCKER_TLS_VERIFY")
        .env_remove("DOCKER_CERT_PATH")
        .args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => ProbeError::DockerMissing,
            kind => ProbeError::Io(kind),
        })?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // Bounded: these commands print one short line, which fits the pipe.
                let mut text = String::new();
                if let Some(stdout) = child.stdout.take() {
                    let _ = stdout.take(4096).read_to_string(&mut text);
                }
                let line = text.lines().next().unwrap_or_default().trim().to_owned();
                return Ok(status.success().then_some(line));
            }
            Ok(None) if started.elapsed() < PROBE_TIMEOUT => sleep(Duration::from_millis(25)),
            Ok(None) => {
                kill_process_group(&mut child).map_err(|error| ProbeError::Io(error.kind()))?;
                let _ = child.wait();
                return Err(ProbeError::Timeout);
            }
            Err(error) => return Err(ProbeError::Io(error.kind())),
        }
    }
}

/// Stop a child started in its own process group, with everything it started.
#[cfg(unix)]
pub(crate) fn kill_process_group(child: &mut Child) -> io::Result<()> {
    use rustix::process::{Pid, Signal, kill_process_group};

    let raw = i32::try_from(child.id()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let pid = Pid::from_raw(raw).ok_or(io::ErrorKind::InvalidInput)?;
    match kill_process_group(pid, Signal::KILL) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(unix))]
pub(crate) fn kill_process_group(child: &mut Child) -> io::Result<()> {
    child.kill()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_space_is_read_from_df() {
        assert!(free_bytes(Path::new("/")).is_some_and(|free| free > 0));
        assert_eq!(free_bytes(Path::new("/nonexistent/nabs")), None);
    }

    #[test]
    fn old_versions_are_recognized_in_every_spelling() {
        for version in ["2.21.0", "v2.21.0-desktop.1", "1.29.2"] {
            assert!(older(version, MIN_COMPOSE), "{version}");
        }
        for version in ["2.22.0", "v2.30.1", "5.0.0+ds1-0ubuntu1", "dev", ""] {
            assert!(!older(version, MIN_COMPOSE), "{version}");
        }
        assert!(older("23.0.6", MIN_ENGINE));
        assert!(!older("24.0.7", MIN_ENGINE));
    }

    #[test]
    fn small_hosts_are_reported_with_their_size() {
        assert_eq!(
            low_memory("MemTotal:        4028440 kB\nMemFree: 1 kB\n").unwrap(),
            "this host has 3.8 GiB of memory; 8 GiB are recommended"
        );
        // An 8 GiB virtual machine.
        assert_eq!(low_memory("MemTotal:        8132488 kB\n"), None);
        assert_eq!(low_memory(""), None);
        assert!(
            low_disk("/var/lib/docker", Some(9_500_000_000))
                .unwrap()
                .starts_with("only 9 GB are free in /var/lib/docker")
        );
        assert_eq!(low_disk("/var/lib/docker", Some(20_000_000_000)), None);
        assert_eq!(low_disk("/var/lib/docker", None), None);
    }
}
