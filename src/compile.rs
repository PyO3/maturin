#[cfg(feature = "zig")]
use crate::PlatformTag;
use crate::python_interpreter::InterpreterKind;
use crate::target::{RUST_1_64_0, RUST_1_93_0, rustc_macosx_target_version};
use crate::{BridgeModel, BuildContext, PythonInterpreter, Target};
use anyhow::{Context, Result, anyhow, bail};
use cargo_metadata::CrateType;
use fat_macho::FatWriter;
use fs_err::{self as fs, File};
use normpath::PathExt;
use std::collections::{HashMap, HashSet};
use std::env;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str;
use tracing::{debug, instrument, trace};

/// The first version of pyo3 that supports building Windows abi3 wheel
/// without `PYO3_NO_PYTHON` environment variable
const PYO3_ABI3_NO_PYTHON_VERSION: (u64, u64, u64) = (0, 16, 4);

/// The first version of pyo3 that has a target_abi parameter in build
/// configuration files
const PYO3_TARGET_ABI_PARAMETER_VERSION: (u64, u64, u64) = (0, 29, 0);

/// crate types excluding `bin`, `cdylib` and `proc-macro`
pub(crate) const LIB_CRATE_TYPES: [CrateType; 4] = [
    CrateType::Lib,
    CrateType::DyLib,
    CrateType::RLib,
    CrateType::StaticLib,
];

const MISSING_CDYLIB_HINT: &str =
    "Did you miss crate-type = [\"cdylib\"] in the lib section of your Cargo.toml?";

pub(crate) fn missing_cdylib_message(arch: Option<&str>) -> String {
    match arch {
        Some(arch) => {
            let article = if arch == "aarch64" { "an" } else { "a" };
            format!("Cargo didn't build {article} {arch} cdylib. {MISSING_CDYLIB_HINT}")
        }
        None => format!("Cargo didn't build a cdylib. {MISSING_CDYLIB_HINT}"),
    }
}

pub(crate) fn missing_cdylib_error(arch: Option<&str>) -> anyhow::Error {
    anyhow!("{}", missing_cdylib_message(arch))
}

/// A single-architecture thin binary artifact for universal2 builds.
///
/// Used during macOS wheel repair to analyze dependencies per-architecture,
/// since lddtree can only analyze one arch at a time from a fat binary.
#[derive(Debug, Clone)]
pub struct ThinArtifact {
    /// Target architecture name (e.g., "arm64", "x86_64")
    pub arch: String,
    /// Path to the thin binary
    pub path: PathBuf,
    /// Library search paths for this architecture
    pub linked_paths: Vec<String>,
}

/// State of the artifact's cargo output path during the wheel build.
///
/// `BuildArtifact::path` always points at the file the build pipeline is
/// currently working with (initially the cargo output path itself, then
/// the staged copy in `target/maturin/`). This enum tracks the state of
/// the *original* cargo output path — the one cargo wrote to and that
/// cargo's incremental cache, IDEs, and CI scripts will read after the
/// build completes — so [`finalize_staged_artifacts`] and
/// [`copy_back_cargo_outputs`] can dispatch on a typed state instead of
/// stat-ing the filesystem and inferring the staging mode from
/// `cargo_output.exists()`. The typed state makes the contract between
/// `stage_file`, `copy_back_cargo_outputs`, and `finalize_staged_artifacts`
/// impossible to violate silently — see #2969 / #3111.
///
/// [`copy_back_cargo_outputs`]: crate::build_context::repair::copy_back_cargo_outputs
/// [`finalize_staged_artifacts`]: crate::build_context::repair::finalize_staged_artifacts
#[derive(Debug, Clone)]
pub enum CargoOutputState {
    /// The artifact has not been staged: it is still at its original
    /// cargo output path. Initial state set by every `BuildArtifact`
    /// constructor.
    NotStaged,
    /// `stage_file` renamed the artifact away from cargo's path; the
    /// cargo output path is currently empty and finalize must rename
    /// the staged file back to it.
    Renamed {
        /// The cargo output path the staged artifact must be returned to.
        cargo_output: PathBuf,
    },
    /// `stage_file` reflinked/copied to staging because rename hit
    /// `ErrorKind::CrossesDevices`; the cargo output path still holds
    /// the unpatched original. Finalize just drops the staged duplicate.
    Mirrored {
        /// The cargo output path that already holds the unpatched bytes.
        cargo_output: PathBuf,
    },
    /// `copy_back_cargo_outputs` has restored unpatched bytes at the
    /// cargo output path and the staged artifact is about to be (or has
    /// been) rewritten in place by the platform repairer. Finalize must
    /// NOT touch the cargo output path on this artifact — see #2969.
    Patched,
}

/// A cargo build artifact
#[derive(Debug, Clone)]
pub struct BuildArtifact {
    /// Path to the build artifact
    pub path: PathBuf,
    /// Path to the Windows import library (.dll.lib or .dll.a), if any
    pub import_lib_path: Option<PathBuf>,
    /// Path to the debug info file (.pdb on Windows, .dSYM on macOS, .dwp on Linux), if any
    pub debuginfo_path: Option<PathBuf>,
    /// Array of paths to include in the library search path, as indicated by
    /// the `cargo:rustc-link-search` instruction.
    pub linked_paths: Vec<String>,
    /// For universal2 builds: per-architecture thin binaries used for accurate
    /// per-arch dependency analysis during macOS wheel repair.
    pub thin_artifacts: Vec<ThinArtifact>,
    /// Tracks where the artifact lives relative to its original cargo
    /// output path. Initially `NotStaged`; transitioned by `stage_file`
    /// (to `Renamed` or `Mirrored`), `copy_back_cargo_outputs` (to
    /// `Patched`), and consumed by `finalize_staged_artifacts`. See
    /// [`CargoOutputState`] for the per-variant meaning.
    pub staging: CargoOutputState,
}

/// Result of compiling one or more cargo targets.
#[derive(Debug, Clone)]
pub struct CompileResult {
    /// Per-target mapping from crate type to build artifact.
    pub artifacts: Vec<HashMap<CrateType, BuildArtifact>>,
    /// Map of package name to OUT_DIR path from build script execution.
    pub out_dirs: HashMap<String, PathBuf>,
}

/// Builds the rust crate into a native module (i.e. an .so or .dll) for a
/// specific python version. Returns a mapping from crate type (e.g. cdylib)
/// to artifact location.
pub fn compile(
    context: &BuildContext,
    python_interpreter: Option<&PythonInterpreter>,
    targets: &[cargo_metadata::Target],
) -> Result<CompileResult> {
    if context.project.universal2 {
        compile_universal2(context, python_interpreter, targets)
    } else {
        compile_targets(context, python_interpreter, targets)
    }
}

