//! `nabsctl demo-data`: load the Backend's synthetic seed into the installation's empty
//! company through the owner APIs, and apply roles and users from an operator file.
//!
//! The demo has three companies of the same tenant (`demo_companies`): the German machine
//! builder in the installation's own company, the English one and the bookstore in two more.
//! A company whose profile this release's seed lacks is left out. The file's users get the
//! same roles in every loaded company.
//!
//! The seed ships in the Master Data image; it runs in a one-off Python container on the
//! stack's network as a temporary administrator that exists only for this run (a Registry
//! user with a random password and a Keycloak client that the runner deletes again). The stock
//! is booked by a demo person of the warehouse who stays, so that the journal names someone;
//! nobody knows their password. Roles, users and passwords are the operator's configuration.
//! The file's users also get some working time of their own.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::config::DeploymentConfig;

use super::{
    AccessCommand, DEMO_SECOND_ORGANIZATION, DEMO_THIRD_ORGANIZATION, Stack, StackError, access,
    generate::{self, random_hex},
    run, start_profiles,
};

const SEED_IN_IMAGE: &str = "master-data:/opt/nabs/seed/.";
const RUNNER: &str = "infrastructure/seed/run_seed.py";
/// Exit status of the seed when the company already has data of its own.
const NOT_EMPTY: i32 = 3;
const USERS_FILE_LIMIT: u64 = 64 * 1024;
/// Seconds to wait for the services after sharing the models.
const START_TIMEOUT: u64 = 600;
const PASSWORD_LIMIT: u64 = 1024;
/// The shortest password of every user but the public demo account.
const PASSWORD_MIN: usize = 12;
/// Sets the realm's password policy, login theme and demo password for the public demo account.
const REALM_SETUP: &str = "infrastructure/identity/setup_realm.py";

/// The demo companies: a profile of the Backend seed (tools/seed in core) and its company.
/// The Workspace offers them in this order, the installation's own first.
fn demo_companies(own: Uuid) -> [(&'static str, Uuid); 3] {
    [
        ("machine-builder-de", own),
        ("machine-builder", DEMO_SECOND_ORGANIZATION),
        ("bookstore", DEMO_THIRD_ORGANIZATION),
    ]
}

/// What `demo-data` did.
#[derive(Serialize)]
pub struct DemoReport {
    /// `loaded` or `already_loaded`.
    pub state: String,
    /// The configured AI models now also answer in the demo's other companies.
    pub models_shared: bool,
    /// The seed's summary of the first company, with `companies` listing each loaded one.
    pub seed: Value,
    pub roles: Vec<Applied>,
    pub users: Vec<Applied>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Applied {
    pub name: String,
    /// `created`, `changed`, `unchanged` or `exists`.
    pub outcome: String,
}

/// The operator file of `demo-data --users`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UsersFile {
    #[serde(default)]
    pub(crate) roles: Vec<RoleSpec>,
    #[serde(default)]
    pub(crate) users: Vec<UserSpec>,
}

/// A role: per permission area (`*` for every other area) `all`, `read` (the permissions
/// whose ID ends in `.read`) or `none`, plus single permissions.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RoleSpec {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) areas: BTreeMap<String, Grant>,
    #[serde(default)]
    pub(crate) permissions: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Grant {
    All,
    Read,
    None,
}

/// A user with roles (names or IDs) and a password file next to the users file.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UserSpec {
    pub(crate) email: String,
    pub(crate) first_name: String,
    pub(crate) last_name: String,
    #[serde(default)]
    pub(crate) roles: Vec<String>,
    pub(crate) password_file: PathBuf,
    /// The account the login page offers to everyone ("Demo access: ... / ..."); its password
    /// may be short. Only on a disposable deployment, and at most one user.
    #[serde(default)]
    pub(crate) public_demo: bool,
}

