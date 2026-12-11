use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use herd_cli::paths::HerdPaths;
use herd_cli::profile;
use herd_core::config::ProfileKind;
use herd_core::ids::{ProfileId, RunId};

#[derive(Parser)]
#[command(
    name = "herd",
    version,
    about = "Coordinate AI coding agents on one repo"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Manage agent profiles
    #[command(subcommand)]
    Profile(ProfileCmd),
    /// Manage tasks
    #[command(subcommand)]
    Task(TaskCmd),
    Status,
    Logs {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    Abort {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    Clean {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    #[command(name = "__supervise", hide = true)]
    Supervise {
        run_id: String,
    },
}

#[derive(Subcommand)]
enum ProfileCmd {
    Add {
        id: String,
        #[arg(long)]
        kind: Kind,
        #[arg(long)]
        endpoint: Option<String>,
        #[arg(long)]
        model: Option<String>,
    },
    List,
    Login {
        id: String,
    },
    Check {
        id: Option<String>,
    },
}

#[derive(Subcommand)]
enum TaskCmd {
    Add {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Kind {
    Claude,
    Codex,
    Antigravity,
    Local,
    Exec,
}

impl From<Kind> for ProfileKind {
    fn from(k: Kind) -> Self {
        match k {
            Kind::Claude => Self::Claude,
            Kind::Codex => Self::Codex,
            Kind::Antigravity => Self::Antigravity,
            Kind::Local => Self::Local,
            Kind::Exec => Self::Exec,
        }
    }
}

fn not_implemented(what: &str) -> Result<i32> {
    eprintln!("herd: {what}: not implemented yet");
    Ok(2)
}

fn run(cli: Cli) -> Result<i32> {
    let paths = || HerdPaths::discover(&std::env::current_dir()?);
    match cli.cmd {
        Cmd::Profile(ProfileCmd::Add {
            id,
            kind,
            endpoint,
            model,
        }) => {
            let id = ProfileId::parse(&id)?;
            profile::add_profile(
                &paths()?,
                &id,
                kind.into(),
                endpoint.as_deref(),
                model.as_deref(),
            )?;
            println!("added profile {id}");
            Ok(0)
        }
        Cmd::Profile(ProfileCmd::List) => {
            print!("{}", profile::list_profiles(&paths()?)?);
            Ok(0)
        }
        Cmd::Profile(ProfileCmd::Login { id }) => {
            let id = ProfileId::parse(&id)?;
            profile::run_login(&paths()?, &id)
        }
        Cmd::Profile(ProfileCmd::Check { id }) => {
            let id = id.as_deref().map(ProfileId::parse).transpose()?;
            let (table, all_ok) = herd_cli::check::check_command(&paths()?, id.as_ref())?;
            print!("{table}");
            Ok(i32::from(!all_ok))
        }
        Cmd::Task(TaskCmd::Add { .. }) => not_implemented("task add"),
        Cmd::Status => not_implemented("status"),
        Cmd::Logs { .. } => not_implemented("logs"),
        Cmd::Abort { .. } => not_implemented("abort"),
        Cmd::Clean { .. } => not_implemented("clean"),
        Cmd::Supervise { run_id } => {
            let run = RunId::parse(&run_id)?;
            let paths = paths()?;
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(herd_cli::supervisor::supervise(&paths, &run))?;
            Ok(0)
        }
    }
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(e) => {
            eprintln!("herd: {e:#}");
            ExitCode::from(1)
        }
    }
}
