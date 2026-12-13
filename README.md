# herd

> Orchestrator viết bằng Rust, cho nhiều AI coding agent cùng làm việc trên **một repo** — mỗi agent đăng nhập bằng **CLI chính chủ** của nó: **Claude Code**, **Codex**, **Antigravity CLI**, và **local model** (qua một CLI agent có sẵn trỏ vào Ollama, llama.cpp, vLLM, LM Studio).

**Trạng thái:** đã có M0 (nền), M1 (một agent `claude` mỗi task: hộp duyệt, verify, `compare` / `diff` / `pick` / `merge`) M2 (plan do planner soạn, phụ thuộc giữa task, hàng đợi, câu hỏi cuối lượt, `answer --all`) M3 (adapter `antigravity` / `codex` / `local` trên một driver chung, `herd __mcp` cho `ask_user`, `herd reassign`), lõi M4 (bốn `merge.strategy`, huỷ / sửa task đang chờ, `plan amend`, kiểm tra CLI khi bắt đầu run, tách `home` cho nhiều profile agy), M5 (`herd tui` xem trạng thái + hộp duyệt, timeout cho mọi lệnh git / gh của herd, sửa lỗi nhỏ của `merge` / `pr` / `plan amend`) và M6 (`herd resume` chạy lại run mất supervisor trong cùng phiên CLI, park-and-resume với `blocking_approval = false`, sửa các tồn đọng của M5); xem [Roadmap](#roadmap). Thiết kế chi tiết đã duyệt: [`docs/superpowers/specs/2026-12-11-herd-redesign-design.md`](docs/superpowers/specs/2026-12-11-herd-redesign-design.md) — với phần còn lại tài liệu thiết kế là chuẩn. **Ngoại lệ (M2):** các quyết định M2 ghi trong README / `CLAUDE.md` (resume cùng process thay cho `--resume`, ghi chú chỉ gửi giữa các lượt, `scope` rỗng = cả repo, `verify` của plan cộng thêm vào `[verify].commands`) khác tài liệu thiết kế; README / `CLAUDE.md` là bản hiện hành, tài liệu thiết kế đang cũ hơn — hãy báo chỗ lệch, đừng tự chọn.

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
| `codex` | `codex app-server` (JSON-RPC qua stdio) | Request duyệt của app-server → hộp duyệt (`codex exec` từ chối mọi yêu cầu duyệt nên không dùng) — theo tài liệu, **chờ nghiệm thu** (chưa chạy với CLI thật) | `CODEX_HOME` riêng mỗi profile |
| `antigravity` | `agy acp` (Agent Client Protocol qua stdio), cwd = worktree | `session/request_permission` → hộp duyệt; câu hỏi qua tool `ask_user` của `herd __mcp` — **đã chạy thật ở M-1**; adapter M3 chờ nghiệm thu lại | nhiều profile được nếu mỗi profile có `home` (`--app-data-dir` / `--gemini-dir`; **chưa kiểm chứng với CLI thật**) |
| `local` | Adapter `codex` với provider local: `ollama` / `lmstudio` có sẵn, hoặc provider tự khai báo (`base_url`) cho vLLM / llama.cpp | Như `codex` — theo tài liệu, chờ nghiệm thu | Như `codex` |

> Flag CLI thay đổi theo phiên bản. `herd profile check` chạy `--version` và `--help` của binary và tìm các flag / lệnh con mà loại profile cần; thiếu → cột trạng thái ghi `unsupported` (và không chạy lượt thử deny). Khi khởi động một run (M4), herd cũng kiểm tra phần tĩnh này **trước khi tạo worktree**: không đạt → run `Failed(profile-unavailable)` và profile thành `unavailable` (không dùng được) — chỉ khi trạng thái trước đó là dùng được (ok / hết cooldown) hoặc đã `unavailable`; `needs-login`, `unsafe-auto-approve` và cooldown đang chạy được giữ nguyên. `herd profile check` đưa profile về `ok` khi kiểm tra đạt lại.

### Ghi chú Codex và local

Adapter `codex` viết theo tài liệu (Codex chưa được cài khi làm M3): fixture trong `docs/m3/fixtures/codex/` đều `_verified: false`. herd gửi `thread/start` với `approvalPolicy: "untrusted"` và `sandbox: "workspace-write"`, không bao giờ `never` / `danger-full-access`; `CODEX_HOME` = `home` của profile. Lệnh xin chạy có `cwd` ngoài worktree hoặc không phải chuỗi (`null` = không có) thành `PERMISSION` (không bao giờ tự duyệt); thay đổi file lấy đường dẫn từ `item/started`, item lạ hoặc có `grantRoot` / `grant_root` (khác `null`) → `PERMISSION`. Mọi request `account/*` bị từ chối (-32601) và dòng transcript tương ứng bị che. Chạy `docs/m3/probes/codex_app_server_probe.py` để đối chiếu với fixture.

**Profile `local`:** `herd profile add local-qwen --kind local --endpoint … --model …` ghi `<home>/config.toml` (chỉ khi file chưa có) gồm `model`, `model_provider = "herd-local"` và `[model_providers.herd-local]` với `base_url` và `wire_api = "responses"`. Nếu server của bạn không hỗ trợ Responses API, sửa file đó (ví dụ `wire_api` hoặc provider) rồi chạy lại `herd profile check`. Model phải hỗ trợ tool calling.

### Ghi chú Antigravity

Khảo sát M-1 (agy 1.5.2, chi tiết trong [`docs/PLAN.md`](docs/PLAN.md)): dùng `agy acp` thay `agy -p`. Luồng `initialize` → `session/new {cwd, mcpServers}` → `session/prompt`. agy xin quyền cho **mọi** hành động — chạy lệnh, ghi file, kể cả gọi MCP tool — và chờ ít nhất 15 phút không timeout. `session/new` nạp MCP server do herd truyền (dùng cho `ask_user`), nhưng **cũng nạp MCP server toàn cục của người dùng** → cần tách config theo profile. Phiên resume được (`session/load` / `resume`). Chạy qua pipe bình thường, không gặp lỗi non-TTY như `agy -p`. Tín hiệu hết quota **chưa được tài liệu hoá**.

Adapter M3: `session/new` truyền MCP server tên `herd-<8 hex ngẫu nhiên>` (`herd __mcp`). herd chỉ tự duyệt lời gọi `ask_user` của chính server đó; mọi MCP call khác (kể cả server tên `herd`) luôn hỏi bạn. `run_command` (xét trước `kind`) → `COMMAND` qua `auto_approve`, trừ khi `args` / `rawInput` có khoá `cwd` (mọi kiểu hoa thường) không phải chuỗi nằm trong worktree → `PERMISSION`, tóm tắt `<lệnh> (in <cwd>)`; `edit` → `FILE` qua quy tắc tự duyệt (chỉ trong worktree); loại tool khác → `PERMISSION`. Profile agy không có `home` dùng config của user OS (chạy `agy acp` trần), nên chỉ được **một** profile như vậy. Profile có `home` chạy `agy acp --app-data-dir {home}/app-data --gemini-dir {home}/gemini` (đăng nhập: `agy acp --login` cùng hai cờ), nên có thể có nhiều profile agy. **Chưa kiểm chứng:** keychain có thể vẫn dùng chung giữa các profile cho tới khi chạy [`docs/m4/probes/agy_isolation.md`](docs/m4/probes/agy_isolation.md). `herd profile add --kind antigravity` ghi `home = <herd_home>/profiles/<id>` kèm thư mục con `app-data`, `gemini` (0700). Muốn thêm profile agy thứ hai khi profile cũ chưa có `home`: thêm dòng `home = "/đường/dẫn/tuyệt/đối"` vào `[profiles.<id>]` của profile cũ trong `herd.toml` (tạo sẵn `app-data` và `gemini` bên trong, 0700), chạy `herd profile login <id>` để đăng nhập lại trong `home` đó, rồi mới `herd profile add`. Không hai profile nào được dùng chung một đường dẫn `config_dir` / `home`. CLI dạng server (agy, codex) không thoát sau mỗi lượt: herd đóng stdin và kill process group, mã thoát không được tính.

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

herd __mcp --run <run-id> --repo <path>   (do agy spawn, stdio MCP)
   └─ tool ask_user: chỉ tạo câu hỏi và đọc câu trả lời của run đó (token riêng mỗi run)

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
- **`blocking_approval` (M6):** mặc định `true`: agent đứng chờ tại chỗ tới khi bạn trả lời (Claude không bao giờ timeout; agy đã kiểm ≥ 15 phút). Với CLI hết hạn chờ sớm hơn `approval_timeout`, đặt `blocking_approval = false` cho profile đó (park-and-resume): mỗi request cần người dùng được trả lời **ngay** bằng một từ chối kèm lời dặn "end your turn now" (`PARK_MESSAGE`), herd quyết định request ở nền, và lượt sau bắt đầu bằng một tin `herd: decisions on your earlier requests:` kèm quyết định từng request. Request được duyệt thành **quyền dùng một lần**, khớp khi **toàn bộ** request (loại, tóm tắt, lệnh, đường dẫn, `detail`) giống hệt; một lần cho phép như vậy được ghi vào transcript (`allowed by one-shot grant: …`); quyền chưa dùng còn hiệu lực tới hết run. Với codex / local, `detail` của request có item id riêng cho mỗi lời gọi nên quyền không bao giờ khớp: request lặp lại bị park tiếp (an toàn, nhưng park ít giúp ích ở codex / local); với claude, `detail` của `Bash` gồm cả `description` / `timeout`, model hay viết lại khi thử lại nên quyền cũng hiếm khi khớp. Request park còn đang chờ khi supervisor chết bị reap cho hết hạn, và run được resume không được báo về chúng (`RESUME_PROMPT` không liệt kê). **Chưa kiểm với CLI thật** việc CLI có kết thúc lượt khi nhận `PARK_MESSAGE` hay không. `herd profile check` luôn chạy ở chế độ blocking. `blocking_approval = false` với profile `exec` là lỗi cấu hình.
- **Câu trả lời** chỉ gửi cho agent đã hỏi; `herd answer <id> "..." --all` gửi thêm, như một ghi chú (kèm câu hỏi và câu trả lời), cho mọi run chưa kết thúc (`Starting`, `Running`, `Waiting`) của cùng plan, trừ run đã hỏi. Request không thuộc plan nào → lỗi trước khi quyết định gì (request vẫn `pending`). Run không nhận được ghi chú (ví dụ `exec`) được đếm riêng: `noted for N run(s); skipped M run(s) that cannot receive notes`. Ghi chú chỉ được giao **giữa các lượt**: đến giữa lượt thì được giữ lại, gộp thành một message `user` và gửi khi lượt hiện tại kết thúc (agent làm thêm một lượt để xử lý nó); nếu run `claude` đang chờ trả lời câu hỏi cuối lượt thì gửi ngay; run agy / codex / `local` (CLI dạng server, mỗi lúc chỉ một lượt) thì giữ lại và gửi **cùng** câu trả lời trong một message (câu trả lời, dòng trống, rồi các ghi chú); nếu câu hỏi bị từ chối / hết hạn thì run kết thúc và ghi chú đang giữ bị bỏ.
- Agent được dặn hỏi khi thiếu thông tin, không tự đoán (Claude: `AskUserQuestion`; agy: `ask_user`). **Câu hỏi cuối lượt (M2, `claude`):** nếu agent kết thúc lượt bằng câu hỏi thay vì gọi tool (dòng không rỗng cuối cùng của kết quả, sau khi bỏ khoảng trắng và các ký tự `*` `_` `"` `` ` `` `)` ở cuối, kết thúc bằng `?` hoặc `？`), herd tạo request `question` (đoạn cuối, tối đa 2000 ký tự), run vào `Waiting`, và `herd answer` gửi câu trả lời như message `user` kế tiếp **trong cùng process** (không dùng `--resume`). Mỗi lúc chỉ một câu hỏi như vậy đang chờ. Bạn `deny` hoặc request hết hạn → run kết thúc với kết quả cuối cùng, không treo. `herd profile check` không bao giờ chờ cơ chế này.

### Sandbox Linux (M7)

Đặt `sandbox = true` cho một profile thì agent của profile đó (và mọi tiến trình con cháu) chạy dưới **Landlock**: chỉ ghi được vào các thư mục sau; ở mọi chỗ khác agent không ghi/tạo/xoá file được (nhưng xem giới hạn bên dưới: đổi quyền, chủ sở hữu, thời gian của file vẫn được).

- **Được ghi:** worktree của run; `config_dir` và `home` của profile (nếu có); từng thư mục trong `sandbox_write` (phải là **thư mục**, tồn tại, tuyệt đối, không có `..`; cần `sandbox = true`, lỗi cấu hình: `profiles.{id}.sandbox_write needs sandbox = true` / `profiles.{id}.sandbox_write entries must be absolute paths without ..`); `/tmp`, `/var/tmp`, `/dev/shm` và `$TMPDIR` (nếu tồn tại); ghi vào file đã có trong `/dev` (tty, `/dev/null`); riêng kind `antigravity`: ba file `herd.db`, `-wal`, `-shm` (xem giới hạn bên dưới).
- **Repo không được nằm dưới một thư mục được ghi:** nếu working tree chính, thư mục git chung hoặc `.herd/` nằm trong (hoặc trùng) một thư mục được ghi ngoài worktree của run (vd. repo clone trong `/tmp`, checkout CI dưới `$TMPDIR`, `sandbox_write = ["/home/you"]`), hoặc một thư mục được ghi nằm trong repo, thì sandbox vô nghĩa: herd từ chối với lý do `{thư mục} contains or is inside the repository {repo}; the agent could write the main working tree` (đường dẫn đã canonicalise, symlink được theo tới đích). Từ chối từ đầu như dưới đây, ở lúc bắt đầu run (`Failed(sandbox-unavailable)`), trong lượt deny-probe, và `herd profile check` in `{id}: sandbox unavailable: {lý do}`. Ngoại lệ có chủ đích: ba file DB của agy.
- **Không được ghi:** thư mục git chung của repo (nên trong run có sandbox, các lệnh git ghi vào repo như `add`, `commit`, `stash` thất bại; `git status` / `git diff` vẫn chạy, và herd vẫn tự commit cuối run); `.herd/` trừ DB cho agy; phần còn lại của ổ đĩa. Vì `.git/config` nằm trong thư mục git chung nên run có sandbox cũng không sửa được nó.
- **Giới hạn:**
  - Sandbox **chỉ chặn ghi**, không chặn đọc và không chặn mạng.
  - Landlock (ABI ≤ 4, kernel hiện nay) không chặn `chmod` / `chown` / `utime` / `setxattr` / `ioctl`: agent vẫn đổi được quyền (cả bit thực thi), chủ sở hữu, thời gian và thuộc tính mở rộng của file trong working tree chính và ở mọi nơi nó có quyền theo Unix, dù không ghi nội dung được.
  - Landlock dưới ABI 6 không chặn IPC và tín hiệu: agent có thể nhờ một dịch vụ cùng user không có sandbox ghi hộ (`systemd-run --user`, D-Bus, `docker.sock`, một server tmux / screen đang chạy…) hoặc gửi tín hiệu tới supervisor.
  - `config_dir` / `home` của profile ghi được, nên agent sửa được cấu hình CLI của chính nó (vd. tự cho phép tool); `herd profile check` (deny-probe) phát hiện kiểu này ở lần check sau, không phải giữa run.
  - Landlock ABI < 3 không chặn `truncate(2)` ngoài các đường dẫn được phép (`herd profile check` nói rõ).
  - Với agy, agent ghi được DB của herd (`herd __mcp` là tiến trình con của agy cần ghi), nên có thể tự trả lời request của chính nó: sandbox không bảo vệ hộp duyệt khỏi agy.
  - Verify và các lệnh git của herd chạy **ngoài** sandbox.
  - macOS chưa có sandbox. Profile `sandbox = true` bị từ chối từ đầu (`task add` / `plan approve` / `plan amend` / `reassign` / `task edit --agents`): `profile "{p}" has sandbox = true, but {lý do}` (ngoài Linux: `the sandbox needs Linux (Landlock); this system is {OS}`; kernel không có Landlock: `Landlock is not available in this kernel: {lỗi}`).
  - Run đã xếp hàng mà profile đổi sang `sandbox = true` sau đó, hoặc một thư mục bắt buộc bị thiếu, thì run `Failed(sandbox-unavailable)` với dòng `cannot sandbox the agent: {lý do}` (herd không bao giờ chạy agent không sandbox thay thế; trạng thái profile không đổi). Worktree và branch của run đó được giữ như các lỗi khởi động khác, trừ run `planner`: worktree và branch của planner bị xoá như mọi lần planner kết thúc, và plan sang `Draft` với bộ khung ghi `planner run failed: cannot sandbox the agent ({lý do})`. `herd resume` cũng từ chối trước (cùng thông báo `profile "{p}" has sandbox = true, but {lý do}`) và không nhận run.
  - `herd profile check` in thêm một dòng mỗi profile `sandbox = true`: `{id}: sandbox on (Landlock ABI {n})` (kèm `; truncate(2) outside the allowed paths is not blocked below ABI 3` khi n < 3) hoặc `{id}: sandbox unavailable: {lý do}`; dòng này không đổi mã thoát. Lượt deny-probe chạy dưới cùng sandbox (không có file DB của agy); không dựng được sandbox thì lượt probe thất bại: `approval: failed: cannot sandbox the agent: {lý do}`.
- Chạy test Landlock thật cần kernel có Landlock: Docker Desktop không có, dùng VM Lima (`scripts/test-lima.sh`); xem [`docs/m7/linux.md`](docs/m7/linux.md). Nghiệm thu với CLI thật: [`docs/m7/probes/sandbox.md`](docs/m7/probes/sandbox.md).

### `herd tui`

`herd tui` mở một giao diện terminal (ratatui) gồm ba khung — Tasks, Runs (của task đang chọn), Requests — và một khung chi tiết (đuôi log 200 dòng, diff, hoặc toàn bộ một request). Dữ liệu làm mới mỗi giây; herd cũng dọn run mất supervisor mỗi 10 giây, như `herd status`. TUI **chỉ xem và trả lời hộp duyệt**: nó ghi đúng những gì `herd approve|deny|answer [--all]` ghi (cộng việc dọn run mất supervisor); `pick`, `merge`, `abort`, `reassign` vẫn dùng CLI.

| Phím | Tác dụng |
|---|---|
| `Tab` / `Shift-Tab` | đổi khung (Tasks → Runs → Requests) |
| `↑` / `k`, `↓` / `j` | đổi dòng đang chọn |
| `l` / `d` | mở log / diff của run đang chọn |
| `Enter` (khung Requests) | xem đầy đủ request đang chọn |
| `PgUp` / `PgDn` / `Home` / `End` | cuộn khung chi tiết (log mở ở cuối và tự theo dòng mới, trừ khi bạn đã cuộn lên) |
| `Esc` | đóng khung chi tiết |
| `y` rồi `Enter` | duyệt request (COMMAND, FILE, PERMISSION, NOTICE) — `y` mở thanh `approve #<id>? [Enter = approve, any other key = cancel]`, chỉ `Enter` mới duyệt; phím khác (kể cả `y` lần nữa) là huỷ |
| `n` | từ chối — hỏi `deny #<id>? reason (Enter = none):`, `Enter` để gửi, `Esc` để bỏ |
| `a` / `A` | trả lời một QUESTION / trả lời kèm `--all` — gõ nội dung rồi `Enter` (trống thì không gửi); `Esc` để bỏ |
| `r` | làm mới ngay |
| `q` / `Ctrl-C` | thoát (terminal được khôi phục) |

Không phím đơn nào tự quyết định một request: thanh dưới cùng hiện request đang được xác nhận. Giữ phím `y` không bao giờ duyệt: chỉ `Enter` xác nhận, và `y` lặp lại của phím giữ (đa số terminal gửi thành nhiều lần nhấn) huỷ thanh xác nhận; dán văn bản cũng không xác nhận; nhả phím không bao giờ là hành động. Nếu request đã được quyết định ở nơi khác (một `herd approve` khác, hết hạn) khi thanh xác nhận đang mở, TUI không ghi đè mà hiện lỗi `request #<id> is already <state>` (approved / denied / expired) ở dòng trạng thái; thông báo ở dòng trạng thái mất đi ở lần nhấn phím sau. Dán (bracketed paste) vào dòng trả lời / lý do từ chối: mỗi lần xuống dòng thành một dấu cách. Log và request dài được ngắt dòng trong khung chi tiết. Terminal được khôi phục khi thoát bằng `q` / `Ctrl-C`, khi lỗi hoặc panic; nếu herd bị SIGTERM / SIGHUP, terminal có thể vẫn ở chế độ raw — chạy `reset`. Lỗi đọc DB tạm thời khi làm mới giữ nguyên ảnh cũ và hiện lỗi. Văn bản do agent viết (tiêu đề, tóm tắt, log, diff) được làm sạch trước khi vẽ. Thứ tự kiểm tra khi chạy, trước khi mở DB hay terminal: có `HERD_RUN_ID` → từ chối (`refusing to start the TUI inside an agent run (HERD_RUN_ID is set)`); chưa có `.herd/` → in thông báo như `herd status`, thoát 0, không tạo gì; stdin / stdout không phải TTY → `herd tui needs a terminal`.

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
#   → agy acp --login --app-data-dir <home>/app-data --gemini-dir <home>/gemini   (home do herd tạo)

herd profile add local-qwen --kind local --endpoint http://localhost:11434/v1 --model qwen2.5-coder:32b
#   → ghi <home>/config.toml nếu chưa có (xem "Ghi chú Codex và local"); sửa `wire_api` nếu server không hỗ trợ

herd profile check     # CLI có, đã đăng nhập, flag cần thiết có, endpoint sống,
                       # rồi lượt thử duyệt trả deny (claude, antigravity, codex, local)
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

[git]
timeout = "5m"             # tối đa cho MỖI lệnh git / gh herd chạy; phải > 0

[merge]
strategy = "rebase"        # rebase (rồi fast-forward) | merge | squash | pr
remote   = "origin"        # chỉ dùng với strategy = "pr" (mặc định origin)
delete_branch_after_merge = true

[profiles.claude-max]
kind           = "claude"
config_dir     = "/Users/you/.herd/profiles/claude-max"   # đường dẫn tuyệt đối, không mở rộng ~; `herd profile add` tự điền
max_concurrent = 2
auto_approve   = ["cargo test", "cargo build", "git diff", "git status"]
# blocking_approval = true     # mặc định; false = park-and-resume (xem "Hộp duyệt"); không dùng cho kind "exec"
# sandbox       = false        # true = agent chạy dưới Landlock, chỉ ghi được vài thư mục (xem "Sandbox Linux (M7)")
# sandbox_write = ["/home/you/.cache/sccache"]   # thư mục tuyệt đối (không có ".."), cần sandbox = true

[profiles.codex-plus]
kind           = "codex"
home           = "/Users/you/.herd/profiles/codex-plus"   # đường dẫn tuyệt đối
max_concurrent = 1
auto_approve   = ["cargo test"]

[profiles.agy-google]
kind           = "antigravity"
home           = "/Users/you/.herd/profiles/agy-google"   # tuỳ chọn; có home thì cô lập app-data / gemini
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

Đường dẫn `config_dir` / `home` của các profile không được trùng nhau hay lồng nhau.

## Sử dụng

```bash
# Lập plan: planner (routing.planner, hoặc --agent) soạn, bạn xem / sửa / duyệt
herd plan "Thêm endpoint export CSV cho contacts, kèm test và docs"   # [--agent <profile>]
herd watch                    # trả lời nếu planner hỏi
herd plan show plan-7         # in plan và cho biết file có hợp lệ không
herd plan edit plan-7         # mở $VISUAL / $EDITOR, rồi kiểm tra lại
herd plan approve plan-7      # [--yes]: tạo task, chạy task đủ điều kiện
herd plan reject plan-7
herd status                   # task đang xếp hàng hiện lý do chờ
herd dispatch                 # khởi chạy mọi task trong hàng đợi có thể chạy ngay

# Hoặc thêm task lẻ (nhiều agent cùng làm một task qua --agents)
herd task add "Viết unit test cho ContactExporter" --agents claude-max,claude-alt --scope src/export/ [--allow-overlap]

# Trả lời agent đang chạy
herd watch
herd approvals
herd approve 31 | herd deny 32 "lý do" | herd answer 33 "..."   # answer --all: báo cho cả plan

# Làm tiếp bằng agent khác (người dùng gọi, không xếp hàng)
herd reassign task-12 --to codex-plus [--from claude-max]

# Chạy lại run mất supervisor, cùng worktree và phiên CLI
herd resume task-12 [--agent claude-max]

# Theo dõi
herd status
herd logs task-12 --agent codex-plus -f

# So sánh, chọn, merge
herd compare task-12          # agent | trạng thái | verify từng lệnh | diff stat | thời gian
herd diff task-12 --agent codex-plus
herd pick task-12 codex-plus
herd merge task-12 [--yes]    # theo merge.strategy: verify lại, xác nhận, rồi fast-forward main (hoặc mở PR)

# Dọn dẹp
herd abort task-13 [--agent x]   # dừng run, giữ branch
herd clean                       # xoá worktree của run bị abort và run không được chọn, giữ branch
```

### Plan, phụ thuộc và hàng đợi

`herd plan "<mục tiêu>"` tạo plan (`Drafting`) và một task `planner`. Planner chạy trong **worktree riêng** (không bao giờ trong working tree chính), được dặn chỉ đọc repo (qua prompt, không cưỡng chế; ranh giới thật là worktree riêng) và ghi `HERD_PLAN.toml` ở gốc worktree; herd chép nó (không đi theo symlink, tối đa 1 MiB, phải là UTF-8) sang `.herd/plans/<plan>.toml`, rồi xoá worktree và branch của planner. Plan sang `Draft`. Nếu planner không ghi file, ghi sai, thất bại, bị huỷ hoặc supervisor mất, plan **vẫn sang `Draft`** với một bộ khung có chú thích nêu lý do — bạn `edit` hoặc `reject`. Văn bản plan do herd in ra được làm sạch như văn bản agent. Task `planner` không dùng với `compare` / `diff` / `pick` / `merge`.

Định dạng plan là TOML (trường lạ bị từ chối), mỗi task là một bảng `[[task]]`:

| Trường | Ý nghĩa |
|---|---|
| `id` | bắt buộc; khớp `^[a-z0-9][a-z0-9-]{0,39}$`, duy nhất trong plan |
| `title` | bắt buộc, không rỗng |
| `prompt` | hướng dẫn cho agent; mặc định = `title` |
| `agents` | bắt buộc, ≥ 1 profile có trong `herd.toml`, không trùng; profile phải được định nghĩa trong `herd.toml` và task không được cần nhiều agent hơn `max_parallel` |
| `depends_on` | mặc định `[]`; id các task cùng plan phải **merged** trước |
| `scope` | mặc định `[]`; file / thư mục task sẽ sửa |
| `verify` | tuỳ chọn; lệnh **cộng thêm** vào `[verify].commands` (chạy sau các lệnh của `herd.toml`, bỏ lệnh trùng nguyên văn); `[]` hoặc vắng = chỉ `[verify].commands`. Plan không thể thay thế hay tắt cổng verify của dự án. Áp dụng cho cả verify cuối run và verify lại khi `merge` |
| `allow_overlap` | mặc định `false`; `true` thì bỏ qua kiểm tra scope |

Plan phải có ≥ 1 task, không có chu trình, không task nào phụ thuộc chính nó. Plan hỏng (id trùng, phụ thuộc id không có, profile lạ, ...) → `plan show` / `plan approve` liệt kê **mọi** lỗi, `plan approve` thoát ≠ 0, không tạo task nào và plan vẫn `Draft`.

`plan approve` tạo task (id `task-N`), rồi khởi chạy những task đủ điều kiện. Task có `depends_on` chỉ chạy khi **mọi** task cha đã `Merged` (`herd merge` cha xong thì tự mở khoá con; herd không tự merge), và worktree được tạo từ `main` lúc đó. Task cha bị `Discarded` hoặc không bao giờ merge → task con chờ mãi, `herd status` hiện lý do; task đang chờ có thể huỷ hoặc sửa (xem bên dưới).

**Scope:** `--scope` rỗng nghĩa là **cả repo** (chồng lấn mọi scope), nên hai `task add` không có `--scope` sẽ đợi nhau (khác M1); dùng `--scope` hoặc `--allow-overlap` (một trong hai task có `allow_overlap` là bỏ qua kiểm tra). Scope so theo thành phần đường dẫn: `src/export` chồng `src/export/csv.rs`, không chồng `src/exporter`.

**Hàng đợi FIFO** theo số thứ tự task. Task đợi vì `max_parallel` thì task sau cũng đợi (không chen hàng); đợi vì phụ thuộc, scope, profile bận hoặc profile không dùng được thì không chặn task sau. Task nhiều agent chỉ chạy khi đủ chỗ cho **mọi** agent của nó. `task add` không báo lỗi khi hết chỗ mà xếp hàng; nhưng profile `unsafe-auto-approve` / `needs-login` / `unavailable` bị từ chối ngay (cần bạn sửa; sau khi `herd profile check` đưa profile về `ok`, task đang xếp hàng chỉ chạy ở lần đẩy hàng đợi kế tiếp, ví dụ `herd dispatch` — bản thân `profile check` không khởi chạy run), còn profile `cooldown` thì xếp hàng tới khi hết cooldown (hết cooldown không có sự kiện nào tự đánh thức hàng đợi: task chỉ chạy ở lần đẩy kế tiếp — chạy `herd dispatch`). Hàng đợi được đẩy bởi `task add`, `plan`, `plan approve`, `merge` (sau khi merged), supervisor (ngay trước khi thoát) và `herd dispatch`; `herd status` chỉ hiện lý do chờ, không bao giờ khởi chạy run. Run do hàng đợi khởi chạy kế thừa môi trường (qua env allow-list) của tiến trình đẩy nó (supervisor của run khác, hoặc `merge`), không phải shell đã chạy `task add`.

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

`herd merge <task> [--yes]` theo `[merge].strategy`. Mọi strategy đều commit thay đổi bạn tự sửa trong worktree (nếu có), verify lại, hỏi xác nhận (`--yes`, hoặc `[y/N]` trên TTY; cả hai không có thì từ chối ngay từ đầu) và chỉ di chuyển `main` (hay push) sau xác nhận. Lỗi ở bất kỳ bước nào trước đó thì `main`, working tree chính và remote không đổi; task giữ `Picked`.

- `rebase` (mặc định): rebase branch của run lên `main` (xung đột → đánh dấu conflict, task giữ `Picked`), verify lại (`verify-merge.json`), hỏi `Fast-forward main to <sha> (...)? [y/N]`, rồi fast-forward `main`.
- `merge` / `squash`: dựng commit ứng viên bằng `git merge-tree --write-tree` + `commit-tree` (**cần git >= 2.38**; không đụng worktree hay ref), verify trên commit đó trong worktree tạm `{worktree_root}/.merge-{task}` (luôn bị xoá sau đó), xác nhận, rồi fast-forward `main` đúng tới commit đã xác nhận. Xung đột → đánh dấu conflict, task giữ `Picked`. `merge` tạo merge commit `herd: merge {title} ({task}, {profile})`; `squash` gộp thành một commit `herd: {title} ({task}, {profile})`.
- `pr`: rebase lên `main` local, verify, xác nhận, push `--force-with-lease` (tắt hook) lên `merge.remote` (mặc định `origin`) rồi `gh pr create`. URL PR lưu trên task và hiện trong `herd status` dạng `pr <url>`. **Task giữ `Picked` cho tới khi PR được merge _và_ `main` local chứa commit merge**: sau khi PR merge trên GitHub, chạy `git pull` rồi `herd merge <task>` — lần này herd gọi `gh pr view`; PR `MERGED` và `main` local đã có commit merge → task thành `Merged` (không cần `--yes`, không push, không đổi `main`); PR `MERGED` nhưng `main` local chưa cập nhật → lỗi nhắc `git pull`; PR `CLOSED` → xoá URL PR; PR còn `OPEN` → push lại sau khi xác nhận. URL PR bị xoá khi chọn run khác (`pick`) hoặc `reassign`. Với `strategy = "pr"`, `merge.remote` phải là repo mà `gh` coi là mặc định (`gh` tự xác định repo đích). Khi PR đã `MERGED` mà worktree còn thay đổi chưa commit, nhánh còn commit chưa có trên `main` (bình thường sau squash / rebase merge trên GitHub), hoặc không kiểm tra được worktree, task vẫn thành `Merged` nhưng herd **giữ lại** worktree và nhánh kèm cảnh báo theo đúng lý do (`warning: kept … : …`; cả khi worktree đã mất thì vẫn giữ nhánh nếu nó còn commit chưa có trên `main`) thay vì xoá. Nếu `gh pr create` lỗi, herd tìm PR đang mở của nhánh và ghi nhận nó (`found open pull request <url>; recorded it`). `pick` run khác hoặc `reassign` mà task đang có PR mở thì in `note: pull request <url> is still open; close it on GitHub if you no longer need it` (herd không tự đóng PR). Cần `gh` đã đăng nhập (herd không đọc token của `gh`).

### Huỷ / sửa task đang chờ, `plan amend`

- `herd task cancel <task>` và `herd task edit <task> [--title] [--prompt] [--scope ... | --clear-scope] [--agents a,b] [--allow-overlap true|false]` chỉ áp dụng cho task **còn trong hàng đợi** (`Pending` / `Blocked` và chưa có run nào; kiểm tra lại trong transaction ghi), và không cho task thuộc plan (báo dùng `plan amend`). Từ chối bên trong run của agent. `task edit` xong thì đẩy hàng đợi lại.
- `herd plan amend <plan> [--yes]` sửa plan **đã duyệt**: mở bản nháp `.herd/plans/<plan>.amend.toml` trong editor (giữ lại nếu có lỗi bất kỳ; đổi tên đè lên file plan khi thành công). Thêm task, sửa hoặc huỷ task còn chờ; từ chối đổi task đã bắt đầu, sửa / huỷ task không thuộc plan, hay dùng lại id của task đã huỷ. Tất cả trong một transaction; lệnh verify ngoài `herd.toml` của task thêm / sửa phải xác nhận (như `plan approve`).

### `herd reassign`

`herd reassign <task> --to <profile> [--from <profile>]` chạy tiếp một task bằng profile khác. Chỉ người dùng gọi được (từ chối bên trong run của agent). Điều kiện:

- Task đang `Running` / `Ready`, hoặc `Picked` kèm conflict.
- Run nguồn = `--from`, hoặc run đã kết thúc gần nhất không qua verify (run đã chọn nếu `Picked` + conflict). Run nguồn phải đã kết thúc (còn chạy thì `herd abort` trước).
- Profile đích phải có trong `herd.toml`, dùng được, và chưa có run nào trong task.

Run mới **chạy ngay** theo luật hàng đợi trong một transaction, hoặc bị từ chối với `cannot start now: …; try again later` — không bao giờ xếp hàng. Prompt = prompt gốc + diff của lần thử trước (tối đa 100 KiB, giữ phần đầu) + các dòng stdout cuối của transcript (tối đa 8 KiB, giữ phần cuối). Lệnh xoá trạng thái pick / conflict của task. `herd status` gợi ý đúng lệnh này cho run hết quota. `reassign` được xét **riêng**, không theo thứ tự FIFO: nó có thể chiếm một chỗ (`max_parallel`) trước các task đang xếp hàng từ trước, vì đây là lệnh tường minh của người dùng.

### `herd resume`

`herd resume <task> [--agent <profile>]` chạy lại một run bị mất supervisor (`supervisor-lost`: supervisor chết, ví dụ `kill -9` hoặc máy khởi động lại) **trong cùng worktree và cùng phiên CLI**: agent nhớ ngữ cảnh và nhận một lượt đầu "herd: your previous session was interrupted …" (`RESUME_PROMPT`). Chỉ người dùng gọi được (từ chối bên trong run của agent); herd không bao giờ tự resume. `herd status` gợi ý đúng lệnh cho run đủ điều kiện. Điều kiện:

- Task `work` đang `Running` / `Ready`; run là `supervisor-lost` (nhiều run như vậy thì phải có `--agent`).
- Run đã có mã phiên CLI (`session_id`, lưu khi CLI báo phiên) và profile không phải `exec`.
- Worktree của run còn.
- Process group của agent cũ (cùng lần boot) đã hết: nếu còn, `the agent of {run} is still running (process group {pg}); try again later` — herd không bao giờ gửi tín hiệu cho nó.
- Chạy **ngay** theo luật hàng đợi trong một transaction, hoặc `cannot start now: …; try again later` — không xếp hàng.

Các trường hợp còn lại (không có mã phiên, `exec`, mất worktree, phiên hết hạn) dùng `herd reassign`. Chi tiết: run giữ nguyên id, `resumes` đếm số lần khởi động lại, heartbeat đặt mới và `boot_id` xoá để run không bị reap lại trước khi supervisor mới đăng ký; transcript được ghi nối tiếp, đánh dấu bằng một dòng `stream:"herd"`. Run agy resume nhận token MCP và tên server mới. Phiên không tồn tại / đã hết hạn làm run resume thất bại trong một lượt (phân loại `unknown`): dùng `herd reassign` (`herd status` gợi ý lệnh cho run đã resume rồi thất bại). Nếu không khởi động được supervisor sau khi `herd resume` đã nhận run, run kết thúc `Failed(unknown)` và không resume lại được: dùng `herd reassign`. Run resume giữ nguyên `started_ms` gốc nên thời lượng hiển thị (ví dụ `compare`) gồm cả thời gian chết. **Chưa kiểm với CLI thật:** `claude --resume` ở chế độ SDK stream-json, `thread/resume` của codex, `session/load` của agy — xem `docs/m6/probes/resume.md`.

## Hết quota & lỗi

- Adapter phân loại lỗi qua `classify_failure`: `QuotaExhausted{retry_after}`, `AuthExpired`, `ContextOverflow`, `ToolError`, `TaskFailed`, `Unknown`.
- `QuotaExhausted` → run `Failed`, profile `cooldown`. `herd` **không tự chuyển** — nó gợi ý `herd reassign task-12 --to <profile>`. Run mới nhận prompt gốc + diff dở dang + tóm tắt log của run cũ, để làm tiếp thay vì làm lại (chi tiết ở mục `herd reassign` bên dưới). `classify` là heuristic theo nội dung thông báo; mã trạng thái số `429` / `401` chỉ khớp khi đứng thành từ riêng.
- `AuthExpired` → profile `needs-login`; chạy `herd profile login <id>`.
- Supervisor chết (heartbeat cũ, PID không còn) → run `Failed{SupervisorLost}`, request đang chờ hết hạn.

> Hạn mức thực tế do nhà cung cấp quyết định. `herd` không đoán số token còn lại; nó phản ứng theo tín hiệu lỗi.

## Bảo mật

- **Không lưu token.** `herd` chỉ lưu đường dẫn config dir; không xử lý bất kỳ yêu cầu làm mới token nào từ CLI.
- `~/.herd/profiles/` tạo với quyền `0700`.
- Biến môi trường truyền vào agent và verify theo **allow-list**.
- Hộp duyệt một chiều: agent chỉ tạo request; `herd approve/deny/answer` từ chối chạy bên trong agent (`HERD_RUN_ID`) và cần TTY. `herd __mcp` có token ngẫu nhiên 32 byte riêng mỗi run (env `HERD_MCP_TOKEN`, lưu ở `runs.mcp_token`), kiểm tra ở mọi lời gọi: run đã kết thúc / sai run / không có token → `herd: not authorized for this run`, không tạo request. Transcript và stderr được che token. `notifications/cancelled` cho một lời gọi `ask_user` đang chờ, hoặc stdin đóng (với mọi lời gọi đang chờ) → request tương ứng thành `expired` ngay (run rời `Waiting`); lời gọi đã huỷ không được trả lời. **Giới hạn:** agent vẫn đọc được DB trên đĩa; token chỉ ngăn nhầm lẫn giữa các run, không phải ranh giới bảo mật. **Giới hạn thiết kế:** một agent có pty có thể vượt qua chặn `HERD_RUN_ID` bằng `env -u HERD_RUN_ID herd approve …`; chặn này chỉ ngăn lỗi vô tình, không phải ranh giới bảo mật.
- **Verify chạy code do agent viết mà không hỏi.** `[verify].commands` (cả lần verify lại trong `herd merge`) chạy trong worktree với code agent vừa viết (build script, test, ...). Chỉ verify run của agent bạn tin ở mức đó. Sau mỗi lệnh, herd kill cả process group của lệnh đó.
- **Quy tắc đường dẫn chỉ chặn yêu cầu sửa file**, không chặn code do lệnh được duyệt chạy.
- **Profile chưa từng check không dùng được (M7).** Profile kind khác `exec` mà chưa có trạng thái thì bị từ chối: `profile "{p}" has never been checked (run `herd profile check {p}`)`; `herd dispatch` coi nó là chờ (`profile {p} unusable`). Chỉ một kết luận của deny-probe (`herd profile check`) mới tạo trạng thái: `herd profile login` không chạy deny-probe nên **không** tính là đã check (nó chỉ đưa profile đang `needs-login` về `ok`); `profile check --no-probe` và lượt probe kết thúc `failed` cũng không ghi trạng thái, nên profile vẫn bị từ chối. Còn lệch: `herd profile list` vẫn hiện profile chưa check là `ok`. Lượt probe chạy trong một thư mục rỗng tạm thời, nên quy tắc trong `.claude/settings*.json` của **project** không được probe kiểm tra.
- herd tự gọi git trên worktree của run với git dir lấy từ repo chính (không tin file `.git` trong worktree, agent có thể sửa nó), tắt hook và `core.fsmonitor`, và chỉ commit khi HEAD của worktree đúng là branch `herd/<task>/<profile>`.
- **Cấu hình của người dùng có thể âm thầm duyệt thay herd** (M-1 đã gặp: Claude `defaultMode = auto`, hook `PreToolUse` trả allow, sandbox tự duyệt Bash; agy nạp MCP toàn cục). herd cô lập cấu hình của từng CLI, và `herd profile check` chạy một lượt thử có trả **deny**: không nhận được yêu cầu duyệt → profile bị đánh dấu `unsafe-auto-approve` và không được dùng.
- Lệnh verify do planner viết vào plan mà không có trong `herd.toml` được liệt kê và phải xác nhận riêng khi `herd plan approve` (`[y/N]` trên TTY, hoặc `--yes`; không TTY mà thiếu `--yes` → từ chối).
- Planner chạy trong worktree riêng và không thể tự duyệt plan: `herd plan approve` từ chối khi có `HERD_RUN_ID` (chặn này có giới hạn đã nêu ở trên: agent có pty vượt được bằng `env -u HERD_RUN_ID`, nên chỉ ngăn lỗi vô tình). herd chỉ chạy task do bạn tạo (`task add`) hoặc duyệt (`plan approve`), không tự tạo task từ output của agent.
- Với hàng đợi (M2), run có thể khởi chạy khi bạn không ngồi trước máy: chạy `herd profile check` **trước** `herd plan approve`.
- **Giới hạn M3 còn mở:** adapter Codex / `local` chưa được thử với CLI thật; prompt của lượt probe viết "Use the Bash tool" (cách nói của claude) nên chưa rõ agy / codex thật có phát sinh yêu cầu `COMMAND` không; prompt của `exec` đi qua biến môi trường (prompt `reassign` rất lớn có thể chạm giới hạn đối số trên Linux). Agy: MCP toàn cục luôn hỏi; cô lập `home` của agy chưa kiểm chứng với CLI thật.
- **Giới hạn M1 còn mở:** git của herd vẫn đọc config git dùng chung (filter driver); run có sandbox thì không ghi được `.git/config` nhưng git của herd (ngoài sandbox) vẫn đọc nó.
- Timeout git / gh (M5): `[git].timeout` (mặc định `5m`) áp cho mọi lệnh git và gh herd chạy; quá hạn thì cả process group bị SIGKILL và lệnh báo `git … timed out after N s` (không retry). Lệnh chậm hợp lệ (lần `git push` đầu của một nhánh lớn, `git worktree add` với LFS) có thể vượt mặc định: tăng `[git].timeout`. Nếu git bị kill để lại `index.lock`, lỗi ghi thêm đường dẫn của nó: xoá file đó khi không còn tiến trình git nào chạy, rồi xem `git status` (herd không tự xoá). `git rebase` của herd quá hạn mà còn dở thì herd chạy `rebase --abort`; nếu không được, lỗi ghi lệnh cần chạy (`git -C <worktree> rebase --abort`). Lệnh git / gh cần nhập từ terminal (ssh hỏi passphrase hoặc host key) bị dừng ngay và báo `… needs terminal input …`: thêm key vào ssh-agent hoặc tự chạy lệnh. `Ctrl-C` trong lúc `herd merge` chỉ dừng herd, không dừng lệnh git / gh đang chạy (nó chạy tiếp tới khi xong hoặc hết timeout của nó). Sau khi tiến trình con thoát, herd chờ tối đa 500 ms cho mỗi pipe đóng nên tiến trình con cháu tách rời không làm herd treo.
- Linux: `sandbox = true` (Landlock, chỉ chặn ghi) — xem "Sandbox Linux (M7)"; macOS chưa có sandbox.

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
│   ├── herd-adapters/         # session.rs: driver chung (trait Protocol + drive); classify.rs
│   │   ├── claude.rs          # claude -p stream-json, control protocol (can_use_tool)
│   │   ├── codex.rs           # codex app-server JSON-RPC client (codex + local)
│   │   └── acp.rs             # agy acp — ACP client (antigravity)
│   ├── herd-approvals/        # broker, auto_approve matching
│   │   (MCP server ask_user = herd-cli/src/mcp.rs; reassign = herd-cli/src/reassign.rs)
│   ├── herd-verify/           # chạy verify commands, thu kết quả
│   ├── herd-store/            # SQLite: plans, tasks, runs, requests; transcript JSONL
│   └── herd-cli/              # clap CLI, supervisor (herd __supervise); ratatui TUI (`herd tui`); resume.rs (herd resume)
└── docs/
    ├── PLAN.md                # kết quả khảo sát M-1
    ├── m1/                    # fixture + script thử của M-1
    ├── m3/                    # fixture (codex, _verified: false) + probe của M3
    ├── m6/probes/resume.md    # các bước nghiệm thu tay resume / park
    └── superpowers/specs/     # tài liệu thiết kế
```

Crate dự kiến: `tokio`, `serde` / `serde_json`, `toml`, `clap`, `sqlx` (SQLite), `tracing`, một thư viện MCP server, `shell-words`, `ratatui`.

## Roadmap

**M-1 — Khảo sát**
Kết quả: [`docs/PLAN.md`](docs/PLAN.md), fixture trong `docs/m1/fixtures/`.
- [x] Kênh duyệt quyền thực tế: Claude (SDK host qua stdio), agy (`agy acp`) — đã chạy thử; Codex (`app-server`) — theo tài liệu
- [x] agy có MCP và duyệt headless; không gặp lỗi non-TTY với `agy acp`
- [x] Chọn CLI cho local model: Codex với provider local
- [ ] agy chờ duyệt 30 phút (đã xác nhận ≥ 15 phút)
- [ ] Tách config agy theo profile (code ở M4, chờ `docs/m4/probes/agy_isolation.md`); thử `CLAUDE_CONFIG_DIR` riêng
- [ ] Chạy thử `codex app-server`: `docs/m3/probes/codex_app_server_probe.py` (adapter M3 viết theo tài liệu)
- [ ] Mẫu lỗi hết quota thật làm fixture cho `classify_failure` (đã có mẫu `AuthExpired` của Claude)

**M0 — Nền**
- [x] `herd.toml`, profile + `profile check/login` (check tĩnh; lượt thử duyệt ở M1)
- [x] Worktree manager, SQLite store, supervisor tách rời + heartbeat

**M1 — Một agent mỗi task**
- [x] Adapter `claude` + hộp duyệt (`watch` / `approve` / `deny` / `answer`)
- [x] Verify, `compare` / `diff` / `pick` / `merge` (`merge.strategy = "rebase"`)

**M2 — Plan**
- [x] `herd plan` / `show` / `edit` / `approve` / `reject`, phụ thuộc giữa task, kiểm tra scope, hàng đợi FIFO, `herd dispatch`
- [x] `herd answer --all`; câu hỏi cuối lượt của `claude` (tiếp tục trong cùng process, không `--resume`)
- [x] Huỷ / sửa task đang chờ, sửa plan đã duyệt: làm ở M4 (`task cancel` / `task edit` / `plan amend`)
- [ ] Nghiệm thu thủ công với Claude thật (ghi chú giữa lượt) — xem `docs/PLAN.md`

**M3 — Nhiều agent**
- [x] Adapter `antigravity` (`agy acp`), `codex` (app-server), `local` trên driver chung `session::Protocol`; `herd __mcp` (`ask_user`, token mỗi run)
- [x] Fan-out `--agents`; `herd reassign` kèm ngữ cảnh; `profile check` chạy lượt thử deny cho cả bốn loại
- [ ] Nghiệm thu với CLI thật: agy (adapter mới), Codex, local — xem `docs/PLAN.md`

**M4 — Trải nghiệm**
- [x] Hoàn thiện lõi: `merge.strategy` = `rebase` | `merge` | `squash` | `pr` (qua `gh`, `merge.remote`); `task cancel` / `task edit` / `plan amend`; kiểm tra CLI của profile khi bắt đầu run (lỗi → run `Failed(profile-unavailable)`, profile `unavailable` tới khi `profile check` đạt lại)
- [x] Nhiều profile Antigravity bằng `home` riêng (`--app-data-dir` / `--gemini-dir`) — code xong, **chờ kiểm chứng thủ công** (`docs/m4/probes/agy_isolation.md`)
- [ ] Nghiệm thu `pr` với một PR thật — xem `docs/PLAN.md`

**M5 — TUI và timeout**
- [x] `herd tui`: xem task / run / request, log, diff, duyệt / từ chối / trả lời (`answer --all`) trong hộp duyệt
- [x] `[git] timeout` cho mọi lệnh git / gh; sửa lỗi nhỏ của M4 (giữ nhánh theo lý do, ghi nhận PR đã mở, ghi chú PR còn mở, `plan amend` chỉ động tới task của plan, không lồng `config_dir` / `home`)
- [ ] Nghiệm thu thủ công `herd tui` với run thật — xem `docs/PLAN.md`

**M6 — resume và park-and-resume**
- [x] `herd resume <task> [--agent]`: chạy lại run `supervisor-lost` trong cùng worktree và phiên CLI (migration `0007_m6.sql`: `session_id`, `resumes`)
- [x] `blocking_approval = false`: park-and-resume, quyền dùng một lần
- [x] Tồn đọng M5: lời nhắc `index.lock` có sẵn từ trước, ECHILD không `killpg`, cảnh báo khi `gh pr list` lỗi, ghi chú PR của `reassign` kể cả khi không khởi động được, lỗi CLI được làm sạch, TUI (cuộn log neo từ đáy, độ rộng hiển thị của thanh, đọc đuôi transcript 256 KiB cuối, request mồ côi hiện `?`)
- [ ] Nghiệm thu thủ công resume / park với CLI thật — xem `docs/m6/probes/resume.md` và `docs/PLAN.md`

**M7 — sandbox Linux và test trên Linux**
- [x] Profile `sandbox = true` / `sandbox_write`: Landlock chỉ cho ghi worktree, `config_dir` / `home`, `/tmp`…; `Failed(sandbox-unavailable)`; dòng sandbox trong `herd profile check`
- [x] Profile chưa từng check bị từ chối (trừ `exec`); chỉ `herd profile check` (deny-probe) tính là đã check
- [x] Chạy gate trên Linux: `scripts/test-linux.sh` (Docker), `scripts/test-lima.sh` (VM Lima có Landlock) — [`docs/m7/linux.md`](docs/m7/linux.md); sửa lỗi nhỏ của M6 (đuôi transcript quá dài trong TUI, lời nhắc `index.lock`), sửa test chập chờn `lock_present_before_is_not_blamed`
- [ ] Nghiệm thu sandbox với CLI thật trên Linux — xem `docs/m7/probes/sandbox.md` và `docs/PLAN.md`

**Sau M7**
- [ ] Daemon nếu cần realtime, sandbox macOS

## Non-goals

- Không thay thế Claude Code / Codex / Antigravity, và không tự viết agent loop.
- Không tự merge, tự review, hay tự chuyển task — người dùng quyết định.
- Không cạnh tranh về GUI/kanban/IDE.
- Không proxy hay chia sẻ subscription giữa nhiều người.

## License

TBD.
