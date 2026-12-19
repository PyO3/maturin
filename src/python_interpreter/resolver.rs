//! Centralized Python interpreter resolution.
//!
//! This module consolidates the various interpreter discovery, validation,
//! deduplication, and filtering paths that were previously scattered across
//! `build_options.rs` and `python_interpreter/mod.rs`.
//!
//! The resolution follows a unified pipeline:
//!
//! ```text
//! PYO3_CONFIG_FILE check
//!   → Discover candidates (native, cross+lib_dir, cross+sysconfig)
//!     → Filter (abi3 policy)
//!       → Finalize (fallback to placeholder, platform-specific)
//!         → Convert Candidate → PythonInterpreter
//! ```

use super::cross_compile::{
    find_build_details, find_sysconfigdata, parse_build_details_json_file, parse_sysconfigdata,
};
use super::{InterpreterKind, PythonInterpreter, TargetPythonAbi};
use crate::python_interpreter::abiflags::{default_abiflags, validate_abiflags};
use crate::{BridgeModel, StableAbiKind, Target};
use anyhow::{Context, Result, bail, format_err};
use pep440_rs::VersionSpecifiers;
use std::env;
use std::path::{Path, PathBuf};
use tracing::debug;

use crate::bridge::{PyO3, StableAbiVersion};

/// How a candidate Python interpreter was discovered.
///
/// Tracks provenance so the pipeline can make informed decisions
/// (e.g. whether to set `PYO3_PYTHON`, whether the interpreter is runnable).
#[derive(Debug, Clone, PartialEq, Eq)]
enum CandidateSource {
    /// A real executable on the host machine.
    Executable,
    /// From `PYO3_CROSS_LIB_DIR` (build-details.json or sysconfigdata).
    CrossCompileLib,
    /// From maturin's bundled sysconfig data (no real interpreter available).
    Sysconfig,
    /// A non-runnable placeholder for abi3 when no real interpreter was found.
    Placeholder,
}

/// A Python interpreter candidate found during discovery.
///
/// Wraps a [`PythonInterpreter`] with metadata about how it was found,
/// enabling the resolution pipeline to make informed decisions about
/// filtering, environment setup, and fallback strategies.
#[derive(Debug, Clone)]
struct Candidate {
    interpreter: PythonInterpreter,
    source: CandidateSource,
}

impl Candidate {
    /// Classify existing `PythonInterpreter`s as candidates based on `runnable`.
    fn from_interpreters(interps: Vec<PythonInterpreter>) -> Vec<Self> {
        interps
            .into_iter()
            .map(|interpreter| {
                let source = if interpreter.runnable() {
                    CandidateSource::Executable
                } else {
                    CandidateSource::Sysconfig
                };
                Candidate {
                    interpreter,
                    source,
                }
            })
            .collect()
    }

    /// Convert this candidate into a `PythonInterpreter`, discarding source info.
    fn into_interpreter(self) -> PythonInterpreter {
        self.interpreter
    }
}

/// Discovery result: `(candidates, host_python)`.
///
/// `host_python` is only set during cross-compilation (from `PYO3_CROSS_LIB_DIR`)
/// and is used by the caller to set `PYO3_PYTHON` / `PYTHON_SYS_EXECUTABLE`.
type DiscoveryResult = (Vec<Candidate>, Option<PythonInterpreter>);

/// A parsed interpreter specification from a user-provided string.
///
/// Handles formats like `"python3.14t"`, `"pypy3.11"`, `"pypy311_pp80"`, `"graalpy-3.10"`, `"3.9"`.
#[derive(Debug, Clone)]
struct InterpreterSpec {
    kind: InterpreterKind,
    major: usize,
    minor: usize,
    abiflags: String,
    /// PyPy ABI tag such as `pp80`, when the spec names one
    abi_tag: Option<String>,
}

impl InterpreterSpec {
    /// Parse a user-provided interpreter string.
    ///
    /// Accepts:
    /// - `pypy3.11` or `pypy-3.11`
    /// - `pypy311_pp80` (a PyPy ABI tag as in wheel filenames)
    /// - `graalpy3.10` or `graalpy-3.10`
    /// - `python3.14t` or `python-3.14t`
    /// - `3.9` or `3.14t` (bare version, assumes CPython)
    ///
    /// Returns `None` for version-less names like `"pypy"` or `"python"`.
    /// Returns `Ok(None)` for file paths or unrecognized formats.
    fn parse(s: &str) -> Result<Option<Self>> {
        // Strip `.exe` suffix case-insensitively (e.g. `python3.14t.exe`, `pypy3.11.exe`).
        // Compare as raw bytes first so non-ASCII strings cannot panic on a non-char boundary.
        let s = if s.len() >= 4 && s.as_bytes()[s.len() - 4..].eq_ignore_ascii_case(b".exe") {
            &s[..s.len() - 4]
        } else {
            s
        };
        let (kind, ver_str) = if let Some(ver) = s.strip_prefix("pypy") {
            (InterpreterKind::PyPy, ver.strip_prefix('-').unwrap_or(ver))
        } else if let Some(ver) = s.strip_prefix("graalpy") {
            (
                InterpreterKind::GraalPy,
                ver.strip_prefix('-').unwrap_or(ver),
            )
        } else if let Some(ver) = s.strip_prefix("python") {
            (
                InterpreterKind::CPython,
                ver.strip_prefix('-').unwrap_or(ver),
            )
        } else if s.starts_with(|c: char| c.is_ascii_digit()) {
            (InterpreterKind::CPython, s)
        } else {
            // File paths or unrecognized names (e.g. "jython3.9") are not
            // interpreter specs — return None so callers can handle them.
            return Ok(None);
        };

        if ver_str.is_empty() || !ver_str.starts_with(|c: char| c.is_ascii_digit()) {
            return Ok(None);
        }

        // A PyPy ABI tag as in wheel filenames, e.g. `pypy311_pp80`
        if kind == InterpreterKind::PyPy
            && let Some((version, abi_tag)) = ver_str.split_once('_')
        {
            let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
            if version.len() < 2
                || !is_digits(version)
                || !abi_tag.strip_prefix("pp").is_some_and(is_digits)
            {
                return Ok(None);
            }
            let (major, minor) = version.split_at(1);
            return Ok(Some(InterpreterSpec {
                kind,
                major: major.parse()?,
                minor: minor.parse()?,
                abiflags: String::new(),
                abi_tag: Some(abi_tag.to_string()),
            }));
        }

        let (ver_str, abiflags) = if let Some(v) = ver_str.strip_suffix('t') {
            (v, "t")
        } else {
            (ver_str, "")
        };

        // PyPy / GraalPy don't support free-threaded builds
        if !matches!(kind, InterpreterKind::CPython) && abiflags == "t" {
            bail!("Free-threaded builds are only supported for CPython, not {kind}");
        }

        let (major_str, minor_str) = match ver_str.split_once('.') {
            Some(parts) => parts,
            None => return Ok(None), // e.g. "python3" — no minor version
        };
        let major = major_str.parse::<usize>().with_context(|| {
            format!("Invalid python interpreter major version '{major_str}', expect a digit")
        })?;
        let minor = minor_str.parse::<usize>().with_context(|| {
            format!("Invalid python interpreter minor version '{minor_str}', expect a digit")
        })?;

        if (major, minor) < (3, super::FREE_THREADED_MINIMUM_PYTHON_MINOR) && abiflags == "t" {
            bail!(
                "Free-threaded Python interpreter is only supported on 3.{} and later.",
                super::FREE_THREADED_MINIMUM_PYTHON_MINOR
            );
        }

        Ok(Some(InterpreterSpec {
            kind,
            major,
            minor,
            abiflags: abiflags.to_string(),
            abi_tag: None,
        }))
    }

    /// Try to parse a filename (not a full path) for kind/abiflags detection.
    /// Returns `None` for unparsable names rather than erroring.
    fn try_parse_filename(s: &str) -> Option<Self> {
        // Ignore errors (file paths, unsupported formats) — just return None
        Self::parse(s).ok().flatten()
    }
}

/// Resolves which Python interpreters to build wheels for.
///
/// Given a bridge model, target platform, and optional user-specified
/// interpreters, discovers and validates the set of Python interpreters
/// that should be used for the build. Handles all combinations of:
///
/// - abi3 vs non-abi3
/// - cross-compile vs native
/// - Windows vs Unix
/// - user-specified interpreters vs auto-discovery
///
/// Entry point: [`resolve_with_bridge_upgrade()`](Self::resolve_with_bridge_upgrade),
/// which returns the list of interpreters and an optional host python path for
/// cross-compilation.
pub struct InterpreterResolver<'a> {
    target: &'a Target,
    bridge: &'a BridgeModel,
    requires_python: Option<&'a VersionSpecifiers>,
    user_interpreters: &'a [PathBuf],
    find_interpreter: bool,
    allow_prereleases: bool,
    has_import_lib_support: bool,
}

impl<'a> InterpreterResolver<'a> {
    /// Create a new interpreter resolver with the given build context.
    pub fn new(
        target: &'a Target,
        bridge: &'a BridgeModel,
        requires_python: Option<&'a VersionSpecifiers>,
        user_interpreters: &'a [PathBuf],
        find_interpreter: bool,
        has_import_lib_support: bool,
    ) -> Self {
        Self {
            target,
            bridge,
            requires_python,
            user_interpreters,
            find_interpreter,
            allow_prereleases: false,
            has_import_lib_support,
        }
    }