/// Filter cargo targets based on bridge model and optional configuration.
pub(crate) fn filter_cargo_targets(
    cargo_metadata: &cargo_metadata::Metadata,
    bridge: &BridgeModel,
    config_targets: Option<&[crate::pyproject_toml::CargoTarget]>,
) -> Result<Vec<cargo_metadata::Target>> {
    let root_pkg = cargo_metadata
        .root_package()
        .ok_or_else(|| anyhow!("No root package found in cargo metadata"))?;
    let resolved_features: Vec<String> = cargo_metadata
        .resolve
        .as_ref()
        .and_then(|resolve| resolve.nodes.iter().find(|&node| node.id == root_pkg.id))
        .map(|node| node.features.iter().map(|f| f.to_string()).collect())
        .unwrap_or_default();
    let mut targets: Vec<_> = root_pkg
        .targets
        .iter()
        .filter(|&target| match bridge {
            BridgeModel::Bin(_) => {
                let is_bin = target.is_bin();
                if target.required_features.is_empty() {
                    is_bin
                } else {
                    // Check all required features are enabled for this bin target
                    is_bin
                        && target
                            .required_features
                            .iter()
                            .all(|f| resolved_features.contains(f))
                }
            }
            _ => target.crate_types.contains(&CrateType::CDyLib),
        })
        .cloned()
        .collect();
    if targets.is_empty() && !bridge.is_bin() {
        // No `crate-type = ["cdylib"]` in `Cargo.toml`
        // Let's try compile one of the target with `--crate-type cdylib`
        let lib_target = root_pkg.targets.iter().find(|target| {
            target
                .crate_types
                .iter()
                .any(|crate_type| LIB_CRATE_TYPES.contains(crate_type))
        });
        if let Some(target) = lib_target {
            targets.push(target.clone());
        }
    }

    // Filter targets by config_targets
    if let Some(config_targets) = config_targets {
        targets.retain(|target| {
            config_targets.iter().any(|config_target| {
                let name_eq = config_target.name == target.name;
                match &config_target.kind {
                    Some(kind) => name_eq && target.crate_types.contains(&CrateType::from(*kind)),
                    None => name_eq,
                }
            })
        });
        if targets.is_empty() {
            bail!(
                "No Cargo targets matched by `package.metadata.maturin.targets`, please check your `Cargo.toml`"
            );
        } else {
            let target_names = targets
                .iter()
                .map(|target| target.name.as_str())
                .collect::<Vec<_>>();
            crate::ui::status!(
                "🎯 Found {} Cargo targets in `Cargo.toml`: {}",
                targets.len(),
                target_names.join(", ")
            );
        }
    }

    Ok(targets)
}

/// Build an universal2 wheel for macos which contains both an x86 and an aarch64 binary
fn compile_universal2(
    context: &BuildContext,
    python_interpreter: Option<&PythonInterpreter>,
    targets: &[cargo_metadata::Target],
) -> Result<CompileResult> {
    let mut aarch64_context = context.clone();
    aarch64_context.project.target = Target::from_resolved_target_triple("aarch64-apple-darwin")?;

    let aarch64_result = compile_targets(&aarch64_context, python_interpreter, targets)
        .context("Failed to build a aarch64 library through cargo")?;
    let mut x86_64_context = context.clone();
    x86_64_context.project.target = Target::from_resolved_target_triple("x86_64-apple-darwin")?;

    let x86_64_result = compile_targets(&x86_64_context, python_interpreter, targets)
        .context("Failed to build a x86_64 library through cargo")?;

    let mut universal_artifacts = Vec::with_capacity(targets.len());
    let build_type = if context.project.bridge().is_bin() {
        CrateType::Bin
    } else {
        CrateType::CDyLib
    };
    for (aarch64_artifact, x86_64_artifact) in aarch64_result
        .artifacts
        .iter()
        .zip(&x86_64_result.artifacts)
    {
        let aarch64_artifact = aarch64_artifact.get(&build_type).cloned().ok_or_else(|| {
            if build_type == CrateType::CDyLib {
                missing_cdylib_error(Some("aarch64"))
            } else {
                anyhow!("Cargo didn't build an aarch64 bin.")
            }
        })?;
        let x86_64_artifact = x86_64_artifact.get(&build_type).cloned().ok_or_else(|| {
            if build_type == CrateType::CDyLib {
                missing_cdylib_error(Some("x86_64"))
            } else {
                anyhow!("Cargo didn't build a x86_64 bin.")
            }
        })?;
        // Create a universal2 dylib without clobbering either thin binary.
        // Only strip `aarch64-apple-darwin` within `target_dir` so an ancestor
        // directory sharing that name is never stripped.
        let mut output_path = aarch64_artifact
            .path
            .strip_prefix(&context.project.target_dir)
            .ok()
            .and_then(|rel| {
                let mut comps = rel.components();
                match comps.next() {
                    Some(std::path::Component::Normal(s)) if s == "aarch64-apple-darwin" => {
                        Some(context.project.target_dir.join(comps.as_path()))
                    }
                    _ => None,
                }
            })
            .unwrap_or_else(|| aarch64_artifact.path.clone());
        if output_path == aarch64_artifact.path {
            let file_name = aarch64_artifact
                .path
                .file_name()
                .context("aarch64 artifact path has no file name")?;
            output_path = ensure_target_maturin_dir(&context.project.target_dir)?
                .join("universal2")
                .join(file_name);
        }
        if let Some(parent) = output_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut writer = FatWriter::new();
        let aarch64_file = fs::read(&aarch64_artifact.path)?;
        let x86_64_file = fs::read(&x86_64_artifact.path)?;
        writer
            .add(aarch64_file)
            .map_err(|e| anyhow!("Failed to add aarch64 cdylib: {:?}", e))?;
        writer
            .add(x86_64_file)
            .map_err(|e| anyhow!("Failed to add x86_64 cdylib: {:?}", e))?;
        writer
            .write_to_file(&output_path)
            .map_err(|e| anyhow!("Failed to create universal cdylib: {:?}", e))?;

        let mut result = HashMap::new();
        // Union linked_paths from both architectures for editable installs
        // (patch_editable uses these to set RPATH to cargo target dirs).
        // Use a HashSet to deduplicate in O(n) instead of O(n²).
        let mut seen_paths: HashSet<&str> = HashSet::new();
        let mut linked_paths = Vec::new();
        for p in aarch64_artifact
            .linked_paths
            .iter()
            .chain(&x86_64_artifact.linked_paths)
        {
            if seen_paths.insert(p.as_str()) {
                linked_paths.push(p.clone());
            }
        }
        // Store per-arch thin binaries for accurate dependency analysis.
        // Each arch may have different dependencies (e.g., arch-specific
        // native libraries), and lddtree can only analyze one arch at a time.
        let thin_artifacts = vec![
            ThinArtifact {
                arch: "arm64".to_string(),
                path: aarch64_artifact.path.clone(),
                linked_paths: aarch64_artifact.linked_paths.clone(),
            },
            ThinArtifact {
                arch: "x86_64".to_string(),
                path: x86_64_artifact.path.clone(),
                linked_paths: x86_64_artifact.linked_paths.clone(),
            },
        ];
        let universal_artifact = BuildArtifact {
            path: output_path,
            import_lib_path: None,
            debuginfo_path: None,
            linked_paths,
            thin_artifacts,
            staging: CargoOutputState::NotStaged,
        };
        result.insert(build_type.clone(), universal_artifact);
        universal_artifacts.push(result);
    }
    // Note: we use x86_64 OUT_DIR paths for universal2 builds.
    // OUT_DIR files are expected to be architecture-independent (e.g. generated
    // Python code or data); architecture-specific generated files are not
    // supported in universal2 mode.
    Ok(CompileResult {
        artifacts: universal_artifacts,
        out_dirs: x86_64_result.out_dirs,
    })
}

fn compile_targets(
    context: &BuildContext,
    python_interpreter: Option<&PythonInterpreter>,
    targets: &[cargo_metadata::Target],
) -> Result<CompileResult> {
    let mut artifacts = Vec::with_capacity(targets.len());
    let mut out_dirs = HashMap::new();
    for cargo_target in targets {
        let build_command = cargo_build_command(context, python_interpreter, cargo_target)?;
        let (target_artifacts, target_out_dirs) = compile_target(context, build_command)?;
        artifacts.push(target_artifacts);
        out_dirs.extend(target_out_dirs);
    }
    Ok(CompileResult {
        artifacts,
        out_dirs,
    })
}

