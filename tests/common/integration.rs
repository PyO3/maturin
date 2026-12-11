use crate::common::{
    PreparedEnv, TestEnvKind, TestPackageCopy, case_target_dir, case_wheel_dir, check_installed,
    cleanup_case, create_named_virtualenv, prepare_case_package, prepare_test_env,
    shared_target_dir, test_python_path,
};
use anyhow::{Context, Result, bail};
#[cfg(feature = "zig")]
use cargo_zigbuild::Zig;
use clap::Parser;
use fs_err::File;
use fs4::fs_err3::FileExt;
use maturin::{BuildOptions, BuildOrchestrator, BuiltArtifactTag, Target};
use normpath::PathExt;
use std::collections::HashSet;
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str;

/// A table-driven wheel build/install integration scenario.
///
/// The case id is used to derive wheel output, cargo target, and virtualenv paths, so it should
/// remain stable and descriptive when possible.
#[derive(Clone, Copy)]
pub struct IntegrationCase<'a> {
    /// Stable identifier used for derived test paths and failure messages.
    pub id: &'a str,
    /// Repo-relative path to the package under test.
    pub package: &'a str,
    /// Optional copied-workspace configuration for fixtures that generate files in-tree.
    pub package_copy: Option<TestPackageCopy<'a>>,
    /// Optional explicit bindings override passed to `maturin build`.
    pub bindings: Option<&'a str>,
    /// Whether this case should exercise the zig-backed build path when available.
    pub zig: bool,
    /// Optional explicit compilation target for the build.
    pub target: Option<&'a str>,
    /// Do introspection to generate type stubs
    pub generate_stubs: bool,
    /// Build with `--pgo` flag
    pub pgo: bool,
}

impl<'a> IntegrationCase<'a> {
    pub fn new(id: &'a str, package: &'a str) -> Self {
        Self {
            id,
            package,
            package_copy: None,
            bindings: None,
            zig: false,
            target: None,
            generate_stubs: false,
            pgo: false,
        }
    }

    pub fn copied(mut self, copy: TestPackageCopy<'a>) -> Self {
        self.package_copy = Some(copy);
        self
    }

    pub fn zig(mut self) -> Self {
        self.zig = true;
        self
    }

    pub fn target(mut self, target: &'a str) -> Self {
        self.target = Some(target);
        self
    }

    pub fn generate_stubs(mut self) -> Self {
        self.generate_stubs = true;
        self
    }

    pub fn pgo(mut self) -> Self {
        self.pgo = true;
        self
    }
}

// The zig wrappers consult CARGO_BIN_EXE_cargo-zigbuild via process env, so zig builds run in a
// subprocess where that override can be scoped to the command instead of mutating global state.
fn build_wheels_with_subprocess(
    cli: &[std::ffi::OsString],
    wheel_dir: &Path,
) -> Result<Vec<PathBuf>> {
    if wheel_dir.is_dir() {
        fs_err::remove_dir_all(wheel_dir)?;
    }
    fs_err::create_dir_all(wheel_dir)?;

    let output = Command::new(env!("CARGO_BIN_EXE_maturin"))
        .args(cli)
        .env(
            "CARGO_BIN_EXE_cargo-zigbuild",
            env!("CARGO_BIN_EXE_maturin"),
        )
        .output()
        .context("failed to invoke maturin build for zig integration test")?;
    if !output.status.success() {
        bail!(
            "maturin build failed with {}.\n--- Stdout:\n{}\n--- Stderr:\n{}",
            output.status,
            str::from_utf8(&output.stdout)?.trim(),
            str::from_utf8(&output.stderr)?.trim(),
        );
    }

    let mut wheels = fs_err::read_dir(wheel_dir)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "whl"))
        .collect::<Vec<_>>();
    wheels.sort();
    if wheels.is_empty() {
        bail!(
            "maturin build succeeded but produced no wheels in {}",
            wheel_dir.display()
        );
    }
    Ok(wheels)
}

fn install_and_check_wheel(
    package: &Path,
    wheel: &Path,
    venv_dir: &Path,
    python: &Path,
) -> Result<()> {
    let command = [
        "-m",
        "pip",
        "--disable-pip-version-check",
        "--no-cache-dir",
        "install",
        "--force-reinstall",
    ];
    let output = Command::new(python)
        .args(command)
        .arg(dunce::simplified(wheel))
        .output()
        .context(format!("pip install failed with {python:?}"))?;
    if !output.status.success() {
        let full_command = format!("{} {}", python.display(), command.join(" "));
        bail!(
            "pip install in {} failed running {:?}: {}\n--- Stdout:\n{}\n--- Stderr:\n{}\n---\n",
            venv_dir.display(),
            full_command,
            output.status,
            str::from_utf8(&output.stdout)?.trim(),
            str::from_utf8(&output.stderr)?.trim(),
        );
    }
    if !output.stderr.is_empty() {
        bail!(
            "pip raised a warning running {:?}: {}\n--- Stdout:\n{}\n--- Stderr:\n{}\n---\n",
            command,
            output.status,
            str::from_utf8(&output.stdout)?.trim(),
            str::from_utf8(&output.stderr)?.trim(),
        );
    }
    check_installed(package, python)
}

