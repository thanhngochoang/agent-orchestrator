# herd M0 — Nền tảng: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Có binary `herd` chạy được: đọc `herd.toml`, quản lý profile (`add` / `list` / `check` / `login`), tạo worktree cho mỗi run, lưu trạng thái vào SQLite, và chạy agent qua một supervisor tách khỏi terminal (heartbeat, transcript, diff, abort, phục hồi khi supervisor chết).

**Architecture:** Cargo workspace 4 crate: `herd-core` (config + mô hình miền, không I/O), `herd-store` (SQLite qua `sqlx`), `herd-git` (gọi lệnh `git`), `herd-cli` (binary `herd`, gồm cả supervisor ẩn `herd __supervise`). M0 chỉ có adapter `exec` — chạy một argv tuỳ ý — làm test double và để kiểm chứng supervisor end-to-end; adapter `claude` / `antigravity` / `codex` thuộc M1/M3.

**Tech Stack:** Rust stable 1.98, edition 2024; `tokio`, `serde`, `toml`, `toml_edit`, `humantime-serde`, `clap` (derive), `sqlx` (sqlite, runtime-tokio, migrate), `nix` (signal, unistd), `thiserror`, `anyhow`, `tracing`; dev: `tempfile`, `assert_cmd`.

**Spec:** `docs/superpowers/specs/2026-12-11-herd-redesign-design.md` (đọc cùng `docs/PLAN.md` — kết quả khảo sát M-1).

## Global Constraints

- Rust edition 2024; mọi task phải qua: `cargo build --all-targets`, `cargo test`, `cargo clippy --all-targets -- -D warnings`.
- `herd` không bao giờ đọc, lưu, forward hay làm mới token/credential của CLI; chỉ lưu đường dẫn config dir.
- Agent không bao giờ ghi vào working tree chính: mỗi run = 1 branch `herd/<task>/<profile>` + 1 worktree `<worktree_root>/<task>-<profile>`.
- Không dùng `--dangerously-skip-permissions` hay cờ bỏ qua duyệt tương đương ở bất kỳ đâu.
- Env truyền vào agent theo allow-list (không truyền toàn bộ env của shell).
- Thư mục profile `~/.herd/profiles/<id>` tạo với quyền `0700`. `HERD_HOME` (mặc định `~/.herd`) ghi đè được — test luôn đặt `HERD_HOME` vào thư mục tạm.
- Dữ liệu theo repo nằm ở `<repo_root>/.herd/`: `herd.db` (SQLite, WAL), `runs/<run-id>/`, `worktrees/`.
- Giá trị mặc định từ spec/README: `main_branch = "main"`, `worktree_root = ".herd/worktrees"`, `max_parallel = 4`, `approval_timeout = "30m"`, `verify.timeout = "15m"`, `merge.strategy = "rebase"`, `max_concurrent = 1` mỗi profile; heartbeat mỗi **5 s**, coi là chết khi heartbeat cũ **> 30 s** và PID không còn; `abort` gửi SIGTERM rồi SIGKILL sau **10 s**.
- Dùng `sqlx::query` / `query_as` (kiểm tra lúc chạy), **không** dùng macro `query!` — build không cần `DATABASE_URL`.
- Quyết định của plan (không có trong spec): adapter `exec` cho test; M0 **không xếp hàng** run — `task add` báo lỗi khi vượt `max_parallel` / `max_concurrent` (hàng đợi + kiểm tra `scope` ở M2); verify, hộp duyệt, `compare`/`pick`/`merge` thuộc M1; lượt thử kiểm chứng duyệt của `profile check` (gửi lệnh vô hại, trả deny, đánh dấu `unsafe-auto-approve`) đến cùng adapter tương ứng (M1 claude, M3 agy/codex) — M0 chỉ kiểm tra tĩnh.

## Review Focus

1. **Chạy ngoài git repo, repo chưa có commit, hoặc `main_branch` không tồn tại** → lỗi rõ ràng nêu nguyên nhân, không tạo `.herd/` dở dang. (Task 4, Task 8)
2. **Nhiều lệnh `herd` + nhiều supervisor ghi DB cùng lúc** → không bao giờ lộ lỗi "database is locked" (WAL + `busy_timeout` 10 s). (Task 3)
3. **Agent in output không phải UTF-8, dòng rất dài, hoặc không có xuống dòng cuối** → transcript ghi đủ (lossy UTF-8), supervisor không panic. (Task 7)
4. **Supervisor bị `kill -9` / máy khởi động lại** → `herd status` đánh dấu `Failed{SupervisorLost}` và kill process group agent còn sót; run đang sống bình thường không bị đánh dấu nhầm. (Task 9)
5. **Profile id / task id chứa `/`, `..`, khoảng trắng hoặc chữ hoa** → bị từ chối trước khi chạm filesystem hay git. (Task 2)

---

## File Structure

```
Cargo.toml                         # workspace, [workspace.dependencies]
.gitignore                         # target/, .herd/
crates/herd-core/src/
  lib.rs
  ids.rs                           # ProfileId, TaskId, RunId (đã validate)
  config.rs                        # HerdConfig + load/validate
  state.rs                         # RunState, FailureKind, TaskState, chuyển trạng thái
  env.rs                           # allow-list env cho agent
crates/herd-store/
  migrations/0001_init.sql
  src/lib.rs                       # Store
crates/herd-git/src/lib.rs         # repo_root, Worktree create/remove/list/diff
crates/herd-cli/src/
  main.rs                          # clap dispatch
  paths.rs                         # HerdPaths (repo .herd/ + HERD_HOME)
  profile.rs                       # profile add/list/login
  check.rs                         # profile check (tĩnh)
  supervisor.rs                    # spawn_supervisor + herd __supervise
  task.rs                          # task add, status, logs
  lifecycle.rs                     # abort, clean, reap_stale
crates/herd-cli/tests/             # integration test (assert_cmd), fixtures/fake-cli/
crates/herd-cli/tests/common/mod.rs  # TestEnv dùng chung (tạo ở Task 5, mở rộng ở Task 6–9)
```

