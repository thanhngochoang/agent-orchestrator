# herd

> Orchestrator viết bằng Rust, cho nhiều AI coding agent cùng làm việc trên **một repo** — mỗi agent đăng nhập bằng **CLI chính chủ** của nó: **Claude Code**, **Codex**, **Antigravity CLI**, và **local model** (qua một CLI agent có sẵn trỏ vào Ollama, llama.cpp, vLLM, LM Studio).

**Trạng thái:** đã có M0 (nền) và M1 (một agent `claude` mỗi task: hộp duyệt, verify, `compare` / `diff` / `pick` / `merge`); xem [Roadmap](#roadmap). Thiết kế chi tiết đã duyệt: [`docs/superpowers/specs/2026-12-11-herd-redesign-design.md`](docs/superpowers/specs/2026-12-11-herd-redesign-design.md) — khi README và tài liệu đó lệch nhau, tài liệu thiết kế là chuẩn.

### Ý tưởng

**`herd` điều phối, người dùng quyết định.**

1. Một agent (mặc định Claude) **lập plan** → bạn sửa / duyệt → `herd` chia task.
2. Mỗi task chạy trên **một agent**, hoặc **nhiều agent song song** để so sánh — mỗi agent một `git worktree` riêng.
3. **Hộp duyệt chung:** câu hỏi và yêu cầu xin quyền của mọi agent đang chạy về một chỗ; agent đứng chờ tới khi bạn trả lời.
4. Agent xong → `herd` chạy verify (build/test/lint) → bày **kết quả test + diff** để bạn so sánh, **chọn** bản tốt nhất, rồi merge.

`herd` không tự merge, không tự review, không tự chuyển task sang agent khác, không tự viết agent loop.

---

## Mục lục

1. [Related work](#related-work)
2. [Nguyên tắc thiết kế](#nguyên-tắc-thiết-kế)
3. [Agent được hỗ trợ](#agent-được-hỗ-trợ)
4. [Kiến trúc](#kiến-trúc)
5. [Vòng đời](#vòng-đời)
6. [Hộp duyệt](#hộp-duyệt)
7. [Cài đặt](#cài-đặt)
8. [Thiết lập tài khoản](#thiết-lập-tài-khoản)
9. [Cấu hình `herd.toml`](#cấu-hình-herdtoml)
10. [Sử dụng](#sử-dụng)
11. [Hết quota & lỗi](#hết-quota--lỗi)
12. [Bảo mật](#bảo-mật)
13. [Chính sách nhà cung cấp](#chính-sách-nhà-cung-cấp)
14. [Cấu trúc mã nguồn](#cấu-trúc-mã-nguồn)
15. [Roadmap](#roadmap)
16. [Non-goals](#non-goals)

---

## Related work

Tình trạng tại thời điểm viết (12/2026). Thông tin về sao/trạng thái có thể đã thay đổi.

| Dự án | Ngôn ngữ / License | Làm tốt | Khác `herd` ở đâu |
|---|---|---|---|
| [Orkestra](https://github.com/andyyaro/orkestra) | Python, Apache-2.0 | Adapter Claude Code / Codex / Antigravity, không đọc token, verify do kernel chạy, merge qua integration branch | Tự lập kế hoạch và tự review; `herd` để người dùng duyệt plan, trả lời agent giữa chừng và tự chọn kết quả |
| [Vibe Kanban](https://github.com/BloopAI/vibe-kanban) | Rust + TypeScript, Apache-2.0 | Kanban board, worktree mỗi task, trait `Executor` chuẩn hoá CLI khác nhau | Web UI, không headless; community maintained từ 04/2026 |
| [Orca](https://github.com/stablyai/orca) | Desktop app | Chạy nhiều agent song song trong worktree, so sánh diff | GUI; không có plan, hộp duyệt chung hay verify |
| [workmux](https://github.com/raine/workmux) | Rust, MIT | Worktree + tmux, hỗ trợ `agy`, worker pool | Tầng workspace, không có task, verify hay hộp duyệt |
| [Claude Squad](https://github.com/smtg-ai/claude-squad) | Go, AGPL-3.0 | Nhiều phiên agent tương tác, mỗi phiên một worktree + tmux | Mỗi phiên một tmux pane; không có hộp duyệt chung, verify, so sánh |
| [git-paw](https://docs.rs/crate/git-paw) | Rust | Worktree + tmux pane cho nhiều AI CLI | Chưa có Antigravity, local model |

Tham khảo khi build: executor của Vibe Kanban (parse output Claude Code / Codex, tái sử dụng có ghi nguồn theo Apache-2.0), `docs/PROVIDERS.md` của Orkestra (điều khoản nhà cung cấp), lifecycle hook cho `agy` của workmux.

## Nguyên tắc thiết kế

| # | Nguyên tắc | Hệ quả |
|---|---|---|
| 1 | **Không chạm vào token** | `herd` không đọc, lưu, forward hay làm mới OAuth token. Chỉ spawn CLI chính chủ; CLI tự xác thực bằng credential trong config dir của nó. |
| 2 | **Cô lập bằng worktree** | Mỗi run = 1 branch + 1 `git worktree`. Agent không bao giờ ghi vào working tree chính. |
| 3 | **Người dùng quyết định** | Duyệt plan, trả lời câu hỏi, duyệt quyền, chọn kết quả, xác nhận merge. `herd` chỉ gợi ý. |
| 4 | **Không bỏ qua duyệt** | Không dùng `--dangerously-skip-permissions` hay cờ tương đương. |
| 5 | **Quan sát được** | Mọi run có transcript JSONL, diff, kết quả verify trong `.herd/runs/`. |

## Agent được hỗ trợ

| Adapter | Cách chạy | Duyệt quyền / hỏi giữa chừng | Tách tài khoản |
|---|---|---|---|
| `claude` | `claude -p --input-format stream-json --output-format stream-json --verbose --permission-prompt-tool stdio` (herd là "SDK host") | `can_use_tool` qua stdin/stdout → hộp duyệt; câu hỏi qua tool có sẵn `AskUserQuestion` — **đã chạy thử** | `CLAUDE_CONFIG_DIR` riêng mỗi profile |
| `codex` | `codex app-server` (JSON-RPC qua stdio) | Request duyệt của app-server → hộp duyệt (`codex exec` từ chối mọi yêu cầu duyệt nên không dùng) — theo tài liệu, chưa chạy thử | `CODEX_HOME` riêng mỗi profile |
| `antigravity` | `agy acp` (Agent Client Protocol qua stdio), cwd = worktree | `session/request_permission` → hộp duyệt; câu hỏi qua tool `ask_user` của `herd __mcp` — **đã chạy thử** | 1 profile / user OS tới khi xác nhận `--app-data-dir` / `--gemini-dir` |
| `local` | Adapter `codex` với provider local: `ollama` / `lmstudio` có sẵn, hoặc provider tự khai báo (`base_url`) cho vLLM / llama.cpp | Như `codex` | Như `codex` |

> Flag CLI thay đổi theo phiên bản. Khi khởi động, mỗi adapter chạy `--version` và kiểm tra các flag nó cần; nếu thiếu, profile bị đánh dấu `unsupported` thay vì chạy sai.

### Ghi chú Antigravity

Khảo sát M-1 (agy 1.5.2, chi tiết trong [`docs/PLAN.md`](docs/PLAN.md)): dùng `agy acp` thay `agy -p`. Luồng `initialize` → `session/new {cwd, mcpServers}` → `session/prompt`. agy xin quyền cho **mọi** hành động — chạy lệnh, ghi file, kể cả gọi MCP tool — và chờ ít nhất 15 phút không timeout. `session/new` nạp MCP server do herd truyền (dùng cho `ask_user`), nhưng **cũng nạp MCP server toàn cục của người dùng** → cần tách config theo profile. Phiên resume được (`session/load` / `resume`). Chạy qua pipe bình thường, không gặp lỗi non-TTY như `agy -p`. Tín hiệu hết quota **chưa được tài liệu hoá**.

## Kiến trúc

Không có daemon. Mỗi run được giám sát bởi một tiến trình tách rời; mọi tiến trình giao tiếp qua SQLite (`.herd/herd.db`, WAL) và file.

```
herd plan / plan approve / task add      (CLI, ngắn hạn)
        │ ghi task, spawn
        ▼
herd __supervise <run-id>   ×N            (tách khỏi terminal, sống suốt một run)
   ├─ spawn CLI agent trong worktree      → transcript.jsonl
   ├─ nói giao thức duyệt của CLI qua stdio (Claude: can_use_tool · agy: ACP · Codex: app-server)
   │                                      ⇄ bảng Request trong herd.db
   └─ agent xong → chạy verify            → diff.patch, verify.json

herd __mcp --run <run-id>                 (do agy spawn, stdio MCP)
   └─ tool ask_user: chỉ tạo câu hỏi và đọc câu trả lời của run đó

herd watch / approve / deny / answer     (CLI) ⇄ herd.db
herd compare / diff / pick / merge       (CLI) ← .herd/runs/
```

Đóng terminal hay rớt SSH không làm mất run. Có thể nâng lên daemon sau mà không đổi cấu trúc `.herd/`.

## Vòng đời

- **Plan:** `Drafting → Draft → Approved` (hoặc `Rejected`).
- **Task:** `Pending → Running → Ready → Picked → Merged`, cùng `Discarded`, `Blocked`.
- **Run** (một task × một profile; worktree `.herd/worktrees/<task>-<profile>`, branch `herd/<task>/<profile>`):

```
Starting → Running ⇄ Waiting → Verifying → Done{verify: pass | fail}
                                        └→ Failed{kind} | Aborted
```

`Waiting` = agent đang chờ bạn trả lời một request. Task có `depends_on` chỉ bắt đầu khi task cha đã **merged**, và tạo worktree từ `main` mới.

## Hộp duyệt

Mọi request của mọi run về một chỗ: lệnh cần chạy, sửa file ngoài worktree, câu hỏi, thông báo.

```
herd watch
#33  task-12  codex-plus  QUESTION  File CSV dùng dấu ; hay , ?
#34  task-13  claude-max  COMMAND  cargo add csv
herd answer 33 "dùng ;"     herd approve 34     herd deny 35 "lý do"
herd show 34                # xem đầy đủ một request (summary không cắt, detail JSON)
```

Nhãn loại request: `COMMAND`, `FILE`, `PERMISSION`, `QUESTION`, `NOTICE`. Văn bản do agent viết được làm sạch trước khi in (ký tự điều khiển, ký tự định dạng Unicode như bidi override / zero-width → `�`); summary dài bị cắt ở 120 ký tự trong danh sách, `herd show <id>` in đầy đủ.

- **Tự duyệt:** sửa file trong worktree của run, **trừ** mọi đường dẫn có thành phần `.git` hoặc `.claude` (so không phân biệt hoa thường, cả đường dẫn gốc lẫn sau khi resolve symlink) — những file đó luôn hỏi bạn; lệnh khớp `auto_approve` (argv-prefix, không bao giờ khi lệnh chứa `;` `&&` `||` `|` `` ` `` `$(` `>` `<`, không bao giờ khi gọi `herd`). Quy tắc đường dẫn chỉ áp cho **yêu cầu sửa file**; code chạy bởi một lệnh đã được duyệt (hoặc khớp `auto_approve`) có thể ghi bất kỳ đâu nó có quyền.
- **Hết hạn:** request chờ quá `approval_timeout` (mặc định 30 phút) → tự từ chối.
- **Câu trả lời** chỉ gửi cho agent đã hỏi; `--all` gửi thêm như ghi chú cho mọi run đang chạy cùng plan (M2, cần plan).
- Agent được dặn hỏi khi thiếu thông tin, không tự đoán (Claude: `AskUserQuestion`; agy: `ask_user`). Nếu agent kết thúc lượt bằng câu hỏi thay vì gọi tool, run vào `Waiting` và `herd` resume phiên khi bạn trả lời (M2/M3; M1 chưa có resume).

## Cài đặt

Yêu cầu:

- Rust stable (edition 2024)
- `git` ≥ 2.36
- Tùy agent dùng: Claude Code CLI (`claude`), Codex CLI (`codex`), Antigravity CLI (`agy`), và cho local model: một server OpenAI-compatible (Ollama, llama.cpp `llama-server`, vLLM, LM Studio) cùng CLI agent sẽ trỏ vào nó

```bash
git clone <repo-url> herd && cd herd
cargo install --path crates/herd-cli
herd --version
```

## Thiết lập tài khoản

Mỗi tài khoản là một **profile** với config dir riêng, nên credential không lẫn nhau và không lẫn với CLI bạn dùng hằng ngày. Đăng nhập luôn do CLI chính chủ thực hiện.

```bash
herd profile add claude-max --kind claude
#   → CLAUDE_CONFIG_DIR=~/.herd/profiles/claude-max claude   rồi /login

herd profile add codex-plus --kind codex
#   → CODEX_HOME=~/.herd/profiles/codex-plus codex login

herd profile add agy-google --kind antigravity
#   → agy   (đăng nhập tương tác một lần; agy acp dùng lại credential đã cache)

herd profile add local-qwen --kind local --endpoint http://localhost:11434/v1 --model qwen2.5-coder:32b

herd profile check     # CLI có, đã đăng nhập, flag cần thiết có, endpoint sống
                       # (M0 chỉ kiểm tra tĩnh; lượt thử duyệt trả deny có từ M1)
herd profile login <id>   # đăng nhập lại khi profile ở trạng thái needs-login
```

## Cấu hình `herd.toml`

Đặt ở gốc repo. Ví dụ minh hoạ — schema cuối chốt khi implement.

```toml
[project]
main_branch      = "main"
worktree_root    = ".herd/worktrees"   # đường dẫn tương đối, không có ".."; herd tự git-ignore .herd/
max_parallel     = 4                   # tổng số run cùng lúc
approval_timeout = "30m"

[verify]
commands = ["cargo build --all-targets", "cargo test", "cargo clippy -- -D warnings"]
timeout  = "15m"

[merge]
strategy = "rebase"        # rebase (rồi fast-forward) | merge | squash | pr — M1 chỉ có "rebase"
delete_branch_after_merge = true

[profiles.claude-max]
kind           = "claude"
config_dir     = "/Users/you/.herd/profiles/claude-max"   # đường dẫn tuyệt đối, không mở rộng ~; `herd profile add` tự điền
max_concurrent = 2
auto_approve   = ["cargo test", "cargo build", "git diff", "git status"]

[profiles.codex-plus]
kind           = "codex"
home           = "/Users/you/.herd/profiles/codex-plus"   # đường dẫn tuyệt đối
max_concurrent = 1
auto_approve   = ["cargo test"]

[profiles.agy-google]
kind           = "antigravity"
model          = "default"
auto_approve   = ["cargo test"]
max_concurrent = 1

[profiles.local-qwen]
kind           = "local"
home           = "/Users/you/.herd/profiles/local-qwen"   # đường dẫn tuyệt đối (CODEX_HOME riêng)
endpoint       = "http://localhost:11434/v1"
model          = "qwen2.5-coder:32b"
max_concurrent = 1

[routing]
planner = "claude-max"     # agent lập plan
```

## Sử dụng

```bash
# Lập plan (Claude), sửa, duyệt → chia việc
herd plan "Thêm endpoint export CSV cho contacts, kèm test và docs"
herd plan edit plan-7
herd plan approve plan-7

# Hoặc thêm task lẻ; --agents để nhiều agent cùng làm một task
herd task add "Viết unit test cho ContactExporter" --agents codex-plus,local-qwen --scope src/export/

# Trả lời agent đang chạy
herd watch
herd approvals
herd approve 31 | herd deny 32 "lý do" | herd answer 33 "..."   # --all: M2

# Theo dõi
herd status
herd logs task-12 --agent codex-plus -f

# So sánh, chọn, merge
herd compare task-12          # agent | trạng thái | verify từng lệnh | diff stat | thời gian
herd diff task-12 --agent codex-plus
herd pick task-12 codex-plus
herd merge task-12 [--yes]    # rebase lên main, verify lại, xác nhận, fast-forward

# Dọn dẹp
herd abort task-13 [--agent x]   # dừng run, giữ branch
herd clean                       # xoá worktree của run bị abort và run không được chọn, giữ branch
```

Ví dụ `herd compare task-12`:

```
AGENT       STATE               #1  #2    #3  DIFF      TIME
claude-max  done                ok  ok    ok  +188 -12  7m10s
codex-plus  done                ok  fail  —   +143 -9   5m02s
local-qwen  failed:task-failed  —   —     —   +96 -4    3m48s

#1  cargo build --all-targets
#2  cargo test
#3  cargo clippy -- -D warnings
```

Mỗi cột `#n` là một lệnh trong `[verify].commands` (chú thích ở dưới bảng): `ok`, `fail`, `timeout`, hoặc `—` khi lệnh không chạy (bị bỏ qua sau lệnh fail đầu tiên, hoặc run không tới bước verify). herd không đếm số test.

`herd merge` (M1 chỉ có `merge.strategy = "rebase"`; strategy khác báo `not implemented yet`): commit thay đổi bạn tự sửa trong worktree (nếu có), rebase branch của run lên `main` (xung đột → task giữ `Picked`, đánh dấu conflict), chạy lại verify (`verify-merge.json`), hỏi `Fast-forward main to <sha> (...)? [y/N]`, rồi mới fast-forward `main`. Không có TTY thì phải truyền `--yes`. Lỗi ở bất kỳ bước nào trước fast-forward thì `main` và working tree chính không đổi.

## Hết quota & lỗi

- Adapter phân loại lỗi qua `classify_failure`: `QuotaExhausted{retry_after}`, `AuthExpired`, `ContextOverflow`, `ToolError`, `TaskFailed`, `Unknown`.
- `QuotaExhausted` → run `Failed`, profile `cooldown`. `herd` **không tự chuyển** — nó gợi ý `herd reassign task-12 --to <profile>`. Run mới nhận prompt gốc + diff dở dang + tóm tắt log của run cũ, để làm tiếp thay vì làm lại.
- `AuthExpired` → profile `needs-login`; chạy `herd profile login <id>`.
- Supervisor chết (heartbeat cũ, PID không còn) → run `Failed{SupervisorLost}`, request đang chờ hết hạn.

> Hạn mức thực tế do nhà cung cấp quyết định. `herd` không đoán số token còn lại; nó phản ứng theo tín hiệu lỗi.

## Bảo mật

- **Không lưu token.** `herd` chỉ lưu đường dẫn config dir; không xử lý bất kỳ yêu cầu làm mới token nào từ CLI.
- `~/.herd/profiles/` tạo với quyền `0700`.
- Biến môi trường truyền vào agent và verify theo **allow-list**.
- Hộp duyệt một chiều: agent chỉ tạo request; `herd approve/deny/answer` từ chối chạy bên trong agent (`HERD_RUN_ID`) và cần TTY. (Token riêng mỗi run cho `herd __mcp` là kế hoạch của M3.) **Giới hạn thiết kế:** một agent có pty có thể vượt qua chặn `HERD_RUN_ID` bằng `env -u HERD_RUN_ID herd approve …`; chặn này chỉ ngăn lỗi vô tình, không phải ranh giới bảo mật.
- **Verify chạy code do agent viết mà không hỏi.** `[verify].commands` (cả lần verify lại trong `herd merge`) chạy trong worktree với code agent vừa viết (build script, test, ...). Chỉ verify run của agent bạn tin ở mức đó. Sau mỗi lệnh, herd kill cả process group của lệnh đó.
- **Quy tắc đường dẫn chỉ chặn yêu cầu sửa file**, không chặn code do lệnh được duyệt chạy.
- **Profile chưa từng probe được coi là dùng được.** Chạy `herd profile check` trước khi giao việc. Lượt probe chạy trong một thư mục rỗng tạm thời, nên quy tắc trong `.claude/settings*.json` của **project** không được probe kiểm tra.
- herd tự gọi git trên worktree của run với git dir lấy từ repo chính (không tin file `.git` trong worktree, agent có thể sửa nó), tắt hook và `core.fsmonitor`, và chỉ commit khi HEAD của worktree đúng là branch `herd/<task>/<profile>`.
- **Cấu hình của người dùng có thể âm thầm duyệt thay herd** (M-1 đã gặp: Claude `defaultMode = auto`, hook `PreToolUse` trả allow, sandbox tự duyệt Bash; agy nạp MCP toàn cục). herd cô lập cấu hình của từng CLI, và `herd profile check` chạy một lượt thử có trả **deny**: không nhận được yêu cầu duyệt → profile bị đánh dấu `unsafe-auto-approve` và không được dùng.
- Lệnh verify do planner viết vào plan mà không có trong `herd.toml` phải được xác nhận riêng khi duyệt plan.
- Linux: tùy chọn sandbox (landlock / bubblewrap) — xem Roadmap.

## Chính sách nhà cung cấp

`herd` được thiết kế để tuân thủ điều khoản, nhưng **người dùng chịu trách nhiệm** kiểm tra điều khoản hiện hành:

- **Anthropic:** OAuth token của gói subscription chỉ dùng cho Claude Code và Claude.ai. `herd` không trích hay tái sử dụng token — nó chạy chính Claude Code CLI. Usage headless (`claude -p`) được tính vào pool usage riêng.
- **OpenAI:** Codex CLI hỗ trợ cả ChatGPT sign-in lẫn API key; OpenAI khuyến nghị API key cho workflow tự động.
- **Google (Antigravity):** CLI hỗ trợ tài khoản Google và API key. Điều khoản dùng hạn mức gói cá nhân cho automation chưa được xác nhận — kiểm tra trước khi chạy tự động dài hạn.
- **Không hỗ trợ** xoay vòng nhiều tài khoản của cùng một nhà cung cấp để vượt rate limit.

## Cấu trúc mã nguồn

```
herd/
├── Cargo.toml                 # workspace
├── crates/
│   ├── herd-core/             # Plan, Task, Run, Request, state machine, scheduling theo max_parallel/scope
│   ├── herd-git/              # worktree, branch, rebase/merge, conflict detection (gọi lệnh git)
│   ├── herd-adapters/
│   │   ├── claude/            # claude -p stream-json, control protocol (can_use_tool)
│   │   ├── codex/             # codex app-server JSON-RPC client (+ cấu hình provider local)
│   │   └── antigravity/       # agy acp — ACP client
│   ├── herd-approvals/        # broker, MCP server ask_user (herd __mcp), auto_approve matching
│   ├── herd-verify/           # chạy verify commands, thu kết quả
│   ├── herd-store/            # SQLite: plans, tasks, runs, requests; transcript JSONL
│   └── herd-cli/              # clap CLI, supervisor (herd __supervise); ratatui TUI sau
└── docs/
    ├── PLAN.md                # kết quả khảo sát M-1
    ├── m1/                    # fixture + script thử của M-1
    └── superpowers/specs/     # tài liệu thiết kế
```

Crate dự kiến: `tokio`, `serde` / `serde_json`, `toml`, `clap`, `sqlx` (SQLite), `tracing`, một thư viện MCP server, `shell-words`, `ratatui` (giai đoạn sau).

## Roadmap

**M-1 — Khảo sát**
Kết quả: [`docs/PLAN.md`](docs/PLAN.md), fixture trong `docs/m1/fixtures/`.
- [x] Kênh duyệt quyền thực tế: Claude (SDK host qua stdio), agy (`agy acp`) — đã chạy thử; Codex (`app-server`) — theo tài liệu
- [x] agy có MCP và duyệt headless; không gặp lỗi non-TTY với `agy acp`
- [x] Chọn CLI cho local model: Codex với provider local
- [ ] agy chờ duyệt 30 phút (đã xác nhận ≥ 15 phút)
- [ ] Tách config agy theo profile; thử `CLAUDE_CONFIG_DIR` riêng
- [ ] Chạy thử `codex app-server` (đầu M3)
- [ ] Mẫu lỗi hết quota thật làm fixture cho `classify_failure` (đã có mẫu `AuthExpired` của Claude)

**M0 — Nền**
- [x] `herd.toml`, profile + `profile check/login` (check tĩnh; lượt thử duyệt ở M1)
- [x] Worktree manager, SQLite store, supervisor tách rời + heartbeat

**M1 — Một agent mỗi task**
- [x] Adapter `claude` + hộp duyệt (`watch` / `approve` / `deny` / `answer`)
- [x] Verify, `compare` / `diff` / `pick` / `merge` (`merge.strategy = "rebase"`)

**M2 — Plan**
- [ ] `herd plan` / `edit` / `approve`, phụ thuộc giữa task, kiểm tra scope
- [ ] `herd answer --all`; resume phiên khi agent kết thúc lượt bằng câu hỏi (M2/M3)

**M3 — Nhiều agent**
- [ ] Adapter `codex` (app-server), `antigravity`, `local`
- [ ] Fan-out `--agents`; `herd reassign` kèm ngữ cảnh

**M4 — Trải nghiệm**
- [ ] TUI (ratatui), mode `pr` qua `gh`, sandbox Linux, daemon nếu cần realtime
- [ ] Nhiều profile Antigravity (khi CLI hỗ trợ tách config dir)

## Non-goals

- Không thay thế Claude Code / Codex / Antigravity, và không tự viết agent loop.
- Không tự merge, tự review, hay tự chuyển task — người dùng quyết định.
- Không cạnh tranh về GUI/kanban/IDE.
- Không proxy hay chia sẻ subscription giữa nhiều người.

## License

TBD.
