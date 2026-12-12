pub use self::config::TargetPythonAbi;
use self::config::{python_ext_arch, python_target_env};
use crate::bridge::{ABI3T_MINIMUM_PYTHON_MINOR, InterpreterAbiInfo, StableAbiKind};
pub use crate::bridge::{
    MAXIMUM_PYPY_MINOR, MAXIMUM_PYTHON_MINOR, MINIMUM_PYPY_MINOR, MINIMUM_PYTHON_MINOR,
};
use crate::target::{PlatformTag, WheelTag};
use crate::{StableAbi, Target};
use anyhow::{Result, bail};
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fmt;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::str::FromStr;

mod abiflags;
mod config;
mod cross_compile;
mod discovery;
mod resolver;

pub(crate) use self::discovery::{detect_arch_from_python, detect_target_from_cross_python};
pub(crate) use self::resolver::InterpreterResolver;

/// Returns CPython's `SOABI_PLATFORM` for `target`, if it can be derived from the
/// target alone.
///
/// On Linux and Android this is the multiarch triplet (e.g. `x86_64-linux-gnu`),
/// on macOS it is `darwin`.
pub(crate) fn default_soabi_platform(target: &Target) -> Option<String> {
    if target.is_linux() || target.is_android() {
        let ext_arch = python_ext_arch(target, InterpreterKind::CPython);
        let target_env = python_target_env(target, InterpreterKind::CPython, (3, 15));
        Some(format!("{ext_arch}-linux-{target_env}"))
    } else if target.is_macos() {
        Some("darwin".to_string())
    } else {
        None
    }
}

/// Returns the stable ABI extension suffix for unix targets, e.g. `.abi3.so`.
///
/// Python 3.15+ also accepts suffixes that include `SOABI_PLATFORM`, e.g.
/// `.abi3-x86_64-linux-gnu.so` (gh-122931), so the platform is only added when the
/// stable ABI minimum version is 3.15 or newer; older Pythons reject such filenames.
///
/// The interpreter's `SOABI_PLATFORM` is used when present: discovery only keeps
/// it when it describes the target.
pub(crate) fn stable_abi_extension_suffix(
    target: &Target,
    kind: StableAbiKind,
    min_version: (u8, u8),
    interpreter: Option<&PythonInterpreter>,
) -> String {
    if target.is_cygwin() {
        return format!(".{kind}.dll");
    }
    if min_version < (3, 15) {
        return format!(".{kind}.so");
    }
    let soabi_platform = interpreter
        .and_then(|interp| {
            interp
                .soabi_platform
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| default_soabi_platform(target));
    match soabi_platform {
        Some(platform) => format!(".{kind}-{platform}.so"),
        None => format!(".{kind}.so"),
    }
}

/// Minimum supported version for free-threaded CPython
pub const FREE_THREADED_MINIMUM_PYTHON_MINOR: usize = 14;

/// The kind of Python interpreter (CPython, PyPy, or GraalPy).
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, serde::Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
#[clap(rename_all = "lower")]
pub enum InterpreterKind {
    /// CPython — the reference Python implementation.
    CPython,
    /// PyPy — a fast, alternative Python implementation.
    PyPy,
    /// GraalPy — Python on GraalVM.
    GraalPy,
}

impl InterpreterKind {
    /// Is this a CPython interpreter?
    pub fn is_cpython(&self) -> bool {
        matches!(self, InterpreterKind::CPython)
    }

    /// Is this a PyPy interpreter?
    pub fn is_pypy(&self) -> bool {
        matches!(self, InterpreterKind::PyPy)
    }

    /// Is this a GraalPy interpreter?
    pub fn is_graalpy(&self) -> bool {
        matches!(self, InterpreterKind::GraalPy)
    }

    /// Returns the `sys.implementation.name` string for this interpreter kind
    /// (`"cpython"`, `"pypy"`, or `"graalpy"`).
    ///
    /// Note that [`fmt::Display`] formats [`InterpreterKind::GraalPy`] as
    /// `"GraalVM"` for `PYO3_CONFIG_FILE`, whereas Python's
    /// `sys.implementation.name` is `"graalpy"`.
    pub fn implementation_name(&self) -> &'static str {
        match self {
            InterpreterKind::CPython => "cpython",
            InterpreterKind::PyPy => "pypy",
            InterpreterKind::GraalPy => "graalpy",
        }
    }
}

impl fmt::Display for InterpreterKind {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            InterpreterKind::CPython => write!(f, "CPython"),
            InterpreterKind::PyPy => write!(f, "PyPy"),
            InterpreterKind::GraalPy => write!(f, "GraalVM"),
        }
    }
}

impl FromStr for InterpreterKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "cpython" => Ok(InterpreterKind::CPython),
            "pypy" => Ok(InterpreterKind::PyPy),
            "graalvm" | "graalpy" => Ok(InterpreterKind::GraalPy),
            unknown => Err(format!("Unknown interpreter kind '{unknown}'")),
        }
    }
}

/// What running a Python interpreter reported about itself.
///
/// These facts describe the machine and installation the interpreter runs on,
/// which is not necessarily the build target. They are used to *run* Python
/// (pip, uv, venvs, cffi) and are never copied into [`TargetPythonAbi`]
/// without a check against the target (see `discovery::from_metadata_message`).
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct InterpreterProbe {
    /// Path to the python interpreter, e.g. /usr/bin/python3.6
    ///
    /// Just the name of the binary in PATH does also work, e.g. `python3.5`
    pub executable: PathBuf,
    /// Normalized `sysconfig.get_platform()`, e.g. `linux_x86_64` or `win_amd64`.
    ///
    /// `None` on macOS, where the platform tag is derived from the deployment
    /// target instead.
    pub platform: Option<String>,
    /// Whether this is a prerelease (alpha/beta/rc) interpreter, from
    /// `sys.version_info.releaselevel`.
    pub is_prerelease: bool,
}

