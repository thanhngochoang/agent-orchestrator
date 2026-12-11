# herd — Thiết kế lại: người dùng quyết định, herd điều phối

Ngày: 2026-12-11 · Trạng thái: đã duyệt (2026-12-11), cập nhật theo khảo sát M-1 ([`docs/PLAN.md`](../../PLAN.md)) · Thay thế các phần tương ứng trong `README.md`

## 1. Ý định

Người dùng có nhiều subscription (Claude, ChatGPT/Codex, Google/Antigravity) và GPU local, muốn cho chúng cùng làm trên **một repo**. `herd` là tool **điều phối và gom kết quả**, không tự ra quyết định có hệ quả. Người dùng là người:

- duyệt plan trước khi chia việc,
- trả lời câu hỏi và duyệt quyền của agent **ngay khi agent đang chạy**,
- chọn kết quả để merge, dựa trên **test pass** và **diff**.

Khác bản README cũ: bỏ phần `herd` tự quyết (tự định tuyến, tự failover, reviewer tự động, auto-merge, agent loop riêng cho local model).

## 2. Mục tiêu / Non-goals / Anti-goals

**Mục tiêu**
1. Mỗi agent đăng nhập bằng **CLI chính chủ** của nó (`claude`, `codex`, `agy`, CLI cho local model). `herd` chỉ spawn CLI.
2. Một agent (mặc định Claude) lập plan → người dùng sửa/duyệt → `herd` chia task.
3. Mỗi task chạy trên **một** agent, hoặc **nhiều agent song song** (fan-out) để so sánh.
4. **Hộp duyệt chung**: yêu cầu xin quyền và câu hỏi của mọi agent đang chạy đều về một chỗ; agent đứng chờ tới khi người dùng trả lời.
5. Sau khi agent xong, `herd` chạy verify (build/test/lint) trong worktree và bày kết quả + diff để người dùng so sánh, chọn, merge.

**Non-goals**
- `herd` tự viết agent loop (kể cả cho local model).
- Auto-merge, reviewer agent tự động, tự chuyển task sang agent khác.
- GUI / kanban / IDE. TUI có thể làm sau.
- Proxy hay chia sẻ subscription; xoay vòng nhiều tài khoản cùng nhà cung cấp để né rate limit.

**Anti-goals** (dù chạy được vẫn là thất bại)
- `herd` đọc, lưu, forward hay làm mới OAuth token / credential của CLI.
- Agent ghi vào working tree chính.
- `herd` âm thầm quyết thay người dùng một việc có hệ quả (merge, chạy lệnh ngoài allow-list, chuyển task).
- Dùng `--dangerously-skip-permissions` hay cờ bỏ qua duyệt tương đương.

## 3. Ràng buộc

- Rust stable (edition 2024), một binary, chạy headless trên macOS/Linux (Windows: best effort).
- Flag CLI thay đổi theo phiên bản: mỗi adapter kiểm tra `--version` và flag cần thiết; thiếu → profile `unsupported`.
- **Duyệt quyền giữa chừng mỗi CLI một kiểu** (khảo sát M-1, 12/2026 — chi tiết và fixture trong `docs/PLAN.md`):
  - Claude Code (**đã chạy thử**): chế độ SDK host — `claude -p --input-format stream-json --output-format stream-json --permission-prompt-tool stdio`; Claude gửi `control_request{subtype: can_use_tool}` ra stdout, herd trả `control_response` vào stdin. `AskUserQuestion` đi qua cùng kênh. Không timeout (thử 3 phút; tài liệu: không bao giờ). MCP server tự viết **có thể bị managed policy chặn** → không dựa vào MCP cho Claude.
  - Codex (chưa cài, theo tài liệu): `codex exec` **từ chối ngay** mọi yêu cầu duyệt khi non-interactive → phải dùng `codex app-server` (JSON-RPC qua stdio), xử lý `item/commandExecution/requestApproval`, `item/fileChange/requestApproval`, `item/tool/requestUserInput`; quyết định `accept` / `decline` / `cancel`. Một phần là API thử nghiệm. Có request `account/chatgptAuthTokens/refresh` — `herd` **không bao giờ** xử lý (xem Anti-goals).
  - Antigravity (**đã chạy thử**): `agy acp` (Agent Client Protocol qua stdio) gửi `session/request_permission` cho **mọi** hành động (lệnh, ghi file, gọi MCP tool); chờ ≥ 15 phút không timeout; nạp MCP server do client truyền trong `session/new`. Không dùng `agy -p`.
