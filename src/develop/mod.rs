use crate::PlatformTag;
use crate::PythonInterpreter;
use crate::Target;
use crate::bridge::Bindings;
use crate::build_options::CargoOptions;
use crate::compression::CompressionOptions;
use crate::install_backend::{
    InstallBackend, check_pip_exists, find_uv_bin, find_uv_bin_in_venv, find_uv_python,
    is_pixi_venv, is_uv_venv,
};
use crate::python_interpreter::detect_arch_from_python;
use crate::target::AuditWheelMode;
use crate::{
    BridgeModel, BuildContext, BuildOptions, BuildOrchestrator, OutputOptions, PlatformOptions,
    PythonOptions,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use cargo_options::heading;
use fs_err as fs;
use once_cell::sync::Lazy;
use regex::Regex;
use std::path::Path;
use std::path::PathBuf;
use std::str;
use tempfile::TempDir;
use tracing::{debug, instrument};
use url::Url;

/// Install the crate as module in the current virtualenv
#[derive(Debug, clap::Parser)]
pub struct DevelopOptions {
    /// Which kind of bindings to use
    #[arg(short = 'b', long = "bindings", alias = "binding-crate")]
    pub bindings: Option<Bindings>,
    /// Pass --release to cargo
    #[arg(short = 'r', long, help_heading = heading::COMPILATION_OPTIONS, conflicts_with = "profile")]
    pub release: bool,
    /// Build with Profile-Guided Optimization (PGO).
    ///
    /// Requires `pgo-command` to be set in `[tool.maturin]` in pyproject.toml.
    /// This performs a three-phase build: instrumented build, profile training,
    /// and optimized rebuild.
    ///
    /// Implies `--release` unless `--profile` is specified.
    ///
    /// Can also be enabled via the MATURIN_PGO environment variable.
    #[arg(long, env = "MATURIN_PGO", value_parser = clap::builder::FalseyValueParser::new())]
    pub pgo: bool,
    /// Strip the library for minimum file size
    #[arg(long)]
    pub strip: bool,
    /// Install extra requires aka. optional dependencies
    ///
    /// Use as `--extras=extra1,extra2`
    #[arg(
        short = 'E',
        long,
        value_delimiter = ',',
        action = clap::ArgAction::Append
    )]
    pub extras: Vec<String>,
    /// Install dependency groups defined in pyproject.toml (PEP 735)
    ///
    /// Use as `--group=test,docs`
    #[arg(
        short = 'G',
        long,
        value_delimiter = ',',
        action = clap::ArgAction::Append
    )]
    pub group: Vec<String>,
    /// Skip installation, only build the extension module inplace
    ///
    /// Only works with mixed Rust/Python project layout
    #[arg(long)]
    pub skip_install: bool,
    /// Use a specific pip installation instead of the default one.
    ///
    /// This can be used to supply the path to a pip executable when the
    /// current virtualenv does not provide one.
    #[arg(long)]
    pub pip_path: Option<PathBuf>,
    /// `cargo rustc` options
    #[command(flatten)]
    pub cargo_options: CargoOptions,
    /// Use `uv` to install packages instead of `pip`
    #[arg(long)]
    pub uv: bool,

    /// Wheel compression options
    #[command(flatten)]
    pub compression: CompressionOptions,

    /// Auto generate Python type stubs by introspecting the binary. Requires PyO3 and its "experimental-inspect" feature
    #[arg(long)]
    pub generate_stubs: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum UvDiscovery {
    RequiredGlobal,
    OptionalGlobal,
    OptionalVenv,
    Disabled,
}

fn uv_discovery(explicit_uv: bool, uv_venv: bool, pixi_venv: bool) -> UvDiscovery {
    if explicit_uv {
        UvDiscovery::RequiredGlobal
    } else if pixi_venv {
        UvDiscovery::OptionalVenv
    } else if uv_venv {
        UvDiscovery::OptionalGlobal
    } else {
        UvDiscovery::Disabled
    }
}

