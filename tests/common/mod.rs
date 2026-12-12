use anyhow::{Context, Result, bail};
use fs_err as fs;
use maturin::Target;
use normpath::PathExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::{env, str};

pub mod develop;
pub mod errors;
pub mod integration;
pub mod other;
pub mod pep517;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VenvPipMode {
    Seeded,
    BareUv,
    NonUvPip,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestEnvKind {
    Venv,
    Conda { major: usize, minor: usize },
}

pub struct PreparedEnv {
    pub env_dir: PathBuf,
    pub python: PathBuf,
}

/// Copy a fixture into an isolated per-case workspace before running the test.
///
/// Most cases run directly from `test-crates/...`, but some mixed-layout fixtures write generated
/// files back into their source tree. Those cases use a copied workspace under
/// `test-crates/case-packages/<case_id>` so parallel runs do not mutate the shared fixture.
#[derive(Clone, Copy)]
pub struct TestPackageCopy<'a> {
    /// Additional repo-relative fixture roots to copy alongside the primary package, such as path
    /// dependencies that live outside the package tree.
    pub extra_copy_paths: &'a [&'a str],
    /// Repo-relative generated files or directories to remove from the copied workspace before the
    /// test starts so each run begins from the checked-in fixture state.
    pub prune_copy_paths: &'a [&'a str],
}

pub const CFFI_MIXED_INCLUDE_EXCLUDE_COPY: TestPackageCopy<'static> = TestPackageCopy {
    extra_copy_paths: &[],
    prune_copy_paths: &[
        "test-crates/cffi-mixed-include-exclude/cffi_mixed_include_exclude/cffi_mixed_include_exclude",
        "test-crates/cffi-mixed-include-exclude/cffi_mixed_include_exclude/generated_info.txt",
    ],
};

pub const CFFI_MIXED_SUBMODULE_COPY: TestPackageCopy<'static> = TestPackageCopy {
    extra_copy_paths: &[],
    prune_copy_paths: &["test-crates/cffi-mixed-submodule/cffi_mixed_submodule/rust_module/rust"],
};

pub const CFFI_MIXED_WITH_PATH_DEP_COPY: TestPackageCopy<'static> = TestPackageCopy {
    extra_copy_paths: &[
        "test-crates/some_path_dep",
        "test-crates/transitive_path_dep",
    ],
    prune_copy_paths: &[
        "test-crates/cffi-mixed-with-path-dep/cffi_mixed_with_path_dep/cffi_mixed_with_path_dep",
    ],
};

pub const CFFI_MIXED_IMPLICIT_COPY: TestPackageCopy<'static> = TestPackageCopy {
    extra_copy_paths: &[],
    prune_copy_paths: &[
        "test-crates/cffi-mixed-implicit/python/cffi_mixed_implicit/some_rust/rust",
    ],
};

pub const CFFI_MIXED_PY_SUBDIR_COPY: TestPackageCopy<'static> = TestPackageCopy {
    extra_copy_paths: &[],
    prune_copy_paths: &["test-crates/cffi-mixed-py-subdir/python/cffi_mixed_py_subdir/_cffi_mixed"],
};

pub const CFFI_MIXED_SRC_COPY: TestPackageCopy<'static> = TestPackageCopy {
    extra_copy_paths: &[],
    prune_copy_paths: &["test-crates/cffi-mixed-src/src/cffi_mixed_src/cffi_mixed_src"],
};

/// Test builds must not strip symbols: uniffi proc-macro bindings and pyo3
/// stub generation read metadata from the compiled artifact, which
/// `-C strip=symbols` would remove.
pub const TEST_STRIP: Option<bool> = Some(false);

pub fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

pub fn repo_test_crates_dir() -> PathBuf {
    repo_root().join("test-crates")
}

pub fn case_target_dir(case_id: &str) -> PathBuf {
    repo_test_crates_dir().join("targets").join(case_id)
}

#[derive(serde::Deserialize)]
struct LockfileSummary {
    #[serde(default)]
    package: Vec<LockedPackageSummary>,
}

#[derive(serde::Deserialize)]
struct LockedPackageSummary {
    name: String,
    version: String,
}

fn major_minor(version: &str) -> Option<String> {
    let mut parts = version.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next()?.parse().ok()?;
    Some(format!("{major}.{minor}"))
}