impl UsersFile {
    /// The public demo account and its password, if the file names one.
    fn public_demo<'a>(&'a self, passwords: &'a [String]) -> Option<(&'a UserSpec, &'a str)> {
        self.users
            .iter()
            .zip(passwords)
            .find(|(user, _)| user.public_demo)
            .map(|(user, password)| (user, password.as_str()))
    }
}

fn invalid(detail: impl Into<String>) -> StackError {
    StackError::UsersFile(detail.into())
}

/// Read and check the users file and every password it names before anything changes. A
/// `public_demo` user is allowed only on a `disposable` deployment.
pub(crate) fn read_users(
    path: &Path,
    disposable: bool,
) -> Result<(UsersFile, Vec<String>), StackError> {
    let text = read_small(path, USERS_FILE_LIMIT)?;
    let file: UsersFile = serde_json::from_str(&text).map_err(|error| {
        invalid(format!(
            "{} is not a users file (line {}, column {})",
            path.display(),
            error.line(),
            error.column()
        ))
    })?;
    let demos: Vec<&str> = file
        .users
        .iter()
        .filter(|user| user.public_demo)
        .map(|user| user.email.as_str())
        .collect();
    if demos.len() > 1 {
        return Err(invalid(format!(
            "only one user may be the public demo account (public_demo); {} are",
            demos.join(", ")
        )));
    }
    if let (Some(demo), false) = (demos.first(), disposable) {
        return Err(invalid(format!(
            "{demo} is marked public_demo, which works only on a deployment created with nabsctl init --disposable; this one is not"
        )));
    }
    let base = path.parent().unwrap_or(Path::new("."));
    let passwords = file
        .users
        .iter()
        .map(|user| {
            let password_file = base.join(&user.password_file);
            let metadata = fs::symlink_metadata(&password_file)
                .map_err(|_| invalid(format!("cannot read {}", password_file.display())))?;
            if !metadata.is_file() || !crate::config::private(&metadata) {
                return Err(invalid(format!(
                    "{} must be a private file (mode 600) of the operator",
                    password_file.display()
                )));
            }
            let password = read_small(&password_file, PASSWORD_LIMIT)?;
            let password = password.trim_end_matches(['\r', '\n']).to_owned();
            // The public demo password is published on the login page anyway.
            let shortest = if user.public_demo { 1 } else { PASSWORD_MIN };
            if password.chars().count() < shortest || password.contains(['\r', '\n']) {
                return Err(invalid(format!(
                    "the password of {} needs one line of at least {shortest} characters",
                    user.email
                )));
            }
            Ok(password)
        })
        .collect::<Result<_, _>>()?;
    Ok((file, passwords))
}

fn read_small(path: &Path, limit: u64) -> Result<String, StackError> {
    let mut text = String::new();
    fs::File::open(path)
        .and_then(|file| file.take(limit + 1).read_to_string(&mut text))
        .map_err(|_| invalid(format!("cannot read {}", path.display())))?;
    if text.len() as u64 > limit {
        return Err(invalid(format!("{} is too large", path.display())));
    }
    Ok(text)
}

