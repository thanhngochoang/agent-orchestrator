//! SQLite-backed store for tasks, runs, approval requests and profile status.
//!
//! Many processes (CLI invocations, supervisors) share one database file, so
//! the pool runs in WAL mode with a 10 s busy timeout, and every
//! read-then-write sequence runs inside a `BEGIN IMMEDIATE` transaction so that
//! lock upgrades never fail with `SQLITE_BUSY` without consulting the timeout.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use herd_core::ids::{PlanId, ProfileId, RunId, TaskId};
use herd_core::request::{Ask, ProfileStatus, RequestKind, RequestState};
use herd_core::state::{FailureKind, PlanState, RunState, TaskKind, TaskState};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow};
use sqlx::{Row, SqliteConnection, SqlitePool};

pub type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("invalid run state transition {from:?} -> {to:?}")]
    InvalidTransition { from: RunState, to: RunState },
    #[error("invalid request decision: {0}")]
    InvalidDecision(String),
    #[error("not found: {0}")]
    NotFound(String),
    /// A guarded task update did not apply: the task is in another state.
    #[error("task {task} is {state}")]
    TaskState { task: String, state: String },
    /// A guarded run update did not apply: the run is in another state
    /// (lowercase name as `herd status` prints it).
    #[error("run {run} is {state}")]
    RunState { run: String, state: String },
    /// A plan operation needs another state; carries the plan's current one.
    #[error("plan is {}", .0.as_str())]
    InvalidPlanState(PlanState),
    /// The tasks given to `approve_plan` are inconsistent (duplicate local id,
    /// or a `depends_on` that does not name an earlier entry of the slice).
    #[error("invalid plan: {0}")]
    InvalidPlan(String),
    /// A task to create is inconsistent (e.g. a profile listed twice).
    #[error("invalid task: {0}")]
    InvalidTask(String),
    /// The caller's check inside the transaction refused the change.
    #[error("{0}")]
    Refused(String),
    #[error("database error: {0}")]
    Db(#[from] sqlx::Error),
    #[error("migration error: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("corrupt stored value: {0}")]
    Corrupt(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRecord {
    pub id: RunId,
    pub task: TaskId,
    pub profile: ProfileId,
    pub state: RunState,
    pub worktree: Option<PathBuf>,
    pub branch: Option<String>,
    pub base_commit: Option<String>,
    pub supervisor_pid: Option<i32>,
    pub agent_pgid: Option<i32>,
    /// Boot identity recorded with `supervisor_pid` / `agent_pgid`; those are
    /// meaningless (possibly reused) once the machine has rebooted.
    pub boot_id: Option<String>,
    pub heartbeat_ms: Option<i64>,
    pub abort_requested: bool,
    pub exit_code: Option<i32>,
    pub started_ms: i64,
    pub ended_ms: Option<i64>,
    /// The run's own prompt (set by reassign); `None` = the task's prompt.
    /// (`mcp_token` is deliberately not loaded: code that prints runs must
    /// never be able to reach it.)
    pub prompt: Option<String>,
    /// CLI session/thread id, `None` until the CLI reports one.
    pub session_id: Option<String>,
    /// Times `herd resume` restarted this run.
    pub resumes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRecord {
    pub id: TaskId,
    pub title: String,
    pub prompt: String,
    pub scope: Vec<String>,
    pub state: TaskState,
    pub created_ms: i64,
    /// The run whose result the user picked for merging.
    pub picked_run: Option<RunId>,
    /// The picked run could not be merged cleanly.
    pub conflict: bool,
    pub kind: TaskKind,
    pub plan: Option<PlanId>,
    /// Id of the task inside its plan file.
    pub plan_task: Option<String>,
    pub agents: Vec<ProfileId>,
    pub depends_on: Vec<TaskId>,
    /// Task-specific verify commands; `None` means use `herd.toml`.
    pub verify: Option<Vec<String>>,
    pub allow_overlap: bool,
    /// Pull request opened by `merge.strategy = "pr"`, until it is merged.
    pub pr_url: Option<String>,
}

/// Fields of a queued task `edit_queued_task` may change; `None` keeps the
/// stored value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskEdit {
    pub title: Option<String>,
    pub prompt: Option<String>,
    pub scope: Option<Vec<String>>,
    pub agents: Option<Vec<ProfileId>>,
    pub allow_overlap: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTask {
    pub title: String,
    pub prompt: String,
    pub scope: Vec<String>,
    pub agents: Vec<ProfileId>,
    pub verify: Option<Vec<String>>,
    pub allow_overlap: bool,
    pub kind: TaskKind,
}

/// A task of a plan being approved; `local_id` / `depends_on` are plan-file ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedTask {
    pub local_id: String,
    pub task: NewTask,
    pub depends_on: Vec<String>,
}

/// Changes to an approved plan: `add` (topologically ordered, inserted
/// first), `update` (queued tasks replaced by the given definition) and
/// `cancel` (queued tasks discarded).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlanAmendment {
    pub add: Vec<PlannedTask>,
    pub update: Vec<(TaskId, PlannedTask)>,
    pub cancel: Vec<TaskId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRecord {
    pub id: PlanId,
    pub goal: String,
    pub state: PlanState,
    pub planner_task: Option<TaskId>,
    pub created_ms: i64,
    pub decided_ms: Option<i64>,
}

/// Read-only view the scheduler decides on.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// Tasks in `Pending` or `Blocked`, by sequence.
    pub waiting: Vec<TaskRecord>,
    /// Unfinished runs with their task.
    pub active: Vec<(RunRecord, TaskRecord)>,
    pub merged: BTreeSet<TaskId>,
    /// Only profiles that have a recorded status row.
    pub statuses: BTreeMap<ProfileId, (ProfileStatus, String)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RequestRecord {
    pub id: i64,
    pub run: RunId,
    pub kind: RequestKind,
    pub summary: String,
    pub detail: serde_json::Value,
    pub state: RequestState,
    pub answer: Option<String>,
    pub created_ms: i64,
    pub decided_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct Store {
    pool: SqlitePool,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn corrupt<E: std::fmt::Display>(what: &str, e: E) -> StoreError {
    StoreError::Corrupt(format!("{what}: {e}"))
}

fn task_state_str(s: TaskState) -> &'static str {
    match s {
        TaskState::Pending => "pending",
        TaskState::Running => "running",
        TaskState::Ready => "ready",
        TaskState::Picked => "picked",
        TaskState::Merged => "merged",
        TaskState::Discarded => "discarded",
        TaskState::Blocked => "blocked",
    }
}

fn parse_task_state(s: &str) -> Result<TaskState> {
    Ok(match s {
        "pending" => TaskState::Pending,
        "running" => TaskState::Running,
        "ready" => TaskState::Ready,
        "picked" => TaskState::Picked,
        "merged" => TaskState::Merged,
        "discarded" => TaskState::Discarded,
        "blocked" => TaskState::Blocked,
        other => return Err(corrupt("task state", other)),
    })
}

/// (state, verify_passed, failure_kind, retry_after_secs)
type StateCols = (&'static str, Option<i64>, Option<&'static str>, Option<i64>);

fn encode_state(s: &RunState) -> StateCols {
    match s {
        RunState::Starting => ("starting", None, None, None),
        RunState::Running => ("running", None, None, None),
        RunState::Waiting => ("waiting", None, None, None),
        RunState::Verifying => ("verifying", None, None, None),
        RunState::Done { verify_passed } => ("done", verify_passed.map(i64::from), None, None),
        RunState::Aborted => ("aborted", None, None, None),
        RunState::Failed(k) => {
            let (name, retry) = match k {
                FailureKind::QuotaExhausted { retry_after_secs } => {
                    ("quota_exhausted", retry_after_secs.map(|n| n as i64))
                }
                FailureKind::AuthExpired => ("auth_expired", None),
                FailureKind::ContextOverflow => ("context_overflow", None),
                FailureKind::ToolError => ("tool_error", None),
                FailureKind::TaskFailed => ("task_failed", None),
                FailureKind::SupervisorLost => ("supervisor_lost", None),
                FailureKind::ProfileUnavailable => ("profile_unavailable", None),
                FailureKind::SandboxUnavailable => ("sandbox_unavailable", None),
                FailureKind::Unknown => ("unknown", None),
            };
            ("failed", None, Some(name), retry)
        }
    }
}

fn decode_state(
    state: &str,
    verify: Option<i64>,
    kind: Option<&str>,
    retry: Option<i64>,
) -> Result<RunState> {
    Ok(match state {
        "starting" => RunState::Starting,
        "running" => RunState::Running,
        "waiting" => RunState::Waiting,
        "verifying" => RunState::Verifying,
        "aborted" => RunState::Aborted,
        "done" => RunState::Done {
            verify_passed: verify.map(|v| v != 0),
        },
        "failed" => RunState::Failed(match kind {
            Some("quota_exhausted") => FailureKind::QuotaExhausted {
                retry_after_secs: retry.map(|n| n as u64),
            },
            Some("auth_expired") => FailureKind::AuthExpired,
            Some("context_overflow") => FailureKind::ContextOverflow,
            Some("tool_error") => FailureKind::ToolError,
            Some("task_failed") => FailureKind::TaskFailed,
            Some("supervisor_lost") => FailureKind::SupervisorLost,
            Some("profile_unavailable") => FailureKind::ProfileUnavailable,
            Some("sandbox_unavailable") => FailureKind::SandboxUnavailable,
            Some("unknown") => FailureKind::Unknown,
            other => return Err(corrupt("failure kind", format!("{other:?}"))),
        }),
        other => return Err(corrupt("run state", other)),
    })
}

fn task_id_from_seq(seq: i64) -> Result<TaskId> {
    u64::try_from(seq)
        .ok()
        .filter(|n| *n >= 1)
        .map(TaskId::from_seq)
        .ok_or_else(|| corrupt("task seq", seq))
}

fn run_from_row(row: &SqliteRow) -> Result<RunRecord> {
    let id: String = row.try_get("id")?;
    let profile: String = row.try_get("profile")?;
    let state: String = row.try_get("state")?;
    Ok(RunRecord {
        id: RunId::parse(&id).map_err(|e| corrupt("run id", e))?,
        task: task_id_from_seq(row.try_get("task_seq")?)?,
        profile: ProfileId::parse(&profile).map_err(|e| corrupt("profile id", e))?,
        state: decode_state(
            &state,
            row.try_get("verify_passed")?,
            row.try_get::<Option<String>, _>("failure_kind")?.as_deref(),
            row.try_get("retry_after_secs")?,
        )?,
        worktree: row
            .try_get::<Option<String>, _>("worktree")?
            .map(PathBuf::from),
        branch: row.try_get("branch")?,
        base_commit: row.try_get("base_commit")?,
        supervisor_pid: row.try_get("supervisor_pid")?,
        agent_pgid: row.try_get("agent_pgid")?,
        boot_id: row.try_get("boot_id")?,
        heartbeat_ms: row.try_get("heartbeat_ms")?,
        abort_requested: row.try_get::<i64, _>("abort_requested")? != 0,
        exit_code: row.try_get("exit_code")?,
        started_ms: row.try_get("started_ms")?,
        ended_ms: row.try_get("ended_ms")?,
        prompt: row.try_get("prompt")?,
        session_id: row.try_get("session_id")?,
        resumes: u32::try_from(row.try_get::<i64, _>("resumes")?)
            .map_err(|e| corrupt("resumes", e))?,
    })
}

/// Equality that takes the same time wherever the first difference is.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn plan_id_from_seq(seq: i64) -> Result<PlanId> {
    u64::try_from(seq)
        .ok()
        .filter(|n| *n >= 1)
        .map(PlanId::from_seq)
        .ok_or_else(|| corrupt("plan seq", seq))
}

fn plan_seq(id: &PlanId) -> Result<i64> {
    id.as_str()
        .strip_prefix("plan-")
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| corrupt("plan id", id))
}

fn plan_from_row(row: &SqliteRow) -> Result<PlanRecord> {
    let state: String = row.try_get("state")?;
    Ok(PlanRecord {
        id: plan_id_from_seq(row.try_get("seq")?)?,
        goal: row.try_get("goal")?,
        state: PlanState::parse(&state).ok_or_else(|| corrupt("plan state", &state))?,
        planner_task: row
            .try_get::<Option<i64>, _>("planner_task")?
            .map(task_id_from_seq)
            .transpose()?,
        created_ms: row.try_get("created_ms")?,
        decided_ms: row.try_get("decided_ms")?,
    })
}

fn parse_profile_status(status: &str, until: Option<i64>) -> Result<ProfileStatus> {
    Ok(match status {
        "ok" => ProfileStatus::Ok,
        "needs-login" => ProfileStatus::NeedsLogin,
        "unsafe-auto-approve" => ProfileStatus::UnsafeAutoApprove,
        "unavailable" => ProfileStatus::Unavailable,
        "cooldown" => ProfileStatus::Cooldown {
            until_ms: until.ok_or_else(|| corrupt("cooldown", "missing until_ms"))?,
        },
        other => return Err(corrupt("profile status", other)),
    })
}

fn task_from_row(row: &SqliteRow) -> Result<TaskRecord> {
    let scope: String = row.try_get("scope")?;
    let state: String = row.try_get("state")?;
    let kind: String = row.try_get("kind")?;
    let agents: String = row.try_get("agents")?;
    let depends_on: String = row.try_get("depends_on")?;
    let verify: Option<String> = row.try_get("verify")?;
    Ok(TaskRecord {
        kind: TaskKind::parse(&kind).ok_or_else(|| corrupt("task kind", &kind))?,
        plan: row
            .try_get::<Option<i64>, _>("plan_seq")?
            .map(plan_id_from_seq)
            .transpose()?,
        plan_task: row.try_get("plan_task")?,
        agents: serde_json::from_str(&agents).map_err(|e| corrupt("task agents", e))?,
        depends_on: serde_json::from_str(&depends_on).map_err(|e| corrupt("task depends_on", e))?,
        verify: verify
            .map(|v| serde_json::from_str(&v).map_err(|e| corrupt("task verify", e)))
            .transpose()?,
        allow_overlap: row.try_get::<i64, _>("allow_overlap")? != 0,
        id: task_id_from_seq(row.try_get("seq")?)?,
        title: row.try_get("title")?,
        prompt: row.try_get("prompt")?,
        scope: serde_json::from_str(&scope).map_err(|e| corrupt("task scope", e))?,
        state: parse_task_state(&state)?,
        created_ms: row.try_get("created_ms")?,
        picked_run: row
            .try_get::<Option<String>, _>("picked_run")?
            .map(|r| RunId::parse(&r).map_err(|e| corrupt("picked run id", e)))
            .transpose()?,
        conflict: row.try_get::<i64, _>("conflict")? != 0,
        pr_url: row.try_get("pr_url")?,
    })
}

fn request_from_row(row: &SqliteRow) -> Result<RequestRecord> {
    let run: String = row.try_get("run_id")?;
    let kind: String = row.try_get("kind")?;
    let state: String = row.try_get("state")?;
    let detail: String = row.try_get("detail")?;
    Ok(RequestRecord {
        id: row.try_get("id")?,
        run: RunId::parse(&run).map_err(|e| corrupt("run id", e))?,
        kind: RequestKind::parse(&kind).ok_or_else(|| corrupt("request kind", &kind))?,
        summary: row.try_get("summary")?,
        detail: serde_json::from_str(&detail).map_err(|e| corrupt("request detail", e))?,
        state: RequestState::parse(&state).ok_or_else(|| corrupt("request state", &state))?,
        answer: row.try_get("answer")?,
        created_ms: row.try_get("created_ms")?,
        decided_ms: row.try_get("decided_ms")?,
    })
}

fn task_seq(id: &TaskId) -> Result<i64> {
    id.as_str()
        .strip_prefix("task-")
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| corrupt("task id", id))
}

