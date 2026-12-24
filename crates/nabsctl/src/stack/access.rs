//! `nabsctl user` and `nabsctl role`: Registry's own user management (`registry access ...`)
//! run inside the running Registry container, so the command line goes through the same
//! checks and the same Keycloak client as the Workspace.

use std::{io::Write, process::Stdio};

use serde_json::Value;
use uuid::Uuid;

use super::{Company, Stack, StackError};

/// What to ask Registry.
#[derive(Debug, PartialEq, Eq)]
pub enum AccessCommand {
    ListUsers,
    AddUser {
        email: String,
        first_name: String,
        last_name: String,
        roles: Vec<String>,
        /// A password that stays (from an operator file); sent on standard input, never as an
        /// argument. Without it the person sets a password with a link.
        password: Option<String>,
    },
    RemoveUser {
        email: String,
    },
    /// Give an existing user exactly these roles in the company.
    AssignUser {
        email: String,
        roles: Vec<String>,
    },
    ListRoles,
    /// Create the role with this name, or give the existing one exactly these permissions.
    ApplyRole {
        name: String,
        permissions: Vec<String>,
    },
    ListPermissions,
}

impl AccessCommand {
    /// The words after `registry` for `company`.
    pub(crate) fn arguments_in(&self, company: Company) -> Vec<String> {
        let mut words: Vec<String> = match self {
            Self::ListUsers => vec!["users".into(), "list".into()],
            Self::ListRoles => vec!["roles".into(), "list".into()],
            Self::ListPermissions => vec!["permissions".into(), "list".into()],
            Self::ApplyRole { name, permissions } => {
                let mut words = vec![
                    "roles".into(),
                    "apply".into(),
                    "--name".into(),
                    name.clone(),
                ];
                for permission in permissions {
                    words.extend(["--permission".into(), permission.clone()]);
                }
                words
            }
            Self::AddUser {
                email,
                first_name,
                last_name,
                roles,
                password,
            } => {
                let mut words = vec![
                    "users".into(),
                    "add".into(),
                    "--email".into(),
                    email.clone(),
                    "--first-name".into(),
                    first_name.clone(),
                    "--last-name".into(),
                    last_name.clone(),
                ];
                for role in roles {
                    words.extend(["--role".into(), role.clone()]);
                }
                if password.is_some() {
                    words.push("--password-stdin".into());
                }
                words
            }
            Self::RemoveUser { email } => {
                vec![
                    "users".into(),
                    "remove".into(),
                    "--email".into(),
                    email.clone(),
                ]
            }
            Self::AssignUser { email, roles } => {
                let mut words = vec![
                    "users".into(),
                    "assign".into(),
                    "--email".into(),
                    email.clone(),
                ];
                for role in roles {
                    words.extend(["--role".into(), role.clone()]);
                }
                words
            }
        };
        let mut all = vec!["access".to_owned()];
        all.append(&mut words);
        all.extend([
            "--tenant".into(),
            company.tenant.to_string(),
            "--organization".into(),
            company.organization.to_string(),
        ]);
        all
    }
}

/// Registry's refusal: the problem document it printed on standard error.
pub(crate) fn refusal(stderr: &[u8]) -> Option<StackError> {
    let text = String::from_utf8_lossy(stderr);
    text.lines().rev().find_map(|line| {
        let problem: Value = serde_json::from_str(line).ok()?;
        Some(StackError::Refused(
            problem.get("detail")?.as_str()?.to_owned(),
        ))
    })
}

/// Run `command` in the Registry container of the running stack and return its answer.
pub(crate) fn run(stack: &Stack, command: &AccessCommand) -> Result<Value, StackError> {
    run_in(stack, command, stack.install.company.organization)
}

