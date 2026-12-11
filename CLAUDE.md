# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project state

`herd` is a Rust tool that coordinates several AI coding agents (Claude Code, Codex, Antigravity CLI `agy`, local models via an existing agent CLI) on **one repo**, each run in its own git worktree.

**M0 (foundation), M1 (one `claude` agent per task) and M2 (plans, queue, follow-up questions) are implemented**: profiles (incl. the `exec` test-double kind), task/run lifecycle with detached supervisors, transcripts, diffs, abort/clean, the `claude` adapter with the approval inbox and broker, the `profile check` deny-probe, verify, `compare`/`diff`/`pick`, and `merge` (`strategy = "rebase"` only). M2 adds `plan` / `plan show|edit|approve|reject`, task dependencies, a scope-aware FIFO queue with `dispatch`, end-of-turn questions and `answer --all`. **Not built yet:** the codex/local/agy adapters, `herd __mcp` and `reassign` (M3), cancelling/editing queued tasks, editing approved plans — `task add` and `plan approve` refuse profiles of those kinds. Open M1 limits: a never-checked profile is usable; herd's git reads shared git config (filter drivers); no timeout on herd's git commands. Manual acceptance with real Claude (notes delivered between turns) is still to be recorded in `docs/PLAN.md`. Specs are in Vietnamese:

- `docs/superpowers/specs/2026-12-11-herd-redesign-design.md` — **approved design, the source of truth**. Sections marked "quyết định của người viết" are the designer's calls, not user decisions.
- `README.md` — user-facing summary of that design, with the milestone checklist.
- `docs/PLAN.md` — M-1 survey results (real CLI behavior). Fixtures for adapter/`classify_failure` tests are in `docs/m1/fixtures/`; the Python scripts that produced them (useful to re-probe a new CLI version) are in `docs/m1/probes/`.
- `docs/superpowers/plans/2026-12-11-herd-m2-plan.md` — the M2 implementation plan (Global Constraints: plan TOML format, planner prompt, queue rules). Rulings made during M2 that differ from it are recorded here and in README, which are current.
- `docs/superpowers/plans/2026-12-11-herd-m1-single-agent.md` — the M1 implementation plan (its "Global Constraints" hold exact protocol strings and plan-level decisions).
- `docs/superpowers/plans/2026-12-11-herd-m0-foundation.md` — the M0 implementation plan. Items deferred from M0 to the start of M1 (boot id via `kern.bootsessionuuid`, probe join deadline, zombie reaping, diff-failure marker, atomic `herd.toml` write, capped `Store::open` retries, no `HERD_PROMPT` env) are listed in the git-ignored `.superpowers/sdd/2026-12-11-herd-m0-foundation/progress.md` if it still exists locally.

When code, README and the design doc diverge, flag it rather than silently picking one. Known case: where the M2 rulings recorded in README/CLAUDE.md differ from the design doc (same-process resume instead of `--resume`, notes delivered between turns, empty scope = whole repo, additive plan verify), README/CLAUDE.md are current and the design doc is behind.

## Core idea: herd coordinates, the user decides

A planner agent (default Claude) drafts a plan → user edits/approves → herd dispatches tasks, each to one agent or fanned out to several → agents ask questions / request permissions through a **shared approval inbox** while running → herd runs verify in each worktree → user compares **test results + diff**, picks one, confirms merge. herd never auto-merges, auto-reviews, auto-reassigns on quota, or runs its own agent loop.

## Commands

Rust stable, edition 2024, Cargo workspace (`crates/*`). Verify gate for this repo:

```bash
cargo build --all-targets
cargo test
cargo clippy --all-targets -- -D warnings
```

Single test: `cargo test -p <crate> <test_name>` (e.g. `cargo test -p herd-cli --test lifecycle abort`). Install: `cargo install --path crates/herd-cli`. The default `[verify].commands` in a generated `herd.toml` is empty — the user fills it in.