- **Cấu hình của người dùng có thể âm thầm duyệt thay herd** (đã gặp với Claude: `defaultMode = auto`, hook `PreToolUse` trả allow, sandbox `autoAllowBashIfSandboxed`; với agy: MCP server toàn cục được nạp vào phiên). Adapter phải cô lập cấu hình và `profile check` phải kiểm chứng rằng yêu cầu duyệt thật sự tới herd.
- Antigravity: `agy acp` có `--app-data-dir` / `--gemini-dir` — có thể tách config theo profile (chưa thử đăng nhập/keychain). Tới khi xác nhận: 1 profile agy / user OS.

## 4. Các cách đã cân nhắc (vấn đề: agent chạy ở đâu khi người dùng không ngồi nhìn terminal)

| Cách | Mô tả | Đánh đổi |
|---|---|---|
| 1. Tiền cảnh | `herd run` giữ terminal tới khi mọi agent xong | Đơn giản nhất; đóng terminal / rớt SSH là mất lượt chạy; không duyệt được từ terminal khác |
| 2. Daemon | `herd daemon` thường trực, CLI nói chuyện qua socket | Mạnh nhất, realtime tốt; phải lo vòng đời daemon + giao thức IPC — nặng cho MVP |
| **3. Supervisor tách rời mỗi lượt chạy + giao tiếp qua SQLite/file** | `herd` spawn một supervisor tách rời cho mỗi (task × agent); supervisor giữ process agent, ghi output, chờ quyết định từ DB; CLI chỉ đọc/ghi DB | Sống qua đóng terminal, không cần daemon; huỷ qua PID; thông báo kém realtime hơn daemon (poll) |

**Đã chọn: cách 3** (người dùng đồng ý). Lý do kỹ thuật: bền với mất kết nối, không có vòng đời daemon, và có thể nâng lên daemon sau mà không đổi cấu trúc `.herd/` và DB.

## 5. Thiết kế

### 5.1 Tiến trình

| Tiến trình | Sống bao lâu | Việc |
|---|---|---|
| `herd <lệnh>` (CLI) | Ngắn | Đọc/ghi DB, spawn supervisor, in kết quả |
| `herd __supervise <run-id>` (ẩn) | Suốt một lượt chạy | Tách khỏi terminal (setsid). Spawn CLI agent trong worktree và **giữ stdin/stdout của nó** — nói thẳng giao thức duyệt của từng CLI (Claude: control protocol stream-json; agy: ACP; Codex: app-server JSON-RPC). Parse output → transcript, khi agent xong thì chạy verify, ghi kết quả, thoát |
| `herd __mcp --run <run-id>` (ẩn) | Do CLI agent spawn (stdio MCP) | Chỉ cung cấp tool `ask_user` cho agent không có kênh hỏi native (hiện tại: agy). Ghi request vào DB, chờ câu trả lời, trả về agent. Claude không dùng (hỏi qua `AskUserQuestion`) |

Mọi tiến trình dùng chung `.herd/herd.db` (SQLite, WAL). Chờ quyết định = poll DB (khoảng 500 ms là đủ).

### 5.2 Luồng làm việc

```
herd plan "Thêm export CSV cho contacts"
  → planner (profile trong routing.planner, mặc định Claude) chạy như một run bình thường,
    có thể hỏi / xin quyền qua hộp duyệt; output → .herd/plans/plan-7.toml
herd plan edit plan-7        # mở $EDITOR
herd plan approve plan-7     # tạo task, spawn run cho task không phụ thuộc
herd task add "..." --agent codex-plus --scope src/export/   # thêm task lẻ, không qua plan

herd watch                   # stream yêu cầu mới, duyệt tại chỗ
herd approvals               # danh sách đang chờ
herd approve 31 | herd deny 32 "lý do" | herd answer 33 "câu trả lời" [--all]

herd status                  # plan / task / run / profile
herd logs task-12 [--agent codex-plus] -f
herd compare task-12         # bảng: agent | verify từng lệnh pass/fail | diff stat | thời gian
herd diff task-12 --agent codex-plus
herd pick task-12 codex-plus # chọn bản thắng, các bản khác → discarded
herd merge task-12           # rebase lên main, verify lần cuối, merge (có xác nhận)
herd abort task-12 [--agent x] | herd clean
```

