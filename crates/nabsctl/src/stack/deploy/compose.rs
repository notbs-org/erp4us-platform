//! Generates `deploy/compose.yaml` from `compose.yaml` and `images.lock`, so the stack has one
//! source: platforms that deploy a Compose file from Git (Coolify, Portainer) get the same
//! services, with these differences:
//!
//! - images come from images.lock, written into the file;
//! - every business area runs; the operator and diagnostics services do not (the
//!   diagnostics panel needs the host agent of `nabsctl`);
//! - there is no model: no test model, no gateway and no budget ledger, so the assistant is
//!   off and says so (`nabs-init` leaves the model out of the Workspace settings);
//! - a bind mount becomes a named configuration volume per service and target directory, which
//!   the `nabs-init` service fills (`nabsctl deploy-init`): no file of the host, no relative path;
//! - a generated secret is not interpolated by Compose: the service starts through `run.sh`,
//!   which substitutes it from the service's own `env` file;
//! - the proxy publishes plain HTTP (for a TLS proxy in front, like Coolify's) and its own HTTPS,
//!   both on loopback unless `NABS_LISTEN` says otherwise.
//!
//! `NABS_WRITE_DEPLOY=1 cargo test -p nabsctl deploy_compose` rewrites the file.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use yaml_serde::{Mapping, Value};

use super::{CONFIG_DIR, PLATFORM_DIR, ROOT};
use crate::stack::{DEPLOY_IMAGES, parse_lock, variable};

/// Settings of the deploy file that the platform asks for; every other `${...}` of
/// compose.yaml is either generated (`runtime`) or fixed here.
const HOST: &str =
    "${NABS_HOST:?Set NABS_HOST to the host name users open, such as erp.example.com}";
/// Where a service with generated secrets finds `run.sh` and its `env`, next to the scripts
/// some services mount.
const RUN: &str = "/opt/nabs";
/// Directories of the deployment directory that services mount whole.
const STACK_TREES: [&str; 1] = ["maintenance"];
/// Operator overrides of `nabsctl`'s compose.env that the deploy file leaves at their default.
const DEFAULTED: [&str; 2] = ["NABS_DOCUMENTS_MAIL_FILE", "NABS_MODEL_EGRESS_INTERNAL"];
/// Services of compose.yaml the deploy file leaves out: the test model must never answer real
/// users, and without a model the gateway and the budget ledger have nothing to do.
const WITHOUT_MODEL: [&str; 3] = ["model-mock", "model-gateway", "registry-ledger"];

const HEADER: &str = "\
# Not Another Business System for Coolify and Portainer: deploy this file from the Git repository
# (a release tag) and set NABS_HOST and NABS_ADMIN_PASSWORD. See docs/deploy.md.
#
# Generated from compose.yaml and images.lock; do not edit. After changing either, run
#   NABS_WRITE_DEPLOY=1 cargo test -p nabsctl deploy_compose
#
# Settings:
#   NABS_HOST            host name users open (required), e.g. erp.example.com
#   NABS_ADMIN_PASSWORD  first password of the user admin, at least 12 characters (required;
#                        Keycloak asks for a new one at the first sign-in)
#   NABS_PORT            port in the address users open [443]
#   NABS_LISTEN          address the two published ports bind to [127.0.0.1]
#   NABS_HTTP_PORT       plain HTTP for a TLS proxy in front [8081]
#   NABS_HTTPS_PORT      HTTPS with the installation's own certificate [8443]
# nabs-init generates every other secret once and keeps it in the nabs-state volume.

";

