use super::{
    FREE_THREADED_MINIMUM_PYTHON_MINOR, InterpreterKind, MAXIMUM_PYPY_MINOR, MAXIMUM_PYTHON_MINOR,
    MINIMUM_PYPY_MINOR, MINIMUM_PYTHON_MINOR, abiflags::validate_abiflags,
};
use crate::{StableAbi, StableAbiKind, Target};
use crate::{
    python_interpreter::abiflags::default_abiflags,
    target::{Arch, Os},
};
use anyhow::{Context, Result, ensure, format_err};
use fs_err as fs;
use serde::Deserialize;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader};
use std::path::Path;

/// PyPy's ABI tag for a Python version.
/// PyPy 3.12 was first released with PyPy 8.0, older versions with PyPy 7.3.
fn pypy_abi_tag(minor: usize) -> &'static str {
    if minor >= 12 { "pp80" } else { "pp73" }
}

fn graalpy_version_for_python_version(major: usize, minor: usize) -> Option<(usize, usize)> {
    match (major, minor) {
        (3, 10) => Some((24, 0)),
        (3, 11) => Some((24, 2)),
        (3, 12) => Some((25, 0)),
        (3, 13) => Some((25, 3)),
        (_, _) => None,
    }
}

/// Some of the sysconfigdata of Python interpreter we care about
#[derive(Debug, Clone, Deserialize, Eq, PartialEq)]
pub struct InterpreterConfig {
    /// Python's major version
    pub major: usize,
    /// Python's minor version
    pub minor: usize,
    /// cpython, pypy, or graalpy
    #[serde(rename = "interpreter")]
    pub interpreter_kind: InterpreterKind,
    /// Normalized Python ABI flags, e.g. "m" for Python 3.7, "d" for debug builds,
    /// and "t" for free-threaded builds. Empty for PyPy and GraalPy.
    pub abiflags: String,
    /// Suffix to use for extension modules as given by sysconfig.
    pub ext_suffix: String,
    /// Pointer width
    pub pointer_width: Option<usize>,
    /// Is GIL disabled, i.e. free-threaded build
    pub gil_disabled: bool,
}

impl InterpreterConfig {
    /// Derive SOABI from an extension suffix.
    ///
    /// For example, `.cpython-314-x86_64-linux-gnu.so` becomes
    /// `cpython-314-x86_64-linux-gnu`.
    pub fn soabi_from_ext_suffix(ext_suffix: &str) -> Option<String> {
        let s = ext_suffix.strip_prefix('.')?;
        let s = s
            .strip_suffix(".so")
            .or_else(|| s.strip_suffix(".pyd"))
            .unwrap_or(s);
        if s.is_empty() {
            None
        } else {
            Some(s.to_string())
        }
    }