---

### Task 1: Workspace + `herd.toml`

**Files:**
- Create: `Cargo.toml`, `.gitignore`, `crates/herd-core/Cargo.toml`, `crates/herd-core/src/lib.rs`, `crates/herd-core/src/config.rs`
- Test: `crates/herd-core/src/config.rs` (mod tests)

**Interfaces:**
- Produces:
  - `pub struct HerdConfig { pub project: ProjectConfig, pub verify: VerifyConfig, pub merge: MergeConfig, pub profiles: BTreeMap<String, ProfileConfig>, pub routing: RoutingConfig }`
  - `pub struct ProjectConfig { pub main_branch: String, pub worktree_root: PathBuf, pub max_parallel: u32, #[serde(with = "humantime_serde")] pub approval_timeout: Duration }`
  - `pub struct VerifyConfig { pub commands: Vec<String>, pub timeout: Duration }`, `pub struct MergeConfig { pub strategy: MergeStrategy, pub delete_branch_after_merge: bool }`, `pub enum MergeStrategy { Rebase, Merge, Squash, Pr }`
  - `pub enum ProfileKind { Claude, Codex, Antigravity, Local, Exec }` (serde lowercase)
  - `pub struct ProfileConfig { pub kind: ProfileKind, pub config_dir: Option<PathBuf>, pub home: Option<PathBuf>, pub binary: Option<PathBuf>, pub model: Option<String>, pub endpoint: Option<String>, pub command: Vec<String>, pub max_concurrent: u32, pub auto_approve: Vec<String> }` — `binary` ghi đè đường dẫn CLI (dùng cho test); `command` chỉ cho `exec`.
  - `pub struct RoutingConfig { pub planner: Option<String> }`
  - `impl HerdConfig { pub fn from_toml_str(s: &str) -> Result<Self, ConfigError>; pub fn load(path: &Path) -> Result<Self, ConfigError> }`
  - `pub enum ConfigError { Io(..), Parse(..), Invalid(String) }`

- [ ] **Step 1: Tạo workspace.** `git init` nếu thư mục chưa là repo. Workspace `members = ["crates/*"]`, `resolver = "3"`, `edition = "2024"` qua `[workspace.package]`, dependency chung ở `[workspace.dependencies]`. `.gitignore`: `target/`, `.herd/`.

- [ ] **Step 2: Viết test thất bại**

```rust
#[test]
fn empty_file_gives_spec_defaults() {
    let c = HerdConfig::from_toml_str("").unwrap();
    assert_eq!(c.project.main_branch, "main");
    assert_eq!(c.project.worktree_root, PathBuf::from(".herd/worktrees"));
    assert_eq!(c.project.max_parallel, 4);
    assert_eq!(c.project.approval_timeout, Duration::from_secs(30 * 60));
    assert_eq!(c.verify.timeout, Duration::from_secs(15 * 60));
    assert_eq!(c.merge.strategy, MergeStrategy::Rebase);
    assert!(c.profiles.is_empty());
}

#[test]
fn profile_defaults_and_kind() {
    let c = HerdConfig::from_toml_str("[profiles.claude-max]\nkind = \"claude\"\n").unwrap();
    let p = &c.profiles["claude-max"];
    assert_eq!(p.kind, ProfileKind::Claude);
    assert_eq!(p.max_concurrent, 1);
}

#[test]
fn rejects_unknown_keys() {
    assert!(matches!(HerdConfig::from_toml_str("[project]\nmax_paralel = 3\n"), Err(ConfigError::Parse(_))));
}

#[test]
fn rejects_invalid_values() {
    for bad in [
        "[project]\nmax_parallel = 0\n",
        "[profiles.a]\nkind = \"claude\"\nmax_concurrent = 0\n",
        "[routing]\nplanner = \"nope\"\n",                         // planner không tồn tại
        "[profiles.l]\nkind = \"local\"\n",                         // local thiếu endpoint/model
        "[profiles.e]\nkind = \"exec\"\n",                          // exec thiếu command
    ] {
        assert!(matches!(HerdConfig::from_toml_str(bad), Err(ConfigError::Invalid(_))), "{bad}");
    }
}
```

- [ ] **Step 3: Chạy** `cargo test -p herd-core config` → FAIL (chưa có kiểu).
- [ ] **Step 4: Cài đặt `config.rs`.** `#[serde(default, deny_unknown_fields)]` trên các struct section; `ProfileConfig` cũng `deny_unknown_fields` nhưng `kind` **bắt buộc** (không default). Giá trị mặc định đúng như Global Constraints; `from_toml_str` parse rồi gọi `validate()` trả `ConfigError::Invalid` với thông báo nêu key sai. (Kiểm tra định dạng id profile được thêm vào `validate()` ở Task 2.)
- [ ] **Step 5: Chạy** `cargo test -p herd-core` → PASS; `cargo clippy --all-targets -- -D warnings` sạch.
- [ ] **Step 6: Commit** `feat(core): workspace and herd.toml config`

---

### Task 2: Id, trạng thái, env allow-list

**Files:**
- Create: `crates/herd-core/src/ids.rs`, `crates/herd-core/src/state.rs`, `crates/herd-core/src/env.rs`
- Test: mod tests trong từng file