fn resolve_package_for_lookup(package: &Path) -> (PathBuf, PathBuf, Option<PathBuf>) {
    let resolved = if package.is_absolute() {
        package.to_path_buf()
    } else {
        repo_root().join(package)
    };
    let comps: Vec<_> = resolved.components().collect();
    if let Some(tc_idx) = comps.iter().rposition(|c| c.as_os_str() == "test-crates") {
        let enclosing_test_crates: PathBuf = comps[..=tc_idx].iter().collect();
        let rel_from_test_crates: PathBuf = comps[tc_idx..].iter().collect();
        let checked_in = repo_root().join(rel_from_test_crates);
        let fallback = (checked_in != resolved).then_some(checked_in);
        if resolved.exists() {
            return (resolved, enclosing_test_crates, fallback);
        }
        if let Some(checked_in) = fallback {
            return (checked_in, repo_test_crates_dir(), None);
        }
        return (resolved, enclosing_test_crates, None);
    }
    let bound = resolved.parent().unwrap_or(&resolved).to_path_buf();
    (resolved, bound, None)
}

fn find_lockfile_up_to(package_dir: &Path, test_crates_bound: &Path) -> Option<PathBuf> {
    let manifest_path = manifest_path_for_package(package_dir);
    let mut dir = manifest_path.parent();
    while let Some(current) = dir {
        if current == test_crates_bound || !current.starts_with(test_crates_bound) {
            break;
        }
        let candidate = current.join("Cargo.lock");
        if candidate.is_file() {
            return Some(candidate);
        }
        dir = current.parent();
    }
    None
}

fn read_lockfile_summary(
    resolved: &Path,
    bound: &Path,
    fallback: Option<&Path>,
) -> Option<LockfileSummary> {
    let lockfile_path = find_lockfile_up_to(resolved, bound)
        .or_else(|| fallback.and_then(|fb| find_lockfile_up_to(fb, &repo_test_crates_dir())))?;
    let contents = fs::read_to_string(lockfile_path).ok()?;
    toml::from_str(&contents).ok()
}

/// Whether maturin builds `package` with cffi bindings, so the build needs a Python with `cffi`.
///
/// Mirrors maturin's bridge detection: an explicit `bindings` key in `pyproject.toml` wins,
/// otherwise a `cdylib` that depends on none of `pyo3`, `pyo3-ffi`, or `uniffi` falls back to
/// cffi (as `test-crates/with-data` does).
pub fn package_is_cffi(package: &Path) -> bool {
    use maturin::pyproject_toml::{Bindings, PyProjectToml};

    if fixture_name(package).starts_with("cffi") {
        return true;
    }
    let (resolved, bound, fallback) = resolve_package_for_lookup(package);
    // Outer `None`: no `pyproject.toml` found; inner `None`: no `bindings` key.
    let find_bindings = |start: &Path, stop: &Path| -> Option<Option<Bindings>> {
        let mut dir = Some(start);
        while let Some(current) = dir {
            if current == stop || !current.starts_with(stop) {
                break;
            }
            let pyproject_file = current.join("pyproject.toml");
            if pyproject_file.is_file() {
                return Some(
                    PyProjectToml::new(&pyproject_file)
                        .ok()
                        .and_then(|p| p.bindings()),
                );
            }
            dir = current.parent();
        }
        None
    };
    let bindings = find_bindings(&resolved, &bound)
        .or_else(|| {
            fallback
                .as_deref()
                .and_then(|fb| find_bindings(fb, &repo_test_crates_dir()))
        })
        .flatten();
    if let Some(bindings) = bindings {
        return bindings == Bindings::Cffi;
    }

    let has_binding_dependency = read_lockfile_summary(&resolved, &bound, fallback.as_deref())
        .is_some_and(|summary| {
            summary
                .package
                .iter()
                .any(|p| matches!(p.name.as_str(), "pyo3" | "pyo3-ffi" | "uniffi"))
        });
    let is_cdylib = fs::read_to_string(manifest_path_for_package(&resolved))
        .ok()
        .and_then(|contents| toml::from_str::<toml::Table>(&contents).ok())
        .and_then(|manifest| {
            let crate_types = manifest.get("lib")?.get("crate-type")?.as_array()?;
            Some(crate_types.iter().any(|t| t.as_str() == Some("cdylib")))
        })
        .unwrap_or(false);
    is_cdylib && !has_binding_dependency
}

