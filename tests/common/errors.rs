use anyhow::format_err;
use anyhow::{Result, bail};
use clap::Parser;
use maturin::{BuildOptions, BuildOrchestrator};

/// Check that you get a good error message if you forgot to set the extension-module feature
pub fn pyo3_no_extension_module() -> Result<()> {
    let target_dir = crate::common::BuildTargetDir::shared("test-crates/pyo3-no-extension-module");
    let target_dir_str = target_dir.path().display().to_string();
    // The first argument is ignored by clap
    let cli = vec![
        "build",
        "--manifest-path",
        "test-crates/pyo3-no-extension-module/Cargo.toml",
        "--quiet",
        "--target-dir",
        target_dir_str.as_str(),
        "--out",
        "test-crates/targets/pyo3_no_extension_module",
        "--auditwheel",
        "check",
    ];

    let options = BuildOptions::try_parse_from(cli)?;
    let build_context = options
        .into_build_context()
        .strip(crate::common::TEST_STRIP)
        .editable(false)
        .build()?;
    let _fixture_lock = target_dir.lock()?;
    let result = BuildOrchestrator::new(&build_context).build_wheels();
    if let Err(err) = result {
        if !(err
            .source()
            .ok_or_else(|| format_err!("{}", err))?
            .to_string()
            .starts_with("Your library links libpython"))
        {
            return Err(err);
        }
    } else {
        bail!("Should have errored");
    }

    Ok(())
}

/// Make sure cargo metadata doesn't create a lock file when --locked was passed
///
/// https://github.com/PyO3/maturin/issues/472
pub fn locked_doesnt_build_without_cargo_lock() -> Result<()> {
    // The first argument is ignored by clap
    let cli = vec![
        "build",
        "--manifest-path",
        "test-crates/lib_with_path_dep/Cargo.toml",
        "--locked",
        "-itargetspython",
        "--target-dir",
        "test-crates/targets/locked_doesnt_build_without_cargo_lock",
    ];
    let options = BuildOptions::try_parse_from(cli)?;
    let result = options
        .into_build_context()
        .strip(crate::common::TEST_STRIP)
        .editable(false)
        .build();
    if let Err(err) = result {
        let err_string = err
            .source()
            .ok_or_else(|| format_err!("{}", err))?
            .to_string();
        if !err_string.starts_with("`cargo metadata` exited with an error:") {
            bail!("{:?}", err_string);
        }
    } else {
        bail!("Should have errored");
    }

    Ok(())
}
