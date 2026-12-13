# Chạy test trên Linux (Docker)

Lệnh: `scripts/test-linux.sh [cargo args…]`. Không có đối số thì chạy gate (build, test, clippy); có đối số thì chạy `cargo --offline <args>`.

- Image `herd-linux-test` (`scripts/linux-test/Dockerfile`): `rust:1-slim` + `git` + identity git cho test.
- Repo mount tại `/src`; `~/.cargo/registry` mount chỉ-đọc; target nằm trong volume `herd-linux-target`; `--net=none`, `--offline`. Cần chạy `cargo fetch --locked --target aarch64-unknown-linux-gnu` (và `x86_64-unknown-linux-gnu`) trên máy host một lần để registry có các crate chỉ dành cho Linux (vd. `linux-raw-sys`).
- `--init`: cần một tiến trình PID 1 biết dọn zombie. Không có nó, tiến trình agent mồ côi bị gắn vào PID 1 của container (không `wait`) và thành zombie, nên `kill(-pgid, 0)` vẫn thành công: 4 test trong `crates/herd-cli/tests/lifecycle.rs` (`abort_stops_agent_and_keeps_worktree`, `killed_supervisor_is_reaped_and_orphan_killed`, `reap_expires_pending_requests`, `status_reaps_dead_supervisor`) lỗi "process group … still alive". Đây là vấn đề của môi trường test, không phải của code herd; không cần sửa Rust.
- Không dùng `--privileged` và không thêm `seccomp=unconfined`: Task 3 đã thử `--security-opt seccomp=unconfined`, syscall Landlock vẫn trả `ENOSYS`, vì kernel không có Landlock (xem dưới), không phải do seccomp. Trên một kernel có Landlock, profile seccomp mặc định của Docker có cho phép `landlock_*` hay không thì chưa kiểm.
- `HERD_REQUIRE_LANDLOCK`: nếu đặt trên host, script chuyển nó vào container; khi đó các test Landlock thất bại thay vì bỏ qua.

## Môi trường dò được

- Kernel: `6.10.14-linuxkit` (Docker Desktop, arm64).
- `/sys/kernel/security/lsm`: không có (`no-securityfs`).
- **Landlock: không có.** `/proc/config.gz`: `# CONFIG_SECURITY_LANDLOCK is not set`, `CONFIG_LSM="yama,loadpin,safesetid,integrity,bpf"`. `availability_reports_abi` không in được ABI: `sandbox::availability()` trả `Landlock is not available in this kernel: Function not implemented (os error 38)` (cả với `seccomp=unconfined`).

## Test Landlock (Task 3)

`crates/herd-cli/tests/sandbox_unit.rs` cần kernel có Landlock. Trên kernel không có, mỗi test in `skipped: Landlock is not available in this kernel: …` và return sớm (test `unavailable_kernel_refuses_to_prepare` kiểm rằng `prepare` trả đúng lý do đó). Vì vậy trên Docker Desktop **phần chạy thật của sandbox (Review Focus 1–3) chưa được kiểm**: cần chạy `HERD_REQUIRE_LANDLOCK=1 cargo test -p herd-cli --test sandbox_unit -- --nocapture` trên một máy Linux có Landlock (kernel ≥ 5.13, `landlock` trong `/sys/kernel/security/lsm`) và ghi ABI ở đây.

- ABI Landlock đo được: chưa có (Docker Desktop 6.10.14-linuxkit không có Landlock).

## Kết quả

- `cargo test --offline` trên Linux: tất cả qua, không test nào bị ignore.
- `cargo clippy --all-targets -- -D warnings` trên Linux: sạch (image cài thêm thành phần `clippy` bằng `rustup component add clippy`).
- `scripts/test-linux.sh` (build + test + clippy, offline) thoát với mã 0.

## Chưa sửa

Không có test nào bị đánh dấu ignore.