    /// Whether `--find-interpreter` should include prerelease (alpha/beta/rc)
    /// interpreters instead of skipping them.
    pub fn allow_prereleases(mut self, allow_prereleases: bool) -> Self {
        self.allow_prereleases = allow_prereleases;
        self
    }

    /// Main entry point: resolve interpreters while upgrading the bridge's
    /// stable ABI selection against the discovered candidates before
    /// cross-compile version-specific sysconfig replacement runs.
    ///
    /// Returns the resolved interpreters and, for cross-compilation, the host
    /// Python path that should be used to set `PYO3_PYTHON`.
    ///
    /// Crates enabling both `abi3` and `abi3t` (or conditional stable-ABI
    /// features) start with a conservative pre-upgrade bridge; computing the
    /// upgraded bridge before `handle_abi3_cross` ensures that interpreters
    /// falling outside the selected stable ABI are replaced with target
    /// sysconfigs and interpreters matching the upgraded `abi3t` ABI are kept.
    pub fn resolve_with_bridge_upgrade(
        &self,
        upgrade_bridge: impl Fn(&[PythonInterpreter]) -> Result<BridgeModel>,
    ) -> Result<(Vec<PythonInterpreter>, Option<PathBuf>)> {
        match self.bridge {
            BridgeModel::Cffi => self.resolve_single("cffi").map(|i| (vec![i], None)),
            BridgeModel::Bin(None) | BridgeModel::UniFfi => {
                // A single interpreter is required for PGO, if the user doesn't
                // specify any, we don't care and can skip searching.
                if self.user_interpreters.is_empty() {
                    Ok((vec![], None))
                } else {
                    let bridge_name = match self.bridge {
                        BridgeModel::Bin(None) => "bin",
                        BridgeModel::UniFfi => "uniffi",
                        _ => unreachable!(),
                    };
                    self.resolve_single(bridge_name).map(|i| (vec![i], None))
                }
            }
            BridgeModel::PyO3(pyo3) | BridgeModel::Bin(Some(pyo3)) => {
                self.resolve_pyo3(pyo3, &upgrade_bridge)
            }
        }
    }

    /// Resolve interpreters for pyo3/pyo3-ffi bindings (including Bin(Some(pyo3))).
    ///
    /// Follows a unified pipeline regardless of native/cross, abi3/non-abi3:
    /// 1. Check `PYO3_CONFIG_FILE` (explicit override)
    /// 2. Discover candidates
    /// 3. Set `PYO3_PYTHON` if cross-compiling with a host interpreter
    /// 4. Filter for abi3 (if applicable)
    /// 5. Finalize: apply fallback policies, validate result
    fn resolve_pyo3(
        &self,
        pyo3: &PyO3,
        upgrade_bridge: &impl Fn(&[PythonInterpreter]) -> Result<BridgeModel>,
    ) -> Result<(Vec<PythonInterpreter>, Option<PathBuf>)> {
        // Step 1: PYO3_CONFIG_FILE is an explicit override that trumps everything
        if let Some(config_file) = env::var_os("PYO3_CONFIG_FILE") {
            let config = TargetPythonAbi::from_pyo3_config(config_file.as_ref(), self.target)
                .context("Invalid PYO3_CONFIG_FILE")?;
            return Ok((vec![PythonInterpreter::from_config(config)], None));
        }

        let fixed_abi3 = pyo3
            .stable_abi
            .filter(|stable_abi| stable_abi.kind == StableAbiKind::Abi3)
            .and_then(|stable_abi| match stable_abi.version {
                StableAbiVersion::Version(major, minor) => Some((major, minor)),
                StableAbiVersion::CurrentPython => None,
            });

        // Step 2: Discover candidates (unified for native/cross)
        let (candidates, host_python_interp) = self.discover_candidates(fixed_abi3)?;

        // Capture host_python for the caller to set PYO3_PYTHON
        let host_python = host_python_interp
            .as_ref()
            .and_then(|h| h.executable().map(Path::to_path_buf));

        // Step 3-4: Filter and finalize (differs for abi3 vs non-abi3)
        let interpreters = if let Some((major, minor)) = fixed_abi3 {
            // Filter out non-abi3-capable interpreters (PyPy, free-threaded)
            // unless the user explicitly provided them via `-i`.
            // When `develop` passes a venv python, user_interpreters is non-empty
            // so we trust that choice (the filename is just "python" and doesn't
            // encode interpreter kind/flags).
            let filtered = if !self.find_interpreter && !self.user_interpreters.is_empty() {
                candidates
            } else {
                self.filter_for_abi3(candidates)
            };
            self.finalize_abi3(filtered, major, minor, upgrade_bridge)?
        } else {
            Self::print_found_candidates(&candidates);
            Self::candidates_to_interpreters(candidates)
        };

        Ok((interpreters, host_python))
    }

    /// Discover interpreter candidates based on the build context.
    ///
    /// Source priority:
    /// 1. `PYO3_CROSS_LIB_DIR` (build-details.json or sysconfigdata)
    /// 2. Cross-compile without lib dir: bundled sysconfig (non-abi3)
    /// 3. Native build / abi3 cross without lib dir: real host interpreters
    fn discover_candidates(&self, fixed_abi3: Option<(u8, u8)>) -> Result<DiscoveryResult> {
        let cross_lib_dir = env::var_os("PYO3_CROSS_LIB_DIR").map(PathBuf::from);
        self.discover_candidates_with_cross_lib_dir(fixed_abi3, cross_lib_dir.as_deref())
    }

    fn discover_candidates_with_cross_lib_dir(
        &self,
        fixed_abi3: Option<(u8, u8)>,
        cross_lib_dir: Option<&Path>,
    ) -> Result<DiscoveryResult> {
        // Cross-compilation with PYO3_CROSS_LIB_DIR
        if self.target.cross_compiling()
            && let Some(cross_lib_dir) = cross_lib_dir
        {
            // Abi3 Windows cross with PYO3_CROSS_LIB_DIR: use a placeholder
            if let Some((major, minor)) = fixed_abi3
                && self.target.is_windows()
            {
                return Ok((
                    vec![Candidate {
                        interpreter: PythonInterpreter::placeholder(
                            major as usize,
                            minor as usize,
                            self.target,
                        ),
                        source: CandidateSource::Placeholder,
                    }],
                    None,
                ));
            }
            return self.discover_from_cross_lib_dir(cross_lib_dir);
        }

        // Cross-compile without lib dir, non-abi3: use bundled sysconfig
        if self.target.cross_compiling() && fixed_abi3.is_none() {
            return self.discover_cross_sysconfig();
        }

        // Native build, or abi3 cross without PYO3_CROSS_LIB_DIR
        // (abi3 cross can use host interpreters since the wheel is version-independent)
        self.discover_native(fixed_abi3)
    }

    /// Discover from `PYO3_CROSS_LIB_DIR` (build-details.json or sysconfigdata).
    fn discover_from_cross_lib_dir(&self, cross_lib_path: &Path) -> Result<DiscoveryResult> {
        if let Some(build_details_path) = find_build_details(cross_lib_path)? {
            eprintln!("🐍 Using build-details.json for cross-compiling preparation");
            let config = parse_build_details_json_file(&build_details_path)?;
            let host_python = self.find_host_python()?;
            let soabi = TargetPythonAbi::soabi_from_ext_suffix(&config.ext_suffix);
            let implementation_name = config.interpreter_kind.implementation_name().to_string();
            let interp = PythonInterpreter {
                abi: config,
                implementation_name,
                soabi,
                soabi_platform: None,
                lib_dir: None,
                probe: None,
            };
            Ok((
                vec![Candidate {
                    interpreter: interp,
                    source: CandidateSource::CrossCompileLib,
                }],
                Some(host_python),
            ))
        } else {
            let host_python = self.find_host_python()?;
            eprintln!("🐍 Using host {host_python} for cross-compiling preparation");
            let sysconfig_path = find_sysconfigdata(cross_lib_path, self.target)?;
            let sysconfig_data = parse_sysconfigdata(&host_python, sysconfig_path)?;
            let interpreter = self.interpreter_from_sysconfigdata(&sysconfig_data)?;
            Ok((
                vec![Candidate {
                    interpreter,
                    source: CandidateSource::CrossCompileLib,
                }],
                Some(host_python),
            ))
        }
    }

