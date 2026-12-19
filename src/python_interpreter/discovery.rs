//! Python interpreter discovery.
//!
//! This module handles finding Python interpreters on the host machine,
//! including platform-specific discovery for Windows (py launcher, conda)
//! and Unix (pythonX.Y binaries, pyenv fallback).

use super::abiflags::fun_with_abiflags;
use super::{
    FREE_THREADED_MINIMUM_PYTHON_MINOR, InterpreterKind, InterpreterProbe, MAXIMUM_PYPY_MINOR,
    MAXIMUM_PYTHON_MINOR, MINIMUM_PYPY_MINOR, MINIMUM_PYTHON_MINOR, PythonInterpreter,
    TargetPythonAbi,
};
use crate::target::Arch;
use crate::{BridgeModel, Target};
use anyhow::{Context, Result, bail, format_err};
use once_cell::sync::Lazy;
use pep440_rs::{Version, VersionSpecifiers};
use regex::Regex;
use serde::Deserialize;
use std::collections::HashSet;
use std::env;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str;
use tracing::{debug, instrument};

/// This snippet will give us information about the python interpreter's
/// version and abi as json through stdout
const GET_INTERPRETER_METADATA: &str = include_str!("get_interpreter_metadata.py");

fn default_releaselevel() -> String {
    "final".to_string()
}

/// The output format of [GET_INTERPRETER_METADATA]
#[derive(Deserialize)]
pub(super) struct InterpreterMetadataMessage {
    pub implementation_name: String,
    pub executable: Option<String>,
    pub major: usize,
    pub minor: usize,
    #[serde(default = "default_releaselevel")]
    pub releaselevel: String,
    pub abiflags: Option<String>,
    pub interpreter: String,
    pub ext_suffix: Option<String>,
    // comes from `sysconfig.get_platform()`
    pub platform: String,
    // comes from `platform.system()`
    pub system: String,
    pub soabi: Option<String>,
    pub soabi_platform: Option<String>,
    // comes from sysconfig var `LIBDIR`
    #[serde(default)]
    pub libdir: Option<String>,
    pub gil_disabled: bool,
    pub debug: bool,
    #[serde(default)]
    pub pointer_width: Option<usize>,
}

/// Manages interpreter discovery on Windows.
///
/// Replaces the old `maybe_add_interp!` macro with explicit state,
/// deduplicating by `(major, minor, gil_disabled)` and tracking
/// seen executable paths to avoid duplicate warnings (#2751).
struct WindowsInterpreterFinder<'a> {
    target: &'a Target,
    bridge: &'a BridgeModel,
    min_python_minor: usize,
    requires_python: Option<&'a VersionSpecifiers>,
    versions_found: HashSet<(usize, usize, bool)>,
    seen_executables: HashSet<PathBuf>,
    interpreters: Vec<PythonInterpreter>,
}

impl<'a> WindowsInterpreterFinder<'a> {
    fn new(
        target: &'a Target,
        bridge: &'a BridgeModel,
        requires_python: Option<&'a VersionSpecifiers>,
    ) -> Self {
        Self {
            target,
            bridge,
            min_python_minor: bridge.minimal_python_minor_version(),
            requires_python,
            versions_found: HashSet::new(),
            seen_executables: HashSet::new(),
            interpreters: Vec::new(),
        }
    }

    /// Try to add an interpreter from the given executable path.
    ///
    /// Checks version constraints, deduplicates by version, and tracks
    /// seen executables to avoid processing the same interpreter twice.
    fn try_add(&mut self, executable: &Path) -> Result<()> {
        let interp = check_executable(executable, self.target, self.bridge)?;
        if let Some(interp) = interp {
            let key = (interp.major, interp.minor, interp.gil_disabled);
            if interp.major == 3
                && interp.minor >= self.min_python_minor
                && !self.versions_found.contains(&key)
                && self.requires_python.is_none_or(|req| {
                    req.contains(&Version::new([interp.major as u64, interp.minor as u64]))
                })
            {
                // Track the canonical path of accepted interpreters
                if let Some(Ok(canonical)) = interp.executable().map(Path::canonicalize) {
                    self.seen_executables.insert(canonical);
                }
                self.versions_found.insert(key);
                self.interpreters.push(interp);
            }
        }
        Ok(())
    }

    /// Check if an executable has already been seen (accepted or rejected).
    /// Returns `true` if already processed; marks it as seen if not.
    fn mark_seen(&mut self, executable: &Path) -> bool {
        if let Ok(canonical) = executable.canonicalize() {
            !self.seen_executables.insert(canonical)
        } else {
            !self.seen_executables.insert(executable.to_path_buf())
        }
    }

    fn into_interpreters(self) -> Vec<PythonInterpreter> {
        self.interpreters
    }
}

/// On windows regular Python installs are supported along with environments
/// being managed by `conda`.
///
/// We can't use the linux trick with trying different binary names since on
/// windows the binary is always called "python.exe".  However, whether dealing
/// with regular Python installs or `conda` environments there are tools we can
/// use to query the information regarding installed interpreters.
///
/// Regular Python installs downloaded from Python.org will include the python
/// launcher by default.  We can use the launcher to find the information we need
/// for each installed interpreter using `py -0` which produces something like
/// the following output (the path can by determined using `sys.executable`):
///
/// ```bash
/// Installed Pythons found by py Launcher for Windows
/// -3.7-64 *
/// -3.6-32
/// ```
///
/// When using `conda` we can use the `conda info -e` command to retrieve information
/// regarding the installed interpreters being managed by `conda`.  This is an example
/// of the output expected:
///
/// ```bash
/// # conda environments:
/// #
/// base                     C:\Users\<user-name>\Anaconda3
/// foo1                  *  C:\Users\<user-name>\Anaconda3\envs\foo1
/// foo2                  *  C:\Users\<user-name>\Anaconda3\envs\foo2
/// ```
///
/// Parse a single line of `py --list-paths` output and return the executable path.
fn parse_py_list_paths_line(line: &str) -> Option<&str> {
    static RE: Lazy<Regex> =
        Lazy::new(|| Regex::new(r"^\s+-(?:V:)?\S+\s+(?:\*\s+)?(.+?)\s*$").unwrap());
    let path = RE.captures(line)?.get(1)?.as_str().trim();
    (!path.is_empty() && path != "*").then_some(path)
}

/// The information required can either by obtained by parsing this output directly or
/// by invoking the interpreters to obtain the information.
///
/// As well as the version numbers, etc. of the interpreters we also have to find the
/// pointer width to make sure that the pointer width (32-bit or 64-bit) matches across
/// platforms.
fn find_all_windows(
    target: &Target,
    bridge: &BridgeModel,
    requires_python: Option<&VersionSpecifiers>,
) -> Result<Vec<PythonInterpreter>> {
    let mut finder = WindowsInterpreterFinder::new(target, bridge, requires_python);

    // If Python is installed from Python.org it should include the "python launcher"
    // which is used to find the installed interpreters
    let execution = Command::new("cmd")
        .arg("/c")
        .arg("py")
        .arg("--list-paths")
        .output();
    if let Ok(output) = execution {
        // x86_64: ' -3.10-64 * C:\Users\xxx\AppData\Local\Programs\Python\Python310\python.exe'
        // x86_64: ' -3.11 * C:\Users\xxx\AppData\Local\Programs\Python\Python310\python.exe'
        // arm64:  ' -V:3.11-arm64 * C:\Users\xxx\AppData\Local\Programs\Python\Python311-arm64\python.exe'
        // ft:     ' -V:3.14t-64 * C:\Users\xxx\AppData\Local\Programs\Python\Python314\python3.14t.exe'
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            if let Some(executable) = parse_py_list_paths_line(line) {
                let executable_path = Path::new(executable);
                // Skip non-existing paths
                if !executable_path.exists() {
                    continue;
                }
                if finder.mark_seen(executable_path) {
                    continue;
                }
                // Let `try_add` deduplicate by `(major, minor, gil_disabled)` so
                // free-threaded `3.14t` is not skipped when `3.14` was already found.
                finder.try_add(executable_path)?;
            }
        }
    }

    // Conda environments are also supported on windows
    let conda_info = Command::new("conda").arg("info").arg("-e").output();
    if let Ok(output) = conda_info {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let paths = parse_conda_env_paths(&stdout);

        for path in paths {
            let executable_win = Path::new(&path).join("python.exe");
            let executable = if executable_win.exists() {
                executable_win
            } else {
                Path::new(&path).join("python")
            };
            if !finder.mark_seen(&executable) {
                finder.try_add(executable.as_path())?;
            }
        }
    }

    // Fallback to pythonX.Y for Microsoft Store versions
    for minor in finder.min_python_minor..=bridge.maximum_python_minor_version() {
        let key = (3, minor, false);
        if !finder.versions_found.contains(&key) {
            let executable = format!("python3.{minor}.exe");
            let executable_path = Path::new(&executable);
            if !finder.mark_seen(executable_path) {
                finder.try_add(executable_path)?;
            }
        }
    }

    // Fallback to python3.{minor}t.exe for free-threaded Microsoft Store / PATH
    // installs (3.14+). The py launcher path above can also surface these once
    // installed; this matches the Unix `python3.{minor}t` discovery.
    if bridge.supports_free_threaded() {
        let min_free_threaded = finder
            .min_python_minor
            .max(FREE_THREADED_MINIMUM_PYTHON_MINOR);
        for minor in min_free_threaded..=bridge.maximum_python_minor_version() {
            let key = (3, minor, true);
            if !finder.versions_found.contains(&key) {
                let executable = format!("python3.{minor}t.exe");
                let executable_path = Path::new(&executable);
                if !finder.mark_seen(executable_path) {
                    finder.try_add(executable_path)?;
                }
            }
        }
    }

    let interpreters = finder.into_interpreters();
    if interpreters.is_empty() {
        bail!(
            "Could not find any interpreters, are you sure you have python installed on your PATH?"
        );
    };
    Ok(interpreters)
}

