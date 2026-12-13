#![cfg(target_os = "linux")]
//! Landlock write sandbox, exercised with real child processes.
//!
//! On a kernel without Landlock (e.g. Docker Desktop's linuxkit kernel, built
//! without CONFIG_SECURITY_LANDLOCK) the tests that need it print why and
//! return early; set HERD_REQUIRE_LANDLOCK=1 to make that a failure instead.

use herd_cli::sandbox::{self, SandboxSpec};
use std::path::{Path, PathBuf};
use std::process::Output;

fn spec(dirs: &[&Path]) -> SandboxSpec {
    SandboxSpec {
        dirs: dirs.iter().map(|d| d.to_path_buf()).collect(),
        optional_dirs: vec![],
        file_dirs: vec![PathBuf::from("/dev")],
        files: vec![],
    }
}

/// Runs `sh -c script` under the sandbox `spec`, with `$A`/`$B` set.
async fn run(spec: &SandboxSpec, script: &str, a: &Path, b: &Path) -> Output {
    let prepared = sandbox::prepare(spec).expect("prepare");
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(script)
        .env("A", a)
        .env("B", b)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    sandbox::apply(&mut cmd, &prepared);
    let child = cmd.spawn().expect("spawn");
    // The ruleset fd only has to live until spawn() returned.
    drop(prepared);
    child.wait_with_output().await.expect("wait")
}