    /// Discover interpreters for cross-compilation without `PYO3_CROSS_LIB_DIR`.
    ///
    /// Uses maturin's bundled sysconfig data to construct non-runnable interpreters
    /// matching the target platform.
    fn discover_cross_sysconfig(&self) -> Result<DiscoveryResult> {
        if self.user_interpreters.is_empty() && !self.find_interpreter {
            bail!(
                "Couldn't find any python interpreters. \
                 Please specify at least one with -i"
            );
        }

        // Check if user-specified interpreters are valid file paths
        for interp in self.user_interpreters {
            if interp.components().count() > 1
                && super::discovery::check_executable(interp, self.target, self.bridge)?.is_none()
            {
                bail!("{} is not a valid python interpreter", interp.display());
            }
        }

        let interpreters = self.find_in_sysconfig(self.user_interpreters)?;
        if interpreters.is_empty() {
            bail!(
                "Couldn't find any python interpreters from '{}'. \
                 Please check that both major and minor python version \
                 have been specified in -i/--interpreter.",
                self.user_interpreters
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        Ok((
            interpreters
                .into_iter()
                .map(|interpreter| Candidate {
                    interpreter,
                    source: CandidateSource::Sysconfig,
                })
                .collect(),
            None,
        ))
    }

    /// Discover interpreters on the host machine.
    ///
    /// 1. Try to find real interpreters (auto-discover or check user-specified)
    /// 2. Fall back to bundled sysconfig for any that aren't found
    /// 3. For abi3 builds, also try a broader sysconfig fallback if nothing works
    fn discover_native(&self, fixed_abi3: Option<(u8, u8)>) -> Result<DiscoveryResult> {
        // --- Step 1+2: Find real interpreters with per-interpreter sysconfig fallback ---
        let found = if self.find_interpreter {
            let found = super::discovery::find_all(self.target, self.bridge, self.requires_python)
                .context("Finding python interpreters failed")?;
            // Skip prereleases (alpha/beta/rc) unless opted in, so `--find-interpreter`
            // doesn't silently build wheels for preview Python (e.g. published to PyPI).
            filter_prereleases(found, self.allow_prereleases)
        } else {
            self.find_specified_interpreters()?
        };

        if !found.is_empty() {
            return Ok((Candidate::from_interpreters(found), None));
        }

        // --- Step 3: Nothing found — try abi3 sysconfig fallback ---
        if fixed_abi3.is_some() {
            if self.target.is_windows() && !self.has_import_lib_support {
                bail!(
                    "Need a Python interpreter to compile for Windows without \
                     PyO3's `generate-import-lib` feature"
                );
            }
            let sysconfig_result = self.find_in_sysconfig(self.user_interpreters);
            // Auto-discovery: swallow errors, fall through to placeholder.
            // User-specified interpreters: propagate parse errors.
            let sysconfig_interps = if self.user_interpreters.is_empty() {
                sysconfig_result.unwrap_or_default()
            } else {
                sysconfig_result?
            };
            // If the user specified interpreters and sysconfig didn't find them
            // either, fall through to the error below rather than silently
            // returning an empty list.
            if !sysconfig_interps.is_empty() || self.user_interpreters.is_empty() {
                return Ok((
                    sysconfig_interps
                        .into_iter()
                        .map(|interpreter| Candidate {
                            interpreter,
                            source: CandidateSource::Sysconfig,
                        })
                        .collect(),
                    None,
                ));
            }
        }

        // --- Error: nothing found anywhere ---
        if self.find_interpreter {
            if let Some(requires_python) = self.requires_python {
                bail!(
                    "Couldn't find any python interpreters with {requires_python}. \
                     Please specify at least one with -i"
                );
            } else {
                bail!(
                    "Couldn't find any python interpreters. \
                     Please specify at least one with -i"
                );
            }
        } else {
            let default_python;
            let to_check: &[PathBuf] = if !self.user_interpreters.is_empty() {
                self.user_interpreters
            } else {
                default_python = self.get_default_python();
                std::slice::from_ref(&default_python)
            };
            let interps_str = to_check
                .iter()
                .map(|path| format!("'{}'", path.display()))
                .collect::<Vec<_>>()
                .join(", ");
            bail!("Couldn't find any python interpreters from {interps_str}.");
        }
    }

    /// Check user-specified (or default) interpreters, with per-interpreter
    /// sysconfig fallback for any that aren't found on disk.
    fn find_specified_interpreters(&self) -> Result<Vec<PythonInterpreter>> {
        self.find_specified_interpreters_with(|interp| {
            super::discovery::check_executable(interp, self.target, self.bridge)
        })
    }

    fn find_specified_interpreters_with(
        &self,
        probe: impl Fn(&Path) -> Result<Option<PythonInterpreter>>,
    ) -> Result<Vec<PythonInterpreter>> {
        let default_python;
        let to_check: &[PathBuf] = if !self.user_interpreters.is_empty() {
            self.user_interpreters
        } else {
            default_python = self.get_default_python();
            std::slice::from_ref(&default_python)
        };

        let mut found = Vec::new();
        let mut missing = Vec::new();
        for interp in to_check {
            match probe(interp)? {
                Some(interp) => found.push(interp),
                None => {
                    // Explicit file paths (e.g. -i /nonexistent/python3.12) must not
                    // be stripped to their basename and matched against bundled sysconfig (PR #988).
                    if interp.components().count() > 1 {
                        if !self.user_interpreters.is_empty() {
                            bail!("{} is not a valid python interpreter", interp.display());
                        }
                    } else {
                        missing.push(interp.clone());
                    }
                }
            }
        }

        if !missing.is_empty() {
            let sysconfig_interps = self.find_in_sysconfig(&missing)?;
            if !sysconfig_interps.is_empty()
                && self.target.is_windows()
                && !self.has_import_lib_support
            {
                let names = sysconfig_interps
                    .iter()
                    .map(|i| format!("{} {}.{}", i.interpreter_kind, i.major, i.minor))
                    .collect::<Vec<_>>();
                bail!(
                    "Interpreters {names:?} were found in maturin's bundled sysconfig, \
                     but compiling for Windows without an interpreter requires \
                     PyO3's `generate-import-lib` feature"
                );
            }
            found.extend(sysconfig_interps);
        }

        // When using the default interpreter (not user-specified), filter by
        // requires-python so we don't pick up an incompatible interpreter
        // that just happens to be first on PATH (fixes #3107).
        if self.user_interpreters.is_empty()
            && let Some(requires_python) = self.requires_python
        {
            found.retain(|interp| {
                requires_python.contains(&pep440_rs::Version::new([
                    interp.major as u64,
                    interp.minor as u64,
                ]))
            });
        }

        Ok(found)
    }

    /// Filter candidates for abi3 builds.
    ///
    /// When building abi3 wheels, we prefer interpreters that support the stable API.
    /// Non-abi3-capable interpreters (PyPy, free-threaded CPython) are only included
    /// if explicitly requested by the user via `-i`. Note that `--find-interpreter`
    /// leaves `user_interpreters` empty, so a free-threaded interpreter discovered that
    /// way is dropped here for abi3 builds; producing an abi3 + free-threaded 3.14t
    /// wheel requires an explicit `-i python3.14t`.
    ///
    /// This fixes:
    /// - #2772: free-threaded interpreter chosen over non-free-threaded for abi3
    /// - #2852: unexpected PyPy wheel generated for abi3 cross-compile
    /// - #2607: PyPy from `-i` is now honored (not silently dropped)
    fn filter_for_abi3(&self, candidates: Vec<Candidate>) -> Vec<Candidate> {
        if candidates.is_empty() {
            return candidates;
        }

        let user_requested_pypy = self.user_requested_pypy();
        let user_requested_graalpy = self.user_requested_graalpy();
        let user_requested_free_threaded = self.user_requested_free_threaded();

        let (abi3_capable, non_abi3): (Vec<_>, Vec<_>) = candidates
            .into_iter()
            .partition(|c| c.interpreter.has_stable_api(StableAbiKind::Abi3));

        let mut result = abi3_capable;

        // Only include non-abi3-capable interpreters if explicitly requested
        for candidate in non_abi3 {
            let excluded = match candidate.interpreter.interpreter_kind {
                InterpreterKind::PyPy => !user_requested_pypy,
                InterpreterKind::GraalPy => !user_requested_graalpy,
                InterpreterKind::CPython if candidate.interpreter.gil_disabled => {
                    !user_requested_free_threaded
                }
                _ => false,
            };
            if !excluded {
                result.push(candidate);
            }
        }

        result
    }

    /// Check if any user-specified interpreter looks like GraalPy.
    fn user_requested_graalpy(&self) -> bool {
        self.user_interpreters.iter().any(|p| {
            let name = p
                .file_name()
                .map(|f| f.to_string_lossy())
                .unwrap_or_default();
            InterpreterSpec::try_parse_filename(&name)
                .is_some_and(|s| s.kind == InterpreterKind::GraalPy)
                || name.starts_with("graalpy")
        })
    }

    /// Check if any user-specified interpreter looks like PyPy.
    fn user_requested_pypy(&self) -> bool {
        self.user_interpreters.iter().any(|p| {
            let name = p
                .file_name()
                .map(|f| f.to_string_lossy())
                .unwrap_or_default();
            // Check parsed spec first, then fall back to prefix match for
            // version-less names like "pypy" or "/usr/bin/pypy"
            InterpreterSpec::try_parse_filename(&name)
                .is_some_and(|s| s.kind == InterpreterKind::PyPy)
                || name.starts_with("pypy")
        })
    }

    /// Check if any user-specified interpreter looks like free-threaded Python.
    fn user_requested_free_threaded(&self) -> bool {
        self.user_interpreters.iter().any(|p| {
            let name = p
                .file_name()
                .map(|f| f.to_string_lossy())
                .unwrap_or_default();
            InterpreterSpec::try_parse_filename(&name).is_some_and(|s| s.abiflags == "t")
        })
    }

    /// Finalize abi3 resolution: apply platform-specific fallbacks.
    fn finalize_abi3(
        &self,
        candidates: Vec<Candidate>,
        major: u8,
        minor: u8,
        upgrade_bridge: &impl Fn(&[PythonInterpreter]) -> Result<BridgeModel>,
    ) -> Result<Vec<PythonInterpreter>> {
        let candidate_interps: Vec<PythonInterpreter> =
            candidates.iter().map(|c| c.interpreter.clone()).collect();
        let effective_bridge = upgrade_bridge(&candidate_interps)?;

        // Handle abi3 cross-compilation (non-stable-ABI interpreters → sysconfig)
        let candidates = if self.target.cross_compiling() {
            self.handle_abi3_cross(&effective_bridge, candidates)?
        } else {
            candidates
        };

        // Windows-specific abi3 handling
        if self.target.is_windows() {
            return self.finalize_abi3_windows(candidates, major, minor);
        }

        if !candidates.is_empty() {
            // Check if any candidate meets the stable ABI minimum version.
            // If none do and the user didn't explicitly request interpreters,
            // fall back to a placeholder so the build can proceed without a
            // compatible interpreter on PATH (e.g. manylinux containers where
            // the system Python is older than the abi3 minimum).
            let has_compatible = candidates
                .iter()
                .any(|c| effective_bridge.is_stable_abi_for_interpreter(&c.interpreter));
            if has_compatible || !self.user_interpreters.is_empty() {
                Self::print_found_candidates(&candidates);
                Ok(Self::candidates_to_interpreters(candidates))
            } else {
                eprintln!("🐍 Not using a specific python interpreter");
                Ok(vec![PythonInterpreter::placeholder(
                    major as usize,
                    minor as usize,
                    self.target,
                )])
            }
        } else if self.user_interpreters.is_empty() {
            eprintln!("🐍 Not using a specific python interpreter");
            Ok(vec![PythonInterpreter::placeholder(
                major as usize,
                minor as usize,
                self.target,
            )])
        } else {
            bail!("Failed to find any python interpreter");
        }
    }

    /// Handle abi3 cross-compilation: replace any host-probed interpreter that
    /// will build a version-specific wheel (PyPy, GraalPy, free-threaded CPython,
    /// or CPython older than the selected stable ABI minimum) with its target
    /// sysconfig entry so host `ext_suffix`/`soabi`/`probe` never leak into
    /// cross-compiled wheels.
    fn handle_abi3_cross(
        &self,
        effective_bridge: &BridgeModel,
        candidates: Vec<Candidate>,
    ) -> Result<Vec<Candidate>> {
        let mut interps = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            if candidate.source != CandidateSource::Executable
                || effective_bridge.is_stable_abi_for_interpreter(&candidate.interpreter)
            {
                interps.push(candidate);
                continue;
            }
            let interp = &candidate.interpreter;
            // Only include PyPy in cross-compile abi3 if explicitly requested (#2852)
            if interp.interpreter_kind.is_pypy() && !self.user_requested_pypy() {
                continue;
            }
            let target_abi = if interp.interpreter_kind.is_graalpy() {
                TargetPythonAbi::synthesize_target_ext_suffix(
                    self.target,
                    interp.interpreter_kind,
                    (interp.major, interp.minor),
                    "",
                    &interp.ext_suffix,
                )
                .map(|ext_suffix| TargetPythonAbi {
                    major: interp.major,
                    minor: interp.minor,
                    interpreter_kind: interp.interpreter_kind,
                    abiflags: String::new(),
                    ext_suffix,
                    gil_disabled: false,
                })
            } else {
                TargetPythonAbi::lookup_one(
                    self.target,
                    interp.interpreter_kind,
                    (interp.major, interp.minor),
                    &interp.abiflags,
                )
            };
            match target_abi {
                Some(sysconfig) => {
                    debug!(
                        "Resolved cross-compile version-specific {} {}.{}{} from bundled sysconfig",
                        sysconfig.interpreter_kind,
                        sysconfig.major,
                        sysconfig.minor,
                        sysconfig.abiflags
                    );
                    interps.push(Candidate {
                        interpreter: PythonInterpreter::from_config(sysconfig),
                        source: CandidateSource::Sysconfig,
                    });
                }
                None if !self.user_interpreters.is_empty() => {
                    bail!(
                        "Failed to find a {} {}.{}{abiflags} interpreter in known sysconfig for {}",
                        interp.interpreter_kind,
                        interp.major,
                        interp.minor,
                        self.target.target_triple(),
                        abiflags = interp.abiflags,
                    );
                }
                None => {}
            }
        }
        Ok(interps)
    }

    /// Finalize abi3 on Windows.
    ///
    /// Note: `PYO3_CROSS_LIB_DIR` and `PYO3_CONFIG_FILE` are already handled
    /// earlier in the unified pipeline.
    fn finalize_abi3_windows(
        &self,
        candidates: Vec<Candidate>,
        major: u8,
        minor: u8,
    ) -> Result<Vec<PythonInterpreter>> {
        let interpreters = Self::candidates_to_interpreters(candidates);

        if self.has_import_lib_support {
            eprintln!(
                "🐍 Not using a specific python interpreter \
                 (automatically generating windows import library)"
            );
            let mut result = interpreters;
            if result.is_empty() {
                result.push(PythonInterpreter::placeholder(
                    major as usize,
                    minor as usize,
                    self.target,
                ));
            }
            return Ok(result);
        }

        if interpreters.is_empty() {
            bail!("Failed to find any python interpreter");
        }
        Ok(interpreters)
    }

    /// Find a host Python interpreter for cross-compilation.
    fn find_host_python(&self) -> Result<PythonInterpreter> {
        let host_target = Target::from_target_triple(None)?;
        let interpreters = if !self.user_interpreters.is_empty() {
            super::discovery::check_executables(self.user_interpreters, &host_target, self.bridge)?
        } else {
            super::discovery::find_all(&host_target, self.bridge, self.requires_python)
                .context("Finding python interpreters failed")?
        };

        if interpreters.is_empty() {
            if let Some(requires_python) = self.requires_python {
                bail!(
                    "Couldn't find any python interpreters with {}. \
                     Please specify at least one with -i",
                    requires_python
                );
            } else {
                bail!(
                    "Couldn't find any python interpreters. \
                     Please specify at least one with -i"
                );
            }
        }
        Ok(interpreters
            .into_iter()
            .next()
            .expect("checked non-empty above"))
    }

    /// Find python interpreters in the bundled sysconfig.
    ///
    /// When `interpreters` is empty, returns all interpreters matching the target.
    /// Otherwise, parses each entry as an [`InterpreterSpec`] and looks up the
    /// corresponding sysconfig.
    fn find_in_sysconfig(&self, interpreters: &[PathBuf]) -> Result<Vec<PythonInterpreter>> {
        if interpreters.is_empty() {
            return Ok(super::discovery::lookup_target(
                self.target,
                self.requires_python,
                Some(self.bridge),
            ));
        }
        let mut result = Vec::new();
        for interp in interpreters {
            let interp_display = interp.display().to_string();
            let python_name = interp
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&interp_display);
            let spec = match InterpreterSpec::parse(python_name)? {
                Some(spec) => spec,
                None => {
                    // version-less name like bare "pypy" — warn the user
                    eprintln!(
                        "⚠️  Warning: Skipping '{interp_display}': could not determine version \
                         from interpreter name '{python_name}'. \
                         Specify a version like '{python_name}3.11'."
                    );
                    continue;
                }
            };
            let sysconfig = match &spec.abi_tag {
                Some(abi_tag) => {
                    TargetPythonAbi::lookup_pypy(self.target, (spec.major, spec.minor), abi_tag)
                }
                None => TargetPythonAbi::lookup_one(
                    self.target,
                    spec.kind,
                    (spec.major, spec.minor),
                    &spec.abiflags,
                ),
            }
            .with_context(|| {
                format!(
                    "Failed to find a {} {}.{} interpreter in known sysconfig",
                    spec.kind, spec.major, spec.minor
                )
            })?;
            debug!(
                "Found {} {}.{}{} in bundled sysconfig",
                sysconfig.interpreter_kind, sysconfig.major, sysconfig.minor, sysconfig.abiflags
            );
            result.push(PythonInterpreter::from_config(sysconfig.clone()));
        }
        Ok(result)
    }