/// Checks whether the given command is a python interpreter and returns a
/// [`PythonInterpreter`] if that is the case.
///
/// The `bridge` parameter is threaded through to [`fun_with_abiflags`] which
/// skips the platform-system mismatch check for cffi bindings (cffi doesn't
/// require the interpreter's platform to match the build target).
#[instrument(skip_all, fields(executable = %executable.as_ref().display()))]
pub(super) fn check_executable(
    executable: impl AsRef<Path>,
    target: &Target,
    bridge: &BridgeModel,
) -> Result<Option<PythonInterpreter>> {
    let output = python_command(executable.as_ref())
        .env("PYTHONNOUSERSITE", "1")
        .args(["-c", GET_INTERPRETER_METADATA])
        .output();

    let err_msg = format!(
        "Trying to get metadata from the python interpreter '{}' failed",
        executable.as_ref().display()
    );
    let output = match output {
        Ok(output) => {
            if output.status.success() {
                output
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if stderr.starts_with(&format!(
                    "pyenv: {}: command not found",
                    executable.as_ref().display()
                )) {
                    // pyenv shim reports "command not found" when the actual interpreter
                    // doesn't exist (e.g. pyenv install version was never installed)
                    eprintln!(
                        "⚠️  Warning: skipped unavailable python interpreter '{}' from pyenv",
                        executable.as_ref().display()
                    );
                    return Ok(None);
                } else if stderr.is_empty() {
                    // Empty stderr typically indicates a stub/placeholder executable that
                    // fails silently without producing any output. This happens on WSL2
                    // when PATH includes Windows Store Python stubs at:
                    //   /mnt/c/Users/<user>/AppData/Local/Microsoft/WindowsApps/python.exe
                    // These stubs exist but don't function as real Python interpreters -
                    // they just exit with an error code and no output.
                    // Skip them gracefully instead of failing the build.
                    eprintln!(
                        "⚠️  Warning: skipped python interpreter '{}' with empty output",
                        executable.as_ref().display()
                    );
                    return Ok(None);
                } else {
                    eprintln!("{stderr}");
                    bail!(err_msg);
                }
            }
        }
        Err(err) => {
            if err.kind() == io::ErrorKind::NotFound {
                if cfg!(windows) {
                    if let Some(python) = executable.as_ref().to_str() {
                        let ver = python.strip_prefix("python").unwrap_or(python);
                        let ver = ver
                            .strip_suffix(".exe")
                            .or_else(|| ver.strip_suffix(".EXE"))
                            .unwrap_or(ver);
                        // Try py -x.y on Windows
                        let mut metadata_py = tempfile::NamedTempFile::new()?;
                        write!(metadata_py, "{GET_INTERPRETER_METADATA}")?;
                        let mut cmd = Command::new("cmd");
                        let suffix = match target.target_arch() {
                            Arch::X86 => "-32",
                            Arch::X86_64 => "-64",
                            Arch::Aarch64 => "-arm64",
                            _ => "",
                        };
                        cmd.arg("/c")
                            .arg("py")
                            .arg(format!("-{ver}{suffix}"))
                            .arg(metadata_py.path())
                            .env("PYTHONNOUSERSITE", "1");
                        let output = cmd.output();
                        match output {
                            Ok(output) if output.status.success() => output,
                            _ => return Ok(None),
                        }
                    } else {
                        return Ok(None);
                    }
                } else {
                    return Ok(None);
                }
            } else {
                return Err(err).context(err_msg);
            }
        }
    };
    let message: InterpreterMetadataMessage = serde_json::from_slice(&output.stdout)
        .context(err_msg)
        .context(String::from_utf8_lossy(&output.stdout).trim().to_string())?;

    from_metadata_message(executable, target, bridge, message)
}

/// Creates a `Command` that runs a Python interpreter given by path or by name.
///
/// On Windows, `Command` appends `.exe` only when the program name has no
/// extension, so a versioned name such as `pypy3.11` or `python3.14t` (whose
/// "extension" is `.11` or `.14t`) is never found on `PATH`. Look up
/// `<name>.exe` on `PATH` for such names instead.
pub(crate) fn python_command(executable: impl AsRef<Path>) -> Command {
    let executable = executable.as_ref();
    if cfg!(windows)
        && let Some(resolved) =
            resolve_windows_command_path(executable, &env::var_os("PATH").unwrap_or_default())
    {
        return Command::new(resolved);
    }
    Command::new(executable)
}

fn resolve_windows_command_path(executable: &Path, path_env: &std::ffi::OsStr) -> Option<PathBuf> {
    if executable.parent() != Some(Path::new("")) {
        return None;
    }
    let ext = executable.extension()?;
    if ext.eq_ignore_ascii_case("exe") {
        return None;
    }
    let mut name = executable.as_os_str().to_owned();
    name.push(".exe");
    env::split_paths(path_env)
        .map(|dir| dir.join(&name))
        .find(|path| path.is_file())
}

/// Look up Python interpreters for a given target from maturin's bundled sysconfig data.
///
/// This does **not** discover interpreters on disk — it returns non-runnable
/// `PythonInterpreter` values constructed from bundled sysconfig metadata.
pub(super) fn lookup_target(
    target: &Target,
    requires_python: Option<&VersionSpecifiers>,
    bridge: Option<&BridgeModel>,
) -> Vec<PythonInterpreter> {
    let min_python_minor = bridge
        .map(|bridge| bridge.minimal_python_minor_version())
        .unwrap_or(MINIMUM_PYTHON_MINOR);
    let max_python_minor = bridge
        .map(|bridge| bridge.maximum_python_minor_version())
        .unwrap_or(MAXIMUM_PYTHON_MINOR);
    let min_pypy_minor = bridge
        .map(|bridge| bridge.minimal_pypy_minor_version())
        .unwrap_or(MINIMUM_PYPY_MINOR);
    let max_pypy_minor = bridge
        .map(|bridge| bridge.maximum_pypy_minor_version())
        .unwrap_or(MAXIMUM_PYPY_MINOR);
    let supports_free_threaded = bridge
        .map(|bridge| bridge.supports_free_threaded())
        .unwrap_or(false);
    TargetPythonAbi::lookup_target(target)
        .into_iter()
        .filter_map(|config| match requires_python {
            Some(requires_python) => {
                if requires_python
                    .contains(&Version::new([config.major as u64, config.minor as u64]))
                {
                    Some(PythonInterpreter::from_config(config))
                } else {
                    None
                }
            }
            None => Some(PythonInterpreter::from_config(config)),
        })
        .filter_map(|config| match config.interpreter_kind {
            InterpreterKind::CPython => {
                if (min_python_minor..=max_python_minor).contains(&config.minor) {
                    Some(config)
                } else {
                    None
                }
            }
            InterpreterKind::PyPy => {
                if (min_pypy_minor..=max_pypy_minor).contains(&config.minor) {
                    Some(config)
                } else {
                    None
                }
            }
            InterpreterKind::GraalPy => Some(config),
        })
        .filter_map(|config| {
            if config.gil_disabled && !supports_free_threaded {
                None
            } else {
                Some(config)
            }
        })
        .collect()
}

/// CPython executable names to probe for `--find-interpreter`.
///
/// Besides the regular `python3.{minor}` names, this also returns free-threaded
/// `python3.{minor}t` names for the officially-supported free-threaded versions
/// (3.14+, PEP 779) when the bindings support free-threading (PyO3 >= 0.23). The
/// experimental 3.13t is intentionally not auto-discovered; build it explicitly
/// with `-i python3.13t` if needed.
fn cpython_candidate_names(
    bridge: &BridgeModel,
    requires_python: Option<&VersionSpecifiers>,
) -> Vec<String> {
    let allowed = |minor: usize| {
        requires_python
            .map(|requires_python| requires_python.contains(&Version::new([3, minor as u64])))
            .unwrap_or(true)
    };
    let mut names: Vec<String> = (bridge.minimal_python_minor_version()
        ..=bridge.maximum_python_minor_version())
        .filter(|minor| allowed(*minor))
        .map(|minor| format!("python3.{minor}"))
        .collect();
    if bridge.supports_free_threaded() {
        names.extend(
            (FREE_THREADED_MINIMUM_PYTHON_MINOR.max(bridge.minimal_python_minor_version())
                ..=bridge.maximum_python_minor_version())
                .filter(|minor| allowed(*minor))
                .map(|minor| format!("python3.{minor}t")),
        );
    }
    names
}