fn cargo_build_command(
    context: &BuildContext,
    python_interpreter: Option<&PythonInterpreter>,
    cargo_target: &cargo_metadata::Target,
) -> Result<Command> {
    use crate::pyproject_toml::{FeatureConditionEnv, FeatureSpec};

    let target = &context.project.target;

    let user_specified_target = if target.user_specified {
        Some(target.target_triple().to_string())
    } else {
        None
    };
    let mut cargo_options = context.project.cargo_options.clone();

    // Resolve conditional features based on the target Python version and implementation
    if let Some(interpreter) = python_interpreter {
        let env = FeatureConditionEnv {
            major: interpreter.major,
            minor: interpreter.minor,
            implementation_name: &interpreter.implementation_name,
        };
        let extra = FeatureSpec::resolve_conditional(&context.project.conditional_features, &env);
        if !extra.is_empty() {
            debug!(
                "Enabling conditional features for Python {} {}.{}: {}",
                interpreter.implementation_name,
                interpreter.major,
                interpreter.minor,
                extra.join(", ")
            );
            for feature in extra {
                if !cargo_options.features.contains(&feature) {
                    cargo_options.features.push(feature);
                }
            }
        }
    }

    let mut cargo_rustc = cargo_options.into_rustc_options(user_specified_target);
    cargo_rustc.message_format = vec!["json-render-diagnostics".to_string()];

    // Add `--crate-type cdylib` if available
    if cargo_target
        .crate_types
        .iter()
        .any(|crate_type| LIB_CRATE_TYPES.contains(crate_type))
    {
        // `--crate-type` is stable since Rust 1.64.0
        // See https://github.com/rust-lang/cargo/pull/10838
        if target.rustc_version.semver >= RUST_1_64_0 {
            debug!("Setting crate_type to cdylib for Rust >= 1.64.0");
            cargo_rustc.crate_type = vec!["cdylib".to_string()];
        }
    }

    let target_triple = target.target_triple();

    let manifest_dir = context
        .project
        .manifest_path
        .parent()
        .context("Cargo manifest path has no parent directory")?;
    let mut rustflags = cargo_config2::Config::load_with_cwd(manifest_dir)?
        .rustflags(target_triple)?
        .unwrap_or_default();
    let original_rustflags = rustflags.flags.clone();

    // Inject PGO flags if a PGO build phase is active
    if let Some(ref pgo_phase) = context.artifact.pgo_phase {
        match pgo_phase {
            crate::pgo::PgoPhase::Generate(profdata_dir) => {
                rustflags
                    .flags
                    .push(format!("-Cprofile-generate={}", profdata_dir.display()));
            }
            crate::pgo::PgoPhase::Use(profdata_path) => {
                rustflags
                    .flags
                    .push(format!("-Cprofile-use={}", profdata_path.display()));
            }
        }
    }

    let bridge_model = context.project.bridge();
    configure_bin_lib_flags(
        &mut cargo_rustc,
        &mut rustflags,
        cargo_target,
        bridge_model,
        target,
    );

    configure_platform_linker_args(
        &mut cargo_rustc,
        &mut rustflags,
        target,
        bridge_model,
        &context.project.module_name,
        python_interpreter,
        #[cfg(feature = "zig")]
        context.python.zig,
        #[cfg(feature = "zig")]
        &context.project.target_dir,
    )?;

    if context.artifact.strip {
        // https://doc.rust-lang.org/rustc/codegen-options/index.html#strip
        cargo_rustc
            .args
            .extend(["-C".to_string(), "strip=symbols".to_string()]);
    }

    configure_debuginfo_flags(&mut rustflags, target, context.artifact.include_debuginfo)?;

    let mut build_command = create_build_command(context, cargo_rustc, target_triple)?;
    // Prevent PEP 517 IPC variables from leaking into build scripts or nested builds.
    build_command
        .env_remove("MATURIN_PEP517_METADATA_DIR")
        .env_remove("MATURIN_PEP517_RESULT_FILE");

    if !rustflags.flags.is_empty() && rustflags.flags != original_rustflags {
        build_command.env("CARGO_ENCODED_RUSTFLAGS", rustflags.encode()?);
    }

    configure_pyo3_env(
        &mut build_command,
        context,
        python_interpreter,
        bridge_model,
        target,
        target_triple,
    )?;

    Ok(build_command)
}

/// Configure --bin / --lib flags and musl-related rustflags.
fn configure_bin_lib_flags(
    cargo_rustc: &mut cargo_options::Rustc,
    rustflags: &mut cargo_config2::Flags,
    cargo_target: &cargo_metadata::Target,
    bridge_model: &BridgeModel,
    target: &Target,
) {
    match bridge_model {
        BridgeModel::Bin(..) => {
            cargo_rustc.bin.push(cargo_target.name.clone());
        }
        BridgeModel::Cffi | BridgeModel::UniFfi | BridgeModel::PyO3 { .. } => {
            cargo_rustc.lib = true;
            // https://github.com/rust-lang/rust/issues/59302#issue-422994250
            // We must only do this for libraries as it breaks binaries
            // For some reason this value is ignored when passed as rustc argument
            if target.is_musl_libc()
                && !rustflags
                    .flags
                    .iter()
                    .any(|f| f == "target-feature=-crt-static")
            {
                debug!("Setting `-C target-features=-crt-static` for musl dylib");
                rustflags.push("-C");
                rustflags.push("target-feature=-crt-static");
            }
        }
    }
}

/// Configure platform-specific linker arguments (macOS/iOS PyO3, Emscripten, Windows GNU + zig).
#[allow(clippy::too_many_arguments)]
fn configure_platform_linker_args(
    cargo_rustc: &mut cargo_options::Rustc,
    rustflags: &mut cargo_config2::Flags,
    target: &Target,
    bridge_model: &BridgeModel,
    module_name: &str,
    python_interpreter: Option<&PythonInterpreter>,
    #[cfg(feature = "zig")] zig: bool,
    #[cfg(feature = "zig")] target_dir: &Path,
) -> Result<()> {
    if target.is_macos() || target.is_ios() {
        if let BridgeModel::PyO3 { .. } = bridge_model {
            if target.is_macos() {
                configure_macos_pyo3_linker_args(rustflags);
            }
            configure_apple_pyo3_linker_args(
                cargo_rustc,
                target,
                bridge_model,
                module_name,
                python_interpreter,
            )?;
        }
    } else if target.is_android() {
        if let BridgeModel::PyO3 { .. } = bridge_model
            && let Some(interpreter) = python_interpreter
        {
            configure_android_pyo3_linker_args(
                cargo_rustc,
                bridge_model,
                interpreter,
                user_pyo3_config_file(),
            );
        }
    } else if target.is_emscripten() {
        configure_emscripten_args(cargo_rustc, rustflags, target);
    }

    // When using zig as the linker for windows-gnu targets, the PyInit symbol
    // is not exported. Work around this by generating a .def file that explicitly
    // exports the symbol.
    // See https://github.com/PyO3/maturin/issues/922
    #[cfg(feature = "zig")]
    if zig
        && target.is_windows()
        && !target.is_msvc()
        && matches!(bridge_model, BridgeModel::PyO3 { .. } | BridgeModel::Cffi)
    {
        let py_init = format!("PyInit_{module_name}");
        let maturin_dir = ensure_target_maturin_dir(target_dir)?;
        let def_path = maturin_dir.join(format!("{module_name}.def"));
        let def_contents = format!("LIBRARY {module_name}\nEXPORTS\n    {py_init}\n");
        if let Err(e) = fs::write(&def_path, def_contents) {
            crate::ui::warning!(
                "⚠️  Warning: Failed to write .def file for zig windows-gnu workaround: {e}"
            );
        } else {
            debug!(
                "Generated .def file at {} for zig windows-gnu export workaround",
                def_path.display()
            );
            rustflags.push("-C");
            rustflags.push(format!("link-arg={}", def_path.display()));
        }
    }
    Ok(())
}

