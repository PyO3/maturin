#[cfg(feature = "sbom")]
use crate::common::{handle_result, other};

#[test]
#[cfg(feature = "sbom")]
fn pyo3_pure_sbom_wheel_files() {
    handle_result(other::check_wheel_files_with_sbom(
        "test-crates/pyo3-pure",
        "wheel-files-pyo3-pure-sbom",
    ))
}

#[test]
fn default_wheel_output_preserves_cargo_cache_tag() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let target_dir = temp_dir.path().join("target");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_maturin"))
        .args(["build", "--compatibility", "linux"])
        .current_dir("test-crates/bin-with-python-module")
        .env("CARGO_TARGET_DIR", &target_dir)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(target_dir.join("CACHEDIR.TAG").is_file());
    Ok(())
}
