# herd — Kết quả khảo sát M-1

Ngày: 2026-12-11 · Máy: macOS 14.4 (Darwin 23.4), có managed policy cho Claude Code.
Thiết kế liên quan: [`superpowers/specs/2026-12-11-herd-redesign-design.md`](superpowers/specs/2026-12-11-herd-redesign-design.md).
Fixture: [`m1/fixtures/`](m1/fixtures/) · Script thử: [`m1/probes/`](m1/probes/).

## Tóm tắt

| Câu hỏi | Claude Code | Codex | Antigravity (`agy`) |
|---|---|---|---|
| Có trên máy | 2.1.319, đã đăng nhập lại | **chưa cài** | 1.5.2, đã đăng nhập |
| Kênh duyệt quyền khi đang chạy | **SDK host qua `stream-json`**: `--permission-prompt-tool stdio`, `control_request{can_use_tool}` / `control_response` — **đã chạy thử** | `codex app-server` JSON-RPC — *tài liệu* | **`agy acp`** → `session/request_permission` — **đã chạy thử** |
| Agent có chờ được lâu? | **Đã thử chờ 3 phút: OK.** Tài liệu: permission prompt không bao giờ timeout | Chờ client trả lời; không có client → lệnh bị từ chối | **Đã thử: chờ 5 phút OK; vẫn chờ (không huỷ, không lỗi) sau 15 phút.** Mốc 30 phút chưa xác nhận — lần thử 31 phút bị chính script dừng ở 900 s (đã sửa, biến `CALL_TIMEOUT`) |
| Hỏi người dùng (`ask_user`) | Tool có sẵn `AskUserQuestion` qua cùng kênh `can_use_tool`, trả lời bằng `updatedInput.answers` — **đã chạy thử: OK**, không cần MCP | `item/tool/requestUserInput` | MCP server do herd truyền trong `session/new` — **đã chạy thử: OK** |
| Từ chối | **Đã thử:** `{"behavior":"deny","message":…}` → lệnh không chạy, `result.permission_denials` liệt kê | `decline` (tiếp tục lượt) / `cancel` (dừng lượt) | **Đã thử:** tool `failed` kèm thông báo "user denied…" |
| Tách tài khoản | `CLAUDE_CONFIG_DIR` | `CODEX_HOME` | `agy acp --app-data-dir / --gemini-dir` — *chưa thử* |

## Phát hiện và quyết định

### 1. Claude: dùng SDK host qua stdio, **bỏ MCP `--permission-prompt-tool`**

- Thử `claude -p --permission-prompt-tool mcp__herdprobe__approve` → **"MCP server blocked by enterprise policy"**. Trên máy có managed policy, MCP server tự viết có thể bị chặn hoàn toàn.
- `--permission-prompts host` (mặc định) cho phép "SDK host" trả lời qua `--input-format stream-json`: Claude gửi `control_request` (`can_use_tool`) ra stdout, host trả `control_response` vào stdin. Supervisor của herd vốn đã giữ stdin/stdout của process → **không cần `herd __mcp` cho Claude**.
- Tài liệu: permission prompt **không timeout**; `AskUserQuestion` đi qua cùng kênh → câu hỏi của Claude về hộp duyệt mà không cần tool riêng.
- `initialize` trả `pending_permission_requests` → supervisor khởi động lại vẫn nhận lại yêu cầu đang chờ (v2.1.268+).
- **Đã chạy thật** (`m1/probes/claude_host_probe.py`): duyệt, từ chối, chờ 3 phút, `AskUserQuestion` đều đúng.
- **Phát hiện quan trọng — cấu hình của người dùng âm thầm duyệt thay herd.** Ba lớp đều đã gặp trong lúc thử, mỗi lớp làm Bash chạy mà không có `can_use_tool` nào:
  1. `permissions.defaultMode = "auto"` trong `~/.claude/settings.json` → herd phải luôn truyền `--permission-mode` tường minh (`acceptEdits`, khớp quyết định "tự duyệt sửa file trong worktree").
  2. Hook `PreToolUse` của người dùng (công cụ viết lại lệnh) trả "allow" → dùng `--setting-sources project,local` hoặc `CLAUDE_CONFIG_DIR` riêng để không nạp settings cấp user.
  3. Sandbox của Claude Code với `autoAllowBashIfSandboxed` → truyền `--settings '{"sandbox":{"autoAllowBashIfSandboxed":false}}'`.
  Ngoài ra `acceptEdits` tự duyệt lệnh Bash ghi file trong thư mục làm việc (vd. `echo … > file`) — chấp nhận được vì nằm trong worktree, nhưng phải ghi vào transcript.
  Plugin do tổ chức quản lý vẫn được nạp; managed settings có thể ghi đè các cờ trên → `herd profile check` phải chạy một lượt thử (lệnh vô hại, trả lời deny) và đánh dấu profile `unsafe-auto-approve` nếu không nhận được `can_use_tool`.
