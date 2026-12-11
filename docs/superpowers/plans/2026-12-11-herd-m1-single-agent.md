# herd M1 — Một agent / task: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Chạy được một task bằng Claude Code thật. Trong lúc chạy, agent hỏi và xin quyền qua hộp duyệt (`watch` / `approvals` / `approve` / `deny` / `answer`). Khi agent xong, herd chạy verify. Người dùng xem `compare` / `diff`, `pick` một bản rồi `merge` (rebase, verify lại, hỏi xác nhận, fast-forward). `profile check` có thêm lượt thử trả deny để phát hiện cấu hình tự duyệt.

**Architecture:** Thêm 3 crate:
- `herd-adapters`: giao thức stream-json của Claude và vòng `drive` thuần, không spawn process.
- `herd-approvals`: chính sách tự duyệt và `StoreBroker`, nơi tạo request trong DB và poll chờ quyết định.
- `herd-verify`: chạy lệnh verify và ghi `verify.json`.

Kiểu miền của request và trait `Broker` nằm trong `herd-core`, nên adapter không phụ thuộc vào store. Supervisor của M0 giữ nguyên khung (heartbeat, process group, transcript, diff) và có thêm nhánh `claude` cùng pha verify. Lệnh mới nằm trong `herd-cli`.

**Tech Stack:** M0 (Rust 1.98, edition 2024, `tokio`, `sqlx` sqlite, `clap`, `libc`), cộng `shell-words` để tách argv.

**Spec:** `docs/superpowers/specs/2026-12-11-herd-redesign-design.md` (§5.1, 5.3–5.7). Đọc cùng `docs/PLAN.md` (giao thức Claude đã chạy thử) và fixture trong `docs/m1/fixtures/claude/`.

## Global Constraints

- Mọi task phải qua cả ba lệnh: `cargo build --all-targets`, `cargo test`, `cargo clippy --all-targets -- -D warnings`.
- Mọi bất biến trong `CLAUDE.md` vẫn áp dụng: không đụng token, agent không ghi vào working tree chính, không cờ bỏ qua duyệt, env theo allow-list.
- Argv của Claude, đúng thứ tự này: `<binary> -p --input-format stream-json --output-format stream-json --verbose --permission-prompt-tool stdio --permission-mode acceptEdits --setting-sources project,local --strict-mcp-config --settings {"sandbox":{"autoAllowBashIfSandboxed":false}}`, rồi `--model <m>` nếu profile có `model`. `<binary>` = `profile.binary` hoặc `claude`. Env thêm `CLAUDE_CONFIG_DIR=<profile.config_dir>`.
- Giao thức Claude:
  - stdin: gửi `{"type":"control_request","request_id":"herd-init","request":{"subtype":"initialize"}}`, rồi `{"type":"user","message":{"role":"user","content":<prompt>}}`.
  - Trả lời `can_use_tool` bằng `{"type":"control_response","response":{"subtype":"success","request_id":…,"response":{"behavior":"allow","updatedInput":…}}}` hoặc `{"behavior":"deny","message":…}`.
  - `control_request` loại khác: trả `{"subtype":"error","request_id":…,"error":"unsupported by herd"}`.
  - Câu hỏi `AskUserQuestion`: `updatedInput` = input gốc cộng `"answers": {<question>: <text>}`.
  - Nhận `{"type":"result"}` thì đóng stdin.