#[instrument(skip_all)]
fn install_dependencies(
    build_context: &BuildContext,
    extras: &[String],
    groups: &[String],
    python: &Path,
    venv_dir: &Path,
    install_backend: &InstallBackend,
) -> Result<()> {
    if !build_context.project.metadata24.requires_dist.is_empty() {
        let mut extra_names = Vec::with_capacity(extras.len());
        for extra in extras {
            extra_names.push(
                pep508_rs::ExtraName::new(extra.clone())
                    .with_context(|| format!("invalid extra name: {extra}"))?,
            );
        }
        let mut args = vec!["install".to_string()];
        args.extend(
            build_context
                .project
                .metadata24
                .requires_dist
                .iter()
                .map(|x| {
                    let mut pkg = x.clone();
                    // Remove extra marker to make it installable with pip:
                    //
                    // * ` and extra == 'EXTRA_NAME'`
                    // * `; extra == 'EXTRA_NAME'`
                    //
                    // Keep in sync with `Metadata23::merge_pyproject_toml()`
                    pkg.marker = pkg.marker.simplify_extras(&extra_names);
                    pkg.to_string()
                }),
        );
        let status = install_backend
            .make_command(python)
            .args(&args)
            .env("VIRTUAL_ENV", venv_dir)
            .status()
            .with_context(|| format!("Failed to run {} install", install_backend.name()))?;
        if !status.success() {
            bail!(
                r#"{} install finished with "{}""#,
                install_backend.name(),
                status
            )
        }
    }
    let effective_groups = if groups.is_empty() {
        let has_dev_group = build_context
            .project
            .pyproject_toml
            .as_ref()
            .and_then(|p| p.dependency_groups.as_ref())
            .is_some_and(|dg| dg.0.contains_key("dev"));
        if has_dev_group {
            vec!["dev".to_string()]
        } else {
            Vec::new()
        }
    } else {
        groups.to_vec()
    };
    if !effective_groups.is_empty() {
        let mut args = vec!["install".to_string()];
        // pip and uv resolve a bare `--group` against `pyproject.toml` in the current working
        // directory, which breaks when `--manifest-path` points into a subdirectory. Pass the
        // resolved pyproject.toml path explicitly using the `--group <path>:<group>` syntax
        // supported by both backends.
        let pyproject_path = dunce::simplified(&build_context.project.pyproject_toml_path)
            .display()
            .to_string();
        for group in &effective_groups {
            args.push("--group".to_string());
            if group.contains(':') {
                // The user already supplied a `<path>:<group>` form (e.g. for a pyproject.toml in
                // another directory); pass it through unchanged instead of prepending our own path.
                args.push(group.clone());
            } else {
                args.push(format!("{pyproject_path}:{group}"));
            }
        }
        let status = install_backend
            .make_command(python)
            .args(&args)
            .env("VIRTUAL_ENV", venv_dir)
            .status()
            .with_context(|| format!("Failed to run {} install --group", install_backend.name()))?;
        if !status.success() {
            bail!(
                r#"{} install --group finished with "{}""#,
                install_backend.name(),
                status
            )
        }
    }
    Ok(())
}

#[instrument(skip_all, fields(wheel_filename = %wheel_filename.display()))]
fn install_wheel(
    build_context: &BuildContext,
    python: &Path,
    venv_dir: &Path,
    wheel_filename: &Path,
    install_backend: &InstallBackend,
) -> Result<()> {
    let mut cmd = install_backend.make_command(python);
    let output = cmd
        .args(["install", "--no-deps", "--force-reinstall"])
        .arg(dunce::simplified(wheel_filename))
        .env("VIRTUAL_ENV", venv_dir)
        .output()
        .context(format!(
            "{} install failed (ran {:?} with {:?})",
            install_backend.name(),
            cmd.get_program(),
            cmd.get_args().collect::<Vec<_>>(),
        ))?;
    if !output.status.success() {
        bail!(
            "{} install in {} failed running {:?}: {}\n--- Stdout:\n{}\n--- Stderr:\n{}\n---\n",
            install_backend.name(),
            venv_dir.display(),
            cmd.get_args().collect::<Vec<_>>(),
            output.status,
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim(),
        );
    }
    if !output.stderr.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        if let Some(leftover) = detect_pip_in_use_leftover(stderr) {
            bail!(
                "{backend} could not overwrite the installed extension module because it is in use \
                 (most often by a Python process that has already imported the package).\n\
                 {backend} salvaged the install by renaming the old location to a leftover \
                 directory, but it could not delete that leftover — and the leftover still holds \
                 the OLD compiled code. If a Python process imports the package before the \
                 leftover is removed, the import system can resolve the stale copy and silently \
                 run pre-build code.\n\n\
                 To recover:\n  \
                 1. Stop every Python process that imported this package (this releases the file handle).\n  \
                 2. Delete the leftover directory: {leftover}\n  \
                 3. Re-run `maturin develop`.\n\n\
                 Original {backend} output:\n{stderr}",
                backend = install_backend.name(),
            );
        }
        if install_backend.stderr_indicates_problem() {
            crate::ui::warning!(
                "⚠️ Warning: {} raised a warning running {:?}:\n{}",
                install_backend.name(),
                cmd.get_args().collect::<Vec<_>>(),
                stderr,
            );
        }
    }
    if let Err(err) = configure_as_editable(build_context, python, venv_dir, install_backend) {
        crate::ui::warning!("⚠️ Warning: failed to set package as editable: {err}");
    }
    Ok(())
}