    /// Lookup a wellknown sysconfig for a given Python interpreter
    pub fn lookup_one(
        target: &Target,
        python_impl: InterpreterKind,
        python_version: (usize, usize),
        abiflags: &str,
    ) -> Option<Self> {
        use InterpreterKind::*;

        let (major, minor) = python_version;
        if major < 3 {
            // Python 2 is not supported
            return None;
        }
        let python_ext_arch = target.get_python_ext_arch(python_impl);
        let target_env = target.get_python_target_env(python_impl, python_version);
        let gil_disabled = abiflags.contains('t');
        if gil_disabled && (python_impl != CPython || python_version < (3, 13)) {
            return None;
        }
        match (target.target_os(), python_impl) {
            (Os::Linux, CPython) => {
                let abiflags = if python_version < (3, 8) {
                    format!("{}m", abiflags.trim_end_matches('m'))
                } else {
                    abiflags.to_string()
                };
                let ldversion = format!("{major}{minor}{abiflags}");
                let ext_suffix =
                    format!(".cpython-{ldversion}-{python_ext_arch}-linux-{target_env}.so");
                Some(Self {
                    major,
                    minor,
                    interpreter_kind: CPython,
                    abiflags,
                    ext_suffix,
                    pointer_width: Some(target.pointer_width()),
                    gil_disabled,
                })
            }
            (Os::Linux, PyPy) => {
                let abi_tag = format!("pypy{major}{minor}-{}", pypy_abi_tag(minor));
                let ext_suffix = format!(".{abi_tag}-{python_ext_arch}-linux-{target_env}.so");
                Some(Self {
                    major,
                    minor,
                    interpreter_kind: PyPy,
                    abiflags: String::new(),
                    ext_suffix,
                    pointer_width: Some(target.pointer_width()),
                    gil_disabled,
                })
            }
            (Os::Linux, GraalPy) => {
                let (graalpy_major, graalpy_minor) =
                    graalpy_version_for_python_version(major, minor)?;
                let ext_suffix = format!(
                    ".graalpy{graalpy_major}{graalpy_minor}-{major}{minor}-native-{python_ext_arch}-linux.so"
                );
                Some(Self {
                    major,
                    minor,
                    interpreter_kind: GraalPy,
                    abiflags: String::new(),
                    ext_suffix,
                    pointer_width: Some(target.pointer_width()),
                    gil_disabled,
                })
            }
            (Os::Macos, CPython) => {
                let abiflags = if python_version < (3, 8) {
                    format!("{}m", abiflags.trim_end_matches('m'))
                } else {
                    abiflags.to_string()
                };
                let ldversion = format!("{major}{minor}{abiflags}");
                let ext_suffix = format!(".cpython-{ldversion}-darwin.so");
                Some(Self {
                    major,
                    minor,
                    interpreter_kind: CPython,
                    abiflags,
                    ext_suffix,
                    pointer_width: Some(target.pointer_width()),
                    gil_disabled,
                })
            }
            (Os::Macos, PyPy) => {
                let ext_suffix = format!(".pypy{major}{minor}-{}-darwin.so", pypy_abi_tag(minor));
                Some(Self {
                    major,
                    minor,
                    interpreter_kind: PyPy,
                    abiflags: String::new(),
                    ext_suffix,
                    pointer_width: Some(target.pointer_width()),
                    gil_disabled,
                })
            }
            (Os::Macos, GraalPy) => {
                let (graalpy_major, graalpy_minor) =
                    graalpy_version_for_python_version(major, minor)?;
                let ext_suffix = format!(
                    ".graalpy{graalpy_major}{graalpy_minor}-{major}{minor}-native-{python_ext_arch}-darwin.so"
                );
                Some(Self {
                    major,
                    minor,
                    interpreter_kind: GraalPy,
                    abiflags: String::new(),
                    ext_suffix,
                    pointer_width: Some(target.pointer_width()),
                    gil_disabled,
                })
            }
            (Os::Windows, CPython) => {
                let abiflags = if python_version < (3, 8) {
                    format!("{}m", abiflags.trim_end_matches('m'))
                } else {
                    abiflags.to_string()
                };
                let ext_suffix = if python_version < (3, 8) {
                    ".pyd".to_string()
                } else {
                    let platform = match target.target_arch() {
                        Arch::Aarch64 => "win_arm64",
                        Arch::X86 => "win32",
                        Arch::X86_64 => "win_amd64",
                        _ => return None,
                    };
                    format!(".cp{major}{minor}{abiflags}-{platform}.pyd")
                };
                Some(Self {
                    major,
                    minor,
                    interpreter_kind: CPython,
                    abiflags,
                    ext_suffix,
                    pointer_width: Some(target.pointer_width()),
                    gil_disabled,
                })
            }
            (Os::Windows, PyPy) => {
                if target.target_arch() != Arch::X86_64 {
                    // PyPy on Windows only supports x86_64
                    return None;
                }
                let ext_suffix =
                    format!(".pypy{major}{minor}-{}-win_amd64.pyd", pypy_abi_tag(minor));
                Some(Self {
                    major,
                    minor,
                    interpreter_kind: PyPy,
                    abiflags: String::new(),
                    ext_suffix,
                    pointer_width: Some(target.pointer_width()),
                    gil_disabled,
                })
            }
            (Os::FreeBsd, CPython) => {
                let (abiflags, ext_suffix) = if python_version < (3, 8) {
                    (
                        format!("{}m", abiflags.trim_end_matches('m')),
                        ".so".to_string(),
                    )
                } else {
                    (
                        abiflags.to_string(),
                        format!(".cpython-{major}{minor}{abiflags}.so"),
                    )
                };
                Some(Self {
                    major,
                    minor,
                    interpreter_kind: CPython,
                    abiflags,
                    ext_suffix,
                    pointer_width: Some(target.pointer_width()),
                    gil_disabled,
                })
            }
            (Os::NetBsd, CPython) => {
                let ext_suffix = ".so".to_string();
                Some(Self {
                    major,
                    minor,
                    interpreter_kind: CPython,
                    abiflags: abiflags.to_string(),
                    ext_suffix,
                    pointer_width: Some(target.pointer_width()),
                    gil_disabled,
                })
            }
            (Os::OpenBsd, CPython) => {
                let ldversion = format!("{major}{minor}");
                let ext_suffix = format!(".cpython-{ldversion}{abiflags}.so");
                Some(Self {
                    major,
                    minor,
                    interpreter_kind: CPython,
                    abiflags: abiflags.to_string(),
                    ext_suffix,
                    pointer_width: Some(target.pointer_width()),
                    gil_disabled,
                })
            }
            (Os::Emscripten, CPython) => {
                let ldversion = format!("{major}{minor}");
                let ext_suffix =
                    format!(".cpython-{ldversion}{abiflags}-{python_ext_arch}-emscripten.so");
                Some(Self {
                    major,
                    minor,
                    interpreter_kind: CPython,
                    abiflags: abiflags.to_string(),
                    ext_suffix,
                    pointer_width: Some(target.pointer_width()),
                    gil_disabled,
                })
            }
            (_, _) => None,
        }
    }