/// Allow unresolved Python symbols in macOS PyO3 extension modules; they are
/// resolved against the host interpreter at load time.
///
/// Passed via `CARGO_ENCODED_RUSTFLAGS` so they apply to all crates in the
/// dependency graph, not just the top-level crate. This fixes link errors when
/// a dependency also uses pyo3 with a cdylib target.
/// See https://github.com/PyO3/maturin/issues/1080
///
/// Not used on iOS, where extension modules link against `Python.framework`.
fn configure_macos_pyo3_linker_args(rustflags: &mut cargo_config2::Flags) {
    let has_undefined = rustflags
        .flags
        .iter()
        .any(|f| f == "link-arg=-undefined" || f == "-Clink-arg=-undefined");
    let has_dynamic_lookup = rustflags
        .flags
        .iter()
        .any(|f| f == "link-arg=dynamic_lookup" || f == "-Clink-arg=dynamic_lookup");
    if !has_undefined {
        rustflags.push("-C");
        rustflags.push("link-arg=-undefined");
    }
    if !has_dynamic_lookup {
        rustflags.push("-C");
        rustflags.push("link-arg=dynamic_lookup");
    }
}

/// Set the LC_ID_DYLIB (install name) of Apple (macOS, iOS) PyO3 extension
/// modules to `@rpath/<final .so name>`.
///
/// Without this, the install name is rustc's default: an absolute path into
/// the build machine's `target/` directory, which leaks build paths and
/// refers to a non-existent library.
/// See https://github.com/PyO3/pyo3/issues/88#issuecomment-337744403
/// See https://github.com/PyO3/setuptools-rust/issues/106 for detail
fn configure_apple_pyo3_linker_args(
    cargo_rustc: &mut cargo_options::Rustc,
    target: &Target,
    bridge_model: &BridgeModel,
    module_name: &str,
    python_interpreter: Option<&PythonInterpreter>,
) -> Result<()> {
    // install_name is specific to the top-level output, so keep it in cargo_rustc.args
    let stable_abi_suffix = if let Some(i) = python_interpreter {
        bridge_model
            .stable_abi_for_interpreter(i)
            .map(|stable_abi| {
                let min_version = stable_abi
                    .version
                    .min_version()
                    .unwrap_or((i.major as u8, i.minor as u8));
                target.stable_abi_extension_suffix(stable_abi.kind, min_version, Some(i))
            })
    } else {
        bridge_model
            .pyo3()
            .and_then(|p| p.stable_abi)
            .and_then(|stable_abi| {
                let min_version = stable_abi.version.min_version()?;
                Some(target.stable_abi_extension_suffix(stable_abi.kind, min_version, None))
            })
    };

    let so_filename = if let Some(suffix) = stable_abi_suffix {
        format!("{module_name}{suffix}")
    } else {
        python_interpreter
            .context("missing python interpreter for non-abi3 wheel build")?
            .get_library_name(module_name)
    };
    let dylib_install_name = format!("link-args=-Wl,-install_name,@rpath/{so_filename}");
    let install_name_args = ["-C".to_string(), dylib_install_name];
    debug!(
        "Setting Apple install_name via cargo rustc args: {:?}",
        install_name_args
    );
    cargo_rustc.args.extend(install_name_args);
    Ok(())
}

/// Force `DT_NEEDED` for `libpython3.so` on Android stable-ABI PyO3 builds.
///
/// CPython's `libpython3.so` on Android is an empty ELF stub that exports no
/// symbols of its own and only carries a `DT_NEEDED` entry for
/// `libpython3.X.so`. Because `rustc` passes `--as-needed` before native
/// libraries on GNU-like ELF targets, the linker silently drops `libpython3.so`
/// from `DT_NEEDED` when it is only passed via `cargo:rustc-link-lib=python3`,
/// causing `dlopen` to fail at runtime with unresolved `Py*` symbols.
///
/// Repeating `-lpython3` inside `--push-state,--no-as-needed` / `--pop-state`
/// in `cargo rustc` arguments ensures the top-level `cdylib` retains
/// `DT_NEEDED: libpython3.so` and restores the linker's previous `--as-needed`
/// state afterwards (passing `--no-as-needed` alone would not work because
/// `rustc` appends user `-C link-arg` flags after upstream
/// `cargo:rustc-link-lib` flags, and
/// `cargo:rustc-link-lib=dylib:-as-needed=...` is still unstable). These are
/// `cargo rustc` arguments rather than rustflags so they only apply to the
/// extension module, not to build scripts or dependencies.
/// See https://github.com/PyO3/maturin/issues/3376
fn configure_android_pyo3_linker_args(
    cargo_rustc: &mut cargo_options::Rustc,
    bridge_model: &BridgeModel,
    interpreter: &PythonInterpreter,
    user_pyo3_config_file: bool,
) {
    // Only stable-ABI builds link the symbol-less `libpython3.so` stub;
    // version-specific builds link `libpython3.X.so`, which `--as-needed`
    // keeps. Without a maturin-generated config, PyO3 probes the interpreter
    // and links the versioned library as well.
    if interpreter.interpreter_kind != InterpreterKind::CPython
        || bridge_model
            .stable_abi_for_interpreter(interpreter)
            .is_none()
        || !should_generate_pyo3_config(bridge_model, interpreter, user_pyo3_config_file)
    {
        return;
    }
    let lib_arg = format!("link-arg=-lpython{}", interpreter.major);
    let android_args = [
        "-C".to_string(),
        "link-arg=-Wl,--push-state,--no-as-needed".to_string(),
        "-C".to_string(),
        lib_arg,
        "-C".to_string(),
        "link-arg=-Wl,--pop-state".to_string(),
    ];
    debug!(
        "Setting Android stable-ABI libpython linker args: {:?}",
        android_args
    );
    cargo_rustc.args.extend(android_args);
}

/// Returns the PyO3 version as a comparable tuple, or `(0, 0, 0)` for non-PyO3
/// bridges.
fn pyo3_version(bridge_model: &BridgeModel) -> (u64, u64, u64) {
    bridge_model
        .pyo3()
        .map(|pyo3| (pyo3.version.major, pyo3.version.minor, pyo3.version.patch))
        .unwrap_or((0, 0, 0))
}

/// Returns whether the user supplied their own `PYO3_CONFIG_FILE`.
fn user_pyo3_config_file() -> bool {
    env::var_os("PYO3_CONFIG_FILE").is_some()
}

/// Returns whether maturin will generate a `PYO3_CONFIG_FILE` for this build.
///
/// `user_pyo3_config_file` is passed in rather than read from the environment
/// so callers (and tests) control it explicitly.
fn should_generate_pyo3_config(
    bridge_model: &BridgeModel,
    interpreter: &PythonInterpreter,
    user_pyo3_config_file: bool,
) -> bool {
    let force_target_abi = bridge_model
        .stable_abi_for_interpreter(interpreter)
        .is_some()
        && pyo3_version(bridge_model) >= PYO3_TARGET_ABI_PARAMETER_VERSION;
    bridge_model.is_pyo3() && (force_target_abi || !interpreter.runnable) && !user_pyo3_config_file
}

/// Configure Emscripten-specific linker arguments and rustflags.
fn configure_emscripten_args(
    cargo_rustc: &mut cargo_options::Rustc,
    rustflags: &mut cargo_config2::Flags,
    target: &Target,
) {
    // The -Z link-native-libraries=no flag is needed for older Rust versions
    // where Emscripten builds fail without it due to the behavior that it links
    // libc automatically.
    // From Rust 1.93.0, it is possible to build Emscripten with stable toolchain
    // and this flag can be and should be removed.
    if target.rustc_version.semver < RUST_1_93_0
        && !rustflags
            .flags
            .iter()
            .any(|f| f.contains("link-native-libraries"))
    {
        debug!("Setting `-Z link-native-libraries=no` for Emscripten (rust < 1.93.0)");
        rustflags.push("-Z");
        rustflags.push("link-native-libraries=no");
    }
    let mut emscripten_args = Vec::new();
    // Allow user to override these default settings
    if !cargo_rustc
        .args
        .iter()
        .any(|arg| arg.contains("SIDE_MODULE"))
    {
        emscripten_args.push("-C".to_string());
        emscripten_args.push("link-arg=-sSIDE_MODULE=2".to_string());
    }
    if !cargo_rustc
        .args
        .iter()
        .any(|arg| arg.contains("WASM_BIGINT"))
    {
        emscripten_args.push("-C".to_string());
        emscripten_args.push("link-arg=-sWASM_BIGINT".to_string());
    }
    debug!(
        "Setting additional linker args for Emscripten: {:?}",
        emscripten_args
    );
    cargo_rustc.args.extend(emscripten_args);
}