/// Tries to find all installed python versions using the heuristic for the
/// given platform.
///
/// We have two filters: The optional requires-python from the pyproject.toml and minimum python
/// minor either from the bindings (i.e. Cargo.toml `abi3-py{major}{minor}`) or the global
/// default minimum minor version
pub(super) fn find_all(
    target: &Target,
    bridge: &BridgeModel,
    requires_python: Option<&VersionSpecifiers>,
) -> Result<Vec<PythonInterpreter>> {
    // Dispatch on the *host* OS (where interpreters are discovered and executed),
    // not the cross-compilation target OS.
    if cfg!(windows) {
        // TOFIX: add PyPy support to Windows
        return find_all_windows(target, bridge, requires_python);
    };

    let mut executables: Vec<String> = cpython_candidate_names(bridge, requires_python);

    // Also try to find PyPy for cffi and pyo3 bindings
    if *bridge == BridgeModel::Cffi || bridge.is_pyo3() {
        executables.extend(
            (bridge.minimal_pypy_minor_version()..=bridge.maximum_pypy_minor_version())
                .filter(|minor| {
                    requires_python
                        .map(|requires_python| {
                            requires_python.contains(&Version::new([3, *minor as u64]))
                        })
                        .unwrap_or(true)
                })
                .map(|minor| format!("pypy3.{minor}")),
        );
    }

    // Deduplicate by (kind, major, minor, gil_disabled) to avoid
    // picking up the same interpreter via multiple names.
    let mut seen = HashSet::new();
    let mut available_versions = Vec::new();
    for executable in executables {
        if let Some(version) = check_executable(executable, target, bridge)? {
            let key = (
                version.interpreter_kind,
                version.major,
                version.minor,
                version.gil_disabled,
            );
            if seen.insert(key) {
                available_versions.push(version);
            }
        }
    }

    // Fallback: try `python3` and `python` for environments like pyenv
    // where only the generic name is available (fixes #2312)
    if available_versions.is_empty() {
        for name in &["python3", "python"] {
            if let Some(version) = check_executable(name, target, bridge)?.filter(|v| {
                v.major == 3
                    && v.minor >= bridge.minimal_python_minor_version()
                    && requires_python.is_none_or(|req| {
                        req.contains(&Version::new([v.major as u64, v.minor as u64]))
                    })
            }) {
                available_versions.push(version);
                break;
            }
        }
    }

    Ok(available_versions)
}

/// Checks that given list of executables are all valid python interpreters,
/// determines the abiflags and versions of those interpreters and
/// returns them as [PythonInterpreter]
pub(super) fn check_executables(
    executables: &[PathBuf],
    target: &Target,
    bridge: &BridgeModel,
) -> Result<Vec<PythonInterpreter>> {
    let mut available_versions = Vec::new();
    let mut missing = Vec::new();
    for executable in executables {
        if let Some(version) = check_executable(executable, target, bridge).context(format!(
            "{} is not a valid python interpreter",
            executable.display()
        ))? {
            available_versions.push(version);
        } else {
            missing.push(executable);
        }
    }

    if !missing.is_empty() {
        let missing_str = missing
            .iter()
            .map(|p| format!("`{}`", p.display()))
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "The following Python interpreters could not be found: {}",
            missing_str
        );
    }

    Ok(available_versions)
}

/// Configure a `PythonInterpreter` from the metadata message.
///
/// Returns `None` if the interpreter is not suitable to use (e.g. too old or wrong architecture)
fn from_metadata_message(
    executable: impl AsRef<Path>,
    target: &Target,
    bridge: &BridgeModel,
    message: InterpreterMetadataMessage,
) -> Result<Option<PythonInterpreter>> {
    if (message.major == 2 && message.minor != 7) || (message.major == 3 && message.minor < 5) {
        debug!(
            "Skipping outdated python interpreter '{}' ({}.{})",
            executable.as_ref().display(),
            message.major,
            message.minor
        );
        return Ok(None);
    }

    let interpreter = match message.interpreter.as_str() {
        "cpython" => InterpreterKind::CPython,
        "pypy" => InterpreterKind::PyPy,
        "graalvm" | "graalpy" => InterpreterKind::GraalPy,
        other => {
            bail!("Unsupported interpreter {}", other);
        }
    };

    let abiflags = fun_with_abiflags(&message, target, bridge).context(format_err!(
        "Failed to get information from the python interpreter at {}",
        executable.as_ref().display()
    ))?;

    let executable = message
        .executable
        .map(PathBuf::from)
        .unwrap_or_else(|| executable.as_ref().to_path_buf());

    if target.is_windows() && message.system == "windows" {
        'windows_arch_check: {
            let platform_trimmed = message.platform.as_str().trim();
            let python_arch = match platform_trimmed {
                "win32" => Arch::X86,
                "win-amd64" => Arch::X86_64,
                "win-arm64" => Arch::Aarch64,
                p if p.starts_with("mingw_x86_64") => Arch::X86_64,
                p if p.starts_with("mingw_i686") => Arch::X86,
                p if p.starts_with("mingw_aarch64") => Arch::Aarch64,
                _ => {
                    eprintln!(
                        "⚠️  Warning: '{}' reports unknown platform. This may fail to build.",
                        executable.display()
                    );
                    break 'windows_arch_check;
                }
            };

            if python_arch != target.target_arch() {
                eprintln!(
                    "👽 '{}' reports a platform '{platform}' (architecture '{python_arch}'), while the Rust target is '{target_arch}'. Skipping.",
                    executable.display(),
                    platform = message.platform,
                    python_arch = python_arch,
                    target_arch = target.target_arch(),
                );
                return Ok(None);
            }
        }
    }

    let platform = if message.platform.starts_with("macosx") {
        None
    } else {
        Some(message.platform.to_lowercase().replace(['-', '.'], "_"))
    };

    // The pointer width reported by the interpreter describes the machine it runs
    // on, so it is only meaningful for native builds. There, a mismatch (e.g. a
    // 32-bit Python with a 64-bit Rust target) can never produce a loadable
    // extension, so skip the interpreter like the Windows arch check above.
    // It is not stored: `TargetPythonAbi` users derive it from `Target`.
    if !target.cross_compiling()
        && let Some(width) = message.pointer_width
        && width != target.pointer_width()
    {
        crate::ui::status!(
            "👽 '{}' is a {width}-bit interpreter, while the Rust target '{triple}' is {target_width}-bit. Skipping.",
            executable.display(),
            triple = target.target_triple(),
            target_width = target.pointer_width(),
        );
        return Ok(None);
    }

    debug!(
        "Found {} interpreter at {}",
        interpreter,
        executable.display()
    );
    let host_ext_suffix = message
        .ext_suffix
        .context("syconfig didn't define an `EXT_SUFFIX` ಠ_ಠ")?;
    let (ext_suffix, soabi) = if target.cross_compiling() {
        if let Some(target_ext_suffix) = TargetPythonAbi::synthesize_target_ext_suffix(
            target,
            interpreter,
            (message.major, message.minor),
            &abiflags,
            &host_ext_suffix,
        ) {
            let soabi = TargetPythonAbi::soabi_from_ext_suffix(&target_ext_suffix);
            (target_ext_suffix, soabi)
        } else {
            (host_ext_suffix, message.soabi)
        }
    } else {
        (host_ext_suffix, message.soabi)
    };
    // Everything below is a target fact. Host-only facts (`executable`,
    // `platform`) go into the probe; facts that are only sometimes valid for the
    // target are filtered here, so later consumers can use them as-is.
    Ok(Some(PythonInterpreter {
        abi: TargetPythonAbi {
            major: message.major,
            minor: message.minor,
            interpreter_kind: interpreter,
            abiflags,
            ext_suffix,
            gil_disabled: message.gil_disabled,
        },
        implementation_name: message.implementation_name,
        soabi,
        // A host interpreter's `SOABI_PLATFORM` names the host, not the target.
        soabi_platform: message.soabi_platform.filter(|_| !target.cross_compiling()),
        lib_dir: target_lib_dir(target, message.libdir),
        probe: Some(InterpreterProbe {
            executable,
            platform,
            is_prerelease: message.releaselevel != "final",
        }),
    }))
}

/// Parse environment paths from `conda info -e` output, skipping comments,
/// empty lines, and the `base` environment while supporting both named envs
/// and unnamed prefix envs (lines starting with whitespace) as well as spaces
/// in paths.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_conda_env_paths(stdout: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let rest = if line.starts_with(char::is_whitespace) {
            // Unnamed / prefix conda env (e.g. `conda create -p C:\proj\.conda`):
            // `                         C:\Users\alice\proj\.conda`
            // `                      *  C:\Users\alice\proj\.conda`
            trimmed
        } else {
            let Some((name, after_name)) = line.split_once(char::is_whitespace) else {
                continue;
            };
            if name == "base" {
                continue;
            }
            after_name.trim()
        };
        let path = rest
            .strip_prefix('*')
            .and_then(|after_star| after_star.strip_prefix(char::is_whitespace))
            .map(str::trim_start)
            .unwrap_or(rest);
        if !path.is_empty() {
            paths.push(path.to_string());
        }
    }
    paths
}