/// A Python interpreter that maturin builds for.
///
/// Every field except [`probe`](Self::probe) describes the build *target*.
/// `probe` is present only when maturin found an interpreter it can run.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PythonInterpreter {
    /// The target Python ABI
    pub abi: TargetPythonAbi,
    /// Comes from `sys.implementation.name`
    pub implementation_name: String,
    /// Comes from sysconfig var `SOABI`
    pub soabi: Option<String>,
    /// Comes from sysconfig var `SOABI_PLATFORM` (Python 3.15+).
    ///
    /// Only set when it describes the target: read from the target's
    /// sysconfig, or reported by a probed interpreter in a native build.
    pub soabi_platform: Option<String>,
    /// Directory PyO3 should search for libpython, from sysconfig var `LIBDIR`.
    ///
    /// Only set on targets where PyO3 links libpython (iOS, Android, AIX,
    /// Cygwin) and the probed interpreter's `LIBDIR` belongs to the target.
    pub lib_dir: Option<String>,
    /// What the interpreter reported about itself, if maturin can run it.
    ///
    /// `None` for interpreters derived from sysconfigdata, `PYO3_CONFIG_FILE`
    /// or bundled data, which happens when cross compiling or building abi3
    /// wheels without a matching interpreter.
    pub probe: Option<InterpreterProbe>,
}

impl crate::bridge::private::Sealed for PythonInterpreter {}

impl InterpreterAbiInfo for PythonInterpreter {
    fn major(&self) -> usize {
        self.abi.major
    }

    fn minor(&self) -> usize {
        self.abi.minor
    }

    fn implementation_name(&self) -> &str {
        &self.implementation_name
    }

    fn has_stable_api(&self, kind: StableAbiKind) -> bool {
        PythonInterpreter::has_stable_api(self, kind)
    }
}

impl Deref for PythonInterpreter {
    type Target = TargetPythonAbi;

    fn deref(&self) -> &Self::Target {
        &self.abi
    }
}

impl PythonInterpreter {
    /// Can maturin run this interpreter?
    pub fn runnable(&self) -> bool {
        self.probe.is_some()
    }

    /// The interpreter's executable, if maturin can run it.
    pub fn executable(&self) -> Option<&Path> {
        self.probe.as_ref().map(|probe| probe.executable.as_path())
    }

    /// Whether this is a prerelease (alpha/beta/rc) interpreter.
    ///
    /// Returns `false` for non-probed interpreters (sysconfig / placeholders).
    pub fn is_prerelease(&self) -> bool {
        self.probe.as_ref().is_some_and(|probe| probe.is_prerelease)
    }

    /// Does this interpreter have PEP 384 stable api aka. abi3 support?
    pub fn has_abi3(&self) -> bool {
        if self.implementation_name.parse::<InterpreterKind>().is_err() {
            false
        } else {
            match self.interpreter_kind {
                // Free-threaded python does not support abi3. All supported
                // CPython GIL-enabled versions do support abi3
                InterpreterKind::CPython => !self.abi.gil_disabled,
                InterpreterKind::PyPy | InterpreterKind::GraalPy => false,
            }
        }
    }

    /// Does this interpreter have PEP 803 stable api aka. abi3t support?
    pub fn has_abi3t(&self) -> bool {
        if self.implementation_name.parse::<InterpreterKind>().is_err() {
            false
        } else {
            match self.interpreter_kind {
                InterpreterKind::CPython => {
                    self.abi.major == 3 && self.abi.minor >= ABI3T_MINIMUM_PYTHON_MINOR as usize
                }
                InterpreterKind::PyPy | InterpreterKind::GraalPy => false,
            }
        }
    }

    /// Does this interpreter support either abi3 or abi3t?
    pub fn has_stable_api(&self, kind: StableAbiKind) -> bool {
        match kind {
            StableAbiKind::Abi3 => self.has_abi3(),
            StableAbiKind::Abi3t => self.has_abi3t(),
        }
    }

    /// Generate PyO3 config file content for this interpreter.
    ///
    /// When maturin supplies `PYO3_CONFIG_FILE`, PyO3 does not live-probe the
    /// interpreter. Use `platform` (from `sysconfig.get_platform()`) to preserve
    /// the `libpython3` / `libpython3t` names PyO3's native MinGW discovery
    /// would otherwise select.
    pub(crate) fn pyo3_config_file_with_platform(
        &self,
        target: &Target,
        stable_abi: Option<StableAbi>,
        use_target_abi: bool,
    ) -> String {
        let mut content = self
            .abi
            .pyo3_config_file(target, stable_abi, use_target_abi);
        if !target.cross_compiling()
            && target.is_windows()
            && !target.is_msvc()
            && self.interpreter_kind == InterpreterKind::CPython
            && self
                .probe
                .as_ref()
                .and_then(|probe| probe.platform.as_deref())
                .is_some_and(|platform| platform.starts_with("mingw"))
            && let Some(stable_abi) = stable_abi
        {
            let lib_name = match stable_abi.kind {
                StableAbiKind::Abi3 => "libpython3",
                StableAbiKind::Abi3t => "libpython3t",
            };
            content.push_str("\nlib_name=");
            content.push_str(lib_name);
        }
        // pyo3 always links libpython on iOS, Android, AIX, and Cygwin. When
        // maturin writes a config file (e.g. for stable ABI builds) pyo3 no
        // longer queries the interpreter, so pass along the target LIBDIR as
        // the search path, unless the user has supplied one explicitly via
        // `PYO3_CROSS_LIB_DIR`. Keep the target guard here as well because
        // `lib_dir` is a public field.
        if discovery::target_needs_lib_dir(target)
            && self.interpreter_kind == InterpreterKind::CPython
            && std::env::var_os("PYO3_CROSS_LIB_DIR").is_none()
            && let Some(lib_dir) = self.lib_dir.as_deref()
        {
            content.push_str("\nlib_dir=");
            content.push_str(lib_dir);
        }
        content
    }