    /// Lookup wellknown sysconfigs for a given target
    pub fn lookup_target(target: &Target) -> Vec<Self> {
        let mut configs = Vec::new();
        for (python_impl, min_minor_ver, max_minor_ver) in [
            (
                InterpreterKind::CPython,
                MINIMUM_PYTHON_MINOR,
                MAXIMUM_PYTHON_MINOR,
            ),
            (
                InterpreterKind::PyPy,
                MINIMUM_PYPY_MINOR,
                MAXIMUM_PYPY_MINOR,
            ),
        ] {
            for minor in min_minor_ver..=max_minor_ver {
                if let Some(config) = Self::lookup_one(target, python_impl, (3, minor), "") {
                    configs.push(config);
                }
            }
            for minor in FREE_THREADED_MINIMUM_PYTHON_MINOR..=max_minor_ver {
                if let Some(config) = Self::lookup_one(target, python_impl, (3, minor), "t") {
                    configs.push(config);
                }
            }
        }
        configs
    }

    /// Construct a new InterpreterConfig from a pyo3 config file
    pub fn from_pyo3_config(config_file: &Path, target: &Target) -> Result<Self> {
        let config_file = fs::File::open(config_file)?;
        let reader = BufReader::new(config_file);
        let lines = reader.lines();

        macro_rules! parse_value {
            ($variable:ident, $value:ident) => {
                $variable = Some($value.trim().parse().context(format!(
                    concat!(
                        "failed to parse ",
                        stringify!($variable),
                        " from config value '{}'"
                    ),
                    $value
                ))?)
            };
        }

        let mut implementation = None;
        let mut version = None;
        let mut abiflags: Option<String> = None;
        let mut ext_suffix = None;
        let mut abi_tag = None;
        let mut pointer_width = None;
        let mut build_flags: Option<String> = None;

        for (i, line) in lines.enumerate() {
            let line = line.context("failed to read line from config")?;
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let (key, value) = trimmed
                .split_once('=')
                .with_context(|| format!("expected key=value pair on line {}", i + 1))?;
            match key {
                "implementation" => parse_value!(implementation, value),
                "version" => parse_value!(version, value),
                "abiflags" => parse_value!(abiflags, value),
                "ext_suffix" => parse_value!(ext_suffix, value),
                "abi_tag" => parse_value!(abi_tag, value),
                "pointer_width" => parse_value!(pointer_width, value),
                "build_flags" => parse_value!(build_flags, value),
                _ => continue,
            }
        }
        let version: String = version.context("missing value for version")?;
        let (ver_major, ver_minor) = version
            .split_once('.')
            .context("Invalid python interpreter version")?;
        let major = ver_major.parse::<usize>().with_context(|| {
            format!("Invalid python interpreter major version '{ver_major}', expect a digit")
        })?;
        let minor = ver_minor.parse::<usize>().with_context(|| {
            format!("Invalid python interpreter minor version '{ver_minor}', expect a digit")
        })?;
        let implementation = implementation.unwrap_or_else(|| "cpython".to_string());
        let interpreter_kind = implementation.parse().map_err(|e| format_err!("{}", e))?;
        let known_flags = build_flags.map(|flags| {
            let gil_disabled = flags
                .split(',')
                .any(|flag| flag.trim() == "Py_GIL_DISABLED");
            let debug = flags.split(',').any(|flag| flag.trim() == "Py_DEBUG");
            (gil_disabled, debug)
        });
        let abiflags = if let Some(abiflags) = abiflags {
            if let Some((gil_disabled, debug)) = known_flags {
                // `gil_disabled` and `debug` are derived from
                validate_abiflags(&abiflags, gil_disabled, debug)?;
            }
            abiflags
        } else {
            let (gil_disabled, debug) = known_flags.unwrap_or((false, false));
            default_abiflags(minor, gil_disabled, debug)
        };
        if interpreter_kind == InterpreterKind::CPython {
            ensure!(
                !abiflags.contains('t') || (major, minor) >= (3, 13),
                "Free-threaded ABI flags require Python 3.13 or later"
            );
            ensure!(
                abiflags.contains('m') == ((major, minor) < (3, 8)),
                "ABI flag 'm' is required before Python 3.8 and unsupported thereafter"
            );
        } else {
            ensure!(
                abiflags.is_empty(),
                "ABI flags are unsupported for {interpreter_kind}"
            );
        }
        let gil_disabled = abiflags.contains('t');
        let abi_tag = match interpreter_kind {
            InterpreterKind::CPython => {
                abi_tag.unwrap_or_else(|| format!("{major}{minor}{abiflags}"))
            }
            InterpreterKind::PyPy => abi_tag.unwrap_or_else(|| pypy_abi_tag(minor).to_string()),
            InterpreterKind::GraalPy => abi_tag.unwrap_or_else(|| {
                let (graalpy_major, graalpy_minor) =
                    graalpy_version_for_python_version(major, minor).unwrap_or((23, 0));
                format!("graalpy{graalpy_major}{graalpy_minor}_{major}{minor}_native")
            }),
        };
        let file_ext = if target.is_windows() { "pyd" } else { "so" };
        let ext_suffix = if target.is_macos() {
            match interpreter_kind {
                InterpreterKind::CPython => {
                    ext_suffix.unwrap_or_else(|| format!(".cpython-{abi_tag}-darwin.{file_ext}"))
                }
                InterpreterKind::PyPy => ext_suffix
                    .unwrap_or_else(|| format!(".pypy{major}{minor}-{abi_tag}-darwin.{file_ext}")),
                InterpreterKind::GraalPy => ext_suffix.unwrap_or_else(|| {
                    format!(
                        ".{}-{}-darwin.{file_ext}",
                        abi_tag.replace('_', "-"),
                        target.get_python_ext_arch(interpreter_kind),
                    )
                }),
            }
        } else if target.is_linux() || target.is_android() || target.is_hurd() {
            let target_env = target.get_python_target_env(interpreter_kind, (major, minor));
            match interpreter_kind {
                InterpreterKind::CPython => ext_suffix.unwrap_or_else(|| {
                    // Eg: .cpython-38-x86_64-linux-gnu.so
                    format!(
                        ".cpython-{}-{}-{}-{}.{}",
                        abi_tag,
                        target.get_python_ext_arch(interpreter_kind),
                        target.get_python_os(),
                        target_env,
                        file_ext,
                    )
                }),
                InterpreterKind::PyPy => ext_suffix.unwrap_or_else(|| {
                    // Eg: .pypy38-pp73-x86_64-linux-gnu.so
                    format!(
                        ".pypy{}{}-{}-{}-{}-{}.{}",
                        major,
                        minor,
                        abi_tag,
                        target.get_python_ext_arch(interpreter_kind),
                        target.get_python_os(),
                        target_env,
                        file_ext,
                    )
                }),
                InterpreterKind::GraalPy => ext_suffix.unwrap_or_else(|| {
                    // e.g. .graalpy230-310-native-x86_64-linux.so
                    format!(
                        ".{}-{}-{}.{}",
                        abi_tag.replace('_', "-"),
                        target.get_python_ext_arch(interpreter_kind),
                        target.get_python_os(),
                        file_ext,
                    )
                }),
            }
        } else if target.is_emscripten() && matches!(interpreter_kind, InterpreterKind::CPython) {
            ext_suffix.unwrap_or_else(|| {
                format!(
                    ".cpython-{}-{}-{}.{}",
                    abi_tag,
                    target.get_python_ext_arch(interpreter_kind),
                    target.get_python_os(),
                    file_ext
                )
            })
        } else {
            ext_suffix.context("missing value for ext_suffix")?
        };
        Ok(Self {
            major,
            minor,
            interpreter_kind,
            abiflags,
            ext_suffix,
            pointer_width,
            gil_disabled,
        })
    }