**Interfaces:**
- Produces:
  - `pub struct ProfileId(String)`, `pub struct TaskId(String)`, `pub struct RunId(String)`; mỗi kiểu có `parse(&str) -> Result<Self, IdError>`, `as_str()`, `Display`, serde.
    - `ProfileId`: regex `^[a-z][a-z0-9-]{0,31}$`.
    - `TaskId`: `^task-[1-9][0-9]*$`; `TaskId::from_seq(n: u64)`.
    - `RunId::new(task: &TaskId, profile: &ProfileId)` = `"<task>-<profile>"`.
  - `pub enum FailureKind { QuotaExhausted { retry_after_secs: Option<u64> }, AuthExpired, ContextOverflow, ToolError, TaskFailed, SupervisorLost, Unknown }`
  - `pub enum RunState { Starting, Running, Waiting, Verifying, Done { verify_passed: Option<bool> }, Failed(FailureKind), Aborted }` với `fn is_terminal(&self) -> bool`, `fn can_transition_to(&self, next: &RunState) -> bool`.
  - `pub enum TaskState { Pending, Running, Ready, Picked, Merged, Discarded, Blocked }`
  - `pub fn agent_env(base: &HashMap<String,String>, extra: &[(String,String)]) -> Vec<(String,String)>` — chỉ giữ `PATH, HOME, USER, LOGNAME, SHELL, TERM, TMPDIR, LANG` và mọi `LC_*` từ `base`, rồi thêm `extra` (vd. `CLAUDE_CONFIG_DIR`, `HERD_RUN_ID`).

- [ ] **Step 1: Viết test thất bại**

```rust
#[test]
fn profile_id_rules() {
    for ok in ["claude-max", "a", "local-qwen2"] { assert!(ProfileId::parse(ok).is_ok(), "{ok}"); }
    for bad in ["", "Claude", "a/b", "..", "a b", "-a", "1abc", &"a".repeat(33)] {
        assert!(ProfileId::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn run_id_and_task_id() {
    let t = TaskId::from_seq(12);
    assert_eq!(t.as_str(), "task-12");
    assert!(TaskId::parse("task-0").is_err());
    assert_eq!(RunId::new(&t, &ProfileId::parse("codex-plus").unwrap()).as_str(), "task-12-codex-plus");
}

#[test]
fn run_state_transitions() {
    use RunState::*;
    assert!(Starting.can_transition_to(&Running));
    assert!(Running.can_transition_to(&Waiting));
    assert!(Waiting.can_transition_to(&Running));
    assert!(Running.can_transition_to(&Failed(FailureKind::SupervisorLost)));
    assert!(Verifying.can_transition_to(&Done { verify_passed: Some(true) }));
    assert!(!Done { verify_passed: None }.can_transition_to(&Running));
    assert!(!Aborted.can_transition_to(&Running));
    assert!(!Starting.can_transition_to(&Verifying));
}

#[test]
fn config_rejects_bad_profile_id() {   // trong config.rs tests
    assert!(matches!(HerdConfig::from_toml_str("[profiles.Bad_Id]\nkind = \"claude\"\n"), Err(ConfigError::Invalid(_))));
}

#[test]
fn agent_env_is_allow_listed() {
    let base = HashMap::from([
        ("PATH".into(), "/bin".into()), ("LC_ALL".into(), "C".into()),
        ("AWS_SECRET_ACCESS_KEY".into(), "x".into()), ("GITHUB_TOKEN".into(), "y".into()),
    ]);
    let env = agent_env(&base, &[("HERD_RUN_ID".into(), "task-1-a".into())]);
    let keys: Vec<_> = env.iter().map(|(k, _)| k.as_str()).collect();
    assert!(keys.contains(&"PATH") && keys.contains(&"LC_ALL") && keys.contains(&"HERD_RUN_ID"));
    assert!(!keys.contains(&"AWS_SECRET_ACCESS_KEY") && !keys.contains(&"GITHUB_TOKEN"));
}
```

- [ ] **Step 2: Chạy** `cargo test -p herd-core` → FAIL.
- [ ] **Step 3: Cài đặt** ba file theo Interfaces, và thêm vào `HerdConfig::validate()` (Task 1): mọi key của `profiles` phải qua `ProfileId::parse`. Bảng chuyển trạng thái: `Starting → Running|Failed|Aborted`; `Running → Waiting|Verifying|Done|Failed|Aborted`; `Waiting → Running|Failed|Aborted`; `Verifying → Done|Failed|Aborted`; trạng thái kết thúc không đi đâu. Không cần thư viện regex — kiểm tra bằng tay.
- [ ] **Step 4: Chạy** `cargo test -p herd-core` → PASS.
- [ ] **Step 5: Commit** `feat(core): ids, run state machine, agent env allow-list`

---

### Task 3: SQLite store

**Files:**
- Create: `crates/herd-store/Cargo.toml`, `crates/herd-store/migrations/0001_init.sql`, `crates/herd-store/src/lib.rs`
- Test: `crates/herd-store/tests/store.rs`

**Interfaces:**
- Consumes: `TaskId`, `ProfileId`, `RunId`, `RunState`, `FailureKind`, `TaskState` (Task 2).
- Produces (`pub struct Store` bọc `SqlitePool`; mọi hàm `async`, trả `Result<_, StoreError>`):
  - `Store::open(db_path: &Path) -> Result<Store>` — `create_if_missing(true)`, `journal_mode(Wal)`, `busy_timeout(10s)`, chạy `sqlx::migrate!("./migrations")`.
  - `create_task(&self, title: &str, prompt: &str, scope: &[String]) -> Result<TaskId>` — id tuần tự `task-<n>`.
  - `create_run(&self, task: &TaskId, profile: &ProfileId) -> Result<RunRecord>` — state `Starting`.
  - `get_run(&self, id: &RunId) -> Result<Option<RunRecord>>`, `list_runs(&self, task: Option<&TaskId>) -> Result<Vec<RunRecord>>`, `list_tasks(&self) -> Result<Vec<TaskRecord>>`
  - `set_run_state(&self, id: &RunId, next: &RunState) -> Result<()>` — đọc state hiện tại, `can_transition_to` sai → `StoreError::InvalidTransition { from, to }`; khi `next.is_terminal()` ghi `ended_at`; sau đó cập nhật task: còn run chưa kết thúc → `Running`, tất cả đã kết thúc → `Ready`.
  - `set_worktree(&self, id: &RunId, path: &Path, branch: &str, base_commit: &str) -> Result<()>`
  - `set_processes(&self, id: &RunId, supervisor_pid: i32, agent_pgid: Option<i32>) -> Result<()>`
  - `heartbeat(&self, id: &RunId, now_ms: i64) -> Result<()>`, `request_abort(&self, id: &RunId) -> Result<()>`
  - `count_active_runs(&self, profile: Option<&ProfileId>) -> Result<u32>` — run chưa kết thúc.
  - `pub struct RunRecord { pub id: RunId, pub task: TaskId, pub profile: ProfileId, pub state: RunState, pub worktree: Option<PathBuf>, pub branch: Option<String>, pub base_commit: Option<String>, pub supervisor_pid: Option<i32>, pub agent_pgid: Option<i32>, pub heartbeat_ms: Option<i64>, pub abort_requested: bool, pub exit_code: Option<i32>, pub started_ms: i64, pub ended_ms: Option<i64> }`
  - `pub struct TaskRecord { pub id: TaskId, pub title: String, pub prompt: String, pub scope: Vec<String>, pub state: TaskState, pub created_ms: i64 }`
  - `set_exit_code(&self, id: &RunId, code: Option<i32>) -> Result<()>`