/// Configure split-debuginfo rustflags when --include-debuginfo is enabled.
fn configure_debuginfo_flags(
    rustflags: &mut cargo_config2::Flags,
    target: &Target,
    include_debuginfo: bool,
) -> Result<()> {
    if !include_debuginfo {
        return Ok(());
    }
    // When including debug info, ensure split-debuginfo is set appropriately.
    // The only incompatible case is `unpacked` on Linux, where debug info is
    // scattered into .dwo files that cargo doesn't report in its output.
    // On macOS `unpacked` still produces .dSYM bundles, and `off` (embedded)
    // is fine everywhere — the debug info lives in the binary itself.
    let has_split_debuginfo = rustflags
        .flags
        .iter()
        .any(|f| f.contains("split-debuginfo"));
    if has_split_debuginfo {
        let has_unpacked = rustflags
            .flags
            .iter()
            .any(|f| f.contains("split-debuginfo=unpacked"));
        if has_unpacked && target.is_linux() {
            bail!(
                "split-debuginfo=unpacked is incompatible with --include-debuginfo on Linux \
                 because debug info is scattered into .dwo files that cannot be included. \
                 Use `-C split-debuginfo=packed` or `-C split-debuginfo=off` instead."
            );
        }
    } else if target.is_macos() {
        // On macOS the Cargo default is `unpacked`. Use `packed` to
        // produce .dSYM bundles that cargo reports in its output.
        debug!("Setting `-C split-debuginfo=packed` for --include-debuginfo on macOS");
        rustflags.push("-C");
        rustflags.push("split-debuginfo=packed");
    }
    // On Linux the default is `off` (embedded), on Windows MSVC it is
    // `packed` (.pdb) — both are fine as-is.
    Ok(())
}

/// Create the build command using the appropriate backend (xwin, zig, or plain cargo).
fn create_build_command(
    context: &BuildContext,
    cargo_rustc: cargo_options::Rustc,
    target_triple: &str,
) -> Result<Command> {
    let target = &context.project.target;

    let mut build_command = if target.is_msvc() && target.cross_compiling() {
        #[cfg(feature = "xwin")]
        {
            // Don't use xwin if the Windows MSVC compiler can compile to the target
            let native_compile = target.host_triple().contains("windows-msvc")
                && cc::Build::new()
                    .opt_level(0)
                    .host(target.host_triple())
                    .target(target_triple)
                    .cargo_metadata(false)
                    .cargo_warnings(false)
                    .cargo_output(false)
                    .try_get_compiler()
                    .is_ok();
            let force_xwin = env::var("MATURIN_USE_XWIN").ok().as_deref() == Some("1");
            if !native_compile || force_xwin {
                crate::ui::status!("🛠️ Using xwin for cross-compiling to {target_triple}");
                let xwin_options = {
                    use clap::Parser;

                    // This will populate the default values for the options
                    // and then override them with cargo-xwin environment variables.
                    cargo_xwin::XWinOptions::parse_from(Vec::<&str>::new())
                };

                let mut build = cargo_xwin::Rustc::from(cargo_rustc);
                build.cargo.target = vec![target_triple.to_string()];
                build.xwin = xwin_options;
                build.build_command()?
            } else {
                let mut cargo_rustc = cargo_rustc;
                if target.user_specified {
                    cargo_rustc.target = vec![target_triple.to_string()];
                }
                cargo_rustc.command()
            }
        }
        #[cfg(not(feature = "xwin"))]
        {
            let mut cargo_rustc = cargo_rustc;
            if target.user_specified {
                cargo_rustc.target = vec![target_triple.to_string()];
            }
            cargo_rustc.command()
        }
    } else {
        #[cfg(feature = "zig")]
        {
            let mut build = cargo_zigbuild::Rustc::from(cargo_rustc);
            if !context.python.zig {
                build.disable_zig_linker = true;
                if target.user_specified {
                    build.cargo.target = vec![target_triple.to_string()];
                }
            } else {
                crate::ui::status!("🛠️ Using zig for cross-compiling to {target_triple}");
                build.enable_zig_ar = true;
                let zig_triple = if target.is_linux() && !target.is_musl_libc() {
                    match context
                        .python
                        .platform_tag
                        .iter()
                        .find(|tag| tag.is_manylinux())
                    {
                        Some(PlatformTag::Manylinux { major, minor }) => {
                            format!("{target_triple}.{major}.{minor}")
                        }
                        _ => target_triple.to_string(),
                    }
                } else {
                    target_triple.to_string()
                };
                build.cargo.target = vec![zig_triple];
                if target.is_macos() && !context.project.editable {
                    let (deployment_target, _) = macos_deployment_target(context, target_triple);
                    build.macosx_deployment_target = Some(deployment_target);
                }
            }
            build.build_command()?
        }
        #[cfg(not(feature = "zig"))]
        {
            let mut cargo_rustc = cargo_rustc;
            if target.user_specified {
                cargo_rustc.target = vec![target_triple.to_string()];
            }
            cargo_rustc.command()
        }
    };

    #[cfg(feature = "zig")]
    if context.python.zig {
        // Pass zig command to downstream, eg. python3-dll-a
        if let Ok((zig_cmd, zig_args)) = cargo_zigbuild::Zig::find_zig() {
            if zig_args.is_empty() {
                build_command.env("ZIG_COMMAND", zig_cmd);
            } else {
                build_command.env(
                    "ZIG_COMMAND",
                    format!("{} {}", zig_cmd.display(), zig_args.join(" ")),
                );
            };
        }
    }

    build_command
        // We need to capture the json messages
        .stdout(Stdio::piped())
        // We can't get colored human and json messages from rustc as they are mutually exclusive,
        // but forwarding stderr is still useful in case there some non-json error
        .stderr(Stdio::inherit());

    Ok(build_command)
}