    /// Build a PythonInterpreter from sysconfigdata.
    fn interpreter_from_sysconfigdata(
        &self,
        data: &std::collections::HashMap<String, String>,
    ) -> Result<PythonInterpreter> {
        let major = data
            .get("version_major")
            .context("version_major is not defined")?
            .parse::<usize>()
            .context("Could not parse value of version_major")?;
        let minor = data
            .get("version_minor")
            .context("version_minor is not defined")?
            .parse::<usize>()
            .context("Could not parse value of version_minor")?;
        let ext_suffix = data
            .get("EXT_SUFFIX")
            .context("sysconfig didn't define an `EXT_SUFFIX` ಠ_ಠ")?;
        let soabi = data.get("SOABI");
        let soabi_platform = data
            .get("SOABI_PLATFORM")
            .filter(|s| !s.is_empty())
            .cloned();
        let interpreter_kind = soabi
            .and_then(|tag| {
                if tag.starts_with("pypy") {
                    Some(InterpreterKind::PyPy)
                } else if tag.starts_with("cpython") {
                    Some(InterpreterKind::CPython)
                } else if tag.starts_with("graalpy") {
                    Some(InterpreterKind::GraalPy)
                } else {
                    None
                }
            })
            .context("unsupported Python interpreter")?;
        // if sysconfig missing the Py_DEBUG or Py_GIL_DISABLED env vars, fall back to inferring from abiflags (if present)
        let abiflags = data.get("ABIFLAGS");
        let debug = data.get("Py_DEBUG").map(|x| x == "1").unwrap_or(
            abiflags
                .map(String::as_str)
                .unwrap_or_default()
                .contains("d"),
        );
        let gil_disabled = data.get("Py_GIL_DISABLED").map(|x| x == "1").unwrap_or(
            abiflags
                .map(String::as_str)
                .unwrap_or_default()
                .contains("t"),
        );
        // and finally, if abiflags are missing, infer from Py_DEBUG and Py_GIL_DISABLED
        let abiflags = if let Some(abiflags) = abiflags {
            validate_abiflags(abiflags, gil_disabled, debug)?;
            abiflags.to_string()
        } else {
            default_abiflags(minor, gil_disabled, debug)
        };
        Ok(PythonInterpreter {
            abi: TargetPythonAbi {
                major,
                minor,
                interpreter_kind,
                abiflags,
                ext_suffix: ext_suffix.to_string(),
                gil_disabled,
            },
            implementation_name: interpreter_kind.implementation_name().to_string(),
            soabi: soabi.cloned(),
            soabi_platform,
            lib_dir: None,
            probe: None,
        })
    }