- Bảng (M0 chỉ có `tasks`, `runs`; `plans` ở M2, `requests` ở M1). `RunState` lưu thành `state TEXT` + `verify_passed INTEGER NULL` + `failure_kind TEXT NULL` + `retry_after_secs INTEGER NULL`.

- [ ] **Step 1: Viết test thất bại** (`#[tokio::test]`, DB trong `tempfile::tempdir()`)

```rust
#[tokio::test]
async fn task_and_run_roundtrip() {
    let (_d, s) = open_tmp().await;
    let t = s.create_task("Export CSV", "add csv export", &["src/export/".into()]).await.unwrap();
    assert_eq!(t.as_str(), "task-1");
    let r = s.create_run(&t, &pid("codex-plus")).await.unwrap();
    assert_eq!(r.id.as_str(), "task-1-codex-plus");
    assert_eq!(r.state, RunState::Starting);
    assert_eq!(s.list_tasks().await.unwrap()[0].scope, vec!["src/export/".to_string()]);
}

#[tokio::test]
async fn invalid_transition_is_rejected_and_task_becomes_ready() {
    let (_d, s) = open_tmp().await;
    let t = s.create_task("x", "y", &[]).await.unwrap();
    let r = s.create_run(&t, &pid("a")).await.unwrap();
    assert!(matches!(s.set_run_state(&r.id, &RunState::Verifying).await, Err(StoreError::InvalidTransition { .. })));
    s.set_run_state(&r.id, &RunState::Running).await.unwrap();
    s.set_run_state(&r.id, &RunState::Failed(FailureKind::QuotaExhausted { retry_after_secs: Some(60) })).await.unwrap();
    let got = s.get_run(&r.id).await.unwrap().unwrap();
    assert_eq!(got.state, RunState::Failed(FailureKind::QuotaExhausted { retry_after_secs: Some(60) }));
    assert!(got.ended_ms.is_some());
    assert_eq!(s.list_tasks().await.unwrap()[0].state, TaskState::Ready);
}

#[tokio::test]
async fn count_active_runs_per_profile() { /* 2 run profile "a" (1 Aborted), 1 run "b" → a=1, b=1, tổng=2 */ }

#[tokio::test]
async fn concurrent_writers_never_see_locked() {
    // Review Focus #2: mở 8 Store riêng trên cùng file, mỗi cái heartbeat 200 lần song song.
    // Tất cả phải Ok; không lỗi "database is locked".
}
```

- [ ] **Step 2: Chạy** `cargo test -p herd-store` → FAIL.
- [ ] **Step 3: Viết `0001_init.sql`** và cài đặt `Store` theo Interfaces; `scope` lưu JSON text; thời gian là unix ms.
- [ ] **Step 4: Chạy** `cargo test -p herd-store` → PASS.
- [ ] **Step 5: Commit** `feat(store): sqlite store for tasks and runs`

---

### Task 4: Worktree manager (`herd-git`)

**Files:**
- Create: `crates/herd-git/Cargo.toml`, `crates/herd-git/src/lib.rs`
- Test: `crates/herd-git/tests/worktree.rs`

**Interfaces:**
- Consumes: `TaskId`, `ProfileId` (Task 2).
- Produces:
  - `pub fn repo_root(cwd: &Path) -> Result<PathBuf, GitError>` — `git rev-parse --show-toplevel`; ngoài repo → `GitError::NotARepo`.
  - `pub fn resolve_commit(repo: &Path, rev: &str) -> Result<String, GitError>` — `git rev-parse --verify <rev>^{commit}`; không có → `GitError::UnknownRev(rev)`.
  - `pub struct Worktree { pub path: PathBuf, pub branch: String, pub base_commit: String }`
  - `pub fn create_worktree(repo: &Path, worktree_root: &Path, task: &TaskId, profile: &ProfileId, base_rev: &str) -> Result<Worktree, GitError>` — path `<repo>/<worktree_root>/<task>-<profile>`, branch `herd/<task>/<profile>`, `git worktree add -b <branch> <path> <base_commit>`; path hoặc branch đã tồn tại → `GitError::AlreadyExists`.
  - `pub fn remove_worktree(repo: &Path, path: &Path, delete_branch: Option<&str>) -> Result<(), GitError>` — `git worktree remove --force`, rồi `git worktree prune`; thư mục đã bị xoá tay vẫn thành công.
  - `pub fn worktree_diff(worktree: &Path, base_commit: &str) -> Result<String, GitError>` — `git add -A` trong worktree rồi `git diff --cached --binary <base_commit>`.
  - Mọi lệnh chạy `git -C <dir>` với `GIT_TERMINAL_PROMPT=0`; stderr của git đưa vào `GitError::Command { args, stderr }`.

- [ ] **Step 1: Viết test thất bại** (helper `init_repo()` tạo repo tạm có 1 commit trên `main`)