/// Configure PyO3-related environment variables on the build command.
fn configure_pyo3_env(
    build_command: &mut Command,
    context: &BuildContext,
    python_interpreter: Option<&PythonInterpreter>,
    bridge_model: &BridgeModel,
    target: &Target,
    target_triple: &str,
) -> Result<()> {
    let pyo3_ver = pyo3_version(bridge_model);
    let stable_abi = python_interpreter.and_then(|i| bridge_model.stable_abi_for_interpreter(i));
    let use_target_abi = pyo3_ver >= PYO3_TARGET_ABI_PARAMETER_VERSION;

    // Only set PYO3_NO_PYTHON for stable ABI builds where the interpreter meets
    // the minimum version supported for stable ABI builds.  Version-specific
    // fallback builds (e.g. Python 3.10 when abi3 targets ≥ 3.11) must not set
    // PYO3_NO_PYTHON.
    if stable_abi.is_some() {
        let is_pypy_or_graalpy = python_interpreter
            .map(|p| p.interpreter_kind.is_pypy() || p.interpreter_kind.is_graalpy())
            .unwrap_or(false);
        if !is_pypy_or_graalpy && !target.is_windows() && pyo3_ver < PYO3_ABI3_NO_PYTHON_VERSION {
            // This will make old pyo3's build script only set some predefined linker
            // arguments without trying to read any python configuration
            build_command.env("PYO3_NO_PYTHON", "1");
        }
    }

    // Set PYO3_BUILD_EXTENSION_MODULE when building pyo3 extension modules
    if bridge_model.is_pyo3() && !bridge_model.is_bin() {
        build_command.env("PYO3_BUILD_EXTENSION_MODULE", "1");
    }

    // Setup `PYO3_CONFIG_FILE` if we are cross compiling for pyo3 bindings
    if let Some(interpreter) = python_interpreter {
        // Target python interpreter isn't runnable when cross compiling
        if interpreter.runnable {
            if bridge_model.is_pyo3() {
                debug!(
                    "Setting PYO3_PYTHON to {}",
                    interpreter.executable.display()
                );
                build_command
                    .env("PYO3_PYTHON", &interpreter.executable)
                    .env(
                        "PYO3_ENVIRONMENT_SIGNATURE",
                        interpreter.environment_signature(),
                    );
            }

            // and legacy pyo3 versions
            build_command.env("PYTHON_SYS_EXECUTABLE", &interpreter.executable);
        } else if let Some(host_python) = context.python.host_python.as_ref() {
            if bridge_model.is_pyo3() {
                debug!(
                    "Setting PYO3_PYTHON to host interpreter {}",
                    host_python.display()
                );
                build_command.env("PYO3_PYTHON", host_python);
            }
            build_command.env("PYTHON_SYS_EXECUTABLE", host_python);
        }

        if should_generate_pyo3_config(bridge_model, interpreter, user_pyo3_config_file()) {
            let pyo3_config =
                interpreter.pyo3_config_file_with_platform(target, stable_abi, use_target_abi);
            let maturin_target_dir = ensure_target_maturin_dir(&context.project.target_dir)?;
            let config_file = maturin_target_dir.join(format!(
                "pyo3-config-{}-{}.{}{}.txt",
                target_triple,
                interpreter.major,
                interpreter.minor,
                stable_abi
                    .map(|stable_abi| format!("-{}", stable_abi.kind))
                    .unwrap_or_default()
            ));
            // We don't want to rewrite the file every time as that will make cargo
            // trigger a rebuild of the project every time
            let existing_pyo3_config = fs::read_to_string(&config_file).unwrap_or_default();
            if pyo3_config != existing_pyo3_config {
                // Write via a per-process temp file and rename so concurrent maturin builds
                // sharing a target directory never observe a partially written config.
                let tmp_file = config_file.with_extension(format!("txt.tmp{}", std::process::id()));
                fs::write(&tmp_file, pyo3_config).with_context(|| {
                    format!(
                        "Failed to create pyo3 config file at '{}'",
                        tmp_file.display()
                    )
                })?;
                fs::rename(&tmp_file, &config_file).with_context(|| {
                    format!(
                        "Failed to move pyo3 config file to '{}'",
                        config_file.display()
                    )
                })?;
            }
            let abs_config_file = config_file.normalize()?.into_path_buf();
            build_command.env("PYO3_CONFIG_FILE", abs_config_file);
        }
    }

    // Set default macOS deployment target version for non-editable builds
    if !context.project.editable
        && target.is_macos()
        && env::var_os("MACOSX_DEPLOYMENT_TARGET").is_none()
    {
        let (deployment_target, source) = macos_deployment_target(context, target_triple);
        crate::ui::status!(
            "💻 Using `MACOSX_DEPLOYMENT_TARGET={deployment_target}` for {target_triple} by {source}"
        );
        build_command.env("MACOSX_DEPLOYMENT_TARGET", deployment_target);
    }

    Ok(())
}

fn macos_deployment_target(context: &BuildContext, target_triple: &str) -> (String, &'static str) {
    if let Ok(deployment_target) = env::var("MACOSX_DEPLOYMENT_TARGET") {
        return (deployment_target, "environment");
    }
    let target_config = context
        .project
        .pyproject_toml
        .as_ref()
        .and_then(|x| x.target_config(target_triple));
    if let Some(deployment_target) = target_config
        .as_ref()
        .and_then(|config| config.macos_deployment_target.as_ref())
    {
        return (deployment_target.clone(), "configuration");
    }
    let (major, minor) = rustc_macosx_target_version(target_triple);
    (format!("{major}.{minor}"), "default")
}

fn compile_target(
    context: &BuildContext,
    mut build_command: Command,
) -> Result<(HashMap<CrateType, BuildArtifact>, HashMap<String, PathBuf>)> {
    debug!("Running {:?}", build_command);

    let root_package = context
        .project
        .cargo_metadata
        .root_package()
        .context("No root package found in cargo metadata")?;

    let using_cross = Path::new(build_command.get_program())
        .file_stem()
        .and_then(|s| s.to_str())
        == Some("cross");
    let mut cargo_build = build_command
        .spawn()
        .context("Failed to run `cargo rustc`")?;

    let mut artifacts = HashMap::new();
    let mut linked_paths = Vec::new();
    let mut out_dirs: HashMap<String, PathBuf> = HashMap::new();

    let remap_cross_path = |filename: cargo_metadata::camino::Utf8PathBuf| -> PathBuf {
        if using_cross && let Ok(rel) = Path::new(filename.as_str()).strip_prefix("/target") {
            // Convert cross target path in docker back to path on host
            context.project.target_dir.join(rel)
        } else {
            filename.into()
        }
    };

    let stream = cargo_build
        .stdout
        .take()
        .context("Cargo build should have a stdout")?;
    for message in cargo_metadata::Message::parse_stream(BufReader::new(stream)) {
        let message = message.context("Failed to parse cargo metadata message")?;
        trace!("cargo message: {:?}", message);
        match message {
            cargo_metadata::Message::CompilerArtifact(artifact) => {
                // Only collect artifacts for the package being built. Target-filtered
                // metadata may omit host-only dependencies used by build scripts or
                // proc macros, so looking up every dependency can fail legitimately.
                if artifact.package_id == root_package.id {
                    let mut msg_crate_types = Vec::with_capacity(artifact.target.crate_types.len());
                    let mut filenames_iter = artifact.filenames.into_iter();
                    for crate_type in artifact.target.crate_types {
                        if let Some(filename) = filenames_iter.next() {
                            let path = remap_cross_path(filename);
                            let artifact = BuildArtifact {
                                path,
                                import_lib_path: None,
                                debuginfo_path: None,
                                linked_paths: Vec::new(),
                                thin_artifacts: Vec::new(),
                                staging: CargoOutputState::NotStaged,
                            };
                            msg_crate_types.push(crate_type.clone());
                            artifacts.insert(crate_type, artifact);
                        }
                    }
                    // Remaining filenames may include import libraries (.dll.lib, .dll.a)
                    // and debug info files (.pdb, .dSYM, .dwp). Attach them to the primary
                    // artifact produced by *this* message (preferring cdylib/bin when a
                    // target declares multiple crate types such as ["cdylib", "rlib"]).
                    let target_crate_type = msg_crate_types
                        .iter()
                        .find(|ct| matches!(ct, CrateType::CDyLib | CrateType::Bin))
                        .or_else(|| (msg_crate_types.len() == 1).then(|| &msg_crate_types[0]))
                        .cloned();
                    if let Some(crate_type) = target_crate_type
                        && let Some(artifact) = artifacts.get_mut(&crate_type)
                    {
                        for extra in filenames_iter {
                            let extra_path = remap_cross_path(extra);
                            if let Some(ext) = extra_path.extension() {
                                if (ext == "lib" || ext == "a")
                                    && artifact.import_lib_path.is_none()
                                {
                                    artifact.import_lib_path = Some(extra_path);
                                } else if (ext == "pdb" || ext == "dSYM" || ext == "dwp")
                                    && artifact.debuginfo_path.is_none()
                                {
                                    artifact.debuginfo_path = Some(extra_path);
                                }
                            }
                        }
                    }
                }
            }
            // See https://doc.rust-lang.org/cargo/reference/external-tools.html#build-script-output
            cargo_metadata::Message::BuildScriptExecuted(msg) => {
                // Check if there are any dylib libraries in linked_libs
                // Syntax: [KIND[:MODIFIERS]=]NAME[:RENAME]
                // See https://doc.rust-lang.org/cargo/reference/build-scripts.html#rustc-link-lib
                let has_dylib = msg.linked_libs.iter().map(|l| l.as_str()).any(|lib| {
                    if let Some(index) = lib.find('=') {
                        let kind = &lib[..index];
                        // KIND could have modifiers like "dylib:+verbatim"
                        kind.starts_with("dylib")
                    } else {
                        // No KIND prefix means it defaults to dylib (on most platforms)
                        true
                    }
                });
                // Only add linked_paths if there are dylib libraries
                if has_dylib {
                    for path in msg.linked_paths.iter().map(|p| p.as_str()) {
                        // `linked_paths` may include a "KIND=" prefix in the string where KIND is the library kind
                        // We only add paths with KIND of "native" or "all" (default when no KIND specified)
                        if let Some(index) = path.find('=') {
                            let kind = &path[..index];
                            if kind == "native" || kind == "all" {
                                linked_paths.push(path[index + 1..].to_string());
                            }
                        } else {
                            // No KIND prefix means default "all"
                            linked_paths.push(path.to_string());
                        }
                    }
                }
                // Capture OUT_DIR for each package
                if !msg.out_dir.as_os_str().is_empty() {
                    let pkg_name = context
                        .project
                        .cargo_metadata
                        .packages
                        .iter()
                        .find(|p| p.id == msg.package_id)
                        .map(|p| p.name.clone());
                    if let Some(name) = pkg_name {
                        out_dirs.insert(name.to_string(), msg.out_dir.into_std_path_buf());
                    }
                }
            }
            cargo_metadata::Message::CompilerMessage(msg) => {
                eprintln!("{}", msg.message);
            }
            _ => (),
        }
    }

    for artifact in artifacts.values_mut() {
        artifact.linked_paths.clone_from(&linked_paths);
    }

    let status = cargo_build
        .wait()
        .context("Failed to wait on cargo child process")?;

    if !status.success() {
        bail!(
            r#"Cargo build finished with "{}": `{:?}`"#,
            status,
            build_command,
        )
    }

    Ok((artifacts, out_dirs))
}