/// The entrypoint and command of the images whose services take generated secrets, for
/// services that do not set them in compose.yaml.
fn image_start(image: &str) -> Result<(Vec<String>, Vec<String>), String> {
    let list = |items: &[&str]| items.iter().map(|item| (*item).to_owned()).collect();
    let runtime = image
        .strip_prefix("ghcr.io/notbs-org/runtime-")
        .and_then(|rest| rest.split([':', '@']).next());
    Ok(match image {
        _ if image.starts_with("mongo:") => (list(&["docker-entrypoint.sh"]), list(&["mongod"])),
        _ if image.starts_with("postgres:") => {
            (list(&["docker-entrypoint.sh"]), list(&["postgres"]))
        }
        _ if image.starts_with("nats:") => (
            list(&["docker-entrypoint.sh"]),
            list(&["nats-server", "--config", "/etc/nats/nats-server.conf"]),
        ),
        _ if image.starts_with("docker.io/library/python:") => (vec![], list(&["python3"])),
        _ if image.starts_with("ghcr.io/notbs-org/preview-keycloak:") => {
            (list(&["/opt/keycloak/bin/kc.sh"]), vec![])
        }
        _ if runtime.is_some() => (
            vec![format!("/usr/local/bin/{}", runtime.unwrap_or_default())],
            vec![],
        ),
        _ => {
            return Err(format!(
                "add the entrypoint and command of {image} to image_start"
            ));
        }
    })
}

struct Context<'a> {
    platform: &'a Path,
    /// Names nabsctl writes into compose.env with a generated value.
    runtime: &'a BTreeSet<String>,
    images: BTreeMap<String, String>,
}

/// The extent of `${...}` starting at `start` (which points at `$`), nested defaults included.
fn closing(text: &str, start: usize) -> Result<usize, String> {
    let mut depth = 0;
    for (index, char) in text[start..].char_indices() {
        match char {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Ok(start + index);
                }
            }
            _ => {}
        }
    }
    Err(format!("unclosed ${{ in {text}"))
}

/// `NAME` and the operator text (`:-default`, `:?message`) of the inside of `${...}`.
fn split_variable(inner: &str) -> (&str, &str) {
    let end = inner
        .find(|char: char| !(char.is_ascii_alphanumeric() || char == '_'))
        .unwrap_or(inner.len());
    inner.split_at(end)
}

impl Context<'_> {
    /// Rewrite the Compose interpolation of `text`; generated names become `[[NAME]]`, which
    /// neither Compose nor a platform reads as a variable, for `run.sh`, and are added to `used`.
    fn interpolate(&self, text: &str, used: &mut BTreeSet<String>) -> Result<String, String> {
        let mut out = String::new();
        let mut rest = text;
        while let Some(index) = rest.find('$') {
            out.push_str(&rest[..index]);
            let tail = &rest[index..];
            if let Some(after) = tail.strip_prefix("$$") {
                out.push_str("$$");
                rest = after;
                continue;
            }
            if !tail.starts_with("${") {
                return Err(format!("unbraced variable in {text}"));
            }
            let end = closing(tail, 0)?;
            let (name, operator) = split_variable(&tail[2..end]);
            if self.runtime.contains(name) {
                used.insert(name.to_owned());
                out.push_str(&format!("[[{name}]]"));
            } else if name == "NABS_HOST" {
                out.push_str(HOST);
            } else if DEFAULTED.contains(&name) {
                let default = operator
                    .strip_prefix(":-")
                    .ok_or_else(|| format!("{name} needs a default in compose.yaml"))?;
                out.push_str(&self.interpolate(default, used)?);
            } else {
                return Err(format!(
                    "decide how deploy/compose.yaml sets {name} (deploy/compose.rs)"
                ));
            }
            rest = &tail[end + 1..];
        }
        out.push_str(rest);
        Ok(out)
    }

    fn strings(
        &self,
        value: &mut Value,
        used: &mut BTreeSet<String>,
    ) -> Result<BTreeSet<String>, String> {
        let mut keys = BTreeSet::new();
        match value {
            Value::String(text) => *text = self.interpolate(text, used)?,
            Value::Sequence(items) => {
                for item in items {
                    self.strings(item, used)?;
                }
            }
            Value::Mapping(map) => {
                for (key, item) in map.iter_mut() {
                    let mut mine = BTreeSet::new();
                    self.strings(item, &mut mine)?;
                    if !mine.is_empty() {
                        keys.insert(key.as_str().unwrap_or_default().to_owned());
                    }
                    used.extend(mine);
                }
            }
            _ => {}
        }
        Ok(keys)
    }

    /// The source of a bind mount: (`stack:` or `platform:` path, whether it is a directory).
    fn source(&self, source: &str) -> Result<(String, bool), String> {
        if let Some(path) = source.strip_prefix("./") {
            let dir = self.platform.join(path).is_dir();
            return Ok((format!("platform:{path}"), dir));
        }
        let Some(inner) = source.strip_prefix("${") else {
            return Err(format!("unknown mount source {source}"));
        };
        let end = closing(source, 0)?;
        let (name, operator) = split_variable(&inner[..end - 2]);
        let after = &source[end + 1..];
        if name == "NABS_STATE" {
            let path = after
                .strip_prefix('/')
                .ok_or_else(|| format!("unknown mount source {source}"))?;
            // The Workspace sign-in settings with every business area.
            let path = path.replace(
                "${NABS_WORKSPACE_CONFIG:-demo-oidc.json}",
                "workspace-purchasing.json",
            );
            if path.contains('$') {
                return Err(format!("unknown mount source {source}"));
            }
            return Ok((
                format!("stack:{path}"),
                STACK_TREES.contains(&path.as_str()),
            ));
        }
        match operator.strip_prefix(":-") {
            Some(default) if DEFAULTED.contains(&name) && after.is_empty() => self.source(default),
            _ => Err(format!("unknown mount source {source}")),
        }
    }
}

