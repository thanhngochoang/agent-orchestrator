# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project state

`herd` is a Rust tool that coordinates several AI coding agents (Claude Code, Codex, Antigravity CLI `agy`, local models via an existing agent CLI) on **one repo**, each run in its own git worktree. The project is **documentation-first**: no code exists yet. Specs are in Vietnamese:

- `docs/superpowers/specs/2026-12-11-herd-redesign-design.md` — **approved design, the source of truth**. Sections marked "quyết định của người viết" are the designer's calls, not user decisions.
- `README.md` — user-facing summary of that design.

- `docs/PLAN.md` — M-1 survey results (real CLI behavior). Fixtures for adapter/`classify_failure` tests are in `docs/m1/fixtures/`; the Python scripts that produced them (useful to re-probe a new CLI version) are in `docs/m1/probes/`.

When code, README and the design doc diverge, flag it rather than silently picking one.

## Core idea: herd coordinates, the user decides

A planner agent (default Claude) drafts a plan → user edits/approves → herd dispatches tasks, each to one agent or fanned out to several → agents ask questions / request permissions through a **shared approval inbox** while running → herd runs verify in each worktree → user compares **test results + diff**, picks one, confirms merge. herd never auto-merges, auto-reviews, auto-reassigns on quota, or runs its own agent loop.

## Commands (planned)

Rust stable, edition 2024, Cargo workspace. Verify gate (also the default `[verify]` in `herd.toml`):

```bash
cargo build --all-targets
cargo test
cargo clippy -- -D warnings
```

Single test: `cargo test -p <crate> <test_name>`. Install: `cargo install --path crates/herd-cli`.

## Planned architecture

No daemon. Processes share `.herd/herd.db` (SQLite, WAL) and files under `.herd/runs/<run-id>/` (`transcript.jsonl`, `diff.patch`, `verify.json`):

- `herd <cmd>` — short-lived CLI; reads/writes DB, spawns supervisors.
- `herd __supervise <run-id>` — detached (setsid) per run; owns the agent process group and its stdin/stdout, speaks each CLI's approval protocol directly, brokers decisions by polling the DB, runs verify, writes a heartbeat every 5 s.
- `herd __mcp --run <run-id>` — stdio MCP server exposing only `ask_user`, for agents without a native ask channel (currently agy). **One-way**: it can only create requests and read answers for its own run (per-run token via env).

Entities: Plan (`Drafting → Draft → Approved|Rejected`), Task (`Pending → Running → Ready → Picked → Merged`, plus `Discarded`, `Blocked`), Run = task × profile (`Starting → Running ⇄ Waiting → Verifying → Done{pass|fail}` or `Failed{kind}`/`Aborted`; worktree `.herd/worktrees/<task>-<profile>`, branch `herd/<task>/<profile>`), Request (`command | file_change | permission | question | notice`).

Planned crates: `herd-core`, `herd-git` (shells out to `git`), `herd-adapters/{claude,codex,antigravity,local}`, `herd-approvals`, `herd-verify`, `herd-store` (`sqlx`), `herd-cli` (`clap`).

### Adapter specifics

- `claude` (verified in M-1): SDK-host mode — `claude -p --input-format stream-json --output-format stream-json --verbose --permission-prompt-tool stdio --permission-mode acceptEdits --setting-sources project,local --strict-mcp-config --settings '{"sandbox":{"autoAllowBashIfSandboxed":false}}'`. Send `control_request{initialize}` then a `user` message on stdin; answer `control_request{can_use_tool}` with `control_response` (`allow` + `updatedInput` / `deny` + `message`). Questions arrive as `can_use_tool` for `AskUserQuestion`, answered via `updatedInput.answers`. No MCP for Claude (managed policy can block custom MCP servers). Isolation via `CLAUDE_CONFIG_DIR`.
- `antigravity` (verified in M-1): `agy acp` (Agent Client Protocol over stdio), **not** `agy -p`. `initialize` → `session/new {cwd: worktree, mcpServers: [herd __mcp]}` → `session/prompt`; answer `session/request_permission` with `{"outcome":{"outcome":"selected","optionId":…}}`. agy asks permission for every action incl. MCP calls — auto-approve calls to herd's own `ask_user`, auto-approve `kind: edit` when all `locations` are inside the worktree. agy loads the user's global MCP servers too → isolate config (`--app-data-dir`/`--gemini-dir`, unverified); until then one profile per OS user and other MCP calls always go to the user.
- `codex` (docs only, not installed): `codex app-server` (JSON-RPC stdio), **not** `codex exec` — exec rejects all approval requests when non-interactive. Map `item/commandExecution/requestApproval`, `item/fileChange/requestApproval`, `item/tool/requestUserInput` to the inbox (`accept`/`decline`/`cancel`). Never handle `account/chatgptAuthTokens/refresh`. Isolation via `CODEX_HOME`.
- `local`: the `codex` adapter with a separate `CODEX_HOME` configuring a local provider (`ollama`/`lmstudio`, or `[model_providers.<name>]` with `base_url`).
- Adapters check `--version`/required flags at startup; missing → profile `unsupported`.
- Blocking is the primary approval model (Claude never times out; agy verified ≥ 15 min). Adapters whose CLI times out sooner than `approval_timeout` use park-and-resume (`blocking_approval = false`).
- **User config can silently auto-approve on herd's behalf** (seen in M-1: Claude `defaultMode: auto`, a user `PreToolUse` hook returning allow, sandbox auto-allow). Never trust flags alone: `herd profile check` must run a probe that herd answers with deny and mark the profile `unsafe-auto-approve` if no approval request arrives.

### Approval rules

- Auto-approved: file edits inside the run's worktree; commands matching profile `auto_approve` argv-prefixes. Never auto-approve commands containing `; && || | \` $( > <` or invoking `herd`.
- Pending requests expire (deny) after `approval_timeout` (default 30 min).
- `herd approve/deny/answer` refuse to run when `HERD_RUN_ID` is set and require a TTY.
- Plan-supplied verify commands not in `herd.toml` need explicit user confirmation at `plan approve`.

## Design invariants (do not violate)

- herd never reads, stores, forwards or refreshes CLI OAuth tokens; it stores only config-dir paths.
- Agents never write to the main working tree.
- No consequential decision without the user: merge, reassign, commands outside allow-lists.
- Never use `--dangerously-skip-permissions` or equivalent approval bypasses.
- Env vars passed to agents/verify go through an allow-list; `~/.herd/profiles/` is `0700`.
- No rotating accounts of the same provider to evade rate limits. Non-goals: GUI/kanban/IDE, sharing subscriptions.