/// Run `command` for a company of the installation's tenant.
pub(crate) fn run_in(
    stack: &Stack,
    command: &AccessCommand,
    organization: Uuid,
) -> Result<Value, StackError> {
    let company = Company {
        organization,
        ..stack.install.company
    };
    let selection = stack.selection()?;
    let mut compose = stack.compose(&selection);
    compose
        .args(["exec", "-T", "registry", "registry"])
        .args(command.arguments_in(company))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let password = match command {
        AccessCommand::AddUser {
            password: Some(password),
            ..
        } => Some(password),
        _ => None,
    };
    compose.stdin(if password.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let failed = |error: std::io::Error| match error.kind() {
        std::io::ErrorKind::NotFound => StackError::DockerMissing,
        kind => StackError::Io(kind),
    };
    let mut child = compose.spawn().map_err(failed)?;
    if let (Some(password), Some(mut stdin)) = (password, child.stdin.take()) {
        // A Registry that exits before reading answers with its refusal below.
        let _ = writeln!(stdin, "{password}");
    }
    let output = child.wait_with_output().map_err(failed)?;
    if !output.status.success() {
        return Err(refusal(&output.stderr).unwrap_or(StackError::RegistryUnavailable));
    }
    serde_json::from_slice(&output.stdout).map_err(|_| StackError::RegistryUnavailable)
}

#[cfg(test)]
mod tests {
    use super::super::DEMO_SECOND_ORGANIZATION;
    use super::*;

    #[test]
    fn commands_name_the_installation_company() {
        let add = AccessCommand::AddUser {
            email: "max.muster@example.com".into(),
            first_name: "Max".into(),
            last_name: "Muster".into(),
            roles: vec!["purchasing".into(), "sales".into()],
            password: None,
        };
        assert_eq!(
            add.arguments_in(Company::SHARED),
            [
                "access",
                "users",
                "add",
                "--email",
                "max.muster@example.com",
                "--first-name",
                "Max",
                "--last-name",
                "Muster",
                "--role",
                "purchasing",
                "--role",
                "sales",
                "--tenant",
                "ddcae139-c1e8-47d2-8b48-349cb6f30ce5",
                "--organization",
                "3e793fb5-75a7-45f6-8f66-45a58fcec674",
            ]
        );
        assert_eq!(
            AccessCommand::ListRoles.arguments_in(Company::SHARED)[..3],
            ["access", "roles", "list"]
        );
        let known = AccessCommand::AddUser {
            email: "demo@example.com".into(),
            first_name: "Demo".into(),
            last_name: "User".into(),
            roles: vec![],
            password: Some("never-an-argument".into()),
        };
        let words = known.arguments_in(Company::SHARED);
        assert!(words.contains(&"--password-stdin".to_owned()));
        assert!(!words.iter().any(|word| word.contains("never-an-argument")));
        let assign = AccessCommand::AssignUser {
            email: "max.muster@example.com".into(),
            roles: vec!["sales".into()],
        };
        assert_eq!(
            assign.arguments_in(Company {
                organization: DEMO_SECOND_ORGANIZATION,
                ..Company::SHARED
            })[1..],
            [
                "users",
                "assign",
                "--email",
                "max.muster@example.com",
                "--role",
                "sales",
                "--tenant",
                "ddcae139-c1e8-47d2-8b48-349cb6f30ce5",
                "--organization",
                "b7c41e2a-5d3f-4c8e-9a61-2f0d8e7c5b39",
            ]
        );
        let apply = AccessCommand::ApplyRole {
            name: "Reader".into(),
            permissions: vec!["sales.order.read".into()],
        };
        assert_eq!(
            apply.arguments_in(Company::SHARED)[..7],
            [
                "access",
                "roles",
                "apply",
                "--name",
                "Reader",
                "--permission",
                "sales.order.read"
            ]
        );
    }

    #[test]
    fn registry_refusals_become_their_detail() {
        let stderr = b"{\"level\":\"INFO\"}\n{\"status\":409,\"title\":\"Last user administrator\",\"detail\":\"At least one active user must keep the right to manage users and roles.\"}\n";
        assert!(matches!(
            refusal(stderr),
            Some(StackError::Refused(detail)) if detail.starts_with("At least one active user")
        ));
        assert!(refusal(b"Error: no such service\n").is_none());
    }
}