/// For each installed python version, this builds a wheel, creates a virtualenv if it
/// doesn't exist, installs the package and runs check_installed.py
pub fn test_integration(case: &IntegrationCase<'_>) -> Result<()> {
    let package_path = prepare_case_package(case.id, case.package, case.package_copy)?;
    let package = package_path.as_path();
    let package_string = package.join("Cargo.toml").display().to_string();

    // The first argument is ignored by clap
    let shed = case_wheel_dir(case.id);
    // pgo and zig change compile flags and an explicit target changes the toolchain, so those
    // cases keep an isolated target dir instead of the shared per-family one.
    let isolated_target_dir = case.pgo || case.zig || case.target.is_some();
    let target_dir = if isolated_target_dir {
        case_target_dir(case.id)
    } else {
        shared_target_dir(case.package)
    };
    let python_interp = test_python_path();
    let mut cli: Vec<std::ffi::OsString> = vec![
        "build".into(),
        "--quiet".into(),
        "--manifest-path".into(),
        package_string.into(),
        "--target-dir".into(),
        target_dir.into_os_string(),
        "--out".into(),
        shed.clone().into_os_string(),
    ];

    if let Some(bindings) = case.bindings {
        cli.push("--bindings".into());
        cli.push(bindings.into());
    }

    if let Some(target) = case.target {
        cli.push("--target".into());
        cli.push(target.into())
    }

    #[cfg(feature = "zig")]
    let zig_found = Zig::find_zig().is_ok();
    #[cfg(not(feature = "zig"))]
    let zig_found = false;

    let test_zig = if case.zig && (env::var("GITHUB_ACTIONS").is_ok() || zig_found) {
        cli.push("--zig".into());
        true
    } else {
        cli.push("--compatibility".into());
        cli.push("linux".into());
        false
    };

    // One scope up to extend the lifetime
    let venvs_dir = Path::new("test-crates")
        .normalize()?
        .into_path_buf()
        .join("venvs");
    fs_err::create_dir_all(&venvs_dir)?;
    let cffi_provider = "cffi-provider";
    let cffi_venv = venvs_dir.join(cffi_provider);

    // on PyPy, we should use the bundled cffi
    let build_python = if let Some(interp) = python_interp
        .as_ref()
        .filter(|interp| interp.contains("pypy"))
    {
        cli.push("--interpreter".into());
        cli.push(interp.into());
        Some(PathBuf::from(interp))
    } else {
        // Install cffi in a separate environment

        // All tests try to use this venv at the same time, so we need to make sure only one
        // modifies it at a time and that during that time, no other test reads it.
        let file = File::create(venvs_dir.join("cffi-provider.lock"))?;
        file.lock_exclusive()?;

        let target_triple = Target::from_target_triple(None)?;
        let mut python = target_triple.get_venv_python(&cffi_venv);

        // possible arch mismatch between the python interpreter and the cffi venv if e.g.
        // testing in containers that on the host, clean up conservatively if so
        if python.exists() {
            let output = Command::new(&python)
                .args(["-c", "import cffi"])
                .output()
                .with_context(|| format!("cffi import check failed with {python:?}"))?;
            if !output.status.success() {
                fs_err::remove_dir_all(&cffi_venv)?;
            }
        }

        // ... and then create if needed
        if !cffi_venv.is_dir() {
            create_named_virtualenv(cffi_provider, python_interp.clone().map(PathBuf::from))?;
            // re-resolve python because on windows `get_venv_python` depends on what's
            // actually installed
            python = target_triple.get_venv_python(&cffi_venv);
            assert!(python.is_file(), "cffi venv not created correctly");
            let pip_install_cffi = [
                "-m",
                "pip",
                "--disable-pip-version-check",
                "--no-cache-dir",
                "install",
                "cffi",
            ];
            let output = Command::new(&python)
                .args(pip_install_cffi)
                .output()
                .with_context(|| format!("pip install cffi failed with {python:?}"))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let stdout = String::from_utf8_lossy(&output.stdout);
                bail!(
                    "Installing cffi into {} failed.\nstdout: {}\nstderr: {}",
                    cffi_venv.display(),
                    stdout,
                    stderr
                );
            }
        };
        file.unlock()?;
        cli.push("--interpreter".into());
        cli.push(python.as_os_str().to_owned());
        Some(python)
    };

    if case.generate_stubs {
        cli.push("--generate-stubs".into());
    }

    if test_zig {
        // Zig wrappers read CARGO_BIN_EXE_cargo-zigbuild from the process environment. Run the
        // build in a subprocess so the override is scoped to that command instead of mutating
        // the global test process environment.
        let wheels = build_wheels_with_subprocess(&cli, &shed)?;
        for filename in wheels {
            check_for_duplicates(&filename)?;
            let mut venv_name = format!("{}-py3", case.id);
            if let Some(target) = case.target {
                venv_name = format!("{venv_name}-{target}");
            }
            let PreparedEnv {
                env_dir: venv_dir,
                python,
            } = prepare_test_env(&venv_name, TestEnvKind::Venv, &[], build_python.clone())?;

            install_and_check_wheel(package, &filename, &venv_dir, &python)?;
        }
        cleanup_case(case.id);
        return Ok(());
    }

    let options: BuildOptions = BuildOptions::try_parse_from(cli)?;
    let build_context = options
        .into_build_context()
        .strip(crate::common::TEST_STRIP)
        .editable(false)
        .pgo(case.pgo)
        .build()?;
    let fixture_lock = if isolated_target_dir {
        None
    } else {
        Some(crate::common::lock_fixture(case.package)?)
    };
    let wheels = BuildOrchestrator::new(&build_context).build_wheels()?;
    drop(fixture_lock);

    // For abi3 on unix, we didn't use a python interpreter, but we need one here
    let interpreter = if build_context.python.interpreter.is_empty() {
        let error_message = "python3 should be a python interpreter";
        let venv_interpreter = maturin::PythonInterpreter::check_executable(
            python_interp.as_deref().unwrap_or("python3"),
            &build_context.project.target,
            build_context.project.bridge(),
        )
        .context(error_message)?
        .context(error_message)?;
        vec![venv_interpreter]
    } else {
        build_context.python.interpreter
    };
    // We can do this since we know that wheels are built and returned in the
    // order they are in the build context
    for (wheel, python_interpreter) in wheels.iter().zip(interpreter) {
        let filename = &wheel.path;
        check_for_duplicates(filename)?;
        let mut venv_name = if matches!(&wheel.tag, BuiltArtifactTag::Universal) {
            format!("{}-py3", case.id)
        } else {
            format!(
                "{}-py{}.{}",
                case.id, python_interpreter.major, python_interpreter.minor,
            )
        };
        if let Some(target) = case.target {
            venv_name = format!("{venv_name}-{target}");
        }
        let PreparedEnv {
            env_dir: venv_dir,
            python,
        } = prepare_test_env(
            &venv_name,
            TestEnvKind::Venv,
            &[],
            python_interpreter.executable().map(Path::to_path_buf),
        )?;

        install_and_check_wheel(package, filename, &venv_dir, &python)?;
    }

    cleanup_case(case.id);
    Ok(())
}