/// Returns the probed interpreter's `LIBDIR` if PyO3 should search it for
/// libpython when building for `target`.
///
/// PyO3 always links libpython on iOS, Android, AIX, and Cygwin. On iOS,
/// cibuildwheel uses a runnable cross-venv whose `LIBDIR` points at the target
/// `Python.xcframework` even when cross compiling. On Android, AIX, and Cygwin,
/// an abi3 cross-compile may fall back to a runnable host interpreter whose
/// `LIBDIR` belongs to the host OS, so only keep it for native builds. Other
/// targets don't link libpython, so the `LIBDIR` is never needed.
/// Returns whether `target` links libpython from a probed `LIBDIR` (iOS, or
/// native Android / AIX / Cygwin builds).
pub(super) fn target_needs_lib_dir(target: &Target) -> bool {
    target.is_ios()
        || (!target.cross_compiling()
            && (target.is_android() || target.is_aix() || target.is_cygwin()))
}

fn target_lib_dir(target: &Target, lib_dir: Option<String>) -> Option<String> {
    lib_dir.filter(|_| target_needs_lib_dir(target))
}

pub(crate) fn detect_arch_from_python(
    python: &Path,
    target: &Target,
) -> Option<crate::target::TargetTriple> {
    match python_command(python)
        .arg("-c")
        .arg("import sysconfig; print(sysconfig.get_platform(), end='')")
        .output()
    {
        Ok(output) if output.status.success() => {
            let platform = String::from_utf8_lossy(&output.stdout);
            return detect_arch_from_platform(&platform, target);
        }
        _ => crate::ui::warning!("⚠️  Warning: Failed to determine python platform"),
    }
    None
}

fn detect_arch_from_platform(
    platform: &str,
    target: &Target,
) -> Option<crate::target::TargetTriple> {
    use crate::target::{Arch, TargetTriple};

    if platform.contains("macos") {
        if platform.contains("x86_64") && target.target_arch() != Arch::X86_64 {
            return Some(TargetTriple::Regular("x86_64-apple-darwin".to_string()));
        } else if platform.contains("arm64") && target.target_arch() != Arch::Aarch64 {
            return Some(TargetTriple::Regular("aarch64-apple-darwin".to_string()));
        }
    } else if platform.contains("win") {
        // Detect Windows arch mismatches (32-bit win32, x86_64 win-amd64, ARM64 win-arm64)
        if platform.trim() == "win32" && target.target_arch() != Arch::X86 {
            return Some(TargetTriple::Regular("i686-pc-windows-msvc".to_string()));
        } else if platform.contains("amd64") && target.target_arch() != Arch::X86_64 {
            return Some(TargetTriple::Regular("x86_64-pc-windows-msvc".to_string()));
        } else if platform.contains("arm64") && target.target_arch() != Arch::Aarch64 {
            return Some(TargetTriple::Regular("aarch64-pc-windows-msvc".to_string()));
        }
    }
    None
}