/// Detect pip's "Failed to remove contents in a temporary directory" warning
/// when the leftover path looks like an in-use install rename (a basename
/// prefixed with `~`).
///
/// pip handles a locked install file by renaming the old directory to a sibling
/// whose basename is prefixed with `~`, then writing the new wheel files in
/// place. If pip later fails to remove that sibling — typically on Windows when
/// a running Python process still holds the `.pyd` open — it logs this warning
/// and exits with status 0. The leftover keeps the OLD compiled code, so a
/// subsequent import can silently load stale code instead of the freshly
/// installed module.
///
/// Returns the leftover path so callers can surface it to the user.
fn detect_pip_in_use_leftover(stderr: &str) -> Option<&str> {
    static RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"Failed to remove contents in a temporary directory '([^']+)'").unwrap()
    });
    let path = RE.captures(stderr)?.get(1)?.as_str();
    let basename = path.rsplit(['/', '\\']).next().unwrap_or(path);
    basename.starts_with('~').then_some(path)
}

/// Each editable-installed python package has a `direct_url.json` file that includes a `file://` URL
/// indicating the location of the source code of that project. The maturin import hook uses this
/// URL to locate and rebuild editable-installed projects.
///
/// When a maturin package is installed using `pip install -e`, pip takes care of writing the
/// correct URL, however when a maturin package is installed with `maturin develop`, the URL is
/// set to the path to the temporary wheel file created during installation.
#[instrument(skip_all)]
fn configure_as_editable(
    build_context: &BuildContext,
    python: &Path,
    venv_dir: &Path,
    install_backend: &InstallBackend,
) -> Result<()> {
    crate::ui::status!("✏️ Setting installed package as editable");
    install_backend.check_supports_show_files(python)?;
    let mut cmd = install_backend.make_command(python);
    let cmd = cmd
        .args(["show", "--files", &build_context.project.metadata24.name])
        .env("VIRTUAL_ENV", venv_dir);
    debug!("running {:?}", cmd);
    let output = cmd.output()?;
    ensure!(output.status.success(), "failed to list package files");
    if let Some(direct_url_path) = parse_direct_url_path(&String::from_utf8_lossy(&output.stdout))?
    {
        let project_dir = build_context
            .project
            .pyproject_toml_path
            .parent()
            .ok_or_else(|| anyhow!("failed to get project directory"))?;
        let canonical_dir =
            fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());
        let uri = Url::from_file_path(&canonical_dir)
            .map_err(|_| anyhow!("failed to convert project directory to file URL"))?;
        let content = serde_json::to_string(&serde_json::json!({
            "dir_info": { "editable": true },
            "url": uri.as_str(),
        }))?;
        fs::write(direct_url_path, content)?;
    }
    Ok(())
}

fn parse_direct_url_path(pip_show_output: &str) -> Result<Option<PathBuf>> {
    static LOCATION_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"Location: ([^\r\n]*)").unwrap());
    static DIRECT_URL_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"  (.*direct_url.json)").unwrap());

    if let Some(Some(location)) = LOCATION_RE.captures(pip_show_output).map(|c| c.get(1))
        && let Some(Some(direct_url_path)) =
            DIRECT_URL_RE.captures(pip_show_output).map(|c| c.get(1))
    {
        return Ok(Some(
            PathBuf::from(location.as_str()).join(direct_url_path.as_str()),
        ));
    }
    Ok(None)
}

fn default_develop_include_debuginfo(strip: bool, target: &Target) -> bool {
    !strip && target.is_windows()
}