/// `SOURCE:TARGET[:MODE]`, with `:` inside `${...}` left alone.
fn split_mount(text: &str) -> Result<Vec<String>, String> {
    let mut parts = vec![String::new()];
    let mut depth = 0;
    for char in text.chars() {
        match char {
            '{' => depth += 1,
            '}' => depth -= 1,
            ':' if depth == 0 => {
                parts.push(String::new());
                continue;
            }
            _ => {}
        }
        if let Some(part) = parts.last_mut() {
            part.push(char);
        }
    }
    Ok(parts)
}

fn slug(path: &str) -> String {
    path.trim_matches('/')
        .chars()
        .map(|char| match char {
            'a'..='z' | '0'..='9' => char,
            'A'..='Z' => char.to_ascii_lowercase(),
            _ => '-',
        })
        .collect()
}

fn string(text: &str) -> Value {
    Value::String(text.to_owned())
}

fn strings(items: &[String]) -> Value {
    Value::Sequence(items.iter().map(|item| string(item)).collect())
}

fn list(value: Option<&Value>) -> Result<Option<Vec<String>>, String> {
    match value {
        None => Ok(None),
        Some(Value::Sequence(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "entrypoint and command must be lists of strings".to_owned())
            })
            .collect::<Result<_, _>>()
            .map(Some),
        Some(_) => Err("entrypoint and command must be lists in compose.yaml".to_owned()),
    }
}

/// What `nabs-init` places, as its arguments.
#[derive(Default)]
struct Placements {
    args: Vec<String>,
    volumes: BTreeSet<String>,
}

impl Placements {
    fn add(&mut self, flag: &str, value: String) {
        self.args.push(flag.to_owned());
        self.args.push(value);
    }
}

