use crate::common::handle_result;
use crate::common::pep517::{Pep517Case, target_has_profile, test_pep517};
use std::process::Command;

#[test]
fn pep517_default_profile() {
    let case = Pep517Case::new("pep517-pyo3-ffi-pure", "test-crates/pyo3-ffi-pure");
    handle_result(test_pep517(&case));

    assert!(target_has_profile(case.id, "release"));
    assert!(!target_has_profile(case.id, "debug"));
}

#[test]
fn pep517_editable_profile() {
    let case =
        Pep517Case::new("pep517-pyo3-ffi-pure-editable", "test-crates/pyo3-ffi-pure").editable();
    handle_result(test_pep517(&case));

    assert!(!target_has_profile(case.id, "release"));
    assert!(target_has_profile(case.id, "debug"));
}

/// Regression test: tracing output must go to stderr, not stdout.
///
/// The PEP 517 protocol uses stdout as a structured channel — pip reads the last
/// line to find the output directory/filename. If tracing leaks to stdout (which
/// happens when RUST_LOG is set and the subscriber writes to stdout), pip fails.
#[test]
fn pep517_tracing_does_not_leak_to_stdout() {
    let output = Command::new(env!("CARGO_BIN_EXE_maturin"))
        // Any subcommand that triggers setup_logging will do; `--help` is
        // handled by clap before logging is initialised, so use `list-python`
        // which is cheap and deterministic.
        .args(["list-python", "--target", "x86_64-unknown-linux-gnu"])
        .env("RUST_LOG", "info")
        .output()
        .expect("failed to run maturin");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    // Tracing output contains level markers like "INFO", "DEBUG", "TRACE" and
    // timestamps. None of that should appear on stdout. We match without surrounding
    // spaces because ANSI colour codes may be adjacent to the level name.
    for line in stdout.lines() {
        assert!(
            !line.contains("INFO") && !line.contains("DEBUG") && !line.contains("TRACE"),
            "tracing output leaked to stdout: {line:?}\n\nFull stdout:\n{stdout}\nFull stderr:\n{stderr}",
        );
    }

    // Verify that tracing output did land on stderr (sanity check that RUST_LOG was effective).
    assert!(
        stderr.contains("INFO") || stderr.contains("DEBUG") || stderr.contains("TRACE"),
        "expected tracing output on stderr but found none.\nstderr:\n{stderr}",
    );
}

#[test]
fn pep517_python_backend_unit_tests() {
    let python = crate::common::default_test_python();
    let repo_root = crate::common::repo_root();
    let output = Command::new(&python)
        .args([
            "-m",
            "unittest",
            "discover",
            "-s",
            "tests",
            "-p",
            "test_pep517_backend.py",
            "-v",
        ])
        .current_dir(&repo_root)
        .env("PYTHONPATH", &repo_root)
        .output()
        .expect("failed to run python unittest for PEP 517 backend");
    assert!(
        output.status.success(),
        "PEP 517 Python backend unit tests failed:\n---stdout:\n{}\n---stderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn pep517_write_sdist_prints_basename_and_discovers_src_layout() {
    let tmp = tempfile::tempdir().unwrap();
    let sdist_dir = tmp.path().join("sdist");
    let result_file = tmp.path().join("result.json");
    fs_err::create_dir_all(&sdist_dir).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_maturin"))
        .args(["pep517", "write-sdist", "--sdist-directory"])
        .arg(&sdist_dir)
        .arg("--result-file")
        .arg(&result_file)
        .current_dir("test-crates/pyo3-mixed-src")
        .output()
        .expect("failed to run maturin pep517 write-sdist");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stderr:\n{stderr}");

    let expected_name = "pyo3_mixed_src-2.1.3.tar.gz";
    assert_eq!(stdout.trim(), expected_name);
    assert!(!stdout.trim().contains('/') && !stdout.trim().contains('\\'));
    assert!(sdist_dir.join(expected_name).is_file());

    let result_json: serde_json::Value =
        serde_json::from_str(&fs_err::read_to_string(&result_file).unwrap()).unwrap();
    assert_eq!(
        result_json,
        serde_json::json!({ "artifact": expected_name })
    );
}