    /// Resolve a single interpreter for cffi or similar.
    fn resolve_single(&self, bridge_name: &str) -> Result<PythonInterpreter> {
        let executable = if self.user_interpreters.is_empty() {
            self.target.get_python()
        } else if self.user_interpreters.len() == 1 {
            self.user_interpreters[0].clone()
        } else {
            bail!(
                "You can only specify one python interpreter for `{}` bindings",
                bridge_name
            );
        };
        let err_message = format!(
            "Failed to find a python interpreter from `{}`",
            executable.display()
        );
        let interp = super::discovery::check_executable(executable, self.target, self.bridge)
            .context(format_err!(err_message.clone()))?
            .ok_or_else(|| format_err!(err_message))?;
        eprintln!("🐍 Using {interp} to generate the {bridge_name} bindings");
        Ok(interp)
    }

    /// Get the default python executable to use.
    fn get_default_python(&self) -> PathBuf {
        if self.bridge.is_pyo3() {
            std::env::var("PYO3_PYTHON")
                .ok()
                .map(PathBuf::from)
                .unwrap_or_else(|| self.target.get_python())
        } else {
            self.target.get_python()
        }
    }

    /// Print "Found ..." for candidates discovered from executables or sysconfig.
    ///
    /// Candidates from `CrossCompileLib` and `Placeholder` sources are skipped
    /// since they have their own messages printed during discovery/finalization.
    fn print_found_candidates(candidates: &[Candidate]) {
        let displayable: Vec<_> = candidates
            .iter()
            .filter(|c| {
                matches!(
                    c.source,
                    CandidateSource::Executable | CandidateSource::Sysconfig
                )
            })
            .map(|c| c.interpreter.to_string())
            .collect();
        if !displayable.is_empty() {
            eprintln!("🐍 Found {}", displayable.join(", "));
        }
    }

    /// Convert candidates to interpreters, discarding source info.
    fn candidates_to_interpreters(candidates: Vec<Candidate>) -> Vec<PythonInterpreter> {
        candidates
            .into_iter()
            .map(Candidate::into_interpreter)
            .collect()
    }
}