fn to_json<T: serde::Serialize + ?Sized>(what: &str, v: &T) -> Result<String> {
    serde_json::to_string(v).map_err(|e| corrupt(what, e))
}

/// Inserts a task; the id is allocated atomically with the insert.
async fn insert_task(
    conn: &mut SqliteConnection,
    t: &NewTask,
    plan: Option<&PlanId>,
    plan_task: Option<&str>,
    depends_on: &[TaskId],
    state: TaskState,
) -> Result<TaskId> {
    for (i, p) in t.agents.iter().enumerate() {
        if t.agents[..i].contains(p) {
            return Err(StoreError::InvalidTask(format!("profile {p} listed twice")));
        }
    }
    let seq: i64 = sqlx::query_scalar(
        "INSERT INTO tasks (seq, title, prompt, scope, state, created_ms, kind, plan_seq, \
         plan_task, agents, depends_on, verify, allow_overlap) \
         SELECT COALESCE(MAX(seq), 0) + 1, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ? FROM tasks \
         RETURNING seq",
    )
    .bind(&t.title)
    .bind(&t.prompt)
    .bind(to_json("scope", &t.scope)?)
    .bind(task_state_str(state))
    .bind(now_ms())
    .bind(t.kind.as_str())
    .bind(plan.map(plan_seq).transpose()?)
    .bind(plan_task)
    .bind(to_json("agents", &t.agents)?)
    .bind(to_json("depends_on", depends_on)?)
    .bind(
        t.verify
            .as_ref()
            .map(|v| to_json("verify", v))
            .transpose()?,
    )
    .bind(i64::from(t.allow_overlap))
    .fetch_one(conn)
    .await?;
    task_id_from_seq(seq)
}

