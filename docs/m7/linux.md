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

Docker Desktop không có Landlock, nên hai harness có hai việc khác nhau:

- `scripts/test-linux.sh` (Docker): chỉ kiểm build/clippy trên Linux và nhánh "không có sandbox". Các test cần Landlock trong `crates/herd-cli/tests/sandbox_unit.rs` in `skipped: Landlock is not available in this kernel: …` rồi return sớm; `unavailable_kernel_refuses_to_prepare` kiểm `prepare` trả đúng lý do đó.
- `scripts/test-lima.sh [cargo args…]` (Lima VM `herd-landlock`): chạy test Landlock thật. Script đặt `HERD_REQUIRE_LANDLOCK=1`, nên một test bị bỏ qua sẽ tính là thất bại. Không có đối số thì chạy gate đầy đủ (build, test, clippy, offline). Script không tự tạo VM; nếu VM chưa có hoặc đang dừng, nó báo lỗi và in lệnh `limactl start --name=herd-landlock template:ubuntu-24.04` cùng các bước cài toolchain. Cargo chạy offline với `CARGO_HOME=~/.cargo-herd` (`registry` là symlink tới `~/.cargo/registry` của host, mount chỉ-đọc) và `CARGO_TARGET_DIR=~/herd-target` trên đĩa VM.

### Lima VM

- `herd-landlock`: Ubuntu 24.04, vz, aarch64, kernel `6.8.0-147-generic`; `/sys/kernel/security/lsm` = `lockdown,capability,landlock,yama,apparmor`; rustup stable 1.100.1 (có clippy).
- **ABI Landlock đo được (`availability_reports_abi`): 4.** Ở ABI 4, `TRUNCATE` (ABI ≥ 3) và `REFER` (ABI ≥ 2) đều có trong `WRITE_SET`.
- `scripts/test-lima.sh test -p herd-cli --test sandbox_unit -- --nocapture`: 10/10 qua, không test nào bị bỏ qua: `availability_reports_abi`, `child_writes_only_allowed_dirs`, `parent_stays_unrestricted`, `symlinked_allowed_dir`, `rename_out_of_allowed_dir_denied` (ở ABI 4, rename giữa hai thư mục cùng được phép cũng thành công), `missing_required_dir_is_an_error`, `missing_optional_dir_is_skipped`, `regular_file_rule_allows_writing_that_file_only`, `grandchild_is_restricted_too`, `unavailable_kernel_refuses_to_prepare` (không làm gì khi kernel có Landlock).
- Gate đầy đủ `scripts/test-lima.sh`: thoát với mã 0. Có một test chỉ lỗi trong VM, đã sửa: `herd-verify` `timeout_kills_group`. Ngay sau SIGKILL, `kill(-pgid, 0)` vẫn trả 0, vì các thành viên mồ côi của group (`sleep 30 &`) chưa được init dọn (zombie). Test giờ thử lại tới 5 s cho tới khi gặp `ESRCH`; hành vi trên macOS không đổi.

## Kết quả

- `cargo test --offline` trên Linux: tất cả qua, không test nào bị ignore.
- `cargo clippy --all-targets -- -D warnings` trên Linux: sạch (image cài thêm thành phần `clippy` bằng `rustup component add clippy`).
- `scripts/test-linux.sh` (build + test + clippy, offline) thoát với mã 0.

## Chưa sửa

Không có test nào bị đánh dấu ignore.

## Test chập chờn (macOS, Task 6)

- `merge::pick_other_run_notes_open_pr` (từng lỗi `run is failed:unknown` một lần ở M6): **không tái hiện được trong 200 lần** chạy riêng (`cargo test -q -p herd-cli --test merge pick_other_run_notes_open_pr`), 200/200 qua, cộng 3 lần chạy đầy đủ `cargo test -p herd-cli` (373 test, 0 lỗi mỗi lần), trong lúc chạy song song `cargo test -p herd-cli --test lifecycle` lặp liên tục (tải cao). Không sửa code. Vì không tái hiện, không có nguyên nhân để ghi; nếu gặp lại, đọc `.herd/runs/<run>/supervisor.log` (`run failed before the agent started:`).
- `herd-git` `lock_present_before_is_not_blamed`: **tái hiện được, ~6% (6/100)**. Nguyên nhân: test giả định `git rebase` treo ở filter `clean` trước khi cần `index.lock`; nhưng filter chỉ chạy khi git phải băm lại một file tracked (entry "racily clean"). Khi không racy, git đến `index.lock` trước và lỗi ngay (`Unable to create ... index.lock: File exists`) thay vì Timeout. Sửa test: ghi lại `b.txt` (tracked) cùng kích thước nhưng khác nội dung để git luôn phải băm qua filter. Sau sửa: 100/100 qua. (Thử đổi kích thước, 13/100 lỗi `cannot rebase: You have unstaged changes`, vì kích thước khác thì git không cần băm.) Đây là lỗi của test, không phải của code herd.