/// The permission IDs of a role spec, from Registry's catalog (`permissions list`).
pub(crate) fn permissions_of(role: &RoleSpec, catalog: &Value) -> Result<Vec<String>, StackError> {
    let areas = catalog["areas"]
        .as_array()
        .ok_or(StackError::RegistryUnavailable)?;
    let known: BTreeSet<&str> = areas
        .iter()
        .filter_map(|area| area["id"].as_str())
        .collect();
    if let Some(unknown) = role
        .areas
        .keys()
        .find(|area| *area != "*" && !known.contains(area.as_str()))
    {
        return Err(invalid(format!(
            "role {}: unknown area {unknown} (known: {})",
            role.name,
            known.into_iter().collect::<Vec<_>>().join(", ")
        )));
    }
    let mut permissions: BTreeSet<String> = role.permissions.iter().cloned().collect();
    for area in areas {
        let id = area["id"].as_str().unwrap_or_default();
        let grant = role
            .areas
            .get(id)
            .or_else(|| role.areas.get("*"))
            .copied()
            .unwrap_or(Grant::None);
        let ids = area["permissions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|permission| permission["id"].as_str());
        permissions.extend(
            ids.filter(|permission| match grant {
                Grant::All => true,
                Grant::Read => permission.ends_with(".read"),
                Grant::None => false,
            })
            .map(str::to_owned),
        );
    }
    Ok(permissions.into_iter().collect())
}

/// Role IDs for names or IDs, from `roles list`.
pub(crate) fn role_ids(wanted: &[String], roles: &Value) -> Result<Vec<String>, StackError> {
    let roles = roles["roles"]
        .as_array()
        .ok_or(StackError::RegistryUnavailable)?;
    wanted
        .iter()
        .map(|wanted| {
            roles
                .iter()
                .find(|role| {
                    role["id"].as_str() == Some(wanted.as_str())
                        || role["name"]
                            .as_str()
                            .is_some_and(|name| name.to_lowercase() == wanted.to_lowercase())
                })
                .and_then(|role| role["id"].as_str())
                .map(str::to_owned)
                .ok_or_else(|| invalid(format!("unknown role {wanted}")))
        })
        .collect()
}

/// Load the demo companies, then apply the users file.
pub fn demo_data(
    root: &Path,
    platform: &Path,
    users: Option<&Path>,
) -> Result<DemoReport, StackError> {
    let stack = Stack::open(root, platform)?;
    let disposable = DeploymentConfig::load(root)
        .map_err(|_| StackError::NotInitialized)?
        .disposable();
    let users = users
        .map(|users| read_users(users, disposable))
        .transpose()?;
    let selection = stack.selection()?;
    let running = |name: &str| selection.profiles.iter().any(|profile| profile == name);
    if !(running("sales") && running("inventory")) {
        return Err(StackError::ProfilesMissing);
    }
    let runner = stack.platform.join(RUNNER);
    if !runner.is_file() {
        return Err(StackError::MissingPlatformFile(RUNNER));
    }
    if !stack.platform.join(REALM_SETUP).is_file() {
        return Err(StackError::MissingPlatformFile(REALM_SETUP));
    }

    let (state, seed) = seed(&stack, &runner)?;
    let others = loaded_others(&seed, stack.install.company.organization);
    let (roles, users) = match users {
        Some((file, passwords)) => {
            let applied = apply_users(&stack, &file, &passwords, &others)?;
            // Only disposable deployments may have had a public demo account to undo.
            if disposable {
                public_demo(&stack, file.public_demo(&passwords))?;
            }
            if state == "loaded" && !file.users.is_empty() {
                own_weeks(&stack, &runner, &file, &passwords, &others)?;
            }
            applied
        }
        None => (Vec::new(), Vec::new()),
    };
    // One model configuration and one budget for all demo companies; the list survives `reset`.
    let models_shared = generate::share_models(&stack.dir, &others)?;
    if models_shared {
        // Registry reads the list when it starts.
        start_profiles(&stack, &selection.profiles, START_TIMEOUT)?;
    }
    Ok(DemoReport {
        state,
        models_shared,
        seed,
        roles,
        users,
    })
}

/// The seed's files out of the Master Data image, for the runner.
fn seed_files(stack: &Stack) -> Result<tempfile::TempDir, StackError> {
    let copy = tempfile::Builder::new()
        .prefix(".demo-seed-")
        .tempdir_in(&stack.dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // The runner reads the copy as another user.
        fs::set_permissions(copy.path(), fs::Permissions::from_mode(0o755))?;
    }
    let selection = stack.selection()?;
    let mut command = stack.compose(&selection);
    command.arg("cp").arg(SEED_IN_IMAGE).arg(copy.path());
    run(command, "cp", std::time::Duration::from_secs(120))?;
    Ok(copy)
}

/// The names of the accounts there are, in lower case.
fn accounts(stack: &Stack) -> Result<BTreeSet<String>, StackError> {
    let listed = access::run(stack, &AccessCommand::ListUsers)?;
    Ok(listed["users"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|user| user["username"].as_str())
        .map(str::to_lowercase)
        .collect())
}

/// Lars Lager works in the warehouse of every demo company and books its stock.
fn warehouse_person(stack: &Stack, companies: &[(&str, Uuid)]) -> Result<String, StackError> {
    let email = format!("lars.lager@{}", stack.install.host);
    let roles = vec!["warehouse".to_owned()];
    if !accounts(stack)?.contains(&email.to_lowercase()) {
        access::run(
            stack,
            &AccessCommand::AddUser {
                email: email.clone(),
                first_name: "Lars".into(),
                last_name: "Lager".into(),
                roles: roles.clone(),
                password: Some(random_hex(24)?),
            },
        )?;
    }
    for (_, organization) in companies {
        let assign = AccessCommand::AssignUser {
            email: email.clone(),
            roles: roles.clone(),
        };
        access::run_in(stack, &assign, *organization)?;
    }
    Ok(email)
}

/// Gives the file's users some working time of their own, so that their week is not empty.
fn own_weeks(
    stack: &Stack,
    runner: &Path,
    file: &UsersFile,
    passwords: &[String],
    others: &[Uuid],
) -> Result<(), StackError> {
    let people: Vec<Value> = file
        .users
        .iter()
        .zip(passwords)
        .map(
            |(user, password)| json!({"username": user.email.to_lowercase(), "password": password}),
        )
        .collect();
    let own = stack.install.company.organization;
    let companies: Vec<(&str, Uuid)> = demo_companies(own)
        .into_iter()
        .filter(|(_, organization)| *organization == own || others.contains(organization))
        .collect();
    let copy = seed_files(stack)?;
    let config = json!({"people": people});
    run_seed(stack, runner, copy.path(), config, &companies).map(drop)
}

/// Run the seed as a temporary administrator that is removed again in every case.
fn seed(stack: &Stack, runner: &Path) -> Result<(String, Value), StackError> {
    let copy = seed_files(stack)?;

    let email = format!("nabsctl-seed-{}@{}", random_hex(4)?, stack.install.host);
    let password = random_hex(24)?;
    access::run(
        stack,
        &AccessCommand::AddUser {
            email: email.clone(),
            first_name: "nabsctl".into(),
            last_name: "Seed".into(),
            roles: vec!["administrator".into()],
            password: Some(password.clone()),
        },
    )?;
    // The other companies only with a Registry that can give the administrator roles there.
    let own = stack.install.company.organization;
    let companies: Vec<(&str, Uuid)> = demo_companies(own)
        .into_iter()
        .filter(|(_, organization)| {
            *organization == own
                || access::run_in(
                    stack,
                    &AccessCommand::AssignUser {
                        email: email.clone(),
                        roles: vec!["administrator".into()],
                    },
                    *organization,
                )
                .is_ok()
        })
        .collect();
    let outcome = warehouse_person(stack, &companies).and_then(|warehouse| {
        let config = json!({
            "username": email, "password": password, "warehouse": warehouse,
        });
        run_seed(stack, runner, copy.path(), config, &companies)
    });
    let removed = access::run(
        stack,
        &AccessCommand::RemoveUser {
            email: email.clone(),
        },
    );
    let outcome = outcome?;
    removed.map_err(|_| {
        StackError::Refused(format!(
            "the data is loaded, but the temporary user {email} is still there; remove it with nabsctl user remove --email {email}"
        ))
    })?;
    Ok(outcome)
}

/// The companies besides the installation's own that the seed loaded (it lists its companies).
fn loaded_others(summary: &Value, own: Uuid) -> Vec<Uuid> {
    summary["companies"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|company| company["organization"].as_str()?.parse().ok())
        .filter(|organization| *organization != own)
        .collect()
}

fn run_seed(
    stack: &Stack,
    runner: &Path,
    copy: &Path,
    mut config: Value,
    companies: &[(&str, Uuid)],
) -> Result<(String, Value), StackError> {
    let selection = stack.selection()?;
    let mut command = stack.compose(&selection);
    let mount = |from: &Path, to: &str| format!("{}:{to}:ro", from.display());
    command
        .args(["run", "--rm", "--no-deps", "-T", "--volume"])
        .arg(mount(copy, "/opt/nabs/seed"))
        .arg("--volume")
        .arg(mount(runner, "/opt/nabs/run_seed.py"))
        .args(["identity-setup", "python", "-B", "/opt/nabs/run_seed.py"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let failed = |error: std::io::Error| match error.kind() {
        std::io::ErrorKind::NotFound => StackError::DockerMissing,
        kind => StackError::Io(kind),
    };
    let mut child = command.spawn().map_err(failed)?;
    let companies: Vec<Value> = companies
        .iter()
        .map(|(profile, organization)| json!({"profile": profile, "organization": organization}))
        .collect();
    config["tenant"] = json!(stack.install.company.tenant);
    config["companies"] = json!(companies);
    if let Some(mut stdin) = child.stdin.take() {
        // A runner that exits before reading reports through its exit status.
        let _ = writeln!(stdin, "{config}");
    }
    let output = child.wait_with_output().map_err(failed)?;
    match output.status.code() {
        Some(0) => {}
        Some(NOT_EMPTY) => return Err(StackError::CompanyNotEmpty),
        _ => return Err(StackError::Compose("run (demo-data seed)")),
    }
    let summary: Value = String::from_utf8_lossy(&output.stdout)
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str(line).ok())
        .ok_or(StackError::Compose("run (demo-data seed)"))?;
    let state = summary["state"].as_str().unwrap_or("loaded").to_owned();
    Ok((state, summary))
}

/// Apply the roles, then add the users that do not exist yet; in the demo's other companies,
/// the roles there too and the same roles for each user.
fn apply_users(
    stack: &Stack,
    file: &UsersFile,
    passwords: &[String],
    others: &[Uuid],
) -> Result<(Vec<Applied>, Vec<Applied>), StackError> {
    let mut roles = Vec::new();
    if !file.roles.is_empty() {
        let catalog = access::run(stack, &AccessCommand::ListPermissions)?;
        for role in &file.roles {
            let permissions = permissions_of(role, &catalog)?;
            let answer = access::run(
                stack,
                &AccessCommand::ApplyRole {
                    name: role.name.clone(),
                    permissions: permissions.clone(),
                },
            )?;
            for &organization in others {
                access::run_in(
                    stack,
                    &AccessCommand::ApplyRole {
                        name: role.name.clone(),
                        permissions: permissions.clone(),
                    },
                    organization,
                )?;
            }
            roles.push(Applied {
                name: role.name.clone(),
                outcome: answer["outcome"].as_str().unwrap_or("changed").to_owned(),
            });
        }
    }
    let mut users = Vec::new();
    if !file.users.is_empty() {
        let known = access::run(stack, &AccessCommand::ListRoles)?;
        let existing = accounts(stack)?;
        for (user, password) in file.users.iter().zip(passwords) {
            let outcome = if existing.contains(&user.email.to_lowercase()) {
                "exists"
            } else {
                // Registry takes no short password; Keycloak gets the public demo one below.
                let password = if password.chars().count() < PASSWORD_MIN {
                    random_hex(24)?
                } else {
                    password.clone()
                };
                access::run(
                    stack,
                    &AccessCommand::AddUser {
                        email: user.email.clone(),
                        first_name: user.first_name.clone(),
                        last_name: user.last_name.clone(),
                        roles: role_ids(&user.roles, &known)?,
                        password: Some(password),
                    },
                )?;
                "created"
            };
            users.push(Applied {
                name: user.email.clone(),
                outcome: outcome.to_owned(),
            });
        }
        for &organization in others {
            let known = access::run_in(stack, &AccessCommand::ListRoles, organization)?;
            for user in &file.users {
                access::run_in(
                    stack,
                    &AccessCommand::AssignUser {
                        email: user.email.clone(),
                        roles: role_ids(&user.roles, &known)?,
                    },
                    organization,
                )?;
            }
        }
    }
    Ok((roles, users))
}

/// The realm password policy that the public demo password needs: the standard one, with the
/// shortest length lowered to that password's.
pub(crate) fn demo_policy(password: &str) -> String {
    let length = password.chars().count().clamp(1, PASSWORD_MIN);
    format!("length({length}) and notUsername")
}

/// Give Keycloak the public demo account (policy, login theme, password), or undo that.
fn public_demo(stack: &Stack, demo: Option<(&UserSpec, &str)>) -> Result<(), StackError> {
    let config = match demo {
        Some((user, password)) => json!({
            "username": user.email.to_lowercase(),
            "password": password,
            "policy": demo_policy(password),
        }),
        None => json!({"username": null}),
    };
    let selection = stack.selection()?;
    let mut command = stack.compose(&selection);
    command
        .args(["run", "--rm", "--no-deps", "-T", "identity-setup"])
        .args(["python", "-B", "/opt/nabs/setup_realm.py", "--public-demo"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let failed = |error: std::io::Error| match error.kind() {
        std::io::ErrorKind::NotFound => StackError::DockerMissing,
        kind => StackError::Io(kind),
    };
    let mut child = command.spawn().map_err(failed)?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{config}");
    }
    if !child.wait().map_err(failed)?.success() {
        return Err(StackError::Compose("run (identity-setup --public-demo)"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::Company;
    use super::*;

    fn catalog() -> Value {
        json!({"areas": [
            {"id": "sales", "permissions": [{"id": "sales.quotation.read"}, {"id": "sales.quotation.issue"}]},
            {"id": "administration", "permissions": [
                {"id": "registry.users.manage"}, {"id": "platform.logs.read"}]},
        ]})
    }

    fn role(areas: &[(&str, Grant)], permissions: &[&str]) -> RoleSpec {
        RoleSpec {
            name: "Visitor".into(),
            areas: areas
                .iter()
                .map(|(area, grant)| ((*area).to_owned(), *grant))
                .collect(),
            permissions: permissions.iter().map(|p| (*p).to_owned()).collect(),
        }
    }

    #[test]
    fn areas_grant_all_or_only_reading() {
        let everything_but_admin = role(&[("*", Grant::All), ("administration", Grant::Read)], &[]);
        assert_eq!(
            permissions_of(&everything_but_admin, &catalog()).unwrap(),
            [
                "platform.logs.read",
                "sales.quotation.issue",
                "sales.quotation.read"
            ]
        );
        let single = role(&[], &["registry.users.manage"]);
        assert_eq!(
            permissions_of(&single, &catalog()).unwrap(),
            ["registry.users.manage"]
        );
        let none = role(&[("*", Grant::Read), ("sales", Grant::None)], &[]);
        assert_eq!(
            permissions_of(&none, &catalog()).unwrap(),
            ["platform.logs.read"]
        );
        assert!(matches!(
            permissions_of(&role(&[("finance", Grant::All)], &[]), &catalog()),
            Err(StackError::UsersFile(detail)) if detail.contains("unknown area finance")
        ));
    }

    #[test]
    fn users_name_roles_by_name_or_id() {
        let roles = json!({"roles": [
            {"id": "administrator", "name": "Administrator"},
            {"id": "6f1c", "name": "Visitor"},
        ]});
        assert_eq!(
            role_ids(&["visitor".into(), "administrator".into()], &roles).unwrap(),
            ["6f1c", "administrator"]
        );
        assert!(role_ids(&["auditor".into()], &roles).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn users_file_needs_private_password_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let users = dir.path().join("users.json");
        fs::write(
            &users,
            r#"{"roles": [{"name": "Visitor", "areas": {"*": "all", "administration": "read"}}],
                "users": [{"email": "visitor@example.com", "first_name": "Vera", "last_name": "Visitor",
                           "roles": ["Visitor"], "password_file": "visitor-password"}]}"#,
        )
        .unwrap();
        let password = dir.path().join("visitor-password");
        fs::write(&password, "correct horse battery\n").unwrap();
        fs::set_permissions(&password, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            read_users(&users, false),
            Err(StackError::UsersFile(_))
        ));
        fs::set_permissions(&password, fs::Permissions::from_mode(0o600)).unwrap();
        let (file, passwords) = read_users(&users, false).unwrap();
        assert_eq!(passwords, ["correct horse battery"]);
        assert_eq!(file.roles[0].areas["administration"], Grant::Read);
        fs::write(&password, "too short\n").unwrap();
        assert!(matches!(
            read_users(&users, false),
            Err(StackError::UsersFile(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn only_a_disposable_deployment_has_one_public_demo_user_with_a_short_password() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let password = |name: &str, text: &str| {
            let path = dir.path().join(name);
            fs::write(&path, text).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        };
        password("demo.pw", "demo");
        password("other.pw", "correct horse battery\n");
        let users = dir.path().join("users.json");
        let write = |demo: bool, other: bool| {
            let user = |email: &str, file: &str, public: bool| {
                json!({"email": email, "first_name": "Demo", "last_name": "User",
                       "roles": ["Visitor"], "password_file": file, "public_demo": public})
            };
            let file = json!({"users": [
                user("demo@example.com", "demo.pw", demo),
                user("other@example.com", "other.pw", other),
            ]});
            fs::write(&users, file.to_string()).unwrap();
        };
        let refused = |disposable: bool, needle: &str| match read_users(&users, disposable) {
            Err(StackError::UsersFile(detail)) => assert!(detail.contains(needle), "{detail}"),
            other => panic!("expected a refusal with {needle}, got {other:?}"),
        };

        // A short password is allowed only for the public demo account.
        write(true, false);
        let (file, passwords) = read_users(&users, true).unwrap();
        assert_eq!(passwords, ["demo", "correct horse battery"]);
        let (demo, password) = file.public_demo(&passwords).unwrap();
        assert_eq!(
            (demo.email.as_str(), password),
            ("demo@example.com", "demo")
        );
        // Only on a disposable deployment.
        refused(false, "init --disposable");
        // At most one public demo account.
        write(true, true);
        refused(true, "only one user");
        // Without public_demo, the 12 characters apply to everyone, disposable or not.
        write(false, false);
        refused(
            true,
            "demo@example.com needs one line of at least 12 characters",
        );
    }

    #[test]
    fn the_other_companies_count_only_when_the_seed_loaded_them() {
        let own = Uuid::from_u128(1);
        let others = |seed: Value| loaded_others(&seed, own);
        assert!(others(json!({"state": "loaded", "articles": 603})).is_empty());
        let first = json!({"profile": "machine-builder-de", "organization": own});
        assert!(others(json!({"companies": [first]})).is_empty());
        let third = json!({"profile": "bookstore", "organization": DEMO_THIRD_ORGANIZATION});
        assert_eq!(
            others(json!({"companies": [first, third]})),
            [DEMO_THIRD_ORGANIZATION]
        );
        // The Workspace offers the companies in this order: the installation's own first.
        let generated = (0..64).map(|_| Company::generate().organization);
        for own in generated.chain([Company::SHARED.organization]) {
            let organizations = demo_companies(own).map(|(_, id)| id);
            assert!(
                organizations.is_sorted() && organizations[0] == own,
                "{own}"
            );
        }
    }

    #[test]
    fn the_demo_policy_lowers_only_the_length() {
        assert_eq!(demo_policy("demo"), "length(4) and notUsername");
        assert_eq!(demo_policy("x"), "length(1) and notUsername");
        assert_eq!(
            demo_policy("a much longer password"),
            "length(12) and notUsername"
        );
    }
}