CLI surface: `herd profile add|list|login|check [--no-probe]`, `herd task add <title> --agents a,b [--prompt] [--scope ...] [--allow-overlap]`, `herd plan <goal> [--agent p]`, `herd plan show|edit|approve [--yes]|reject <plan>`, `herd dispatch`, `herd status`, `herd logs <task> [--agent] [-f]`, `herd abort <task> [--agent]`, `herd clean`, `herd approvals|show <id>|approve <id>|deny <id> [reason]|answer <id> <text> [--all]|watch [--no-prompt]`, `herd compare <task>`, `herd diff <task> [--agent]`, `herd pick <task> <agent> [--force]`, `herd merge <task> [--yes]`, hidden `herd __supervise <run-id>`.

On macOS in a sandboxed shell, cargo and git writes to `.git` need the sandbox disabled (`~/.cargo` is not writable inside it).

## Architecture

No daemon. Processes share `.herd/herd.db` (SQLite, WAL) and files under `.herd/runs/<run-id>/` (`transcript.jsonl`, `diff.patch`, `verify.json`):

- `herd <cmd>` — short-lived CLI; reads/writes DB, spawns supervisors.
- `herd __supervise <run-id>` — detached (setsid) per run; owns the agent process group and its stdin/stdout, speaks each CLI's approval protocol directly, brokers decisions by polling the DB, runs verify, writes a heartbeat every 5 s.
- `herd __mcp --run <run-id>` — *(planned, M3)* stdio MCP server exposing only `ask_user`, for agents without a native ask channel (currently agy). **One-way**: it can only create requests and read answers for its own run (per-run token via env).

Implemented behavior worth knowing before changing it:

- `.herd/` lives in the **main** repo (found via `git rev-parse --git-common-dir`, so running from inside a linked worktree still works) and contains a `.gitignore` of `*`. Read-only commands (`status`, `logs`) never create state.
- Transcript lines are JSONL `{"t_ms","stream","line"}`; `diff.patch` is byte-exact (`herd_git::worktree_diff` returns `Vec<u8>`, run with `LC_ALL=C` and config-independent diff flags).
- A run is reaped as `SupervisorLost` only when its heartbeat is > 30 s old **and** the supervisor PID is dead; a run recorded under a different `boot_id` is treated as dead and never signalled (PID reuse after reboot). `abort` = SIGTERM to the agent process group, 10 s, SIGKILL, 5 s.
- `clean` removes worktrees of `Aborted` runs and of the unpicked runs of `Picked`/`Merged` tasks; branches are kept.
- herd's own git writes (end-of-run and manual-changes commits, rebase, fast-forward, branch delete) run with `-c core.hooksPath=/dev/null` (commits also `--no-verify`) and `LC_ALL=C`: hooks are repo-shared and an agent may have changed them.
- `merge`: `Picked` task → strategy must be `rebase` → list (sanitised) and commit leftover worktree changes (incl. files verify left behind; the prompt mentions them) → rebase herd's branch onto main (conflict: abort, `conflict = true`, stays `Picked`) → verify into `runs/<run>/verify-merge.json` → confirm (`--yes`, or a `[y/N]` on a TTY; neither → refuse up front) → fast-forward main (`merge --ff-only` if main is checked out in the main tree, refused when it has uncommitted tracked changes; else `fetch . <sha>:<main>`), to exactly the confirmed sha and refused if the branch moved since → `Merged` (store guards: picked only from Ready|Picked, merged only from Picked). Any failure before the fast-forward leaves main and the main working tree untouched.
- Store: SQLite WAL, `busy_timeout` 10 s, writes in `BEGIN IMMEDIATE`; migrations in `crates/herd-store/migrations/`. Task state is recomputed from runs only while the task is pending/running/ready.
- **Queue (M2):** `task add`, `plan`, `plan approve`, `merge` (after merged), each supervisor just before it exits, and `herd dispatch` call `dispatch`, which runs `Store::claim` — an atomic snapshot-and-claim (BEGIN IMMEDIATE) that applies `schedule::select`, so concurrent dispatchers never start a task twice or exceed `max_parallel` / profile `max_concurrent`. `herd status` only reads (`waiting_reasons`) and never starts runs. FIFO by task number: a task waiting for `max_parallel` holds back later ones; waiting for a dependency, scope overlap, a busy or unusable profile does not. A fan-out task starts only when every agent fits. A task with `depends_on` starts only when **all** parents are `Merged` (worktree cut from `main` then); a `Discarded`/never-merged parent leaves it waiting forever, with the reason in `status`. Empty `scope` = whole repo (a behaviour change from M1: two scope-less `task add` now wait for each other; use `--scope` or `--allow-overlap`); scopes compare by path components; `allow_overlap` on either task skips the check.
- `task add` / `plan approve` refuse (before creating anything) unknown profiles, duplicate agents, a task needing more agents than `max_parallel`, kinds not implemented yet (codex/local/antigravity), and profiles marked `unsafe-auto-approve` / `needs-login`; a `cooldown` profile queues (nothing wakes the queue when the cooldown ends: it starts at the next dispatch event, e.g. `herd dispatch`). A run started by the queue inherits the starting process's environment (through the allow-list): the supervisor of another run or `merge`, not the shell that ran `task add`.
- **Planner:** `herd plan` creates a plan plus a task of kind `planner` (`allow_overlap`, no commit/diff/verify; `compare|diff|pick|merge` refuse it) running in its own worktree. The planner writes `HERD_PLAN.toml`; herd copies it (never following a symlink, ≤ 1 MiB, UTF-8) to `.herd/plans/<plan>.toml`, then removes the planner worktree and branch. On failure, abort, lost supervisor, or a missing/bad file the plan still becomes `Draft` with a commented skeleton naming the reason. Plan text printed by herd is sanitised. `plan approve` (refuses when `HERD_RUN_ID` is set, checked first) lists all validation errors and creates nothing if any; plan/task verify commands are **added** to `[verify].commands` (effective list = herd.toml commands in order, then task commands not already present verbatim; `None` and `[]` both mean just herd.toml; applies to the end-of-run verify and merge's re-verify via `task_verify`), and those not verbatim in `[verify].commands` need confirmation (`[y/N]` on a TTY or `--yes`). herd never approves plans, creates tasks from agent output, or merges to unblock children. Recommend `herd profile check` before `plan approve`: queued runs may start while the user is away.
- **End-of-turn question (claude):** if the last non-empty line of a `result` (trailing whitespace and `*_"` `` ` `` `)` stripped) ends in `?`/`？`, `drive` creates a `question` request (last paragraph, ≤ 2000 chars) and continues the **same process** with the answer as a new `user` message (no `--resume`). One such question pending at a time; deny/expiry ends the run with the last result; `profile check` never waits on it.
- **`answer --all`:** request must belong to a plan (error before deciding, request stays pending). Notes go to unfinished (`Starting|Running|Waiting`) `claude` runs of the plan except the asking run; `exec` runs are counted as skipped. Notes are delivered only between turns: one arriving mid-turn is buffered and sent, combined into one `user` message, when the current turn's `result` arrives (then herd waits for one more `result`); during an end-of-turn question wait it is sent at once.
- Profile `config_dir`/`home` must be absolute (no `~`); claude requires `config_dir`, codex/local require `home`. `worktree_root` must be relative with no `..`.

Entities: Plan (`Drafting → Draft → Approved|Rejected`; file `.herd/plans/<plan>.toml`), Task (kind `work` or `planner`; `Pending → Running → Ready → Picked → Merged`, plus `Discarded`, `Blocked`), Run = task × profile (`Starting → Running ⇄ Waiting → Verifying → Done{pass|fail}` or `Failed{kind}`/`Aborted`; worktree `.herd/worktrees/<task>-<profile>`, branch `herd/<task>/<profile>`), Request (`command | file_change | permission | question | notice`).

Crates today: `herd-core` (config, ids, states, requests, env allow-list), `herd-store` (`sqlx` SQLite), `herd-git` (shells out to `git`: worktrees, diff, commit, rebase, fast-forward), `herd-adapters` (`claude` stream-json protocol), `herd-approvals` (auto-approve policy, store-backed broker), `herd-verify` (runs `[verify].commands`), `herd-cli` (`clap`; `lib.rs` holds the logic, `main.rs` is thin; integration tests in `crates/herd-cli/tests/` use a fake CLI fixture and `tests/common/mod.rs`). `herd-core` also holds plan parsing/validation (`plan.rs`) and the pure scheduler (`schedule.rs`); `herd-cli` has `plan.rs`, `planner.rs`, `dispatch.rs`, `inbox.rs`. Still planned: codex/antigravity/local adapters. Dependencies: `libc` for process groups/signals (not `nix`), no `tracing` yet.

### Adapter specifics

- `claude` (verified in M-1): SDK-host mode — `claude -p --input-format stream-json --output-format stream-json --verbose --permission-prompt-tool stdio --permission-mode acceptEdits --setting-sources project,local --strict-mcp-config --settings '{"sandbox":{"autoAllowBashIfSandboxed":false}}'`. Send `control_request{initialize}` then a `user` message on stdin; answer `control_request{can_use_tool}` with `control_response` (`allow` + `updatedInput` / `deny` + `message`). Questions arrive as `can_use_tool` for `AskUserQuestion`, answered via `updatedInput.answers`. No MCP for Claude (managed policy can block custom MCP servers). Isolation via `CLAUDE_CONFIG_DIR`.
- `antigravity` (verified in M-1): `agy acp` (Agent Client Protocol over stdio), **not** `agy -p`. `initialize` → `session/new {cwd: worktree, mcpServers: [herd __mcp]}` → `session/prompt`; answer `session/request_permission` with `{"outcome":{"outcome":"selected","optionId":…}}`. agy asks permission for every action incl. MCP calls — auto-approve calls to herd's own `ask_user`, auto-approve `kind: edit` when all `locations` are inside the worktree. agy loads the user's global MCP servers too → isolate config (`--app-data-dir`/`--gemini-dir`, unverified); until then one profile per OS user and other MCP calls always go to the user.
- `codex` (docs only, not installed): `codex app-server` (JSON-RPC stdio), **not** `codex exec` — exec rejects all approval requests when non-interactive. Map `item/commandExecution/requestApproval`, `item/fileChange/requestApproval`, `item/tool/requestUserInput` to the inbox (`accept`/`decline`/`cancel`). Never handle `account/chatgptAuthTokens/refresh`. Isolation via `CODEX_HOME`.
- `local`: the `codex` adapter with a separate `CODEX_HOME` configuring a local provider (`ollama`/`lmstudio`, or `[model_providers.<name>]` with `base_url`).
- Adapters check `--version`/required flags at startup; missing → profile `unsupported`.
- Blocking is the primary approval model (Claude never times out; agy verified ≥ 15 min). Adapters whose CLI times out sooner than `approval_timeout` use park-and-resume (`blocking_approval = false`).
- **User config can silently auto-approve on herd's behalf** (seen in M-1: Claude `defaultMode: auto`, a user `PreToolUse` hook returning allow, sandbox auto-allow). Never trust flags alone: `herd profile check` must run a probe that herd answers with deny and mark the profile `unsafe-auto-approve` if no approval request arrives.

### Approval rules

- Auto-approved: file edits inside the run's worktree, except any path with a `.git` or `.claude` component (case-insensitive, raw or after symlink resolution); commands matching profile `auto_approve` argv-prefixes. Never auto-approve commands containing `; && || | \` $( > <` or invoking `herd`. Path rules cover edit requests only, not what an approved command's code writes.
- Pending requests expire (deny) after `approval_timeout` (default 30 min).
- `herd approve/deny/answer` refuse to run when `HERD_RUN_ID` is set and require a TTY (an agent with a pty can bypass this via `env -u HERD_RUN_ID`; design limit). `herd show <id>` prints one request in full, read-only. Agent text is sanitised before printing (control chars and Unicode format chars → U+FFFD).
- herd's own git calls on a run worktree use an explicit `GIT_DIR`/`GIT_WORK_TREE` (git dir looked up from the main repo's `<common-dir>/worktrees/`, never the worktree's `.git` file), `core.fsmonitor=false`, scrubbed `GIT_*` env, and commit only when HEAD is `refs/heads/herd/<task>/<profile>`.
- Plan-supplied verify commands not in `herd.toml` need explicit user confirmation at `plan approve`.

## Design invariants (do not violate)

- herd never reads, stores, forwards or refreshes CLI OAuth tokens; it stores only config-dir paths.
- Agents never write to the main working tree.
- No consequential decision without the user: merge, reassign, commands outside allow-lists.
- Never use `--dangerously-skip-permissions` or equivalent approval bypasses.
- Env vars passed to agents/verify go through an allow-list; `~/.herd/profiles/` is `0700`.
- No rotating accounts of the same provider to evade rate limits. Non-goals: GUI/kanban/IDE, sharing subscriptions.