```rust
#[test]
fn create_diff_remove() {
    let repo = init_repo();
    let wt = create_worktree(repo.path(), Path::new(".herd/worktrees"), &tid(3), &pid("codex-plus"), "main").unwrap();
    assert_eq!(wt.branch, "herd/task-3/codex-plus");
    assert!(wt.path.ends_with(".herd/worktrees/task-3-codex-plus"));
    std::fs::write(wt.path.join("new.txt"), "hi\n").unwrap();
    let d = worktree_diff(&wt.path, &wt.base_commit).unwrap();
    assert!(d.contains("new.txt") && d.contains("+hi"));
    assert!(!repo.path().join("new.txt").exists());           // không chạm working tree chính
    remove_worktree(repo.path(), &wt.path, Some(&wt.branch)).unwrap();
    assert!(!wt.path.exists());
}

#[test]
fn errors_are_specific() {
    assert!(matches!(repo_root(tempfile::tempdir().unwrap().path()), Err(GitError::NotARepo)));
    let repo = init_repo();
    assert!(matches!(
        create_worktree(repo.path(), Path::new(".herd/worktrees"), &tid(1), &pid("a"), "develop"),
        Err(GitError::UnknownRev(_))));
    create_worktree(repo.path(), Path::new(".herd/worktrees"), &tid(1), &pid("a"), "main").unwrap();
    assert!(matches!(
        create_worktree(repo.path(), Path::new(".herd/worktrees"), &tid(1), &pid("a"), "main"),
        Err(GitError::AlreadyExists(_))));
}

#[test]
fn remove_tolerates_manually_deleted_dir() { /* xoá thư mục worktree bằng fs, remove_worktree vẫn Ok và branch bị xoá */ }

#[test]
fn empty_repo_without_commits_is_unknown_rev() { /* git init không commit → create_worktree(... "main") = UnknownRev */ }
```

- [ ] **Step 2: Chạy** `cargo test -p herd-git` → FAIL.
- [ ] **Step 3: Cài đặt** theo Interfaces.
- [ ] **Step 4: Chạy** `cargo test -p herd-git` → PASS.
- [ ] **Step 5: Commit** `feat(git): worktree manager`

---

### Task 5: CLI khung + `profile add` / `list` / `login`

**Files:**
- Create: `crates/herd-cli/Cargo.toml` (`[[bin]] name = "herd"`), `src/main.rs`, `src/paths.rs`, `src/profile.rs`
- Test: `crates/herd-cli/tests/profile.rs`

**Interfaces:**
- Consumes: `HerdConfig`, `ProfileKind`, `ProfileId` (Task 1–2), `repo_root` (Task 4).
- Produces:
  - `pub struct HerdPaths { pub repo: PathBuf, pub herd_dir: PathBuf, pub config: PathBuf, pub db: PathBuf, pub runs: PathBuf, pub herd_home: PathBuf }`; `HerdPaths::discover(cwd: &Path) -> anyhow::Result<HerdPaths>` — `repo = repo_root(cwd)`, `herd_dir = repo/.herd`, `config = repo/herd.toml`, `db = herd_dir/herd.db`, `runs = herd_dir/runs`, `herd_home = $HERD_HOME` hoặc `~/.herd`. **Không** tạo gì; `ensure_dirs(&self)` tạo `herd_dir`, `runs` khi cần ghi.
  - `pub fn add_profile(paths: &HerdPaths, id: &ProfileId, kind: ProfileKind, endpoint: Option<&str>, model: Option<&str>) -> anyhow::Result<()>` — sửa `herd.toml` bằng `toml_edit` (giữ comment; tạo file nếu chưa có); id đã có → lỗi. Kind `claude` ghi `config_dir`, `codex`/`local` ghi `home` = `<herd_home>/profiles/<id>`, tạo thư mục mode `0700`. `antigravity` không có dir (1 profile / user OS: lỗi nếu đã có profile antigravity khác). `local` bắt buộc `--endpoint` và `--model`.
  - `pub fn login_command(id: &ProfileId, p: &ProfileConfig) -> Option<std::process::Command>` — claude: `<bin> auth login` + env `CLAUDE_CONFIG_DIR`; codex/local: `<bin> login` + env `CODEX_HOME`; antigravity: `<bin>` (tương tác); exec: `None`. `<bin>` = `p.binary` hoặc tên mặc định (`claude`, `codex`, `agy`, `codex`).
  - CLI: `herd profile add <id> --kind <kind> [--endpoint U] [--model M]`, `herd profile list`, `herd profile login <id>` (stdio kế thừa terminal, trả exit code của CLI).
  - `tests/common/mod.rs`: `struct TestEnv { pub repo: PathBuf, pub herd_home: PathBuf, pub paths: HerdPaths, .. }` (giữ `TempDir`); `TestEnv::new()` tạo repo tạm có 1 commit trên `main` + `HERD_HOME` tạm; `fn herd<I: IntoIterator<Item=&str>>(&self, args: I) -> assert_cmd::Command` (đặt `current_dir(repo)`, `HERD_HOME`); helper `pid(&str) -> ProfileId`, `tid(u64) -> TaskId`. Task 6–9 thêm các helper chúng dùng (`with_exec_profile(s)`, `new_run`, `start_run`, `wait_state`, `wait_terminal`, `wait_task_ready`, `transcript`, `diff`) vào cùng file — poll DB mỗi 100 ms, timeout 20 s.

- [ ] **Step 1: Viết test thất bại** (`assert_cmd`, `HERD_HOME` + repo tạm, `current_dir(repo)`)