/// Local ids in `pt.depends_on` resolved against `ids` (earlier tasks).
fn resolve_deps(ids: &[(String, TaskId)], pt: &PlannedTask) -> Result<Vec<TaskId>> {
    pt.depends_on
        .iter()
        .map(|d| {
            ids.iter()
                .find(|(l, _)| l == d)
                .map(|(_, id)| id.clone())
                .ok_or_else(|| {
                    StoreError::InvalidPlan(format!(
                        "task {:?} depends on {d:?}, which is not an earlier task",
                        pt.local_id
                    ))
                })
        })
        .collect()
}

fn planned_state(deps: &[TaskId]) -> TaskState {
    if deps.is_empty() {
        TaskState::Pending
    } else {
        TaskState::Blocked
    }
}

/// Inserts one planned task of `plan` and records it in `ids`.
async fn insert_planned(
    conn: &mut SqliteConnection,
    plan: &PlanId,
    ids: &mut Vec<(String, TaskId)>,
    pt: &PlannedTask,
) -> Result<TaskId> {
    if ids.iter().any(|(l, _)| *l == pt.local_id) {
        return Err(StoreError::InvalidPlan(format!(
            "duplicate task id {:?}",
            pt.local_id
        )));
    }
    let deps = resolve_deps(ids, pt)?;
    let id = insert_task(
        conn,
        &pt.task,
        Some(plan),
        Some(&pt.local_id),
        &deps,
        planned_state(&deps),
    )
    .await?;
    ids.push((pt.local_id.clone(), id.clone()));
    Ok(id)
}

async fn insert_run(
    conn: &mut SqliteConnection,
    task: &TaskId,
    profile: &ProfileId,
    prompt: Option<&str>,
) -> Result<RunRecord> {
    let id = RunId::new(task, profile);
    let seq = task_seq(task)?;
    let exists: Option<i64> = sqlx::query_scalar("SELECT seq FROM tasks WHERE seq = ?")
        .bind(seq)
        .fetch_optional(&mut *conn)
        .await?;
    if exists.is_none() {
        return Err(StoreError::NotFound(format!("task {task}")));
    }
    sqlx::query(
        "INSERT INTO runs (id, task_seq, profile, state, started_ms, prompt) \
         VALUES (?, ?, ?, 'starting', ?, ?)",
    )
    .bind(id.as_str())
    .bind(seq)
    .bind(profile.as_str())
    .bind(now_ms())
    .bind(prompt)
    .execute(&mut *conn)
    .await?;
    let row = sqlx::query("SELECT * FROM runs WHERE id = ?")
        .bind(id.as_str())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("run {id}")))?;
    run_from_row(&row)
}

async fn snapshot_on(conn: &mut SqliteConnection) -> Result<Snapshot> {
    let waiting =
        sqlx::query("SELECT * FROM tasks WHERE state IN ('pending', 'blocked') ORDER BY seq")
            .fetch_all(&mut *conn)
            .await?
            .iter()
            .map(task_from_row)
            .collect::<Result<Vec<_>>>()?;
    let run_rows =
        sqlx::query("SELECT * FROM runs WHERE ended_ms IS NULL ORDER BY task_seq, started_ms, id")
            .fetch_all(&mut *conn)
            .await?;
    let mut active = Vec::with_capacity(run_rows.len());
    for row in &run_rows {
        let run = run_from_row(row)?;
        let trow = sqlx::query("SELECT * FROM tasks WHERE seq = ?")
            .bind(task_seq(&run.task)?)
            .fetch_one(&mut *conn)
            .await?;
        active.push((run, task_from_row(&trow)?));
    }
    let merged = sqlx::query_scalar::<_, i64>("SELECT seq FROM tasks WHERE state = 'merged'")
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(task_id_from_seq)
        .collect::<Result<BTreeSet<_>>>()?;
    let mut statuses = BTreeMap::new();
    for row in sqlx::query("SELECT profile, status, until_ms, reason FROM profile_status")
        .fetch_all(&mut *conn)
        .await?
    {
        let profile: String = row.try_get("profile")?;
        let status: String = row.try_get("status")?;
        statuses.insert(
            ProfileId::parse(&profile).map_err(|e| corrupt("profile id", e))?,
            (
                parse_profile_status(&status, row.try_get("until_ms")?)?,
                row.try_get("reason")?,
            ),
        );
    }
    Ok(Snapshot {
        waiting,
        active,
        merged,
        statuses,
    })
}

async fn plan_state_on(conn: &mut SqliteConnection, plan: &PlanId) -> Result<PlanState> {
    let state: String = sqlx::query_scalar("SELECT state FROM plans WHERE seq = ?")
        .bind(plan_seq(plan)?)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("plan {plan}")))?;
    PlanState::parse(&state).ok_or_else(|| corrupt("plan state", state))
}