Plan file (`.herd/plans/plan-N.toml`) liệt kê task: `id`, `title`, `prompt`, `depends_on`, `scope`, `agents` (một hoặc nhiều profile, planner gợi ý, người dùng sửa), `verify` (tuỳ chọn). Task có `depends_on` chỉ chạy khi task phụ thuộc đã **merged**.

### 5.3 Mô hình dữ liệu và trạng thái

- **Plan**: `Drafting → Draft → Approved` (hoặc `Rejected`).
- **Task**: `Pending → Running → Ready → Picked → Merged`, cùng `Discarded`, `Blocked` (phụ thuộc chưa xong hoặc không có profile khả dụng). `Ready` = mọi run của task đã kết thúc.
- **Run** (một task × một profile, một worktree `.herd/worktrees/<task>-<profile>`, branch `herd/<task>/<profile>`):
  `Starting → Running ⇄ Waiting → Verifying → Done{verify: pass|fail}`, hoặc `Failed{kind}` / `Aborted`.
  `Waiting` = có request chưa trả lời.
- **Request** (trong hộp duyệt): `id`, `run_id`, `kind ∈ {command, file_change, permission, question, notice}` (`notice` = thông báo không chờ trả lời, ví dụ một hành động đã được tự duyệt đáng chú ý, hoặc hành động bị allow-list của một CLI không hỗ trợ duyệt giữa chừng chặn), nội dung (lệnh / path + diff / câu hỏi), `state ∈ {pending, approved, denied, answered, expired}`, câu trả lời, thời điểm.
- Output mỗi run: `.herd/runs/<run-id>/transcript.jsonl`, `diff.patch`, `verify.json`.

### 5.4 Hộp duyệt

- Lệnh khớp `auto_approve` của profile → tự duyệt, vẫn ghi log. Mọi thứ khác → request `pending`, agent chờ.
- Request chờ quá `approval_timeout` (mặc định **30 phút**) → **từ chối** (`expired`), agent nhận lý do "hết thời gian chờ người dùng".
- Câu hỏi: prompt giao việc dặn agent "khi thiếu thông tin, gọi `ask_user`, đừng tự đoán". Câu trả lời chỉ gửi cho agent đã hỏi. `--all` gửi thêm câu trả lời như một ghi chú cho mọi run đang chạy cùng plan (xem 5.6 về giới hạn).
- Dự phòng: agent kết thúc lượt mà output cuối là câu hỏi (không gọi tool) → run vào `Waiting` với request `question`; khi người dùng trả lời, supervisor resume phiên (`claude -p --resume`, `codex` thread resume, `agy --conversation`).

**Chờ chặn hay đỗ rồi resume** *(quyết định của người viết)*: cơ chế chính là chặn — agent đứng chờ trong lời gọi duyệt/`ask_user`. M-1: Claude không timeout; agy chờ ≥ 15 phút (mốc 30 phút chưa xác nhận); Codex chưa thử. CLI nào tự timeout sớm hơn `approval_timeout` thì adapter đó khai báo `blocking_approval = false` và dùng mô hình "đỗ rồi resume": trả về cho agent kết quả "đang chờ người dùng, hãy dừng lượt", run vào `Waiting`, khi có quyết định thì supervisor resume phiên kèm quyết định. Hai mô hình dùng chung bảng Request và trạng thái `Waiting`.

