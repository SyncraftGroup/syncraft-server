mod account;
mod authlib;
mod config;
mod daemon;
mod error;
mod filter;
mod git;
mod init;
mod java;
mod log;
mod message;
mod mod_sync;
mod paths;
mod server;
mod theme;
mod yggdrasil;

use clap::{Parser, Subcommand};

use crate::account::AccountAction;
use crate::authlib::AuthlibAction;
use crate::daemon::DaemonAction;
use crate::error::Error;
use crate::git::GitAction;
use crate::paths::{GlobalPaths, SyncraftPaths};

#[derive(Parser)]
#[command(
    name = "syncraft",
    version,
    about = "Syncraft Minecraft Synchronization Server"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Initialize a workspace
    Init {
        /// Delete the old workspace if one exists
        #[arg(long)]
        force: bool,
    },
    /// Manage the syncraft daemon (independent of any single server)
    Daemon {
        #[command(subcommand)]
        action: DaemonCommand,
    },
    /// Register / list Minecraft server roots managed by the daemon
    Server {
        #[command(subcommand)]
        action: ServerCommand,
    },
    /// Git commands
    Git {
        #[command(subcommand)]
        action: Option<GitCommand>,
    },
    /// Publish a new version
    Publish,
    /// Show current status
    Status,
    /// List all detected Java installations
    ListJava,
    /// Manage user accounts
    Account {
        #[command(subcommand)]
        action: AccountCommand,
    },
    /// Install authlib-injector and patch startup scripts
    Authlib {
        #[command(subcommand)]
        action: AuthlibCommand,
    },
}

#[derive(Subcommand, Clone, Debug, PartialEq, Eq)]
enum DaemonCommand {
    /// Start the daemon in the background (systemd or fallback double-fork)
    Start,
    /// Stop the running daemon
    Stop,
    /// Restart the daemon after installing a new binary
    Restart,
    /// Show daemon and registered server status
    Status,
    /// Run the daemon in the foreground (systemd ExecStart / debugging)
    Foreground,
    /// Install as a platform service (systemd user unit on Linux)
    Install,
    /// Remove the platform service
    Uninstall,
    /// Tail daemon logs (like `docker logs -f`)
    Logs,
    /// Regenerate one server's manifest from the current on-disk state
    #[command(alias = "regenerate", alias = "manifest")]
    Rebuild {
        /// Server id
        id: String,
    },
}

impl From<DaemonCommand> for DaemonAction {
    fn from(cmd: DaemonCommand) -> Self {
        match cmd {
            DaemonCommand::Start => DaemonAction::Start,
            DaemonCommand::Stop => DaemonAction::Stop,
            DaemonCommand::Restart => DaemonAction::Restart,
            DaemonCommand::Status => DaemonAction::Status,
            DaemonCommand::Foreground => DaemonAction::Foreground,
            DaemonCommand::Install => DaemonAction::Install,
            DaemonCommand::Uninstall => DaemonAction::Uninstall,
            DaemonCommand::Logs => DaemonAction::Logs,
            DaemonCommand::Rebuild { id } => DaemonAction::Rebuild { id },
        }
    }
}

#[derive(Subcommand, Clone, Debug, PartialEq, Eq)]
enum ServerCommand {
    /// Register a Minecraft server directory (must be initialized first).
    /// The management id comes from `[info].id` in syncraft.toml.
    Add {
        /// Server directory (defaults to the current directory)
        #[arg(default_value = ".")]
        path: std::path::PathBuf,
    },
    /// Unregister a server by id
    Remove { id: String },
    /// List registered servers
    List,
    /// Start a registered Minecraft server through the daemon
    Run {
        /// Server id. Omit to use the current directory or the only server.
        id: Option<String>,
        /// Return after starting instead of attaching to the console
        #[arg(long)]
        detach: bool,
        /// Attach stdin/stdout to the current terminal
        #[arg(long, alias = "fg", alias = "forground")]
        foreground: bool,
        /// Run the launch command directly, without the daemon
        #[arg(long)]
        raw: bool,
        #[arg(long)]
        no_authlib: bool,
    },
    /// Stop a managed Minecraft server
    Stop {
        /// Server id. Omit to use the current directory or the only server.
        id: Option<String>,
        #[arg(long)]
        force: bool,
    },
    /// Restart a managed Minecraft server
    Restart {
        /// Server id. Omit to use the current directory or the only server.
        id: Option<String>,
        #[arg(long)]
        no_authlib: bool,
    },
    /// Show daemon and/or process status
    Status {
        /// Server id. Omit to show every server.
        id: Option<String>,
    },
    /// Attach to a managed server console
    Console {
        /// Server id. Omit to use the current directory or the only server.
        id: Option<String>,
    },
    /// Send one console command
    Exec {
        /// Server id.
        id: String,
        #[arg(long)]
        wait_for: Option<String>,
        #[arg(long, default_value_t = 30)]
        timeout: u64,
        #[arg(required = true, num_args = 1..)]
        command: Vec<String>,
    },
    /// Print recent captured Minecraft output
    Logs {
        /// Server id. Omit to use the current directory or the only server.
        id: Option<String>,
        #[arg(long, default_value_t = 50)]
        lines: usize,
        /// Keep following; stdin is not forwarded
        #[arg(long)]
        follow: bool,
    },
    /// Run a .mcfunction or .py script
    Script {
        /// Server id. Omit to use the current directory or the only server.
        id: Option<String>,
        name: Option<String>,
        #[arg(long)]
        list: bool,
    },
    /// Print or enter a server directory
    Goto {
        /// Server id. Omit to use the current directory or the only server.
        id: Option<String>,
        /// Print the path instead of opening a shell
        #[arg(long)]
        print: bool,
    },
}