```rust
#[test]
fn add_claude_profile_creates_0700_dir_and_toml_entry() {
    let env = TestEnv::new();                       // repo tạm có commit + HERD_HOME tạm
    env.herd(["profile", "add", "claude-max", "--kind", "claude"]).assert().success();
    let dir = env.herd_home.join("profiles/claude-max");
    assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
    let cfg = HerdConfig::load(&env.repo.join("herd.toml")).unwrap();
    assert_eq!(cfg.profiles["claude-max"].config_dir.as_deref(), Some(dir.as_path()));
}

#[test]
fn add_preserves_comments_and_rejects_duplicates() { /* herd.toml có comment "# keep me" → còn sau add; add lần 2 → failure, stderr chứa "already exists" */ }

#[test]
fn add_validates_input() {
    // id "Bad/Id" → failure; --kind local thiếu --endpoint → failure; antigravity thứ hai → failure
}

#[test]
fn login_command_sets_isolation_env() {
    let cfg = HerdConfig::from_toml_str("[profiles.claude-max]\nkind = \"claude\"\nconfig_dir = \"/x/claude-max\"\n").unwrap();
    let c = login_command(&pid("claude-max"), &cfg.profiles["claude-max"]).unwrap();
    assert_eq!(c.get_program(), "claude");
    assert_eq!(c.get_args().collect::<Vec<_>>(), ["auth", "login"]);
    assert!(c.get_envs().any(|(k, v)| k == "CLAUDE_CONFIG_DIR" && v == Some("/x/claude-max".as_ref())));
}

#[test]
fn outside_git_repo_fails_clearly() {
    // Review Focus #1: chạy `herd profile list` trong thư mục không phải repo → failure,
    // stderr chứa "not a git repository", và không có thư mục .herd nào được tạo.
}
```

- [ ] **Step 2: Chạy** `cargo test -p herd-cli --test profile` → FAIL.
- [ ] **Step 3: Cài đặt** `main.rs` (clap derive: `Profile{Add,List,Login,Check}`, `Task{Add}`, `Status`, `Logs`, `Abort`, `Clean`, và subcommand ẩn `#[command(hide = true)] Supervise { run_id }` tên `__supervise` — các lệnh chưa làm trả "not implemented" cho tới task tương ứng), `paths.rs`, `profile.rs`. `profile list` in `ID  KIND  DIR`.
- [ ] **Step 4: Chạy** `cargo test -p herd-cli --test profile` → PASS.
- [ ] **Step 5: Commit** `feat(cli): profile add/list/login`

---

### Task 6: `profile check` (kiểm tra tĩnh)

**Files:**
- Create: `crates/herd-cli/src/check.rs`, `crates/herd-cli/tests/fixtures/fake-cli/` (script `sh` giả lập `--version` / `--help`)
- Test: `crates/herd-cli/tests/check.rs`

**Interfaces:**
- Consumes: `HerdConfig`, `ProfileConfig`, `HerdPaths` (Task 1, 5).
- Produces:
  - `pub enum CheckStatus { Ok { version: String }, Missing { binary: String }, Unsupported { version: String, missing: Vec<String> }, BadPermissions { dir: PathBuf, mode: u32 }, NotConfigured { reason: String } }`
  - `pub fn required_features(kind: ProfileKind) -> &'static [&'static str]` — so khớp chuỗi con trong output `<bin> --help`:
    - claude: `--input-format`, `--output-format`, `--permission-mode`, `--setting-sources`, `--strict-mcp-config`, `--settings`, `--permission-prompt-tool` (cờ cuối ẩn nhưng có trong mô tả của `--permission-prompts` — xác nhận ở M-1 với 2.1.319)
    - antigravity: `acp`
    - codex, local: `app-server` (*tạm, chưa kiểm chứng — xác nhận ở M3*)
    - exec: không có
  - `pub fn check_profile(id: &ProfileId, p: &ProfileConfig) -> CheckStatus` — thứ tự: binary có trên PATH (hoặc `p.binary` tồn tại & executable) → `--version` (dòng đầu, timeout 10 s) → `--help` chứa đủ feature → config dir (nếu có) tồn tại với mode `0700` → `local` có `endpoint` + `model`. `exec`: chỉ kiểm tra `command[0]` tồn tại.
  - CLI `herd profile check [id]` in bảng `ID  KIND  VERSION  STATUS  NOTE`; exit code `0` nếu mọi profile `Ok`, `1` nếu có profile khác `Ok`. Ghi chú cuối bảng: "approval probe: not yet implemented (M1)".

- [ ] **Step 1: Viết test thất bại** (fake CLI: script in `--version` → `2.1.319 (Claude Code)`, `--help` → nội dung từ file fixture)

```rust
#[test]
fn ok_when_all_features_present() {
    let bin = fake_cli("2.1.319 (Claude Code)", CLAUDE_HELP_FULL);
    let s = check_profile(&pid("c"), &claude_profile(Some(bin), dir_0700()));
    assert!(matches!(s, CheckStatus::Ok { ref version } if version.starts_with("2.1.319")));
}

#[test]
fn unsupported_lists_missing_flags() {
    let bin = fake_cli("1.0.0", "--output-format\n--permission-mode\n");
    match check_profile(&pid("c"), &claude_profile(Some(bin), dir_0700())) {
        CheckStatus::Unsupported { missing, .. } => assert!(missing.contains(&"--setting-sources".to_string())),
        other => panic!("{other:?}"),
    }
}

#[test]
fn missing_binary_and_bad_permissions() {
    assert!(matches!(check_profile(&pid("c"), &claude_profile(Some("/nonexistent/claude".into()), dir_0700())), CheckStatus::Missing { .. }));
    let bin = fake_cli("2.1.319", CLAUDE_HELP_FULL);
    assert!(matches!(check_profile(&pid("c"), &claude_profile(Some(bin), dir_with_mode(0o755))), CheckStatus::BadPermissions { mode: 0o755, .. }));
}

#[test]
fn cli_exit_code_reflects_status() { /* 1 profile Ok + 1 Missing → `herd profile check` exit 1, stdout có cả hai id */ }
```

- [ ] **Step 2: Chạy** `cargo test -p herd-cli --test check` → FAIL.
- [ ] **Step 3: Cài đặt** `check.rs` theo Interfaces; fixture `CLAUDE_HELP_FULL` lấy từ output thật đã ghi ở M-1 (đủ các cờ ở trên).
- [ ] **Step 4: Chạy** `cargo test -p herd-cli --test check` → PASS.
- [ ] **Step 5: Commit** `feat(cli): static profile check`