**`auto_approve`** *(quyết định của người viết)*:
- Khớp ở phía `herd` cho mọi adapter (không dựa vào settings riêng của CLI), chỉ áp cho `kind = command`.
- Cú pháp: danh sách argv-prefix, ví dụ `["cargo test", "cargo build", "git diff"]`. Lệnh được tách argv bằng shell-words; nếu chuỗi lệnh chứa `;`, `&&`, `||`, `|`, `` ` ``, `$(`, `>`, `<` thì **không bao giờ** tự duyệt.
- Lệnh gọi chính `herd` không bao giờ tự duyệt.
- Sửa file **trong worktree** của run: **tự duyệt** (người dùng quyết định; vẫn ghi vào transcript, và người dùng xem toàn bộ thay đổi qua diff trước khi pick). Sửa file ngoài worktree: luôn hỏi. Cách thực hiện: Claude chạy `--permission-mode acceptEdits` (lưu ý: chế độ này cũng tự duyệt lệnh Bash chỉ ghi file trong thư mục làm việc, như `echo … > f`); agy: broker tự duyệt request `kind = edit` khi mọi `locations` nằm trong worktree; Codex: tự duyệt `fileChange` theo cùng quy tắc.
- Lời gọi `ask_user` tới chính `herd __mcp` (agy xin quyền cả cho lời gọi MCP) được tự duyệt. Lời gọi MCP tool khác luôn hỏi.

**Ranh giới bảo mật của hộp duyệt** *(quyết định của người viết)*:
- `herd __mcp` là kênh một chiều: agent chỉ **tạo** request và **đọc** quyết định của request của chính run đó; không có tool nào để quyết định.
- Supervisor sinh token ngẫu nhiên cho mỗi run, truyền cho `herd __mcp` qua env; request phải mang token khớp run-id.
- `herd approve/deny/answer` từ chối chạy khi env có `HERD_RUN_ID` (tức là bị gọi từ bên trong một agent), và yêu cầu stdin là TTY. Mặc định `herd` nằm trong deny-list lệnh của mọi profile.

**Cô lập cấu hình và kiểm chứng** (từ M-1):
- Claude: luôn truyền `--permission-mode acceptEdits`, `--setting-sources project,local` (không nạp settings/hook cấp user), `--strict-mcp-config`, `--settings '{"sandbox":{"autoAllowBashIfSandboxed":false}}'`; ưu tiên `CLAUDE_CONFIG_DIR` riêng mỗi profile.
- agy: config dir riêng mỗi profile (`--app-data-dir`/`--gemini-dir`) khi đã xác nhận; trước đó broker hỏi người dùng với mọi MCP tool không thuộc `herd`.
- `herd profile check` chạy một lượt thử: yêu cầu agent chạy một lệnh vô hại cần duyệt, herd trả **deny**. Không nhận được yêu cầu duyệt → profile `unsafe-auto-approve`, không được dùng cho tới khi người dùng sửa cấu hình. Managed settings của tổ chức có thể ghi đè cờ của herd, nên kiểm chứng là bắt buộc chứ không chỉ tin vào cờ.

### 5.5 Adapter

Trait giữ tinh thần README (`profile_id`, `capabilities`, `health_check`, `run`, `classify_failure`), thêm kênh duyệt: `run` nhận một `ApprovalBroker` để gửi request và chờ quyết định.

| Adapter | Cách chạy | Duyệt quyền / hỏi | Tách tài khoản |
|---|---|---|---|
| `claude` | `claude -p --input-format stream-json --output-format stream-json --verbose --permission-prompt-tool stdio` + các cờ cô lập ở 5.4; prompt gửi bằng message `user` qua stdin sau `control_request{initialize}` | `control_request{can_use_tool}` → hộp duyệt → `control_response` (`allow` + `updatedInput` / `deny` + `message`); câu hỏi = `can_use_tool` cho `AskUserQuestion`, trả lời qua `updatedInput.answers`. Khởi động lại: `initialize` trả `pending_permission_requests` | `CLAUDE_CONFIG_DIR` |
| `codex` | `codex app-server` (JSON-RPC stdio), `thread/start` + `turn/start` với cwd = worktree | Request duyệt của app-server → hộp duyệt (`accept`/`decline`/`cancel`); câu hỏi qua `item/tool/requestUserInput`. Chưa chạy thử | `CODEX_HOME` |
| `antigravity` | `agy acp` (ACP stdio): `initialize` → `session/new {cwd = worktree, mcpServers: [herd __mcp]}` → `session/prompt` | `session/request_permission` → hộp duyệt → `{"outcome":{"outcome":"selected","optionId":…}}` (`allow_once`/`reject_once`); câu hỏi qua `ask_user` của `herd __mcp`. Resume qua `session/load`/`resume` | 1 profile / user OS tới khi xác nhận `--app-data-dir`/`--gemini-dir` |
| `local` | Adapter `codex` với `CODEX_HOME` riêng khai báo provider local (`ollama`/`lmstudio` có sẵn, hoặc `[model_providers.<name>]` với `base_url` cho vLLM/llama.cpp) | Như `codex` | Như `codex` |

Cơ chế dự phòng `interactive_approval = false` (allow-list do người dùng cấu hình + `notice` cho hành động bị chặn) giữ lại cho CLI nào sau này không có kênh duyệt giữa chừng; hiện không adapter nào cần.

### 5.6 Hết quota và lỗi

- `classify_failure` vẫn phân loại `QuotaExhausted{retry_after}`, `AuthExpired`, `ContextOverflow`, `ToolError`, `TaskFailed`, `Unknown`.
- `QuotaExhausted` → run `Failed`, profile `cooldown`. `herd` **không tự chuyển**: hiện gợi ý `herd reassign task-12 --to <profile>`. Khi người dùng chạy lệnh này, run mới được tạo trên worktree mới, prompt gồm prompt gốc + diff dở dang + tóm tắt log của run cũ.
- `AuthExpired` → profile `needs-login`; người dùng chạy `herd profile login <id>` (mở CLI chính chủ để đăng nhập).

### 5.7 Merge, verify, song song, phục hồi *(quyết định của người viết)*

- **Merge**: `herd merge` rebase branch của run đã pick lên `main` mới nhất, chạy lại verify trên kết quả rebase, rồi fast-forward `main` (mặc định; `merge.strategy` cho phép `merge`/`squash`/`pr`). Rebase xung đột → huỷ rebase, task giữ `Picked` với cờ `conflict`, báo người dùng; người dùng tự sửa hoặc `herd reassign` để một agent làm lại trên `main` mới. Verify sau rebase fail → giữ `Picked`, không merge. Luôn hỏi xác nhận trước khi đẩy `main`.
- **Phụ thuộc**: task phụ thuộc tạo worktree từ `main` **sau khi** task cha đã merged.
- **Verify**: chạy trong worktree, env theo allow-list như agent. Lệnh verify trong plan (do agent viết) mà không nằm trong `[verify]` của `herd.toml` được **liệt kê nổi bật khi `herd plan approve`** và cần người dùng xác nhận riêng.
- **Song song**: giữ `project.max_parallel` (tổng số run) và `max_concurrent` mỗi profile như README. Giữ kiểm tra `scope`: hai task **khác nhau** có scope chồng nhau không chạy cùng lúc (trừ `--allow-overlap`); fan-out của cùng một task không bị giới hạn này vì mỗi agent có worktree riêng và người dùng chỉ pick một bản.
- **Phục hồi**: supervisor ghi heartbeat vào DB mỗi 5 s và chạy agent trong process group riêng. `herd status` thấy heartbeat cũ > 30 s và PID chết → run `Failed{SupervisorLost}`, request pending → `expired`, kill process group còn sót; gợi ý `herd reassign`/chạy lại. `herd abort` gửi SIGTERM tới process group, sau 10 s thì SIGKILL; worktree và branch được giữ.

### 5.8 Bảo mật (bất biến)

Như README cũ, cộng thêm: `herd` không xử lý bất kỳ request làm mới token nào từ CLI (trả lỗi / bỏ qua); env truyền vào agent theo allow-list; `~/.herd/profiles/` quyền `0700`; không dùng cờ bỏ qua duyệt.

## 6. Lộ trình (thay Roadmap trong README)

- **M-1 Khảo sát** — phần lớn xong (`docs/PLAN.md`). Còn: agy chờ 30 phút, tách config agy, `CLAUDE_CONFIG_DIR` riêng, chạy thử Codex (đầu M3), mẫu lỗi hết quota thật.
- **M0 Nền**: `herd.toml`, profile + `profile check` (kể cả lượt thử kiểm chứng duyệt) / `profile login`, worktree manager, SQLite store, supervisor tách rời.
- **M1 Một agent / task**: adapter `claude` + hộp duyệt (`watch`/`approve`/`deny`/`answer`), verify, `compare`/`diff`/`pick`/`merge`.
- **M2 Plan**: `herd plan` / `edit` / `approve`, phụ thuộc giữa task.
- **M3 Nhiều agent**: adapter `codex` (app-server), `antigravity`, `local`; fan-out `--agents`; `reassign` kèm ngữ cảnh.
- **M4**: TUI, mode `pr` qua `gh`, sandbox Linux, nâng lên daemon nếu cần realtime.

## 7. Để lại cho người xây

- Schema SQLite và định dạng chi tiết của plan TOML, `verify.json`.
- Cách supervisor tách rời trên từng OS (setsid / double-fork; Windows: best effort).
- Cách nhận biết "output cuối là câu hỏi" ở cơ chế dự phòng (heuristic).
- Cách gửi ghi chú `--all` vào run đang chạy với từng CLI (Claude: message `user` qua stream-json stdin; agy: chưa rõ ACP có nhận prompt chen giữa lượt không; Codex: xác định ở M3; nếu CLI không hỗ trợ thì giao ở lần trả lời request kế tiếp của run đó).
- Bố cục crate (có thể giữ `herd-core`, `herd-git`, `herd-adapters`, `herd-approvals`, `herd-verify`, `herd-store`, `herd-cli`).