#[derive(Subcommand, Clone, Copy, Debug, PartialEq, Eq)]
enum GitCommand {
    /// Initialize a repository.
    Init,
    /// Get current tracking status.
    Status,
    /// Publish a new update.
    Publish,
}

impl From<GitCommand> for GitAction {
    fn from(cmd: GitCommand) -> Self {
        match cmd {
            GitCommand::Init => GitAction::Init,
            GitCommand::Status => GitAction::Status,
            GitCommand::Publish => GitAction::Publish,
        }
    }
}

#[derive(Subcommand, Clone, Debug, PartialEq, Eq)]
enum AccountCommand {
    /// List all verified accounts
    List,
    /// Add a verified account
    Add {
        /// Email address
        email: String,
        /// Character name
        character_name: String,
        /// Password
        password: String,
    },
    /// Remove an account
    Remove {
        /// Character name
        character_name: String,
    },
}

impl From<AccountCommand> for AccountAction {
    fn from(cmd: AccountCommand) -> Self {
        match cmd {
            AccountCommand::List => AccountAction::List,
            AccountCommand::Add {
                email,
                character_name,
                password,
            } => AccountAction::Add {
                email,
                character_name,
                password,
            },
            AccountCommand::Remove { character_name } => AccountAction::Remove { character_name },
        }
    }
}

#[derive(Subcommand, Clone, Copy, Debug, PartialEq, Eq)]
enum AuthlibCommand {
    /// Install authlib-injector and patch startup scripts
    Inject,
    /// Remove authlib-injector and restore original scripts
    Restore,
}

impl From<AuthlibCommand> for AuthlibAction {
    fn from(cmd: AuthlibCommand) -> Self {
        match cmd {
            AuthlibCommand::Inject => AuthlibAction::Inject,
            AuthlibCommand::Restore => AuthlibAction::Restore,
        }
    }
}

fn main() -> Result<(), Error> {
    log::init();
    console_info::configure_inquire();

    let cli = Cli::parse();
    let cwd = std::env::current_dir()?;
    log_debug!("Working directory: {}", cwd.display());
    let paths = SyncraftPaths::new(cwd);
    let global = GlobalPaths::discover();

    match cli.command {
        Command::Init { force } => {
            init::run(paths, force)?;
        }
        Command::Daemon { action } => {
            let action: DaemonAction = action.into();
            daemon::handle_command(&global, &action)?;
        }
        Command::Server { action } => {
            let action = match action {
                ServerCommand::Add { path } => server::ServerAction::Add { path },
                ServerCommand::Remove { id } => server::ServerAction::Remove { key: id },
                ServerCommand::List => server::ServerAction::List,
                ServerCommand::Run {
                    id,
                    detach,
                    foreground,
                    raw,
                    no_authlib,
                } => {
                    let _ = detach;
                    server::ServerAction::Run {
                        server: id,
                        foreground,
                        raw,
                        no_authlib,
                    }
                }
                ServerCommand::Stop { id, force } => {
                    server::ServerAction::Stop { server: id, force }
                }
                ServerCommand::Restart { id, no_authlib } => server::ServerAction::Restart {
                    server: id,
                    no_authlib,
                },
                ServerCommand::Status { id } => server::ServerAction::Status { server: id },
                ServerCommand::Console { id } => server::ServerAction::Console { server: id },
                ServerCommand::Exec {
                    id,
                    wait_for,
                    timeout,
                    command,
                } => server::ServerAction::Exec {
                    server: Some(id),
                    wait_for,
                    timeout,
                    command: command.join(" "),
                },
                ServerCommand::Logs { id, lines, follow } => server::ServerAction::Logs {
                    server: id,
                    lines,
                    follow,
                },
                ServerCommand::Script { id, name, list } => server::ServerAction::Script {
                    server: id,
                    name,
                    list,
                },
                ServerCommand::Goto { id, print } => {
                    server::ServerAction::Goto { server: id, print }
                }
            };
            server::run(&global, action)?;
        }
        Command::Git { action } => {
            let action: Option<GitAction> = action.map(Into::into);
            git::run(paths, action)?;
        }
        Command::Publish => {
            git::run(paths, Some(GitAction::Publish))?;
        }
        Command::Status => {
            daemon::handle_command(&global, &DaemonAction::Status)?;
        }
        Command::ListJava => {
            java::run()?;
        }
        Command::Account { action } => {
            let action: AccountAction = action.into();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| Error::Daemon(format!("Failed to create runtime: {}", e)))?;
            rt.block_on(account::run(paths, action))?;
        }
        Command::Authlib { action } => {
            let action: AuthlibAction = action.into();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| Error::Daemon(format!("Failed to create runtime: {}", e)))?;
            rt.block_on(authlib::run(paths, action))?;
        }
    }

    Ok(())
}
