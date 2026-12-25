mod inspect;
mod linker;
mod pyo3_env;
mod universal2;

pub use inspect::warn_missing_py_init;

use crate::BuildContext;
use crate::PythonInterpreter;
use crate::artifact::{BuildArtifact, CargoOutputState, LIB_CRATE_TYPES};
use crate::pgo::PgoPhase;
#[cfg(feature = "zig")]
use crate::target::PlatformTag;
use crate::target::RUST_1_64_0;
use anyhow::{Context, Result, anyhow, bail};
use cargo_metadata::CrateType;
use fs_err as fs;
use linker::{configure_bin_lib_flags, configure_debuginfo_flags, configure_platform_linker_args};
use pyo3_env::configure_pyo3_env;
#[cfg(feature = "zig")]
use pyo3_env::macos_deployment_target;
use std::collections::HashMap;
use std::env;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str;
use tracing::{debug, trace};
use universal2::compile_universal2;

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
    compile_with_pgo(context, python_interpreter, targets, None)
}

/// Internal compilation entry point that optionally injects PGO rustflags.
pub(crate) fn compile_with_pgo(
    context: &BuildContext,
    python_interpreter: Option<&PythonInterpreter>,
    targets: &[cargo_metadata::Target],
    pgo_phase: Option<&PgoPhase>,
) -> Result<CompileResult> {
    if context.project.universal2 {
        compile_universal2(context, python_interpreter, targets, pgo_phase)
    } else {
        compile_targets(context, python_interpreter, targets, pgo_phase)
    }
}