/// Inside a write transaction: succeeds only for a queued task, i.e. one in
/// state `pending` or `blocked` that has no run. Otherwise `TaskState` with
/// the current state, or `"started"` when a run exists; no such task is
/// `NotFound`.
async fn ensure_queued_on(conn: &mut SqliteConnection, task: &TaskId) -> Result<()> {
    let seq = task_seq(task)?;
    let state: String = sqlx::query_scalar("SELECT state FROM tasks WHERE seq = ?")
        .bind(seq)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("task {task}")))?;
    let refuse = |state: &str| StoreError::TaskState {
        task: task.to_string(),
        state: state.to_string(),
    };
    if !matches!(state.as_str(), "pending" | "blocked") {
        return Err(refuse(&state));
    }
    let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE task_seq = ?")
        .bind(seq)
        .fetch_one(&mut *conn)
        .await?;
    if runs > 0 {
        return Err(refuse("started"));
    }
    Ok(())
}

/// Total time `Store::open` keeps retrying a racing open before giving up.
const OPEN_RETRY_BUDGET: Duration = Duration::from_secs(30);

impl Store {
    pub async fn open(db_path: &Path) -> Result<Store> {
        // Several processes may open a brand-new database at the same moment:
        // switching to WAL and running migrations can transiently fail with
        // "database is locked", "already exists" or (for ALTER TABLE ADD COLUMN)
        // "duplicate column name": sqlx takes no lock around SQLite migrations.
        // Each migration runs in its own transaction, so the loser's attempt
        // rolls back; retry, and once the winner has finished the loser's migrate
        // run is a no-op.
        let started = std::time::Instant::now();
        let mut attempt = 0u32;
        loop {
            match Self::try_open(db_path).await {
                Ok(store) => return Ok(store),
                Err(e) if started.elapsed() < OPEN_RETRY_BUDGET && Self::is_open_race(&e) => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(20 + u64::from(attempt % 5) * 10))
                        .await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn is_open_race(e: &StoreError) -> bool {
        let msg = e.to_string();
        matches!(e, StoreError::Db(_) | StoreError::Migrate(_))
            && (msg.contains("locked")
                || msg.contains("busy")
                || msg.contains("already exists")
                || msg.contains("duplicate column name"))
    }

    async fn try_open(db_path: &Path) -> Result<Store> {
        let opts = SqliteConnectOptions::new()
            .filename(db_path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(10))
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(opts)
            .await?;
        if let Err(e) = sqlx::migrate!("./migrations").run(&pool).await {
            pool.close().await;
            return Err(e.into());
        }
        Ok(Store { pool })
    }

    pub async fn create_task(&self, title: &str, prompt: &str, scope: &[String]) -> Result<TaskId> {
        let t = NewTask {
            title: title.to_string(),
            prompt: prompt.to_string(),
            scope: scope.to_vec(),
            agents: Vec::new(),
            verify: None,
            allow_overlap: false,
            kind: TaskKind::Work,
        };
        self.create_task_queued(&t, None).await
    }

    /// Creates a `Pending` task without runs; `dispatch` turns it into runs.
    pub async fn create_task_queued(&self, t: &NewTask, plan: Option<&PlanId>) -> Result<TaskId> {
        let mut conn = self.pool.acquire().await?;
        insert_task(&mut conn, t, plan, None, &[], TaskState::Pending).await
    }

    pub async fn create_run(&self, task: &TaskId, profile: &ProfileId) -> Result<RunRecord> {
        let mut conn = self.pool.acquire().await?;
        insert_run(&mut conn, task, profile, None).await
    }

    pub async fn get_run(&self, id: &RunId) -> Result<Option<RunRecord>> {
        let row = sqlx::query("SELECT * FROM runs WHERE id = ?")
            .bind(id.as_str())
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(run_from_row).transpose()
    }

    pub async fn list_runs(&self, task: Option<&TaskId>) -> Result<Vec<RunRecord>> {
        let rows = match task {
            Some(t) => {
                sqlx::query("SELECT * FROM runs WHERE task_seq = ? ORDER BY started_ms, id")
                    .bind(task_seq(t)?)
                    .fetch_all(&self.pool)
                    .await?
            }
            None => {
                sqlx::query("SELECT * FROM runs ORDER BY task_seq, started_ms, id")
                    .fetch_all(&self.pool)
                    .await?
            }
        };
        rows.iter().map(run_from_row).collect()
    }

    pub async fn get_task(&self, id: &TaskId) -> Result<Option<TaskRecord>> {
        let row = sqlx::query("SELECT * FROM tasks WHERE seq = ?")
            .bind(task_seq(id)?)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(task_from_row).transpose()
    }

    pub async fn list_tasks(&self) -> Result<Vec<TaskRecord>> {
        let rows = sqlx::query("SELECT * FROM tasks ORDER BY seq")
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(task_from_row).collect()
    }

    pub async fn set_run_state(&self, id: &RunId, next: &RunState) -> Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row = sqlx::query("SELECT * FROM runs WHERE id = ?")
            .bind(id.as_str())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("run {id}")))?;
        let current = run_from_row(&row)?;
        if !current.state.can_transition_to(next) {
            return Err(StoreError::InvalidTransition {
                from: current.state,
                to: next.clone(),
            });
        }
        let (state, verify, kind, retry) = encode_state(next);
        let ended = next.is_terminal().then(now_ms);
        sqlx::query(
            "UPDATE runs SET state = ?, verify_passed = ?, failure_kind = ?, \
             retry_after_secs = ?, ended_ms = COALESCE(?, ended_ms) WHERE id = ?",
        )
        .bind(state)
        .bind(verify)
        .bind(kind)
        .bind(retry)
        .bind(ended)
        .bind(id.as_str())
        .execute(&mut *tx)
        .await?;