fn shared_target_dir(package: &Path) -> PathBuf {
    let (resolved, bound, fallback) = resolve_package_for_lookup(package);
    let family = read_lockfile_summary(&resolved, &bound, fallback.as_deref())
        .and_then(|summary| {
            if let Some(pkg) = summary.package.iter().find(|p| p.name == "uniffi")
                && let Some(mm) = major_minor(&pkg.version)
            {
                return Some(format!("shared-uniffi-{mm}"));
            }
            if let Some(pkg) = summary
                .package
                .iter()
                .find(|p| p.name == "pyo3" || p.name == "pyo3-ffi")
                && let Some(mm) = major_minor(&pkg.version)
            {
                return Some(format!("shared-pyo3-{mm}"));
            }
            None
        })
        .unwrap_or_else(|| {
            if package_is_cffi(&resolved) {
                "shared-cffi".to_string()
            } else {
                "shared-misc".to_string()
            }
        });

    repo_test_crates_dir().join("targets").join(family)
}

fn fixture_name(package: &Path) -> String {
    let comps: Vec<_> = package.components().collect();
    if let Some(idx) = comps.iter().rposition(|c| c.as_os_str() == "test-crates")
        && let Some(fixture) = comps.get(idx + 1)
    {
        return fixture.as_os_str().to_string_lossy().into_owned();
    }
    String::new()
}

/// Cargo target directory for a test build.
///
/// Isolated per-case target directories mean every case recompiles its whole dependency tree
/// from scratch, which dominates test time in CI. Cases with compatible build configurations
/// share a directory keyed by the fixture's locked `pyo3`/`pyo3-ffi` or `uniffi` `major.minor`
/// version (or `shared-cffi`/`shared-misc`) instead: dependencies compile once, cargo's build
/// lock serializes concurrent builds within a directory, and artifacts for different crates and
/// feature sets coexist keyed by cargo's fingerprint.
///
/// Cases must use [`BuildTargetDir::isolated`] when they:
/// - change compile flags per case (pgo, zig, explicit `--target`),
/// - build against multiple or unusual interpreters (conda, uv multi-python), or
/// - assert on target directory contents (pep517 profile checks).
pub enum BuildTargetDir {
    Isolated(PathBuf),
    Shared {
        target_dir: PathBuf,
        fixture: String,
    },
}

impl BuildTargetDir {
    pub fn isolated(case_id: &str) -> Self {
        Self::Isolated(case_target_dir(case_id))
    }

    pub fn shared(package: impl AsRef<Path>) -> Self {
        let package = package.as_ref();
        Self::Shared {
            target_dir: shared_target_dir(package),
            fixture: fixture_name(package),
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::Isolated(path) => path,
            Self::Shared { target_dir, .. } => target_dir,
        }
    }

    /// Serialize builds of the same fixture across concurrently running tests.
    ///
    /// Cargo's own build lock makes concurrent cargo invocations in a shared target directory
    /// safe, but maturin stages built artifacts under `target/maturin/`, moving them out of
    /// cargo's output path and back, so two concurrent maturin builds of the *same* crate race on
    /// the staged files. Hold the returned guard from before the build starts until the wheel is
    /// packed. Builds of different fixtures proceed in parallel; isolated directories need no lock.
    pub fn lock(&self) -> Result<Option<FixtureLock>> {
        match self {
            Self::Isolated(_) => Ok(None),
            Self::Shared { fixture, .. } => Ok(Some(lock_fixture_name(fixture)?)),
        }
    }
}

pub struct FixtureLock {
    _file: fs::File,
}

fn lock_fixture_name(fixture: &str) -> Result<FixtureLock> {
    use fs4::fs_err3::FileExt as _;

    let locks_dir = repo_test_crates_dir().join("targets").join("locks");
    fs::create_dir_all(&locks_dir)?;
    let lock_path = locks_dir.join(format!("{fixture}.lock"));
    let file = fs::File::create(&lock_path)?;
    file.lock_exclusive()?;
    Ok(FixtureLock { _file: file })
}

pub fn case_wheel_dir(case_id: &str) -> PathBuf {
    repo_test_crates_dir().join("wheels").join(case_id)
}