/// Checks that the native library contains a Python extension entrypoint and warns if it's missing.
///
/// `PyInit_<module name>` is the traditional entrypoint. Free-threaded stable ABI builds can
/// expose `PyModExport_<module name>` instead.
///
/// Currently the check is only run on linux, macOS and Windows
#[instrument(skip_all)]
pub fn warn_missing_py_init(artifact: &Path, module_name: &str) -> Result<()> {
    let py_init = format!("PyInit_{module_name}");
    let py_modexport = format!("PyModExport_{module_name}");
    let found = native_library_has_python_entrypoint(artifact, module_name)?;

    if !found {
        crate::ui::warning!(
            "⚠️  Warning: Couldn't find the symbol `{py_init}` or `{py_modexport}` in the native library. \
             Python will fail to import this module. \
             If you're using pyo3, check that `#[pymodule]` uses `{module_name}` as module name"
        )
    }

    Ok(())
}

fn native_library_has_python_entrypoint(artifact: &Path, module_name: &str) -> Result<bool> {
    let py_init = format!("PyInit_{module_name}");
    let py_modexport = format!("PyModExport_{module_name}");
    let fd = File::open(artifact)?;
    // SAFETY: The caller stages (moves or copies) the artifact into a
    // private directory before invoking this function, so no concurrent
    // process (e.g. cargo / rust-analyzer) can modify it while we have
    // it mapped.
    let mmap = unsafe { memmap2::Mmap::map(&fd).context("mmap failed")? };
    let found = match goblin::Object::parse(&mmap)? {
        goblin::Object::Elf(elf) => elf.dynsyms.iter().any(|dyn_sym| {
            elf.dynstrtab
                .get_at(dyn_sym.st_name)
                .is_some_and(|sym_name| {
                    is_python_entrypoint_symbol(sym_name, &py_init, &py_modexport)
                })
        }),
        goblin::Object::Mach(mach) => {
            match mach {
                goblin::mach::Mach::Binary(macho) => {
                    let mut found = false;
                    for sym in macho.exports()? {
                        let sym_name = sym.name;
                        let sym_name = sym_name.strip_prefix('_').unwrap_or(&sym_name);
                        if is_python_entrypoint_symbol(sym_name, &py_init, &py_modexport) {
                            found = true;
                            break;
                        }
                    }
                    if !found {
                        for sym in macho.symbols() {
                            let (sym_name, _) = sym?;
                            let sym_name = sym_name.strip_prefix('_').unwrap_or(sym_name);
                            if is_python_entrypoint_symbol(sym_name, &py_init, &py_modexport) {
                                found = true;
                                break;
                            }
                        }
                    }
                    found
                }
                goblin::mach::Mach::Fat(_) => {
                    // Ignore fat macho,
                    // we only generate them by combining thin binaries which is handled above
                    true
                }
            }
        }
        goblin::Object::PE(pe) => pe.exports.iter().any(|sym| {
            sym.name.is_some_and(|sym_name| {
                is_python_entrypoint_symbol(sym_name, &py_init, &py_modexport)
            })
        }),
        _ => {
            // Currently, only linux, macOS and Windows are implemented
            true
        }
    };

    Ok(found)
}

fn is_python_entrypoint_symbol(sym_name: &str, py_init: &str, py_modexport: &str) -> bool {
    sym_name == py_init || sym_name == py_modexport
}