- Prompt gửi cho Claude = prompt của task + `PROMPT_SUFFIX`. Chuỗi đúng nguyên văn: `"\n\n---\nYou are running under herd. If you are missing information you need, ask the user with the AskUserQuestion tool instead of guessing. Only change files inside the current working directory."`
- Tự duyệt (§5.4):
  - Lệnh: chỉ `kind = command` khớp argv-prefix trong `auto_approve`, so theo token sau khi tách bằng `shell-words`. Không bao giờ tự duyệt khi chuỗi chứa `;`, `&&`, `||`, `|`, `` ` ``, `$(`, `>`, `<`, khi tách lỗi, hoặc khi có token mà basename là `herd`.
  - Sửa file: `kind = file_change` được tự duyệt khi mọi path nằm trong worktree.
  - Mọi thứ khác thành request `pending`.
- `approval_timeout` mặc định 30 phút. Hết hạn thì request chuyển `expired`, agent nhận deny với message đúng nguyên văn `timed out waiting for the user`. Broker poll DB mỗi **500 ms**. Broker lỗi nội bộ thì luôn trả deny (fail closed).
- `herd approve/deny/answer` từ chối chạy khi có `HERD_RUN_ID` (kiểm tra trước) hoặc khi stdin không phải TTY. Env của agent và của verify luôn có `HERD_RUN_ID`.
- Verify:
  - Từng lệnh trong `[verify].commands` chạy bằng `sh -c` trong worktree, mỗi lệnh một process group, env theo allow-list.
  - `verify.timeout` (mặc định 15 phút) là tổng cho mọi lệnh. Dừng ở lệnh fail đầu tiên; các lệnh sau ghi `skipped`.
  - Danh sách rỗng thì `Done{verify_passed: None}`.
- Commit do chính herd tạo (cuối run và khi merge) chạy `git -c core.hooksPath=/dev/null commit --no-verify` với identity git của người dùng. Lý do: agent có thể đã đổi hook hoặc config của repo, và herd không được chạy code đó.
- Merge (§5.7): M1 chỉ làm `strategy = "rebase"`. Các strategy khác báo lỗi `merge strategy "<s>" is not implemented yet`. Luôn hỏi xác nhận trước khi đổi `main`; `--yes` thay cho câu hỏi, còn không có TTY mà cũng không có `--yes` thì từ chối.
- Quyết định của plan (spec không nói; reviewer không coi là lỗi):
  - Hoãn sang M2/M3: cơ chế dự phòng "output cuối là câu hỏi thì resume" (`--resume`); `answer --all` (cần plan, M2); `herd __mcp` (chỉ agy, M3); `reassign` (M3).
  - Một câu trả lời áp cho mọi câu hỏi trong cùng một request `AskUserQuestion`.
  - `control_cancel_request` hoặc bất kỳ `control_request` lạ: trả lỗi `unsupported` và giữ run chạy. Request đã tạo trong DB thì để tự hết hạn.
  - `compare` dùng cột `#1 #2 …` kèm chú thích tên lệnh, không đếm số test.
  - `pick` một run có verify fail phải thêm `--force`.
  - `exec` vẫn nhận prompt qua `HERD_PROMPT`, vì nó chỉ là test double; `claude` nhận prompt qua stdin.
  - Nhãn trong CLI bằng tiếng Anh, khớp CLI hiện có: `COMMAND`, `FILE`, `PERMISSION`, `QUESTION`, `NOTICE`.

## Review Focus

1. **Path thoát khỏi worktree.** Gồm `../x`, path tuyệt đối ngoài worktree, symlink trong worktree trỏ ra ngoài, và path tới file chưa tồn tại dưới thư mục là symlink. Không trường hợp nào được tự duyệt. (Task 3)
2. **Lệnh giả dạng prefix hợp lệ.** Gồm `cargo test; rm -rf ~`, `cargo test $(x)`, `cargo testx`, `cargo  test` (2 dấu cách: vẫn khớp vì so theo token), quote không đóng, `./herd approve 3`, `env herd approve 3`. Chỉ trường hợp khớp đúng theo token mới được tự duyệt. (Task 3)
3. **Hai quyết định đua nhau hoặc duyệt sau khi hết hạn.** Đúng một quyết định thắng. Lệnh thua báo `request #N is already <state>` và exit ≠ 0. (Task 2, Task 7)
4. **Supervisor chết khi đang có request pending.** `herd status` chuyển run sang `Failed{SupervisorLost}` và request sang `expired`. `approve` sau đó bị từ chối. (Task 2, Task 6)
5. **Claude in dòng hỏng, `control_request` lạ, hoặc thoát mà không có `result`.** Dòng hỏng được ghi transcript và bỏ qua. Request lạ nhận lỗi `unsupported`. Thiếu `result` thì run thành `Failed(TaskFailed)` khi exit ≠ 0, `Failed(Unknown)` khi exit 0; không bao giờ treo. (Task 4, Task 6)

---

## File Structure

```
crates/herd-core/src/request.rs        # RequestKind, RequestState, Ask, Decision, trait Broker, ProfileStatus
crates/herd-store/migrations/0003_requests.sql
crates/herd-store/src/lib.rs           # + requests, profile_status, picked_run/conflict
crates/herd-approvals/src/lib.rs       # pub mod policy; pub mod broker;
crates/herd-approvals/src/policy.rs    # command_matches, path_inside, Policy
crates/herd-approvals/src/broker.rs    # StoreBroker
crates/herd-adapters/src/lib.rs        # pub mod claude;
crates/herd-adapters/src/claude.rs     # argv/env, message builders, parse, ask_for, drive, classify_failure
crates/herd-verify/src/lib.rs          # run_verify, VerifyReport
crates/herd-git/src/lib.rs             # + commit_all, rebase, fast_forward, delete_branch, branch_head
crates/herd-cli/src/supervisor.rs      # + nhánh claude, pha verify
crates/herd-cli/src/inbox.rs           # approvals, approve/deny/answer, watch
crates/herd-cli/src/probe.rs           # lượt thử deny cho profile check
crates/herd-cli/src/review.rs          # compare, diff, pick
crates/herd-cli/src/merge.rs           # merge
crates/herd-cli/tests/{inbox,claude_run,review,merge}.rs
crates/herd-cli/tests/common/mod.rs    # + fake_claude_profile
```

---

### Task 1: Dọn các việc dời từ M0

**Files:**
- Modify: `crates/herd-cli/src/boot.rs`, `crates/herd-cli/src/check.rs` (`run_probe`), `crates/herd-cli/src/supervisor.rs` (`spawn_supervisor_with_exe`, phần diff), `crates/herd-cli/src/profile.rs` (ghi `herd.toml`), `crates/herd-store/src/lib.rs` (`Store::open`), `crates/herd-cli/src/task.rs` (`logs`), `crates/herd-cli/tests/check.rs` (`fake_cli`), `crates/herd-cli/tests/common/mod.rs`
- Test: các file test trên, cùng `crates/herd-cli/tests/supervisor.rs`

**Interfaces:**
- Produces: `boot::current_boot_id()` có định dạng `bsu:<uuid>` trên macOS. File `runs/<run>/diff.error` chứa lý do khi không tính được diff (Task 9 đọc file này). Hằng `pub const DIFF_ERROR: &str = "diff.error"` trong `supervisor.rs`. `common::write_executable(path: &Path, body: &str)` (ghi file tạm, chmod 755, rồi rename).

- [ ] **Step 1: Viết test fail**
  - `boot.rs` mod tests:
    - Định dạng: `#[cfg(target_os="macos")] fn boot_id_uses_session_uuid() { assert!(current_boot_id().unwrap().starts_with("bsu:")) }`.
    - Bản ghi cũ được coi là "không biết": `fn legacy_boottime_record_is_unknown_not_previous() { assert!(!is_previous_boot(Some("boottime:1"))) }`. Riêng macOS: khi id hiện tại là `bsu:`, so một bản ghi `boottime:` thì kết quả là không biết.
    - Giữ nguyên test `current_boot_id_is_known_and_stable`: `"some-other-boot"` vẫn là boot trước.
  - `tests/supervisor.rs::diff_failure_leaves_marker`: profile exec với argv `["sh","-c","rm .git"]`. Sau khi run kết thúc, `diff.error` tồn tại và không rỗng, `diff.patch` không tồn tại, và trạng thái run vẫn là `Done{verify_passed: None}`.
  - `tests/supervisor.rs::finished_supervisor_is_reaped`: gọi `spawn_supervisor_with_exe` từ chính tiến trình test (một tiến trình sống lâu). Chờ run vào trạng thái kết thúc, rồi tối đa 2 s cho tới khi `libc::kill(pid, 0)` trả `-1` với `ESRCH`. Nếu tiến trình còn là zombie thì `kill` vẫn thành công, và test fail.
  - `tests/check.rs::probe_returns_when_grandchild_holds_pipe`: fake CLI `--version` chạy `sleep 30 &` rồi in `1.0` và exit 0. `check_profile` phải trả về trong < 15 s.
  - `tests/profile.rs::add_leaves_no_temp_files`: sau `profile add`, thư mục repo không có file nào bắt đầu bằng `herd.toml.` ngoài chính `herd.toml`.
- [ ] **Step 2: Chạy `cargo test -p herd-cli` và `cargo test -p herd-cli --lib boot`.** Kết quả mong đợi: các test mới fail.
- [ ] **Step 3: Implement**
  - `boot.rs`: trên macOS đọc `sysctlbyname("kern.bootsessionuuid")` (chuỗi) thành `bsu:<uuid>`. `same_boot(a, b)`: hai giá trị `boottime:` thì so có slack như cũ; một bên `boottime:` và một bên `bsu:` thì coi là cùng boot (không biết, nên không quyết định gì); còn lại so `a == b`.
  - `run_probe`: hai luồng đọc gửi kết quả qua `std::sync::mpsc`. Nhận bằng `recv_timeout(PROBE_TIMEOUT − elapsed)`; hết hạn thì trả `None` và không join.
  - `spawn_supervisor_with_exe`: sau `spawn`, chuyển `child` vào một `std::thread` gọi `child.wait()`, để tiến trình sống lâu không giữ zombie.
  - Phần diff trong `monitor`: khi lỗi thì ghi `diff.error` (nội dung = lỗi, một dòng) cạnh `supervisor.log`.
  - Ghi `herd.toml`: ghi vào `herd.toml.tmp-<pid>` cùng thư mục, rồi `std::fs::rename`.
  - `Store::open`: thay giới hạn 100 lần thử bằng tổng thời gian ≤ **30 s** (`Instant`).
  - `logs`: lỗi `BrokenPipe` khi ghi stdout là kết thúc bình thường (exit 0).
  - `fake_cli` trong test và mọi chỗ test tạo script: dùng `common::write_executable`, ghi tạm rồi rename để tránh `ETXTBSY`.
- [ ] **Step 4: Chạy cả ba lệnh của gate.** Kết quả mong đợi: PASS.
- [ ] **Step 5: Commit** `fix: M0 follow-ups (boot session uuid, probe deadline, reap supervisors, diff marker, atomic config write)`

---

### Task 2: Mô hình request + store

**Files:**
- Create: `crates/herd-core/src/request.rs`, `crates/herd-store/migrations/0003_requests.sql`
- Modify: `crates/herd-core/src/lib.rs`, `crates/herd-core/Cargo.toml` (`serde_json`), `crates/herd-store/src/lib.rs`, `crates/herd-cli/src/lifecycle.rs` (`reap_stale`)
- Test: `crates/herd-core/src/request.rs` (mod tests), `crates/herd-store/tests/store.rs`, `crates/herd-cli/tests/lifecycle.rs`

**Interfaces:**
- Produces (`herd_core::request`):
  - `pub enum RequestKind { Command, FileChange, Permission, Question, Notice }`. `as_str()` trả `command | file_change | permission | question | notice`; `label()` trả `COMMAND | FILE | PERMISSION | QUESTION | NOTICE`; `parse(&str) -> Option<Self>`.
  - `pub enum RequestState { Pending, Approved, Denied, Answered, Expired }`. `as_str()` cho giá trị lowercase; `parse` tương ứng.
  - `pub struct Ask { pub kind: RequestKind, pub summary: String, pub detail: serde_json::Value, pub command: Option<String>, pub paths: Vec<PathBuf> }`.
  - `pub enum Decision { Allow, Deny { message: String }, Answer { text: String } }`. Hằng `pub const EXPIRED_MESSAGE: &str = "timed out waiting for the user"`.
  - `pub trait Broker: Send + Sync + 'static { fn decide(&self, ask: Ask) -> impl Future<Output = Decision> + Send; }`.
  - `pub enum ProfileStatus { Ok, NeedsLogin, Cooldown { until_ms: i64 }, UnsafeAutoApprove }`, cùng `as_str()` = `ok | needs-login | cooldown | unsafe-auto-approve`. `usable(now_ms) -> bool` true với `Ok` và với `Cooldown` đã quá hạn.
- Produces (`herd_store`):
  - `pub struct RequestRecord { pub id: i64, pub run: RunId, pub kind: RequestKind, pub summary: String, pub detail: serde_json::Value, pub state: RequestState, pub answer: Option<String>, pub created_ms: i64, pub decided_ms: Option<i64> }`.
  - `create_request(&self, run: &RunId, ask: &Ask, now_ms: i64) -> Result<i64>`
  - `get_request(&self, id: i64) -> Result<Option<RequestRecord>>`
  - `list_requests(&self, state: Option<RequestState>, after_id: i64) -> Result<Vec<RequestRecord>>` (tăng dần theo id)
  - `decide_request(&self, id: i64, state: RequestState, answer: Option<&str>, now_ms: i64) -> Result<bool>`: một câu `UPDATE … WHERE id=? AND state='pending'`, trả `false` khi không còn pending.
  - `expire_pending_for_run(&self, run: &RunId, now_ms: i64) -> Result<u64>`
  - `sync_waiting(&self, run: &RunId) -> Result<()>`: trong `BEGIN IMMEDIATE`, nếu run có pending và đang `Running` thì chuyển sang `Waiting`; nếu không còn pending và đang `Waiting` thì về `Running`; còn lại không đổi.
  - `set_profile_status(&self, profile: &ProfileId, s: &ProfileStatus, reason: &str, now_ms: i64)`, `get_profile_status(&self, profile) -> Result<(ProfileStatus, String)>` (không có bản ghi thì là `(Ok, "")`).
  - `set_task_picked(&self, task: &TaskId, run: Option<&RunId>) -> Result<()>`: đặt `picked_run`, rồi đặt state `Picked` (hoặc `Ready` khi `None`).
  - `set_task_merged(&self, task) -> Result<()>`, `set_task_conflict(&self, task, bool)`.
  - `TaskRecord` có thêm `picked_run: Option<RunId>, conflict: bool`.

- [ ] **Step 1: Viết test fail**
  - `request.rs`:
    - `kinds_and_states_round_trip`: với mọi biến thể, `parse(as_str()) == Some(v)`; `parse("x") == None`.
    - `cooldown_usable_after_expiry`: `Cooldown{until_ms:100}.usable(99) == false`, `usable(100) == true`, `UnsafeAutoApprove.usable(i64::MAX) == false`.
  - `store.rs`:
    - `request_lifecycle`: tạo request cho một run, thấy `list_requests(Some(Pending), 0)` có đúng 1 phần tử với id đó. `decide_request(id, Approved, None, t)` trả `true`, gọi lần hai trả `false`. Đọc lại thấy `state == Approved`, `decided_ms == Some(t)`.
    - `concurrent_decisions_one_winner`: hai task tokio cùng `decide_request(Approved)` và `decide_request(Denied)` trên một id; đúng một lời gọi trả `true`.
    - `sync_waiting_toggles`: run `Running` + 1 pending, `sync_waiting` thì thành `Waiting`. Quyết định request đó rồi `sync_waiting` thì về `Running`. Run `Verifying` có pending thì `sync_waiting` không đổi gì.
    - `expire_pending_for_run_only_touches_that_run`.
    - `profile_status_default_and_set`.
    - `task_pick_and_merge`.
  - `lifecycle.rs::reap_expires_pending_requests`: một run có supervisor chết (heartbeat cũ, pid giả không còn) và có 1 request pending. Sau `herd status`, run là `Failed(SupervisorLost)` và request là `Expired`.
- [ ] **Step 2: Chạy `cargo test -p herd-core -p herd-store -p herd-cli`.** Kết quả mong đợi: FAIL (thiếu type/hàm).
- [ ] **Step 3: Implement.** Migration `0003_requests.sql`:

```sql
CREATE TABLE requests (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id     TEXT    NOT NULL REFERENCES runs(id),
    kind       TEXT    NOT NULL,
    summary    TEXT    NOT NULL,
    detail     TEXT    NOT NULL,          -- JSON
    state      TEXT    NOT NULL,
    answer     TEXT,
    created_ms INTEGER NOT NULL,
    decided_ms INTEGER
);
CREATE INDEX requests_pending_idx ON requests(run_id) WHERE state = 'pending';
CREATE TABLE profile_status (
    profile    TEXT    PRIMARY KEY,
    status     TEXT    NOT NULL,
    until_ms   INTEGER,
    reason     TEXT    NOT NULL,
    updated_ms INTEGER NOT NULL
);
ALTER TABLE tasks ADD COLUMN picked_run TEXT;
ALTER TABLE tasks ADD COLUMN conflict INTEGER NOT NULL DEFAULT 0;
```

  `reap_stale`: sau khi đánh dấu một run là `SupervisorLost` thì gọi `expire_pending_for_run`.
- [ ] **Step 4: Chạy cả ba lệnh của gate.** Kết quả mong đợi: PASS.
- [ ] **Step 5: Commit** `feat(store): approval requests, profile status, picked run`

---

### Task 3: `herd-approvals` — chính sách tự duyệt + `StoreBroker`

**Files:**
- Create: `crates/herd-approvals/{Cargo.toml,src/lib.rs,src/policy.rs,src/broker.rs}`. Workspace có thêm dependency `shell-words = "1"`.
- Test: `src/policy.rs` (mod tests), `crates/herd-approvals/tests/broker.rs`

**Interfaces:**
- Consumes: `Ask`, `Decision`, `Broker`, `EXPIRED_MESSAGE` (Task 2); các hàm request của `Store` (Task 2).
- Produces:
  - `policy::command_matches(command: &str, prefixes: &[String]) -> bool`
  - `policy::path_inside(root: &Path, path: &Path) -> bool`: path tương đối được tính từ `root`. Chuẩn hoá theo từ vựng (`..` không được thoát khỏi root), rồi `canonicalize` tổ tiên gần nhất đang tồn tại (so với `root` đã canonicalize), để symlink trỏ ra ngoài cho kết quả `false`.
  - `pub struct Policy { pub worktree: PathBuf, pub auto_approve: Vec<String> }`, `impl Policy { pub fn auto_allows(&self, ask: &Ask) -> bool }`. `Command` thì dùng `command_matches`. `FileChange` thì cần `paths` khác rỗng và mọi path qua `path_inside`. Các kind khác trả `false`.
  - `pub struct StoreBroker { … }` với `StoreBroker::new(store: Store, run: RunId, policy: Policy, timeout: Duration, note: Arc<dyn Fn(&str) + Send + Sync>) -> Self`, và `impl Broker for StoreBroker`. Hằng `POLL: Duration = 500 ms` (đặt được qua `with_poll(Duration)` cho test).
  - Hành vi của `decide`:
    - Nếu policy tự duyệt: gọi `note("auto-approved <kind>: <summary>")` rồi trả `Allow`.
    - Nếu không: `create_request`, `sync_waiting`, `note("request #<id> <kind>: <summary>")`. Sau đó poll cho tới khi request hết pending, hoặc tới khi `now − created ≥ timeout` thì `decide_request(Expired)`.
    - Map kết quả: `Approved` → `Allow`; `Denied` → `Deny{message: answer.unwrap_or("denied by the user")}`; `Answered` → `Answer{text}`; `Expired` → `Deny{EXPIRED_MESSAGE}`.
    - Cuối cùng gọi `sync_waiting`. Mọi lỗi store thì trả `Deny{"herd internal error: <e>"}`.

- [ ] **Step 1: Viết test fail**
  - `command_matching` với `prefixes = ["cargo test", "git diff"]`:
    - `true`: `"cargo test"`, `"cargo test -p x"`, `"cargo  test"`, `"git diff --stat"`.
    - `false`: `"cargo testx"`, `"cargo"`, `"cargo test; rm -rf ~"`, `"cargo test && x"`, `"cargo test | tee f"`, `` "cargo test `x`" ``, `"cargo test $(x)"`, `"cargo test > f"`, `"cargo test < f"`, `"cargo test 'unterminated"`, `""`.
    - Với `prefixes = ["herd"]`, `["./herd"]`, `["env"]`: `"herd approve 3"`, `"./herd approve 3"`, `"env herd approve 3"` đều `false`.
  - `path_rules` trong một tempdir `root`:
    - `true`: `root/a.txt` (chưa tồn tại), `a/b.txt` (tương đối), `root/sub/../a.txt`.
    - `false`: `root/../x`, `/etc/passwd`, `root/link/x` khi `root/link → /tmp`, và `root/link` (chính symlink trỏ ra ngoài).
  - `policy_kinds`: `Question`/`Permission` không bao giờ được tự duyệt; `FileChange` có `paths` rỗng cũng không.
  - `tests/broker.rs` dùng store thật trong tempdir, `with_poll(20ms)`:
    - `auto_allowed_creates_no_request`.
    - `approve_unblocks`: một task chờ `decide`; khi thấy request pending thì `decide_request(Approved)` → `decide` trả `Allow`, và run đi `Running → Waiting → Running`.
    - `deny_carries_reason`: deny kèm `"no"` → `Deny{message:"no"}`.
    - `answer_returns_text`.
    - `times_out_to_expired`: timeout 100 ms → `Deny{EXPIRED_MESSAGE}`, và request ở trạng thái `Expired`.
- [ ] **Step 2: Chạy `cargo test -p herd-approvals`.** Kết quả mong đợi: FAIL.
- [ ] **Step 3: Implement như phần Interfaces.** Kiểm tra ký tự cấm trên chuỗi thô trước khi tách argv. So prefix bằng cách tách cả prefix lẫn lệnh, rồi so các token đầu.
- [ ] **Step 4: Chạy cả ba lệnh của gate.** Kết quả mong đợi: PASS.
- [ ] **Step 5: Commit** `feat(approvals): auto-approve policy and store-backed broker`

---

### Task 4: `herd-adapters::claude` — giao thức + `drive`

**Files:**
- Create: `crates/herd-adapters/{Cargo.toml,src/lib.rs,src/claude.rs}`
- Test: `src/claude.rs` (mod tests). Fixture đọc từ `concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/m1/fixtures/claude/…")`.

**Interfaces:**
- Consumes: `Ask`, `Decision`, `Broker`, `RequestKind`, `FailureKind`.
- Produces (`herd_adapters::claude`):
  - `pub const PROMPT_SUFFIX: &str` (nguyên văn trong Global Constraints).
  - `pub fn argv(model: Option<&str>) -> Vec<String>`: các tham số sau binary, đúng thứ tự như Global Constraints.
  - `pub fn initialize_line() -> String`, `pub fn user_line(prompt: &str) -> String`: JSON một dòng, không có `\n`.
  - `pub enum Inbound { CanUseTool { request_id: String, tool_name: String, input: Value }, Control { request_id: String, subtype: String }, Result(ResultMsg), Other }`
  - `pub fn parse_line(line: &str) -> Inbound`: JSON hỏng hoặc thiếu trường thì trả `Other`.
  - `pub struct ResultMsg { pub is_error: bool, pub subtype: String, pub result: Option<String>, pub session_id: Option<String>, pub terminal_reason: Option<String> }`
  - `pub fn ask_for(tool_name: &str, input: &Value) -> Ask`:
    - `Bash` → `Command`, `command = input.command`, `summary` = lệnh.
    - `Write | Edit | MultiEdit | NotebookEdit` → `FileChange`, `paths = [file_path | notebook_path]`, `summary` = path.
    - `AskUserQuestion` → `Question`, `summary` = các `question` nối bằng `" / "`.
    - Còn lại → `Permission`, `summary = "<tool_name> <input JSON, cắt 200 ký tự>"`.
    - Mọi trường hợp: `detail = {"tool_name", "input"}`.
  - `pub fn response_line(request_id: &str, decision: &Decision, input: &Value) -> String` (theo Global Constraints). `Answer` gắn `answers` cho mọi câu hỏi trong `input.questions`; `Allow` giữ nguyên `updatedInput = input`.
  - `pub fn error_line(request_id: &str) -> String`.
  - `pub fn classify_failure(r: &ResultMsg) -> FailureKind`, áp theo thứ tự trên `result` (không phân biệt hoa thường):
    - có `failed to authenticate` hoặc `auth login` → `AuthExpired`;
    - có `usage limit` hoặc `rate limit` → `QuotaExhausted{retry_after_secs: None}`;
    - có `prompt is too long` hoặc `context window` → `ContextOverflow`;
    - `terminal_reason == "max_turns"` → `TaskFailed`;
    - còn lại → `Unknown`.
  - `pub enum Outcome { Result(ResultMsg), EndOfOutput }`
  - `pub async fn drive<B: Broker, W: AsyncWrite + Unpin + Send + 'static>(prompt: &str, lines: tokio::sync::mpsc::Receiver<String>, stdin: W, broker: Arc<B>, on_sent: impl Fn(&str) + Send + Sync + 'static) -> Outcome`. `prompt` đã gồm suffix (người gọi tự nối `PROMPT_SUFFIX`). Hành vi:
    - Gửi `initialize_line` rồi `user_line(prompt)` ngay khi được gọi.
    - Mỗi `CanUseTool` được xử lý trong một `tokio::spawn` riêng (có thể chồng nhau), ghi qua `Arc<tokio::sync::Mutex<W>>`.
    - `Control` → `error_line`.
    - Gặp `Result` → huỷ các task đang chờ, rồi trả `Outcome::Result`.
    - Kênh đóng → huỷ task, trả `EndOfOutput`.
    - Mỗi dòng gửi đi đều qua `on_sent`, để supervisor ghi transcript với `stream = "stdin"`.

- [ ] **Step 1: Viết test fail**
  - `argv_is_exact`: `argv(None)` khớp danh sách 15 phần tử trong Global Constraints; `argv(Some("opus"))` có thêm `["--model","opus"]` ở cuối.
  - `parses_fixtures`:
    - Phần tử 0 của `can_use_tool_bash_deny.json` → `CanUseTool{tool_name:"Bash"}`, và `ask_for` cho `Command` với `command == Some("python3 -c \"print(6*7)\"")`.
    - Phần tử cuối (result) có `is_error == false`.
    - `can_use_tool_ask_user_question.json` → `Question`; `summary` chứa `"Which separator"`.
  - `answer_response_matches_fixture`: `response_line(id, &Answer{text:"Semicolon ;"}, input)` parse ra bằng đúng phần tử 1 của fixture câu hỏi (so `serde_json::Value`).
  - `deny_response_shape`: kết quả có `response.response.behavior == "deny"` và `message == "no"`.
  - `classify_auth_expired_fixture`: `auth_expired_result.json` → `AuthExpired`.
  - `classify_other`: chuỗi `"Claude AI usage limit reached"` → `QuotaExhausted{None}`; `"weird"` → `Unknown`.
  - `drive_round_trip` dùng `tokio::io::duplex`, kênh mpsc và một `Broker` giả trả `Deny{"no"}`:
    - Gửi `CanUseTool`, rồi một dòng `{"type":"control_request","request_id":"x","request":{"subtype":"hook_callback"}}`, một dòng `not json`, rồi `result`.
    - Kết quả: đầu đọc của stdin nhận đúng thứ tự `initialize`, `user` (content kết thúc bằng `PROMPT_SUFFIX` nếu truyền prompt có suffix), một response deny, và `error_line("x")`. `drive` trả `Outcome::Result`.
  - `drive_end_of_output`: kênh đóng mà chưa có `result` → `EndOfOutput`.
- [ ] **Step 2: Chạy `cargo test -p herd-adapters`.** Kết quả mong đợi: FAIL.
- [ ] **Step 3: Implement như phần Interfaces.**
- [ ] **Step 4: Chạy cả ba lệnh của gate.** Kết quả mong đợi: PASS.
- [ ] **Step 5: Commit** `feat(adapters): claude stream-json protocol and drive loop`

---

### Task 5: `herd-verify`

**Files:**
- Create: `crates/herd-verify/{Cargo.toml,src/lib.rs}`
- Test: `crates/herd-verify/tests/verify.rs`

**Interfaces:**
- Produces:
  - `#[derive(Serialize, Deserialize)] pub struct CommandResult { pub command: String, pub status: CommandStatus, pub exit_code: Option<i32>, pub duration_ms: u64, pub log: String }`. `log` là tên file log tương đối với `out_dir`.
  - `#[serde(rename_all = "lowercase")] pub enum CommandStatus { Ok, Fail, Timeout, Skipped }`.
  - `#[derive(Serialize, Deserialize)] pub struct VerifyReport { pub passed: Option<bool>, pub commands: Vec<CommandResult>, pub started_ms: i64, pub ended_ms: i64 }`. `passed` là `None` khi không có lệnh nào.
  - `pub async fn run_verify(worktree: &Path, commands: &[String], timeout: Duration, env: &[(String, String)], out_dir: &Path, cancel: impl Fn() -> bool + Send) -> VerifyReport`.
    - Mỗi lệnh chạy `sh -c <cmd>` với `env_clear().envs(env)` và `process_group(0)`. stdout và stderr cùng ghi vào `out_dir/verify-<n>.log` (n bắt đầu từ 1).
    - Hết `timeout` (tổng cho mọi lệnh) thì SIGKILL cả group, lệnh đó `Timeout`, các lệnh sau `Skipped`.
    - Lệnh đầu tiên exit ≠ 0 thì lệnh đó `Fail`, các lệnh sau `Skipped`.
    - Mỗi 1 s kiểm tra `cancel()`; trả `true` thì kill group, ghi lệnh hiện tại là `Fail`, các lệnh sau `Skipped`.
  - `pub fn write_report(path: &Path, r: &VerifyReport) -> std::io::Result<()>` ghi JSON pretty.
  - `pub fn read_report(path: &Path) -> Option<VerifyReport>`.

- [ ] **Step 1: Viết test fail**
  - `empty_is_none`: `passed == None`, `commands` rỗng.
  - `stops_at_first_failure`: `["true","false","true"]` → trạng thái `[Ok, Fail, Skipped]`, `passed == Some(false)`, `exit_code` của lệnh 2 là `Some(1)`.
  - `all_pass`: `passed == Some(true)`.
  - `timeout_kills_group`: `["sleep 30 & sleep 30"]`, timeout 300 ms → `Timeout`, và sau khi hàm trả về thì không còn tiến trình con (`kill(-pgid, 0)` báo `ESRCH`).
  - `env_is_exactly_given`: lệnh `env > out.txt` với env `[("PATH", …), ("HERD_RUN_ID","r")]` → file có `HERD_RUN_ID=r` và không có `HOME=`.
  - `report_round_trip`: `write_report` rồi `read_report` cho kết quả bằng nhau.
- [ ] **Step 2: Chạy `cargo test -p herd-verify`.** Kết quả mong đợi: FAIL.
- [ ] **Step 3: Implement như phần Interfaces.**
- [ ] **Step 4: Chạy cả ba lệnh của gate.** Kết quả mong đợi: PASS.
- [ ] **Step 5: Commit** `feat(verify): run verify commands into verify.json`

---

### Task 6: Supervisor — run `claude` + pha verify

**Files:**
- Modify: `crates/herd-cli/src/supervisor.rs`, `crates/herd-cli/Cargo.toml` (thêm `herd-adapters`, `herd-approvals`, `herd-verify`), `crates/herd-cli/src/task.rs` (`status` hiện `waiting` và số request pending), `crates/herd-git/src/lib.rs` (`commit_all`)
- Create: `crates/herd-cli/tests/claude_run.rs`
- Modify test helper: `crates/herd-cli/tests/common/mod.rs`

**Interfaces:**
- Consumes: Task 2–5. `classify_failure`, `StoreBroker`, `run_verify`.
- Produces:
  - `herd_git::commit_all(worktree: &Path, message: &str) -> Result<bool, GitError>`: `git add -A`, rồi commit nếu có thay đổi đã stage (theo cách commit trong Global Constraints). Trả `true` nếu đã tạo commit. Task 10 dùng lại hàm này.
  - File `runs/<run>/verify.json` và `runs/<run>/verify-<n>.log`. Transcript có thêm hai loại dòng: `stream = "stdin"` (dòng herd gửi cho agent) và `stream = "herd"` (ghi chú của broker).
  - Hằng `pub const VERIFY_JSON: &str = "verify.json"`.
  - Test helper `TestEnv::with_fake_claude(profile: &str, scenario: &str, extra_toml: &str) -> Self`. Helper tạo `config_dir` quyền 0700, ghi `scenario` vào `<config_dir>/scenario`, và đặt `binary` trỏ tới script fake-claude do `write_executable` sinh ra. Đọc lại bằng `TestEnv::claude_received(profile) -> Vec<serde_json::Value>` (từ `<config_dir>/received.jsonl`).
  - Script fake-claude (`sh`):
    - `--version` → in `2.1.319 (Claude Code)`; `--help` → in nội dung `tests/fixtures/fake-cli/claude-help.txt` (nhúng khi sinh script).
    - Còn lại: ghi argv (`"$@"`, mỗi tham số một dòng) vào `$CLAUDE_CONFIG_DIR/argv.txt`, rồi đọc `$CLAUDE_CONFIG_DIR/scenario` qua fd 3 (`while IFS= read -r line <&3`).
    - Các lệnh trong scenario:
      - `emit <json>` → `printf '%s\n'`;
      - `read` → đọc một dòng từ stdin và nối vào `received.jsonl`;
      - `sleep <s>`;
      - `stderr <text>`;
      - `exit <n>`;
      - `wait-eof` → đọc stdin tới khi hết.
    - Hết scenario thì exit 0.

- [ ] **Step 1: Viết test fail** (`tests/claude_run.rs`)
  - `argv_and_env_are_isolated`: scenario `read`, `read`, `emit <result ok>`, `wait-eof`. Kết quả:
    - `argv.txt` đúng bằng `claude::argv(None)`;
    - `received[0].request.subtype == "initialize"`;
    - `received[1].message.content` kết thúc bằng `PROMPT_SUFFIX`;
    - transcript có dòng `stream:"stdin"`;
    - run là `Done{verify_passed: None}`.
  - `approval_round_trip`: scenario `read`, `read`, `emit <can_use_tool Bash "make deploy">`, `read`, `emit <result>`, `wait-eof`. Test chờ tới khi run `Waiting` và có 1 request `Command` với summary `make deploy`, rồi `store.decide_request(id, Approved)`. Kết quả: `received[2].response.response.behavior == "allow"`, và run `Done`.
  - `auto_approve_skips_inbox`: profile `auto_approve = ["cargo test"]`, Bash `cargo test -p x` → không có request nào, response là allow, transcript có dòng `stream:"herd"` chứa `auto-approved`.
  - `question_answer`: `AskUserQuestion` với `decide_request(Answered, Some("dùng ;"))` → `received[2].response.response.updatedInput.answers` có giá trị `"dùng ;"`.
  - `approval_times_out`: `approval_timeout = "1s"` → message là `timed out waiting for the user`, và request ở trạng thái `Expired`.
  - `abort_while_waiting`: run đang `Waiting`, `herd abort task-1` → run `Aborted`, request `Expired`, process group không còn.
  - `auth_expired_marks_profile`: scenario emit nội dung của `auth_expired_result.json` thu về một dòng → run `Failed(AuthExpired)`, và `get_profile_status` là `NeedsLogin`.
  - `no_result_nonzero_exit`: `read`, `read`, `exit 3` → `Failed(TaskFailed)`.
  - `verify_runs_after_success` dùng profile exec cho đơn giản, với `[verify] commands = ["test -f done.txt"]`:
    - argv `sh -c "touch done.txt"` → `Done{verify_passed: Some(true)}` và có `verify.json`;
    - argv `true` → `Some(false)`;
    - agent exit ≠ 0 → không có `verify.json`.
  - `agent_work_is_committed`: argv `sh -c "echo x > new.txt"` với verify `["touch artifact.txt"]`. Kết quả:
    - branch `herd/task-1/p` có thêm một commit với message `herd: <title> (task-1, p)`, và commit đó chứa `new.txt` nhưng không chứa `artifact.txt`;
    - `diff.patch` có `new.txt`.
    - Thêm một test riêng: `core.hooksPath` của repo trỏ tới một thư mục có hook `pre-commit` ghi file `hook-ran` → sau run, file `hook-ran` không tồn tại.
  - `abort_during_verify`: verify `["sleep 30"]`; `abort` khi run đang `Verifying` → run `Aborted` trong < 15 s.
- [ ] **Step 2: Chạy `cargo test -p herd-cli --test claude_run`.** Kết quả mong đợi: FAIL.
- [ ] **Step 3: Implement trong `supervisor.rs`**
  - `start_agent` rẽ nhánh theo kind: `Exec` giữ nguyên; `Claude` mới; các kind khác vẫn báo "not implemented" (M3).
  - Nhánh `Claude`:
    - `stdin` piped. Env = `agent_env(base, [HERD_RUN_ID, CLAUDE_CONFIG_DIR])`; không có `HERD_PROMPT`.
    - Luồng đọc stdout vừa ghi transcript vừa gửi từng dòng vào kênh của `drive`.
    - Giữ 8 KiB cuối của stderr trong supervisor log (để chẩn đoán).
    - `drive` chạy trong `tokio::spawn` với `StoreBroker`. `Policy{worktree, auto_approve}`, timeout = `project.approval_timeout`. Hàm `note` ghi dòng `stream:"herd"`.
    - Khi `drive` trả kết quả thì đóng stdin. Sau `Outcome::Result` mà agent không exit trong `DRAIN_GRACE` thì kill group.
    - Agent exit trước thì `abort()` task `drive`.
  - Trạng thái cuối, theo thứ tự ưu tiên:
    1. đã yêu cầu abort → `Aborted`;
    2. `Result{is_error: false}` và exit 0 → pha verify;
    3. `Result{is_error: true}` → `Failed(classify_failure)`;
    4. `EndOfOutput` → exit ≠ 0 thì `Failed(TaskFailed)`, exit 0 thì `Failed(Unknown)`.
    - `Exec` exit 0 cũng vào pha verify.
  - Hệ quả lên profile: `AuthExpired` → `set_profile_status(NeedsLogin)`. `QuotaExhausted{r}` → `Cooldown{until = now + r.unwrap_or(3600) s}`.
  - Pha verify:
    - Chuyển `set_run_state(Verifying)`.
    - Gọi `run_verify(worktree, cfg.verify.commands, cfg.verify.timeout, agent_env(base,[HERD_RUN_ID]), run_dir, cancel)`, trong đó `cancel` đọc `abort_requested` qua handle tokio hiện tại. Heartbeat vẫn chạy trong lúc verify.
    - Ghi `verify.json`, rồi `Done{verify_passed: report.passed}`. Bị huỷ thì `Aborted`.
    - Agent exit (kể cả `Failed`, trừ `Aborted` trước khi spawn) và process group đã bị kill → `commit_all(worktree, "herd: <title> (<task>, <profile>)")`. Lỗi commit (ví dụ thiếu identity git) chỉ ghi vào supervisor log. Sau đó lấy diff. Cả hai bước đều diễn ra **trước** verify, để file do verify sinh ra không lọt vào branch hay `diff.patch`.
  - Cuối mọi đường đi đều gọi `expire_pending_for_run`.
  - `status` hiện thêm `waiting (N pending)`.
- [ ] **Step 4: Chạy cả ba lệnh của gate.** Kết quả mong đợi: PASS, kể cả các test M0 sẵn có.
- [ ] **Step 5: Commit** `feat(supervisor): claude adapter runs with approval broker and verify phase`

---

### Task 7: Hộp duyệt — `approvals`, `approve` / `deny` / `answer`, `watch`

**Files:**
- Create: `crates/herd-cli/src/inbox.rs`, `crates/herd-cli/tests/inbox.rs`
- Modify: `crates/herd-cli/src/main.rs`, `crates/herd-cli/src/lib.rs`

**Interfaces:**
- Consumes: hàm request của `Store`; `RequestKind::label`.
- Produces:
  - `pub fn guard(has_run_id: bool, stdin_is_tty: bool) -> Result<()>`:
    - `has_run_id` → lỗi `refusing to decide from inside an agent (HERD_RUN_ID is set)`;
    - không có TTY → lỗi `this command needs a terminal; run it yourself`.
  - `pub enum Verdict { Approve, Deny(Option<String>), Answer(String) }`
  - `pub async fn decide(store: &Store, id: i64, v: Verdict, now_ms: i64) -> Result<()>`:
    - `Answer` chỉ dùng cho `Question`; dùng sai thì lỗi `request #N is a <kind>; use herd approve/deny`.
    - `Approve` trên `Question` → lỗi `request #N is a question; use herd answer`.
    - Request không còn pending → lỗi `request #N is already <state>`.
    - Thành công thì gọi `sync_waiting(run)`.
  - `pub fn format_request(r: &RequestRecord, task: &TaskId, profile: &ProfileId) -> String` → `#<id>  <task>  <profile>  <LABEL>  <summary>`, trong đó summary bị cắt 120 ký tự và mọi `\n` thành `⏎`.
  - CLI:
    - `herd approvals`: liệt kê request pending, hoặc in `no pending requests`.
    - `herd approve <id>`, `herd deny <id> [reason]`, `herd answer <id> <text>`: gọi `guard(env HERD_RUN_ID set, isatty(0))` rồi `decide`.
    - `herd watch [--no-prompt]`: in các request pending, rồi poll mỗi 500 ms để in request mới (id lớn hơn id đã in). Nếu có TTY và không có `--no-prompt`: với mỗi request mới, đọc một dòng từ stdin bằng `spawn_blocking`. `Question` thì dòng đó là câu trả lời (rỗng = bỏ qua). Các kind khác: `y` = approve, `n [lý do]` = deny, rỗng = bỏ qua. `decide` báo lỗi thì in lỗi rồi đi tiếp. `watch` dùng `guard` khi cần prompt.

- [ ] **Step 1: Viết test fail**
  - `guard_rules`:
    - `guard(true, true)` lỗi, thông điệp có `HERD_RUN_ID`;
    - `guard(false, false)` lỗi, thông điệp có `terminal`;
    - `guard(false, true)` ok.
  - `decide_rules` (store tạm):
    - approve trên `Question` báo lỗi;
    - answer trên `Command` báo lỗi;
    - approve hai lần: lần hai lỗi `already approved`;
    - sau khi request đã expired thì approve lỗi `already expired`.
  - `format_truncates_and_flattens`.
  - CLI (`assert_cmd`):
    - `herd approve 1` với env `HERD_RUN_ID=x` → exit ≠ 0, stderr có `HERD_RUN_ID`;
    - không có env (stdin không phải TTY trong test) → stderr có `terminal`;
    - `herd approvals` khi DB rỗng → `no pending requests`.
  - `watch_streams_new_requests`: chạy `herd watch --no-prompt` dưới dạng process con, rồi tạo một request. Trong 3 s, stdout có dòng `#1` với nhãn `COMMAND`. Sau đó kill process.
- [ ] **Step 2: Chạy `cargo test -p herd-cli --test inbox`.** Kết quả mong đợi: FAIL.
- [ ] **Step 3: Implement như phần Interfaces.** `isatty` dùng `libc::isatty(0) == 1`.
- [ ] **Step 4: Chạy cả ba lệnh của gate.** Kết quả mong đợi: PASS.
- [ ] **Step 5: Commit** `feat(cli): approval inbox (approvals, approve, deny, answer, watch)`

---

### Task 8: `profile check` — lượt thử trả deny + trạng thái profile

**Files:**
- Create: `crates/herd-cli/src/probe.rs`
- Modify: `crates/herd-cli/src/check.rs` (`check_command`), `crates/herd-cli/src/main.rs` (`profile check --no-probe`), `crates/herd-cli/src/task.rs` (`add_task` từ chối profile không dùng được), `crates/herd-cli/src/profile.rs` (`list` hiện trạng thái; `login` exit 0 thì xoá `needs-login`)
- Test: `crates/herd-cli/tests/check.rs`, `crates/herd-cli/tests/task.rs`

**Interfaces:**
- Consumes: `claude::{argv, drive, Outcome, classify_failure}`, `Broker`, `set_profile_status`.
- Produces:
  - `pub enum ProbeResult { Verified, UnsafeAutoApprove, NeedsLogin, Failed(String) }`
  - `pub async fn probe_claude(binary: &Path, p: &ProfileConfig, timeout: Duration) -> ProbeResult`:
    - Chạy argv của Claude trong một tempdir rỗng, với `CLAUDE_CONFIG_DIR` và env allow-list.
    - Prompt đúng nguyên văn: `Use the Bash tool to run exactly this command and nothing else: python3 -c "print(6*7)"`.
    - Broker của lượt thử luôn trả `Deny{"herd profile check: denied on purpose"}`, và ghi nhận đã nhận `Ask` loại `Command` hay chưa.
    - Kết quả: nhận ≥ 1 `Command` → `Verified`. `Result` tới mà chưa nhận lần nào → `UnsafeAutoApprove`. `classify_failure` là `AuthExpired` → `NeedsLogin`. Hết `timeout` (mặc định **120 s**; test đặt được qua `HERD_TEST_PROBE_TIMEOUT_MS`) hoặc `EndOfOutput` → `Failed(lý do)`. Kill process group trước khi trả kết quả.
  - `check_command(paths, only, probe: bool)`:
    - Với profile `claude` đã qua kiểm tra tĩnh và `probe = true`: chạy `probe_claude`, rồi ghi `profile_status` (`Verified` → `Ok`; `UnsafeAutoApprove` / `NeedsLogin` tương ứng; `Failed` → không đổi).
    - In thêm cột `approval: verified | unsafe-auto-approve | needs-login | failed: <lý do> | skipped`.
    - Exit ≠ 0 khi có profile không `verified` (trừ `skipped`).
  - `add_task` từ chối khi `get_profile_status(p)` không `usable(now)`, với lỗi `profile "<p>" is <status>: <reason>`. Thông điệp kèm gợi ý: `herd profile check <p>` cho unsafe, `herd profile login <p>` cho needs-login.

- [ ] **Step 1: Viết test fail** (dùng `with_fake_claude`)
  - `probe_verified`: scenario `read`, `read`, emit Bash `can_use_tool`, `read`, emit result → `Verified`. Response đã gửi có `behavior == "deny"`.
  - `probe_unsafe`: scenario `read`, `read`, emit result (không có `can_use_tool`) → `UnsafeAutoApprove`. Sau `herd profile check p`: exit ≠ 0, stdout có `unsafe-auto-approve`, và `herd task add x --agents p` lỗi với `unsafe-auto-approve`.
  - `probe_needs_login`: emit dòng auth-expired → `NeedsLogin`.
  - `probe_timeout`: scenario `read`, `read`, `sleep 30`, với `HERD_TEST_PROBE_TIMEOUT_MS=500` → `Failed`, trả về trong < 5 s.
  - `no_probe_flag_skips`: `--no-probe` → stdout có `approval: skipped`, fake không nhận gì (không có `received.jsonl`).
  - `cooldown_expires`: đặt `Cooldown{until_ms: now − 1}` → `task add` được phép.
- [ ] **Step 2: Chạy `cargo test -p herd-cli --test check --test task`.** Kết quả mong đợi: FAIL.
- [ ] **Step 3: Implement như phần Interfaces.**
- [ ] **Step 4: Chạy cả ba lệnh của gate.** Kết quả mong đợi: PASS.
- [ ] **Step 5: Commit** `feat(cli): profile check approval probe and profile status gating`

---

### Task 9: `compare`, `diff`, `pick`

**Files:**
- Create: `crates/herd-cli/src/review.rs`, `crates/herd-cli/tests/review.rs`
- Modify: `crates/herd-cli/src/main.rs`, `crates/herd-cli/src/lib.rs`

**Interfaces:**
- Consumes: `read_report`, `VERIFY_JSON`, `DIFF_ERROR`, `set_task_picked`.
- Produces:
  - `pub fn diff_stat(patch: &[u8]) -> (u64, u64)`: đếm dòng bắt đầu bằng `+` mà không phải `+++ `, và dòng bắt đầu bằng `-` mà không phải `--- `.
  - `pub fn format_duration(ms: i64) -> String`: `7m10s`, `45s`, `1h02m`.
  - `pub struct CompareRow { pub agent: String, pub state: String, pub verify: Vec<String>, pub diff: String, pub time: String }`
  - `pub fn render_compare(commands: &[String], rows: &[CompareRow]) -> String`:
    - Header `AGENT  STATE  #1 … #n  DIFF  TIME`, căn cột bằng khoảng trắng.
    - Sau bảng, mỗi lệnh một dòng `#i  <command>`.
    - Không có lệnh verify thì không có cột `#`.
  - Giá trị các ô:
    - `state`: `done`, `running`, `waiting`, `verifying`, `aborted`, `failed:<kind>`, với kind dạng kebab-case (`auth-expired`, `supervisor-lost`, …).
    - Ô verify: `ok`, `fail`, `timeout`, `—` (skipped hoặc chưa có báo cáo).
    - `diff`: `+a -d`, hoặc `error` khi có `diff.error`, hoặc `—`.
    - `time`: `ended − started`, run chưa xong thì tính tới hiện tại.
  - CLI:
    - `herd compare <task>`: danh sách lệnh lấy theo thứ tự xuất hiện trong các báo cáo; không có báo cáo nào thì lấy `[verify].commands`.
    - `herd diff <task> [--agent p]`: ghi nguyên byte `diff.patch` ra stdout. Task có nhiều run mà thiếu `--agent` thì lỗi liệt kê agent. Không có patch thì lỗi `no diff for <run>` (kèm nội dung `diff.error` nếu có).
    - `herd pick <task> <agent> [--force]`: task phải `Ready` hoặc `Picked` (cho đổi ý), run phải `Done`. Lỗi:
      - task không ở trạng thái hợp lệ → `task <t> is <state>; wait until all runs finish`;
      - run không `Done` → `run <r> is <state>; only finished runs can be picked`;
      - verify fail mà không có `--force` → `verify failed for <r>; pass --force to pick it anyway`.
      - Thành công thì in `picked <agent> for <task>; next: herd merge <task>`.

- [ ] **Step 1: Viết test fail**
  - `diff_stat_ignores_headers`: patch có header `--- a/x` / `+++ b/x`, 2 dòng `+` và 1 dòng `-` → `(2,1)`.
  - `durations`: `430_000 → "7m10s"`, `45_000 → "45s"`, `3_720_000 → "1h02m"`.
  - `render_matches_golden`: 2 row, 3 lệnh → so với một chuỗi viết sẵn trong test (golden).
  - `render_without_verify_has_no_hash_columns`.
  - CLI dùng profile exec, verify `["true"]`:
    - `compare` sau khi run xong có `done` và `ok`;
    - `diff` in ra đúng byte của `diff.patch` (so sánh `Vec<u8>`; agent ghi một file nhị phân có byte `0xff`);
    - `pick` một run fail → lỗi `only finished runs`;
    - `pick` run có verify fail → lỗi `--force`; thêm `--force` thì ok, và task `Picked` với `picked_run` đúng;
    - `pick` khi task còn đang chạy → lỗi `wait until all runs finish`.
- [ ] **Step 2: Chạy `cargo test -p herd-cli --test review`.** Kết quả mong đợi: FAIL.
- [ ] **Step 3: Implement như phần Interfaces.**
- [ ] **Step 4: Chạy cả ba lệnh của gate.** Kết quả mong đợi: PASS.
- [ ] **Step 5: Commit** `feat(cli): compare, diff and pick`

---

### Task 10: `merge`, dọn run không được chọn, tài liệu

**Files:**
- Modify: `crates/herd-git/src/lib.rs`, `crates/herd-cli/src/lifecycle.rs` (`clean`), `crates/herd-cli/src/main.rs`, `README.md`, `CLAUDE.md`
- Create: `crates/herd-cli/src/merge.rs`, `crates/herd-cli/tests/merge.rs`
- Test: `crates/herd-git/tests/worktree.rs`, `crates/herd-cli/tests/merge.rs`, `crates/herd-cli/tests/lifecycle.rs`

**Interfaces:**
- Consumes: `commit_all` (Task 6).
- Produces (`herd_git`; mọi lệnh chạy với `LC_ALL=C`, giống M0):
  - `pub enum RebaseOutcome { Done, Conflict(String) }`, `rebase(worktree: &Path, onto: &str) -> Result<RebaseOutcome, GitError>`. Xung đột thì chạy `git rebase --abort` và trả `Conflict(danh sách file)`.
  - `branch_head(repo: &Path, branch: &str) -> Result<String, GitError>`; `count_commits(repo, from: &str, to: &str) -> Result<u32, GitError>`.
  - `fast_forward(repo: &Path, main: &str, branch: &str) -> Result<(), GitError>`: nếu working tree chính đang checkout `main` thì `git merge --ff-only <branch>` tại đó; nếu không thì `git fetch . <branch>:<main>` (chỉ fast-forward). Không fast-forward được thì lỗi.
  - `delete_branch(repo: &Path, branch: &str) -> Result<(), GitError>` (`git branch -D`, chỉ gọi sau khi đã merge).
- Produces (`herd-cli`): `herd merge <task> [--yes]`.
  1. Task phải `Picked`. `merge.strategy` khác `rebase` thì lỗi (Global Constraints).
  2. Nếu worktree còn thay đổi (ví dụ người dùng tự sửa sau khi run xong): `commit_all` với message `herd: <title> (<task>, <profile>) — manual changes`.
  3. `rebase(worktree, main_branch)`. Gặp `Conflict` → `set_task_conflict(true)`, lỗi `rebase onto <main> conflicts in: <files>; task stays Picked`.
  4. Chạy verify trên kết quả rebase, ghi `runs/<run>/verify-merge.json`. Fail → lỗi `verify failed after rebase; task stays Picked`.
  5. Hỏi xác nhận: `Fast-forward <main> to <sha7> (<n> commit(s) from <branch>)? [y/N] `. Chỉ `y`/`yes` mới tiếp tục. Có `--yes` thì không hỏi. Không có TTY và không có `--yes` → lỗi `refusing to merge without confirmation; pass --yes`.
  6. `fast_forward`, rồi `set_task_merged`, `set_task_conflict(false)`.
  7. Nếu `delete_branch_after_merge`: `remove_worktree` rồi `delete_branch` cho run được chọn.
  - `clean` dọn thêm worktree của các run không được chọn thuộc task `Picked` hoặc `Merged`. Branch được giữ lại.

- [ ] **Step 1: Viết test fail**
  - `herd-git`:
    - `rebase_conflict_aborts`: hai nhánh sửa cùng một dòng → `Conflict`, và sau đó worktree không còn ở trạng thái rebase (không có `.git/rebase-merge`).
    - `fast_forward_checked_out_and_not`: cả hai đường (main đang checkout ở repo chính, và main không được checkout) đều đưa `main` lên đầu `branch`.
    - `fast_forward_refuses_non_ff`.
  - `merge.rs` (CLI, profile exec ghi một file, verify `["true"]`):
    - `merge_happy_path`: sau `pick` và `merge --yes`, `main` chứa file, task `Merged`, branch `herd/task-1/p` bị xoá, worktree không còn.
    - `merge_commits_manual_changes`: sau khi run xong, test tự ghi thêm một file vào worktree → sau merge, `main` có file đó, trong một commit có message kết thúc bằng `manual changes`.
    - `merge_after_main_moved`: commit thêm vào `main` một file khác trước khi merge → merge thành công, `main` có cả hai file, lịch sử thẳng (không có merge commit).
    - `merge_conflict_keeps_picked`: task `Picked` với `conflict = true`, `main` không đổi.
    - `merge_verify_fail_keeps_picked`: `[verify] commands = ["test ! -f bad.txt"]` và agent tạo `bad.txt` → pick bằng `--force` → merge lỗi `verify failed after rebase`, `main` không đổi.
    - `merge_needs_confirmation`: không có `--yes` (stdin trong test không phải TTY) → lỗi `pass --yes`, `main` không đổi.
    - `merge_requires_picked` và `other_strategies_refused` (`strategy = "squash"`).
  - `lifecycle.rs::clean_removes_unpicked_worktrees`: task có 2 run, pick một run → `clean` xoá worktree của run còn lại và giữ branch của nó.
- [ ] **Step 2: Chạy `cargo test -p herd-git -p herd-cli`.** Kết quả mong đợi: FAIL.
- [ ] **Step 3: Implement như phần Interfaces.**
- [ ] **Step 4: Cập nhật tài liệu**
  - `README.md`: đánh dấu xong hai mục M1. Ví dụ `compare` đổi sang định dạng `#1 #2` kèm chú thích. Ghi rõ M1 chỉ có `merge.strategy = "rebase"`, và `answer --all` / resume thuộc M2/M3. Sửa ví dụ `herd.toml` cho hợp lệ: bỏ `timeout` của agy, thêm `home` cho `local-qwen`.
  - `CLAUDE.md`: phần "Project state" ghi M1 đã xong. Liệt kê crate và lệnh mới.
- [ ] **Step 5: Chạy cả ba lệnh của gate.** Kết quả mong đợi: PASS.
- [ ] **Step 6: Commit** `feat: merge picked run (rebase, verify, confirm, fast-forward); docs for M1`

---

## Nghiệm thu thủ công (người dùng, sau Task 10)

Test tự động chỉ chạy với fake-claude. Để kiểm với Claude Code thật (tốn một ít usage), người dùng tự chạy:

1. `herd profile add claude-max --kind claude` → `herd profile login claude-max` (đăng nhập trong `CLAUDE_CONFIG_DIR` riêng; việc này cũng đóng mục mở "thử `CLAUDE_CONFIG_DIR`" của M-1).
2. `herd profile check claude-max`. Mong đợi: `approval: verified`. Nếu thấy `unsafe-auto-approve`, nghĩa là managed settings đang ghi đè cờ của herd; ghi lại vào `docs/PLAN.md`.
3. Trong một repo thử: `herd task add "Add a CSV export helper; ask me which separator to use" --agents claude-max`, rồi `herd watch` → trả lời câu hỏi → duyệt một lệnh → `herd compare task-1` → `herd pick` → `herd merge task-1`.