---

### Task 7: Supervisor tách rời (`herd __supervise`)

**Files:**
- Create: `crates/herd-cli/src/supervisor.rs`
- Test: `crates/herd-cli/tests/supervisor.rs`

**Interfaces:**
- Consumes: `Store` (Task 3), `create_worktree`, `worktree_diff` (Task 4), `HerdPaths` (Task 5), `agent_env`, `RunState`, `FailureKind` (Task 2).
- Produces:
  - `pub fn spawn_supervisor(paths: &HerdPaths, run: &RunId) -> anyhow::Result<u32>` — chạy `current_exe() __supervise <run>` với `pre_exec(setsid)`, stdin `/dev/null`, stdout+stderr vào `runs/<run>/supervisor.log`; trả PID; không chờ.
  - `pub async fn supervise(paths: &HerdPaths, run: &RunId) -> anyhow::Result<()>` (thân của `herd __supervise`):
    1. Đọc run + profile; ghi `supervisor_pid`.
    2. `create_worktree(.., base_rev = project.main_branch)` → `set_worktree`. Lỗi → `Failed(Unknown)`, ghi lỗi vào `supervisor.log`.
    3. Chỉ `ProfileKind::Exec` được hỗ trợ ở M0 (kind khác → `Failed(Unknown)` với thông báo "adapter not implemented until M1/M3"). Spawn `command` với `cwd = worktree`, `process_group(0)`, env = `agent_env(env hiện tại, [HERD_RUN_ID, HERD_PROMPT])`, stdin null; ghi `agent_pgid`; state `Running`.
    4. Đọc stdout/stderr theo byte, tách dòng ở `\n` (dòng cuối không có `\n` vẫn ghi), ghi mỗi dòng vào `runs/<run>/transcript.jsonl` dạng `{"t_ms":<i64>,"stream":"stdout"|"stderr","line":"<lossy utf-8>"}`.
    5. Heartbeat mỗi 5 s (`Store::heartbeat`) song song với bước 4.
    6. Agent thoát: `set_exit_code`; ghi `runs/<run>/diff.patch` = `worktree_diff`; state: `abort_requested` → `Aborted`; exit 0 → `Done { verify_passed: None }` (verify ở M1); khác 0 hoặc bị signal → `Failed(TaskFailed)`.

- [ ] **Step 1: Viết test thất bại** (tạo profile `exec` trong `herd.toml`, tạo task+run bằng `Store`, gọi `spawn_supervisor`, poll DB tới trạng thái kết thúc, timeout 20 s)

```rust
#[tokio::test]
async fn exec_run_produces_transcript_diff_and_done() {
    let env = TestEnv::with_exec_profile("e", &["sh", "-c", "echo hello; echo oops >&2; echo data > out.txt"]);
    let run = env.new_run("e").await;
    spawn_supervisor(&env.paths, &run).unwrap();
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, RunState::Done { verify_passed: None });
    assert_eq!(r.exit_code, Some(0));
    let t = env.transcript(&run);
    assert!(t.iter().any(|l| l["stream"] == "stdout" && l["line"] == "hello"));
    assert!(t.iter().any(|l| l["stream"] == "stderr" && l["line"] == "oops"));
    assert!(env.diff(&run).contains("out.txt"));
    assert!(!env.repo.join("out.txt").exists());
}

#[tokio::test]
async fn nonzero_exit_is_task_failed() { /* command `exit 3` → Failed(TaskFailed), exit_code Some(3) */ }

#[tokio::test]
async fn agent_gets_only_allow_listed_env() {
    // Chạy supervisor với env có SECRET_TOKEN=x; command `env` → transcript có HERD_RUN_ID=<run>, không có SECRET_TOKEN.
}

#[tokio::test]
async fn non_utf8_and_unterminated_output_is_recorded() {
    // Review Focus #3: command `printf '\377\376abc'` (không xuống dòng) và một dòng 1 MB
    // → run Done, transcript có 2 dòng, dòng đầu chứa "abc".
}

#[tokio::test]
async fn heartbeat_advances_while_running() { /* command `sleep 12` → sau ~11 s heartbeat_ms tăng ít nhất 2 lần */ }

#[tokio::test]
async fn unimplemented_kind_fails_cleanly() { /* profile kind claude → Failed(Unknown), supervisor.log chứa "not implemented" */ }
```

- [ ] **Step 2: Chạy** `cargo test -p herd-cli --test supervisor` → FAIL.
- [ ] **Step 3: Cài đặt** `supervisor.rs`; nối subcommand ẩn `__supervise` trong `main.rs` vào `supervise` (tokio runtime).
- [ ] **Step 4: Chạy** `cargo test -p herd-cli --test supervisor` → PASS.
- [ ] **Step 5: Commit** `feat(cli): detached run supervisor with transcript, heartbeat and diff`

---

### Task 8: `task add`, `status`, `logs`

**Files:**
- Create: `crates/herd-cli/src/task.rs`
- Test: `crates/herd-cli/tests/task.rs`