/// Remove the target and wheel directories for a test case to reclaim disk space.
///
/// Controlled by the `MATURIN_TEST_CLEANUP` environment variable. When set to `1` or `true`,
/// the cargo target directory and wheel output directory for the given case are deleted after the
/// test completes. This is useful in CI where disk space is limited and many test cases can
/// accumulate gigabytes of build artifacts.
pub fn cleanup_case(case_id: &str) {
    if env::var("MATURIN_TEST_CLEANUP")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        let target_dir = case_target_dir(case_id);
        if target_dir.is_dir() {
            let _ = fs::remove_dir_all(&target_dir);
        }
        let wheel_dir = case_wheel_dir(case_id);
        if wheel_dir.is_dir() {
            let _ = fs::remove_dir_all(&wheel_dir);
        }
    }
}

pub fn is_ci() -> bool {
    env::var("GITHUB_ACTIONS").is_ok()
}

pub fn has_conda() -> bool {
    which::which("conda").is_ok() || which::which("micromamba").is_ok()
}

pub fn has_uv() -> bool {
    which::which("uv").is_ok()
}

pub fn has_uniffi_bindgen() -> bool {
    which::which("uniffi-bindgen").is_ok()
}

pub fn skip_multi_python_test() -> bool {
    env::var("MATURIN_TEST_SKIP_MULTI_PYTHON")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// Check that the package is either not installed or works correctly
pub fn check_installed(package: &Path, python: &Path) -> Result<()> {
    let path = if cfg!(windows) {
        // on Windows, also add Scripts to PATH
        let python_dir = python.parent().unwrap();
        env::join_paths([&python_dir.join("Scripts"), python_dir])?.into()
    } else {
        python.parent().unwrap().to_path_buf()
    };
    let mut check_installed = Path::new(package)
        .join("check_installed")
        .join("check_installed.py");
    if !check_installed.is_file() {
        check_installed = Path::new(package)
            .parent()
            .unwrap()
            .join("check_installed")
            .join("check_installed.py");
    }
    let output = Command::new(python)
        .arg(check_installed)
        .env("PATH", path)
        .output()
        .unwrap();
    if !output.status.success() {
        bail!(
            "Check install fail: {} \n--- Stdout:\n{}\n--- Stderr:\n{}",
            output.status,
            str::from_utf8(&output.stdout)?,
            str::from_utf8(&output.stderr)?
        );
    }

    let stdout = str::from_utf8(&output.stdout).unwrap().trim();
    // Check the last line only: some interpreters (e.g. PyPy) may emit
    // extra debug output to stdout before our print("SUCCESS").
    let last_line = stdout.lines().last().unwrap_or("");

    if last_line != "SUCCESS" {
        panic!("Not SUCCESS: {stdout}");
    }

    Ok(())
}

/// Better error formatting
#[track_caller]
pub fn handle_result<T>(result: Result<T>) -> T {
    match result {
        Err(e) => {
            for cause in e.chain().rev() {
                eprintln!("Cause: {cause}");
            }
            panic!("{}", e);
        }
        Ok(result) => result,
    }
}

/// Get Python implementation
pub fn get_python_implementation(python_interp: &Path) -> Result<String> {
    let code = "import sys; print(sys.implementation.name, end='')";
    let output = Command::new(python_interp).arg("-c").arg(code).output()?;
    let python_impl = String::from_utf8(output.stdout).unwrap();
    Ok(python_impl)
}

/// Resolve the base Python interpreter executable used by the test suite.
///
/// Uses `MATURIN_TEST_PYTHON` when set, otherwise resolves `Target::get_python()` to an absolute
/// path on `PATH` so `maturin` and `uv venv -p` always target the same interpreter instead of `uv`
/// falling back to a different managed Python version for a bare `"python3"` command name.
pub fn default_test_python() -> PathBuf {
    if let Some(python) = test_python_path() {
        return PathBuf::from(python);
    }
    let name = Target::from_target_triple(None).unwrap().get_python();
    which::which(&name).unwrap_or(name)
}

/// Get the current tested Python implementation
pub fn test_python_implementation() -> Result<String> {
    get_python_implementation(&default_test_python())
}

pub fn get_python_version(python_interp: &Path) -> Result<(u32, u32)> {
    let code = "import sys; print(f'{sys.version_info.major}.{sys.version_info.minor}', end='')";
    let output = Command::new(python_interp).arg("-c").arg(code).output()?;
    let version = str::from_utf8(&output.stdout)?.trim();
    let (major, minor) = version
        .split_once('.')
        .with_context(|| format!("unexpected python version output: {version:?}"))?;
    Ok((major.parse()?, minor.parse()?))
}

pub fn test_python_version() -> Result<(u32, u32)> {
    get_python_version(&default_test_python())
}

/// Returns true when the current tested Python supports the abi3t stable ABI
/// (CPython >= 3.15). PyPy / GraalPy never support abi3t.
pub fn test_python_supports_abi3t() -> bool {
    if test_python_implementation()
        .map(|impl_name| impl_name != "cpython")
        .unwrap_or(true)
    {
        return false;
    }
    match test_python_version() {
        Ok((major, minor)) => (major, minor) >= (3, 15),
        Err(_) => false,
    }
}

/// Create virtualenv
pub fn create_virtualenv(
    name: &str,
    python_interp: Option<PathBuf>,
    pip_mode: VenvPipMode,
) -> Result<(PathBuf, PathBuf)> {
    let venv_interp = python_interp.unwrap_or_else(default_test_python);
    let venv_name = match get_python_implementation(&venv_interp) {
        Ok(python_impl) => format!("{name}-{python_impl}"),
        Err(_) => name.to_string(),
    };

    let venv_dir = create_named_virtualenv(&venv_name, Some(venv_interp), pip_mode)?;

    let target = Target::from_target_triple(None)?;
    let python = target.get_venv_python(&venv_dir);
    Ok((venv_dir, python))
}

fn strip_uv_from_pyvenv_cfg(venv_dir: &Path) -> Result<()> {
    let pyvenv_cfg = venv_dir.join("pyvenv.cfg");
    if pyvenv_cfg.is_file() {
        let content = fs::read_to_string(&pyvenv_cfg)?;
        let filtered: String = content
            .lines()
            .filter(|line| {
                !line
                    .split_once('=')
                    .is_some_and(|(key, _)| key.trim() == "uv")
            })
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(&pyvenv_cfg, filtered)?;
    }
    Ok(())
}

fn run_uv_venv(
    uv: &Path,
    seed: bool,
    interp: Option<&Path>,
    venv_dir: &Path,
) -> Result<std::process::Output> {
    let mut cmd = Command::new(uv);
    cmd.arg("venv");
    if seed {
        cmd.arg("--seed");
    }
    if let Some(interp) = interp {
        cmd.arg("-p").arg(interp);
    }
    Ok(cmd.arg(dunce::simplified(venv_dir)).output()?)
}

fn run_virtualenv_cmd(
    virtualenv: &Path,
    interp: Option<&Path>,
    venv_dir: &Path,
) -> Result<std::process::Output> {
    let mut cmd = Command::new(virtualenv);
    if let Some(interp) = interp {
        cmd.arg("-p").arg(interp);
    }
    Ok(cmd.arg(dunce::simplified(venv_dir)).output()?)
}

fn run_stdlib_venv(interp: Option<&Path>, venv_dir: &Path) -> Result<std::process::Output> {
    let python = match interp {
        Some(interp) => interp.to_path_buf(),
        None => Target::from_target_triple(None)?.get_python(),
    };
    Ok(Command::new(python)
        .args(["-m", "venv"])
        .arg(dunce::simplified(venv_dir))
        .output()?)
}

fn ensure_venv_output_succeeded(label: &str, output: &std::process::Output) -> Result<()> {
    if !output.status.success() {
        bail!(
            "Failed to run {label}: {}\n---stdout:\n{}---stderr:\n{}",
            output.status,
            str::from_utf8(&output.stdout)?,
            str::from_utf8(&output.stderr)?
        );
    }
    Ok(())
}

fn create_seeded_non_uv_or_stdlib(interp: Option<&Path>, venv_dir: &Path) -> Result<()> {
    if let Ok(virtualenv) = which::which("virtualenv")
        && let Ok(output) = run_virtualenv_cmd(&virtualenv, interp, venv_dir)
        && output.status.success()
    {
        return Ok(());
    }
    if venv_dir.is_dir() {
        fs::remove_dir_all(venv_dir)?;
    }
    let output = run_stdlib_venv(interp, venv_dir)?;
    ensure_venv_output_succeeded("python -m venv", &output)
}

pub fn create_named_virtualenv(
    venv_name: &str,
    interp: Option<PathBuf>,
    pip_mode: VenvPipMode,
) -> Result<PathBuf> {
    let venv_dir = repo_test_crates_dir()
        .normalize()?
        .into_path_buf()
        .join("venvs")
        .join(venv_name);

    if venv_dir.is_dir() {
        fs::remove_dir_all(&venv_dir)?;
    }

    let interp_ref = interp.as_deref();
    match pip_mode {
        VenvPipMode::BareUv => {
            if let Ok(uv) = which::which("uv") {
                let output = run_uv_venv(&uv, false, interp_ref, &venv_dir)?;
                ensure_venv_output_succeeded("uv venv", &output)?;
            } else {
                create_seeded_non_uv_or_stdlib(interp_ref, &venv_dir)?;
            }
        }
        VenvPipMode::Seeded => {
            if let Ok(uv) = which::which("uv") {
                let output = run_uv_venv(&uv, true, interp_ref, &venv_dir)?;
                ensure_venv_output_succeeded("uv venv --seed", &output)?;
            } else {
                create_seeded_non_uv_or_stdlib(interp_ref, &venv_dir)?;
            }
        }
        VenvPipMode::NonUvPip => {
            if let Err(stdlib_err) = create_seeded_non_uv_or_stdlib(interp_ref, &venv_dir) {
                if venv_dir.is_dir() {
                    fs::remove_dir_all(&venv_dir)?;
                }
                if let Ok(uv) = which::which("uv") {
                    let output = run_uv_venv(&uv, true, interp_ref, &venv_dir)?;
                    ensure_venv_output_succeeded("uv venv --seed", &output)?;
                    strip_uv_from_pyvenv_cfg(&venv_dir)?;
                } else {
                    return Err(stdlib_err);
                }
            }
            let pyvenv_cfg = venv_dir.join("pyvenv.cfg");
            if pyvenv_cfg.is_file() {
                let content = fs::read_to_string(&pyvenv_cfg)?;
                assert!(
                    !content.lines().any(|line| {
                        line.split_once('=')
                            .is_some_and(|(key, _)| key.trim() == "uv")
                    }),
                    "NonUvPip virtualenv at {} unexpectedly contains `uv =` in pyvenv.cfg",
                    venv_dir.display()
                );
            }
        }
    }

    Ok(venv_dir)
}

pub fn ensure_cffi_provider_python() -> Result<PathBuf> {
    use fs4::fs_err3::FileExt as _;

    let venvs_dir = repo_test_crates_dir()
        .normalize()?
        .into_path_buf()
        .join("venvs");
    fs::create_dir_all(&venvs_dir)?;
    let cffi_provider = "cffi-provider";
    let cffi_venv = venvs_dir.join(cffi_provider);

    let file = fs::File::create(venvs_dir.join("cffi-provider.lock"))?;
    file.lock_exclusive()?;

    let target_triple = Target::from_target_triple(None)?;
    let mut python = target_triple.get_venv_python(&cffi_venv);

    if python.exists() {
        let output = Command::new(&python)
            .args(["-c", "import cffi"])
            .output()
            .with_context(|| format!("cffi import check failed with {python:?}"))?;
        if !output.status.success() {
            fs::remove_dir_all(&cffi_venv)?;
        }
    }

    if !cffi_venv.is_dir() {
        create_named_virtualenv(
            cffi_provider,
            Some(default_test_python()),
            VenvPipMode::BareUv,
        )?;
        python = target_triple.get_venv_python(&cffi_venv);
        assert!(python.is_file(), "cffi venv not created correctly");
        install_pip_packages(&python, &["cffi"])?;
    }

    file.unlock()?;
    Ok(python)
}

pub fn install_pip_packages(python: &Path, packages: &[&str]) -> Result<()> {
    if packages.is_empty() {
        return Ok(());
    }

    let output = if let Ok(uv) = which::which("uv") {
        Command::new(uv)
            .args(["pip", "install", "--python"])
            .arg(python)
            .args(packages)
            .output()?
    } else {
        Command::new(python)
            .args(["-m", "pip", "install", "--disable-pip-version-check"])
            .args(packages)
            .output()?
    };
    if !output.status.success() {
        bail!(
            "Failed to install {:?}: {}\n---stdout:\n{}---stderr:\n{}",
            packages,
            output.status,
            str::from_utf8(&output.stdout)?,
            str::from_utf8(&output.stderr)?
        );
    }

    Ok(())
}

/// Creates conda environments
pub fn create_conda_env(name: &str, major: usize, minor: usize) -> Result<(PathBuf, PathBuf)> {
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct CondaCreateResult {
        prefix: PathBuf,
        success: bool,
    }

    // conda and micromamba share the same `create` CLI and --json output fields we need
    // (top-level `prefix` and `success`). micromamba is preferred because it is much faster;
    // on Windows `conda` is a batch file and needs to go through cmd.exe.
    let mut cmd = if let Ok(micromamba) = which::which("micromamba") {
        let mut cmd = Command::new(micromamba);
        if env::var_os("MAMBA_ROOT_PREFIX").is_none() {
            // micromamba errors without a root prefix; keep envs under test-crates
            cmd.arg("--root-prefix")
                .arg(repo_test_crates_dir().join("venvs").join("mamba-root"));
        }
        cmd
    } else if cfg!(windows) {
        let mut cmd = Command::new("cmd.exe");
        cmd.arg("/c").arg("conda");
        cmd
    } else {
        Command::new("conda")
    };
    let output = cmd
        .arg("create")
        .arg("-n")
        .arg(name)
        .arg(format!("python={major}.{minor}"))
        .arg("-q")
        .arg("-y")
        .arg("--json")
        .output()
        .expect("Conda not available.");
    if !output.status.success() {
        panic!(
            "Failed to create conda environment: {}\n---stdout:\n{}---stderr:\n{}",
            output.status,
            str::from_utf8(&output.stdout)?,
            str::from_utf8(&output.stderr)?
        );
    }
    let result: CondaCreateResult = serde_json::from_slice(&output.stdout)?;
    if !result.success {
        bail!("Failed to create conda environment {}.", name);
    }
    let target = Target::from_target_triple(None)?;
    let python = target.get_venv_python(&result.prefix);
    Ok((result.prefix, python))
}

pub fn prepare_test_env(
    case_id: &str,
    env_kind: TestEnvKind,
    pip_mode: VenvPipMode,
    prereq_packages: &[&str],
    python_interp: Option<PathBuf>,
) -> Result<PreparedEnv> {
    let (root, python) = match env_kind {
        TestEnvKind::Venv => create_virtualenv(case_id, python_interp, pip_mode)?,
        TestEnvKind::Conda { major, minor } => {
            create_conda_env(&format!("maturin-{case_id}"), major, minor)?
        }
    };
    install_pip_packages(&python, prereq_packages)?;
    Ok(PreparedEnv {
        env_dir: root,
        python,
    })
}

pub fn manifest_path_for_package(package: &Path) -> PathBuf {
    let pyproject_file = package.join("pyproject.toml");
    if pyproject_file.is_file()
        && let Ok(pyproject) = maturin::pyproject_toml::PyProjectToml::new(&pyproject_file)
        && let Some(manifest_path) = pyproject.manifest_path()
    {
        return package.join(manifest_path);
    }

    package.join("Cargo.toml")
}

fn fixture_root_for_package(package: &Path) -> Result<PathBuf> {
    let rel = package
        .strip_prefix("test-crates")
        .with_context(|| format!("package path {package:?} must be under test-crates/"))?;
    let fixture = rel
        .components()
        .next()
        .with_context(|| format!("package path {package:?} is missing a fixture name"))?;
    Ok(Path::new("test-crates").join(fixture.as_os_str()))
}

fn remove_if_exists(path: &Path) -> Result<()> {
    if path.is_dir() {
        fs::remove_dir_all(path)?;
    } else if path.is_file() {
        fs::remove_file(path)?;
    }
    Ok(())
}

pub fn prepare_case_package(
    case_id: &str,
    package: &str,
    package_copy: Option<TestPackageCopy<'_>>,
) -> Result<PathBuf> {
    if let Some(package_copy) = package_copy {
        // Rebuild the isolated workspace from the checked-in fixture on every run so tests do not
        // inherit generated files from previous cases.
        let isolated_root = repo_test_crates_dir().join("case-packages").join(case_id);
        remove_if_exists(&isolated_root)?;

        let fixture_root = fixture_root_for_package(Path::new(package))?;
        let copy_roots = std::iter::once(fixture_root)
            .chain(package_copy.extra_copy_paths.iter().map(PathBuf::from));

        for copy_root in copy_roots {
            let src = repo_root().join(&copy_root);
            let dst = isolated_root.join(&copy_root);
            other::copy_dir_recursive(&src, &dst)?;
        }

        for prune_path in package_copy.prune_copy_paths {
            remove_if_exists(&isolated_root.join(prune_path))?;
        }

        return Ok(isolated_root.join(package));
    }

    Ok(repo_root().join(package))
}

/// Path to the python interpreter for testing
pub fn test_python_path() -> Option<String> {
    env::var("MATURIN_TEST_PYTHON").ok()
}
