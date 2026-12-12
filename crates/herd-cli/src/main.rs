use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Args, Parser, Subcommand, ValueEnum};
use herd_cli::inbox::{self, Verdict};
use herd_cli::paths::HerdPaths;
use herd_cli::profile;
use herd_cli::review;
use herd_cli::task;
use herd_core::config::ProfileKind;
use herd_core::ids::{ProfileId, RunId, TaskId};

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
    /// Draft a plan for a goal with the planner agent
    Plan(PlanArgs),
    /// Show tasks and runs
    Status,
    /// Interactive view of tasks, runs and the approval inbox
    Tui,
    /// Start every queued task that may run now
    Dispatch,
    /// Print a task's agent transcripts
    Logs {
        task: String,
        /// Only this agent's run
        #[arg(long)]
        agent: Option<String>,
        /// Keep following until the runs end
        #[arg(short = 'f', long)]
        follow: bool,
    },
    /// Stop a task's running agents (worktrees and branches are kept)
    Abort {
        task: String,
        /// Only this agent's run
        #[arg(long)]
        agent: Option<String>,
    },
    /// Remove worktrees of aborted runs and of runs not picked (branches are kept)
    ///
    /// Covers aborted runs, and the other runs of a task that is picked or
    /// merged. Uncommitted changes in those worktrees are discarded: the diff
    /// remains in .herd/runs/<run>/diff.patch and the branch keeps only commits.
    Clean,
    /// Compare a task's runs: state, verify results, diff size and time
    Compare { task: String },
    /// Print a run's diff.patch byte for byte
    Diff {
        task: String,
        /// Which run (needed when the task has several)
        #[arg(long)]
        agent: Option<String>,
    },
    /// Choose the run to merge
    Pick {
        task: String,
        agent: String,
        /// Pick even though verify failed
        #[arg(long)]
        force: bool,
    },
    /// Rebase the picked run onto main, verify, confirm, fast-forward main
    Merge {
        task: String,
        /// Do not ask before moving main
        #[arg(long)]
        yes: bool,
    },
    /// Start a task again on another profile, continuing an earlier run's work
    ///
    /// The new run's prompt is the task's plus the earlier run's diff and the
    /// end of its transcript. It starts now or is refused; it never queues.
    Reassign {
        task: String,
        /// Profile to run on (must not have a run in the task yet)
        #[arg(long)]
        to: String,
        /// Run to continue (default: the last finished run that did not pass)
        #[arg(long)]
        from: Option<String>,
    },
    /// Restart a run whose supervisor was lost, continuing its CLI session
    ///
    /// Same worktree and session; the run goes back to starting under the
    /// queue's rules or is refused. herd never resumes on its own.
    Resume {
        task: String,
        /// Profile of the run to resume (default: the task's only lost run)
        #[arg(long)]
        agent: Option<String>,
    },
    /// List pending approval requests
    Approvals,
    /// Show one request in full (kind, run, state, summary, detail)
    Show { id: i64 },
    /// Approve a pending command, file change or permission request
    Approve { id: i64 },
    /// Deny a pending request
    Deny { id: i64, reason: Option<String> },
    /// Answer a pending question
    Answer {
        id: i64,
        text: String,
        /// Also tell the other running claude agents of the same plan
        #[arg(long)]
        all: bool,
    },
    /// Print pending requests as they arrive (prompts to decide on a terminal)
    Watch {
        /// Only print; never read stdin
        #[arg(long)]
        no_prompt: bool,
    },
    #[command(name = "__supervise", hide = true)]
    Supervise { run_id: String },
    /// stdio MCP server exposing `ask_user` to one run (token in HERD_MCP_TOKEN)
    #[command(name = "__mcp", hide = true)]
    Mcp {
        #[arg(long)]
        run: String,
        #[arg(long)]
        repo: PathBuf,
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
        /// Skip the approval probe (static checks only)
        #[arg(long)]
        no_probe: bool,
    },
}

#[derive(Subcommand)]
enum TaskCmd {
    /// Create a task; it starts one run per agent now, or queues
    Add {
        title: String,
        /// Comma-separated profile ids
        #[arg(long, required = true, value_delimiter = ',')]
        agents: Vec<String>,
        /// Prompt for the agents (defaults to the title)
        #[arg(long)]
        prompt: Option<String>,
        /// Path the task may touch (repeatable); overlapping tasks queue
        #[arg(long)]
        scope: Vec<String>,
        /// Start even if the scope overlaps a running task
        #[arg(long)]
        allow_overlap: bool,
    },
    /// Cancel a queued task (pending or blocked, no runs yet)
    Cancel { task: String },
    /// Change a queued task (pending or blocked, no runs yet)
    Edit {
        task: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        prompt: Option<String>,
        /// Replace the scope (repeatable)
        #[arg(long, conflicts_with = "clear_scope")]
        scope: Vec<String>,
        /// Empty the scope (= the whole repo)
        #[arg(long)]
        clear_scope: bool,
        /// Replace the agents (comma-separated profile ids)
        #[arg(long, value_delimiter = ',')]
        agents: Option<Vec<String>>,
        /// Whether the task may start despite a scope overlap
        #[arg(long, value_name = "true|false")]
        allow_overlap: Option<bool>,
    },
}