**Interfaces:**
- Consumes: `Store` (Task 3), `spawn_supervisor` (Task 7), `HerdPaths` (Task 5). (Task 9 sẽ cho `status` gọi `reap_stale` trước khi in.)
- Produces:
  - `herd task add "<title>" --agents a[,b,...] [--prompt TEXT] [--scope PATH]...` — `--prompt` mặc định = title. Kiểm tra trước khi tạo gì: mọi profile tồn tại; `main_branch` resolve được (lỗi Review Focus #1); `count_active_runs(None) + n ≤ max_parallel` và mỗi profile `count_active_runs(Some(p)) + 1 ≤ max_concurrent` — vượt → exit 1, thông báo "capacity exceeded: <chi tiết>; queueing arrives in M2". Sau đó tạo task, tạo run, `spawn_supervisor` từng run; in `task-N` và danh sách run.
  - `herd status` — in hai bảng: `TASK  STATE  TITLE` và `RUN  PROFILE  STATE  ELAPSED  NOTE` (NOTE: failure kind / exit code).
  - `herd logs <task> [--agent P] [-f]` — in transcript (dạng `[stdout] line`); nhiều run mà không có `--agent` → in tất cả, mỗi dòng có tiền tố profile; `-f` theo dõi file tới khi run kết thúc.

- [ ] **Step 1: Viết test thất bại**

```rust
#[test]
fn task_add_runs_exec_agents_and_status_shows_them() {
    let env = TestEnv::with_exec_profiles(&[("e1", "echo one"), ("e2", "echo two")]);
    env.herd(["task", "add", "Demo", "--agents", "e1,e2"]).assert().success().stdout(contains("task-1"));
    env.wait_task_ready("task-1");
    env.herd(["status"]).assert().success()
        .stdout(contains("task-1-e1").and(contains("task-1-e2")).and(contains("Ready")));
    env.herd(["logs", "task-1", "--agent", "e2"]).assert().success().stdout(contains("two"));
}

#[test]
fn capacity_is_enforced_without_side_effects() {
    // max_parallel = 1, profile e (sleep 30): add lần 1 ok; add lần 2 → exit 1, stderr chứa "capacity exceeded",
    // DB vẫn chỉ có 1 task.
}

#[test]
fn unknown_profile_or_missing_main_branch_fails_before_creating_task() { /* --agents nope → exit 1; main_branch="develop" không tồn tại → exit 1; cả hai không tạo task */ }
```

- [ ] **Step 2: Chạy** `cargo test -p herd-cli --test task` → FAIL.
- [ ] **Step 3: Cài đặt** `task.rs` và nối vào `main.rs`.
- [ ] **Step 4: Chạy** `cargo test -p herd-cli --test task` → PASS.
- [ ] **Step 5: Commit** `feat(cli): task add, status, logs`

---

### Task 9: `abort`, `clean`, phục hồi supervisor chết

**Files:**
- Create: `crates/herd-cli/src/lifecycle.rs`
- Modify: `crates/herd-cli/src/task.rs` (`status` gọi `reap_stale`), `crates/herd-cli/src/main.rs`
- Test: `crates/herd-cli/tests/lifecycle.rs`

**Interfaces:**
- Consumes: `Store` (Task 3), `remove_worktree` (Task 4), `HerdPaths` (Task 5).
- Produces:
  - `pub async fn reap_stale(store: &Store, now_ms: i64) -> anyhow::Result<Vec<RunId>>` — với mỗi run chưa kết thúc: nếu `heartbeat_ms` (hoặc `started_ms` khi chưa có heartbeat) cũ hơn **30 000 ms** **và** `kill(supervisor_pid, 0)` báo không tồn tại → `killpg(agent_pgid, SIGKILL)` (bỏ qua ESRCH), state `Failed(SupervisorLost)`. Trả danh sách run đã đánh dấu.
  - `pub async fn abort_runs(store: &Store, task: &TaskId, profile: Option<&ProfileId>) -> anyhow::Result<Vec<RunId>>` — `request_abort`, `killpg(agent_pgid, SIGTERM)`, chờ tối đa **10 s** cho trạng thái kết thúc, rồi `SIGKILL`; supervisor tự ghi `Aborted`. Worktree và branch được giữ.
  - `herd abort <task> [--agent P]`, `herd clean` — `clean` gỡ worktree (giữ branch) của run `Aborted`; in số worktree đã gỡ.

- [ ] **Step 1: Viết test thất bại**

```rust
#[tokio::test]
async fn abort_stops_agent_and_keeps_worktree() {
    let env = TestEnv::with_exec_profile("e", &["sh", "-c", "trap '' TERM; sleep 60"]); // bỏ qua SIGTERM → phải tới SIGKILL
    let run = env.start_run("e").await;
    env.wait_state(&run, RunState::Running).await;
    let t0 = Instant::now();
    env.herd(["abort", "task-1"]).assert().success();
    let r = env.wait_terminal(&run).await;
    assert_eq!(r.state, RunState::Aborted);
    assert!(t0.elapsed() < Duration::from_secs(15));
    assert!(r.worktree.unwrap().exists());
}

#[tokio::test]
async fn killed_supervisor_is_reaped_and_orphan_killed() {
    // Review Focus #4: run `sleep 300`; kill -9 supervisor_pid; đặt heartbeat_ms = now-31_000 trực tiếp trong DB;
    // reap_stale(now) trả [run]; state Failed(SupervisorLost); process group agent không còn (kill(-pgid,0) = ESRCH).
}

#[tokio::test]
async fn live_run_with_old_heartbeat_but_alive_supervisor_is_not_reaped() {
    // heartbeat_ms cũ nhưng supervisor còn sống → reap_stale trả [] và state vẫn Running.
}

#[test]
fn clean_removes_aborted_worktrees_only() { /* 1 Aborted + 1 Done → clean gỡ 1 worktree; branch của run Aborted vẫn còn */ }
```

- [ ] **Step 2: Chạy** `cargo test -p herd-cli --test lifecycle` → FAIL.
- [ ] **Step 3: Cài đặt** `lifecycle.rs`; `status` gọi `reap_stale(now)` trước khi in.
- [ ] **Step 4: Chạy toàn bộ** `cargo build --all-targets && cargo test && cargo clippy --all-targets -- -D warnings` → PASS, clippy sạch.
- [ ] **Step 5: Commit** `feat(cli): abort, clean, reap dead supervisors`

---

## Ngoài phạm vi M0 (để không ai làm sớm)

Hộp duyệt (`watch`/`approve`/`deny`/`answer`, bảng `requests`), verify, `compare`/`diff`/`pick`/`merge`, adapter `claude` + lượt thử kiểm chứng duyệt của `profile check` → **M1**. Plan + phụ thuộc + hàng đợi + kiểm tra `scope` → **M2**. Adapter `codex`, `antigravity`, `local`, fan-out nâng cao, `reassign` → **M3**.