pub(super) fn compile_targets(
    context: &BuildContext,
    python_interpreter: Option<&PythonInterpreter>,
    targets: &[cargo_metadata::Target],
    pgo_phase: Option<&PgoPhase>,
) -> Result<CompileResult> {
    let mut artifacts = Vec::with_capacity(targets.len());
    let mut out_dirs = HashMap::new();
    for cargo_target in targets {
        let build_command =
            cargo_build_command(context, python_interpreter, cargo_target, pgo_phase)?;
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
    pgo_phase: Option<&PgoPhase>,
) -> Result<Command> {
    // Cargo resolves `.cargo/config.toml` relative to its working directory,
    // not `--manifest-path`. `compile_target` spawns `cargo` in Maturin's
    // inherited working directory, so load config from there to match what
    // Cargo actually sees.
    let cargo_config = cargo_config2::Config::load()?;
    cargo_build_command_with_config(
        context,
        python_interpreter,
        cargo_target,
        pgo_phase,
        &cargo_config,
    )
}

fn cargo_build_command_with_config(
    context: &BuildContext,
    python_interpreter: Option<&PythonInterpreter>,
    cargo_target: &cargo_metadata::Target,
    pgo_phase: Option<&PgoPhase>,
    cargo_config: &cargo_config2::Config,
) -> Result<Command> {
    use crate::pyproject_toml::{FeatureConditionEnv, FeatureSpec};

    let target = &context.project.target;

    let explicit_target = target.user_specified || pgo_phase.is_some();
    let explicit_target_triple = if explicit_target {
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

    let mut cargo_rustc = cargo_options.into_rustc_options(explicit_target_triple);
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
    let mut rustflags = cargo_config.rustflags(target_triple)?.unwrap_or_default();
    let original_rustflags = rustflags.flags.clone();

    // Inject PGO flags if a PGO build phase is active
    if let Some(pgo_phase) = pgo_phase {
        match pgo_phase {
            PgoPhase::Generate(profdata_dir) => {
                rustflags
                    .flags
                    .push(format!("-Cprofile-generate={}", profdata_dir.display()));
            }
            PgoPhase::Use(profdata_path) => {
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
        #[cfg(feature = "zig")]
        &context.project.project_layout.extension_name,
        python_interpreter,
        #[cfg(feature = "zig")]
        context.platform.zig,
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

    let mut build_command =
        create_build_command(context, cargo_rustc, target_triple, explicit_target)?;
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

/// Create the build command using the appropriate backend (xwin, zig, or plain cargo).
fn create_build_command(
    context: &BuildContext,
    cargo_rustc: cargo_options::Rustc,
    target_triple: &str,
    explicit_target: bool,
) -> Result<Command> {
    let target = &context.project.target;

    let mut build_command = if target.is_msvc() && target.cross_compiling() {
        #[cfg(feature = "xwin")]
        {
            let force_xwin = env::var("MATURIN_USE_XWIN").ok().as_deref() == Some("1");
            let use_xwin = should_use_xwin(target.host_triple(), force_xwin, || {
                cc::Build::new()
                    .opt_level(0)
                    .host(target.host_triple())
                    .target(target_triple)
                    .cargo_metadata(false)
                    .cargo_warnings(false)
                    .cargo_output(false)
                    .try_get_compiler()
                    .is_ok()
            });
            if use_xwin {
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
                if explicit_target {
                    cargo_rustc.target = vec![target_triple.to_string()];
                }
                cargo_rustc.command()
            }
        }
        #[cfg(not(feature = "xwin"))]
        {
            let mut cargo_rustc = cargo_rustc;
            if explicit_target {
                cargo_rustc.target = vec![target_triple.to_string()];
            }
            cargo_rustc.command()
        }
    } else {
        #[cfg(feature = "zig")]
        {
            let mut build = cargo_zigbuild::Rustc::from(cargo_rustc);
            if !context.platform.zig {
                build.disable_zig_linker = true;
                if explicit_target {
                    build.cargo.target = vec![target_triple.to_string()];
                }
            } else {
                crate::ui::status!("🛠️ Using zig for cross-compiling to {target_triple}");
                build.enable_zig_ar = true;
                let zig_triple = if target.is_linux() && !target.is_musl_libc() {
                    match context
                        .platform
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
            if explicit_target {
                cargo_rustc.target = vec![target_triple.to_string()];
            }
            cargo_rustc.command()
        }
    };

    #[cfg(feature = "zig")]
    if context.platform.zig {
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
                let libs: Vec<&str> = msg.linked_libs.iter().map(|l| l.as_str()).collect();
                let paths: Vec<&str> = msg.linked_paths.iter().map(|p| p.as_str()).collect();
                linked_paths.extend(extract_dylib_linked_paths(&libs, &paths));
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

/// Ensures the `maturin` subdirectory inside the target directory exists
/// and returns its path. This directory is used for maturin-generated artifacts.
pub(crate) fn ensure_target_maturin_dir(target_dir: &Path) -> Result<PathBuf> {
    let dir = target_dir.join(env!("CARGO_PKG_NAME"));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[cfg(feature = "xwin")]
fn should_use_xwin(
    host_triple: &str,
    force_xwin: bool,
    has_native_compiler: impl FnOnce() -> bool,
) -> bool {
    let native_compile = host_triple.contains("windows-msvc") && has_native_compiler();
    !native_compile || force_xwin
}

fn extract_dylib_linked_paths(linked_libs: &[&str], linked_paths: &[&str]) -> Vec<String> {
    let has_dylib = linked_libs.iter().any(|lib| {
        if let Some(index) = lib.find('=') {
            let kind = &lib[..index];
            kind.starts_with("dylib")
        } else {
            true
        }
    });
    if !has_dylib {
        return Vec::new();
    }
    let mut out = Vec::new();
    for path in linked_paths {
        if let Some(index) = path.find('=') {
            let kind = &path[..index];
            if kind == "native" || kind == "all" {
                out.push(path[index + 1..].to_string());
            }
        } else {
            out.push((*path).to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        inspect::is_python_entrypoint_symbol,
        linker::{configure_android_pyo3_linker_args, configure_platform_linker_args},
    };
    use crate::bridge::{PyO3, PyO3Crate, StableAbi};
    use crate::python_interpreter::{InterpreterKind, TargetPythonAbi};
    use crate::{BridgeModel, PythonInterpreter, Target};
    use fs_err as fs;
    use std::collections::HashMap;
    #[cfg(feature = "zig")]
    use std::path::Path;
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
            abi: TargetPythonAbi {
                major: 3,
                minor: 13,
                interpreter_kind: InterpreterKind::CPython,
                abiflags: String::new(),
                ext_suffix: ext_suffix.to_string(),
                gil_disabled: false,
            },
            implementation_name: "cpython".to_string(),
            soabi: None,
            soabi_platform: None,
            lib_dir: None,
            probe: None,
        }
    }

    /// Returns `(cargo rustc args, rustflags)` for a PyO3 module named `nh3`.
    fn linker_args(
        triple: &str,
        bridge: &BridgeModel,
        interpreter: &PythonInterpreter,
    ) -> (Vec<String>, Vec<String>) {
        linker_args_with_user_flags(triple, bridge, interpreter, &[], &[])
    }

    /// Like `linker_args`, but starts from user-supplied rustflags and
    /// `cargo rustc` args (`maturin build -- <args>`).
    fn linker_args_with_user_flags(
        triple: &str,
        bridge: &BridgeModel,
        interpreter: &PythonInterpreter,
        user_rustflags: &[&str],
        user_args: &[&str],
    ) -> (Vec<String>, Vec<String>) {
        let target = Target::from_resolved_target_triple(triple).unwrap();
        let mut cargo_rustc = cargo_options::Rustc {
            args: user_args.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        let mut rustflags = cargo_config2::Flags::default();
        rustflags.flags = user_rustflags.iter().map(|s| s.to_string()).collect();
        configure_platform_linker_args(
            &mut cargo_rustc,
            &mut rustflags,
            &target,
            bridge,
            "nh3",
            #[cfg(feature = "zig")]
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
            #[cfg(feature = "zig")]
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
        cross_compiling: bool,
        bridge: &BridgeModel,
        interpreter: &PythonInterpreter,
        user_pyo3_config_file: bool,
    ) -> Vec<String> {
        let mut cargo_rustc = cargo_options::Rustc::default();
        configure_android_pyo3_linker_args(
            &mut cargo_rustc,
            cross_compiling,
            bridge,
            interpreter,
            user_pyo3_config_file,
        );
        cargo_rustc.args
    }

    fn android_interpreter(runnable: bool) -> PythonInterpreter {
        let mut interp = interpreter(".cpython-314-aarch64-linux-android.so");
        interp.probe = runnable.then(|| crate::python_interpreter::InterpreterProbe {
            executable: PathBuf::from("python3"),
            platform: None,
            is_prerelease: false,
        });
        interp
    }

    #[test]
    fn android_pyo3_abi3_cross_sets_no_as_needed_libpython() {
        // Cross-compilation (runnable = false) generates PYO3_CONFIG_FILE with
        // `lib_name=python3` even on PyO3 < 0.29.
        let args = android_linker_args(
            true,
            &pyo3_bridge(Some(StableAbi::from_abi3_version(3, 9))),
            &android_interpreter(false),
            false,
        );
        assert_eq!(args, ANDROID_NO_AS_NEEDED_LIBPYTHON3);
    }

    #[test]
    fn android_pyo3_abi3_cross_with_host_probe_old_pyo3_sets_no_as_needed_libpython() {
        // Cross-compiling abi3 without PYO3_CROSS_LIB_DIR keeps a runnable host
        // probe; PyO3 < 0.29 must still emit PYO3_CONFIG_FILE and link libpython3.
        let args = android_linker_args(
            true,
            &pyo3_bridge(Some(StableAbi::from_abi3_version(3, 9))),
            &android_interpreter(true),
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
            false,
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
            true,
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
            false,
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
            true,
            &pyo3_bridge(Some(StableAbi::from_abi3_version(3, 9))),
            &android_interpreter(false),
            true,
        );
        assert!(args.is_empty(), "{args:?}");
    }

    #[test]
    fn should_generate_pyo3_config_for_cross_compile_with_host_probe_and_old_pyo3() {
        use super::pyo3_env::should_generate_pyo3_config;

        let bridge = pyo3_bridge(Some(StableAbi::from_abi3_version(3, 9)));
        let host_probed = android_interpreter(true);

        // Cross-compiling from a 64-bit host to a 32-bit target (or Android)
        // with PyO3 < 0.29 must still emit PYO3_CONFIG_FILE so PyO3 receives the
        // target pointer_width and lib_name instead of live-probing the host.
        assert!(should_generate_pyo3_config(
            true,
            &bridge,
            &host_probed,
            false
        ));
        assert!(!should_generate_pyo3_config(
            true,
            &bridge,
            &host_probed,
            true
        ));
        assert!(!should_generate_pyo3_config(
            false,
            &bridge,
            &host_probed,
            false
        ));
    }

    #[test]
    fn android_pyo3_abi3_pypy_omits_no_as_needed() {
        let mut interp = android_interpreter(false);
        interp.abi.interpreter_kind = InterpreterKind::PyPy;
        let args = android_linker_args(
            true,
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
        assert_eq!(
            args,
            [
                ANDROID_NO_AS_NEEDED_LIBPYTHON3.as_slice(),
                ANDROID_16K_PAGE_SIZE.as_slice()
            ]
            .concat()
        );
        assert!(flags.is_empty(), "{flags:?}");
    }

    /// Expected `cargo rustc` args that link 64-bit Android with 16 KB pages.
    const ANDROID_16K_PAGE_SIZE: [&str; 4] =
        ["-C", "link-arg=-z", "-C", "link-arg=max-page-size=16384"];

    #[test]
    fn android_64bit_sets_16k_max_page_size() {
        // NDK r27 and older link with 4 KB `PT_LOAD` alignment by default,
        // which Android refuses to load on 16 KB page size devices.
        for triple in ["aarch64-linux-android", "x86_64-linux-android"] {
            for bridge in [pyo3_bridge(None), BridgeModel::Cffi, BridgeModel::Bin(None)] {
                let (args, flags) = linker_args(triple, &bridge, &android_interpreter(false));
                assert_eq!(args, ANDROID_16K_PAGE_SIZE, "{triple}");
                assert!(flags.is_empty(), "{triple}: {flags:?}");
            }
        }
    }

    #[test]
    fn android_32bit_and_non_android_omit_max_page_size() {
        // Like the NDK r28+ default, only 64-bit Android gets 16 KB pages.
        for (triple, interp) in [
            ("armv7-linux-androideabi", android_interpreter(false)),
            ("i686-linux-android", android_interpreter(false)),
            (
                "aarch64-unknown-linux-gnu",
                interpreter(".cpython-313-aarch64-linux-gnu.so"),
            ),
        ] {
            let (args, flags) = linker_args(triple, &BridgeModel::Cffi, &interp);
            assert!(args.is_empty(), "{triple}: {args:?}");
            assert!(flags.is_empty(), "{triple}: {flags:?}");
        }
    }

    #[test]
    fn android_user_max_page_size_is_kept_and_not_duplicated() {
        let bridge = pyo3_bridge(None);
        let interp = android_interpreter(false);
        // `RUSTFLAGS` or `[target.<triple>] rustflags`, in the forms users write.
        for user_rustflags in [
            &["-C", "link-arg=-Wl,-z,max-page-size=16384"][..],
            &["-Clink-arg=-Wl,-z,max-page-size=16384"],
            &["-C", "link-arg=-z", "-C", "link-arg=max-page-size=16384"],
            &["-C", "link-args=-Wl,-z,max-page-size=65536"],
        ] {
            let (args, flags) = linker_args_with_user_flags(
                "aarch64-linux-android",
                &bridge,
                &interp,
                user_rustflags,
                &[],
            );
            assert!(args.is_empty(), "{user_rustflags:?}: {args:?}");
            assert_eq!(flags, user_rustflags);
        }
        // `maturin build -- -C link-arg=...`
        let user_args = ["-C", "link-arg=-Wl,-z,max-page-size=65536"];
        let (args, flags) =
            linker_args_with_user_flags("aarch64-linux-android", &bridge, &interp, &[], &user_args);
        assert_eq!(args, user_args);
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

    #[test]
    fn cargo_build_command_passes_explicit_target_for_pgo_phases() {
        let manifest_path = crate::test_utils::test_crate_path("hello-world").join("Cargo.toml");
        let mut context = crate::BuildOptions {
            cargo: crate::CargoOptions {
                manifest_path: Some(manifest_path),
                ..Default::default()
            },
            ..Default::default()
        }
        .into_build_context()
        .build()
        .unwrap();
        context.project.target = Target::from_target_triple(None).unwrap();
        context.project.universal2 = false;
        #[cfg(feature = "zig")]
        {
            context.platform.zig = false;
        }
        assert!(!context.project.target.user_specified);

        let host_triple = context.project.target.target_triple().to_string();
        let cargo_target = context.project.compile_targets[0].clone();

        let default_cmd = super::cargo_build_command(&context, None, &cargo_target, None).unwrap();
        let default_args: Vec<_> = default_cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            !default_args
                .iter()
                .any(|arg| arg == "--target" || arg.starts_with("--target=")),
            "expected no --target without PGO, got {default_args:?}"
        );

        let generate_phase = super::PgoPhase::Generate(PathBuf::from("/tmp/maturin-pgo"));
        let generate_cmd =
            super::cargo_build_command(&context, None, &cargo_target, Some(&generate_phase))
                .unwrap();
        let generate_args: Vec<_> = generate_cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            generate_args
                .windows(2)
                .any(|pair| pair == ["--target", host_triple.as_str()]),
            "expected `--target {host_triple}` during PGO generate phase, got {generate_args:?}"
        );

        let use_phase = super::PgoPhase::Use(PathBuf::from("/tmp/maturin-pgo/merged.profdata"));
        let use_cmd =
            super::cargo_build_command(&context, None, &cargo_target, Some(&use_phase)).unwrap();
        let use_args: Vec<_> = use_cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(
            use_args
                .windows(2)
                .any(|pair| pair == ["--target", host_triple.as_str()]),
            "expected `--target {host_triple}` during PGO use phase, got {use_args:?}"
        );
    }

    #[cfg(feature = "zig")]
    #[test]
    fn zig_windows_gnu_generates_def_only_for_pyo3_and_cffi() {
        let tmp = tempfile::tempdir().unwrap();
        let win_gnu = Target::from_resolved_target_triple("x86_64-pc-windows-gnu").unwrap();
        let win_msvc = Target::from_resolved_target_triple("x86_64-pc-windows-msvc").unwrap();

        for bridge in [BridgeModel::UniFfi, BridgeModel::Bin(None)] {
            let mut cargo_rustc = cargo_options::Rustc::default();
            let mut rustflags = cargo_config2::Flags::default();
            configure_platform_linker_args(
                &mut cargo_rustc,
                &mut rustflags,
                &win_gnu,
                &bridge,
                "my_mod",
                "my_mod",
                None,
                true,
                tmp.path(),
            )
            .unwrap();
            assert!(rustflags.flags.is_empty(), "{bridge:?}");
            assert!(
                !tmp.path().join("maturin/my_mod.def").exists(),
                "{bridge:?}"
            );
        }

        for (target, zig) in [(&win_msvc, true), (&win_gnu, false)] {
            let mut cargo_rustc = cargo_options::Rustc::default();
            let mut rustflags = cargo_config2::Flags::default();
            configure_platform_linker_args(
                &mut cargo_rustc,
                &mut rustflags,
                target,
                &pyo3_bridge(None),
                "my_mod",
                "my_mod",
                None,
                zig,
                tmp.path(),
            )
            .unwrap();
            assert!(!tmp.path().join("maturin").join("my_mod.def").exists());
        }

        for bridge in [pyo3_bridge(None), BridgeModel::Cffi] {
            let case_dir = tempfile::tempdir().unwrap();
            let mut cargo_rustc = cargo_options::Rustc::default();
            let mut rustflags = cargo_config2::Flags::default();
            configure_platform_linker_args(
                &mut cargo_rustc,
                &mut rustflags,
                &win_gnu,
                &bridge,
                "my_pkg._native",
                "_native",
                None,
                true,
                case_dir.path(),
            )
            .unwrap();
            let def_path = case_dir.path().join("maturin").join("my_pkg._native.def");
            assert_eq!(
                fs::read_to_string(&def_path).unwrap(),
                "LIBRARY my_pkg._native\nEXPORTS\n    PyInit__native\n"
            );
            assert!(rustflags.flags.is_empty());
            assert_eq!(
                cargo_rustc.args,
                vec!["-C".to_string(), format!("link-arg={}", def_path.display())]
            );
        }
    }

    #[test]
    fn extract_dylib_linked_paths_filters_static_and_non_native_kinds() {
        assert!(
            super::extract_dylib_linked_paths(
                &["static=foo", "static:+bundle=bar"],
                &["native=/a", "/b"],
            )
            .is_empty()
        );
        assert!(super::extract_dylib_linked_paths(&[], &["native=/a"]).is_empty());

        for libs in [
            vec!["foo"],
            vec!["dylib:+verbatim=foo"],
            vec!["static=a", "dylib=b"],
        ] {
            assert_eq!(
                super::extract_dylib_linked_paths(
                    &libs,
                    &[
                        "native=/a",
                        "all=/b",
                        "/c",
                        "dependency=/d",
                        "crate=/e",
                        "framework=/f",
                    ],
                ),
                vec!["/a", "/b", "/c"]
            );
        }
    }

    #[cfg(feature = "xwin")]
    #[test]
    fn should_use_xwin_respects_host_msvc_and_force_override() {
        assert!(super::should_use_xwin(
            "x86_64-unknown-linux-gnu",
            false,
            || true
        ));
        assert!(!super::should_use_xwin(
            "x86_64-pc-windows-msvc",
            false,
            || true
        ));
        assert!(super::should_use_xwin(
            "x86_64-pc-windows-msvc",
            true,
            || true
        ));
        assert!(super::should_use_xwin(
            "x86_64-pc-windows-msvc",
            false,
            || false
        ));
    }

    #[test]
    fn musl_lib_vs_bin_flags_emscripten_substring_and_macos_debuginfo() {
        let musl = Target::from_resolved_target_triple("x86_64-unknown-linux-musl").unwrap();
        let gnu = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let dummy_target: cargo_metadata::Target = serde_json::from_value(serde_json::json!({
            "kind": ["cdylib"],
            "crate_types": ["cdylib"],
            "name": "demo",
            "src_path": "src/lib.rs",
            "edition": "2021",
            "doc": false,
            "doctest": false,
            "test": false,
        }))
        .unwrap();

        for bridge in [pyo3_bridge(None), BridgeModel::Cffi, BridgeModel::UniFfi] {
            let mut cargo_rustc = cargo_options::Rustc::default();
            let mut rustflags = cargo_config2::Flags::default();
            super::linker::configure_bin_lib_flags(
                &mut cargo_rustc,
                &mut rustflags,
                &dummy_target,
                &bridge,
                &musl,
            );
            assert!(cargo_rustc.lib);
            assert!(cargo_rustc.args.is_empty());
            assert_eq!(rustflags.flags, vec!["-C", "target-feature=-crt-static"]);
        }

        {
            let mut cargo_rustc = cargo_options::Rustc::default();
            let mut rustflags = cargo_config2::Flags::default();
            rustflags.flags = vec!["-C".into(), "target-feature=-crt-static".into()];
            super::linker::configure_bin_lib_flags(
                &mut cargo_rustc,
                &mut rustflags,
                &dummy_target,
                &pyo3_bridge(None),
                &musl,
            );
            assert_eq!(rustflags.flags.len(), 2);
        }

        {
            let mut cargo_rustc = cargo_options::Rustc::default();
            let mut rustflags = cargo_config2::Flags::default();
            super::linker::configure_bin_lib_flags(
                &mut cargo_rustc,
                &mut rustflags,
                &dummy_target,
                &BridgeModel::Bin(None),
                &musl,
            );
            assert_eq!(cargo_rustc.bin, vec!["demo"]);
            assert!(rustflags.flags.is_empty());

            let mut cargo_rustc = cargo_options::Rustc::default();
            let mut rustflags = cargo_config2::Flags::default();
            super::linker::configure_bin_lib_flags(
                &mut cargo_rustc,
                &mut rustflags,
                &dummy_target,
                &pyo3_bridge(None),
                &gnu,
            );
            assert!(rustflags.flags.is_empty());
        }

        let mut em = Target::from_resolved_target_triple("wasm32-unknown-emscripten").unwrap();
        em.rustc_version.semver = semver::Version::new(1, 92, 0);
        let mut cargo_rustc = cargo_options::Rustc::default();
        let mut rustflags = cargo_config2::Flags::default();
        configure_platform_linker_args(
            &mut cargo_rustc,
            &mut rustflags,
            &em,
            &pyo3_bridge(None),
            "nh3",
            #[cfg(feature = "zig")]
            "nh3",
            None,
            #[cfg(feature = "zig")]
            false,
            #[cfg(feature = "zig")]
            Path::new("target"),
        )
        .unwrap();
        assert_eq!(rustflags.flags, vec!["-Z", "link-native-libraries=no"]);
        assert!(cargo_rustc.args.iter().any(|a| a.contains("SIDE_MODULE=2")));

        for existing in [
            vec!["-Z".to_string(), "link-native-libraries=yes".to_string()],
            vec!["-Zlink-native-libraries=no".to_string()],
        ] {
            let mut cargo_rustc = cargo_options::Rustc::default();
            let mut rustflags = cargo_config2::Flags::default();
            rustflags.flags = existing.clone();
            configure_platform_linker_args(
                &mut cargo_rustc,
                &mut rustflags,
                &em,
                &pyo3_bridge(None),
                "nh3",
                #[cfg(feature = "zig")]
                "nh3",
                None,
                #[cfg(feature = "zig")]
                false,
                #[cfg(feature = "zig")]
                Path::new("target"),
            )
            .unwrap();
            assert_eq!(rustflags.flags, existing);
        }

        let mac = Target::from_resolved_target_triple("aarch64-apple-darwin").unwrap();
        let mut rustflags_off = cargo_config2::Flags::default();
        super::linker::configure_debuginfo_flags(&mut rustflags_off, &mac, false).unwrap();
        assert!(rustflags_off.flags.is_empty());

        let mut rustflags_on = cargo_config2::Flags::default();
        super::linker::configure_debuginfo_flags(&mut rustflags_on, &mac, true).unwrap();
        assert!(
            rustflags_on
                .flags
                .iter()
                .any(|f| f.contains("split-debuginfo=packed")),
            "got {:?}",
            rustflags_on.flags
        );
    }

    #[test]
    fn cargo_build_command_omits_unchanged_rustflags_and_encodes_spaces() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("demo");
        fs::create_dir_all(proj.join("src")).unwrap();
        fs::create_dir_all(proj.join(".cargo")).unwrap();
        fs::write(
            proj.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(proj.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(
            proj.join(".cargo/config.toml"),
            "[build]\nrustflags = [\"-C\", \"opt-level=2\"]\n",
        )
        .unwrap();

        let mut context = crate::BuildOptions {
            cargo: crate::CargoOptions {
                manifest_path: Some(proj.join("Cargo.toml")),
                target_dir: Some(tmp.path().join("target")),
                ..Default::default()
            },
            ..Default::default()
        }
        .into_build_context()
        .build()
        .unwrap();
        context.project.target =
            Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        context.project.universal2 = false;
        context.artifact.include_debuginfo = false;
        let cargo_target = context.project.compile_targets[0].clone();

        // Load `.cargo/config.toml` with an empty injected env map and no
        // global `CARGO_HOME` so host `RUSTFLAGS` / `~/.cargo/config.toml`
        // cannot interfere without mutating process-wide environment variables.
        let cargo_config = cargo_config2::Config::load_with_options(
            &proj,
            cargo_config2::ResolveOptions::default()
                .env(std::iter::empty::<(String, String)>())
                .cargo_home(None),
        )
        .unwrap();

        let cmd_plain = super::cargo_build_command_with_config(
            &context,
            None,
            &cargo_target,
            None,
            &cargo_config,
        )
        .unwrap();
        let envs_plain: HashMap<_, _> = cmd_plain.get_envs().collect();
        assert!(!envs_plain.contains_key(std::ffi::OsStr::new("CARGO_ENCODED_RUSTFLAGS")));
        assert!(!envs_plain.contains_key(std::ffi::OsStr::new("RUSTFLAGS")));

        let pgo = super::PgoPhase::Generate(PathBuf::from("/tmp/my pgo dir"));
        let cmd_pgo = super::cargo_build_command_with_config(
            &context,
            None,
            &cargo_target,
            Some(&pgo),
            &cargo_config,
        )
        .unwrap();
        let envs_pgo: HashMap<_, _> = cmd_pgo.get_envs().collect();
        assert!(!envs_pgo.contains_key(std::ffi::OsStr::new("RUSTFLAGS")));
        let encoded = envs_pgo
            .get(std::ffi::OsStr::new("CARGO_ENCODED_RUSTFLAGS"))
            .and_then(|v| *v)
            .unwrap()
            .to_string_lossy();
        assert!(encoded.contains("-C\x1fopt-level=2\x1f"), "{encoded:?}");
        assert!(
            encoded.contains("-Cprofile-generate=/tmp/my pgo dir"),
            "{encoded:?}"
        );
    }

    #[test]
    fn cargo_build_command_ignores_nested_manifest_dir_cargo_config() {
        let tmp = tempfile::tempdir().unwrap();
        let nested_dir = tmp.path().join("bindings").join("python");
        fs::create_dir_all(nested_dir.join(".cargo")).unwrap();
        fs::write(
            nested_dir.join(".cargo/config.toml"),
            concat!(
                "[target.aarch64-apple-darwin]\n",
                "rustflags = [\n",
                "    \"-C\", \"link-arg=-undefined\",\n",
                "    \"-C\", \"link-arg=dynamic_lookup\",\n",
                "    \"-C\", \"link-arg=-Wl,-nested-sentinel\",\n",
                "]\n",
            ),
        )
        .unwrap();

        let mac = Target::from_resolved_target_triple("aarch64-apple-darwin").unwrap();
        let mut context = crate::build_orchestrator::tests::synthetic_pyo3_context(
            tmp.path(),
            mac,
            Some(StableAbi::from_abi3_version(3, 9)),
            Vec::new(),
        );
        context.project.manifest_path = nested_dir.join("Cargo.toml");
        context.project.cargo_options.manifest_path = Some(nested_dir.join("Cargo.toml"));
        context.project.target_dir = tmp.path().join("target");
        context.artifact.include_debuginfo = false;
        let cargo_target: cargo_metadata::Target = serde_json::from_value(serde_json::json!({
            "kind": ["cdylib"],
            "crate_types": ["cdylib"],
            "name": "nested_demo",
            "src_path": nested_dir.join("src/lib.rs"),
            "edition": "2021",
            "doc": false,
            "doctest": false,
            "test": false,
        }))
        .unwrap();

        // `cargo_build_command` spawns Cargo in the inherited cwd (not
        // `manifest_dir`), so it must not read `bindings/python/.cargo/config.toml`
        // and skip exporting `CARGO_ENCODED_RUSTFLAGS`.
        let cmd = super::cargo_build_command(&context, None, &cargo_target, None).unwrap();
        assert!(cmd.get_current_dir().is_none());
        let ambient_has_dynamic_lookup = cargo_config2::Config::load()
            .ok()
            .and_then(|c| c.rustflags("aarch64-apple-darwin").ok().flatten())
            .is_some_and(|f| f.flags.iter().any(|flag| flag.contains("dynamic_lookup")));
        if !ambient_has_dynamic_lookup {
            let envs: HashMap<_, _> = cmd.get_envs().collect();
            let encoded = envs
                .get(std::ffi::OsStr::new("CARGO_ENCODED_RUSTFLAGS"))
                .and_then(|v| *v)
                .expect("CARGO_ENCODED_RUSTFLAGS must be set when cwd does not see nested .cargo/config.toml")
                .to_string_lossy();
            let flags: Vec<&str> = encoded.split('\x1f').collect();
            assert!(
                flags.windows(2).any(|w| w == ["-C", "link-arg=-undefined"]),
                "expected `-C link-arg=-undefined`, got {flags:?}"
            );
            assert!(
                flags
                    .windows(2)
                    .any(|w| w == ["-C", "link-arg=dynamic_lookup"]),
                "expected `-C link-arg=dynamic_lookup`, got {flags:?}"
            );
            assert!(
                !flags.iter().any(|f| f.contains("-nested-sentinel")),
                "must not load nested manifest_dir/.cargo/config.toml, got {flags:?}"
            );
        }

        // With isolated env & no global CARGO_HOME: repo root cwd does not see
        // `bindings/python/.cargo/config.toml` so Maturin exports
        // `-undefined dynamic_lookup`, whereas running with cwd = `nested_dir`
        // sees it and leaves `CARGO_ENCODED_RUSTFLAGS` unset for Cargo to load directly.
        let isolated_options = || {
            cargo_config2::ResolveOptions::default()
                .env(std::iter::empty::<(String, String)>())
                .cargo_home(None)
        };
        let root_config =
            cargo_config2::Config::load_with_options(tmp.path(), isolated_options()).unwrap();
        let cmd_from_root = super::cargo_build_command_with_config(
            &context,
            None,
            &cargo_target,
            None,
            &root_config,
        )
        .unwrap();
        let root_envs: HashMap<_, _> = cmd_from_root.get_envs().collect();
        let root_encoded = root_envs
            .get(std::ffi::OsStr::new("CARGO_ENCODED_RUSTFLAGS"))
            .and_then(|v| *v)
            .unwrap()
            .to_string_lossy();
        assert_eq!(
            root_encoded,
            "-C\x1flink-arg=-undefined\x1f-C\x1flink-arg=dynamic_lookup"
        );

        let nested_config =
            cargo_config2::Config::load_with_options(&nested_dir, isolated_options()).unwrap();
        let cmd_from_nested = super::cargo_build_command_with_config(
            &context,
            None,
            &cargo_target,
            None,
            &nested_config,
        )
        .unwrap();
        let nested_envs: HashMap<_, _> = cmd_from_nested.get_envs().collect();
        assert!(!nested_envs.contains_key(std::ffi::OsStr::new("CARGO_ENCODED_RUSTFLAGS")));
    }

    #[test]
    fn abi3_version_specific_fallback_omits_abi3_in_apple_install_name_and_pyo3_env() {
        let mac = Target::from_resolved_target_triple("aarch64-apple-darwin").unwrap();
        let mut py310 = PythonInterpreter::placeholder(3, 10, &mac);
        py310.abi.ext_suffix = ".cpython-310-darwin.so".to_string();
        let abi3_py311 = pyo3_bridge(Some(StableAbi::from_abi3_version(3, 11)));
        let (args, _) = linker_args("aarch64-apple-darwin", &abi3_py311, &py310);
        assert_eq!(
            args,
            [
                "-C",
                "link-args=-Wl,-install_name,@rpath/nh3.cpython-310-darwin.so"
            ]
        );

        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("pyo3-config.txt");
        super::pyo3_env::write_file_if_changed(&cfg_path, "implementation=CPython\n").unwrap();
        let past =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        fs::OpenOptions::new()
            .write(true)
            .open(&cfg_path)
            .unwrap()
            .into_file()
            .set_modified(past)
            .unwrap();
        super::pyo3_env::write_file_if_changed(&cfg_path, "implementation=CPython\n").unwrap();
        assert_eq!(fs::metadata(&cfg_path).unwrap().modified().unwrap(), past);
        super::pyo3_env::write_file_if_changed(&cfg_path, "implementation=PyPy\n").unwrap();
        assert_ne!(fs::metadata(&cfg_path).unwrap().modified().unwrap(), past);

        let mut linux_cross =
            Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        linux_cross.set_cross_compiling(true);
        let mut win_cross = Target::from_resolved_target_triple("x86_64-pc-windows-msvc").unwrap();
        win_cross.set_cross_compiling(true);

        let old_abi3 = BridgeModel::PyO3(PyO3 {
            crate_name: PyO3Crate::PyO3,
            version: semver::Version::new(0, 16, 0),
            stable_abi: Some(StableAbi::from_abi3_version(3, 11)),
            metadata: None,
        });

        let check_pyo3_env = |target: Target,
                              bridge: BridgeModel,
                              interp: &PythonInterpreter,
                              editable: bool|
         -> (HashMap<String, String>, Option<String>) {
            let mut ctx = crate::build_orchestrator::tests::synthetic_pyo3_context(
                tmp.path(),
                target.clone(),
                bridge.pyo3().and_then(|p| p.stable_abi),
                Vec::new(),
            );
            ctx.project.target_dir = tmp.path().join("target");
            ctx.project.editable = editable;
            let mut cmd = std::process::Command::new("cargo");
            super::pyo3_env::configure_pyo3_env(
                &mut cmd,
                &ctx,
                Some(interp),
                &bridge,
                &target,
                target.target_triple(),
            )
            .unwrap();
            let envs: HashMap<String, String> = cmd
                .get_envs()
                .filter_map(|(k, v)| {
                    Some((
                        k.to_string_lossy().into_owned(),
                        v?.to_string_lossy().into_owned(),
                    ))
                })
                .collect();
            let cfg_text = envs
                .get("PYO3_CONFIG_FILE")
                .map(|p| fs::read_to_string(p).unwrap());
            (envs, cfg_text)
        };

        let py310_lin = PythonInterpreter::placeholder(3, 10, &linux_cross);
        let py311_lin = PythonInterpreter::placeholder(3, 11, &linux_cross);
        let py311_win = PythonInterpreter::placeholder(3, 11, &win_cross);

        let (envs_310, cfg_310) =
            check_pyo3_env(linux_cross.clone(), old_abi3.clone(), &py310_lin, false);
        assert!(!envs_310.contains_key("PYO3_NO_PYTHON"));
        assert!(!envs_310.contains_key("PYO3_CROSS_LIB_DIR"));
        assert!(cfg_310.unwrap().contains("abi3=false"));

        let (envs_311, cfg_311) =
            check_pyo3_env(linux_cross.clone(), old_abi3.clone(), &py311_lin, false);
        assert_eq!(
            envs_311.get("PYO3_NO_PYTHON").map(String::as_str),
            Some("1")
        );
        assert!(cfg_311.unwrap().contains("abi3=true"));

        let (envs_win, _) = check_pyo3_env(win_cross, old_abi3, &py311_win, false);
        assert!(!envs_win.contains_key("PYO3_NO_PYTHON"));

        let (envs_modern, _) = check_pyo3_env(linux_cross, abi3_py311, &py311_lin, false);
        assert!(!envs_modern.contains_key("PYO3_NO_PYTHON"));

        let (envs_mac_ed, _) = check_pyo3_env(mac.clone(), pyo3_bridge(None), &py310, true);
        assert!(!envs_mac_ed.contains_key("MACOSX_DEPLOYMENT_TARGET"));

        let mut ctx_mac = crate::build_orchestrator::tests::synthetic_pyo3_context(
            tmp.path(),
            mac,
            None,
            Vec::new(),
        );
        ctx_mac.project.pyproject_toml = Some(
            toml::from_str(
                "[build-system]\nrequires = []\nbuild-backend = \"maturin\"\n[tool.maturin.target.x86_64-apple-darwin]\nmacos-deployment-target = \"12.5\"\n",
            )
            .unwrap(),
        );
        assert_eq!(
            super::pyo3_env::macos_deployment_target_with_env(
                &ctx_mac,
                "x86_64-apple-darwin",
                Some("13.0"),
            ),
            ("13.0".to_string(), "environment")
        );
        assert_eq!(
            super::pyo3_env::macos_deployment_target_with_env(
                &ctx_mac,
                "x86_64-apple-darwin",
                None
            ),
            ("12.5".to_string(), "configuration")
        );
        let (default_ver, source) = super::pyo3_env::macos_deployment_target_with_env(
            &ctx_mac,
            "aarch64-apple-darwin",
            None,
        );
        assert_eq!(source, "default");
        assert_eq!(default_ver, "11.0");
    }
}
