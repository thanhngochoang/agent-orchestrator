# M6: manual acceptance of `herd resume` and park

Not yet run against real CLIs. Record results in `docs/PLAN.md`. Use a throwaway repo and profiles that passed `herd profile check`.

## A. `herd resume` (once per CLI: claude, antigravity, codex, local)

Claude: `--resume <id>` in SDK stream-json mode. codex/local: `thread/resume`. agy: `session/load` (needs the agent's `loadSession` capability; without it the run fails).

1. `herd task add "Create notes.txt containing the word alpha, then wait for my follow-up" --agents <profile>` (a prompt that makes the agent remember something).
2. `herd status`: wait until the run is `running`. Note the supervisor pid (`ps` for `herd __supervise <run-id>`, or the runs table in `.herd/herd.db`).
3. `kill -9 <supervisor_pid>`. The agent process group may keep running for a moment; herd's reap SIGKILLs a leftover group.
4. Wait for `herd status` to show the run as `supervisor-lost` (heartbeat older than 30 s and the supervisor dead). It should print `herd resume <task> --agent <profile>`.
5. `herd resume <task> --agent <profile>`. Expect `resumed <run> (<task>, <profile>)`. If it says `the agent of <run> is still running (process group <pg>); try again later`, wait and retry; herd never signals that group.
6. Check:
   - the agent remembers the context (ask via the task or look at its first turn: it should continue, not start over; `notes.txt` is still there);
   - `.herd/runs/<run>/transcript.jsonl` has a `"stream":"herd"` line `resumed (session …, resume 1)` and the old lines are still present;
   - the run is not re-reaped right after `resume` (heartbeat fresh);
   - agy: the MCP server name (`herd-<8 hex>`) differs from the first start and `ask_user` still works.
7. Unknown session: edit `runs.session_id` in `.herd/herd.db` to a bogus id on a second lost run and `herd resume`. Expect the run to fail within one turn (`unknown`), and `herd reassign` to work afterwards.
8. Refusals: `herd resume` on a task with no lost run, on an `exec` profile, with the worktree removed, and with `HERD_RUN_ID` set must each print the message in `crates/herd-cli/src/resume.rs`.

## B. Park (`blocking_approval = false`)

1. In `herd.toml` set `blocking_approval = false` on the profile (not an `exec` profile).
2. Run a task whose prompt needs a command that is not in `auto_approve` (for example "run `date > out.txt`").
3. `herd watch`: a COMMAND request appears. Do not answer for a while (longer than the CLI's own approval timeout, if you know it).
4. Check the CLI received a denial containing `end your turn now` (transcript) and ended its turn instead of retrying or working around it. Record how each CLI reacts; this is the unverified part.
5. `herd approve <id>`. The next turn must start with `herd: decisions on your earlier requests:` and a line `approved. Do it now; the same request will be allowed once.`; the CLI runs the command and it is allowed once (claude: same `detail`).
6. Repeat with `herd deny <id> "no"`: the next turn says `denied: no` and the command does not run.
7. codex/local: expect the re-asked command to carry a different item id, so the grant does not match and the ask is parked again. Record whether the agent still makes progress.
8. `herd profile check <profile>` still works for a `blocking_approval = false` profile (always runs blocking).