pub(crate) fn detect_target_from_cross_python(
    python: &Path,
) -> Option<crate::target::TargetTriple> {
    use crate::target::TargetTriple;

    match python_command(python)
        .arg("-c")
        .arg("import sys, sysconfig; print(sysconfig.get_platform(), end='') if getattr(sys, 'cross_compiling', False) else ''")
        .output()
    {
        Ok(output) if output.status.success() => {
            let platform = String::from_utf8_lossy(&output.stdout);
            if platform.ends_with("-arm64-iphoneos") {
                return Some(TargetTriple::Regular("aarch64-apple-ios".to_string()));
            } else if platform.ends_with("-arm64-iphonesimulator") {
                return Some(TargetTriple::Regular("aarch64-apple-ios-sim".to_string()));
            } else if platform.ends_with("-x86_64-iphonesimulator") {
                return Some(TargetTriple::Regular("x86_64-apple-ios".to_string()));
            }
        }
        _ => crate::ui::warning!("⚠️  Warning: Failed to determine python platform"),
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{PyO3, PyO3Crate, PyO3Metadata, PyO3VersionMetadata};
    use expect_test::expect;
    use insta::assert_snapshot;
    use std::str::FromStr;

    #[rstest::rstest]
    #[case::pyo3_029(8, 15, 11, 11, &[
        "CPython 3.8", "CPython 3.9", "CPython 3.10", "CPython 3.11",
        "CPython 3.12", "CPython 3.13", "CPython 3.14", "CPython 3.15",
        "CPython 3.14t", "CPython 3.15t", "PyPy 3.11", "PyPy 3.11",
    ])]
    #[case::limited_cpython(13, 14, 11, 12, &[
        "CPython 3.13", "CPython 3.14", "CPython 3.14t", "PyPy 3.11", "PyPy 3.11", "PyPy 3.12",
        "PyPy 3.12",
    ])]
    fn test_lookup_target_respects_binding_version_ranges(
        #[case] cpython_min: usize,
        #[case] cpython_max: usize,
        #[case] pypy_min: usize,
        #[case] pypy_max: usize,
        #[case] expected: &[&str],
    ) {
        let target = Target::from_resolved_target_triple("aarch64-unknown-linux-gnu").unwrap();
        let bridge = BridgeModel::PyO3(PyO3 {
            crate_name: PyO3Crate::PyO3,
            version: semver::Version::new(0, 29, 0),
            stable_abi: None,
            metadata: Some(PyO3Metadata {
                cpython: PyO3VersionMetadata {
                    min_minor: cpython_min,
                    max_minor: cpython_max,
                },
                pypy: PyO3VersionMetadata {
                    min_minor: pypy_min,
                    max_minor: pypy_max,
                },
            }),
        });
        let interpreters = lookup_target(&target, None, Some(&bridge))
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        assert_eq!(interpreters, expected);
    }

    #[test]
    fn test_lookup_target() {
        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let pythons = lookup_target(&target, None, None)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let expected = expect![[r#"
            [
                "CPython 3.7m",
                "CPython 3.8",
                "CPython 3.9",
                "CPython 3.10",
                "CPython 3.11",
                "CPython 3.12",
                "CPython 3.13",
                "CPython 3.14",
                "CPython 3.15",
                "PyPy 3.8",
                "PyPy 3.9",
                "PyPy 3.10",
                "PyPy 3.11",
                "PyPy 3.11",
                "PyPy 3.12",
                "PyPy 3.12",
            ]
        "#]];
        expected.assert_debug_eq(&pythons);

        // pyo3 should find CPython 3.14t and newer (dropped support for 3.13t)
        let pythons = lookup_target(
            &target,
            None,
            Some(&BridgeModel::PyO3(PyO3 {
                crate_name: PyO3Crate::PyO3,
                version: semver::Version::new(0, 23, 0),
                stable_abi: None,
                metadata: None,
            })),
        )
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
        let expected = expect![[r#"
            [
                "CPython 3.7m",
                "CPython 3.8",
                "CPython 3.9",
                "CPython 3.10",
                "CPython 3.11",
                "CPython 3.12",
                "CPython 3.13",
                "CPython 3.14",
                "CPython 3.15",
                "CPython 3.14t",
                "CPython 3.15t",
                "PyPy 3.9",
                "PyPy 3.10",
                "PyPy 3.11",
                "PyPy 3.11",
                "PyPy 3.12",
                "PyPy 3.12",
            ]
        "#]];
        expected.assert_debug_eq(&pythons);

        let pythons = lookup_target(
            &target,
            Some(&VersionSpecifiers::from_str(">=3.8").unwrap()),
            None,
        )
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
        let expected = expect![[r#"
            [
                "CPython 3.8",
                "CPython 3.9",
                "CPython 3.10",
                "CPython 3.11",
                "CPython 3.12",
                "CPython 3.13",
                "CPython 3.14",
                "CPython 3.15",
                "PyPy 3.8",
                "PyPy 3.9",
                "PyPy 3.10",
                "PyPy 3.11",
                "PyPy 3.11",
                "PyPy 3.12",
                "PyPy 3.12",
            ]
        "#]];
        expected.assert_debug_eq(&pythons);

        let pythons = lookup_target(
            &target,
            Some(&VersionSpecifiers::from_str(">=3.10").unwrap()),
            None,
        )
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
        let expected = expect![[r#"
            [
                "CPython 3.10",
                "CPython 3.11",
                "CPython 3.12",
                "CPython 3.13",
                "CPython 3.14",
                "CPython 3.15",
                "PyPy 3.10",
                "PyPy 3.11",
                "PyPy 3.11",
                "PyPy 3.12",
                "PyPy 3.12",
            ]
        "#]];
        expected.assert_debug_eq(&pythons);

        let pythons = lookup_target(
            &target,
            Some(&VersionSpecifiers::from_str(">=3.8").unwrap()),
            Some(&BridgeModel::PyO3(PyO3 {
                crate_name: PyO3Crate::PyO3,
                version: semver::Version::new(0, 23, 0),
                stable_abi: None,
                metadata: None,
            })),
        )
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
        // should exclude PyPy < 3.9
        let expected = expect![[r#"
            [
                "CPython 3.8",
                "CPython 3.9",
                "CPython 3.10",
                "CPython 3.11",
                "CPython 3.12",
                "CPython 3.13",
                "CPython 3.14",
                "CPython 3.15",
                "CPython 3.14t",
                "CPython 3.15t",
                "PyPy 3.9",
                "PyPy 3.10",
                "PyPy 3.11",
                "PyPy 3.11",
                "PyPy 3.12",
                "PyPy 3.12",
            ]
        "#]];
        expected.assert_debug_eq(&pythons);
    }

    #[test]
    fn test_cpython_candidate_names_free_threaded() {
        let pyo3_023 = BridgeModel::PyO3(PyO3 {
            crate_name: PyO3Crate::PyO3,
            version: semver::Version::new(0, 23, 0),
            stable_abi: None,
            metadata: None,
        });
        let names = cpython_candidate_names(&pyo3_023, None);
        // Free-threading is discovered for the officially-supported versions (3.14+) ...
        assert!(names.contains(&"python3.14t".to_string()));
        // ... but the experimental 3.13t is never auto-discovered.
        assert!(!names.contains(&"python3.13t".to_string()));
        // Regular interpreters are still present.
        assert!(names.contains(&"python3.14".to_string()));

        // pyo3 < 0.23 does not support free-threading: no `t` names at all.
        let pyo3_022 = BridgeModel::PyO3(PyO3 {
            crate_name: PyO3Crate::PyO3,
            version: semver::Version::new(0, 22, 0),
            stable_abi: None,
            metadata: None,
        });
        let names = cpython_candidate_names(&pyo3_022, None);
        assert!(!names.iter().any(|name| name.ends_with('t')));

        // A requires-python that excludes 3.14 also excludes 3.14t.
        let names = cpython_candidate_names(
            &pyo3_023,
            Some(&VersionSpecifiers::from_str(">=3.15").unwrap()),
        );
        assert!(!names.contains(&"python3.14t".to_string()));
    }

    #[test]
    fn test_interpreter_from_metadata_windows() {
        // Test cases for native Windows interpreter discovery
        let native_target = |triple| {
            let mut target = Target::from_resolved_target_triple(triple).unwrap();
            target.set_cross_compiling(false);
            target
        };
        let target_x64 = native_target("x86_64-pc-windows-msvc");
        let target_x86 = native_target("i686-pc-windows-msvc");
        let target_arm64 = native_target("aarch64-pc-windows-msvc");

        let bridge = BridgeModel::PyO3(PyO3 {
            crate_name: PyO3Crate::PyO3,
            version: semver::Version::new(0, 26, 0),
            stable_abi: None,
            metadata: None,
        });

        let message = |major, minor, platform: &str| InterpreterMetadataMessage {
            major,
            minor,
            releaselevel: "final".to_string(),
            interpreter: "cpython".to_string(),
            implementation_name: "CPython".to_string(),
            abiflags: None,
            ext_suffix: Some(".pyd".to_string()),
            debug: false,
            platform: platform.to_string(),
            executable: None,
            soabi: None,
            soabi_platform: None,
            libdir: None,
            gil_disabled: false,
            system: "windows".to_string(),
            pointer_width: None,
        };

        // Test Python 2.x should be rejected
        assert_eq!(
            from_metadata_message(
                "python2.7",
                &target_x64,
                &bridge,
                message(2, 7, "win-amd64"),
            )
            .unwrap_err()
            .to_string(),
            "Failed to get information from the python interpreter at python2.7"
        );

        // Test Python 3.x but below minimum version
        assert_eq!(
            from_metadata_message(
                "python3.6",
                &target_x64,
                &bridge,
                message(3, 6, "win-amd64"),
            )
            .unwrap_err()
            .to_string(),
            "Failed to get information from the python interpreter at python3.6"
        );

        // Test valid Python version with matching platform and architecture
        for (target, platform) in &[
            (&target_x86, "win32"),
            (&target_x64, "win-amd64"),
            (&target_arm64, "win-arm64"),
        ] {
            assert_eq!(
                from_metadata_message("python3.10", target, &bridge, message(3, 10, platform),)
                    .unwrap()
                    .unwrap(),
                PythonInterpreter {
                    abi: TargetPythonAbi {
                        major: 3,
                        minor: 10,
                        interpreter_kind: InterpreterKind::CPython,
                        abiflags: "".to_string(),
                        ext_suffix: ".pyd".to_string(),
                        gil_disabled: false,
                    },
                    implementation_name: "CPython".to_string(),
                    soabi: None,
                    soabi_platform: None,
                    lib_dir: None,
                    probe: Some(InterpreterProbe {
                        executable: PathBuf::from("python3.10"),
                        platform: Some(platform.replace("-", "_")),
                        is_prerelease: false,
                    }),
                }
            );
        }

        // Test mismatched architectures
        for (target, platform) in &[
            (&target_x86, "win-amd64"),
            (&target_x86, "win-arm64"),
            (&target_x64, "win32"),
            (&target_x64, "win-arm64"),
            (&target_arm64, "win32"),
            (&target_arm64, "win-amd64"),
        ] {
            assert_eq!(
                from_metadata_message("python3.10", target, &bridge, message(3, 10, platform),)
                    .unwrap(),
                None
            );
        }

        // Test edge case with unknown platform (should not match any specific architecture, build anyway)
        assert_eq!(
            from_metadata_message(
                "python3.10",
                &target_x64,
                &bridge,
                message(3, 10, "unknown-platform"),
            )
            .unwrap()
            .unwrap(),
            PythonInterpreter {
                abi: TargetPythonAbi {
                    major: 3,
                    minor: 10,
                    interpreter_kind: InterpreterKind::CPython,
                    abiflags: "".to_string(),
                    ext_suffix: ".pyd".to_string(),
                    gil_disabled: false,
                },
                implementation_name: "CPython".to_string(),
                soabi: None,
                soabi_platform: None,
                lib_dir: None,
                probe: Some(InterpreterProbe {
                    executable: PathBuf::from("python3.10"),
                    platform: Some("unknown_platform".to_string()),
                    is_prerelease: false,
                }),
            }
        );
    }

    #[test]
    fn test_interpreter_from_metadata_windows_314() {
        // Test that Python 3.14+ on Windows with ABIFLAGS defined works (fixes #2740)
        let target_x64 = Target::from_resolved_target_triple("x86_64-pc-windows-msvc").unwrap();

        let bridge = BridgeModel::PyO3(PyO3 {
            crate_name: PyO3Crate::PyO3,
            version: semver::Version::new(0, 26, 0),
            stable_abi: None,
            metadata: None,
        });

        // Python 3.14 with ABIFLAGS="" (standard build)
        let message_314 = InterpreterMetadataMessage {
            major: 3,
            minor: 14,
            releaselevel: "final".to_string(),
            interpreter: "cpython".to_string(),
            implementation_name: "CPython".to_string(),
            abiflags: Some("".to_string()),
            ext_suffix: Some(".cp314-win_amd64.pyd".to_string()),
            debug: false,
            platform: "win-amd64".to_string(),
            executable: None,
            soabi: None,
            soabi_platform: None,
            libdir: None,
            gil_disabled: false,
            system: "windows".to_string(),
            pointer_width: None,
        };
        let interp = from_metadata_message("python3.14", &target_x64, &bridge, message_314)
            .unwrap()
            .unwrap();
        assert_eq!(interp.major, 3);
        assert_eq!(interp.minor, 14);
        assert_eq!(interp.abiflags, "");

        // Python 3.14t free-threaded with ABIFLAGS="t"
        let message_314t = InterpreterMetadataMessage {
            major: 3,
            minor: 14,
            releaselevel: "final".to_string(),
            interpreter: "cpython".to_string(),
            implementation_name: "CPython".to_string(),
            abiflags: Some("t".to_string()),
            ext_suffix: Some(".cp314t-win_amd64.pyd".to_string()),
            debug: false,
            platform: "win-amd64".to_string(),
            executable: None,
            soabi: None,
            soabi_platform: None,
            libdir: None,
            gil_disabled: true,
            system: "windows".to_string(),
            pointer_width: None,
        };
        let interp = from_metadata_message("python3.14t", &target_x64, &bridge, message_314t)
            .unwrap()
            .unwrap();
        assert_eq!(interp.major, 3);
        assert_eq!(interp.minor, 14);
        assert_eq!(interp.abiflags, "t");
        assert!(interp.gil_disabled);
    }

    #[test]
    fn test_discovery_infers_windows_abiflags() {
        let target = Target::from_resolved_target_triple("x86_64-pc-windows-msvc").unwrap();
        for (gil_disabled, debug, expected) in [
            (false, false, ""),
            (true, false, "t"),
            (false, true, "d"),
            (true, true, "td"),
        ] {
            let message = InterpreterMetadataMessage {
                major: 3,
                minor: 13,
                releaselevel: "final".to_string(),
                interpreter: "cpython".to_string(),
                implementation_name: "cpython".to_string(),
                abiflags: None,
                ext_suffix: Some("_d.pyd".to_string()),
                platform: "win-amd64".to_string(),
                executable: None,
                soabi: None,
                soabi_platform: None,
                libdir: None,
                gil_disabled,
                debug,
                system: "windows".to_string(),
                pointer_width: None,
            };
            let interpreter =
                from_metadata_message("python", &target, &BridgeModel::Bin(None), message)
                    .unwrap()
                    .unwrap();
            assert_eq!(interpreter.abiflags, expected);
        }
    }

    fn probed_message(system: &str, pointer_width: usize) -> InterpreterMetadataMessage {
        InterpreterMetadataMessage {
            major: 3,
            minor: 15,
            releaselevel: "final".to_string(),
            interpreter: "cpython".to_string(),
            implementation_name: "cpython".to_string(),
            abiflags: Some(String::new()),
            ext_suffix: Some(".cpython-315-x86_64-linux-gnu.so".to_string()),
            platform: "linux-x86_64".to_string(),
            executable: Some("/usr/bin/python3.15".to_string()),
            soabi: Some("cpython-315-x86_64-linux-gnu".to_string()),
            soabi_platform: Some("x86_64-linux-gnu".to_string()),
            libdir: Some("/usr/lib".to_string()),
            gil_disabled: false,
            debug: false,
            system: system.to_string(),
            pointer_width: Some(pointer_width),
        }
    }

    #[test]
    fn test_discovery_cross_keeps_only_target_facts() {
        // A 64-bit host interpreter used to cross compile: it stays runnable,
        // but nothing it measured about the host may describe the target.
        for triple in [
            "armv7-unknown-linux-gnueabihf",
            "wasm32-unknown-emscripten",
            "aarch64-linux-android",
        ] {
            let mut target = Target::from_resolved_target_triple(triple).unwrap();
            target.set_cross_compiling(true);
            let interpreter = from_metadata_message(
                "python3.15",
                &target,
                &BridgeModel::Bin(None),
                probed_message("linux", 64),
            )
            .unwrap()
            .unwrap();
            assert_eq!(
                interpreter.executable(),
                Some(Path::new("/usr/bin/python3.15")),
                "{triple}"
            );
            assert_eq!(interpreter.soabi_platform, None, "{triple}");
            assert_eq!(interpreter.lib_dir, None, "{triple}");
            let config = interpreter.pyo3_config_file(&target, None, true);
            assert!(
                config
                    .lines()
                    .any(|line| line == format!("pointer_width={}", target.pointer_width())),
                "{triple}: {config}"
            );
        }
    }

    #[test]
    fn test_discovery_native_trusts_probe() {
        let mut target = Target::from_target_triple(None).unwrap();
        target.set_cross_compiling(false);
        let host_system = match std::env::consts::OS {
            "macos" => "darwin",
            os => os,
        };

        // A genuine mismatch (e.g. a 32-bit Python for a 64-bit host target)
        // skips the interpreter instead of failing inside pyo3's build script.
        let other_width = if target.pointer_width() == 64 { 32 } else { 64 };
        assert!(
            from_metadata_message(
                "python3.15",
                &target,
                &BridgeModel::Bin(None),
                probed_message(host_system, other_width),
            )
            .unwrap()
            .is_none()
        );

        let interpreter = from_metadata_message(
            "python3.15",
            &target,
            &BridgeModel::Bin(None),
            probed_message(host_system, target.pointer_width()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            interpreter.soabi_platform.as_deref(),
            Some("x86_64-linux-gnu")
        );
    }

    #[test]
    fn test_target_lib_dir() {
        let lib_dir = || Some("/usr/lib".to_string());
        for (triple, cross_compiling, kept) in [
            // iOS cross-venvs report the target framework's LIBDIR
            ("aarch64-apple-ios-sim", true, true),
            ("aarch64-apple-ios", false, true),
            // Android, AIX, Cygwin: only a native interpreter's LIBDIR is the target's
            ("aarch64-linux-android", false, true),
            ("powerpc64-ibm-aix", false, true),
            ("x86_64-pc-cygwin", false, true),
            ("aarch64-linux-android", true, false),
            ("powerpc64-ibm-aix", true, false),
            ("x86_64-pc-cygwin", true, false),
            // Other targets don't link libpython
            ("x86_64-unknown-linux-gnu", false, false),
            ("x86_64-pc-windows-msvc", false, false),
        ] {
            let mut target = Target::from_resolved_target_triple(triple).unwrap();
            target.set_cross_compiling(cross_compiling);
            assert_eq!(
                target_lib_dir(&target, lib_dir()),
                if kept { lib_dir() } else { None },
                "{triple} (cross: {cross_compiling})"
            );
        }
    }

    #[test]
    fn test_discovery_abiflags() {
        for (triple, system, platform, minor, flags, expected) in [
            (
                "x86_64-pc-windows-msvc",
                "windows",
                "win-amd64",
                13,
                None,
                "t",
            ),
            (
                "x86_64-unknown-linux-gnu",
                "linux",
                "linux-x86_64",
                14,
                Some("d"),
                "d",
            ),
            (
                "x86_64-unknown-linux-gnu",
                "linux",
                "linux-x86_64",
                14,
                Some("td"),
                "td",
            ),
        ] {
            let target = Target::from_resolved_target_triple(triple).unwrap();
            let message = InterpreterMetadataMessage {
                major: 3,
                minor,
                releaselevel: "final".to_string(),
                interpreter: "cpython".to_string(),
                implementation_name: "cpython".to_string(),
                abiflags: flags.map(str::to_string),
                ext_suffix: Some(".so".to_string()),
                platform: platform.to_string(),
                executable: None,
                soabi: None,
                soabi_platform: None,
                libdir: None,
                debug: expected.contains('d'),
                gil_disabled: expected.contains('t'),
                system: system.to_string(),
                pointer_width: None,
            };
            let interpreter =
                from_metadata_message("python", &target, &BridgeModel::Bin(None), message)
                    .unwrap()
                    .unwrap();
            assert_eq!(interpreter.abiflags, expected);
        }
    }

    #[test]
    fn test_interpreter_releaselevel_marks_prerelease() {
        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let bridge = BridgeModel::PyO3(PyO3 {
            crate_name: PyO3Crate::PyO3,
            version: semver::Version::new(0, 26, 0),
            stable_abi: None,
            metadata: None,
        });
        let message = |releaselevel: &str| InterpreterMetadataMessage {
            major: 3,
            minor: 14,
            releaselevel: releaselevel.to_string(),
            interpreter: "cpython".to_string(),
            implementation_name: "CPython".to_string(),
            abiflags: Some("".to_string()),
            ext_suffix: Some(".cpython-314-x86_64-linux-gnu.so".to_string()),
            platform: "linux-x86_64".to_string(),
            executable: None,
            soabi: None,
            soabi_platform: None,
            libdir: None,
            gil_disabled: false,
            debug: false,
            system: "linux".to_string(),
            pointer_width: None,
        };

        for level in ["alpha", "beta", "candidate"] {
            let interp = from_metadata_message("python3.14", &target, &bridge, message(level))
                .unwrap()
                .unwrap();
            assert!(interp.is_prerelease(), "{level} should be a prerelease");
        }

        let interp = from_metadata_message("python3.14", &target, &bridge, message("final"))
            .unwrap()
            .unwrap();
        assert!(!interp.is_prerelease(), "final should not be a prerelease");
    }

    #[test]
    fn test_check_executables_single_missing() {
        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let bridge = BridgeModel::Bin(None);
        let executables = vec![PathBuf::from("nonexistent-python-1")];

        let result = check_executables(&executables, &target, &bridge);
        let err_msg = result.unwrap_err().to_string();
        assert_snapshot!(err_msg, @"The following Python interpreters could not be found: `nonexistent-python-1`");
    }

    #[test]
    fn test_check_executables_multiple_missing() {
        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let bridge = BridgeModel::Bin(None);
        let executables = vec![
            PathBuf::from("nonexistent-python-1"),
            PathBuf::from("nonexistent-python-2"),
        ];

        let result = check_executables(&executables, &target, &bridge);
        let err_msg = result.unwrap_err().to_string();
        assert_snapshot!(err_msg, @"The following Python interpreters could not be found: `nonexistent-python-1`, `nonexistent-python-2`");
    }

    #[test]
    fn test_resolve_windows_command_path_versioned_names() {
        let dir = tempfile::tempdir().unwrap();
        let pypy = dir.path().join("pypy3.11.exe");
        let py314t = dir.path().join("python3.14t.exe");
        fs_err::write(&pypy, "").unwrap();
        fs_err::write(&py314t, "").unwrap();
        let path_env = env::join_paths([dir.path()]).unwrap();

        assert_eq!(
            resolve_windows_command_path(Path::new("pypy3.11"), &path_env),
            Some(pypy)
        );
        assert_eq!(
            resolve_windows_command_path(Path::new("python3.14t"), &path_env),
            Some(py314t)
        );
        assert_eq!(
            resolve_windows_command_path(Path::new("pypy3.11.exe"), &path_env),
            None
        );
        assert_eq!(
            resolve_windows_command_path(Path::new("pypy3.11.EXE"), &path_env),
            None
        );
        assert_eq!(
            resolve_windows_command_path(Path::new("python"), &path_env),
            None
        );
        assert_eq!(
            resolve_windows_command_path(&dir.path().join("pypy3.11"), &path_env),
            None
        );
        assert_eq!(
            resolve_windows_command_path(Path::new("pypy3.99"), &path_env),
            None
        );
    }

    #[test]
    fn test_detect_arch_from_platform() {
        use crate::target::TargetTriple;

        let mac_x64 = Target::from_resolved_target_triple("x86_64-apple-darwin").unwrap();
        let mac_arm = Target::from_resolved_target_triple("aarch64-apple-darwin").unwrap();
        assert_eq!(
            detect_arch_from_platform("macosx-11.0-arm64", &mac_x64),
            Some(TargetTriple::Regular("aarch64-apple-darwin".to_string()))
        );
        assert_eq!(
            detect_arch_from_platform("macosx-10.9-x86_64", &mac_arm),
            Some(TargetTriple::Regular("x86_64-apple-darwin".to_string()))
        );
        assert_eq!(
            detect_arch_from_platform("macosx-11.0-arm64", &mac_arm),
            None
        );
        assert_eq!(
            detect_arch_from_platform("macosx-10.9-universal2", &mac_x64),
            None
        );

        let win_arm = Target::from_resolved_target_triple("aarch64-pc-windows-msvc").unwrap();
        let win_x64 = Target::from_resolved_target_triple("x86_64-pc-windows-msvc").unwrap();
        assert_eq!(
            detect_arch_from_platform("win-amd64", &win_arm),
            Some(TargetTriple::Regular("x86_64-pc-windows-msvc".to_string()))
        );
        assert_eq!(
            detect_arch_from_platform("win-arm64", &win_x64),
            Some(TargetTriple::Regular("aarch64-pc-windows-msvc".to_string()))
        );
        assert_eq!(
            detect_arch_from_platform("win32", &win_x64),
            Some(TargetTriple::Regular("i686-pc-windows-msvc".to_string()))
        );
        assert_eq!(detect_arch_from_platform("win-amd64", &win_x64), None);
    }

    #[test]
    fn test_from_metadata_message_trims_windows_platform_drops_macos_and_skips_ancient() {
        let bridge = BridgeModel::Bin(None);

        // Windows platform strings with trailing CRLF are trimmed before arch checks (#2755)
        let mut win_x64 = Target::from_resolved_target_triple("x86_64-pc-windows-msvc").unwrap();
        win_x64.set_cross_compiling(false);
        let msg = |platform: &str, pointer_width: usize| InterpreterMetadataMessage {
            implementation_name: "cpython".to_string(),
            executable: Some("C:\\Python\\python.exe".to_string()),
            major: 3,
            minor: 12,
            releaselevel: "final".to_string(),
            abiflags: Some(String::new()),
            interpreter: "cpython".to_string(),
            ext_suffix: Some(".cp312-win_amd64.pyd".to_string()),
            soabi: None,
            soabi_platform: None,
            platform: platform.to_string(),
            system: "windows".to_string(),
            pointer_width: Some(pointer_width),
            gil_disabled: false,
            debug: false,
            libdir: None,
        };
        assert!(
            from_metadata_message(
                Path::new("python.exe"),
                &win_x64,
                &bridge,
                msg("win-amd64\r\n", 64),
            )
            .unwrap()
            .is_some()
        );
        assert!(
            from_metadata_message(
                Path::new("python.exe"),
                &win_x64,
                &bridge,
                msg("win32\r\n", 64),
            )
            .unwrap()
            .is_none()
        );
        let mut win_arm = Target::from_resolved_target_triple("aarch64-pc-windows-msvc").unwrap();
        win_arm.set_cross_compiling(false);
        assert!(
            from_metadata_message(
                Path::new("python.exe"),
                &win_arm,
                &bridge,
                msg("win-arm64\n", 64),
            )
            .unwrap()
            .is_some()
        );

        // macOS probe.platform is dropped to None (ff779807f2), while Linux retains it
        let mut mac_arm = Target::from_resolved_target_triple("aarch64-apple-darwin").unwrap();
        mac_arm.set_cross_compiling(false);
        let mac_msg = InterpreterMetadataMessage {
            implementation_name: "cpython".to_string(),
            executable: Some("/usr/bin/python3".to_string()),
            major: 3,
            minor: 12,
            releaselevel: "final".to_string(),
            abiflags: Some(String::new()),
            interpreter: "cpython".to_string(),
            ext_suffix: Some(".cpython-312-darwin.so".to_string()),
            soabi: None,
            soabi_platform: None,
            platform: "macosx-14.0-arm64".to_string(),
            system: "darwin".to_string(),
            pointer_width: Some(64),
            gil_disabled: false,
            debug: false,
            libdir: None,
        };
        let mac_interp = from_metadata_message(Path::new("python3"), &mac_arm, &bridge, mac_msg)
            .unwrap()
            .unwrap();
        assert_eq!(mac_interp.probe.as_ref().unwrap().platform, None);

        // Ancient <3.5 and 2.x != 2.7 interpreters return Ok(None) (e2180cf06e)
        let mut linux_x64 =
            Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        linux_x64.set_cross_compiling(false);
        for (major, minor) in [(2, 6), (3, 4)] {
            let old_msg = InterpreterMetadataMessage {
                implementation_name: "cpython".to_string(),
                executable: Some("/usr/bin/python".to_string()),
                major,
                minor,
                releaselevel: "final".to_string(),
                abiflags: Some(String::new()),
                interpreter: "cpython".to_string(),
                ext_suffix: Some(".so".to_string()),
                soabi: None,
                soabi_platform: None,
                platform: "linux-x86_64".to_string(),
                system: "linux".to_string(),
                pointer_width: Some(64),
                gil_disabled: false,
                debug: false,
                libdir: None,
            };
            assert!(
                from_metadata_message(Path::new("python"), &linux_x64, &bridge, old_msg)
                    .unwrap()
                    .is_none(),
                "expected Ok(None) for Python {major}.{minor}"
            );
        }
    }

    #[test]
    fn test_lookup_target_respects_abi3_minor_floor() {
        let win = Target::from_resolved_target_triple("x86_64-pc-windows-msvc").unwrap();
        let bridge = BridgeModel::PyO3(crate::PyO3 {
            crate_name: crate::PyO3Crate::PyO3,
            version: semver::Version::new(0, 23, 0),
            stable_abi: Some(crate::StableAbi::from_abi3_version(3, 9)),
            metadata: None,
        });
        let interps = lookup_target(&win, None, Some(&bridge));
        assert!(!interps.is_empty());
        assert!(
            interps
                .iter()
                .all(|i| i.interpreter_kind != InterpreterKind::CPython || i.minor >= 9),
            "unexpected CPython < 3.9 in lookup_target: {interps:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_check_executable_wsl_stub_pyenv_nousersite_non_utf8_and_windows_finder_dedup() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let make_script = |name: &str, body: &str| {
            let path = dir.path().join(name);
            fs_err::write(&path, body).unwrap();
            fs_err::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };

        let target = Target::from_target_triple(None).unwrap();
        let bridge = BridgeModel::Bin(None);

        // 1. Failing stub with empty stderr (WSL2 WindowsApps) -> Ok(None) (#3137)
        let wsl_stub = make_script("wsl_stub", "#!/bin/sh\nexit 1\n");
        assert!(
            check_executable(&wsl_stub, &target, &bridge)
                .unwrap()
                .is_none()
        );

        // Control: failing script with non-empty stderr -> Err
        let failing = make_script("failing", "#!/bin/sh\necho 'real error' >&2\nexit 1\n");
        assert!(check_executable(&failing, &target, &bridge).is_err());

        // 2. Unavailable pyenv shim -> Ok(None) (#609)
        let pyenv_shim = make_script(
            "pyenv_shim",
            "#!/bin/sh\necho \"pyenv: $0: command not found\" >&2\nexit 127\n",
        );
        assert!(
            check_executable(&pyenv_shim, &target, &bridge)
                .unwrap()
                .is_none()
        );

        // 3. Non-UTF-8 stderr returns Err without panicking (#1055)
        let non_utf8 = make_script(
            "non_utf8",
            "#!/bin/sh\nprintf '\\377\\376bad\\n' >&2\nexit 1\n",
        );
        let err = check_executable(&non_utf8, &target, &bridge).unwrap_err();
        assert!(err.to_string().contains("non_utf8"));

        // 4. PYTHONNOUSERSITE=1 is set when probing interpreter metadata (#1766)
        let os_name = target.get_python_os();
        let json_for = |minor: usize, gil_disabled: bool| {
            let abi = if gil_disabled { "t" } else { "" };
            serde_json::json!({
                "implementation_name": "cpython",
                "major": 3,
                "minor": minor,
                "abiflags": abi,
                "interpreter": "cpython",
                "ext_suffix": format!(".cpython-3{minor}{abi}-test.so"),
                "platform": "",
                "system": os_name,
                "pointer_width": target.pointer_width(),
                "gil_disabled": gil_disabled,
                "debug": false,
            })
            .to_string()
        };
        let py314_json = json_for(14, false);
        let py314t_json = json_for(14, true);

        let nousersite_py = make_script(
            "nousersite_py",
            &format!(
                "#!/bin/sh\nif [ \"$PYTHONNOUSERSITE\" != \"1\" ]; then echo 'usercustomize noise'; fi\nprintf '%s\\n' '{}'\n",
                py314_json
            ),
        );
        let found = check_executable(&nousersite_py, &target, &bridge)
            .unwrap()
            .expect("expected interpreter when PYTHONNOUSERSITE=1");
        assert_eq!((found.major, found.minor), (3, 14));

        // 5. WindowsInterpreterFinder deduplicates same (major, minor, gil_disabled) while keeping 3.14t distinct
        let py314_dup = make_script(
            "py314_dup",
            &format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", py314_json),
        );
        let py314t = make_script(
            "py314t",
            &format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", py314t_json),
        );
        let mut finder = WindowsInterpreterFinder::new(&target, &bridge, None);
        finder.try_add(&nousersite_py).unwrap();
        finder.try_add(&py314_dup).unwrap();
        finder.try_add(&py314t).unwrap();
        assert!(finder.mark_seen(&nousersite_py));
        let discovered = finder.into_interpreters();
        assert_eq!(discovered.len(), 2);
        assert!(discovered.iter().any(|i| i.minor == 14 && !i.gil_disabled));
        assert!(discovered.iter().any(|i| i.minor == 14 && i.gil_disabled));
    }

    #[test]
    fn test_parse_conda_env_paths() {
        let sample = "\
# conda environments:
#
base                     C:\\Users\\alice\\Anaconda3
foo1                  *  C:\\Users\\alice\\Anaconda3\\envs\\foo1
with-space               C:\\Program Files\\Conda Envs\\py312
                         C:\\Users\\alice\\proj\\.conda
                      *  C:\\Users\\alice\\My Project\\.conda
";
        assert_eq!(
            parse_conda_env_paths(sample),
            vec![
                r"C:\Users\alice\Anaconda3\envs\foo1",
                r"C:\Program Files\Conda Envs\py312",
                r"C:\Users\alice\proj\.conda",
                r"C:\Users\alice\My Project\.conda",
            ]
        );
    }

    #[test]
    fn test_parse_py_list_paths_line() {
        assert_eq!(
            parse_py_list_paths_line(
                r" -3.10-64 * C:\Users\xxx\AppData\Local\Programs\Python\Python310\python.exe"
            ),
            Some(r"C:\Users\xxx\AppData\Local\Programs\Python\Python310\python.exe")
        );
        assert_eq!(
            parse_py_list_paths_line(r" -3.11 * C:\Python311\python.exe"),
            Some(r"C:\Python311\python.exe")
        );
        assert_eq!(
            parse_py_list_paths_line(r" -V:3.11-arm64 * C:\Python311-arm64\python.exe"),
            Some(r"C:\Python311-arm64\python.exe")
        );
        assert_eq!(
            parse_py_list_paths_line(
                r" -V:3.14t          C:\Program Files\Python314\python3.14t.exe"
            ),
            Some(r"C:\Program Files\Python314\python3.14t.exe")
        );
        assert_eq!(
            parse_py_list_paths_line(r" -V:3.14t-64 *     C:\Python314\python3.14t.exe"),
            Some(r"C:\Python314\python3.14t.exe")
        );
        assert_eq!(
            parse_py_list_paths_line(r" -V:3.14t-arm64    C:\Python314-arm64\python3.14t.exe"),
            Some(r"C:\Python314-arm64\python3.14t.exe")
        );
        assert_eq!(parse_py_list_paths_line(" -3.12-64 *"), None);
        assert_eq!(
            parse_py_list_paths_line("Installed Pythons found by py Launcher:"),
            None
        );
    }

    #[test]
    fn test_from_metadata_message_cross_compile_synthesizes_target_ext_suffix() {
        // Cross-compiling from a macOS host CPython 3.14 to Linux must not copy
        // host `.cpython-314-darwin.so` / `SOABI` into target ABI fields.
        let mut linux_target =
            Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        linux_target.set_cross_compiling(true);
        let cpython_msg = InterpreterMetadataMessage {
            major: 3,
            minor: 14,
            releaselevel: "final".to_string(),
            interpreter: "cpython".to_string(),
            implementation_name: "cpython".to_string(),
            abiflags: Some(String::new()),
            ext_suffix: Some(".cpython-314-darwin.so".to_string()),
            platform: "macosx-14.0-arm64".to_string(),
            executable: Some("/opt/homebrew/bin/python3.14".to_string()),
            soabi: Some("cpython-314-darwin".to_string()),
            soabi_platform: Some("darwin".to_string()),
            libdir: Some("/opt/homebrew/lib".to_string()),
            debug: false,
            gil_disabled: false,
            system: "darwin".to_string(),
            pointer_width: Some(64),
        };
        let interp = from_metadata_message(
            "/opt/homebrew/bin/python3.14",
            &linux_target,
            &BridgeModel::Bin(None),
            cpython_msg,
        )
        .unwrap()
        .unwrap();
        assert_eq!(interp.ext_suffix, ".cpython-314-x86_64-linux-gnu.so");
        assert_eq!(
            interp.soabi.as_deref(),
            Some("cpython-314-x86_64-linux-gnu")
        );
        assert_eq!(interp.soabi_platform, None);
        assert_eq!(interp.lib_dir, None);

        // Cross-compiling CPython 3.13 to Android must produce
        // `.cpython-313-aarch64-linux-android.so` (using `-linux-`, not `-android-`).
        let mut android_target =
            Target::from_resolved_target_triple("aarch64-linux-android").unwrap();
        android_target.set_cross_compiling(true);
        let android_msg = InterpreterMetadataMessage {
            major: 3,
            minor: 13,
            releaselevel: "final".to_string(),
            interpreter: "cpython".to_string(),
            implementation_name: "cpython".to_string(),
            abiflags: Some(String::new()),
            ext_suffix: Some(".cpython-313-darwin.so".to_string()),
            platform: "macosx-14.0-arm64".to_string(),
            executable: Some("/opt/homebrew/bin/python3.13".to_string()),
            soabi: Some("cpython-313-darwin".to_string()),
            soabi_platform: Some("darwin".to_string()),
            libdir: Some("/opt/homebrew/lib".to_string()),
            debug: false,
            gil_disabled: false,
            system: "darwin".to_string(),
            pointer_width: Some(64),
        };
        let android_interp = from_metadata_message(
            "/opt/homebrew/bin/python3.13",
            &android_target,
            &BridgeModel::Bin(None),
            android_msg,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            android_interp.ext_suffix,
            ".cpython-313-aarch64-linux-android.so"
        );
        assert_eq!(
            android_interp.soabi.as_deref(),
            Some("cpython-313-aarch64-linux-android")
        );
        assert_eq!(android_interp.soabi_platform, None);
        assert_eq!(android_interp.lib_dir, None);

        // Cross-compiling with a probed GraalPy preserves its probed GraalVM
        // release tag (`graalpy241`) rather than substituting the hardcoded table.
        let mut arm_linux =
            Target::from_resolved_target_triple("aarch64-unknown-linux-gnu").unwrap();
        arm_linux.set_cross_compiling(true);
        let graalpy_msg = InterpreterMetadataMessage {
            major: 3,
            minor: 11,
            releaselevel: "final".to_string(),
            interpreter: "graalvm".to_string(),
            implementation_name: "graalpy".to_string(),
            abiflags: Some(String::new()),
            ext_suffix: Some(".graalpy241-311-native-x86_64-darwin.so".to_string()),
            platform: "macosx-14.0-x86_64".to_string(),
            executable: Some("/opt/graalpy/bin/graalpy".to_string()),
            soabi: Some("graalpy241-311-native-x86_64-darwin".to_string()),
            soabi_platform: None,
            libdir: None,
            debug: false,
            gil_disabled: false,
            system: "darwin".to_string(),
            pointer_width: Some(64),
        };
        let graal = from_metadata_message(
            "/opt/graalpy/bin/graalpy",
            &arm_linux,
            &BridgeModel::Bin(None),
            graalpy_msg,
        )
        .unwrap()
        .unwrap();
        assert_eq!(graal.implementation_name, "graalpy");
        assert_eq!(graal.ext_suffix, ".graalpy241-311-native-aarch64-linux.so");
        assert_eq!(
            graal.soabi.as_deref(),
            Some("graalpy241-311-native-aarch64-linux")
        );

        // Unmapped OS (e.g. CFFI on illumos) falls back cleanly without erroring.
        let mut illumos = Target::from_resolved_target_triple("x86_64-unknown-illumos").unwrap();
        illumos.set_cross_compiling(true);
        let cffi_msg = InterpreterMetadataMessage {
            major: 3,
            minor: 12,
            releaselevel: "final".to_string(),
            interpreter: "cpython".to_string(),
            implementation_name: "cpython".to_string(),
            abiflags: Some(String::new()),
            ext_suffix: Some(".cpython-312-darwin.so".to_string()),
            platform: "macosx-14.0-arm64".to_string(),
            executable: Some("/usr/bin/python3.12".to_string()),
            soabi: Some("cpython-312-darwin".to_string()),
            soabi_platform: None,
            libdir: None,
            debug: false,
            gil_disabled: false,
            system: "darwin".to_string(),
            pointer_width: Some(64),
        };
        let cffi_interp = from_metadata_message(
            "/usr/bin/python3.12",
            &illumos,
            &BridgeModel::Cffi,
            cffi_msg,
        )
        .unwrap()
        .unwrap();
        assert_eq!(cffi_interp.ext_suffix, ".cpython-312-darwin.so");
    }
}
