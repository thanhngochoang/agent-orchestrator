# Chạy test trên Linux (Docker)

Lệnh: `scripts/test-linux.sh [cargo args…]`. Không có đối số thì chạy gate (build, test, clippy); có đối số thì chạy `cargo --offline <args>`.

- Image `herd-linux-test` (`scripts/linux-test/Dockerfile`): `rust:1-slim` + `git` + identity git cho test.
- Repo mount tại `/src`; `~/.cargo/registry` mount chỉ-đọc; target nằm trong volume `herd-linux-target`; `--net=none`, `--offline`. Cần chạy `cargo fetch --locked --target aarch64-unknown-linux-gnu` (và `x86_64-unknown-linux-gnu`) trên máy host một lần để registry có các crate chỉ dành cho Linux (vd. `linux-raw-sys`).
- `--init`: cần một tiến trình PID 1 biết dọn zombie. Không có nó, tiến trình agent mồ côi bị gắn vào PID 1 của container (không `wait`) và thành zombie, nên `kill(-pgid, 0)` vẫn thành công: 4 test trong `crates/herd-cli/tests/lifecycle.rs` (`abort_stops_agent_and_keeps_worktree`, `killed_supervisor_is_reaped_and_orphan_killed`, `reap_expires_pending_requests`, `status_reaps_dead_supervisor`) lỗi "process group … still alive". Đây là vấn đề của môi trường test, không phải của code herd; không cần sửa Rust.
- Không dùng `--privileged` và không cần `seccomp=unconfined` cho test hiện tại (chưa có syscall Landlock; Task 3 sẽ kiểm lại).

## Môi trường dò được

- Kernel: `6.10.14-linuxkit` (Docker Desktop, arm64).
- `/sys/kernel/security/lsm`: không có (`no-securityfs`). ABI Landlock thật sẽ do Task 3 đo.

## Kết quả

- `cargo test --offline` trên Linux: tất cả qua, không test nào bị ignore.
- `cargo clippy`: image `rust:1-slim` không có clippy. Xem "Chưa làm".

## Chưa sửa

Không có test nào bị đánh dấu ignore.

## Chưa làm

- Image chưa có thành phần `clippy` (`rustup component add clippy` cần tải thêm từ mạng, chưa được duyệt). Cho tới khi có, bước clippy của `scripts/test-linux.sh` mặc định sẽ lỗi.