/// Installs a crate by compiling it and copying the shared library to site-packages.
/// Also adds the dist-info directory to make sure pip and other tools detect the library
///
/// Works only in a virtualenv.
pub fn develop(develop_options: DevelopOptions, venv_dir: &Path) -> Result<()> {
    let DevelopOptions {
        bindings,
        release,
        pgo,
        strip,
        extras,
        group,
        skip_install,
        pip_path,
        mut cargo_options,
        uv,
        compression,
        generate_stubs,
    } = develop_options;
    compression.validate()?;

    // set profile to release if specified; `--release` and `--profile` are mutually exclusive
    if release {
        cargo_options.profile = Some("release".to_string());
    }

    let mut target_triple = cargo_options.target.clone();
    let mut target = Target::from_target_triple(cargo_options.target.as_ref())?;
    let python = target.get_venv_python(venv_dir);

    // check python platform and architecture
    if !target.user_specified
        && let Some(detected_target) = detect_arch_from_python(&python, &target)
    {
        target_triple = Some(detected_target);
        target = Target::from_target_triple(target_triple.as_ref())?;
    }

    // Store wheel in a unique location so we don't get name clashes with parallel runs
    let wheel_dir = TempDir::new().context("Failed to create temporary directory")?;

    let build_options = BuildOptions {
        python: PythonOptions {
            interpreter: vec![python.clone()],
            find_interpreter: false,
            allow_prereleases: false,
            bindings,
        },
        platform: PlatformOptions {
            platform_tag: vec![PlatformTag::Linux.into()],
            auditwheel: Some(AuditWheelMode::Skip),
            skip_auditwheel: false,
            #[cfg(feature = "zig")]
            zig: false,
        },
        output: OutputOptions {
            out: Some(wheel_dir.path().to_path_buf()),
            include_debuginfo: default_develop_include_debuginfo(strip, &target),
            sbom_include: Vec::new(),
        },
        cargo: CargoOptions {
            target: target_triple,
            ..cargo_options
        },
        compression,
        generate_stubs,
    };

    let build_context = build_options
        .into_build_context()
        .strip(if strip { Some(true) } else { None })
        .editable(true)
        .pgo(pgo)
        .build()?;

    // Ensure that version information is present, https://github.com/PyO3/maturin/issues/2416
    // (`warn_invalid_version_info` already printed the warning during `build_context` construction.)
    if build_context
        .project
        .pyproject_toml
        .as_ref()
        .is_some_and(|p| !p.has_valid_version_info())
    {
        bail!(
            "Cannot build without valid version information. \
               You need to specify either `project.version` or `project.dynamic = [\"version\"]` in pyproject.toml."
        );
    }

    let install_backend = if skip_install {
        None
    } else {
        let interpreter_executable = resolve_install_interpreter_executable(
            &build_context.python.interpreter,
            &python,
            &build_context.project.target,
            build_context.project.bridge(),
        )?;

        let uv_info = match uv_discovery(uv, is_uv_venv(venv_dir), is_pixi_venv(venv_dir)) {
            UvDiscovery::RequiredGlobal => {
                // Explicit --uv keeps the existing behavior: use uv from the
                // interpreter when possible, otherwise allow a uv binary from PATH.
                Some(find_uv_python(&interpreter_executable).or_else(|_| find_uv_bin()))
            }
            UvDiscovery::OptionalVenv => {
                // Pixi environments can contain either pip or uv. Only auto-select
                // uv when it belongs to this environment; a global uv must not
                // hijack a pixi environment that provides pip instead.
                find_uv_python(&interpreter_executable)
                    .or_else(|_| find_uv_bin_in_venv(venv_dir))
                    .ok()
                    .map(Ok)
            }
            UvDiscovery::OptionalGlobal => {
                // Preserve automatic uv selection for uv-created virtual environments.
                find_uv_python(&interpreter_executable)
                    .or_else(|_| find_uv_bin())
                    .ok()
                    .map(Ok)
            }
            UvDiscovery::Disabled => None,
        };
        let backend = if let Some(uv_info) = uv_info {
            let (uv_path, uv_args) = uv_info?;
            InstallBackend::Uv {
                path: uv_path,
                args: uv_args,
            }
        } else {
            check_pip_exists(&interpreter_executable, pip_path.as_ref()).context(
                "Failed to find pip (if working with a uv venv try `maturin develop --uv`)",
            )?;
            InstallBackend::Pip {
                path: pip_path.clone(),
            }
        };
        Some(backend)
    };

    if let Some(ref install_backend) = install_backend {
        install_dependencies(
            &build_context,
            &extras,
            &group,
            &python,
            venv_dir,
            install_backend,
        )?;
    }

    let orchestrator = BuildOrchestrator::new(&build_context);
    let wheels = orchestrator.build_wheels()?;
    if let Some(ref install_backend) = install_backend {
        for wheel in &wheels {
            install_wheel(
                &build_context,
                &python,
                venv_dir,
                &wheel.path,
                install_backend,
            )?;
            crate::ui::status!(
                "🛠 Installed {}-{}",
                build_context.project.metadata24.name,
                build_context.project.metadata24.version
            );
        }
    }

    Ok(())
}