    /// Generate pyo3 config file content
    pub fn pyo3_config_file(
        &self,
        target: &Target,
        stable_abi: Option<StableAbi>,
        use_target_abi: bool,
    ) -> String {
        let build_flags = if self.gil_disabled {
            "Py_GIL_DISABLED"
        } else {
            ""
        };
        let stable_abi_min_version =
            stable_abi.and_then(|stable_abi| stable_abi.version.min_version());
        let (config_major, config_minor) =
            stable_abi_min_version.unwrap_or((self.major as u8, self.minor as u8));
        let mut content = if use_target_abi {
            let abi_kind = match stable_abi.map(|stable_abi| stable_abi.kind) {
                Some(StableAbiKind::Abi3) => "abi3",
                Some(StableAbiKind::Abi3t) => "abi3t",
                None if self.gil_disabled => "free_threaded",
                None => "gil_enabled",
            };
            let target_abi = format!(
                "{}-{}-{}.{}",
                self.interpreter_kind, abi_kind, config_major, config_minor
            );
            format!(
                r#"implementation={implementation}
version={major}.{minor}
target_abi={target_abi}
shared=true
build_flags={build_flags}
suppress_build_script_link_lines=false"#,
                implementation = self.interpreter_kind,
                major = config_major,
                minor = config_minor,
            )
        } else {
            format!(
                r#"implementation={implementation}
version={major}.{minor}
shared=true
abi3={use_stable_abi}
build_flags={build_flags}
suppress_build_script_link_lines=false"#,
                implementation = self.interpreter_kind,
                major = config_major,
                minor = config_minor,
                use_stable_abi = stable_abi.is_some(),
            )
        };
        // On Android, pyo3 forces linking libpython. When abi3 is enabled,
        // pyo3's fixup_for_abi3_version downgrades the version to the abi3
        // minimum (e.g. 3.7) and derives a wrong lib_name like "python3.7m".
        // Set lib_name explicitly so pyo3 uses the correct library.
        // For abi3, link against the unversioned libpython3.so (stable ABI).
        // For non-abi3, link against the version-specific libpython3.X.so.
        // See https://github.com/PyO3/pyo3/issues/5960
        // See https://github.com/python/cpython/issues/148544
        if target.is_android() && self.interpreter_kind == InterpreterKind::CPython {
            let lib_name = if stable_abi.is_some() {
                format!("python{}", self.major)
            } else {
                format!("python{}.{}{}", self.major, self.minor, self.abiflags)
            };
            write!(content, "\nlib_name={lib_name}").unwrap();
        }
        // On iOS and AIX, pyo3 also forces linking libpython, and has the same
        // problem with the abi3 minimum version. Neither platform ships an
        // unversioned stable ABI library (`libpython3.dylib` / `libpython3.so`)
        // — iOS only ships the version-specific `libpython3.X.dylib` (a symlink
        // into `Python.framework`) and AIX only ships `libpython3.X.so` — so we
        // always link against the version of the target interpreter.
        if (target.is_ios() || target.is_aix()) && self.interpreter_kind == InterpreterKind::CPython
        {
            write!(
                content,
                "\nlib_name=python{}.{}{}",
                self.major, self.minor, self.abiflags
            )
            .unwrap();
        }
        if let Some(pointer_width) = self.pointer_width {
            write!(content, "\npointer_width={pointer_width}").unwrap();
        }
        if let Ok(lib_dir) = std::env::var("PYO3_CROSS_LIB_DIR") {
            write!(content, "\nlib_dir={}", lib_dir).unwrap();
        }
        content
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use expect_test::expect;
    use pretty_assertions::assert_eq;

    #[test]
    fn test_from_pyo3_config_abiflags() {
        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        for (settings, flags) in [
            ("", ""),
            ("abiflags=\n", ""),
            ("abiflags=d\n", "d"),
            ("abiflags=td\n", "td"),
            ("build_flags=Py_GIL_DISABLED\n", "t"),
            ("abiflags=t\n", "t"),
            ("abiflags=td\nbuild_flags=Py_DEBUG,Py_GIL_DISABLED\n", "td"),
            ("build_flags=Py_DEBUG,Py_GIL_DISABLED\n", "td"),
            ("build_flags=Py_DEBUG\n", "d"),
        ] {
            let file = tempfile::NamedTempFile::new().unwrap();
            fs::write(file.path(), format!("version=3.14\n{settings}")).unwrap();
            dbg!(settings, flags);
            let config = InterpreterConfig::from_pyo3_config(file.path(), &target).unwrap();
            assert_eq!(config.abiflags, flags, "{settings}");
            assert_eq!(config.gil_disabled, flags.contains('t'));
            assert_eq!(
                config.ext_suffix,
                format!(".cpython-314{flags}-x86_64-linux-gnu.so")
            );
        }
        for settings in ["", "abiflags=dm\n"] {
            let file = tempfile::NamedTempFile::new().unwrap();
            fs::write(
                file.path(),
                format!("version=3.7\nbuild_flags=Py_DEBUG\n{settings}"),
            )
            .unwrap();
            let config = InterpreterConfig::from_pyo3_config(file.path(), &target).unwrap();
            assert_eq!(config.abiflags, "dm");
            assert_eq!(config.ext_suffix, ".cpython-37dm-x86_64-linux-gnu.so");
        }
        for settings in [
            "version=3.14\nabiflags=t\nbuild_flags=\n",
            "version=3.14\nabiflags=\nbuild_flags=Py_GIL_DISABLED\n",
            "version=3.14\nabiflags=d\nbuild_flags=Py_DEBUG,Py_GIL_DISABLED\n",
            "version=3.14\nabiflags=t\nbuild_flags=Py_DEBUG,Py_GIL_DISABLED\n",
            "version=3.14\nabiflags=d\nbuild_flags=\n",
            "version=3.14\nabiflags=m\n",
            "version=3.12\nabiflags=t\n",
            "version=3.7\nabiflags=\n",
            "version=3.7\nabiflags=d\n",
            "version=3.14\nimplementation=PyPy\nabiflags=t\n",
        ] {
            let file = tempfile::NamedTempFile::new().unwrap();
            fs::write(file.path(), settings).unwrap();
            assert!(
                InterpreterConfig::from_pyo3_config(file.path(), &target).is_err(),
                "{settings}"
            );
        }
    }

    #[test]
    fn test_well_known_sysconfigs_abiflags() {
        for triple in [
            "x86_64-unknown-linux-gnu",
            "x86_64-apple-darwin",
            "x86_64-pc-windows-msvc",
            "x86_64-unknown-freebsd",
            "x86_64-unknown-netbsd",
            "x86_64-unknown-openbsd",
            "wasm32-unknown-emscripten",
        ] {
            let target = Target::from_resolved_target_triple(triple).unwrap();
            for flags in ["", "d", "t", "td"] {
                let config = InterpreterConfig::lookup_one(
                    &target,
                    InterpreterKind::CPython,
                    (3, 14),
                    flags,
                )
                .unwrap();
                assert_eq!(config.abiflags, flags, "{triple}");
                assert_eq!(config.gil_disabled, flags.contains('t'), "{triple}");
            }
            assert!(
                InterpreterConfig::lookup_one(&target, InterpreterKind::PyPy, (3, 14), "t",)
                    .is_none()
            );
        }
    }

    #[test]
    fn test_well_known_sysconfigs_python_3_7_debug() {
        for triple in [
            "x86_64-unknown-linux-gnu",
            "x86_64-apple-darwin",
            "x86_64-pc-windows-msvc",
            "x86_64-unknown-freebsd",
        ] {
            let target = Target::from_resolved_target_triple(triple).unwrap();
            for flags in ["d", "dm"] {
                let config =
                    InterpreterConfig::lookup_one(&target, InterpreterKind::CPython, (3, 7), flags)
                        .unwrap();
                assert_eq!(config.abiflags, "dm", "{triple}");
                assert!(!config.gil_disabled);
            }
        }
    }

    #[test]
    fn test_well_known_sysconfigs_linux() {
        // CPython
        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cpython-310-x86_64-linux-gnu.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("i686-unknown-linux-gnu").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cpython-310-i386-linux-gnu.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("aarch64-unknown-linux-gnu").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cpython-310-aarch64-linux-gnu.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("armv7-unknown-linux-gnueabihf").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cpython-310-arm-linux-gnueabihf.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("arm-unknown-linux-gnueabihf").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cpython-310-arm-linux-gnueabihf.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("powerpc64le-unknown-linux-gnu").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(
            sysconfig.ext_suffix,
            ".cpython-310-powerpc64le-linux-gnu.so"
        );

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("powerpc-unknown-linux-gnu").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cpython-310-powerpc-linux-gnu.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("mips64-unknown-linux-gnu").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(
            sysconfig.ext_suffix,
            ".cpython-310-mips64-linux-gnuabi64.so"
        );

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("mips-unknown-linux-gnu").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cpython-310-mips-linux-gnu.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("s390x-unknown-linux-gnu").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cpython-310-s390x-linux-gnu.so");

        // PyPy
        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap(),
            InterpreterKind::PyPy,
            (3, 9),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.abiflags, "");
        assert_eq!(sysconfig.ext_suffix, ".pypy39-pp73-x86_64-linux-gnu.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap(),
            InterpreterKind::PyPy,
            (3, 12),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".pypy312-pp80-x86_64-linux-gnu.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("i686-unknown-linux-gnu").unwrap(),
            InterpreterKind::PyPy,
            (3, 9),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".pypy39-pp73-x86-linux-gnu.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("aarch64-unknown-linux-gnu").unwrap(),
            InterpreterKind::PyPy,
            (3, 9),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".pypy39-pp73-aarch64-linux-gnu.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("armv7-unknown-linux-gnueabihf").unwrap(),
            InterpreterKind::PyPy,
            (3, 9),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".pypy39-pp73-arm-linux-gnu.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("arm-unknown-linux-gnueabihf").unwrap(),
            InterpreterKind::PyPy,
            (3, 9),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".pypy39-pp73-arm-linux-gnu.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("powerpc64le-unknown-linux-gnu").unwrap(),
            InterpreterKind::PyPy,
            (3, 9),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".pypy39-pp73-ppc_64-linux-gnu.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("s390x-unknown-linux-gnu").unwrap(),
            InterpreterKind::PyPy,
            (3, 9),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".pypy39-pp73-s390x-linux-gnu.so");
    }