    /// Formats this interpreter as a value for uv's `--python` argument.
    ///
    /// A runnable interpreter is passed by path. Otherwise the interpreter
    /// is passed as a version request for uv to resolve (e.g. if maturin
    /// received `-i 3.10`, and no runnable interpreter was found, maturin
    /// will pass `cpython@3.10` to uv).
    pub fn as_uv_python_arg(&self) -> Cow<'_, OsStr> {
        if let Some(executable) = self.executable()
            && !executable.as_os_str().is_empty()
        {
            return executable.as_os_str().into();
        }
        let implementation = self.interpreter_kind.implementation_name();
        let mut request = format!(
            "{implementation}@{major}.{minor}{abiflags}",
            major = self.major,
            minor = self.minor,
            abiflags = self.abiflags,
        );
        // `3.14` might resolve to free-threaded python depending what is on the users'
        // path (see https://github.com/astral-sh/uv/issues/16722), explicitly request `+gil` if needed
        if self.interpreter_kind == InterpreterKind::CPython && !self.gil_disabled {
            request.push_str("+gil");
        }
        Cow::Owned(request.into())
    }

    /// Structured PEP 425 wheel tag for this interpreter.
    ///
    /// Uses the interpreter's own `sysconfig.get_platform()` on Windows, illumos,
    /// Cygwin, and non-portable Linux; otherwise falls back to `resolve_platform`.
    /// Cygwin's pip only accepts that tag, which includes the Cygwin release on
    /// upstream Cygwin (`cygwin_3_6_12_x86_64`) but not on MSYS2 (`cygwin_x86_64`).
    pub fn get_wheel_tag(
        &self,
        target: &Target,
        platform_tags: &[PlatformTag],
        resolve_platform: impl FnOnce() -> Result<BTreeSet<String>>,
    ) -> Result<WheelTag> {
        // Restrict `sysconfig.get_platform()` usage to native Windows, illumos, Cygwin,
        // and non-portable Linux builds: during cross-compilation `probe.platform` describes
        // the host interpreter, never the target, and on macOS we compute the deployment
        // target tag ourselves.
        let use_sysconfig_platform = !target.cross_compiling()
            && (target.is_windows()
                || (target.is_linux() && platform_tags.iter().any(|tag| !tag.is_portable()))
                || target.is_illumos()
                || target.is_cygwin());
        let platform = if use_sysconfig_platform {
            if let Some(platform) = self.probe.as_ref().and_then(|probe| probe.platform.clone()) {
                BTreeSet::from_iter([platform])
            } else {
                resolve_platform()?
            }
        } else {
            resolve_platform()?
        };
        let tag = if self.implementation_name.parse::<InterpreterKind>().is_err() {
            // Use generic tags when `sys.implementation.name` != `platform.python_implementation()`, for example Pyston
            // See also https://github.com/pypa/packaging/blob/0031046f7fad649580bc3127d1cef9157da0dd79/packaging/tags.py#L234-L261
            let interpreter = format!(
                "{interpreter}{major}{minor}",
                interpreter = self.implementation_name,
                major = self.major,
                minor = self.minor,
            );
            let abi = self
                .soabi
                .as_deref()
                .unwrap_or("none")
                .replace(['-', '.'], "_");
            WheelTag::new([interpreter], [abi], platform)
        } else {
            match self.interpreter_kind {
                InterpreterKind::CPython => {
                    let interpreter =
                        format!("cp{major}{minor}", major = self.major, minor = self.minor);
                    let abi = format!(
                        "cp{major}{minor}{abiflags}",
                        major = self.major,
                        minor = self.minor,
                        abiflags = self.abiflags,
                    );
                    WheelTag::new([interpreter], [abi], platform)
                }
                InterpreterKind::PyPy => {
                    // pypy uses its version as part of the ABI, e.g.
                    // pypy 3.11 7.3 => numpy-1.20.1-pp311-pypy311_pp73-manylinux2014_x86_64.whl
                    let interpreter =
                        format!("pp{major}{minor}", major = self.major, minor = self.minor);
                    let abi = abiflags::calculate_abi_tag(&self.ext_suffix).ok_or_else(|| {
                        anyhow::anyhow!("PyPy's sysconfig didn't define a valid `EXT_SUFFIX` ಠ_ಠ")
                    })?;
                    WheelTag::new([interpreter], [abi], platform)
                }
                InterpreterKind::GraalPy => {
                    // GraalPy like PyPy uses its version as part of the ABI
                    // graalpy 3.10 23.1 => numpy-1.23.5-graalpy310-graalpy231_310_native-manylinux2014_x86_64.whl
                    let interpreter = format!(
                        "graalpy{major}{minor}",
                        major = self.major,
                        minor = self.minor
                    );
                    let abi = abiflags::calculate_abi_tag(&self.ext_suffix).ok_or_else(|| {
                        anyhow::anyhow!(
                            "GraalPy's sysconfig didn't define a valid `EXT_SUFFIX` ಠ_ಠ"
                        )
                    })?;
                    WheelTag::new([interpreter], [abi], platform)
                }
            }
        };
        Ok(tag)
    }

    /// Adds the ext_suffix we read from python or know (.pyd/.abi3.so) and adds it to the base name
    ///
    /// For CPython, generate extensions as follows:
    ///
    /// For python 3, there is PEP 3149, but
    /// that is only valid for 3.2 - 3.4. Since only 3.6+ is supported, the
    /// templates are adapted from the (also
    /// incorrect) release notes of CPython 3.5:
    /// https://docs.python.org/3/whatsnew/3.5.html#build-and-c-api-changes
    ///
    /// Examples for 64-bit on CPython 3.6m:
    /// Linux:   foobar.cpython-36m-x86_64-linux-gnu.so
    /// Windows: foobar.cp36-win_amd64.pyd
    /// Mac:     foobar.cpython-36m-darwin.so
    /// FreeBSD: foobar.cpython-36m.so
    ///
    /// For pypy3, we read importlib.machinery.EXTENSION_SUFFIXES[0].
    pub fn get_library_name(&self, base: &str) -> String {
        format!(
            "{base}{ext_suffix}",
            base = base,
            ext_suffix = self.ext_suffix
        )
    }

    /// Is this a debug build of Python for Windows?
    pub fn is_windows_debug(&self) -> bool {
        self.ext_suffix.starts_with("_d.") && self.ext_suffix.ends_with(".pyd")
    }

    /// Construct a `PythonInterpreter` from a sysconfig and target
    pub fn from_config(abi: TargetPythonAbi) -> Self {
        let implementation_name = abi.interpreter_kind.implementation_name().to_string();
        PythonInterpreter {
            abi,
            implementation_name,
            soabi: None,
            soabi_platform: None,
            lib_dir: None,
            probe: None,
        }
    }

    /// Create a non-runnable placeholder interpreter.
    ///
    /// Used for abi3 builds when no real interpreter is available. The
    /// placeholder carries just enough metadata (major/minor version,
    /// ext_suffix) for wheel tagging to work.
    pub(crate) fn placeholder(major: usize, minor: usize, target: &Target) -> Self {
        PythonInterpreter {
            abi: TargetPythonAbi {
                major,
                minor,
                interpreter_kind: InterpreterKind::CPython,
                abiflags: String::new(),
                ext_suffix: if target.is_windows() {
                    ".pyd".to_string()
                } else {
                    String::new()
                },
                gil_disabled: false,
            },
            implementation_name: "cpython".to_string(),
            soabi: None,
            soabi_platform: None,
            lib_dir: None,
            probe: None,
        }
    }

    /// Checks whether the given command is a python interpreter and returns a
    /// [`PythonInterpreter`] if that is the case.
    ///
    /// The `bridge` parameter is used to skip the platform-system mismatch
    /// check for cffi bindings.
    pub fn check_executable(
        executable: impl AsRef<std::path::Path>,
        target: &Target,
        bridge: &crate::BridgeModel,
    ) -> Result<Option<Self>> {
        discovery::check_executable(executable, target, bridge)
    }

    /// Checks that given list of executables are all valid python interpreters,
    /// determines the abiflags and versions of those interpreters and
    /// returns them as [`PythonInterpreter`]s.
    pub fn check_executables(
        executables: &[PathBuf],
        target: &Target,
        bridge: &crate::BridgeModel,
    ) -> Result<Vec<Self>> {
        discovery::check_executables(executables, target, bridge)
    }

    /// Tries to find all installed python versions using the heuristic for the
    /// given platform.
    pub fn find_all(
        target: &Target,
        bridge: &crate::BridgeModel,
        requires_python: Option<&pep440_rs::VersionSpecifiers>,
    ) -> Result<Vec<Self>> {
        discovery::find_all(target, bridge, requires_python)
    }

    /// Look up Python interpreters for a given target from maturin's bundled
    /// sysconfig data.
    ///
    /// This does **not** discover interpreters on disk — it returns non-runnable
    /// `PythonInterpreter` values constructed from bundled sysconfig metadata.
    pub fn lookup_target(
        target: &Target,
        requires_python: Option<&pep440_rs::VersionSpecifiers>,
        bridge: Option<&crate::BridgeModel>,
    ) -> Vec<Self> {
        discovery::lookup_target(target, requires_python, bridge)
    }

    /// Run a python script using this Python interpreter.
    pub fn run_script(&self, script: &str) -> Result<String> {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let Some(executable) = self.executable() else {
            bail!("This {} isn't runnable", self);
        };
        let out = Command::new(executable)
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .and_then(|mut child| {
                child
                    .stdin
                    .as_mut()
                    .expect("piped stdin")
                    .write_all(script.as_bytes())?;
                child.wait_with_output()
            });

        match out {
            Err(err) => {
                if err.kind() == std::io::ErrorKind::NotFound {
                    bail!(
                        "Could not find any interpreter at {}, \
                         are you sure you have Python installed on your PATH?",
                        executable.display()
                    );
                } else {
                    bail!(
                        "Failed to run the Python interpreter at {}: {}",
                        executable.display(),
                        err
                    );
                }
            }
            Ok(ok) if !ok.status.success() => bail!("Python script failed"),
            Ok(ok) => Ok(String::from_utf8(ok.stdout)?),
        }
    }

    /// Whether this Python interpreter support portable manylinux/musllinux wheels
    ///
    /// Returns `true` if we can not decide
    pub fn support_portable_wheels(&self) -> bool {
        let Some(executable) = self.executable() else {
            return true;
        };
        let out = std::process::Command::new(executable)
            .args([
                "-m",
                "pip",
                "debug",
                "--verbose",
                "--disable-pip-version-check",
            ])
            .output();

        match out {
            Err(_) => true,
            Ok(ok) if !ok.status.success() => true,
            Ok(ok) => {
                if let Ok(stdout) = String::from_utf8(ok.stdout) {
                    stdout.contains("manylinux") || stdout.contains("musllinux")
                } else {
                    true
                }
            }
        }
    }

    /// An opaque fingerprint of this Python interpreter's version and ABI.
    /// Used to trigger rebuilds for `pyo3` when the Python interpreter changes.
    pub fn environment_signature(&self, target: &Target) -> String {
        format!(
            "{}-{}.{}{}-{}bit",
            self.implementation_name,
            self.major,
            self.minor,
            self.abiflags,
            target.pointer_width()
        )
    }

    /// Returns the site-packages directory inside a venv e.g.
    /// {venv_base}/lib/python{x}.{y} on unix or {venv_base}/Lib on window
    pub fn get_venv_site_package(&self, venv_base: impl AsRef<Path>, target: &Target) -> PathBuf {
        if target.is_unix() {
            match self.interpreter_kind {
                InterpreterKind::CPython | InterpreterKind::GraalPy => {
                    let python_dir = format!("python{}.{}", self.major, self.minor);
                    venv_base
                        .as_ref()
                        .join("lib")
                        .join(python_dir)
                        .join("site-packages")
                }
                InterpreterKind::PyPy => venv_base.as_ref().join("site-packages"),
            }
        } else {
            venv_base.as_ref().join("Lib").join("site-packages")
        }
    }
}