- Fixture lỗi đăng nhập hết hạn (map sang `AuthExpired`): `m1/fixtures/claude/auth_expired_result.json` — `result.is_error = true`, `result` chứa "Failed to authenticate: this login reached its time limit…".

### 2. Antigravity: dùng **`agy acp`**, không dùng `agy -p`

- `agy acp` là server Agent Client Protocol qua stdio. Luồng đã chạy thử: `initialize` → `session/new {cwd, mcpServers}` → `session/prompt` → agent gửi `session/request_permission` với `toolCall` (`kind`: `execute` / `edit` / …, `rawInput`, `locations`) và `options` (`allow_once` / `reject_once`) → herd trả `{"outcome":{"outcome":"selected","optionId":…}}`.
- **Mọi thứ đều xin quyền**: chạy lệnh, ghi file (`write_file`, có `Path` + `Content`), và **gọi MCP tool** (`call_mcp_tool`, kể cả `ask_user` của herd). → Broker phải tự duyệt `ask_user` của chính herd, và tự duyệt `edit` khi mọi `locations` nằm trong worktree.
- **Thay đổi so với thiết kế:** agy **có** duyệt quyền giữa chừng → không cần chế độ "allow-list + notice". Bỏ `interactive_approval = false` cho agy (giữ cơ chế đó cho CLI nào sau này không hỗ trợ).
- **Rủi ro:** phiên ACP nạp cả **MCP server toàn cục của người dùng** (thấy `agentmemory` trong lần thử). → Mỗi profile agy phải dùng `--app-data-dir` / `--gemini-dir` riêng (cần thử: còn đăng nhập không, keychain có dùng chung không). Trong lúc chưa tách được: broker **hỏi người dùng** với mọi `call_mcp_tool` không thuộc server `herd`.
- `session/new` trả danh sách model; `initialize` báo `loadSession`, `resume`, `fork` → resume phiên khả thi qua ACP.
- Lỗi non-TTY của `agy -p`: không gặp với `agy acp` (chạy qua pipe bình thường).

### 3. Codex: `codex app-server` (chưa chạy thử — chưa cài)

- Request duyệt: `item/commandExecution/requestApproval`, `item/fileChange/requestApproval`; quyết định `accept` / `acceptForSession` / `decline` (agent tiếp tục) / `cancel` (dừng lượt). Không có client đủ khả năng → lệnh bị từ chối (không treo).
- Luồng "managed human command checkpoint" yêu cầu `initialize` với `experimentalApi: true`, `requiredHumanApproval: true` — **API thử nghiệm**, dễ đổi.
- Cần cài `codex` và chạy thử ở đầu M3.

### 4. Local model: dùng **Codex** với provider local

- Codex có sẵn provider `ollama` / `lmstudio` (`--oss`) và cho khai báo provider tuỳ chỉnh `[model_providers.<name>]` (`base_url`) cho vLLM / llama.cpp → adapter `local` = adapter `codex` + `CODEX_HOME` riêng có cấu hình provider. Một luồng duyệt chung, không phải viết adapter thứ tư.
- Cần kiểm: `wire_api` của provider tuỳ chỉnh (`responses` vs chat completions) với từng server local; model local phải hỗ trợ tool calling.
- Phương án dự phòng: opencode.

### 5. Hướng thống nhất về sau (ghi nhận, chưa quyết)

agy nói ACP. Có adapter ACP cộng đồng cho Claude Code và Codex. Nếu sau này muốn một giao thức duy nhất, herd có thể là một ACP client cho mọi agent. MVP vẫn dùng giao thức native của từng CLI để giữ nguyên tắc "chạy CLI chính chủ".

## Ảnh hưởng tới thiết kế (cần cập nhật spec + README khi chốt)