/// Generate `deploy/compose.yaml`; `runtime` are the generated names of compose.env.
pub(crate) fn generate(
    compose: &str,
    lock: &str,
    platform: &Path,
    runtime: &BTreeSet<String>,
) -> Result<String, String> {
    let mut document: Value = yaml_serde::from_str(compose).map_err(|error| error.to_string())?;
    document.apply_merge().map_err(|error| error.to_string())?;
    let lock = parse_lock(lock).map_err(|error| error.to_string())?;
    let mut images = BTreeMap::new();
    for (name, reference) in lock {
        match reference {
            Some(reference) => {
                images.insert(variable(name), reference);
            }
            // Until the init image is pinned, the platform builds it.
            None if DEPLOY_IMAGES.contains(&name) => {}
            None => return Err(format!("{name} is not published in images.lock")),
        }
    }
    let context = Context {
        platform,
        runtime,
        images,
    };
    let services = document
        .get("services")
        .and_then(Value::as_mapping)
        .ok_or("compose.yaml has no services")?
        .clone();
    let mut data_volumes: Vec<String> = document
        .get("volumes")
        .and_then(Value::as_mapping)
        .map(|volumes| {
            volumes
                .keys()
                .filter_map(|key| key.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();

    let mut placements = Placements::default();
    let mut out_services = Mapping::new();
    for (name, service) in services {
        let name = name.as_str().ok_or("service names are strings")?.to_owned();
        if WITHOUT_MODEL.contains(&name.as_str()) {
            continue;
        }
        let mut service = service
            .as_mapping()
            .cloned()
            .ok_or_else(|| format!("{name} is not a mapping"))?;
        if let Some(profiles) = service.remove("profiles") {
            let profiles = list(Some(&profiles))?.unwrap_or_default();
            if profiles
                .iter()
                .any(|p| p == "operator" || p == "diagnostics")
            {
                continue;
            }
        }
        convert(
            &context,
            &name,
            &mut service,
            &mut placements,
            &data_volumes,
        )?;
        out_services.insert(string(&name), Value::Mapping(service));
    }

    let mut init = Mapping::new();
    match context.images.get(&variable("nabs-init")) {
        // Published by .github/workflows/init-image.yml and pinned in images.lock.
        Some(image) => {
            init.insert(string("image"), string(image));
        }
        // Not pinned yet: the platform builds it from this repository.
        None => {
            let mut build = Mapping::new();
            build.insert(string("context"), string(".."));
            build.insert(string("dockerfile"), string("deploy/Dockerfile"));
            init.insert(string("build"), Value::Mapping(build));
            init.insert(string("pull_policy"), string("build"));
        }
    }
    init.insert(string("restart"), string("no"));
    init.insert(string("read_only"), Value::Bool(true));
    init.insert(string("cap_drop"), strings(&["ALL".to_owned()]));
    init.insert(
        string("security_opt"),
        strings(&["no-new-privileges:true".to_owned()]),
    );
    init.insert(string("network_mode"), string("none"));
    let mut environment = Mapping::new();
    environment.insert(string("NABS_HOST"), string(HOST));
    environment.insert(string("NABS_PORT"), string("${NABS_PORT:-443}"));
    environment.insert(
        string("NABS_ADMIN_PASSWORD"),
        string("${NABS_ADMIN_PASSWORD:?Set NABS_ADMIN_PASSWORD to the first password of admin, at least 12 characters}"),
    );
    init.insert(string("environment"), Value::Mapping(environment));
    let mut command = vec![
        "--root".to_owned(),
        ROOT.to_owned(),
        "--platform-dir".to_owned(),
        PLATFORM_DIR.to_owned(),
        "deploy-init".to_owned(),
    ];
    command.extend(placements.args);
    init.insert(string("command"), strings(&command));
    let mut volumes = vec!["nabs-state:/var/lib/nabs".to_owned()];
    volumes.extend(
        placements
            .volumes
            .iter()
            .map(|volume| format!("{volume}:{CONFIG_DIR}/{volume}")),
    );
    init.insert(string("volumes"), strings(&volumes));

    let mut all = Mapping::new();
    all.insert(string("nabs-init"), Value::Mapping(init));
    for (key, value) in out_services {
        all.insert(key, value);
    }

    let mut out = Mapping::new();
    out.insert(string("services"), Value::Mapping(all));
    if let Some(Value::Mapping(networks)) = document.get("networks") {
        let mut networks = Value::Mapping(networks.clone());
        context.strings(&mut networks, &mut BTreeSet::new())?;
        // `internal: "true"` after the default is the boolean Compose expects.
        if let Value::Mapping(map) = &mut networks {
            for (_, network) in map.iter_mut() {
                if let Some(internal) = network.get_mut("internal")
                    && internal.as_str() == Some("true")
                {
                    *internal = Value::Bool(true);
                }
            }
        }
        out.insert(string("networks"), networks);
    }
    data_volumes.push("nabs-state".to_owned());
    data_volumes.extend(placements.volumes);
    let mut volumes = Mapping::new();
    for volume in data_volumes {
        volumes.insert(string(&volume), Value::Mapping(Mapping::new()));
    }
    out.insert(string("volumes"), Value::Mapping(volumes));
    let text = yaml_serde::to_string(&Value::Mapping(out)).map_err(|error| error.to_string())?;
    // YAML 1.1 readers take a bare `no` for false; Compose wants the string.
    let text = text.replace("restart: no\n", "restart: \"no\"\n");
    Ok(format!("{HEADER}{text}"))
}

fn convert(
    context: &Context<'_>,
    name: &str,
    service: &mut Mapping,
    placements: &mut Placements,
    data_volumes: &[String],
) -> Result<(), String> {
    // Images from images.lock.
    if let Some(Value::String(image)) = service.get("image").cloned() {
        let resolved = match image.strip_prefix("${") {
            Some(inner) => {
                let (variable, _) = split_variable(inner);
                context
                    .images
                    .get(variable)
                    .cloned()
                    .ok_or_else(|| format!("{name}: unknown image {image}"))?
            }
            None => image,
        };
        service.insert(string("image"), string(&resolved));
    }
    let image = service
        .get("image")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{name} has no image"))?
        .to_owned();
    if image.contains('$') || !image.contains("@sha256:") {
        return Err(format!("{name} must pin its image by digest: {image}"));
    }

    // The proxy publishes plain HTTP and its own HTTPS; no other service publishes ports.
    if service.remove("ports").is_some() {
        if name != "proxy" {
            return Err(format!("{name} publishes ports; only the proxy may"));
        }
        service.insert(
            string("ports"),
            strings(&[
                "${NABS_LISTEN:-127.0.0.1}:${NABS_HTTP_PORT:-8081}:8081".to_owned(),
                "${NABS_LISTEN:-127.0.0.1}:${NABS_HTTPS_PORT:-8443}:8443".to_owned(),
            ]),
        );
    }
    // The revision labels only make `nabsctl` recreate the proxy and Registry.
    if let Some(Value::Mapping(labels)) = service.get_mut("labels") {
        labels.remove("nabs.proxy.revision");
        labels.remove("nabs.models.revision");
        if labels.is_empty() {
            service.remove("labels");
        }
    }

    // Bind mounts become configuration volumes that nabs-init fills.
    // (volume, target, mode); configuration volumes are read-only.
    let mut mounts: Vec<(String, String, String)> = Vec::new();
    let mut groups: BTreeMap<String, String> = BTreeMap::new(); // target directory -> volume
    if let Some(Value::Sequence(volumes)) = service.remove("volumes") {
        for volume in volumes {
            let text = volume
                .as_str()
                .ok_or_else(|| format!("{name}: use the short volume syntax"))?;
            let parts = split_mount(text)?;
            let (source, target) = match parts.as_slice() {
                [source, target] | [source, target, _] => (source.as_str(), target.as_str()),
                _ => return Err(format!("{name}: cannot read the mount {text}")),
            };
            if data_volumes.iter().any(|volume| volume == source) {
                let mode = parts
                    .get(2)
                    .map(|mode| format!(":{mode}"))
                    .unwrap_or_default();
                mounts.push((source.to_owned(), target.to_owned(), mode));
                continue;
            }
            let (from, tree) = context.source(source)?;
            if tree {
                let volume = format!("config-{name}-{}", slug(target));
                placements.add("--tree", format!("{volume}={from}"));
                placements.volumes.insert(volume.clone());
                groups.insert(target.to_owned(), volume.clone());
                mounts.push((volume, target.to_owned(), ":ro".to_owned()));
            } else {
                let target = PathBuf::from(target);
                let directory = target
                    .parent()
                    .and_then(Path::to_str)
                    .ok_or_else(|| format!("{name}: cannot mount at {}", target.display()))?;
                let file = target
                    .file_name()
                    .and_then(|file| file.to_str())
                    .ok_or_else(|| format!("{name}: cannot mount at {}", target.display()))?;
                let volume = format!("config-{name}-{}", slug(directory));
                placements.add("--file", format!("{volume}/{file}={from}"));
                placements.volumes.insert(volume.clone());
                groups.insert(directory.to_owned(), volume.clone());
                if !mounts.iter().any(|(existing, _, _)| *existing == volume) {
                    mounts.push((volume, directory.to_owned(), ":ro".to_owned()));
                }
            }
        }
    }

    // Bridges to a left-out service go too.
    if let Some(Value::Sequence(command)) = service.get_mut("command") {
        command.retain(|arg| {
            !arg.as_str().is_some_and(|arg| {
                WITHOUT_MODEL
                    .iter()
                    .any(|left_out| arg.contains(&format!("={left_out}:")))
            })
        });
    }

    // Generated secrets: through run.sh, never through Compose.
    let mut used = BTreeSet::new();
    let mut expand = BTreeSet::new();
    if let Some(environment) = service.get_mut("environment") {
        expand = context.strings(environment, &mut used)?;
    }
    for key in ["command", "entrypoint", "healthcheck"] {
        if let Some(value) = service.get_mut(key) {
            let mut mine = BTreeSet::new();
            context.strings(value, &mut mine)?;
            if key == "healthcheck" && !mine.is_empty() {
                return Err(format!(
                    "{name}: a health check cannot use generated secrets"
                ));
            }
            used.extend(mine);
        }
    }
    if !used.is_empty() {
        let volume = format!("config-{name}-{}", slug(RUN));
        placements.add(
            "--env",
            format!(
                "{volume}={}",
                used.iter().cloned().collect::<Vec<_>>().join(",")
            ),
        );
        placements.volumes.insert(volume.clone());
        groups.insert(RUN.to_owned(), volume.clone());
        if !mounts.iter().any(|(existing, _, _)| *existing == volume) {
            mounts.push((volume, RUN.to_owned(), ":ro".to_owned()));
        }
        let wrapper = vec!["/bin/sh".to_owned(), format!("{RUN}/run.sh")];
        let entrypoint = list(service.get("entrypoint"))?;
        let command = list(service.get("command"))?;
        let (image_entrypoint, image_command) = match entrypoint {
            Some(entrypoint) => (entrypoint, None),
            None => {
                let (entrypoint, command) = image_start(&image)?;
                (entrypoint, Some(command))
            }
        };
        service.insert(
            string("entrypoint"),
            strings(&[wrapper, image_entrypoint].concat()),
        );
        if command.is_none()
            && let Some(image_command) = image_command
            && !image_command.is_empty()
        {
            service.insert(string("command"), strings(&image_command));
        }
        if !expand.is_empty()
            && let Some(Value::Mapping(environment)) = service.get_mut("environment")
        {
            environment.insert(
                string("NABS_EXPAND"),
                string(&expand.iter().cloned().collect::<Vec<_>>().join(" ")),
            );
        }
    }

    // Mount points of other volumes inside a configuration volume exist before the mount.
    let mut inner = BTreeSet::new();
    for (_, target, _) in &mounts {
        for (directory, volume) in &groups {
            if let Some(inside) = target.strip_prefix(&format!("{directory}/")) {
                inner.insert(format!("{volume}/{inside}"));
            }
        }
    }
    for dir in inner {
        placements.add("--dir", dir);
    }
    if !mounts.is_empty() {
        let volumes = mounts
            .iter()
            .map(|(volume, target, mode)| format!("{volume}:{target}{mode}"))
            .collect::<Vec<_>>();
        service.insert(string("volumes"), strings(&volumes));
    }

    // One-shot services say so: a platform that sets a restart policy on every service
    // (Coolify) would otherwise start them again and again.
    if !service.contains_key("restart") {
        service.insert(string("restart"), string("no"));
    }

    // Every service starts after nabs-init has placed its files.
    let mut ready = Mapping::new();
    ready.insert(
        string("condition"),
        string("service_completed_successfully"),
    );
    let mut depends = match service.remove("depends_on") {
        Some(Value::Mapping(depends)) => depends,
        None => Mapping::new(),
        Some(_) => return Err(format!("{name}: use the long depends_on syntax")),
    };
    for left_out in WITHOUT_MODEL {
        depends.remove(left_out);
    }
    depends.insert(string("nabs-init"), Value::Mapping(ready));
    service.insert(string("depends_on"), Value::Mapping(depends));
    Ok(())
}
