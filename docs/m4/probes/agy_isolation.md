# Probe: tách config agy theo profile

Mục đích: kiểm tra `agy acp --app-data-dir <home>/app-data --gemini-dir <home>/gemini` thật sự tách đăng nhập và cấu hình MCP giữa hai profile antigravity. herd không bao giờ đọc file credential của agy: nó chỉ truyền đường dẫn và gọi CLI. Người dùng tự chạy các bước dưới đây.

1. Tạo hai profile: `herd profile add a --kind antigravity` rồi `herd profile add b --kind antigravity`. Mỗi profile có `home = <herd_home>/profiles/<id>` cùng `app-data` và `gemini` (quyền `0700`).
2. Đăng nhập `a`: `herd profile login a`. **Không** đăng nhập `b`.
3. Chạy `herd profile check b`. Kỳ vọng: `needs-login`. Nếu ra `verified` thì credential đang dùng chung (ví dụ qua keychain của hệ điều hành): ghi kết quả vào `docs/PLAN.md` và không dùng hai profile antigravity cùng lúc.
4. Thử MCP toàn cục: thêm một MCP server bằng `agy mcp add` ở config của người dùng (ngoài `home` của profile), rồi chạy một task trên profile `a`. Transcript của run không được có server đó.

Ghi kết quả (phiên bản agy, hệ điều hành, từng bước đạt hay không) vào `docs/PLAN.md`.