/// Resolve the runnable Python executable used to install dependencies and
/// wheels into the active virtualenv.
///
/// When `PYO3_CONFIG_FILE` is set or cross-compiling via `--target`, the build
/// context's resolved interpreter is non-runnable (`probe: None`), so fall back
/// directly to the virtualenv's `python` without re-probing it against the
/// target (which would reject host Python on cross-arch targets).
fn resolve_install_interpreter_executable(
    interpreters: &[PythonInterpreter],
    venv_python: &Path,
    target: &Target,
    bridge: &BridgeModel,
) -> Result<PathBuf> {
    resolve_install_interpreter_executable_with(
        interpreters,
        venv_python,
        target,
        bridge,
        |python, target, bridge| PythonInterpreter::check_executable(python, target, bridge),
    )
}

fn resolve_install_interpreter_executable_with(
    interpreters: &[PythonInterpreter],
    venv_python: &Path,
    target: &Target,
    bridge: &BridgeModel,
    probe: impl FnOnce(&Path, &Target, &BridgeModel) -> Result<Option<PythonInterpreter>>,
) -> Result<PathBuf> {
    if let Some(interp) = interpreters.first() {
        return Ok(interp
            .executable()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| venv_python.to_path_buf()));
    }
    let checked = probe(venv_python, target, bridge)?.ok_or_else(|| {
        anyhow!("Expected `python` to be a python interpreter inside a virtualenv ಠ_ಠ")
    })?;
    Ok(checked
        .executable()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| venv_python.to_path_buf()))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{UvDiscovery, detect_pip_in_use_leftover, parse_direct_url_path, uv_discovery};

    #[test]
    fn test_uv_discovery_explicit_uv_allows_global_fallback() {
        assert_eq!(uv_discovery(true, false, true), UvDiscovery::RequiredGlobal);
    }

    #[test]
    fn test_uv_discovery_pixi_only_allows_environment_uv() {
        assert_eq!(uv_discovery(false, false, true), UvDiscovery::OptionalVenv);
    }

    #[test]
    fn test_uv_discovery_uv_venv_preserves_global_fallback() {
        assert_eq!(
            uv_discovery(false, true, false),
            UvDiscovery::OptionalGlobal
        );
    }

    #[test]
    fn test_uv_discovery_plain_venv_is_disabled() {
        assert_eq!(uv_discovery(false, false, false), UvDiscovery::Disabled);
    }

    #[test]
    fn test_detect_pip_in_use_leftover_windows() {
        let stderr = "WARNING: Failed to remove contents in a temporary directory \
            'C:\\Users\\me\\venv\\Lib\\site-packages\\~ackage'.\r\n  \
            You can safely remove it manually.";
        assert_eq!(
            detect_pip_in_use_leftover(stderr),
            Some("C:\\Users\\me\\venv\\Lib\\site-packages\\~ackage"),
        );
    }

    #[test]
    fn test_detect_pip_in_use_leftover_unix() {
        let stderr = "WARNING: Failed to remove contents in a temporary directory \
            '/home/me/venv/lib/python3.11/site-packages/~ackage'.\n  \
            You can safely remove it manually.";
        assert_eq!(
            detect_pip_in_use_leftover(stderr),
            Some("/home/me/venv/lib/python3.11/site-packages/~ackage"),
        );
    }

    #[test]
    fn test_detect_pip_in_use_leftover_ignores_non_tilde_temp_dir() {
        // Same warning text, but the leftover basename has no `~` prefix — this is
        // an unrelated cleanup hiccup, not an in-use install. Keep it as a warning.
        let stderr = "WARNING: Failed to remove contents in a temporary directory \
            '/tmp/pip-build-xyz'.\n  You can safely remove it manually.";
        assert_eq!(detect_pip_in_use_leftover(stderr), None);
    }

    #[test]
    fn test_detect_pip_in_use_leftover_ignores_unrelated_warnings() {
        let stderr = "WARNING: You are using pip version 20.0.0; \
            however, version 24.0 is available.";
        assert_eq!(detect_pip_in_use_leftover(stderr), None);
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn test_parse_direct_url() {
        let example_with_direct_url = "\
Name: my-project
Version: 0.1.0
Location: /foo bar/venv/lib/pythonABC/site-packages
Editable project location: /tmp/temporary.whl
Files:
  my_project-0.1.0+abc123de.dist-info/INSTALLER
  my_project-0.1.0+abc123de.dist-info/METADATA
  my_project-0.1.0+abc123de.dist-info/RECORD
  my_project-0.1.0+abc123de.dist-info/REQUESTED
  my_project-0.1.0+abc123de.dist-info/WHEEL
  my_project-0.1.0+abc123de.dist-info/direct_url.json
  my_project-0.1.0+abc123de.dist-info/entry_points.txt
  my_project.pth
";
        let expected_path = PathBuf::from(
            "/foo bar/venv/lib/pythonABC/site-packages/my_project-0.1.0+abc123de.dist-info/direct_url.json",
        );
        assert_eq!(
            parse_direct_url_path(example_with_direct_url).unwrap(),
            Some(expected_path)
        );

        let example_without_direct_url = "\
Name: my-project
Version: 0.1.0
Location: /foo bar/venv/lib/pythonABC/site-packages
Files:
  my_project-0.1.0+abc123de.dist-info/INSTALLER
  my_project-0.1.0+abc123de.dist-info/METADATA
  my_project-0.1.0+abc123de.dist-info/RECORD
  my_project-0.1.0+abc123de.dist-info/REQUESTED
  my_project-0.1.0+abc123de.dist-info/WHEEL
  my_project-0.1.0+abc123de.dist-info/entry_points.txt
  my_project.pth
";

        assert_eq!(
            parse_direct_url_path(example_without_direct_url).unwrap(),
            None
        );
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn test_parse_direct_url_windows() {
        let example_with_direct_url_windows = "\
Name: my-project\r
Version: 0.1.0\r
Location: C:\\foo bar\\venv\\Lib\\site-packages\r
Files:\r
  my_project-0.1.0+abc123de.dist-info\\INSTALLER\r
  my_project-0.1.0+abc123de.dist-info\\METADATA\r
  my_project-0.1.0+abc123de.dist-info\\RECORD\r
  my_project-0.1.0+abc123de.dist-info\\REQUESTED\r
  my_project-0.1.0+abc123de.dist-info\\WHEEL\r
  my_project-0.1.0+abc123de.dist-info\\direct_url.json\r
  my_project-0.1.0+abc123de.dist-info\\entry_points.txt\r
  my_project.pth\r
";

        let expected_path = PathBuf::from(
            "C:\\foo bar\\venv\\Lib\\site-packages\\my_project-0.1.0+abc123de.dist-info\\direct_url.json",
        );
        assert_eq!(
            parse_direct_url_path(example_with_direct_url_windows).unwrap(),
            Some(expected_path)
        );
    }

    #[test]
    fn test_resolve_install_interpreter_executable_falls_back_for_non_runnable_config() {
        use super::resolve_install_interpreter_executable_with;
        use crate::{
            BridgeModel, InterpreterKind, InterpreterProbe, PythonInterpreter, Target,
            TargetPythonAbi,
        };

        let target = Target::from_resolved_target_triple("aarch64-pc-windows-msvc").unwrap();
        let bridge = BridgeModel::Bin(None);

        // Simulate PYO3_CONFIG_FILE or `develop --target <cross>`: build context
        // has a non-runnable interpreter (probe: None). Must fall back directly
        // to `venv_python` without re-probing against the cross target.
        let from_config = PythonInterpreter::from_config(
            TargetPythonAbi::lookup_one(&target, InterpreterKind::CPython, (3, 12), "").unwrap(),
        );
        assert!(!from_config.runnable());

        let venv_python = PathBuf::from("/tmp/venv/bin/python");
        let resolved = resolve_install_interpreter_executable_with(
            &[from_config],
            &venv_python,
            &target,
            &bridge,
            |_, _, _| panic!("should not probe against target when an interpreter was resolved"),
        )
        .unwrap();
        assert_eq!(resolved, venv_python);

        // When build context already has a runnable interpreter, use it directly without probing.
        let mut runnable = PythonInterpreter::from_config(
            TargetPythonAbi::lookup_one(&target, InterpreterKind::CPython, (3, 12), "").unwrap(),
        );
        runnable.probe = Some(InterpreterProbe {
            executable: PathBuf::from("/custom/venv/bin/python3"),
            platform: None,
            is_prerelease: false,
        });
        let resolved_direct = resolve_install_interpreter_executable_with(
            &[runnable],
            &venv_python,
            &target,
            &bridge,
            |_, _, _| panic!("should not probe when build context interpreter is runnable"),
        )
        .unwrap();
        assert_eq!(resolved_direct, PathBuf::from("/custom/venv/bin/python3"));

        // When build context has no interpreters (e.g. Bin/Cffi), probe `venv_python`.
        let mut probed_path = None;
        let resolved_probed = resolve_install_interpreter_executable_with(
            &[],
            &venv_python,
            &target,
            &bridge,
            |python, _, _| {
                probed_path = Some(python.to_path_buf());
                let mut interp = PythonInterpreter::from_config(
                    TargetPythonAbi::lookup_one(&target, InterpreterKind::CPython, (3, 12), "")
                        .unwrap(),
                );
                interp.probe = Some(InterpreterProbe {
                    executable: PathBuf::from("/probed/venv/bin/python"),
                    platform: None,
                    is_prerelease: false,
                });
                Ok(Some(interp))
            },
        )
        .unwrap();
        assert_eq!(probed_path.as_deref(), Some(venv_python.as_path()));
        assert_eq!(resolved_probed, PathBuf::from("/probed/venv/bin/python"));
    }

    #[test]
    fn test_default_develop_include_debuginfo_windows_only() {
        use super::default_develop_include_debuginfo;
        use crate::Target;

        let windows = Target::from_resolved_target_triple("x86_64-pc-windows-msvc").unwrap();
        let macos = Target::from_resolved_target_triple("aarch64-apple-darwin").unwrap();
        let linux = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();

        assert!(default_develop_include_debuginfo(false, &windows));
        assert!(!default_develop_include_debuginfo(true, &windows));
        assert!(!default_develop_include_debuginfo(false, &macos));
        assert!(!default_develop_include_debuginfo(true, &macos));
        assert!(!default_develop_include_debuginfo(false, &linux));
        assert!(!default_develop_include_debuginfo(true, &linux));
    }

    #[cfg(unix)]
    #[test]
    fn test_configure_as_editable_uses_uv_backend() {
        use super::{InstallBackend, configure_as_editable};
        use crate::Target;
        use crate::build_orchestrator::tests::synthetic_pyo3_context;
        use fs_err as fs;
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("project");
        let site_packages = tmp.path().join("site-packages");
        let dist_info = site_packages.join("pyo3_abi3_and_abi3t-0.1.0.dist-info");
        fs::create_dir_all(&project_dir).unwrap();
        fs::create_dir_all(&dist_info).unwrap();
        fs::write(project_dir.join("pyproject.toml"), "").unwrap();

        let fake_uv = tmp.path().join("fake-uv");
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"--version\" ]; then\n\
               echo \"uv 0.7.0 (abc1234 2025-05-01)\"\n\
               exit 0\n\
             fi\n\
             if [ \"$1\" = \"pip\" ] && [ \"$2\" = \"show\" ] && [ \"$3\" = \"--files\" ]; then\n\
               echo \"Name: $4\"\n\
               echo \"Location: {}\"\n\
               echo \"Files:\"\n\
               echo \"  pyo3_abi3_and_abi3t-0.1.0.dist-info/direct_url.json\"\n\
               exit 0\n\
             fi\n\
             echo \"unexpected args: $@\" >&2\n\
             exit 1\n",
            site_packages.display()
        );
        fs::write(&fake_uv, script).unwrap();
        fs::set_permissions(&fake_uv, std::fs::Permissions::from_mode(0o755)).unwrap();

        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let ctx = synthetic_pyo3_context(&project_dir, target, None, Vec::new());
        let backend = InstallBackend::Uv {
            path: fake_uv,
            args: Vec::new(),
        };

        // Pass a nonexistent python path to prove `configure_as_editable` uses
        // the active `uv` backend instead of falling back to `python -m pip`.
        configure_as_editable(
            &ctx,
            std::path::Path::new("/nonexistent/python"),
            tmp.path(),
            &backend,
        )
        .unwrap();

        let direct_url: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(dist_info.join("direct_url.json")).unwrap())
                .unwrap();
        assert_eq!(direct_url["dir_info"]["editable"], serde_json::json!(true));
        let expected_url =
            url::Url::from_file_path(fs::canonicalize(&project_dir).unwrap()).unwrap();
        assert_eq!(direct_url["url"], serde_json::json!(expected_url.as_str()));
    }

    #[cfg(unix)]
    #[test]
    fn test_install_wheel_args_benign_stderr_leftover_and_non_utf8_failure() {
        use super::{InstallBackend, install_wheel};
        use crate::Target;
        use crate::build_orchestrator::tests::synthetic_pyo3_context;
        use fs_err as fs;
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let project_dir = tmp.path().join("project");
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(project_dir.join("pyproject.toml"), "").unwrap();
        let wheel_path = tmp.path().join("demo-0.1.0-py3-none-any.whl");
        fs::write(&wheel_path, b"wheel").unwrap();

        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let ctx = synthetic_pyo3_context(&project_dir, target, None, Vec::new());

        // Case 1: exit 0 with benign stderr warning passes `--no-deps` and succeeds.
        let args_log = tmp.path().join("args.log");
        let ok_pip = tmp.path().join("fake-pip-ok");
        fs::write(
            &ok_pip,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$@\" >> \"{}\"\n\
                 echo \"WARNING: benign pip deprecation warning\" >&2\n\
                 exit 0\n",
                args_log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&ok_pip, std::fs::Permissions::from_mode(0o755)).unwrap();

        install_wheel(
            &ctx,
            std::path::Path::new("/fake/python"),
            tmp.path(),
            &wheel_path,
            &InstallBackend::Pip { path: Some(ok_pip) },
        )
        .unwrap();
        let recorded_args: Vec<String> = fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        assert!(recorded_args.iter().any(|a| a == "install"));
        assert!(recorded_args.iter().any(|a| a == "--no-deps"));
        assert!(recorded_args.iter().any(|a| a == "--force-reinstall"));
        assert!(
            recorded_args
                .iter()
                .any(|a| a == &wheel_path.display().to_string())
        );

        // Case 2: exit 0 with pip's `~` in-use leftover warning returns Err.
        let leftover_pip = tmp.path().join("fake-pip-leftover");
        fs::write(
            &leftover_pip,
            "#!/bin/sh\n\
             echo \"WARNING: Failed to remove contents in a temporary directory '/venv/site-packages/~demo'.\" >&2\n\
             exit 0\n",
        )
        .unwrap();
        fs::set_permissions(&leftover_pip, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = install_wheel(
            &ctx,
            std::path::Path::new("/fake/python"),
            tmp.path(),
            &wheel_path,
            &InstallBackend::Pip {
                path: Some(leftover_pip),
            },
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("could not overwrite the installed extension module"),
            "unexpected error: {err:#}"
        );

        // Case 3: non-zero exit with non-UTF-8 stderr decodes lossily instead of failing UTF-8.
        let bad_utf8_pip = tmp.path().join("fake-pip-nonutf8");
        fs::write(
            &bad_utf8_pip,
            "#!/bin/sh\n\
             printf 'pip error \\377\\376\\n' >&2\n\
             exit 1\n",
        )
        .unwrap();
        fs::set_permissions(&bad_utf8_pip, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = install_wheel(
            &ctx,
            std::path::Path::new("/fake/python"),
            tmp.path(),
            &wheel_path,
            &InstallBackend::Pip {
                path: Some(bad_utf8_pip),
            },
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("pip install in"), "unexpected error: {msg}");
        assert!(
            msg.contains("pip error \u{FFFD}"),
            "expected lossy UTF-8 replacement in error: {msg}"
        );
    }
}
