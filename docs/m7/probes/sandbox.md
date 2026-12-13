# Nghiệm thu sandbox Landlock với CLI thật (M7)

Chạy trên một máy Linux thật có kernel Landlock (`cat /sys/kernel/security/lsm` có `landlock`; kernel >= 5.13), hoặc trong VM Lima `herd-landlock` (xem [`../linux.md`](../linux.md)). Docker Desktop không có Landlock. Cần `claude`, `agy`, `codex` thật đã đăng nhập; herd không bao giờ chạy CLI thật trong test. Cần một repo thử có `herd.toml`.

Tham chiếu: README mục "Sandbox Linux (M7)".

## Các bước

1. `herd profile check`: với mỗi profile có `sandbox = true` phải in `{id}: sandbox on (Landlock ABI {n})`. Ghi lại ABI. Nếu in `sandbox unavailable: …` thì dừng, kernel không dùng được.
2. Với từng profile (claude, antigravity, codex; local nếu có), thêm `sandbox = true` vào `herd.toml`, rồi chạy lại `herd profile check <profile>`. Lượt deny-probe chạy dưới cùng sandbox: phải ra `approval: verified` (có ask `COMMAND`), không phải một probe thất bại có lý do `cannot sandbox the agent: …` (dòng `approval: failed: cannot sandbox the agent: …`).
3. Giao một task nhỏ có sửa file và chạy test: `herd task add "sandbox smoke" --agents <profile> --prompt "<sửa một file, chạy cargo test>" --scope <thư mục>` (hoặc lệnh build tương ứng của repo thử). Duyệt các request như bình thường.
4. Khi run xong, tìm lỗi ghi ngoài ý muốn trong transcript:
   `grep -n -i "permission denied\|operation not permitted\|read-only file system" .herd/runs/<run>/transcript.jsonl`
   Mỗi dòng tìm được là một đường dẫn mà công cụ cần ghi nhưng sandbox chặn (cache của cargo/npm/pip, `~/.cache`, thư mục target chung, socket…). Lưu ý `git add` / `git commit` / `git stash` trong run sẽ lỗi **đúng thiết kế** (thư mục git chung không ghi được); đừng thêm thư mục git vào `sandbox_write`.
5. Với mỗi đường dẫn cần thiết (phải là thư mục tồn tại, tuyệt đối, không có `..`), thêm vào `sandbox_write` của profile đó và chạy lại bước 3 cho tới khi sạch.
6. Với agy: kiểm tra `ask_user` vẫn hoạt động dưới sandbox (agent hỏi một câu, `herd approvals` thấy request, `herd answer` trả lời được; transcript không lộ token) và `herd status` không có run `waiting` mãi.
7. Kiểm tra phía bị chặn: nhờ agent (thủ công, trong prompt) ghi một file ngoài các đường dẫn được phép (vd. `$HOME/outside.txt`); phải bị từ chối. Kiểm tra `herd diff` và `herd merge` vẫn chạy bình thường sau run có sandbox (herd tự commit cuối run, verify chạy ngoài sandbox).
8. Thử lỗi: bỏ một thư mục khỏi đĩa (vd. một `sandbox_write` đã xoá) rồi chạy: run phải `Failed(sandbox-unavailable)` với `cannot sandbox the agent: {path}: …`.

## Ghi kết quả

Ghi vào `docs/PLAN.md` (mục nghiệm thu M7) cho từng profile: kernel và ABI, CLI và phiên bản, danh sách `sandbox_write` cuối cùng cần có, và mọi hành vi lạ (CLI báo lỗi khó hiểu khi ghi bị chặn, probe không `Verified`, agy mất `ask_user`).

| Profile | Kernel / ABI | `sandbox_write` cần thêm | Ghi chú |
|---|---|---|---|
| claude | | | |
| antigravity | | | |
| codex | | | |
| local | | | |