/// Ensures the `maturin` subdirectory inside the target directory exists
/// and returns its path. This directory is used for maturin-generated artifacts.
pub(crate) fn ensure_target_maturin_dir(target_dir: &Path) -> Result<PathBuf> {
    let dir = target_dir.join(env!("CARGO_PKG_NAME"));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::{
        configure_android_pyo3_linker_args, configure_platform_linker_args,
        is_python_entrypoint_symbol,
    };
    use crate::bridge::{PyO3, PyO3Crate, StableAbi};
    use crate::python_interpreter::{InterpreterConfig, InterpreterKind};
    use crate::{BridgeModel, PythonInterpreter, Target};
    use std::path::PathBuf;

    fn pyo3_bridge_with_version(
        version: semver::Version,
        stable_abi: Option<StableAbi>,
    ) -> BridgeModel {
        BridgeModel::PyO3(PyO3 {
            crate_name: PyO3Crate::PyO3,
            version,
            stable_abi,
            metadata: None,
        })
    }

    fn pyo3_bridge(stable_abi: Option<StableAbi>) -> BridgeModel {
        pyo3_bridge_with_version(semver::Version::new(0, 28, 0), stable_abi)
    }

    fn interpreter(ext_suffix: &str) -> PythonInterpreter {
        PythonInterpreter {
            config: InterpreterConfig {
                major: 3,
                minor: 13,
                interpreter_kind: InterpreterKind::CPython,
                abiflags: String::new(),
                ext_suffix: ext_suffix.to_string(),
                pointer_width: Some(64),
                gil_disabled: false,
            },
            executable: PathBuf::new(),
            platform: None,
            runnable: false,
            implementation_name: "cpython".to_string(),
            soabi: None,
            soabi_platform: None,
            lib_dir: None,
        }
    }

    /// Returns `(cargo rustc args, rustflags)` for a PyO3 module named `nh3`.
    fn linker_args(
        triple: &str,
        bridge: &BridgeModel,
        interpreter: &PythonInterpreter,
    ) -> (Vec<String>, Vec<String>) {
        let target = Target::from_resolved_target_triple(triple).unwrap();
        let mut cargo_rustc = cargo_options::Rustc::default();
        let mut rustflags = cargo_config2::Flags::default();
        configure_platform_linker_args(
            &mut cargo_rustc,
            &mut rustflags,
            &target,
            bridge,
            "nh3",
            Some(interpreter),
            #[cfg(feature = "zig")]
            false,
            #[cfg(feature = "zig")]
            std::path::Path::new("target"),
        )
        .unwrap();
        (cargo_rustc.args, rustflags.flags)
    }

    #[test]
    fn macos_pyo3_abi3_without_interpreter_sets_install_name() {
        let target = Target::from_resolved_target_triple("aarch64-apple-darwin").unwrap();
        let mut cargo_rustc = cargo_options::Rustc::default();
        let mut rustflags = cargo_config2::Flags::default();
        configure_platform_linker_args(
            &mut cargo_rustc,
            &mut rustflags,
            &target,
            &pyo3_bridge(Some(StableAbi::from_abi3_version(3, 9))),
            "nh3",
            None,
            #[cfg(feature = "zig")]
            false,
            #[cfg(feature = "zig")]
            std::path::Path::new("target"),
        )
        .unwrap();
        assert_eq!(
            cargo_rustc.args,
            ["-C", "link-args=-Wl,-install_name,@rpath/nh3.abi3.so"]
        );
    }

    #[test]
    fn macos_pyo3_sets_install_name_and_dynamic_lookup() {
        let (args, flags) = linker_args(
            "aarch64-apple-darwin",
            &pyo3_bridge(None),
            &interpreter(".cpython-313-darwin.so"),
        );
        assert_eq!(
            args,
            [
                "-C",
                "link-args=-Wl,-install_name,@rpath/nh3.cpython-313-darwin.so"
            ]
        );
        assert!(flags.iter().any(|f| f == "link-arg=dynamic_lookup"));
    }

    #[test]
    fn ios_pyo3_sets_install_name() {
        for triple in [
            "aarch64-apple-ios",
            "aarch64-apple-ios-sim",
            "x86_64-apple-ios",
        ] {
            let (args, flags) = linker_args(
                triple,
                &pyo3_bridge(None),
                &interpreter(".cpython-313-iphonesimulator.so"),
            );
            assert_eq!(
                args,
                [
                    "-C",
                    "link-args=-Wl,-install_name,@rpath/nh3.cpython-313-iphonesimulator.so"
                ],
                "{triple}"
            );
            // iOS extension modules link against Python.framework explicitly,
            // so `-undefined dynamic_lookup` must not be added.
            assert!(flags.is_empty(), "{triple}: {flags:?}");
        }
    }

    #[test]
    fn ios_pyo3_abi3_sets_install_name() {
        let (args, _) = linker_args(
            "aarch64-apple-ios-sim",
            &pyo3_bridge(Some(StableAbi::from_abi3_version(3, 9))),
            &interpreter(".cpython-313-iphonesimulator.so"),
        );
        assert_eq!(
            args,
            ["-C", "link-args=-Wl,-install_name,@rpath/nh3.abi3.so"]
        );
    }

    /// Expected `cargo rustc` args that force `DT_NEEDED: libpython3.so`.
    const ANDROID_NO_AS_NEEDED_LIBPYTHON3: [&str; 6] = [
        "-C",
        "link-arg=-Wl,--push-state,--no-as-needed",
        "-C",
        "link-arg=-lpython3",
        "-C",
        "link-arg=-Wl,--pop-state",
    ];

    /// Returns the Android `cargo rustc` args with `PYO3_CONFIG_FILE` passed in
    /// explicitly, so results don't depend on the test process environment.
    fn android_linker_args(
        bridge: &BridgeModel,
        interpreter: &PythonInterpreter,
        user_pyo3_config_file: bool,
    ) -> Vec<String> {
        let mut cargo_rustc = cargo_options::Rustc::default();
        configure_android_pyo3_linker_args(
            &mut cargo_rustc,
            bridge,
            interpreter,
            user_pyo3_config_file,
        );
        cargo_rustc.args
    }

    fn android_interpreter(runnable: bool) -> PythonInterpreter {
        let mut interp = interpreter(".cpython-314-aarch64-linux-android.so");
        interp.runnable = runnable;
        interp
    }

    #[test]
    fn android_pyo3_abi3_cross_sets_no_as_needed_libpython() {
        // Cross-compilation (runnable = false) generates PYO3_CONFIG_FILE with
        // `lib_name=python3` even on PyO3 < 0.29.
        let args = android_linker_args(
            &pyo3_bridge(Some(StableAbi::from_abi3_version(3, 9))),
            &android_interpreter(false),
            false,
        );
        assert_eq!(args, ANDROID_NO_AS_NEEDED_LIBPYTHON3);
    }

    #[test]
    fn android_pyo3_abi3_native_pyo3_029_sets_no_as_needed_libpython() {
        // Mirrors native Termux builds on Android with PyO3 >= 0.29 (#3376):
        // the interpreter is runnable, and `force_target_abi` writes
        // `PYO3_CONFIG_FILE` with `lib_name=python3`.
        let args = android_linker_args(
            &pyo3_bridge_with_version(
                semver::Version::new(0, 29, 2),
                Some(StableAbi::from_abi3_version(3, 9)),
            ),
            &android_interpreter(true),
            false,
        );
        assert_eq!(args, ANDROID_NO_AS_NEEDED_LIBPYTHON3);
    }

    #[test]
    fn android_pyo3_non_abi3_omits_no_as_needed() {
        // Non-abi3 links version-specific `libpython3.X.so`, which exports
        // symbols directly and is kept under `--as-needed`.
        let args = android_linker_args(
            &pyo3_bridge_with_version(semver::Version::new(0, 29, 2), None),
            &android_interpreter(false),
            false,
        );
        assert!(args.is_empty(), "{args:?}");
    }

    #[test]
    fn android_pyo3_abi3_native_old_pyo3_omits_no_as_needed() {
        // Native build with PyO3 < 0.29 does not generate `PYO3_CONFIG_FILE`,
        // so PyO3 probes the live interpreter and links `libpython3.X.so`.
        let args = android_linker_args(
            &pyo3_bridge(Some(StableAbi::from_abi3_version(3, 9))),
            &android_interpreter(true),
            false,
        );
        assert!(args.is_empty(), "{args:?}");
    }

    #[test]
    fn android_pyo3_abi3_user_pyo3_config_file_omits_no_as_needed() {
        // A user-supplied `PYO3_CONFIG_FILE` decides `lib_name` itself, so
        // maturin must not add its own libpython link.
        let args = android_linker_args(
            &pyo3_bridge(Some(StableAbi::from_abi3_version(3, 9))),
            &android_interpreter(false),
            true,
        );
        assert!(args.is_empty(), "{args:?}");
    }

    #[test]
    fn android_pyo3_abi3_pypy_omits_no_as_needed() {
        let mut interp = android_interpreter(false);
        interp.config.interpreter_kind = InterpreterKind::PyPy;
        let args = android_linker_args(
            &pyo3_bridge(Some(StableAbi::from_abi3_version(3, 9))),
            &interp,
            false,
        );
        assert!(args.is_empty(), "{args:?}");
    }

    #[test]
    fn android_target_dispatches_to_android_pyo3_linker_args() {
        // Guards the `target.is_android()` branch in
        // `configure_platform_linker_args`, which reads `PYO3_CONFIG_FILE`
        // from the environment; skip if the test process has it set.
        if std::env::var_os("PYO3_CONFIG_FILE").is_some() {
            return;
        }
        let (args, flags) = linker_args(
            "aarch64-linux-android",
            &pyo3_bridge(Some(StableAbi::from_abi3_version(3, 9))),
            &android_interpreter(false),
        );
        assert_eq!(args, ANDROID_NO_AS_NEEDED_LIBPYTHON3);
        assert!(flags.is_empty(), "{flags:?}");
    }

    #[test]
    fn python_entrypoint_symbol_accepts_pymodexport() {
        assert!(is_python_entrypoint_symbol(
            "PyModExport__core",
            "PyInit__core",
            "PyModExport__core"
        ));
    }
}