/// Filter out prerelease (alpha/beta/rc) interpreters unless `allow_prereleases`
/// is set, printing a warning for each skipped interpreter.
fn filter_prereleases(
    found: Vec<PythonInterpreter>,
    allow_prereleases: bool,
) -> Vec<PythonInterpreter> {
    if allow_prereleases {
        return found;
    }
    found
        .into_iter()
        .filter(|interp| {
            if interp.is_prerelease() {
                eprintln!(
                    "⚠️  Skipping prerelease interpreter {interp}; \
                     pass `--allow-prereleases` to build for it"
                );
            }
            !interp.is_prerelease()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sysconfigdata_normalizes_abiflags() {
        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let bridge = BridgeModel::Bin(None);
        let resolver = InterpreterResolver::new(&target, &bridge, None, &[], false, false);
        for (flags, gil_disabled, debug, expected) in [
            (None, None, None, ""),
            (None, Some("1"), None, "t"),
            (Some(""), None, None, ""),
            (Some("d"), None, Some("1"), "d"),
            (Some("td"), Some("1"), Some("1"), "td"),
            (Some("t"), Some("1"), None, "t"),
            (None, Some("1"), None, "t"),
            (None, Some("1"), Some("1"), "td"),
            (Some("td"), Some("1"), Some("1"), "td"),
        ] {
            let mut data = std::collections::HashMap::from([
                ("version_major".to_string(), "3".to_string()),
                ("version_minor".to_string(), "14".to_string()),
                (
                    "SOABI".to_string(),
                    format!("cpython-314{expected}-x86_64-linux-gnu"),
                ),
                (
                    "EXT_SUFFIX".to_string(),
                    format!(".cpython-314{expected}-x86_64-linux-gnu.so"),
                ),
            ]);
            if let Some(flags) = flags {
                data.insert("ABIFLAGS".to_string(), flags.to_string());
            }
            if let Some(debug) = debug {
                data.insert("Py_DEBUG".to_string(), debug.to_string());
            }
            if let Some(gil_disabled) = gil_disabled {
                data.insert("Py_GIL_DISABLED".to_string(), gil_disabled.to_string());
            }
            let interpreter = resolver.interpreter_from_sysconfigdata(&data).unwrap();
            assert_eq!(interpreter.abiflags, expected);
            assert_eq!(interpreter.gil_disabled, expected.contains('t'));
            if expected.contains('t') {
                data.insert("ABIFLAGS".to_string(), expected.to_string());
                data.insert("Py_GIL_DISABLED".to_string(), "0".to_string());
                assert!(resolver.interpreter_from_sysconfigdata(&data).is_err());
            }
        }
    }

    #[test]
    fn test_interpreter_spec_cpython_versions() {
        let spec = InterpreterSpec::parse("python3.9").unwrap().unwrap();
        assert_eq!(spec.kind, InterpreterKind::CPython);
        assert_eq!(spec.major, 3);
        assert_eq!(spec.minor, 9);
        assert_eq!(spec.abiflags, "");

        let spec = InterpreterSpec::parse("python-3.12").unwrap().unwrap();
        assert_eq!(spec.kind, InterpreterKind::CPython);
        assert_eq!(spec.major, 3);
        assert_eq!(spec.minor, 12);
        assert_eq!(spec.abiflags, "");
    }

    #[test]
    fn test_interpreter_spec_bare_version() {
        let spec = InterpreterSpec::parse("3.9").unwrap().unwrap();
        assert_eq!(spec.kind, InterpreterKind::CPython);
        assert_eq!(spec.major, 3);
        assert_eq!(spec.minor, 9);
        assert_eq!(spec.abiflags, "");

        let spec = InterpreterSpec::parse("3.14").unwrap().unwrap();
        assert_eq!(spec.major, 3);
        assert_eq!(spec.minor, 14);
    }

    #[test]
    fn test_interpreter_spec_free_threaded() {
        let spec = InterpreterSpec::parse("python3.14t").unwrap().unwrap();
        assert_eq!(spec.kind, InterpreterKind::CPython);
        assert_eq!(spec.major, 3);
        assert_eq!(spec.minor, 14);
        assert_eq!(spec.abiflags, "t");

        let spec = InterpreterSpec::parse("3.14t").unwrap().unwrap();
        assert_eq!(spec.kind, InterpreterKind::CPython);
        assert_eq!(spec.major, 3);
        assert_eq!(spec.minor, 14);
        assert_eq!(spec.abiflags, "t");
    }

    #[test]
    fn test_interpreter_spec_free_threaded_too_old() {
        let err = InterpreterSpec::parse("python3.12t").unwrap_err();
        assert!(
            err.to_string().contains("3.14"),
            "expected version constraint in error: {err}"
        );
    }

    #[test]
    fn test_interpreter_spec_pypy() {
        let spec = InterpreterSpec::parse("pypy3.11").unwrap().unwrap();
        assert_eq!(spec.kind, InterpreterKind::PyPy);
        assert_eq!(spec.major, 3);
        assert_eq!(spec.minor, 11);
        assert_eq!(spec.abiflags, "");

        let spec = InterpreterSpec::parse("pypy-3.10").unwrap().unwrap();
        assert_eq!(spec.kind, InterpreterKind::PyPy);
        assert_eq!(spec.major, 3);
        assert_eq!(spec.minor, 10);
    }

    #[test]
    fn test_interpreter_spec_pypy_abi_tag() {
        let spec = InterpreterSpec::parse("pypy311_pp80").unwrap().unwrap();
        assert_eq!(spec.kind, InterpreterKind::PyPy);
        assert_eq!((spec.major, spec.minor), (3, 11));
        assert_eq!(spec.abi_tag.as_deref(), Some("pp80"));
        assert_eq!(
            InterpreterSpec::parse("pypy3.11").unwrap().unwrap().abi_tag,
            None
        );

        for name in [
            "pypy3_pp80",
            "pypy3.11_pp80",
            "pypy311_80",
            "pypy311_pp",
            "pypy311_",
        ] {
            assert!(InterpreterSpec::parse(name).unwrap().is_none(), "{name}");
        }
    }

    #[test]
    fn test_find_in_sysconfig_pypy_abi_tags() {
        let mut target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        target.set_cross_compiling(true);
        let bridge = pyo3_bridge(None);
        let ext_suffixes = |interpreters: &[PathBuf], find_interpreter: bool| {
            InterpreterResolver::new(&target, &bridge, None, interpreters, find_interpreter, true)
                .find_in_sysconfig(interpreters)
                .unwrap()
                .into_iter()
                .filter(|interp| interp.interpreter_kind == InterpreterKind::PyPy)
                .map(|interp| interp.ext_suffix.clone())
                .collect::<Vec<_>>()
        };

        let named = ["pypy3.11", "pypy311_pp80", "pypy312_pp81"].map(PathBuf::from);
        assert_eq!(
            ext_suffixes(&named, false),
            [
                ".pypy311-pp73-x86_64-linux-gnu.so",
                ".pypy311-pp80-x86_64-linux-gnu.so",
                ".pypy312-pp81-x86_64-linux-gnu.so",
            ]
        );
        let found = ext_suffixes(&[], true);
        for ext_suffix in [
            ".pypy311-pp73-x86_64-linux-gnu.so",
            ".pypy311-pp80-x86_64-linux-gnu.so",
            ".pypy312-pp80-x86_64-linux-gnu.so",
            ".pypy312-pp81-x86_64-linux-gnu.so",
        ] {
            assert!(
                found.iter().any(|s| s == ext_suffix),
                "{ext_suffix}: {found:?}"
            );
        }
    }

    #[test]
    fn test_interpreter_spec_pypy_free_threaded_rejected() {
        let err = InterpreterSpec::parse("pypy3.11t").unwrap_err();
        assert!(
            err.to_string().contains("Free-threaded"),
            "expected free-threaded error: {err}"
        );
    }

    #[test]
    fn test_interpreter_spec_graalpy() {
        let spec = InterpreterSpec::parse("graalpy3.10").unwrap().unwrap();
        assert_eq!(spec.kind, InterpreterKind::GraalPy);
        assert_eq!(spec.major, 3);
        assert_eq!(spec.minor, 10);

        let spec = InterpreterSpec::parse("graalpy-3.10").unwrap().unwrap();
        assert_eq!(spec.kind, InterpreterKind::GraalPy);
        assert_eq!(spec.major, 3);
        assert_eq!(spec.minor, 10);
    }

    #[test]
    fn test_interpreter_spec_graalpy_free_threaded_rejected() {
        let err = InterpreterSpec::parse("graalpy3.10t").unwrap_err();
        assert!(
            err.to_string().contains("Free-threaded"),
            "expected free-threaded error: {err}"
        );
    }

    #[test]
    fn test_interpreter_spec_version_less_returns_none() {
        assert!(InterpreterSpec::parse("python").unwrap().is_none());
        assert!(InterpreterSpec::parse("pypy").unwrap().is_none());
        assert!(InterpreterSpec::parse("graalpy").unwrap().is_none());
    }

    #[test]
    fn test_interpreter_spec_unrecognized_name() {
        // Unrecognized interpreter names return None, not an error
        assert!(InterpreterSpec::parse("jython3.9").unwrap().is_none());
        assert!(
            InterpreterSpec::parse("/usr/bin/python3")
                .unwrap()
                .is_none()
        );
        // Windows executable names and bare "python3" without minor version
        assert!(InterpreterSpec::parse("python.exe").unwrap().is_none());
        assert!(InterpreterSpec::parse("python3").unwrap().is_none());
        // Non-ASCII names whose byte length - 4 lands mid-codepoint must not panic
        assert!(InterpreterSpec::parse("pythonéabc").unwrap().is_none());
        assert!(InterpreterSpec::parse("é").unwrap().is_none());
        assert!(InterpreterSpec::parse("é.exe").unwrap().is_none());
        let spec = InterpreterSpec::parse("python3.12.EXE").unwrap().unwrap();
        assert_eq!((spec.major, spec.minor), (3, 12));
    }

    #[test]
    fn test_interpreter_spec_try_parse_filename() {
        let spec = InterpreterSpec::try_parse_filename("python3.14t").unwrap();
        assert_eq!(spec.kind, InterpreterKind::CPython);
        assert_eq!(spec.abiflags, "t");

        let spec = InterpreterSpec::try_parse_filename("pypy3.10").unwrap();
        assert_eq!(spec.kind, InterpreterKind::PyPy);

        // version-less names return None
        assert!(InterpreterSpec::try_parse_filename("python").is_none());

        // unsupported names return None (not error)
        assert!(InterpreterSpec::try_parse_filename("jython3.9").is_none());
    }

    fn pyo3_bridge(stable_abi: Option<crate::StableAbi>) -> BridgeModel {
        BridgeModel::PyO3(PyO3 {
            crate_name: crate::PyO3Crate::PyO3,
            version: semver::Version::new(0, 29, 0),
            stable_abi,
            metadata: None,
        })
    }

    fn probed_candidate(
        kind: InterpreterKind,
        major: usize,
        minor: usize,
        abiflags: &str,
        ext_suffix: &str,
        executable: &str,
    ) -> Candidate {
        Candidate {
            interpreter: PythonInterpreter {
                abi: TargetPythonAbi {
                    major,
                    minor,
                    interpreter_kind: kind,
                    abiflags: abiflags.to_string(),
                    ext_suffix: ext_suffix.to_string(),
                    gil_disabled: abiflags.contains('t'),
                },
                implementation_name: kind.implementation_name().to_string(),
                soabi: TargetPythonAbi::soabi_from_ext_suffix(ext_suffix),
                soabi_platform: None,
                lib_dir: None,
                probe: Some(super::super::InterpreterProbe {
                    executable: PathBuf::from(executable),
                    platform: Some("macosx_14_0_arm64".to_string()),
                    is_prerelease: false,
                }),
            },
            source: CandidateSource::Executable,
        }
    }

    fn combined_abi3_abi3t_metadata() -> cargo_metadata::Metadata {
        let manifest_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("test-crates/pyo3-abi3-and-abi3t/Cargo.toml");
        cargo_metadata::MetadataCommand::new()
            .manifest_path(manifest_path)
            .exec()
            .unwrap()
    }

    #[test]
    fn test_finalize_abi3_combined_abi3_and_abi3t_replaces_pre_315_with_target_sysconfig() {
        // Direction 1: combined `abi3-py38` + `abi3t-py315` cross-compiling to
        // Linux with host 3.14 and 3.15. After `upgrade_bridge_stable_abi`
        // selects `abi3t(3, 15)`, 3.14 becomes version-specific and must be
        // replaced with target Linux sysconfig (no host probe or darwin ext_suffix).
        let mut target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        target.set_cross_compiling(true);
        let metadata = combined_abi3_abi3t_metadata();
        let crate_deps =
            crate::bridge::CrateDependencies::resolve(&metadata, &crate::CargoOptions::default())
                .unwrap();
        let pre_upgrade =
            crate::bridge::find_bridge_with_deps(&metadata, None, &crate_deps).unwrap();
        let user_interps = [PathBuf::from("python3.14"), PathBuf::from("python3.15")];
        let resolver =
            InterpreterResolver::new(&target, &pre_upgrade, None, &user_interps, false, false);

        let candidates = vec![
            probed_candidate(
                InterpreterKind::CPython,
                3,
                14,
                "",
                ".cpython-314-darwin.so",
                "/host/bin/python3.14",
            ),
            probed_candidate(
                InterpreterKind::CPython,
                3,
                15,
                "",
                ".cpython-315-x86_64-linux-gnu.so",
                "/host/bin/python3.15",
            ),
        ];

        let resolved = resolver
            .finalize_abi3(candidates, 3, 8, &|interps| {
                crate::bridge::upgrade_bridge_stable_abi(
                    pre_upgrade.clone(),
                    &crate_deps,
                    None,
                    interps,
                )
            })
            .unwrap();

        assert_eq!(resolved.len(), 2);
        let py314 = &resolved[0];
        assert_eq!((py314.major, py314.minor), (3, 14));
        assert!(
            !py314.runnable(),
            "version-specific 3.14 must not retain host probe after abi3t upgrade"
        );
        assert_eq!(py314.ext_suffix, ".cpython-314-x86_64-linux-gnu.so");

        let py315 = &resolved[1];
        assert_eq!((py315.major, py315.minor), (3, 15));
        assert!(py315.runnable());
    }

    #[test]
    fn test_finalize_abi3_combined_abi3_and_abi3t_keeps_315t_on_android() {
        // Direction 2: combined `abi3-py38` + `abi3t-py315` cross-compiling to
        // Android (not in `TargetPythonAbi::lookup_one`) with `-i /host/python3.15t`
        // must not spuriously bail before `upgrade_bridge_stable_abi` selects
        // `abi3t(3, 15)`.
        let mut target = Target::from_resolved_target_triple("aarch64-linux-android").unwrap();
        target.set_cross_compiling(true);
        let metadata = combined_abi3_abi3t_metadata();
        let crate_deps =
            crate::bridge::CrateDependencies::resolve(&metadata, &crate::CargoOptions::default())
                .unwrap();
        let pre_upgrade =
            crate::bridge::find_bridge_with_deps(&metadata, None, &crate_deps).unwrap();
        let user_interps = [PathBuf::from("/host/bin/python3.15t")];
        let resolver =
            InterpreterResolver::new(&target, &pre_upgrade, None, &user_interps, false, false);

        let candidates = vec![probed_candidate(
            InterpreterKind::CPython,
            3,
            15,
            "t",
            ".cpython-315t-darwin.so",
            "/host/bin/python3.15t",
        )];

        let resolved = resolver
            .finalize_abi3(candidates, 3, 8, &|interps| {
                crate::bridge::upgrade_bridge_stable_abi(
                    pre_upgrade.clone(),
                    &crate_deps,
                    None,
                    interps,
                )
            })
            .unwrap();

        assert_eq!(resolved.len(), 1);
        assert_eq!((resolved[0].major, resolved[0].minor), (3, 15));
        assert!(resolved[0].gil_disabled);
    }

    #[test]
    fn test_handle_abi3_cross_preserves_probed_graalpy_abi_tag() {
        let mut target = Target::from_resolved_target_triple("aarch64-unknown-linux-gnu").unwrap();
        target.set_cross_compiling(true);
        let bridge = pyo3_bridge(Some(crate::StableAbi::from_abi3_version(3, 8)));
        let user_interps = [
            PathBuf::from("/host/bin/graalpy3.11"),
            PathBuf::from("/host/bin/graalpy3.14"),
        ];
        let resolver =
            InterpreterResolver::new(&target, &bridge, None, &user_interps, false, false);

        let candidates = vec![
            probed_candidate(
                InterpreterKind::GraalPy,
                3,
                11,
                "",
                ".graalpy241-311-native-x86_64-darwin.so",
                "/host/bin/graalpy3.11",
            ),
            probed_candidate(
                InterpreterKind::GraalPy,
                3,
                14,
                "",
                ".graalpy260-314-native-x86_64-darwin.so",
                "/host/bin/graalpy3.14",
            ),
        ];

        let converted = resolver.handle_abi3_cross(&bridge, candidates).unwrap();
        assert_eq!(converted.len(), 2);

        // GraalPy 24.1 on Python 3.11 keeps `241` instead of hardcoded `242`.
        assert_eq!(converted[0].source, CandidateSource::Sysconfig);
        assert!(!converted[0].interpreter.runnable());
        assert_eq!(converted[0].interpreter.implementation_name, "graalpy");
        assert_eq!(
            converted[0].interpreter.ext_suffix,
            ".graalpy241-311-native-aarch64-linux.so"
        );

        // GraalPy on Python 3.14 (absent from hardcoded table) succeeds via probed tag.
        assert_eq!(converted[1].source, CandidateSource::Sysconfig);
        assert!(!converted[1].interpreter.runnable());
        assert_eq!(converted[1].interpreter.implementation_name, "graalpy");
        assert_eq!(
            converted[1].interpreter.ext_suffix,
            ".graalpy260-314-native-aarch64-linux.so"
        );
    }

    #[test]
    fn test_interpreter_from_sysconfigdata_graalpy_implementation_name() {
        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let bridge = BridgeModel::Bin(None);
        let resolver = InterpreterResolver::new(&target, &bridge, None, &[], false, false);
        let data = std::collections::HashMap::from([
            ("version_major".to_string(), "3".to_string()),
            ("version_minor".to_string(), "11".to_string()),
            (
                "EXT_SUFFIX".to_string(),
                ".graalpy241-311-native-x86_64-linux.so".to_string(),
            ),
            (
                "SOABI".to_string(),
                "graalpy241-311-native-x86_64-linux".to_string(),
            ),
        ]);
        let interp = resolver.interpreter_from_sysconfigdata(&data).unwrap();
        assert_eq!(interp.interpreter_kind, InterpreterKind::GraalPy);
        assert_eq!(interp.implementation_name, "graalpy");
    }

    #[test]
    fn resolve_single_rejects_multiple_interpreters_for_bin_and_uniffi() {
        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let user_interps = [PathBuf::from("python3.12"), PathBuf::from("python3.13")];

        for (bridge, expected_name) in [
            (BridgeModel::Bin(None), "bin"),
            (BridgeModel::UniFfi, "uniffi"),
            (BridgeModel::Cffi, "cffi"),
        ] {
            let resolver =
                InterpreterResolver::new(&target, &bridge, None, &user_interps, false, false);
            let err = resolver
                .resolve_with_bridge_upgrade(|_| Ok(bridge.clone()))
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "You can only specify one python interpreter for `{expected_name}` bindings"
                )
            );
        }
    }

    #[test]
    fn resolve_abi3_user_interpreter_args_and_current_python_versions() {
        let host_target = Target::from_target_triple(None).unwrap();
        let fixed_abi3_bridge = pyo3_bridge(Some(crate::StableAbi::from_abi3_version(3, 9)));

        let resolver =
            InterpreterResolver::new(&host_target, &fixed_abi3_bridge, None, &[], false, true);
        let (resolved_default, _) = resolver
            .resolve_with_bridge_upgrade(|_| Ok(fixed_abi3_bridge.clone()))
            .unwrap();
        assert!(!resolved_default.is_empty());

        let py310_arg = [PathBuf::from("python3.10")];
        let resolver = InterpreterResolver::new(
            &host_target,
            &fixed_abi3_bridge,
            None,
            &py310_arg,
            false,
            true,
        );
        let (resolved_310, _) = resolver
            .resolve_with_bridge_upgrade(|_| Ok(fixed_abi3_bridge.clone()))
            .unwrap();
        assert_eq!(resolved_310.len(), 1);
        assert_eq!((resolved_310[0].major, resolved_310[0].minor), (3, 10));

        #[cfg(not(windows))]
        for invalid in ["python2.7", "python-does-not-exists"] {
            let arg = [PathBuf::from(invalid)];
            let resolver = InterpreterResolver::new(
                &host_target,
                &fixed_abi3_bridge,
                None,
                &arg,
                false,
                false,
            );
            assert!(
                resolver
                    .resolve_with_bridge_upgrade(|_| Ok(fixed_abi3_bridge.clone()))
                    .is_err(),
                "expected `{invalid}` to fail resolution"
            );
        }

        let mut linux_cross =
            Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        linux_cross.set_cross_compiling(true);
        for invalid in ["python2.7", "python-does-not-exists"] {
            let arg = [PathBuf::from(invalid)];
            let resolver = InterpreterResolver::new(
                &linux_cross,
                &fixed_abi3_bridge,
                None,
                &arg,
                false,
                false,
            );
            assert!(
                resolver
                    .resolve_with_bridge_upgrade(|_| Ok(fixed_abi3_bridge.clone()))
                    .is_err(),
                "expected `{invalid}` to fail cross resolution"
            );
        }

        let current_abi3_bridge = pyo3_bridge(Some(crate::StableAbi {
            kind: StableAbiKind::Abi3,
            version: StableAbiVersion::CurrentPython,
        }));
        for target in [&host_target, &linux_cross] {
            let py312_arg = [PathBuf::from("python3.12")];
            let resolver = InterpreterResolver::new(
                target,
                &current_abi3_bridge,
                None,
                &py312_arg,
                false,
                true,
            );
            let (resolved_current_abi3, _) = resolver
                .resolve_with_bridge_upgrade(|_| Ok(current_abi3_bridge.clone()))
                .unwrap();
            assert_eq!(resolved_current_abi3.len(), 1);
            assert_eq!(
                (
                    resolved_current_abi3[0].major,
                    resolved_current_abi3[0].minor
                ),
                (3, 12)
            );
        }

        let current_abi3t_bridge = pyo3_bridge(Some(crate::StableAbi {
            kind: StableAbiKind::Abi3t,
            version: StableAbiVersion::CurrentPython,
        }));
        for (arg_str, gil_disabled) in [("python3.15", false), ("python3.15t", true)] {
            let arg = [PathBuf::from(arg_str)];
            let resolver = InterpreterResolver::new(
                &linux_cross,
                &current_abi3t_bridge,
                None,
                &arg,
                false,
                true,
            );
            let (resolved, _) = resolver
                .resolve_with_bridge_upgrade(|_| Ok(current_abi3t_bridge.clone()))
                .unwrap();
            assert_eq!(resolved.len(), 1);
            assert_eq!((resolved[0].major, resolved[0].minor), (3, 15));
            assert_eq!(resolved[0].gil_disabled, gil_disabled);
        }
    }

    #[test]
    fn test_finalize_abi3_fallback_placeholder_and_explicit_user_override() {
        let mut linux = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        linux.set_cross_compiling(false);
        let bridge = pyo3_bridge(Some(crate::StableAbi::from_abi3_version(3, 12)));

        // Auto-discovered interpreter below abi3 minimum -> falls back to placeholder (3, 12) (#3061, #3126)
        let old_candidate = vec![probed_candidate(
            InterpreterKind::CPython,
            3,
            10,
            "",
            ".cpython-310-x86_64-linux-gnu.so",
            "/usr/bin/python3.10",
        )];
        let resolver = InterpreterResolver::new(&linux, &bridge, None, &[], false, true);
        let resolved = resolver
            .finalize_abi3(old_candidate.clone(), 3, 12, &|_| Ok(bridge.clone()))
            .unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!((resolved[0].major, resolved[0].minor), (3, 12));
        assert!(!resolved[0].runnable());

        // Empty candidates with no user -i -> placeholder (3, 12) (400d67a712)
        let resolved_empty = resolver
            .finalize_abi3(Vec::new(), 3, 12, &|_| Ok(bridge.clone()))
            .unwrap();
        assert_eq!(resolved_empty.len(), 1);
        assert_eq!((resolved_empty[0].major, resolved_empty[0].minor), (3, 12));
        assert!(!resolved_empty[0].runnable());

        // Explicit user -i preserves requested 3.10 interpreter, and empty candidates errors
        let explicit = [PathBuf::from("python3.10")];
        let explicit_resolver =
            InterpreterResolver::new(&linux, &bridge, None, &explicit, false, true);
        let resolved_explicit = explicit_resolver
            .finalize_abi3(old_candidate, 3, 12, &|_| Ok(bridge.clone()))
            .unwrap();
        assert_eq!(resolved_explicit.len(), 1);
        assert_eq!(
            (resolved_explicit[0].major, resolved_explicit[0].minor),
            (3, 10)
        );
        assert!(
            explicit_resolver
                .finalize_abi3(Vec::new(), 3, 12, &|_| Ok(bridge.clone()))
                .is_err()
        );
    }

    #[test]
    fn test_windows_abi3_discovery_import_lib_and_cross_lib_dir() {
        let mut win = Target::from_resolved_target_triple("x86_64-pc-windows-msvc").unwrap();
        win.set_cross_compiling(false);
        let bridge = pyo3_bridge(Some(crate::StableAbi::from_abi3_version(3, 9)));

        // Keeps discovered candidates when generate-import-lib is enabled (#2333)
        let candidates = vec![
            probed_candidate(
                InterpreterKind::CPython,
                3,
                12,
                "",
                ".cp312-win_amd64.pyd",
                "C:\\Python312\\python.exe",
            ),
            probed_candidate(
                InterpreterKind::PyPy,
                3,
                11,
                "",
                ".pypy311-pp73-win_amd64.pyd",
                "C:\\PyPy311\\python.exe",
            ),
        ];
        let resolver_with_lib = InterpreterResolver::new(&win, &bridge, None, &[], false, true);
        let kept = resolver_with_lib
            .finalize_abi3_windows(candidates, 3, 9)
            .unwrap();
        assert_eq!(kept.len(), 2);

        // Empty candidates + import-lib support -> placeholder (3, 9) with .pyd (43d9438315)
        let placeholder = resolver_with_lib
            .finalize_abi3_windows(Vec::new(), 3, 9)
            .unwrap();
        assert_eq!(placeholder.len(), 1);
        assert_eq!((placeholder[0].major, placeholder[0].minor), (3, 9));
        assert_eq!(placeholder[0].ext_suffix, ".pyd");
        assert!(!placeholder[0].runnable());

        // Empty candidates without import-lib support -> Err (#2333)
        let resolver_no_lib = InterpreterResolver::new(&win, &bridge, None, &[], false, false);
        assert!(
            resolver_no_lib
                .finalize_abi3_windows(Vec::new(), 3, 9)
                .is_err()
        );

        // Per-interpreter sysconfig fallback on Windows without generate-import-lib errors clearly
        let user_spec = [PathBuf::from("python3.12")];
        let win_no_lib_spec =
            InterpreterResolver::new(&win, &bridge, None, &user_spec, false, false);
        let err = win_no_lib_spec
            .find_specified_interpreters_with(|_| Ok(None))
            .unwrap_err();
        assert!(err.to_string().contains("generate-import-lib"), "{err}");

        // Cross-compiling Windows abi3 with PYO3_CROSS_LIB_DIR -> placeholder (917709233b)
        let mut win_cross = Target::from_resolved_target_triple("x86_64-pc-windows-msvc").unwrap();
        win_cross.set_cross_compiling(true);
        let cross_resolver = InterpreterResolver::new(&win_cross, &bridge, None, &[], false, false);
        let (cross_candidates, _) = cross_resolver
            .discover_candidates_with_cross_lib_dir(Some((3, 8)), Some(Path::new("/fake/win/libs")))
            .unwrap();
        assert_eq!(cross_candidates.len(), 1);
        assert_eq!(
            (
                cross_candidates[0].interpreter.major,
                cross_candidates[0].interpreter.minor
            ),
            (3, 8)
        );
        assert_eq!(cross_candidates[0].interpreter.ext_suffix, ".pyd");
    }

    #[test]
    fn test_find_specified_interpreters_per_interpreter_fallback_requires_python_and_path_guard() {
        let mut linux = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        linux.set_cross_compiling(false);
        let non_abi3 = pyo3_bridge(None);

        // Per-interpreter bundled sysconfig fallback keeps probed 3.11 and fills missing 3.12 (#1381)
        let specs = [PathBuf::from("python3.11"), PathBuf::from("python3.12")];
        let resolver = InterpreterResolver::new(&linux, &non_abi3, None, &specs, false, true);
        let host_311 = probed_candidate(
            InterpreterKind::CPython,
            3,
            11,
            "",
            ".cpython-311-x86_64-linux-gnu.so",
            "/usr/bin/python3.11",
        )
        .interpreter;
        let found = resolver
            .find_specified_interpreters_with(|p| {
                if p == Path::new("python3.11") {
                    Ok(Some(host_311.clone()))
                } else {
                    Ok(None)
                }
            })
            .unwrap();
        assert_eq!(found.len(), 2);
        assert!(found[0].runnable());
        assert_eq!((found[0].major, found[0].minor), (3, 11));
        assert!(!found[1].runnable());
        assert_eq!((found[1].major, found[1].minor), (3, 12));

        // Nonexistent path-like -i on native build must NOT match bundled sysconfig (PR #988)
        let bad_path = [PathBuf::from("/nonexistent/dir/python3.12")];
        for bridge in [
            pyo3_bridge(None),
            pyo3_bridge(Some(crate::StableAbi::from_abi3_version(3, 9))),
        ] {
            let bad_resolver =
                InterpreterResolver::new(&linux, &bridge, None, &bad_path, false, true);
            let err = bad_resolver
                .resolve_with_bridge_upgrade(|_| Ok(bridge.clone()))
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains("/nonexistent/dir/python3.12 is not a valid python interpreter"),
                "unexpected error: {err}"
            );
        }

        // Default interpreter filtered by requires-python (#3108 / #3107)
        let req: pep440_rs::VersionSpecifiers = ">=3.99".parse().unwrap();
        let abi3_bridge = pyo3_bridge(Some(crate::StableAbi::from_abi3_version(3, 9)));
        let req_resolver =
            InterpreterResolver::new(&linux, &abi3_bridge, Some(&req), &[], false, true);
        let filtered = req_resolver
            .find_specified_interpreters_with(|_| Ok(Some(host_311.clone())))
            .unwrap();
        assert!(filtered.is_empty());
    }

    #[test]
    fn test_discover_cross_sysconfig_rejects_versionless_python_and_nonexistent_path() {
        let mut win_cross = Target::from_resolved_target_triple("x86_64-pc-windows-msvc").unwrap();
        win_cross.set_cross_compiling(true);
        let bridge = pyo3_bridge(None);

        // Versionless `-i python` rejected cleanly (#1891)
        let py_only = [PathBuf::from("python")];
        let resolver = InterpreterResolver::new(&win_cross, &bridge, None, &py_only, false, true);
        let err = resolver
            .resolve_with_bridge_upgrade(|_| Ok(bridge.clone()))
            .unwrap_err();
        assert!(
            err.to_string().contains(
                "Please check that both major and minor python version have been specified"
            ),
            "unexpected error: {err}"
        );

        // Path-like nonexistent `-i /nonexistent/dir/python3.12` rejected (8f8803b438)
        let bad_path = [PathBuf::from("/nonexistent/dir/python3.12")];
        let resolver_bad =
            InterpreterResolver::new(&win_cross, &bridge, None, &bad_path, false, true);
        let err = resolver_bad
            .resolve_with_bridge_upgrade(|_| Ok(bridge.clone()))
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("/nonexistent/dir/python3.12 is not a valid python interpreter"),
            "unexpected error: {err}"
        );

        // Bare `python3.12` resolves via bundled sysconfig
        let bare = [PathBuf::from("python3.12")];
        let resolver_ok = InterpreterResolver::new(&win_cross, &bridge, None, &bare, false, true);
        let (resolved, _) = resolver_ok
            .resolve_with_bridge_upgrade(|_| Ok(bridge.clone()))
            .unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!((resolved[0].major, resolved[0].minor), (3, 12));
    }

    #[test]
    fn test_interpreter_from_sysconfigdata_pypy_and_unknown_soabi() {
        let target = Target::from_resolved_target_triple("aarch64-unknown-linux-gnu").unwrap();
        let bridge = pyo3_bridge(None);
        let resolver = InterpreterResolver::new(&target, &bridge, None, &[], false, true);

        let mut pypy_data = std::collections::HashMap::new();
        pypy_data.insert("version_major".to_string(), "3".to_string());
        pypy_data.insert("version_minor".to_string(), "10".to_string());
        pypy_data.insert("ABIFLAGS".to_string(), String::new());
        pypy_data.insert(
            "SOABI".to_string(),
            "pypy310-pp73-aarch64-linux-gnu".to_string(),
        );
        pypy_data.insert(
            "EXT_SUFFIX".to_string(),
            ".pypy310-pp73-aarch64-linux-gnu.so".to_string(),
        );
        let pypy = resolver.interpreter_from_sysconfigdata(&pypy_data).unwrap();
        assert_eq!(pypy.interpreter_kind, InterpreterKind::PyPy);
        assert_eq!(pypy.implementation_name, "pypy");

        let mut unknown = pypy_data;
        unknown.insert("SOABI".to_string(), "jython-310".to_string());
        assert!(resolver.interpreter_from_sysconfigdata(&unknown).is_err());
    }

    #[test]
    fn filter_prereleases_skips_by_default_and_keeps_when_allowed() {
        let mut stable = probed_candidate(
            InterpreterKind::CPython,
            3,
            13,
            "",
            ".cpython-313-darwin.so",
            "/usr/bin/python3.13",
        )
        .into_interpreter();
        stable.probe.as_mut().unwrap().is_prerelease = false;

        let mut prerelease = probed_candidate(
            InterpreterKind::CPython,
            3,
            15,
            "",
            ".cpython-315-darwin.so",
            "/usr/bin/python3.15",
        )
        .into_interpreter();
        prerelease.probe.as_mut().unwrap().is_prerelease = true;

        let skipped = filter_prereleases(vec![stable.clone(), prerelease.clone()], false);
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].minor, 13);

        let kept = filter_prereleases(vec![stable, prerelease], true);
        assert_eq!(kept.len(), 2);
    }
}