1. Adapter `claude`: `claude -p --input-format stream-json --output-format stream-json --verbose --permission-prompt-tool stdio --permission-mode acceptEdits --setting-sources project,local --strict-mcp-config --settings '{"sandbox":{"autoAllowBashIfSandboxed":false}}'`, trả lời `can_use_tool` qua stdin; không dùng `herd __mcp` cho Claude. `profile check` kiểm chứng rằng yêu cầu duyệt thật sự tới herd.
2. Adapter `antigravity`: `agy acp` thay `agy -p`; có duyệt giữa chừng và `ask_user` qua MCP.
3. `herd __mcp` chỉ còn dùng cho `ask_user` của agy (và Codex nếu cần).
4. Adapter `local` = Codex + provider local.
5. Mô hình "chờ chặn" là cơ chế chính cho cả ba (chờ xác nhận 31 phút với agy và chạy thật với Claude).
6. Tách config agy theo profile để không nạp MCP toàn cục của người dùng.

## Còn mở

- [x] Claude: chạy thật SDK host (`can_use_tool`, `AskUserQuestion`, deny, chờ 3 phút)
- [ ] Claude: thử `CLAUDE_CONFIG_DIR` riêng (đăng nhập riêng cho profile) thay cho `--setting-sources`
- [ ] agy: chạy lại thử chờ 31 phút (`CALL_TIMEOUT=2400 DELAY=1860`); thử `--app-data-dir` / `--gemini-dir`
- [ ] Codex: chạy `docs/m3/probes/codex_app_server_probe.py`, thay fixture `_verified: false` trong `docs/m3/fixtures/codex/`, đối chiếu và sửa adapter nếu khác
- [ ] Nghiệm thu M3 với CLI thật: agy (`profile check` + approve một lệnh + một `ask_user`, kiểm transcript không có token), Codex, local (Ollama), `herd reassign` sau abort
- [ ] Xác nhận agy / codex thật tạo yêu cầu `COMMAND` với prompt probe ("Use the Bash tool" là cách nói của claude)
- [ ] Nghiệm thu M4: chạy `docs/m4/probes/agy_isolation.md` (hai profile agy có `home` riêng không lẫn credential / MCP toàn cục; keychain có bị dùng chung không) rồi ghi kết quả ở đây
- [ ] Nghiệm thu M4: mở một PR thật bằng `merge.strategy = "pr"` trên một repo thử có remote GitHub (`gh` đã đăng nhập): `herd merge` → PR xuất hiện, `herd status` hiện `pr <url>`; merge PR trên GitHub, `git pull`, `herd merge` lần nữa → task `Merged`
- [ ] Nghiệm thu M5: chạy `herd tui` trên một repo có run `claude` thật (profile đã `profile check`): duyệt một COMMAND (`y` rồi `y`), từ chối một request (`n`, có và không có lý do), trả lời một QUESTION (`a`) và một QUESTION với `A` (`answer --all`, task thuộc plan), xem log / diff (`l` / `d`); thoát bằng `Ctrl-C` (và bằng `q`) rồi kiểm tra terminal trở lại bình thường (con trỏ, echo, không còn alternate screen); chạy `herd approve` ở shell khác lúc thanh xác nhận đang mở và kiểm tra TUI hiện lỗi thay vì ghi đè. **Chưa làm** — người dùng sẽ ghi kết quả ở đây
- [ ] Nghiệm thu M6: chạy `docs/m6/probes/resume.md` với CLI thật: `herd resume` sau `kill -9` supervisor cho claude (`--resume` ở chế độ SDK stream-json), codex (`thread/resume`), agy (`session/load`) và local; kiểm agent nhớ ngữ cảnh, transcript có dòng `stream:"herd"`; park (`blocking_approval = false`): CLI thật có kết thúc lượt khi nhận `PARK_MESSAGE` không, lượt sau có chạy lệnh được duyệt không
- [ ] Nghiệm thu M7: chạy `docs/m7/probes/sandbox.md` trên một máy Linux thật (hoặc VM Lima `herd-landlock`) với CLI thật đã đăng nhập: bật `sandbox = true` cho từng profile claude / agy / codex, chạy một task nhỏ, tìm `Permission denied` ngoài ý muốn trong transcript, thêm đường dẫn cần thiết vào `sandbox_write` và ghi danh sách đó ở đây. Kiểm thêm: agy với sandbox vẫn gọi được `ask_user` (ghi DB); `profile check` (deny-probe dưới sandbox) vẫn đạt
- [ ] Mẫu lỗi hết quota thật của cả ba CLI (chỉ thu được khi thực sự chạm hạn mức)
