use std::{ffi::OsString, io, net::IpAddr, path::PathBuf, process::ExitCode};

use clap::{Parser, Subcommand, ValueEnum};
use nabsctl::backup::{self, BackupError};
use nabsctl::config::{Channel, ConfigError, DeploymentConfig, InitAction, Profile};
use nabsctl::docker::{self, ProbeError};
use nabsctl::stack::maintenance;
use nabsctl::stack::{self, AccessCommand, InitOptions, StackError, StackProfile, UpOptions};
use serde::Serialize;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Parser)]
#[command(
    version,
    about = "Install and run Not Another Business System with the images pinned in images.lock"
)]
struct Cli {
    #[arg(long, global = true, value_enum, default_value_t = Output::Text)]
    output: Output,

    /// Operator-owned private deployment directory (its parent must exist).
    #[arg(long, global = true, default_value = ".nabs")]
    root: PathBuf,

    /// platform directory with compose.yaml and images.lock.
    #[arg(long, global = true, default_value = ".")]
    platform_dir: PathBuf,

    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Output {
    Text,
    Json,
}

#[derive(Subcommand)]
enum Command {
    /// Initialize the deployment and generate every secret and certificate of the stack. Warns
    /// when this host lacks what the stack needs.
    Init {
        #[arg(long)]
        dry_run: bool,
        /// Host name users open over HTTPS [default: nabs.localhost].
        #[arg(long)]
        host: Option<String>,
        /// HTTPS port of the host [default: 443].
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: Option<u16>,
        /// Address the HTTPS port binds to [default: 127.0.0.1].
        #[arg(long)]
        listen: Option<IpAddr>,
        /// Allow `nabsctl reset` to delete this deployment's data (demos, tests). Accepted only
        /// when the deployment is created; it cannot be added later.
        #[arg(long)]
        disposable: bool,
    },
    /// Start the stack (core plus selected profiles) and wait until it is healthy.
    Up {
        /// Business profiles to add to the core; repeat or use `all`.
        #[arg(long = "profile", value_enum)]
        profiles: Vec<StackProfile>,
        /// Development only: build the Backend images from this core checkout.
        #[arg(long)]
        build_from: Option<PathBuf>,
        /// Development only: build the Workspace UI image from this ui checkout.
        #[arg(long)]
        ui_from: Option<PathBuf>,
        /// Seconds to wait for health after starting the containers.
        #[arg(long, default_value_t = 600)]
        wait_timeout: u64,
        /// Publish the Keycloak administration console on the listen address. Without it, the
        /// console is reachable only on 127.0.0.1 (for example through an SSH tunnel).
        /// `update` keeps the choice of the last `up`.
        #[arg(long)]
        expose_keycloak_admin: bool,
    },
    /// Bring the installation to this platform checkout: add new generated settings, give
    /// the administrator the release's permissions, pull images.lock and recreate the
    /// remembered profiles.
    Update {
        /// Seconds to wait for health after starting the containers.
        #[arg(long, default_value_t = 600)]
        wait_timeout: u64,
    },
    /// Issue new certificates for the site and the model gateway under a new local CA and
    /// restart the stack with them. Browsers must trust the new CA. A site certificate of
    /// your own stays.
    RenewCertificates {
        /// Seconds to wait for health after starting the containers.
        #[arg(long, default_value_t = 600)]
        wait_timeout: u64,
    },
    /// Pause or resume access to the installation.
    Maintenance {
        #[command(subcommand)]
        command: MaintenanceCommand,
    },
    /// Show the running release, the release of the platform checkout and the services that
    /// differ from the release.
    Status,
    /// Back up the whole installation, check a backup, or restore one into an empty deployment.
    Backup {
        #[command(subcommand)]
        command: BackupCommand,
    },
    /// Serve the admin panel's restarts, updates and rollbacks of single services:
    /// Diagnostics reaches this agent on a socket in the stack directory. Runs until stopped.
    Agent,
    /// Load synthetic demo data (articles, partners, stock, open quotations) through the owner
    /// APIs: the German machine builder into the empty installation's company, the English one
    /// and a bookstore into two more companies; optionally apply roles and users from a file
    /// (the users get their roles in all three companies).
    DemoData {
        /// JSON file of roles and users to create, e.g. {"roles": [{"name": "Visitor", "areas":
        /// {"*": "all", "administration": "read"}}], "users": [{"email": "v@example.com",
        /// "first_name": "Vera", "last_name": "Visitor", "roles": ["Visitor"], "password_file":
        /// "visitor-password"}]}. An area grants all, read (IDs ending in .read) or none of its
        /// permissions; "permissions" adds single ones. Password files (mode 600, next to the
        /// file) hold a password that stays. Existing users and unchanged roles stay as they are.
        /// On a deployment created with --disposable, one user may have "public_demo": true: the
        /// login page then shows its email and password with a "Sign in as demo" button, and its
        /// password may be shorter than 12 characters (e.g. demo).
        #[arg(long)]
        users: Option<PathBuf>,
    },
    /// Delete all data of a disposable deployment and start it again empty; settings,
    /// secrets and certificates in the deployment directory and the month's AI cost stay.
    Reset {
        /// Do not ask for the host name (only on a deployment created with --disposable).
        #[arg(long)]
        yes: bool,
        /// Seconds to wait for health after starting the containers.
        #[arg(long, default_value_t = 600)]
        wait_timeout: u64,
    },
    /// Stop and remove the stack's containers; data stays unless --volumes.
    Down {
        /// Also delete every database, document and key store. Cannot be undone.
        #[arg(long)]
        volumes: bool,
    },
    /// Run a docker compose subcommand on the stack, e.g. `nabsctl compose -- logs keycloak`.
    Compose {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<OsString>,
    },
    /// Add, remove and list the people who sign in (the same as Administration → Users).
    User {
        #[command(subcommand)]
        command: UserCommand,
    },
    /// List the roles and their permissions (change them in Administration → Roles).
    Role {
        #[command(subcommand)]
        command: RoleCommand,
    },
    /// Inspect local deployment configuration, never secrets.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Check local configuration, the Docker and Compose versions and Docker access without
    /// changing services.
    Doctor,
    /// Print the nabsctl version.
    Version,
    /// Prepare the stack of deploy/compose.yaml for Coolify or Portainer: run inside its
    /// nabs-init service, with NABS_HOST, NABS_PORT and NABS_ADMIN_PASSWORD from the platform.
    #[command(hide = true)]
    DeployInit {
        /// VOLUME/NAME=stack:PATH or VOLUME/NAME=platform:PATH
        #[arg(long = "file")]
        files: Vec<String>,
        /// VOLUME=stack:DIR or VOLUME=platform:DIR
        #[arg(long = "tree")]
        trees: Vec<String>,
        /// VOLUME/DIR: an empty mount point
        #[arg(long = "dir")]
        dirs: Vec<String>,
        /// VOLUME=NAME,NAME: the generated values a service takes and its run.sh
        #[arg(long = "env")]
        envs: Vec<String>,
        /// Where the configuration volumes are mounted.
        #[arg(long, default_value = stack::deploy::CONFIG_DIR)]
        config_dir: PathBuf,
    },
}

#[derive(Subcommand)]
enum MaintenanceCommand {
    /// Show everyone the maintenance page.
    On {
        /// Public message shown to everyone.
        #[arg(long)]
        reason: String,
        /// Expected end (RFC 3339); does not automatically reopen the installation.
        #[arg(long)]
        until: Option<String>,
    },
    /// Open the installation again.
    Off,
    /// Show whether maintenance is on, since when, why and who started it.
    Status,
}

#[derive(Subcommand)]
enum BackupCommand {
    /// Stop the stack briefly and archive its settings, secrets and every volume.
    Create,
    /// Check a backup's files against their recorded SHA-256 without Docker.
    Verify { bundle: PathBuf },
    /// Restore a verified backup into an empty deployment of the same images.lock.
    Restore { bundle: PathBuf },
}

#[derive(Subcommand)]
enum UserCommand {
    /// Create an account, give it roles and print the link with which the person sets a password.
    Add {
        #[arg(long)]
        email: String,
        #[arg(long)]
        first_name: String,
        #[arg(long)]
        last_name: String,
        /// Role ID, e.g. administrator, sales, purchasing, warehouse; repeat for more.
        #[arg(long = "role")]
        roles: Vec<String>,
    },
    /// Delete the account and its roles. The last user administrator stays.
    Remove {
        #[arg(long)]
        email: String,
    },
    /// List every person with roles, status and last sign-in.
    List,
}

#[derive(Subcommand)]
enum RoleCommand {
    /// List the roles: predefined, changed and the company's own.
    List,
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Validate the local deployment configuration.
    Validate,
    /// Show the deployment identity, profile and channel.
    Show,
}

#[derive(Debug, thiserror::Error)]
enum CliError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Probe(#[from] ProbeError),
    #[error(transparent)]
    Stack(#[from] StackError),
    #[error(transparent)]
    Backup(BackupError),
    #[error("docker compose exited with status {0}")]
    Passthrough(i32),
    #[error("cannot write command output")]
    Output,
}

impl From<BackupError> for CliError {
    fn from(error: BackupError) -> Self {
        match error {
            BackupError::Stack(error) => Self::Stack(error),
            BackupError::Config(error) => Self::Config(error),
            error => Self::Backup(error),
        }
    }
}

impl CliError {
    fn kind(&self) -> (&'static str, u8) {
        match self {
            Self::Config(ConfigError::NotInitialized) => ("not_initialized", 7),
            Self::Config(ConfigError::Conflict | ConfigError::DisposableLater) => {
                ("deployment_conflict", 8)
            }
            Self::Config(ConfigError::Io(_)) => ("config_io", 3),
            Self::Config(ConfigError::Serialize) => ("internal", 1),
            Self::Config(_) => ("invalid_config", 6),
            Self::Probe(ProbeError::DockerMissing) => ("docker_missing", 9),
            Self::Probe(ProbeError::ComposeUnavailable) => ("compose_unavailable", 9),
            Self::Probe(ProbeError::ComposeTooOld(_)) => ("compose_too_old", 9),
            Self::Probe(ProbeError::EngineTooOld(_)) => ("docker_too_old", 9),
            Self::Probe(ProbeError::DaemonUnavailable) => ("docker_daemon_unavailable", 9),
            Self::Probe(ProbeError::Timeout) => ("docker_timeout", 9),
            Self::Probe(ProbeError::Io(_)) => ("docker_io", 9),
            Self::Stack(
                StackError::InvalidHost
                | StackError::UnsupportedPath
                | StackError::InvalidLock(_)
                | StackError::InvalidCheckout(..)
                | StackError::MissingPlatformFile(_),
            ) => ("invalid_stack_input", 6),
            Self::Stack(StackError::NotInitialized) => ("not_initialized", 7),
            Self::Stack(StackError::Conflict(_) | StackError::LegacyInstall) => {
                ("deployment_conflict", 8)
            }
            Self::Stack(StackError::UnsafeState) => ("invalid_config", 6),
            Self::Stack(StackError::Unpublished(_)) => ("images_unpublished", 5),
            Self::Stack(StackError::Io(_)) => ("stack_io", 3),
            Self::Stack(StackError::DockerMissing) => ("docker_missing", 9),
            Self::Stack(StackError::Compose(_) | StackError::Timeout(_)) => ("compose_failed", 9),
            Self::Stack(StackError::Refused(_)) => ("access_refused", 10),
            Self::Stack(StackError::RegistryUnavailable) => ("registry_unavailable", 9),
            Self::Stack(StackError::NotDisposable | StackError::NotConfirmed) => {
                ("reset_refused", 11)
            }
            Self::Stack(StackError::CompanyNotEmpty) => ("company_not_empty", 12),
            Self::Stack(StackError::ProfilesMissing) => ("profiles_missing", 6),
            Self::Stack(StackError::UsersFile(_)) => ("invalid_users_file", 6),
            Self::Stack(_) => ("internal", 1),
            Self::Passthrough(_) => ("compose_failed", 9),
            Self::Backup(BackupError::Integrity(_)) => ("backup_integrity", 4),
            Self::Backup(BackupError::DifferentRelease) => ("backup_release_mismatch", 5),
            Self::Backup(BackupError::TargetNotEmpty(_)) => ("restore_target_not_empty", 8),
            Self::Backup(BackupError::Io(_)) => ("backup_io", 3),
            Self::Backup(_) => ("backup_failed", 9),
            Self::Output => ("internal", 1),
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli.command, cli.output, &cli.root, &cli.platform_dir) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let (code, status) = error.kind();
            let message = error.to_string();
            if cli.output == Output::Json {
                eprintln!("{}", serde_json::json!({"code": code, "message": message}));
            } else {
                eprintln!("nabsctl: {message}");
            }
            ExitCode::from(status)
        }
    }
}

fn run(
    command: Command,
    output: Output,
    root: &std::path::Path,
    platform: &std::path::Path,
) -> Result<(), CliError> {
    match command {
        Command::Up {
            profiles,
            build_from,
            ui_from,
            wait_timeout,
            expose_keycloak_admin,
        } => {
            let result = stack::up(
                root,
                platform,
                &UpOptions {
                    profiles,
                    backend: build_from,
                    ui: ui_from,
                    wait_timeout,
                    expose_keycloak_admin,
                },
            )?;
            write_result(
                output,
                &result,
                format_args!(
                    "Not Another Business System is running at {}\nSign in as {}; the first-login password is in {} \
                     (Keycloak asks you to replace it).\nTo avoid browser warnings, trust {}.\n{}{}{}",
                    result.url,
                    result.admin_user,
                    result.admin_password_file.display(),
                    result.ca_certificate.display(),
                    assistant_off(result.assistant_switched_off),
                    expiring_certificates(&result.expiring_certificates),
                    endpoints(&result.admin_endpoints),
                ),
            )
        }
        Command::Maintenance { command } => {
            let action = match command {
                MaintenanceCommand::On { reason, until } => maintenance::Command::On(reason, until),
                MaintenanceCommand::Off => maintenance::Command::Off,
                MaintenanceCommand::Status => maintenance::Command::Status,
            };
            match maintenance::run(root, platform, action)? {
                None => write_result(
                    output,
                    &serde_json::json!({"on":false}),
                    format_args!("Maintenance: off"),
                ),
                Some(state) => write_result(
                    output,
                    &state,
                    format_args!(
                        "Maintenance: on\nReason: {}\nStarted by: {}\nStarted at: {}\nExpected end: {}",
                        state.notice.reason,
                        state.started_by,
                        state.notice.started(),
                        state.notice.expected_end.as_deref().unwrap_or("—")
                    ),
                ),
            }
        }
        Command::Status => {
            let result = stack::status(root, platform)?;
            if !result.started {
                return write_result(
                    output,
                    &result,
                    format_args!("Not started yet; run `nabsctl up`.\nURL: {}", result.url),
                );
            }
            let checkout = result
                .checkout_release
                .as_deref()
                .map(|name| format!("\nThe platform checkout is at release {name}; run `nabsctl update` to install it."))
                .unwrap_or_default();
            write_result(
                output,
                &result,
                format_args!(
                    "{}Release: {}\nURL: {}\nProfiles: {}\nDiffer from the release: {}{}",
                    expiring_certificates(&result.expiring_certificates),
                    release_text(result.release.as_deref(), result.development_build),
                    result.url,
                    list(result.profiles.iter()),
                    list(result.differs_from_release.iter()),
                    checkout,
                ),
            )
        }
        Command::Update { wait_timeout } => {
            let result = stack::update(root, platform, wait_timeout)?;
            write_result(
                output,
                &result,
                format_args!(
                    "Not Another Business System is updated to release {} and running at {}\nNew settings: {}\nAdministrator permissions {}\n{}{}{}Changed images: {}\n{}",
                    release_text(result.up.release.as_deref(), !result.up.built.is_empty()),
                    result.up.url,
                    list(result.added_settings.iter()),
                    if result.administrator_permissions_updated {
                        "updated"
                    } else {
                        "unchanged"
                    },
                    renamed_routes(&result.renamed_model_routes),
                    assistant_off(result.up.assistant_switched_off),
                    expiring_certificates(&result.up.expiring_certificates),
                    list(result.changed_images.iter()),
                    endpoints(&result.up.admin_endpoints),
                ),
            )
        }
        Command::RenewCertificates { wait_timeout } => {
            let result = stack::renew_certificates(root, platform, wait_timeout)?;
            write_result(
                output,
                &result,
                format_args!(
                    "Certificates renewed{}.\n{}",
                    if result.restarted {
                        " and the stack restarted with them"
                    } else {
                        "; the next nabsctl up uses them"
                    },
                    if result.own_site_certificate {
                        "The site keeps your own certificate; only the model gateway has a new one."
                            .to_owned()
                    } else {
                        format!(
                            "Trust the new {} wherever the old one was trusted.",
                            result.ca_certificate.display()
                        )
                    },
                ),
            )
        }
        Command::Backup { command } => match command {
            BackupCommand::Create => {
                let result = backup::create(root, platform)?;
                write_result(
                    output,
                    &result,
                    format_args!(
                        "Backup written to {}\nVolumes: {}",
                        result.bundle.display(),
                        list(result.volumes.iter())
                    ),
                )
            }
            BackupCommand::Verify { bundle } => {
                let manifest = backup::verify(&bundle)?;
                write_result(
                    output,
                    &serde_json::json!({"valid": true, "created_at": manifest.created_at,
                                        "volumes": manifest.volumes.keys().collect::<Vec<_>>()}),
                    format_args!(
                        "Backup from {} is complete and unchanged",
                        manifest.created_at
                    ),
                )
            }
            BackupCommand::Restore { bundle } => {
                let result = backup::restore(root, platform, &bundle)?;
                write_result(
                    output,
                    &result,
                    format_args!(
                        "Restored {} and started Not Another Business System at {}",
                        list(result.volumes.iter()),
                        result.up.url
                    ),
                )
            }
        },
        Command::Agent => {
            #[cfg(unix)]
            {
                nabsctl::agent::serve(root, platform, nabsctl::agent::DIAGNOSTICS_UID)?;
            }
            Ok(())
        }
        Command::Down { volumes } => {
            stack::down(root, platform, volumes)?;
            write_result(
                output,
                &serde_json::json!({"state": "down", "volumes_deleted": volumes}),
                format_args!(
                    "Stack stopped{}",
                    if volumes {
                        " and its data deleted"
                    } else {
                        "; data kept"
                    }
                ),
            )
        }
        Command::Compose { args } => {
            let status = stack::passthrough(root, platform, &args)?;
            match status.code() {
                Some(0) => Ok(()),
                code => Err(CliError::Passthrough(code.unwrap_or(-1))),
            }
        }
        Command::DemoData { users } => {
            let report = stack::demo_data(root, platform, users.as_deref())?;
            let applied = |items: &[stack::Applied]| {
                list(
                    items
                        .iter()
                        .map(|item| format!("{} ({})", item.name, item.outcome)),
                )
            };
            write_result(
                output,
                &report,
                format_args!(
                    "{}{}\nRoles: {}\nUsers: {}",
                    if report.state == "already_loaded" {
                        "Demo data is already loaded; nothing changed".to_owned()
                    } else {
                        format!(
                            "Loaded the demo companies {}; the first has {} articles, {} partners, stock for {} articles, {} open quotations",
                            list(
                                report.seed["companies"]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter_map(|company| company["profile"].as_str())
                            ),
                            report.seed["articles"],
                            report.seed["partners"],
                            report.seed["stocked_articles"],
                            report.seed["quotations"],
                        )
                    },
                    if report.models_shared {
                        "\nThe AI models now also answer in the other demo companies, on the same budget"
                    } else {
                        ""
                    },
                    applied(&report.roles),
                    applied(&report.users),
                ),
            )
        }
        Command::Reset { yes, wait_timeout } => {
            let config = DeploymentConfig::load(root)?;
            if !config.disposable() {
                return Err(StackError::NotDisposable.into());
            }
            let host = stack::host(root, platform)?;
            stack::confirm_reset(config.disposable(), yes, &host, || {
                eprint!(
                    "This deletes every database, document and user of {host}. Type the host name to go on: "
                );
                let mut line = String::new();
                io::stdin().read_line(&mut line).ok().map(|_| line)
            })?;
            let result = stack::reset(root, platform, wait_timeout)?;
            write_result(
                output,
                &result,
                format_args!(
                    "All data deleted; Not Another Business System is running again, empty, at {}\nSign in as {} with the first-login password in {}",
                    result.url,
                    result.admin_user,
                    result.admin_password_file.display(),
                ),
            )
        }
        Command::Init {
            dry_run,
            host,
            port,
            listen,
            disposable,
        } => {
            if host.as_deref().is_some_and(|host| !stack::valid_host(host)) {
                return Err(StackError::InvalidHost.into());
            }
            let result = DeploymentConfig::init(
                root,
                Profile::Production,
                Channel::Stable,
                disposable,
                dry_run,
            )?;
            let summary = format!(
                "{} ({}, {})",
                result.action.description(),
                result.profile.as_str(),
                result.channel.as_str(),
            );
            // Warnings only: init itself needs no Docker, so the host can be prepared later.
            let warnings = if matches!(result.action, InitAction::Unchanged) {
                Vec::new()
            } else {
                docker::missing_requirements()
            };
            let warned: String = warnings
                .iter()
                .map(|warning| format!("\nWARNING: {warning}"))
                .collect();
            let mut json = serde_json::json!({
                "action": result.action,
                "profile": result.profile,
                "channel": result.channel,
                "deployment_id": result.deployment_id,
                "disposable": result.disposable,
                "warnings": warnings,
            });
            if dry_run {
                return write_result(output, &json, format_args!("{summary}{warned}"));
            }
            let stack = stack::init(
                root,
                &InitOptions {
                    host,
                    port,
                    listen,
                    admin_password: None,
                },
            )?;
            json["stack"] = serde_json::to_value(&stack).map_err(|_| StackError::Encode)?;
            write_result(
                output,
                &json,
                format_args!(
                    "{summary}\nStack secrets and certificates {} in {}{warned}\nNext: nabsctl up, then open {}",
                    stack.action,
                    stack.directory.display(),
                    stack.url,
                ),
            )
        }
        Command::User { command } => {
            let (command, verb) = match command {
                UserCommand::Add {
                    email,
                    first_name,
                    last_name,
                    roles,
                } => (
                    AccessCommand::AddUser {
                        email,
                        first_name,
                        last_name,
                        roles,
                        password: None,
                    },
                    "add",
                ),
                UserCommand::Remove { email } => (AccessCommand::RemoveUser { email }, "remove"),
                UserCommand::List => (AccessCommand::ListUsers, "list"),
            };
            let answer = stack::access(root, platform, &command)?;
            let text = match verb {
                "add" => added_user(&answer),
                "remove" => format!("Removed user {}", answer["removed"].as_str().unwrap_or("")),
                _ => user_table(&answer),
            };
            write_result(output, &answer, format_args!("{text}"))
        }
        Command::Role {
            command: RoleCommand::List,
        } => {
            let answer = stack::access(root, platform, &AccessCommand::ListRoles)?;
            write_result(output, &answer, format_args!("{}", role_table(&answer)))
        }
        Command::Config { command } => {
            let config = DeploymentConfig::load(root)?;
            match command {
                ConfigCommand::Validate => write_result(
                    output,
                    &serde_json::json!({"valid": true}),
                    format_args!("Deployment configuration is valid"),
                ),
                ConfigCommand::Show => write_result(
                    output,
                    &serde_json::json!({
                        "deployment_id": config.deployment_id(),
                        "profile": config.profile(),
                        "channel": config.channel(),
                        "disposable": config.disposable(),
                    }),
                    format_args!(
                        "Deployment {} ({}, {}{})",
                        config.deployment_id(),
                        config.profile().as_str(),
                        config.channel().as_str(),
                        if config.disposable() {
                            ", disposable"
                        } else {
                            ""
                        },
                    ),
                ),
            }
        }
        Command::DeployInit {
            files,
            trees,
            dirs,
            envs,
            config_dir,
        } => {
            use stack::deploy::{self, Placement};
            let mut placements = Vec::new();
            for (texts, parse) in [
                (
                    &files,
                    Placement::file as fn(&str) -> Result<Placement, StackError>,
                ),
                (&trees, Placement::tree),
                (&dirs, Placement::dir),
                (&envs, Placement::env),
            ] {
                for text in texts {
                    placements.push(parse(text)?);
                }
            }
            let setting = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
            let port = match setting("NABS_PORT") {
                None => 443,
                Some(port) => port
                    .parse::<u16>()
                    .ok()
                    .filter(|port| *port > 0)
                    .ok_or_else(|| {
                        StackError::Refused(format!("NABS_PORT must be a port number, not {port}"))
                    })?,
            };
            let settings = deploy::Settings {
                host: setting("NABS_HOST").unwrap_or_default(),
                port,
                admin_password: setting("NABS_ADMIN_PASSWORD"),
            };
            let report = deploy::run(root, platform, &config_dir, &settings, &placements)?;
            write_result(
                output,
                &report,
                format_args!(
                    "Not Another Business System {} for {}; files placed for {} mounts{}.\n\
                     Sign in as {} with the first password from NABS_ADMIN_PASSWORD (Keycloak asks you to replace it).",
                    if report.action == "created" {
                        "initialized"
                    } else {
                        "settings checked"
                    },
                    report.url,
                    report.placed,
                    if report.added_settings.is_empty() {
                        String::new()
                    } else {
                        format!("; new settings: {}", report.added_settings.join(", "))
                    },
                    report.admin_user,
                ),
            )
        }
        Command::Version => write_result(
            output,
            &serde_json::json!({"version": VERSION}),
            format_args!("nabsctl {VERSION}"),
        ),
        Command::Doctor => {
            DeploymentConfig::load(root)?;
            docker::probe_local()?;
            write_result(
                output,
                &serde_json::json!({"config": "valid", "compose": "available", "local_docker": "reachable"}),
                format_args!("Deployment configuration, Compose and local Docker access are ready"),
            )
        }
    }
}

/// One line per administration endpoint: where it is and who can reach it.
fn endpoints(endpoints: &[stack::AdminEndpoint]) -> String {
    endpoints
        .iter()
        .map(|endpoint| {
            if endpoint.exposed {
                format!(
                    "{}: {} (EXPOSED on {}; run nabsctl up without --expose-keycloak-admin to restrict it to loopback)",
                    endpoint.name, endpoint.url, endpoint.listen
                )
            } else {
                format!(
                    "{}: {} (loopback only; from another machine use an SSH tunnel to port {})",
                    endpoint.name,
                    endpoint.url,
                    stack::KEYCLOAK_ADMIN_PORT
                )
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn text(value: &serde_json::Value) -> &str {
    value.as_str().unwrap_or("-")
}

fn roles_of(value: &serde_json::Value) -> String {
    let roles: Vec<&str> = value
        .as_array()
        .map(|roles| roles.iter().filter_map(|role| role.as_str()).collect())
        .unwrap_or_default();
    if roles.is_empty() {
        "no roles".to_owned()
    } else {
        roles.join(", ")
    }
}

fn added_user(answer: &serde_json::Value) -> String {
    let user = &answer["user"];
    format!(
        "Added {} ({} {}) with {}.\nLink to set the password (shown only now; works once, for seven days): {}\nTakes effect within {} seconds.",
        text(&user["username"]),
        text(&user["first_name"]),
        text(&user["last_name"]),
        roles_of(&user["roles"]),
        text(&answer["invitation"]["link"]),
        answer["takes_effect_within_seconds"],
    )
}

fn user_table(answer: &serde_json::Value) -> String {
    let users = answer["users"].as_array().cloned().unwrap_or_default();
    if users.is_empty() {
        return "No users".to_owned();
    }
    users
        .iter()
        .map(|user| {
            format!(
                "{}  {} {}  [{}]  {}  last sign-in: {}",
                text(&user["username"]),
                text(&user["first_name"]),
                text(&user["last_name"]),
                roles_of(&user["roles"]),
                if user["enabled"].as_bool() == Some(true) {
                    "enabled"
                } else {
                    "disabled"
                },
                text(&user["last_sign_in"]),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn role_table(answer: &serde_json::Value) -> String {
    let roles = answer["roles"].as_array().cloned().unwrap_or_default();
    roles
        .iter()
        .map(|role| {
            let kind = match (role["predefined"].as_bool(), role["modified"].as_bool()) {
                (Some(true), Some(true)) => "predefined, changed",
                (Some(true), _) => "predefined",
                _ => "own",
            };
            let count = |key: &str| role[key].as_array().map_or(0, Vec::len);
            let new = match count("new_permissions") {
                0 => String::new(),
                n => format!(", {n} new in this release"),
            };
            format!(
                "{}  {} ({kind})  {} permissions{new}",
                text(&role["id"]),
                text(&role["name"]),
                count("permissions"),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn release_text(release: Option<&str>, development_build: bool) -> &str {
    match release {
        Some(name) => name,
        None if development_build => "none (development build)",
        None => "unknown (the platform checkout is not at a named release)",
    }
}

/// The line `update` prints when it renamed the model routes, or nothing.
fn assistant_off(switched_off: bool) -> &'static str {
    if switched_off {
        "The test model was removed: no AI provider is configured (NABS_MODEL_GATEWAY_CONFIG), so the \
         assistant is off and says so. Everything else works; see docs/operations.md to configure one.\n"
    } else {
        ""
    }
}

/// One line per certificate to renew soon, or nothing.
fn expiring_certificates(certificates: &[stack::ExpiringCertificate]) -> String {
    certificates
        .iter()
        .map(|certificate| {
            format!(
                "WARNING: the {} certificate {} on {}; {}\n",
                certificate.name,
                if certificate.expired {
                    "expired"
                } else {
                    "expires"
                },
                certificate.expires_on,
                if certificate.own {
                    "replace it (see docs/operations.md)"
                } else {
                    "run nabsctl renew-certificates"
                },
            )
        })
        .collect()
}

fn renamed_routes(files: &[std::path::PathBuf]) -> String {
    if files.is_empty() {
        return String::new();
    }
    format!(
        "Model routes renamed (erp-assistant, erp-reasoning, erp-fast are now assistant, reasoning, fast) in: {}\n",
        list(files.iter().map(|file| file.display()))
    )
}

fn list<T: std::fmt::Display>(items: impl Iterator<Item = T>) -> String {
    let items: Vec<String> = items.map(|item| item.to_string()).collect();
    if items.is_empty() {
        "none".to_owned()
    } else {
        items.join(", ")
    }
}

fn write_result(
    output: Output,
    json: &impl Serialize,
    text: std::fmt::Arguments<'_>,
) -> Result<(), CliError> {
    use std::io::Write;
    let mut stdout = io::stdout().lock();
    match output {
        Output::Text => writeln!(stdout, "{text}").map_err(|_| CliError::Output),
        Output::Json => {
            serde_json::to_writer(&mut stdout, json).map_err(|_| CliError::Output)?;
            writeln!(stdout).map_err(|_| CliError::Output)
        }
    }
}