impl fmt::Display for PythonInterpreter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(executable) = self.executable() {
            write!(
                f,
                "{} {}.{}{} at {}",
                self.abi.interpreter_kind,
                self.abi.major,
                self.abi.minor,
                self.abi.abiflags,
                executable.display()
            )
        } else {
            write!(
                f,
                "{} {}.{}{}",
                self.abi.interpreter_kind, self.abi.major, self.abi.minor, self.abi.abiflags,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interpreter(
        kind: InterpreterKind,
        minor: usize,
        abiflags: &str,
        gil_disabled: bool,
    ) -> PythonInterpreter {
        PythonInterpreter {
            abi: TargetPythonAbi {
                major: 3,
                minor,
                interpreter_kind: kind,
                abiflags: abiflags.to_string(),
                ext_suffix: String::new(),
                gil_disabled,
            },
            implementation_name: kind.to_string().to_ascii_lowercase(),
            soabi: None,
            soabi_platform: None,
            lib_dir: None,
            probe: None,
        }
    }

    fn probe(executable: &str, platform: Option<&str>) -> InterpreterProbe {
        InterpreterProbe {
            executable: PathBuf::from(executable),
            platform: platform.map(str::to_string),
            is_prerelease: false,
        }
    }

    fn windows_interpreter(
        platform: &str,
        minor: usize,
        abiflags: &str,
        gil_disabled: bool,
    ) -> PythonInterpreter {
        let mut interpreter = interpreter(InterpreterKind::CPython, minor, abiflags, gil_disabled);
        // Keep EXT_SUFFIX and SOABI identical so sysconfig.get_platform() is
        // the only source of MinGW identity exercised by these tests.
        interpreter.abi.ext_suffix = ".pyd".to_string();
        interpreter.probe = Some(probe("python", Some(platform)));
        interpreter
    }

    #[test]
    fn pyo3_config_file_windows_mingw_abi3_lib_name() {
        let target = target_with_cross("x86_64-pc-windows-gnu", false);
        let interpreter = windows_interpreter("mingw_x86_64_msvcrt_gnu", 14, "", false);

        let config_file = interpreter.pyo3_config_file_with_platform(
            &target,
            Some(StableAbi::from_abi3_version(3, 10)),
            true,
        );

        assert!(
            config_file
                .lines()
                .any(|line| line == "lib_name=libpython3"),
            "MinGW abi3 config did not select libpython3:\n{config_file}"
        );
    }

    #[test]
    fn pyo3_config_file_windows_mingw_abi3t_lib_name() {
        let target = target_with_cross("x86_64-pc-windows-gnu", false);
        let interpreter = windows_interpreter("mingw_x86_64_msvcrt_gnu", 15, "t", true);

        let config_file = interpreter.pyo3_config_file_with_platform(
            &target,
            Some(StableAbi::from_abi3t_version(3, 15)),
            true,
        );

        assert!(
            config_file
                .lines()
                .any(|line| line == "lib_name=libpython3t"),
            "MinGW abi3t config did not select libpython3t:\n{config_file}"
        );
    }

    #[test]
    fn pyo3_config_file_windows_mingw_ignored_when_cross_compiling() {
        let target = target_with_cross("aarch64-pc-windows-gnullvm", true);
        let interpreter = windows_interpreter("mingw_x86_64_msvcrt_gnu", 14, "", false);

        let config_file = interpreter.pyo3_config_file_with_platform(
            &target,
            Some(StableAbi::from_abi3_version(3, 10)),
            true,
        );

        assert!(
            !config_file
                .lines()
                .any(|line| line == "lib_name=libpython3"),
            "cross-compiling Windows GNU unexpectedly used host MinGW probe.platform:\n{config_file}"
        );
    }

    #[test]
    fn pyo3_config_file_windows_non_mingw_control() {
        let target = target_with_cross("x86_64-pc-windows-gnu", false);
        let interpreter = windows_interpreter("win_amd64", 14, "", false);

        let config_file = interpreter.pyo3_config_file_with_platform(
            &target,
            Some(StableAbi::from_abi3_version(3, 10)),
            true,
        );

        assert!(
            !config_file
                .lines()
                .any(|line| line.starts_with("lib_name=")),
            "non-MinGW Windows config unexpectedly selected a library name:\n{config_file}"
        );
    }

    #[test]
    fn pyo3_config_file_lib_dir_guarded_by_target() {
        let mut interp = interpreter(InterpreterKind::CPython, 13, "", false);
        interp.lib_dir = Some("/host/lib".into());

        // Non-libpython target (Linux) and cross-compiling Android must not emit lib_dir.
        let linux = target_with_cross("x86_64-unknown-linux-gnu", false);
        let linux_cfg = interp.pyo3_config_file_with_platform(
            &linux,
            Some(StableAbi::from_abi3_version(3, 9)),
            true,
        );
        assert!(
            !linux_cfg.lines().any(|line| line.starts_with("lib_dir=")),
            "Linux config unexpectedly emitted lib_dir:\n{linux_cfg}"
        );

        let cross_android = target_with_cross("aarch64-linux-android", true);
        let cross_android_cfg = interp.pyo3_config_file_with_platform(
            &cross_android,
            Some(StableAbi::from_abi3_version(3, 9)),
            true,
        );
        assert!(
            !cross_android_cfg
                .lines()
                .any(|line| line.starts_with("lib_dir=")),
            "cross Android config unexpectedly emitted lib_dir:\n{cross_android_cfg}"
        );

        // Native Android does link libpython from LIBDIR.
        let native_android = target_with_cross("aarch64-linux-android", false);
        let native_android_cfg = interp.pyo3_config_file_with_platform(
            &native_android,
            Some(StableAbi::from_abi3_version(3, 9)),
            true,
        );
        assert!(
            native_android_cfg
                .lines()
                .any(|line| line == "lib_dir=/host/lib"),
            "native Android config did not emit lib_dir:\n{native_android_cfg}"
        );
    }

    #[test]
    fn from_config_graalpy_sets_graalpy_implementation_name() {
        assert_eq!(InterpreterKind::GraalPy.to_string(), "GraalVM");
        assert_eq!(InterpreterKind::GraalPy.implementation_name(), "graalpy");

        let target = target_with_cross("x86_64-unknown-linux-gnu", true);
        let abi = TargetPythonAbi::lookup_one(&target, InterpreterKind::GraalPy, (3, 11), "")
            .expect("bundled GraalPy 3.11 sysconfig");
        let interp = PythonInterpreter::from_config(abi);
        assert_eq!(interp.implementation_name, "graalpy");
        assert_eq!(interp.interpreter_kind, InterpreterKind::GraalPy);
    }

    #[test]
    fn pyo3_config_file_ios_abi3_lib_dir() {
        // Mirrors an iOS cross-venv created by cibuildwheel: the interpreter is
        // runnable and reports a LIBDIR containing `libpython3.13.dylib`, which
        // discovery keeps as the target's (see `discovery::target_lib_dir`).
        let target = Target::from_resolved_target_triple("aarch64-apple-ios-sim").unwrap();
        let mut interpreter = interpreter(InterpreterKind::CPython, 13, "", false);
        interpreter.probe = Some(probe("python3.13", Some("ios_arm64_iphonesimulator")));
        interpreter.lib_dir = Some("/path/to/Python.xcframework/ios-arm64-simulator/lib".into());

        let config_file = interpreter.pyo3_config_file_with_platform(
            &target,
            Some(StableAbi::from_abi3_version(3, 9)),
            true,
        );

        let lines: Vec<&str> = config_file.lines().collect();
        assert!(
            lines.contains(&"lib_name=python3.13"),
            "iOS abi3 config did not link the interpreter's libpython:\n{config_file}"
        );
        assert!(
            lines.contains(&"lib_dir=/path/to/Python.xcframework/ios-arm64-simulator/lib"),
            "iOS abi3 config did not include the interpreter's LIBDIR:\n{config_file}"
        );
    }

    #[test]
    fn environment_signature_includes_abiflags() {
        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        for flags in ["", "d", "t", "td"] {
            let interp = interpreter(InterpreterKind::CPython, 14, flags, flags.contains('t'));
            assert_eq!(
                interp.environment_signature(&target),
                format!("cpython-3.14{flags}-64bit")
            );
        }
    }

    #[test]
    fn environment_signature_uses_target_pointer_width() {
        let target = Target::from_resolved_target_triple("armv7-unknown-linux-gnueabihf").unwrap();
        let interp = interpreter(InterpreterKind::CPython, 14, "", false);
        assert_eq!(interp.environment_signature(&target), "cpython-3.14-32bit");
    }

    #[test]
    fn uv_python_arg_runnable_uses_executable() {
        let mut interp = interpreter(InterpreterKind::CPython, 10, "", false);
        interp.probe = Some(probe("/usr/bin/python3.10", None));
        assert_eq!(
            interp.as_uv_python_arg(),
            Cow::Borrowed(OsStr::new("/usr/bin/python3.10"))
        );
    }

    #[test]
    fn uv_python_arg_runnable_but_empty_executable_falls_back() {
        let mut interp = interpreter(InterpreterKind::CPython, 10, "", false);
        interp.probe = Some(probe("", None));
        assert_eq!(interp.as_uv_python_arg(), OsStr::new("cpython@3.10+gil"));
    }

    #[test]
    fn uv_python_arg_cpython_requests_gil() {
        let interp = interpreter(InterpreterKind::CPython, 14, "", false);
        assert_eq!(interp.as_uv_python_arg(), OsStr::new("cpython@3.14+gil"));
    }

    #[test]
    fn uv_python_arg_free_threaded_uses_abiflags() {
        let interp = interpreter(InterpreterKind::CPython, 14, "t", true);
        assert_eq!(interp.as_uv_python_arg(), OsStr::new("cpython@3.14t"));
    }

    #[test]
    fn uv_python_arg_debug_keeps_abiflags_and_gil() {
        let interp = interpreter(InterpreterKind::CPython, 13, "d", false);
        assert_eq!(interp.as_uv_python_arg(), OsStr::new("cpython@3.13d+gil"));
    }

    #[test]
    fn uv_python_arg_pypy_omits_gil() {
        let interp = interpreter(InterpreterKind::PyPy, 10, "", false);
        assert_eq!(interp.as_uv_python_arg(), OsStr::new("pypy@3.10"));
    }

    #[test]
    fn uv_python_arg_graalpy_omits_gil() {
        let interp = interpreter(InterpreterKind::GraalPy, 11, "", false);
        assert_eq!(interp.as_uv_python_arg(), OsStr::new("graalpy@3.11"));
    }

    fn target_with_cross(triple: &str, cross_compiling: bool) -> Target {
        let mut target = Target::from_resolved_target_triple(triple).unwrap();
        target.set_cross_compiling(cross_compiling);
        target
    }

    fn interp_with_soabi(target: &Target, soabi_platform: &str) -> PythonInterpreter {
        let mut interpreter = PythonInterpreter::placeholder(3, 15, target);
        interpreter.soabi_platform = Some(soabi_platform.to_string());
        interpreter
    }

    #[test]
    fn test_stable_abi_extension_suffix_before_315() {
        let linux = target_with_cross("x86_64-unknown-linux-gnu", false);
        let python = interp_with_soabi(&linux, "x86_64-linux-gnu");
        for kind in [StableAbiKind::Abi3, StableAbiKind::Abi3t] {
            for min_version in [(3, 8), (3, 14)] {
                assert_eq!(
                    stable_abi_extension_suffix(&linux, kind, min_version, Some(&python)),
                    format!(".{kind}.so")
                );
            }
        }
        let cygwin = target_with_cross("x86_64-pc-cygwin", true);
        assert_eq!(
            stable_abi_extension_suffix(&cygwin, StableAbiKind::Abi3, (3, 15), None),
            ".abi3.dll"
        );
    }

    #[test]
    fn test_stable_abi_extension_suffix_inferred() {
        let cases = [
            ("x86_64-unknown-linux-gnu", ".abi3-x86_64-linux-gnu.so"),
            ("aarch64-unknown-linux-gnu", ".abi3-aarch64-linux-gnu.so"),
            ("i686-unknown-linux-gnu", ".abi3-i386-linux-gnu.so"),
            ("x86_64-unknown-linux-musl", ".abi3-x86_64-linux-musl.so"),
            (
                "armv7-unknown-linux-gnueabihf",
                ".abi3-arm-linux-gnueabihf.so",
            ),
            ("aarch64-linux-android", ".abi3-aarch64-linux-android.so"),
            ("x86_64-apple-darwin", ".abi3-darwin.so"),
            ("aarch64-apple-ios", ".abi3.so"),
        ];
        for (triple, expected) in cases {
            let target = target_with_cross(triple, true);
            assert_eq!(
                stable_abi_extension_suffix(&target, StableAbiKind::Abi3, (3, 15), None),
                expected,
                "{triple}"
            );
        }
        let linux = target_with_cross("x86_64-unknown-linux-gnu", true);
        assert_eq!(
            stable_abi_extension_suffix(&linux, StableAbiKind::Abi3t, (3, 15), None),
            ".abi3t-x86_64-linux-gnu.so"
        );
    }

    #[test]
    fn test_stable_abi_extension_suffix_from_interpreter() {
        // Native build: trust the interpreter's SOABI_PLATFORM
        let native = target_with_cross("x86_64-unknown-linux-gnu", false);
        let python = interp_with_soabi(&native, "x86_64-custom-linux-gnu");
        assert_eq!(
            stable_abi_extension_suffix(&native, StableAbiKind::Abi3, (3, 15), Some(&python)),
            ".abi3-x86_64-custom-linux-gnu.so"
        );

        // Cross compiling with a target sysconfig: trust it too
        let cross = target_with_cross("aarch64-unknown-linux-gnu", true);
        let sysconfig = interp_with_soabi(&cross, "aarch64-custom-linux-gnu");
        assert_eq!(
            stable_abi_extension_suffix(&cross, StableAbiKind::Abi3, (3, 15), Some(&sysconfig)),
            ".abi3-aarch64-custom-linux-gnu.so"
        );

        // Cross compiling with a host interpreter: discovery drops its
        // SOABI_PLATFORM, so the target's is inferred
        let mut host = interp_with_soabi(&cross, "darwin");
        host.soabi_platform = None;
        host.probe = Some(probe("python3.15", Some("macosx_11_0_arm64")));
        assert_eq!(
            stable_abi_extension_suffix(&cross, StableAbiKind::Abi3, (3, 15), Some(&host)),
            ".abi3-aarch64-linux-gnu.so"
        );
        assert_eq!(
            stable_abi_extension_suffix(&cross, StableAbiKind::Abi3t, (3, 15), Some(&host)),
            ".abi3t-aarch64-linux-gnu.so"
        );
    }

    #[test]
    fn test_get_wheel_tag_ignores_host_probe_platform_when_cross_compiling() {
        let win_cross = target_with_cross("x86_64-pc-windows-msvc", true);
        let mut host_linux = PythonInterpreter::placeholder(3, 12, &win_cross);
        host_linux.probe = Some(probe("/usr/bin/python3", Some("linux_x86_64")));
        let tag = host_linux
            .get_wheel_tag(&win_cross, &[], || {
                Ok(BTreeSet::from_iter(["win_amd64".to_string()]))
            })
            .unwrap();
        assert_eq!(tag.to_string(), "cp312-cp312-win_amd64");

        let linux_cross = target_with_cross("aarch64-unknown-linux-gnu", true);
        let mut host_linux = PythonInterpreter::placeholder(3, 12, &linux_cross);
        host_linux.probe = Some(probe("/usr/bin/python3", Some("linux_x86_64")));
        let tag = host_linux
            .get_wheel_tag(&linux_cross, &[PlatformTag::Linux], || {
                Ok(BTreeSet::from_iter(["linux_aarch64".to_string()]))
            })
            .unwrap();
        assert_eq!(tag.to_string(), "cp312-cp312-linux_aarch64");
    }

    #[test]
    fn test_get_wheel_tag_pypy_graalpy_hurd_and_windows_freethreaded() {
        let linux = target_with_cross("x86_64-unknown-linux-gnu", true);

        // PyPy 3.11 & 3.12 with manylinux tag passthrough
        for (minor, ext_suffix, expected) in [
            (
                11,
                ".pypy311-pp73-x86_64-linux-gnu.so",
                "pp311-pypy311_pp73-manylinux_2_17_x86_64",
            ),
            (
                12,
                ".pypy312-pp80-x86_64-linux-gnu.so",
                "pp312-pypy312_pp80-manylinux_2_17_x86_64",
            ),
        ] {
            let mut pypy = PythonInterpreter::placeholder(3, minor, &linux);
            pypy.abi.interpreter_kind = InterpreterKind::PyPy;
            pypy.implementation_name = "pypy".to_string();
            pypy.abi.ext_suffix = ext_suffix.to_string();
            let tag = pypy
                .get_wheel_tag(&linux, &[PlatformTag::manylinux2014()], || {
                    Ok(BTreeSet::from(["manylinux_2_17_x86_64".to_string()]))
                })
                .unwrap();
            assert_eq!(tag.to_string(), expected);
        }
        let mut bad_pypy = PythonInterpreter::placeholder(3, 11, &linux);
        bad_pypy.abi.interpreter_kind = InterpreterKind::PyPy;
        bad_pypy.abi.ext_suffix = ".so".to_string();
        assert!(
            bad_pypy
                .get_wheel_tag(&linux, &[], || Ok(BTreeSet::from([
                    "linux_x86_64".to_string()
                ])))
                .is_err()
        );

        // GraalPy uses resolved platform tag
        let mut graalpy = PythonInterpreter::placeholder(3, 10, &linux);
        graalpy.abi.interpreter_kind = InterpreterKind::GraalPy;
        graalpy.implementation_name = "graalpy".to_string();
        graalpy.abi.ext_suffix = ".graalpy231-310-native-x86_64-linux.so".to_string();
        let tag = graalpy
            .get_wheel_tag(&linux, &[PlatformTag::manylinux2014()], || {
                Ok(BTreeSet::from(["manylinux2014_x86_64".to_string()]))
            })
            .unwrap();
        assert_eq!(
            tag.to_string(),
            "graalpy310-graalpy231_310_native-manylinux2014_x86_64"
        );
        graalpy.abi.ext_suffix = ".so".to_string();
        assert!(
            graalpy
                .get_wheel_tag(&linux, &[], || Ok(BTreeSet::from([
                    "linux_x86_64".to_string()
                ])))
                .is_err()
        );

        // GNU/Hurd uses resolve_platform (not probe.platform)
        let hurd = target_with_cross("x86_64-unknown-hurd-gnu", false);
        let mut hurd_interp = PythonInterpreter::placeholder(3, 12, &hurd);
        hurd_interp.probe = Some(probe("/usr/bin/python3.12", Some("gnu_0_9_x86_64")));
        let tag = hurd_interp
            .get_wheel_tag(&hurd, &[], || {
                Ok(BTreeSet::from(["gnu_x86_64".to_string()]))
            })
            .unwrap();
        assert_eq!(tag.to_string(), "cp312-cp312-gnu_x86_64");

        // Native Cygwin uses sysconfig.get_platform(), the only tag Cygwin's pip
        // accepts; it includes the runtime release on upstream Cygwin (#3375)
        let cygwin = target_with_cross("x86_64-pc-cygwin", false);
        let mut cygwin_interp = PythonInterpreter::placeholder(3, 12, &cygwin);
        cygwin_interp.probe = Some(probe("/usr/bin/python3.12", Some("cygwin_3_6_12_x86_64")));
        let tag = cygwin_interp
            .get_wheel_tag(&cygwin, &[], || {
                Ok(BTreeSet::from(["cygwin_x86_64".to_string()]))
            })
            .unwrap();
        assert_eq!(tag.to_string(), "cp312-cp312-cygwin_3_6_12_x86_64");

        // Windows free-threaded CPython 3.14t preserves abiflags in wheel tag
        let win = target_with_cross("x86_64-pc-windows-msvc", true);
        let mut win_ft = PythonInterpreter::placeholder(3, 14, &win);
        win_ft.abi.abiflags = "t".to_string();
        win_ft.abi.gil_disabled = true;
        let tag = win_ft
            .get_wheel_tag(&win, &[], || Ok(BTreeSet::from(["win_amd64".to_string()])))
            .unwrap();
        assert_eq!(tag.to_string(), "cp314-cp314t-win_amd64");
    }
}