/// The ABI, or `None` (test skipped) when this kernel has no Landlock.
fn landlock() -> Option<u32> {
    match sandbox::availability() {
        Ok(abi) => Some(abi),
        Err(e) => {
            assert!(
                e.starts_with("Landlock is not available in this kernel: "),
                "{e}"
            );
            assert!(
                std::env::var_os("HERD_REQUIRE_LANDLOCK").is_none(),
                "HERD_REQUIRE_LANDLOCK is set, but {e}"
            );
            eprintln!("skipped: {e}");
            None
        }
    }
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn availability_reports_abi() {
    let Some(abi) = landlock() else { return };
    eprintln!("Landlock ABI: {abi}");
    assert!(abi >= 1);
}

#[test]
fn unavailable_kernel_refuses_to_prepare() {
    let Err(reason) = sandbox::availability() else {
        return;
    };
    let a = tempfile::tempdir().unwrap();
    assert_eq!(sandbox::prepare(&spec(&[a.path()])).err(), Some(reason));
}

#[tokio::test]
async fn child_writes_only_allowed_dirs() {
    let Some(_) = landlock() else { return };
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let o = run(
        &spec(&[a.path()]),
        r#"echo z > /dev/null; echo x > "$A/f"; echo y > "$B/f""#,
        a.path(),
        b.path(),
    )
    .await;
    let err = stderr(&o);
    assert!(a.path().join("f").exists(), "{err}");
    assert!(!b.path().join("f").exists());
    assert!(err.contains("Permission denied"), "{err}");
    assert!(!err.contains("/dev/null"), "{err}");
    assert!(!o.status.success());
}

#[tokio::test]
async fn parent_stays_unrestricted() {
    let Some(_) = landlock() else { return };
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let o = run(&spec(&[a.path()]), r#"echo y > "$B/f""#, a.path(), b.path()).await;
    assert!(!o.status.success());
    assert!(!b.path().join("f").exists());
    std::fs::write(b.path().join("g"), "parent").expect("parent write");
    assert_eq!(
        std::fs::read_to_string(b.path().join("g")).unwrap(),
        "parent"
    );
}

#[tokio::test]
async fn symlinked_allowed_dir() {
    let Some(_) = landlock() else { return };
    let a = tempfile::tempdir().unwrap();
    let links = tempfile::tempdir().unwrap();
    let l = links.path().join("L");
    std::os::unix::fs::symlink(a.path(), &l).unwrap();
    let b = tempfile::tempdir().unwrap();
    let o = run(&spec(&[&l]), r#"echo x > "$A/f""#, &l, b.path()).await;
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(a.path().join("f").exists());
}

#[tokio::test]
async fn rename_out_of_allowed_dir_denied() {
    let Some(abi) = landlock() else { return };
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    std::fs::write(a.path().join("f"), "inside").unwrap();
    std::fs::write(b.path().join("h"), "outside").unwrap();

    // Out of the allowed dir: refused (EXDEV makes mv fall back to copy +
    // unlink; the copy into B is refused too). The source stays.
    let o = run(
        &spec(&[a.path()]),
        r#"mv "$A/f" "$B/f""#,
        a.path(),
        b.path(),
    )
    .await;
    assert!(!o.status.success(), "abi {abi}: {}", stderr(&o));
    assert_eq!(
        std::fs::read_to_string(a.path().join("f")).unwrap(),
        "inside"
    );
    assert!(!b.path().join("f").exists());

    // Into the allowed dir from outside: refused, the source stays.
    let o = run(
        &spec(&[a.path()]),
        r#"mv "$B/h" "$A/h""#,
        a.path(),
        b.path(),
    )
    .await;
    assert!(!o.status.success(), "abi {abi}: {}", stderr(&o));
    assert_eq!(
        std::fs::read_to_string(b.path().join("h")).unwrap(),
        "outside"
    );

    // Inside the allowed dir: allowed.
    let o = run(
        &spec(&[a.path()]),
        r#"mv "$A/f" "$A/g""#,
        a.path(),
        b.path(),
    )
    .await;
    assert!(o.status.success(), "abi {abi}: {}", stderr(&o));
    assert!(!a.path().join("f").exists());
    assert_eq!(
        std::fs::read_to_string(a.path().join("g")).unwrap(),
        "inside"
    );

    // Between two allowed dirs: allowed with REFER (ABI >= 2); below ABI 2 a
    // rename across directories is always refused. Either way nothing is lost.
    let c = tempfile::tempdir().unwrap();
    let o = run(
        &spec(&[a.path(), c.path()]),
        r#"mv "$A/g" "$B/g""#,
        a.path(),
        c.path(),
    )
    .await;
    if abi >= 2 {
        assert!(o.status.success(), "abi {abi}: {}", stderr(&o));
        assert!(c.path().join("g").exists());
    } else if o.status.success() {
        assert!(c.path().join("g").exists());
    } else {
        assert!(a.path().join("g").exists());
    }
}

#[test]
fn missing_required_dir_is_an_error() {
    let Some(_) = landlock() else { return };
    let e = sandbox::prepare(&spec(&[Path::new("/nonexistent")]))
        .err()
        .unwrap();
    assert!(e.starts_with("/nonexistent: "), "{e}");
}

#[test]
fn missing_optional_dir_is_skipped() {
    let Some(_) = landlock() else { return };
    let a = tempfile::tempdir().unwrap();
    let mut s = spec(&[a.path()]);
    s.optional_dirs.push(PathBuf::from("/nonexistent-optional"));
    assert!(sandbox::prepare(&s).is_ok());
}

#[tokio::test]
async fn regular_file_rule_allows_writing_that_file_only() {
    let Some(_) = landlock() else { return };
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let db = b.path().join("db");
    std::fs::write(&db, "").unwrap();
    let mut s = spec(&[a.path()]);
    s.files.push(db.clone());
    let o = run(
        &s,
        r#"echo x >> "$B/db"; echo y > "$B/other""#,
        a.path(),
        b.path(),
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(&db).unwrap(),
        "x\n",
        "{}",
        stderr(&o)
    );
    assert!(!b.path().join("other").exists());
}

#[tokio::test]
async fn grandchild_is_restricted_too() {
    let Some(_) = landlock() else { return };
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let o = run(
        &spec(&[a.path()]),
        r#"sh -c 'echo y > "$B/f"'"#,
        a.path(),
        b.path(),
    )
    .await;
    assert!(!o.status.success());
    assert!(!b.path().join("f").exists());
}