        let seq = task_seq(&current.task)?;
        let active: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE task_seq = ? AND ended_ms IS NULL")
                .bind(seq)
                .fetch_one(&mut *tx)
                .await?;
        let task_state = if active > 0 {
            TaskState::Running
        } else {
            TaskState::Ready
        };
        // Only move tasks that are still in the run-driven part of their lifecycle.
        sqlx::query(
            "UPDATE tasks SET state = ? WHERE seq = ? AND state IN ('pending', 'running', 'ready')",
        )
        .bind(task_state_str(task_state))
        .bind(seq)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn update_run<'a>(
        &self,
        id: &RunId,
        q: sqlx::query::Query<'a, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'a>>,
    ) -> Result<()> {
        let n = q.execute(&self.pool).await?.rows_affected();
        if n == 0 {
            return Err(StoreError::NotFound(format!("run {id}")));
        }
        Ok(())
    }

    pub async fn set_worktree(
        &self,
        id: &RunId,
        path: &Path,
        branch: &str,
        base_commit: &str,
    ) -> Result<()> {
        let q =
            sqlx::query("UPDATE runs SET worktree = ?, branch = ?, base_commit = ? WHERE id = ?")
                .bind(path.to_string_lossy().into_owned())
                .bind(branch.to_owned())
                .bind(base_commit.to_owned())
                .bind(id.as_str().to_owned());
        self.update_run(id, q).await
    }

    /// Records the supervisor and agent process group, with the boot they belong to.
    pub async fn set_processes(
        &self,
        id: &RunId,
        supervisor_pid: i32,
        agent_pgid: Option<i32>,
        boot_id: Option<&str>,
    ) -> Result<()> {
        let q = sqlx::query(
            "UPDATE runs SET supervisor_pid = ?, agent_pgid = ?, boot_id = ? WHERE id = ?",
        )
        .bind(supervisor_pid)
        .bind(agent_pgid)
        .bind(boot_id.map(str::to_owned))
        .bind(id.as_str().to_owned());
        self.update_run(id, q).await
    }

    /// Records only the supervisor pid (and its boot); leaves `agent_pgid` alone,
    /// so the spawning CLI and the supervisor itself may both write it.
    pub async fn set_supervisor(
        &self,
        id: &RunId,
        supervisor_pid: i32,
        boot_id: Option<&str>,
    ) -> Result<()> {
        let q = sqlx::query("UPDATE runs SET supervisor_pid = ?, boot_id = ? WHERE id = ?")
            .bind(supervisor_pid)
            .bind(boot_id.map(str::to_owned))
            .bind(id.as_str().to_owned());
        self.update_run(id, q).await
    }

    pub async fn heartbeat(&self, id: &RunId, now_ms: i64) -> Result<()> {
        let q = sqlx::query("UPDATE runs SET heartbeat_ms = ? WHERE id = ?")
            .bind(now_ms)
            .bind(id.as_str().to_owned());
        self.update_run(id, q).await
    }

    pub async fn request_abort(&self, id: &RunId) -> Result<()> {
        let q = sqlx::query("UPDATE runs SET abort_requested = 1 WHERE id = ?")
            .bind(id.as_str().to_owned());
        self.update_run(id, q).await
    }

    pub async fn set_exit_code(&self, id: &RunId, code: Option<i32>) -> Result<()> {
        let q = sqlx::query("UPDATE runs SET exit_code = ? WHERE id = ?")
            .bind(code)
            .bind(id.as_str().to_owned());
        self.update_run(id, q).await
    }

    /// Stores the run's MCP token (`herd __mcp` checks calls against it).
    pub async fn set_mcp_token(&self, id: &RunId, token: &str) -> Result<()> {
        let q = sqlx::query("UPDATE runs SET mcp_token = ? WHERE id = ?")
            .bind(token.to_owned())
            .bind(id.as_str().to_owned());
        self.update_run(id, q).await
    }

    /// Whether `token` is the MCP token of `id` and the run has not finished.
    /// An unknown run, a finished run or a run without a token is `false`.
    pub async fn check_mcp_token(&self, id: &RunId, token: &str) -> Result<bool> {
        let row = sqlx::query("SELECT * FROM runs WHERE id = ?")
            .bind(id.as_str())
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else {
            return Ok(false);
        };
        if run_from_row(&row)?.state.is_terminal() {
            return Ok(false);
        }
        let stored: Option<String> = row.try_get("mcp_token")?;
        Ok(stored
            .is_some_and(|s| !s.is_empty() && constant_time_eq(s.as_bytes(), token.as_bytes())))
    }

    /// Number of runs that have not ended, optionally for one profile.
    pub async fn count_active_runs(&self, profile: Option<&ProfileId>) -> Result<u32> {
        let n: i64 = match profile {
            Some(p) => {
                sqlx::query_scalar(
                    "SELECT COUNT(*) FROM runs WHERE ended_ms IS NULL AND profile = ?",
                )
                .bind(p.as_str())
                .fetch_one(&self.pool)
                .await?
            }
            None => {
                sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE ended_ms IS NULL")
                    .fetch_one(&self.pool)
                    .await?
            }
        };
        Ok(n as u32)
    }
    /// Records a new `pending` request for `run`; returns its id.
    pub async fn create_request(&self, run: &RunId, ask: &Ask, now_ms: i64) -> Result<i64> {
        let detail =
            serde_json::to_string(&ask.detail).map_err(|e| corrupt("request detail", e))?;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO requests (run_id, kind, summary, detail, state, created_ms) \
             VALUES (?, ?, ?, ?, 'pending', ?) RETURNING id",
        )
        .bind(run.as_str())
        .bind(ask.kind.as_str())
        .bind(&ask.summary)
        .bind(detail)
        .bind(now_ms)
        .fetch_one(&self.pool)
        .await?;
        Ok(id)
    }

    pub async fn get_request(&self, id: i64) -> Result<Option<RequestRecord>> {
        let row = sqlx::query("SELECT * FROM requests WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(request_from_row).transpose()
    }

    /// Requests with `id > after_id`, ascending, optionally only in `state`.
    pub async fn list_requests(
        &self,
        state: Option<RequestState>,
        after_id: i64,
    ) -> Result<Vec<RequestRecord>> {
        let rows = match state {
            Some(st) => {
                sqlx::query("SELECT * FROM requests WHERE id > ? AND state = ? ORDER BY id")
                    .bind(after_id)
                    .bind(st.as_str())
                    .fetch_all(&self.pool)
                    .await?
            }
            None => {
                sqlx::query("SELECT * FROM requests WHERE id > ? ORDER BY id")
                    .bind(after_id)
                    .fetch_all(&self.pool)
                    .await?
            }
        };
        rows.iter().map(request_from_row).collect()
    }

    /// Settles a request that is still `pending`. Returns `false` if somebody
    /// else (or an expiry) got there first.
    pub async fn decide_request(
        &self,
        id: i64,
        state: RequestState,
        answer: Option<&str>,
        now_ms: i64,
    ) -> Result<bool> {
        if state == RequestState::Pending {
            return Err(StoreError::InvalidDecision(
                "cannot decide a request as pending".into(),
            ));
        }
        let n = sqlx::query(
            "UPDATE requests SET state = ?, answer = ?, decided_ms = ? \
             WHERE id = ? AND state = 'pending'",
        )
        .bind(state.as_str())
        .bind(answer)
        .bind(now_ms)
        .bind(id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(n > 0)
    }

    /// Expires every still-pending request of `run`; returns how many.
    pub async fn expire_pending_for_run(&self, run: &RunId, now_ms: i64) -> Result<u64> {
        let n = sqlx::query(
            "UPDATE requests SET state = 'expired', decided_ms = ? \
             WHERE run_id = ? AND state = 'pending'",
        )
        .bind(now_ms)
        .bind(run.as_str())
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(n)
    }

    /// Keeps the run's `Running`/`Waiting` state in step with its pending
    /// requests; any other state is left alone.
    pub async fn sync_waiting(&self, run: &RunId) -> Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let state: Option<String> = sqlx::query_scalar("SELECT state FROM runs WHERE id = ?")
            .bind(run.as_str())
            .fetch_optional(&mut *tx)
            .await?;
        let state = state.ok_or_else(|| StoreError::NotFound(format!("run {run}")))?;
        let pending: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM requests WHERE run_id = ? AND state = 'pending'",
        )
        .bind(run.as_str())
        .fetch_one(&mut *tx)
        .await?;
        let next = match (state.as_str(), pending > 0) {
            ("running", true) => "waiting",
            ("waiting", false) => "running",
            _ => return Ok(()),
        };
        sqlx::query("UPDATE runs SET state = ? WHERE id = ?")
            .bind(next)
            .bind(run.as_str())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn set_profile_status(
        &self,
        profile: &ProfileId,
        s: &ProfileStatus,
        reason: &str,
        now_ms: i64,
    ) -> Result<()> {
        let until = match s {
            ProfileStatus::Cooldown { until_ms } => Some(*until_ms),
            _ => None,
        };
        sqlx::query(
            "INSERT INTO profile_status (profile, status, until_ms, reason, updated_ms) \
             VALUES (?, ?, ?, ?, ?) \
             ON CONFLICT(profile) DO UPDATE SET status = excluded.status, \
             until_ms = excluded.until_ms, reason = excluded.reason, \
             updated_ms = excluded.updated_ms",
        )
        .bind(profile.as_str())
        .bind(s.as_str())
        .bind(until)
        .bind(reason)
        .bind(now_ms)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Sets `to` in ONE statement, only when the current status allows it:
    /// `from_unavailable_only` = only from `unavailable` (recovery); otherwise only from
    /// `ok`, `unavailable` or a `cooldown` that has expired at `now_ms` (marking). No row
    /// counts as `ok`. Returns whether the status was written.
    pub async fn set_profile_status_if(
        &self,
        profile: &ProfileId,
        from_unavailable_only: bool,
        to: &ProfileStatus,
        reason: &str,
        now_ms: i64,
    ) -> Result<bool> {
        let until = match to {
            ProfileStatus::Cooldown { until_ms } => Some(*until_ms),
            _ => None,
        };
        let q = if from_unavailable_only {
            // A missing row is `ok`, which is not recoverable: a plain UPDATE.
            "UPDATE profile_status SET status = ?2, until_ms = ?3, reason = ?4, \
             updated_ms = ?5 WHERE profile = ?1 AND status = 'unavailable'"
        } else {
            "INSERT INTO profile_status (profile, status, until_ms, reason, updated_ms) \
             SELECT ?1, ?2, ?3, ?4, ?5 WHERE true \
             ON CONFLICT(profile) DO UPDATE SET status = excluded.status, \
             until_ms = excluded.until_ms, reason = excluded.reason, \
             updated_ms = excluded.updated_ms \
             WHERE profile_status.status IN ('ok', 'unavailable') OR \
             (profile_status.status = 'cooldown' AND profile_status.until_ms <= ?5)"
        };
        let n = sqlx::query(q)
            .bind(profile.as_str())
            .bind(to.as_str())
            .bind(until)
            .bind(reason)
            .bind(now_ms)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(n > 0)
    }

    /// Status and reason of a profile; `(Ok, "")` when nothing was recorded.
    pub async fn get_profile_status(&self, profile: &ProfileId) -> Result<(ProfileStatus, String)> {
        Ok(self
            .find_profile_status(profile)
            .await?
            .unwrap_or((ProfileStatus::Ok, String::new())))
    }

    /// Status and reason of a profile, `None` when no row was ever recorded
    /// (the profile was never checked or logged in through herd).
    pub async fn find_profile_status(
        &self,
        profile: &ProfileId,
    ) -> Result<Option<(ProfileStatus, String)>> {
        let row =
            sqlx::query("SELECT status, until_ms, reason FROM profile_status WHERE profile = ?")
                .bind(profile.as_str())
                .fetch_optional(&self.pool)
                .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let status: String = row.try_get("status")?;
        let st = parse_profile_status(&status, row.try_get("until_ms")?)?;
        Ok(Some((st, row.try_get("reason")?)))
    }

    async fn update_task<'a>(
        &self,
        id: &TaskId,
        q: sqlx::query::Query<'a, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'a>>,
    ) -> Result<()> {
        let n = q.execute(&self.pool).await?.rows_affected();
        if n == 0 {
            return Err(StoreError::NotFound(format!("task {id}")));
        }
        Ok(())
    }

    /// Runs a task update guarded by `state IN (...)` in the query; when it
    /// changes nothing, reports why (no such task, or its current state).
    async fn update_task_guarded<'a>(
        &self,
        id: &TaskId,
        q: sqlx::query::Query<'a, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'a>>,
    ) -> Result<()> {
        if q.execute(&self.pool).await?.rows_affected() > 0 {
            return Ok(());
        }
        match self.get_task(id).await? {
            None => Err(StoreError::NotFound(format!("task {id}"))),
            Some(t) => Err(StoreError::TaskState {
                task: id.to_string(),
                state: task_state_str(t.state).to_string(),
            }),
        }
    }

    /// Records the picked run and moves the task to `Picked`; `None` clears the
    /// pick and returns the task to `Ready`. Only from `Ready` or `Picked`.
    pub async fn set_task_picked(&self, task: &TaskId, run: Option<&RunId>) -> Result<()> {
        let state = if run.is_some() {
            TaskState::Picked
        } else {
            TaskState::Ready
        };
        let q = sqlx::query(
            "UPDATE tasks SET \
             pr_url = CASE WHEN picked_run IS ? THEN pr_url ELSE NULL END, \
             picked_run = ?, state = ? \
             WHERE seq = ? AND state IN ('ready', 'picked')",
        )
        .bind(run.map(|r| r.as_str().to_owned()))
        .bind(run.map(|r| r.as_str().to_owned()))
        .bind(task_state_str(state))
        .bind(task_seq(task)?);
        self.update_task_guarded(task, q).await
    }

    /// Moves the task to `Merged`; only from `Picked`.
    pub async fn set_task_merged(&self, task: &TaskId) -> Result<()> {
        let q = sqlx::query("UPDATE tasks SET state = 'merged' WHERE seq = ? AND state = 'picked'")
            .bind(task_seq(task)?);
        self.update_task_guarded(task, q).await
    }

    pub async fn set_task_conflict(&self, task: &TaskId, conflict: bool) -> Result<()> {
        let q = sqlx::query("UPDATE tasks SET conflict = ? WHERE seq = ?")
            .bind(i64::from(conflict))
            .bind(task_seq(task)?);
        self.update_task(task, q).await
    }

    pub async fn set_task_pr_url(&self, task: &TaskId, url: Option<&str>) -> Result<()> {
        let q = sqlx::query("UPDATE tasks SET pr_url = ? WHERE seq = ?")
            .bind(url)
            .bind(task_seq(task)?);
        self.update_task(task, q).await
    }

    pub async fn create_plan(&self, goal: &str, now_ms: i64) -> Result<PlanId> {
        let seq: i64 = sqlx::query_scalar(
            "INSERT INTO plans (seq, goal, state, created_ms) \
             SELECT COALESCE(MAX(seq), 0) + 1, ?, 'drafting', ? FROM plans RETURNING seq",
        )
        .bind(goal)
        .bind(now_ms)
        .fetch_one(&self.pool)
        .await?;
        plan_id_from_seq(seq)
    }

    pub async fn get_plan(&self, id: &PlanId) -> Result<Option<PlanRecord>> {
        let row = sqlx::query("SELECT * FROM plans WHERE seq = ?")
            .bind(plan_seq(id)?)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(plan_from_row).transpose()
    }

    pub async fn list_plans(&self) -> Result<Vec<PlanRecord>> {
        let rows = sqlx::query("SELECT * FROM plans ORDER BY seq")
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(plan_from_row).collect()
    }

    pub async fn set_plan_planner(&self, plan: &PlanId, task: &TaskId) -> Result<()> {
        let n = sqlx::query("UPDATE plans SET planner_task = ? WHERE seq = ?")
            .bind(task_seq(task)?)
            .bind(plan_seq(plan)?)
            .execute(&self.pool)
            .await?
            .rows_affected();
        if n == 0 {
            return Err(StoreError::NotFound(format!("plan {plan}")));
        }
        Ok(())
    }

    /// Discards a queued task (`pending`/`blocked`, no run), checked inside
    /// the write transaction; otherwise `TaskState`.
    pub async fn cancel_queued_task(&self, task: &TaskId) -> Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        ensure_queued_on(&mut tx, task).await?;
        sqlx::query("UPDATE tasks SET state = 'discarded' WHERE seq = ?")
            .bind(task_seq(task)?)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Applies `edit` to a queued task (`pending`/`blocked`, no run), checked
    /// inside the write transaction; otherwise `TaskState`. `None` fields keep
    /// their value. Agents must be non-empty and distinct.
    pub async fn edit_queued_task(&self, task: &TaskId, edit: &TaskEdit) -> Result<()> {
        if let Some(agents) = &edit.agents {
            if agents.is_empty() {
                return Err(StoreError::InvalidTask("no agents".into()));
            }
            for (i, p) in agents.iter().enumerate() {
                if agents[..i].contains(p) {
                    return Err(StoreError::InvalidTask(format!("profile {p} listed twice")));
                }
            }
        }
        let scope = edit
            .scope
            .as_ref()
            .map(|v| serde_json::to_string(v).map_err(|e| corrupt("scope", e)))
            .transpose()?;
        let agents = edit
            .agents
            .as_ref()
            .map(|v| serde_json::to_string(v).map_err(|e| corrupt("agents", e)))
            .transpose()?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        ensure_queued_on(&mut tx, task).await?;
        sqlx::query(
            "UPDATE tasks SET title = COALESCE(?, title), prompt = COALESCE(?, prompt), \
             scope = COALESCE(?, scope), agents = COALESCE(?, agents), \
             allow_overlap = COALESCE(?, allow_overlap) WHERE seq = ?",
        )
        .bind(edit.title.as_deref())
        .bind(edit.prompt.as_deref())
        .bind(scope)
        .bind(agents)
        .bind(edit.allow_overlap.map(i64::from))
        .bind(task_seq(task)?)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Moves the plan to `to` if it is currently in one of `from`; otherwise
    /// `InvalidPlanState(current)`. `decided_ms` is set for Approved / Rejected.
    pub async fn set_plan_state(
        &self,
        plan: &PlanId,
        from: &[PlanState],
        to: PlanState,
        now_ms: i64,
    ) -> Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let current = plan_state_on(&mut tx, plan).await?;
        if !from.contains(&current) {
            return Err(StoreError::InvalidPlanState(current));
        }
        let decided = matches!(to, PlanState::Approved | PlanState::Rejected).then_some(now_ms);
        sqlx::query(
            "UPDATE plans SET state = ?, decided_ms = COALESCE(?, decided_ms) WHERE seq = ?",
        )
        .bind(to.as_str())
        .bind(decided)
        .bind(plan_seq(plan)?)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Creates all `tasks` of a `Draft` plan in one transaction and marks the
    /// plan `Approved`. `tasks` must already be topologically ordered: a local
    /// `depends_on` naming an unknown or later entry (or a duplicate local id)
    /// is `StoreError::InvalidPlan` and nothing is written. Tasks with
    /// dependencies start `Blocked`, the others `Pending`.
    pub async fn approve_plan(
        &self,
        plan: &PlanId,
        tasks: &[PlannedTask],
        now_ms: i64,
    ) -> Result<Vec<(String, TaskId)>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let current = plan_state_on(&mut tx, plan).await?;
        if current != PlanState::Draft {
            return Err(StoreError::InvalidPlanState(current));
        }
        let mut ids: Vec<(String, TaskId)> = Vec::with_capacity(tasks.len());
        for pt in tasks {
            insert_planned(&mut tx, plan, &mut ids, pt).await?;
        }
        sqlx::query("UPDATE plans SET state = 'approved', decided_ms = ? WHERE seq = ?")
            .bind(now_ms)
            .bind(plan_seq(plan)?)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(ids)
    }

    /// Applies `a` to an `Approved` plan in one transaction. Every task in
    /// `update` / `cancel` must still be queued (`pending|blocked`, no run),
    /// else `TaskState` and nothing is written. Local ids in `depends_on`
    /// resolve against the plan's non-discarded tasks (not those being
    /// cancelled) plus `add`. Returns the (local id, task) pairs of added tasks.
    pub async fn amend_plan(
        &self,
        plan: &PlanId,
        a: &PlanAmendment,
        _now_ms: i64,
    ) -> Result<Vec<(String, TaskId)>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let current = plan_state_on(&mut tx, plan).await?;
        if current != PlanState::Approved {
            return Err(StoreError::InvalidPlanState(current));
        }
        for t in a.update.iter().map(|(t, _)| t).chain(&a.cancel) {
            let owner: Option<Option<i64>> =
                sqlx::query_scalar("SELECT plan_seq FROM tasks WHERE seq = ?")
                    .bind(task_seq(t)?)
                    .fetch_optional(&mut *tx)
                    .await?;
            match owner {
                None => return Err(StoreError::NotFound(format!("task {t}"))),
                Some(o) if o != Some(plan_seq(plan)?) => {
                    return Err(StoreError::Refused(format!(
                        "task {t} does not belong to plan {plan}"
                    )));
                }
                Some(_) => {}
            }
            ensure_queued_on(&mut tx, t).await?;
        }
        let rows = sqlx::query(
            "SELECT seq, plan_task FROM tasks WHERE plan_seq = ? AND plan_task IS NOT NULL \
             AND state != 'discarded' AND kind = 'work'",
        )
        .bind(plan_seq(plan)?)
        .fetch_all(&mut *tx)
        .await?;
        let mut ids: Vec<(String, TaskId)> = Vec::new();
        for r in &rows {
            let id = task_id_from_seq(r.try_get("seq")?)?;
            if !a.cancel.contains(&id) {
                ids.push((r.try_get("plan_task")?, id));
            }
        }
        let mut added = Vec::with_capacity(a.add.len());
        for pt in &a.add {
            let id = insert_planned(&mut tx, plan, &mut ids, pt).await?;
            added.push((pt.local_id.clone(), id));
        }
        for (task, pt) in &a.update {
            if pt.task.agents.is_empty() {
                return Err(StoreError::InvalidTask("no agents".into()));
            }
            for (i, p) in pt.task.agents.iter().enumerate() {
                if pt.task.agents[..i].contains(p) {
                    return Err(StoreError::InvalidTask(format!("profile {p} listed twice")));
                }
            }
            let deps = resolve_deps(&ids, pt)?;
            let state = planned_state(&deps);
            sqlx::query(
                "UPDATE tasks SET title = ?, prompt = ?, scope = ?, agents = ?, depends_on = ?, \
                 verify = ?, allow_overlap = ?, state = ? WHERE seq = ?",
            )
            .bind(&pt.task.title)
            .bind(&pt.task.prompt)
            .bind(to_json("scope", &pt.task.scope)?)
            .bind(to_json("agents", &pt.task.agents)?)
            .bind(to_json("depends_on", &deps)?)
            .bind(
                pt.task
                    .verify
                    .as_ref()
                    .map(|v| to_json("verify", v))
                    .transpose()?,
            )
            .bind(i64::from(pt.task.allow_overlap))
            .bind(task_state_str(state))
            .bind(task_seq(task)?)
            .execute(&mut *tx)
            .await?;
        }
        for task in &a.cancel {
            sqlx::query("UPDATE tasks SET state = 'discarded' WHERE seq = ?")
                .bind(task_seq(task)?)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(added)
    }

    /// Read-only view for the scheduler.
    pub async fn snapshot(&self) -> Result<Snapshot> {
        let mut conn = self.pool.acquire().await?;
        snapshot_on(&mut conn).await
    }

    /// Atomically lets `pick` choose waiting tasks from a fresh snapshot and
    /// starts them: one run per profile in `agents`, task -> `Running`. Picked
    /// tasks that are no longer `Pending|Blocked`, have no agents, already
    /// have a run, or have a parent that is not merged are skipped, so a
    /// buggy `pick` cannot start a task twice or too early. Afterwards every `Blocked` task whose parents are all merged
    /// becomes `Pending`. Everything happens in one `BEGIN IMMEDIATE`, so two
    /// concurrent callers can never start the same task twice.
    pub async fn claim(
        &self,
        pick: impl FnOnce(&Snapshot) -> Vec<TaskId>,
    ) -> Result<Vec<RunRecord>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let snap = snapshot_on(&mut tx).await?;
        let picked = pick(&snap);
        let mut runs = Vec::new();
        let mut started = BTreeSet::new();
        for id in picked {
            if !started.insert(id.clone()) {
                continue;
            }
            let Some(row) = sqlx::query("SELECT * FROM tasks WHERE seq = ?")
                .bind(task_seq(&id)?)
                .fetch_optional(&mut *tx)
                .await?
            else {
                continue;
            };
            let task = task_from_row(&row)?;
            if !matches!(task.state, TaskState::Pending | TaskState::Blocked)
                || task.agents.is_empty()
                || !task.depends_on.iter().all(|d| snap.merged.contains(d))
            {
                continue;
            }
            let has_runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE task_seq = ?")
                .bind(task_seq(&id)?)
                .fetch_one(&mut *tx)
                .await?;
            if has_runs > 0 {
                continue;
            }
            for profile in &task.agents {
                runs.push(insert_run(&mut tx, &id, profile, None).await?);
            }
            sqlx::query("UPDATE tasks SET state = 'running' WHERE seq = ?")
                .bind(task_seq(&id)?)
                .execute(&mut *tx)
                .await?;
        }
        let merged = sqlx::query_scalar::<_, i64>("SELECT seq FROM tasks WHERE state = 'merged'")
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .map(task_id_from_seq)
            .collect::<Result<BTreeSet<_>>>()?;
        let blocked = sqlx::query("SELECT * FROM tasks WHERE state = 'blocked'")
            .fetch_all(&mut *tx)
            .await?;
        for row in &blocked {
            let task = task_from_row(row)?;
            if task.depends_on.iter().all(|d| merged.contains(d)) {
                sqlx::query(
                    "UPDATE tasks SET state = 'pending' WHERE seq = ? AND state = 'blocked'",
                )
                .bind(task_seq(&task.id)?)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(runs)
    }

    /// Starts a new run of `task` on `profile` carrying its own `prompt`
    /// (`herd reassign`), in one `BEGIN IMMEDIATE`. `pick` decides on the
    /// transaction's snapshot whether the run may start now; its `Err` becomes
    /// [`StoreError::Refused`] and nothing is created. The task must be
    /// `Running`, `Ready`, or `Picked` with a conflict (whose pick is then
    /// cleared), and have no run on `profile`; it becomes `Running`.
    pub async fn reassign_run(
        &self,
        task: &TaskId,
        profile: &ProfileId,
        prompt: &str,
        pick: impl FnOnce(&Snapshot) -> std::result::Result<(), String>,
    ) -> Result<RunRecord> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let seq = task_seq(task)?;
        let row = sqlx::query("SELECT * FROM tasks WHERE seq = ?")
            .bind(seq)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("task {task}")))?;
        let t = task_from_row(&row)?;
        let allowed = match t.state {
            TaskState::Running | TaskState::Ready => true,
            TaskState::Picked => t.conflict,
            _ => false,
        };
        if !allowed || t.kind != TaskKind::Work {
            return Err(StoreError::TaskState {
                task: task.to_string(),
                state: task_state_str(t.state).to_string(),
            });
        }
        let taken: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE task_seq = ? AND profile = ?")
                .bind(seq)
                .bind(profile.as_str())
                .fetch_one(&mut *tx)
                .await?;
        if taken > 0 {
            return Err(StoreError::InvalidTask(format!(
                "{task} already has a run on {profile}"
            )));
        }
        let snap = snapshot_on(&mut tx).await?;
        pick(&snap).map_err(StoreError::Refused)?;
        let run = insert_run(&mut tx, task, profile, Some(prompt)).await?;
        sqlx::query(
            "UPDATE tasks SET state = 'running', \
             picked_run = CASE WHEN state = 'picked' THEN NULL ELSE picked_run END, \
             pr_url = CASE WHEN state = 'picked' THEN NULL ELSE pr_url END, \
             conflict = 0 WHERE seq = ?",
        )
        .bind(seq)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(run)
    }

    /// Records the CLI session/thread id of `run`; always overwrites (a
    /// resumed claude session may report a new id).
    pub async fn set_session_id(&self, run: &RunId, id: &str) -> Result<()> {
        self.update_run(
            run,
            sqlx::query("UPDATE runs SET session_id = ? WHERE id = ?")
                .bind(id)
                .bind(run.as_str()),
        )
        .await
    }

    /// Restarts a `Failed(SupervisorLost)` run in the same CLI session
    /// (`herd resume`), in one `BEGIN IMMEDIATE`. The run must have a
    /// `session_id` and its task must be a `Work` task that is `Running` or
    /// `Ready`. `pick` decides on the transaction's snapshot whether it may
    /// start now; its `Err` becomes [`StoreError::Refused`] and nothing is
    /// written. On success the run is `Starting` again with its end/failure
    /// columns cleared, `resumes` incremented, and the task `Running`.
    pub async fn resume_run(
        &self,
        run: &RunId,
        pick: impl FnOnce(&Snapshot) -> std::result::Result<(), String>,
    ) -> Result<RunRecord> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let row = sqlx::query("SELECT * FROM runs WHERE id = ?")
            .bind(run.as_str())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("run {run}")))?;
        let r = run_from_row(&row)?;
        if r.state != RunState::Failed(FailureKind::SupervisorLost) {
            return Err(StoreError::RunState {
                run: run.to_string(),
                state: encode_state(&r.state).0.to_string(),
            });
        }
        if r.session_id.is_none() {
            return Err(StoreError::InvalidTask("no session id".into()));
        }
        let seq = task_seq(&r.task)?;
        let trow = sqlx::query("SELECT * FROM tasks WHERE seq = ?")
            .bind(seq)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("task {}", r.task)))?;
        let t = task_from_row(&trow)?;
        if t.kind != TaskKind::Work || !matches!(t.state, TaskState::Running | TaskState::Ready) {
            return Err(StoreError::TaskState {
                task: r.task.to_string(),
                state: task_state_str(t.state).to_string(),
            });
        }
        let snap = snapshot_on(&mut tx).await?;
        pick(&snap).map_err(StoreError::Refused)?;
        sqlx::query(
            "UPDATE runs SET state = 'starting', failure_kind = NULL, retry_after_secs = NULL, \
             ended_ms = NULL, heartbeat_ms = ?, supervisor_pid = NULL, agent_pgid = NULL, \
             boot_id = NULL, exit_code = NULL, verify_passed = NULL, abort_requested = 0, \
             resumes = resumes + 1 WHERE id = ?",
        )
        // A fresh heartbeat and no boot id: until the new supervisor registers,
        // the run must not look lost (old started_ms / foreign boot).
        .bind(now_ms())
        .bind(run.as_str())
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE tasks SET state = 'running' WHERE seq = ?")
            .bind(seq)
            .execute(&mut *tx)
            .await?;
        let row = sqlx::query("SELECT * FROM runs WHERE id = ?")
            .bind(run.as_str())
            .fetch_one(&mut *tx)
            .await?;
        let out = run_from_row(&row)?;
        tx.commit().await?;
        Ok(out)
    }

    pub async fn add_note(&self, run: &RunId, text: &str, now_ms: i64) -> Result<i64> {
        Ok(sqlx::query_scalar(
            "INSERT INTO notes (run_id, text, created_ms) VALUES (?, ?, ?) RETURNING id",
        )
        .bind(run.as_str())
        .bind(text)
        .bind(now_ms)
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn undelivered_notes(&self, run: &RunId) -> Result<Vec<(i64, String)>> {
        let rows = sqlx::query(
            "SELECT id, text FROM notes WHERE run_id = ? AND delivered_ms IS NULL ORDER BY id",
        )
        .bind(run.as_str())
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| Ok((r.try_get("id")?, r.try_get("text")?)))
            .collect()
    }

    pub async fn mark_note_delivered(&self, id: i64, now_ms: i64) -> Result<()> {
        let n = sqlx::query("UPDATE notes SET delivered_ms = ? WHERE id = ?")
            .bind(now_ms)
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        if n == 0 {
            return Err(StoreError::NotFound(format!("note {id}")));
        }
        Ok(())
    }
}