    #[test]
    fn test_well_known_sysconfigs_macos() {
        // CPython
        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("x86_64-apple-darwin").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cpython-310-darwin.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("aarch64-apple-darwin").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cpython-310-darwin.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("x86_64-apple-darwin").unwrap(),
            InterpreterKind::CPython,
            (3, 7),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.abiflags, "m");
        assert_eq!(sysconfig.ext_suffix, ".cpython-37m-darwin.so");

        // PyPy
        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("x86_64-apple-darwin").unwrap(),
            InterpreterKind::PyPy,
            (3, 9),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.abiflags, "");
        assert_eq!(sysconfig.ext_suffix, ".pypy39-pp73-darwin.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("aarch64-apple-darwin").unwrap(),
            InterpreterKind::PyPy,
            (3, 9),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".pypy39-pp73-darwin.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("aarch64-apple-darwin").unwrap(),
            InterpreterKind::PyPy,
            (3, 12),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".pypy312-pp80-darwin.so");
    }

    #[test]
    fn test_well_known_sysconfigs_windows() {
        // CPython
        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("x86_64-pc-windows-msvc").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cp310-win_amd64.pyd");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("i686-pc-windows-msvc").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cp310-win32.pyd");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("aarch64-pc-windows-msvc").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cp310-win_arm64.pyd");

        // PyPy
        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("x86_64-pc-windows-msvc").unwrap(),
            InterpreterKind::PyPy,
            (3, 9),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".pypy39-pp73-win_amd64.pyd");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("x86_64-pc-windows-msvc").unwrap(),
            InterpreterKind::PyPy,
            (3, 12),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".pypy312-pp80-win_amd64.pyd");
    }

    #[test]
    fn test_well_known_sysconfigs_freebsd() {
        // CPython
        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("x86_64-unknown-freebsd").unwrap(),
            InterpreterKind::CPython,
            (3, 7),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.abiflags, "m");
        assert_eq!(sysconfig.ext_suffix, ".so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("x86_64-unknown-freebsd").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.abiflags, "");
        assert_eq!(sysconfig.ext_suffix, ".cpython-310.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("i686-unknown-freebsd").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cpython-310.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("aarch64-unknown-freebsd").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cpython-310.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("armv7-unknown-freebsd").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cpython-310.so");
    }

    #[test]
    fn test_well_known_sysconfigs_netbsd() {
        // CPython
        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("x86_64-unknown-netbsd").unwrap(),
            InterpreterKind::CPython,
            (3, 7),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.abiflags, "");
        assert_eq!(sysconfig.ext_suffix, ".so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("x86_64-unknown-netbsd").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".so");
    }

    #[test]
    fn test_well_known_sysconfigs_openbsd() {
        // CPython
        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("x86_64-unknown-openbsd").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cpython-310.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("i686-unknown-openbsd").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cpython-310.so");

        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("aarch64-unknown-openbsd").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cpython-310.so");
    }

    #[test]
    fn test_well_known_sysconfigs_emscripten() {
        // CPython
        let sysconfig = InterpreterConfig::lookup_one(
            &Target::from_resolved_target_triple("wasm32-unknown-emscripten").unwrap(),
            InterpreterKind::CPython,
            (3, 10),
            "",
        )
        .unwrap();
        assert_eq!(sysconfig.abiflags, "");
        assert_eq!(sysconfig.ext_suffix, ".cpython-310-wasm32-emscripten.so");
    }

    #[test]
    fn test_pyo3_config_file() {
        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let sysconfig =
            InterpreterConfig::lookup_one(&target, InterpreterKind::CPython, (3, 10), "").unwrap();
        let config_file = sysconfig.pyo3_config_file(&target, None, false);
        let expected = expect![[r#"
            implementation=CPython
            version=3.10
            shared=true
            abi3=false
            build_flags=
            suppress_build_script_link_lines=false
            pointer_width=64"#]];
        expected.assert_eq(&config_file);
        let config_file = sysconfig.pyo3_config_file(&target, None, true);
        let expected = expect![[r#"
            implementation=CPython
            version=3.10
            target_abi=CPython-gil_enabled-3.10
            shared=true
            build_flags=
            suppress_build_script_link_lines=false
            pointer_width=64"#]];
        expected.assert_eq(&config_file);

        let sysconfig =
            InterpreterConfig::lookup_one(&target, InterpreterKind::CPython, (3, 15), "").unwrap();
        let config_file =
            sysconfig.pyo3_config_file(&target, Some(StableAbi::from_abi3_version(3, 10)), true);
        let expected = expect![[r#"
            implementation=CPython
            version=3.10
            target_abi=CPython-abi3-3.10
            shared=true
            build_flags=
            suppress_build_script_link_lines=false
            pointer_width=64"#]];
        expected.assert_eq(&config_file);

        let config_file =
            sysconfig.pyo3_config_file(&target, Some(StableAbi::from_abi3t_version(3, 15)), true);
        let expected = expect![[r#"
            implementation=CPython
            version=3.15
            target_abi=CPython-abi3t-3.15
            shared=true
            build_flags=
            suppress_build_script_link_lines=false
            pointer_width=64"#]];
        expected.assert_eq(&config_file);
    }

    #[test]
    fn test_pyo3_config_file_free_threaded_python_3_13() {
        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let sysconfig =
            InterpreterConfig::lookup_one(&target, InterpreterKind::CPython, (3, 13), "t").unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cpython-313t-x86_64-linux-gnu.so");
        let config_file = sysconfig.pyo3_config_file(&target, None, false);
        let expected = expect![[r#"
            implementation=CPython
            version=3.13
            shared=true
            abi3=false
            build_flags=Py_GIL_DISABLED
            suppress_build_script_link_lines=false
            pointer_width=64"#]];
        expected.assert_eq(&config_file);
        let config_file = sysconfig.pyo3_config_file(&target, None, true);
        let expected = expect![[r#"
            implementation=CPython
            version=3.13
            target_abi=CPython-free_threaded-3.13
            shared=true
            build_flags=Py_GIL_DISABLED
            suppress_build_script_link_lines=false
            pointer_width=64"#]];
        expected.assert_eq(&config_file);
    }

    #[test]
    fn test_pyo3_config_file_musl_python_3_11() {
        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-musl").unwrap();
        let sysconfig =
            InterpreterConfig::lookup_one(&target, InterpreterKind::CPython, (3, 11), "").unwrap();
        assert_eq!(sysconfig.ext_suffix, ".cpython-311-x86_64-linux-musl.so");
        let config_file = sysconfig.pyo3_config_file(&target, None, false);
        let expected = expect![[r#"
            implementation=CPython
            version=3.11
            shared=true
            abi3=false
            build_flags=
            suppress_build_script_link_lines=false
            pointer_width=64"#]];
        expected.assert_eq(&config_file);
        let config_file = sysconfig.pyo3_config_file(&target, None, true);
        let expected = expect![[r#"
            implementation=CPython
            version=3.11
            target_abi=CPython-gil_enabled-3.11
            shared=true
            build_flags=
            suppress_build_script_link_lines=false
            pointer_width=64"#]];
        expected.assert_eq(&config_file);
    }

    #[test]
    fn test_pyo3_config_file_android() {
        let target = Target::from_resolved_target_triple("aarch64-linux-android").unwrap();
        let config = InterpreterConfig {
            major: 3,
            minor: 14,
            interpreter_kind: InterpreterKind::CPython,
            abiflags: String::new(),
            ext_suffix: ".cpython-314-aarch64-linux-android.so".to_string(),
            pointer_width: Some(64),
            gil_disabled: false,
        };
        // Non-abi3: links against version-specific libpython3.14.so
        let config_file = config.pyo3_config_file(&target, None, false);
        let expected = expect![[r#"
            implementation=CPython
            version=3.14
            shared=true
            abi3=false
            build_flags=
            suppress_build_script_link_lines=false
            lib_name=python3.14
            pointer_width=64"#]];
        expected.assert_eq(&config_file);
        let config_file = config.pyo3_config_file(&target, None, true);
        let expected = expect![[r#"
            implementation=CPython
            version=3.14
            target_abi=CPython-gil_enabled-3.14
            shared=true
            build_flags=
            suppress_build_script_link_lines=false
            lib_name=python3.14
            pointer_width=64"#]];
        expected.assert_eq(&config_file);

        // Abi3: links against unversioned libpython3.so (stable ABI)
        // See https://github.com/python/cpython/issues/148544
        let config_file =
            config.pyo3_config_file(&target, Some(StableAbi::from_abi3_version(3, 10)), false);
        let expected = expect![[r#"
            implementation=CPython
            version=3.10
            shared=true
            abi3=true
            build_flags=
            suppress_build_script_link_lines=false
            lib_name=python3
            pointer_width=64"#]];
        expected.assert_eq(&config_file);
        let config_file =
            config.pyo3_config_file(&target, Some(StableAbi::from_abi3_version(3, 10)), true);
        let expected = expect![[r#"
            implementation=CPython
            version=3.10
            target_abi=CPython-abi3-3.10
            shared=true
            build_flags=
            suppress_build_script_link_lines=false
            lib_name=python3
            pointer_width=64"#]];
        expected.assert_eq(&config_file);
    }

    #[test]
    fn test_pyo3_config_file_ios() {
        let target = Target::from_resolved_target_triple("aarch64-apple-ios-sim").unwrap();
        let config = InterpreterConfig {
            major: 3,
            minor: 13,
            interpreter_kind: InterpreterKind::CPython,
            abiflags: String::new(),
            ext_suffix: ".cpython-313-iphonesimulator.so".to_string(),
            pointer_width: Some(64),
            gil_disabled: false,
        };
        // Non-abi3: links against version-specific libpython3.13.dylib
        let config_file = config.pyo3_config_file(&target, None, true);
        let expected = expect![[r#"
            implementation=CPython
            version=3.13
            target_abi=CPython-gil_enabled-3.13
            shared=true
            build_flags=
            suppress_build_script_link_lines=false
            lib_name=python3.13
            pointer_width=64"#]];
        expected.assert_eq(&config_file);

        // Abi3: iOS only ships the version-specific libpython3.13.dylib (there
        // is no libpython3.dylib), so the lib_name must not be derived from the
        // abi3 minimum version (which would give `python3.9`).
        let config_file =
            config.pyo3_config_file(&target, Some(StableAbi::from_abi3_version(3, 9)), true);
        let expected = expect![[r#"
            implementation=CPython
            version=3.9
            target_abi=CPython-abi3-3.9
            shared=true
            build_flags=
            suppress_build_script_link_lines=false
            lib_name=python3.13
            pointer_width=64"#]];
        expected.assert_eq(&config_file);
        let config_file =
            config.pyo3_config_file(&target, Some(StableAbi::from_abi3_version(3, 9)), false);
        let expected = expect![[r#"
            implementation=CPython
            version=3.9
            shared=true
            abi3=true
            build_flags=
            suppress_build_script_link_lines=false
            lib_name=python3.13
            pointer_width=64"#]];
        expected.assert_eq(&config_file);
    }

    #[test]
    fn test_pyo3_config_file_aix() {
        let target = Target::from_resolved_target_triple("powerpc64-ibm-aix").unwrap();
        let config = InterpreterConfig {
            major: 3,
            minor: 13,
            interpreter_kind: InterpreterKind::CPython,
            abiflags: String::new(),
            ext_suffix: ".cpython-313.so".to_string(),
            pointer_width: Some(64),
            gil_disabled: false,
        };
        // Non-abi3: links against version-specific libpython3.13.so
        let config_file = config.pyo3_config_file(&target, None, true);
        let expected = expect![[r#"
            implementation=CPython
            version=3.13
            target_abi=CPython-gil_enabled-3.13
            shared=true
            build_flags=
            suppress_build_script_link_lines=false
            lib_name=python3.13
            pointer_width=64"#]];
        expected.assert_eq(&config_file);

        // Abi3: AIX only ships the version-specific libpython3.13.so (there is
        // no libpython3.so), so lib_name must match the target interpreter.
        let config_file =
            config.pyo3_config_file(&target, Some(StableAbi::from_abi3_version(3, 9)), true);
        let expected = expect![[r#"
            implementation=CPython
            version=3.9
            target_abi=CPython-abi3-3.9
            shared=true
            build_flags=
            suppress_build_script_link_lines=false
            lib_name=python3.13
            pointer_width=64"#]];
        expected.assert_eq(&config_file);
    }
}