pub fn test_integration_uv_multi_python(case: &IntegrationCase<'_>) -> Result<()> {
    let package_path = prepare_case_package(case.id, case.package, case.package_copy)?;
    let package = package_path.as_path();
    let uv = which::which("uv").context("uv is required for this integration test")?;
    let target = Target::from_target_triple(None)?;
    let mut interpreters = Vec::new();

    for minor in [12, 13] {
        let env_dir = Path::new("test-crates")
            .join("venvs")
            .join(format!("{}-py3{minor}", case.id));
        if env_dir.is_dir() {
            fs_err::remove_dir_all(&env_dir)?;
        }
        let python_request = if cfg!(all(windows, target_arch = "aarch64")) {
            // see https://github.com/astral-sh/uv/issues/19015
            // for now uv prefers x64 python on windows aarch64, need
            // to directly request aarch64 python
            format!("3.{minor}-aarch64")
        } else {
            format!("3.{minor}")
        };
        let output = Command::new(&uv)
            .args([
                "venv",
                "--seed",
                "--managed-python",
                "--python",
                &python_request,
            ])
            .arg(&env_dir)
            .output()
            .context("failed to create uv virtualenv")?;
        if !output.status.success() {
            bail!(
                "uv failed to create a Python 3.{minor} environment: {}\n--- Stdout:\n{}\n--- Stderr:\n{}",
                output.status,
                str::from_utf8(&output.stdout)?.trim(),
                str::from_utf8(&output.stderr)?.trim(),
            );
        }
        interpreters.push((env_dir.clone(), target.get_venv_python(&env_dir)));
    }

    let mut cli: Vec<std::ffi::OsString> = vec![
        "build".into(),
        "--quiet".into(),
        "--manifest-path".into(),
        package.join("Cargo.toml").into_os_string(),
        "--interpreter".into(),
    ];
    cli.extend(
        interpreters
            .iter()
            .map(|(_, python)| python.as_os_str().to_owned()),
    );
    cli.push("--target-dir".into());
    cli.push(case_target_dir(case.id).into_os_string());
    cli.push("--out".into());
    cli.push(case_wheel_dir(case.id).into_os_string());

    let options = BuildOptions::try_parse_from(cli)?;
    let build_context = options
        .into_build_context()
        .strip(crate::common::TEST_STRIP)
        .editable(false)
        .pgo(case.pgo)
        .build()?;
    let wheels = BuildOrchestrator::new(&build_context).build_wheels()?;

    let universal = wheels
        .iter()
        .all(|wheel| matches!(wheel.tag, BuiltArtifactTag::Universal));
    if universal {
        assert_eq!(wheels.len(), 1);
        for (env_dir, python) in &interpreters {
            install_and_check_wheel(package, &wheels[0].path, env_dir, python)?;
        }
    } else {
        assert_eq!(wheels.len(), interpreters.len());
        for (wheel, (env_dir, python)) in wheels.iter().zip(&interpreters) {
            install_and_check_wheel(package, &wheel.path, env_dir, python)?;
        }
    }

    cleanup_case(case.id);
    Ok(())
}