/// `herd plan "<goal>" [--agent <p>]`; subcommands on plans will sit next
/// to the positional goal (a goal equal to a subcommand name is taken as one).
#[derive(Args)]
#[command(args_conflicts_with_subcommands = true, arg_required_else_help = true)]
struct PlanArgs {
    /// What the plan should achieve
    goal: Option<String>,
    /// Planner profile (default: routing.planner in herd.toml)
    #[arg(long)]
    agent: Option<String>,
    #[command(subcommand)]
    cmd: Option<PlanCmd>,
}

#[derive(Subcommand)]
enum PlanCmd {
    /// Show a plan and whether its file is valid
    Show { plan: String },
    /// Edit a draft plan's file in $VISUAL / $EDITOR, then validate it
    Edit { plan: String },
    /// Approve a draft plan: create its tasks and start the ready ones
    Approve {
        plan: String,
        /// Also allow verify commands that are not in herd.toml
        #[arg(long)]
        yes: bool,
    },
    /// Edit an approved plan: add tasks, change or cancel queued ones
    Amend {
        plan: String,
        /// Also allow verify commands that are not in herd.toml
        #[arg(long)]
        yes: bool,
    },
    /// Reject a draft plan
    Reject { plan: String },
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

fn block_on<T>(f: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(f)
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
            let notes = profile::add_profile(
                &paths()?,
                &id,
                kind.into(),
                endpoint.as_deref(),
                model.as_deref(),
            )?;
            println!("added profile {id}");
            for n in notes {
                println!("{n}");
            }
            Ok(0)
        }
        Cmd::Profile(ProfileCmd::List) => {
            print!("{}", block_on(profile::list_profiles(&paths()?))?);
            Ok(0)
        }
        Cmd::Profile(ProfileCmd::Login { id }) => {
            let id = ProfileId::parse(&id)?;
            let paths = paths()?;
            let code = profile::run_login(&paths, &id)?;
            if code == 0 {
                block_on(profile::clear_needs_login(&paths, &id))?;
            }
            Ok(code)
        }
        Cmd::Profile(ProfileCmd::Check { id, no_probe }) => {
            let id = id.as_deref().map(ProfileId::parse).transpose()?;
            let (table, all_ok) = block_on(herd_cli::check::check_command(
                &paths()?,
                id.as_ref(),
                !no_probe,
            ))?;
            print!("{table}");
            Ok(i32::from(!all_ok))
        }
        Cmd::Task(TaskCmd::Add {
            title,
            agents,
            prompt,
            scope,
            allow_overlap,
        }) => {
            let paths = paths()?;
            let args = task::AddArgs {
                title,
                agents,
                prompt,
                scope,
                allow_overlap,
            };
            let (out, code) = block_on(task::add_task(&paths, args))?;
            print!("{out}");
            Ok(code)
        }
        Cmd::Task(TaskCmd::Cancel { task }) => {
            let paths = paths()?;
            print!("{}", block_on(task::cancel_task(&paths, &task))?);
            Ok(0)
        }
        Cmd::Task(TaskCmd::Edit {
            task,
            title,
            prompt,
            scope,
            clear_scope,
            agents,
            allow_overlap,
        }) => {
            let paths = paths()?;
            let args = task::EditArgs {
                title,
                prompt,
                scope,
                clear_scope,
                agents,
                allow_overlap,
            };
            let (out, code) = block_on(task::edit_task(&paths, &task, args))?;
            print!("{out}");
            Ok(code)
        }
        Cmd::Plan(PlanArgs { cmd: Some(cmd), .. }) => {
            let paths = paths()?;
            match cmd {
                PlanCmd::Show { plan } => {
                    print!("{}", block_on(herd_cli::plan::plan_show(&paths, &plan))?);
                    Ok(0)
                }
                PlanCmd::Edit { plan } => {
                    let (out, code) = block_on(herd_cli::plan::plan_edit(&paths, &plan))?;
                    print!("{out}");
                    Ok(code)
                }
                PlanCmd::Approve { plan, yes } => {
                    print!(
                        "{}",
                        block_on(herd_cli::plan::plan_approve(&paths, &plan, yes))?
                    );
                    Ok(0)
                }
                PlanCmd::Amend { plan, yes } => {
                    let (out, code) = block_on(herd_cli::plan::plan_amend(&paths, &plan, yes))?;
                    print!("{out}");
                    Ok(code)
                }
                PlanCmd::Reject { plan } => {
                    print!("{}", block_on(herd_cli::plan::plan_reject(&paths, &plan))?);
                    Ok(0)
                }
            }
        }
        Cmd::Plan(PlanArgs { goal, agent, .. }) => {
            let Some(goal) = goal else {
                anyhow::bail!("herd plan needs a goal: herd plan \"<goal>\" [--agent <profile>]");
            };
            print!(
                "{}",
                block_on(herd_cli::plan::plan_command(
                    &paths()?,
                    &goal,
                    agent.as_deref()
                ))?
            );
            Ok(0)
        }
        Cmd::Status => {
            print!("{}", block_on(task::status(&paths()?))?);
            Ok(0)
        }
        Cmd::Tui => {
            block_on(herd_cli::tui::run(&paths()?))?;
            Ok(0)
        }
        Cmd::Dispatch => {
            print!(
                "{}",
                block_on(herd_cli::dispatch::dispatch_command(&paths()?))?
            );
            Ok(0)
        }
        Cmd::Logs {
            task,
            agent,
            follow,
        } => {
            block_on(task::logs(&paths()?, &task, agent.as_deref(), follow))?;
            Ok(0)
        }
        Cmd::Abort { task, agent } => {
            let task = TaskId::parse(&task)?;
            let agent = agent.as_deref().map(ProfileId::parse).transpose()?;
            let ids = block_on(task::abort_task(&paths()?, &task, agent.as_ref()))?;
            for id in ids {
                println!("aborted {id}");
            }
            Ok(0)
        }
        Cmd::Clean => {
            let n = block_on(task::clean_worktrees(&paths()?))?;
            println!("removed {n} worktree(s)");
            Ok(0)
        }
        Cmd::Compare { task } => {
            print!("{}", block_on(review::compare(&paths()?, &task))?);
            Ok(0)
        }
        Cmd::Diff { task, agent } => {
            use std::io::Write as _;
            let bytes = block_on(review::diff(&paths()?, &task, agent.as_deref()))?;
            let mut out = std::io::stdout().lock();
            match out.write_all(&bytes).and_then(|()| out.flush()) {
                Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e.into()),
                _ => Ok(0),
            }
        }
        Cmd::Pick { task, agent, force } => {
            print!(
                "{}",
                block_on(review::pick(&paths()?, &task, &agent, force))?
            );
            Ok(0)
        }
        Cmd::Merge { task, yes } => {
            let confirm = herd_cli::merge::Confirm::from_env(yes);
            print!(
                "{}",
                block_on(herd_cli::merge::merge(&paths()?, &task, confirm))?
            );
            Ok(0)
        }
        Cmd::Reassign { task, to, from } => {
            print!(
                "{}",
                block_on(herd_cli::reassign::reassign(
                    &paths()?,
                    &task,
                    &to,
                    from.as_deref()
                ))?
            );
            Ok(0)
        }
        Cmd::Resume { task, agent } => {
            print!(
                "{}",
                block_on(herd_cli::resume::resume(&paths()?, &task, agent.as_deref()))?
            );
            Ok(0)
        }
        Cmd::Approvals => {
            print!("{}", block_on(inbox::approvals(&paths()?))?);
            Ok(0)
        }
        Cmd::Show { id } => {
            print!("{}", block_on(inbox::show(&paths()?, id))?);
            Ok(0)
        }
        Cmd::Approve { id } => {
            block_on(inbox::decide_command(&paths()?, id, Verdict::Approve))?;
            println!("approved #{id}");
            Ok(0)
        }
        Cmd::Deny { id, reason } => {
            block_on(inbox::decide_command(&paths()?, id, Verdict::Deny(reason)))?;
            println!("denied #{id}");
            Ok(0)
        }
        Cmd::Answer { id, text, all } => {
            if all {
                let report = block_on(inbox::answer_all_command(&paths()?, id, &text))?;
                println!("answered #{id}; {}", report.summary());
            } else {
                block_on(inbox::decide_command(&paths()?, id, Verdict::Answer(text)))?;
                println!("answered #{id}");
            }
            Ok(0)
        }
        Cmd::Watch { no_prompt } => {
            block_on(inbox::watch(&paths()?, no_prompt))?;
            Ok(0)
        }
        Cmd::Supervise { run_id } => {
            let run = RunId::parse(&run_id)?;
            let paths = paths()?;
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(herd_cli::supervisor::supervise(&paths, &run))?;
            Ok(0)
        }
        Cmd::Mcp { run, repo } => {
            let run = RunId::parse(&run)?;
            let token = std::env::var("HERD_MCP_TOKEN").ok();
            block_on(herd_cli::mcp::serve(
                &repo,
                &run,
                token,
                tokio::io::stdin(),
                tokio::io::stdout(),
            ))?;
            Ok(0)
        }
    }
}

/// Best effort: apply `[git] timeout` from herd.toml before any command runs.
fn apply_git_timeout() {
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    let Ok(paths) = HerdPaths::discover(&cwd) else {
        return;
    };
    if paths.config.exists()
        && let Ok(cfg) = herd_core::config::HerdConfig::load(&paths.config)
    {
        herd_git::set_command_timeout(cfg.git.timeout);
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    apply_git_timeout();
    match run(cli) {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(e) => {
            eprintln!("herd: {}", herd_core::text::sanitise(&format!("{e:#}")));
            ExitCode::from(1)
        }
    }
}
