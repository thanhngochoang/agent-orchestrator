//! SQLite-backed store for tasks, runs, approval requests and profile status.
//!
//! Many processes (CLI invocations, supervisors) share one database file, so
//! the pool runs in WAL mode with a 10 s busy timeout, and every
//! read-then-write sequence runs inside a `BEGIN IMMEDIATE` transaction so that
//! lock upgrades never fail with `SQLITE_BUSY` without consulting the timeout.

use std::path::{Path, PathBuf};
use std::time::Duration;

use herd_core::ids::{ProfileId, RunId, TaskId};
use herd_core::request::{Ask, ProfileStatus, RequestKind, RequestState};
use herd_core::state::{FailureKind, RunState, TaskState};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow};
use sqlx::{Row, SqlitePool};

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
    })
}

fn task_from_row(row: &SqliteRow) -> Result<TaskRecord> {
    let scope: String = row.try_get("scope")?;
    let state: String = row.try_get("state")?;
    Ok(TaskRecord {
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
        let scope_json = serde_json::to_string(scope).map_err(|e| corrupt("scope", e))?;
        // Single statement: the id is allocated atomically with the insert.
        let seq: i64 = sqlx::query_scalar(
            "INSERT INTO tasks (seq, title, prompt, scope, state, created_ms) \
             SELECT COALESCE(MAX(seq), 0) + 1, ?, ?, ?, 'pending', ? FROM tasks \
             RETURNING seq",
        )
        .bind(title)
        .bind(prompt)
        .bind(scope_json)
        .bind(now_ms())
        .fetch_one(&self.pool)
        .await?;
        task_id_from_seq(seq)
    }

    pub async fn create_run(&self, task: &TaskId, profile: &ProfileId) -> Result<RunRecord> {
        let id = RunId::new(task, profile);
        let seq = task_seq(task)?;
        let exists: Option<i64> = sqlx::query_scalar("SELECT seq FROM tasks WHERE seq = ?")
            .bind(seq)
            .fetch_optional(&self.pool)
            .await?;
        if exists.is_none() {
            return Err(StoreError::NotFound(format!("task {task}")));
        }
        sqlx::query(
            "INSERT INTO runs (id, task_seq, profile, state, started_ms) \
             VALUES (?, ?, ?, 'starting', ?)",
        )
        .bind(id.as_str())
        .bind(seq)
        .bind(profile.as_str())
        .bind(now_ms())
        .execute(&self.pool)
        .await?;
        self.get_run(&id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("run {id}")))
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

    /// Status and reason of a profile; `(Ok, "")` when nothing was recorded.
    pub async fn get_profile_status(&self, profile: &ProfileId) -> Result<(ProfileStatus, String)> {
        let row =
            sqlx::query("SELECT status, until_ms, reason FROM profile_status WHERE profile = ?")
                .bind(profile.as_str())
                .fetch_optional(&self.pool)
                .await?;
        let Some(row) = row else {
            return Ok((ProfileStatus::Ok, String::new()));
        };
        let status: String = row.try_get("status")?;
        let until: Option<i64> = row.try_get("until_ms")?;
        let st = match status.as_str() {
            "ok" => ProfileStatus::Ok,
            "needs-login" => ProfileStatus::NeedsLogin,
            "unsafe-auto-approve" => ProfileStatus::UnsafeAutoApprove,
            "cooldown" => ProfileStatus::Cooldown {
                until_ms: until.ok_or_else(|| corrupt("cooldown", "missing until_ms"))?,
            },
            other => return Err(corrupt("profile status", other)),
        };
        Ok((st, row.try_get("reason")?))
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
            "UPDATE tasks SET picked_run = ?, state = ? \
             WHERE seq = ? AND state IN ('ready', 'picked')",
        )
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
}
