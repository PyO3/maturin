use super::ensure_target_maturin_dir;
use crate::target::rustc_macosx_target_version;
use crate::{BridgeModel, BuildContext, PythonInterpreter, Target};
use anyhow::{Context, Result};
use fs_err as fs;
use normpath::PathExt;
use std::env;
use std::process::Command;
use tracing::debug;

/// The first version of pyo3 that supports building Windows abi3 wheel
/// without `PYO3_NO_PYTHON` environment variable
const PYO3_ABI3_NO_PYTHON_VERSION: (u64, u64, u64) = (0, 16, 4);

/// The first version of pyo3 that has a target_abi parameter in build
/// configuration files
const PYO3_TARGET_ABI_PARAMETER_VERSION: (u64, u64, u64) = (0, 29, 0);

/// Returns the PyO3 version as a comparable tuple, or `(0, 0, 0)` for non-PyO3
/// bridges.
pub(super) fn pyo3_version(bridge_model: &BridgeModel) -> (u64, u64, u64) {
    bridge_model
        .pyo3()
        .map(|pyo3| (pyo3.version.major, pyo3.version.minor, pyo3.version.patch))
        .unwrap_or((0, 0, 0))
}

/// Returns whether the user supplied their own `PYO3_CONFIG_FILE`.
pub(super) fn user_pyo3_config_file() -> bool {
    env::var_os("PYO3_CONFIG_FILE").is_some()
}

/// Returns whether maturin will generate a `PYO3_CONFIG_FILE` for this build.
///
/// `user_pyo3_config_file` is passed in rather than read from the environment
/// so callers (and tests) control it explicitly.
pub(super) fn should_generate_pyo3_config(
    cross_compiling: bool,
    bridge_model: &BridgeModel,
    interpreter: &PythonInterpreter,
    user_pyo3_config_file: bool,
) -> bool {
    let force_target_abi = bridge_model
        .stable_abi_for_interpreter(interpreter)
        .is_some()
        && pyo3_version(bridge_model) >= PYO3_TARGET_ABI_PARAMETER_VERSION;
    bridge_model.is_pyo3()
        && (force_target_abi || cross_compiling || !interpreter.runnable())
        && !user_pyo3_config_file
}

/// Configure PyO3-related environment variables on the build command.
pub(super) fn configure_pyo3_env(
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
        if let Some(executable) = interpreter.executable() {
            if bridge_model.is_pyo3() {
                debug!("Setting PYO3_PYTHON to {}", executable.display());
                build_command.env("PYO3_PYTHON", executable).env(
                    "PYO3_ENVIRONMENT_SIGNATURE",
                    interpreter.environment_signature(target),
                );
            }

            // and legacy pyo3 versions
            build_command.env("PYTHON_SYS_EXECUTABLE", executable);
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

        if should_generate_pyo3_config(
            target.cross_compiling(),
            bridge_model,
            interpreter,
            user_pyo3_config_file(),
        ) {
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
            write_file_if_changed(&config_file, &pyo3_config)?;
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

pub(super) fn write_file_if_changed(config_file: &std::path::Path, content: &str) -> Result<()> {
    let existing = fs::read_to_string(config_file).unwrap_or_default();
    if content != existing {
        // Write via a per-process temp file and rename so concurrent maturin builds
        // sharing a target directory never observe a partially written config.
        let tmp_file = config_file.with_extension(format!("txt.tmp{}", std::process::id()));
        fs::write(&tmp_file, content).with_context(|| {
            format!(
                "Failed to create pyo3 config file at '{}'",
                tmp_file.display()
            )
        })?;
        fs::rename(&tmp_file, config_file).with_context(|| {
            format!(
                "Failed to move pyo3 config file to '{}'",
                config_file.display()
            )
        })?;
    }
    Ok(())
}

pub(super) fn macos_deployment_target(
    context: &BuildContext,
    target_triple: &str,
) -> (String, &'static str) {
    macos_deployment_target_with_env(
        context,
        target_triple,
        env::var("MACOSX_DEPLOYMENT_TARGET").ok().as_deref(),
    )
}

pub(super) fn macos_deployment_target_with_env(
    context: &BuildContext,
    target_triple: &str,
    env_override: Option<&str>,
) -> (String, &'static str) {
    if let Some(deployment_target) = env_override {
        return (deployment_target.to_string(), "environment");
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