pub fn test_integration_conda(
    package: impl AsRef<Path>,
    bindings: Option<&str>,
    case_id: &str,
) -> Result<()> {
    use crate::common::create_conda_env;
    use std::path::PathBuf;
    use std::process::Stdio;

    let package_string = package.as_ref().join("Cargo.toml").display().to_string();

    // Create environments to build against, prepended with "A" to ensure that integration
    // tests are executed with these environments. Conda env creation is slow, so only cover
    // the oldest and newest supported versions instead of every minor release in between.
    let mut interpreters = Vec::new();
    for minor in [10, 14] {
        let (_, venv_python) = create_conda_env(&format!("maturin-{case_id}-3{minor}"), 3, minor)?;
        interpreters.push(venv_python);
    }

    // The first argument is ignored by clap
    let mut cli: Vec<std::ffi::OsString> = vec![
        "build".into(),
        "--manifest-path".into(),
        package_string.into(),
        "--quiet".into(),
        "--interpreter".into(),
    ];
    for interp in &interpreters {
        cli.push(interp.to_str().unwrap().into());
    }

    if let Some(bindings) = bindings {
        cli.push("--bindings".into());
        cli.push(bindings.into());
    }

    cli.push("--target-dir".into());
    cli.push(case_target_dir(case_id).into_os_string());
    cli.push("--out".into());
    cli.push(case_wheel_dir(case_id).into_os_string());

    let options = BuildOptions::try_parse_from(cli)?;

    let build_context = options
        .into_build_context()
        .strip(crate::common::TEST_STRIP)
        .editable(false)
        .build()?;
    let wheels = BuildOrchestrator::new(&build_context).build_wheels()?;

    let mut conda_wheels: Vec<(PathBuf, PathBuf)> = vec![];
    for (wheel, python_interpreter) in wheels.iter().zip(build_context.python.interpreter) {
        if let Some(executable) = python_interpreter.executable()
            && executable.to_string_lossy().contains(case_id)
        {
            conda_wheels.push((wheel.path.clone(), executable.to_path_buf()))
        }
    }

    assert_eq!(
        interpreters.len(),
        conda_wheels.len(),
        "Error creating or detecting conda environments."
    );
    for (wheel_file, executable) in conda_wheels {
        let output = Command::new(&executable)
            .args([
                "-m",
                "pip",
                "--disable-pip-version-check",
                "install",
                "--force-reinstall",
            ])
            .arg(dunce::simplified(&wheel_file))
            .stderr(Stdio::inherit())
            .output()?;
        if !output.status.success() {
            panic!();
        }
        check_installed(package.as_ref(), &executable)?;
    }

    cleanup_case(case_id);
    Ok(())
}

/// See <https://github.com/PyO3/maturin/issues/2106> and
/// <https://github.com/PyO3/maturin/issues/2066>.
fn check_for_duplicates(wheel: &Path) -> Result<()> {
    let mut seen = HashSet::new();
    let mut reader = File::open(wheel)?;
    // We have to use this API since `ZipArchive` deduplicates names.
    while let Some(file) = zip::read::read_zipfile_from_stream(&mut reader)? {
        let name = file.name()?;
        if !seen.insert(name.to_string()) {
            bail!("Duplicate file: {}", name);
        }
    }
    Ok(())
}
