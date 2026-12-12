use crate::bridge::{
    CrateDependencies, StableAbiVersion, find_bridge_with_deps, has_windows_import_lib_support,
    upgrade_bridge_stable_abi,
};
use crate::build_options::{BuildOptions, TargetTriple};
use crate::metadata::Metadata24;
use crate::project_layout::ProjectResolver;
use crate::pyproject_toml::{CargoTarget, FeatureSpec, SbomConfig};
use crate::python_interpreter::{
    InterpreterResolver, PythonInterpreter, detect_arch_from_python,
    detect_target_from_cross_python,
};
use crate::target::{AuditWheelMode, CompatibilityTag, PlatformTag, is_arch_supported_by_pypi};
use crate::{
    ArtifactContext, BridgeModel, BuildContext, PlatformContext, ProjectContext, PyProjectToml,
    PythonContext, Target,
};
use anyhow::{Result, anyhow, bail};
use cargo_metadata::CrateType;
use std::collections::HashSet;
use std::env;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{debug, instrument};

impl BuildOptions {
    /// Start building a [`BuildContext`] from these options.
    ///
    /// Returns a [`BuildContextBuilder`] with fluent setters for build-mode
    /// flags (`strip`, `editable`, `sdist_only`, `pyproject_toml_path`, `pgo`,
    /// `pre_existing_metadata_dir`, `default_profile`)
    /// before calling [`.build()`](BuildContextBuilder::build).
    pub fn into_build_context(self) -> BuildContextBuilder {
        BuildContextBuilder::new(self)
    }
}

/// Builder for constructing a [`BuildContext`] from [`BuildOptions`].
///
/// Created via [`BuildOptions::into_build_context()`], then configured
/// with chained setter methods before calling [`build()`](Self::build).
#[derive(Debug)]
pub struct BuildContextBuilder {
    build_options: BuildOptions,
    strip: Option<bool>,
    editable: bool,
    sdist_only: bool,
    all_features_for_path_deps: bool,
    pyproject_toml_path: Option<PathBuf>,
    pgo: bool,
    pre_existing_metadata_dir: Option<PathBuf>,
    default_profile: Option<String>,
}

impl BuildContextBuilder {
    pub(crate) fn new(build_options: BuildOptions) -> Self {
        Self {
            build_options,
            strip: None,
            editable: false,
            sdist_only: false,
            all_features_for_path_deps: false,
            pyproject_toml_path: None,
            pgo: false,
            pre_existing_metadata_dir: None,
            default_profile: None,
        }
    }

    /// Override whether compiled artifacts should be stripped.
    pub fn strip(mut self, strip: Option<bool>) -> Self {
        self.strip = strip;
        self
    }

    /// Build an editable wheel instead of a standard wheel.
    pub fn editable(mut self, editable: bool) -> Self {
        self.editable = editable;
        self
    }

    /// Skip Python interpreter discovery when only building an sdist.
    pub fn sdist_only(mut self, sdist_only: bool) -> Self {
        self.sdist_only = sdist_only;
        self
    }

    /// Enable `--all-features` when local path dependencies exist so optional
    /// path dependencies are included when building a standalone sdist.
    pub fn all_features_for_path_deps(mut self, enable: bool) -> Self {
        self.all_features_for_path_deps = enable;
        self
    }

    /// Use an explicit `pyproject.toml` path instead of discovering one relative to `Cargo.toml`.
    pub fn pyproject_toml_path(mut self, path: Option<PathBuf>) -> Self {
        self.pyproject_toml_path = path;
        self
    }

    /// Enable Profile-Guided Optimization (PGO) using `tool.maturin.pgo-command`.
    pub fn pgo(mut self, pgo: bool) -> Self {
        self.pgo = pgo;
        self
    }

    /// Pass a pre-generated `.dist-info` directory (PEP 517 `metadata_directory`).
    pub fn pre_existing_metadata_dir(mut self, path: Option<PathBuf>) -> Self {
        self.pre_existing_metadata_dir = path;
        self
    }

    /// Fallback Cargo profile to use when neither CLI flags nor `pyproject.toml` specify one.
    pub fn default_profile(mut self, profile: impl Into<String>) -> Self {
        self.default_profile = Some(profile.into());
        self
    }

    /// Resolve project layout, cargo metadata, target, interpreters, and build flags into a [`BuildContext`].
    #[instrument(skip_all)]
    pub fn build(self) -> Result<BuildContext> {
        let Self {
            build_options,
            strip,
            editable,
            sdist_only,
            all_features_for_path_deps,
            pyproject_toml_path: explicit_pyproject_path,
            pgo,
            pre_existing_metadata_dir,
            default_profile,
        } = self;
        build_options.compression.validate()?;
        let ProjectResolver {
            project_layout,
            cargo_toml_path,
            cargo_toml,
            pyproject_toml_path,
            pyproject_toml,
            module_name,
            metadata24,
            mut cargo_options,
            cargo_metadata,
            mut merged_pyproject_options,
        } = ProjectResolver::resolve(
            build_options.cargo.manifest_path.clone(),
            build_options.cargo.clone(),
            editable,
            explicit_pyproject_path,
            all_features_for_path_deps,
        )?;
        let pyproject = pyproject_toml.as_ref();

        let bindings = build_options.python.bindings.or_else(|| {
            pyproject.and_then(|x| {
                if x.bindings().is_some() {
                    merged_pyproject_options.push("bindings");
                }
                x.bindings()
            })
        });

        let cli_overrides_pyproject_features =
            !cargo_options.features.is_empty() && !merged_pyproject_options.features_from_pyproject;
        let pyproject_for_stable_abi = if cli_overrides_pyproject_features {
            None
        } else {
            pyproject
        };

        // Detect bridge without conditional pyo3 features — those are
        // evaluated after interpreter resolution via upgrade_bridge_stable_abi.
        let crate_deps = CrateDependencies::resolve(&cargo_metadata, &cargo_options)?;
        let bridge = find_bridge_with_deps(&cargo_metadata, bindings, &crate_deps)?;

        // Validated after bridge detection rather than inside `ProjectLayout`
        // so layout resolution stays independent of bindings and both explicit
        // `bindings = "bin"` and auto-detected binary crates share one check.
        // Note: as a result, a `bin` crate with `extension-layout = "in-package"`
        // and no Python package directory reports the missing-package error first.
        let extension_layout = pyproject.map(|p| p.extension_layout()).unwrap_or_default();
        validate_extension_layout_for_bridge(&bridge, extension_layout)?;

        if !bridge.is_bin() && project_layout.extension_name.contains('-') {
            bail!(
                "The module name must not contain a minus `-` \
                 (Make sure you have set an appropriate [lib] name or \
                 [tool.maturin] module-name in your pyproject.toml)"
            );
        }

        let (target, universal2) = resolve_target(
            build_options.cargo.target.clone(),
            build_options.python.interpreter.first(),
        )?;

        let target_dir = build_options
            .cargo
            .target_dir
            .clone()
            .unwrap_or_else(|| cargo_metadata.target_directory.clone().into_std_path_buf());

        let wheel_dir = match build_options.output.out {
            Some(ref dir) => dir.clone(),
            None => target_dir.join("wheels"),
        };

        let (interpreter, host_python) = Self::resolve_interpreters(
            &build_options,
            sdist_only,
            &target,
            &bridge,
            &metadata24,
            &cargo_metadata,
            &crate_deps,
            pyproject_for_stable_abi,
        )?;

        // Select the stable ABI after interpreter resolution. This allows
        // combined abi3/abi3t feature sets to choose the one stable ABI family
        // this build can actually produce.
        let bridge =
            upgrade_bridge_stable_abi(bridge, &crate_deps, pyproject_for_stable_abi, &interpreter)?;
        debug!("Resolved bridge model: {:?}", bridge);
        if let Some(stable_abi) = bridge.pyo3().and_then(|p| p.stable_abi.as_ref()) {
            match stable_abi.version {
                StableAbiVersion::Version(major, minor) => {
                    crate::ui::status!(
                        "🔗 Found {bridge} bindings with {}-py{}.{} support",
                        stable_abi.kind,
                        major,
                        minor
                    );
                }
                StableAbiVersion::CurrentPython => {
                    crate::ui::status!(
                        "🔗 Found {bridge} bindings with {} support",
                        stable_abi.kind
                    );
                }
            }
        } else {
            crate::ui::status!("🔗 Found {bridge} bindings");
        }

        if cargo_options.args.is_empty() {
            // if not supplied on command line, try pyproject.toml
            let tool_maturin = pyproject.and_then(|p| p.maturin());
            if let Some(args) = tool_maturin.and_then(|x| x.rustc_args.as_ref()) {
                cargo_options.args.extend(args.iter().cloned());
                merged_pyproject_options.push("rustc-args");
            }
        }

        let (strip, include_debuginfo, auditwheel) =
            Self::resolve_build_flags(strip, &build_options, pyproject, &target);

        let sbom = Self::resolve_sbom_config(&build_options, pyproject);

        let ResolvedPlatformTags {
            platform_tags,
            pypi_validation,
        } = resolve_platform_tags(
            build_options.platform.platform_tag,
            &target,
            &bridge,
            pyproject,
            &mut merged_pyproject_options.applied,
            #[cfg(feature = "zig")]
            build_options.platform.zig,
        )?;

        validate_bridge_type(&bridge, &target, &platform_tags)?;

        // linux tag can not be mixed with manylinux and musllinux tags
        if platform_tags.len() > 1 && platform_tags.iter().any(|tag| !tag.is_portable()) {
            bail!("Cannot mix linux and manylinux/musllinux platform tags",);
        }

        if !merged_pyproject_options.is_empty() {
            crate::ui::status!(
                "📡 Using build options {} from pyproject.toml",
                merged_pyproject_options.applied.join(", ")
            );
        }

        let config_targets = pyproject.and_then(|x| x.targets());
        let compile_targets = select_compile_targets(&cargo_metadata, &bridge, config_targets)?;

        let crate_name = cargo_toml.package.name;
        let include_import_lib = pyproject
            .map(|p| p.include_import_lib())
            .unwrap_or_default();
        let conditional_features = if merged_pyproject_options.features_from_pyproject {
            pyproject_toml
                .as_ref()
                .and_then(|p| p.maturin())
                .and_then(|m| m.features.clone())
                .map(|specs| FeatureSpec::split(specs).1)
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        if cargo_options.profile.is_none() {
            if let Some(default_profile) = default_profile {
                cargo_options.profile = Some(default_profile);
            } else if pgo {
                // PGO-optimizing a debug build makes no sense, so `--pgo` defaults
                // to the release profile unless another profile was requested via
                // CLI (`--profile`/`--release`) or `[tool.maturin] profile`.
                cargo_options.profile = Some("release".to_string());
            }
        }

        let pgo_command = if pgo {
            let cmd = pyproject
                .and_then(|p| p.pgo_command())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if cmd.is_none() {
                bail!(
                    "--pgo requires a non-empty `pgo-command` to be set in `[tool.maturin]` in pyproject.toml"
                );
            }
            cmd
        } else {
            None
        };

        Ok(BuildContext {
            project: ProjectContext {
                bridge,
                target,
                project_layout,
                pyproject_toml_path,
                pyproject_toml,
                metadata24,
                crate_name,
                module_name,
                manifest_path: cargo_toml_path,
                target_dir,
                cargo_metadata: Arc::new(cargo_metadata),
                universal2,
                editable,
                cargo_options,
                conditional_features,
                compile_targets,
            },
            artifact: ArtifactContext {
                out: wheel_dir,
                strip,
                compression: build_options.compression,
                sbom,
                include_import_lib,
                include_debuginfo,
                pgo_command,
                generate_stubs: build_options.generate_stubs,
                pre_existing_metadata_dir,
            },
            platform: PlatformContext {
                auditwheel,
                #[cfg(feature = "zig")]
                zig: build_options.platform.zig,
                platform_tag: platform_tags,
                pypi_validation,
            },
            python: PythonContext {
                interpreter,
                host_python,
            },
        })
    }

    /// Resolve Python interpreters for the build.
    #[allow(clippy::too_many_arguments)]
    fn resolve_interpreters(
        build_options: &BuildOptions,
        sdist_only: bool,
        target: &Target,
        bridge: &BridgeModel,
        metadata24: &Metadata24,
        cargo_metadata: &cargo_metadata::Metadata,
        crate_deps: &CrateDependencies,
        pyproject_for_stable_abi: Option<&PyProjectToml>,
    ) -> Result<(Vec<PythonInterpreter>, Option<PathBuf>)> {
        let has_import_lib_support = has_windows_import_lib_support(cargo_metadata, crate_deps)?;
        if sdist_only {
            return Ok((Vec::new(), None));
        }

        let user_interpreters = &build_options.python.interpreter;

        let resolver = InterpreterResolver::new(
            target,
            bridge,
            metadata24.requires_python.as_ref(),
            user_interpreters,
            build_options.python.find_interpreter,
            has_import_lib_support,
        )
        .allow_prereleases(build_options.python.allow_prereleases);
        resolver.resolve_with_bridge_upgrade(|interpreters| {
            upgrade_bridge_stable_abi(
                bridge.clone(),
                crate_deps,
                pyproject_for_stable_abi,
                interpreters,
            )
        })
    }

    /// Resolve strip, debuginfo, and auditwheel mode from CLI + pyproject.toml.
    fn resolve_build_flags(
        strip: Option<bool>,
        build_options: &BuildOptions,
        pyproject: Option<&PyProjectToml>,
        target: &Target,
    ) -> (bool, bool, AuditWheelMode) {
        let strip = strip.unwrap_or_else(|| pyproject.map(|x| x.strip()).unwrap_or_default());
        let include_debuginfo = if strip && build_options.output.include_debuginfo {
            tracing::warn!("--strip is enabled, disabling --include-debuginfo");
            false
        } else if strip {
            false
        } else {
            build_options.output.include_debuginfo
        };
        let skip_auditwheel = pyproject.map(|x| x.skip_auditwheel()).unwrap_or_default()
            || build_options.platform.skip_auditwheel;
        let default_mode = if skip_auditwheel {
            AuditWheelMode::Skip
        } else if target.is_linux() {
            AuditWheelMode::Repair
        } else {
            // macOS and Windows repair support is newer;
            // default to Warn so we don't break existing workflows.
            AuditWheelMode::Warn
        };
        let auditwheel = build_options
            .platform
            .auditwheel
            .or_else(|| {
                if build_options.platform.skip_auditwheel {
                    Some(AuditWheelMode::Skip)
                } else {
                    pyproject.and_then(|x| x.auditwheel())
                }
            })
            .unwrap_or(default_mode);
        (strip, include_debuginfo, auditwheel)
    }

    /// Resolve SBOM configuration from CLI + pyproject.toml.
    fn resolve_sbom_config(
        build_options: &BuildOptions,
        pyproject: Option<&PyProjectToml>,
    ) -> SbomConfig {
        let mut config = pyproject
            .and_then(|x| x.maturin())
            .and_then(|x| x.sbom.clone())
            .unwrap_or_default();
        let had_includes = config.include.is_some();
        let pyproject_includes = config.include.take().unwrap_or_default();
        let merged =
            merge_and_dedup_sbom_includes(&pyproject_includes, &build_options.output.sbom_include);
        config.include = if merged.is_empty() && !had_includes {
            None
        } else {
            Some(merged)
        };
        config
    }
}

/// Merge SBOM include paths from `pyproject.toml` and the CLI, removing
/// duplicates across the full merged list while preserving first-seen
/// order (pyproject entries first, then CLI entries).
///
/// Equality is based on the configured path spelling as written (i.e.
/// plain `PathBuf` equality) — paths are intentionally *not* canonicalized
/// here. Canonicalization and duplicate-output-filename validation happen
/// later in [`crate::sbom::SbomData::write`], which must still reject
/// distinct paths that resolve to the same output filename.
fn merge_and_dedup_sbom_includes(pyproject: &[PathBuf], cli: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut merged = Vec::with_capacity(pyproject.len() + cli.len());
    for path in pyproject.iter().chain(cli.iter()) {
        if seen.insert(path.clone()) {
            merged.push(path.clone());
        }
    }
    merged
}

/// Resolve the build target and universal2 flag from the user-specified
/// target triple (or `ARCHFLAGS`) and the first interpreter (if any).
fn resolve_target(
    target_triple: Option<TargetTriple>,
    first_interpreter: Option<&PathBuf>,
) -> Result<(Target, bool)> {
    resolve_target_with_archflags(
        target_triple,
        first_interpreter,
        env::var("ARCHFLAGS").ok().as_deref(),
    )
}

fn resolve_target_with_archflags(
    target_triple: Option<TargetTriple>,
    first_interpreter: Option<&PathBuf>,
    arch_flags: Option<&str>,
) -> Result<(Target, bool)> {
    let mut target_triple = target_triple;
    let mut universal2 = target_triple == Some(TargetTriple::Universal2);

    // Also try to determine universal2 from ARCHFLAGS environment variable
    if target_triple.is_none()
        && let Some(arch_flags) = arch_flags
    {
        let arches: HashSet<&str> = arch_flags
            .split("-arch")
            .filter_map(|x| {
                let x = x.trim();
                if x.is_empty() { None } else { Some(x) }
            })
            .collect();
        match (arches.contains("x86_64"), arches.contains("arm64")) {
            (true, true) => universal2 = true,
            (true, false) => {
                target_triple = Some(TargetTriple::Regular("x86_64-apple-darwin".to_string()))
            }
            (false, true) => {
                target_triple = Some(TargetTriple::Regular("aarch64-apple-darwin".to_string()))
            }
            (false, false) => {}
        }
    };
    if universal2 {
        target_triple = Some(TargetTriple::Regular("aarch64-apple-darwin".to_string()));
    }

    let mut target = Target::from_target_triple(target_triple.as_ref())?;
    if !target.user_specified && !universal2 {
        if let Some(interpreter) = first_interpreter {
            if let Some(detected_target) = detect_target_from_cross_python(interpreter) {
                target = Target::from_target_triple(Some(&detected_target))?;
            } else if let Some(detected_target) = detect_arch_from_python(interpreter, &target) {
                target = Target::from_target_triple(Some(&detected_target))?;
            }
        } else if let Some(detected_target) = detect_target_from_cross_python(&target.get_python())
        {
            target = Target::from_target_triple(Some(&detected_target))?;
        }
    }

    Ok((target, universal2))
}

/// Real platform tags plus whether PyPI filename validation was requested via the pypi compatibility option.
#[derive(Debug)]
struct ResolvedPlatformTags {
    platform_tags: Vec<PlatformTag>,
    pypi_validation: bool,
}

/// Resolve platform tags from CLI flags, pyproject.toml, and target properties.
fn resolve_platform_tags(
    user_tags: Vec<CompatibilityTag>,
    target: &Target,
    bridge: &BridgeModel,
    pyproject: Option<&PyProjectToml>,
    pyproject_options: &mut Vec<&str>,
    #[cfg(feature = "zig")] use_zig: bool,
) -> Result<ResolvedPlatformTags> {
    let pypi_validation;
    let platform_tags = if user_tags.is_empty() {
        #[cfg(feature = "zig")]
        let zig = use_zig;
        #[cfg(not(feature = "zig"))]
        let zig = false;
        let compatibility = pyproject
            .and_then(|x| {
                if x.compatibility().is_some() {
                    pyproject_options.push("compatibility");
                }
                x.compatibility()
            })
            .or(if zig {
                if target.is_musl_libc() {
                    Some(PlatformTag::Musllinux { major: 1, minor: 2 }.into())
                } else {
                    Some(target.get_minimum_manylinux_tag().into())
                }
            } else if target.is_musl_libc() && !bridge.is_bin() {
                Some(PlatformTag::Musllinux { major: 1, minor: 2 }.into())
            } else {
                None
            });
        pypi_validation = compatibility
            .as_ref()
            .is_some_and(CompatibilityTag::is_pypi);
        if pypi_validation && !is_arch_supported_by_pypi(target) {
            bail!("Rust target {target} is not supported by PyPI");
        }
        if let Some(platform_tag) = compatibility.and_then(CompatibilityTag::into_platform_tag) {
            vec![platform_tag]
        } else {
            Vec::new()
        }
    } else {
        pypi_validation = user_tags.iter().any(CompatibilityTag::is_pypi);
        if pypi_validation && !is_arch_supported_by_pypi(target) {
            bail!("Rust target {target} is not supported by PyPI");
        }
        user_tags
            .into_iter()
            .filter_map(CompatibilityTag::into_platform_tag)
            .collect()
    };

    for platform_tag in &platform_tags {
        if !platform_tag.is_supported() {
            crate::ui::warning!("⚠️  Warning: {platform_tag} is unsupported by the Rust compiler.");
        } else if platform_tag.is_musllinux() && !target.is_musl_libc() {
            crate::ui::warning!("⚠️  Warning: {target} is not compatible with {platform_tag}.");
        }
    }

    Ok(ResolvedPlatformTags {
        platform_tags,
        pypi_validation,
    })
}

/// Select Cargo targets to compile, erroring when none match the configured bindings.
fn select_compile_targets(
    cargo_metadata: &cargo_metadata::Metadata,
    bridge: &BridgeModel,
    config_targets: Option<&[CargoTarget]>,
) -> Result<Vec<cargo_metadata::Target>> {
    let compile_targets = filter_cargo_targets(cargo_metadata, bridge, config_targets)?;
    if compile_targets.is_empty() {
        bail!(
            "No Cargo targets to build, please check your bindings configuration in pyproject.toml."
        );
    }
    Ok(compile_targets)
}

/// Filter cargo targets based on bridge model and optional `[tool.maturin] targets` configuration.
fn filter_cargo_targets(
    cargo_metadata: &cargo_metadata::Metadata,
    bridge: &BridgeModel,
    config_targets: Option<&[CargoTarget]>,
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
        // No `crate-type = ["cdylib"]` in `Cargo.toml`; try compiling a lib target with `--crate-type cdylib`.
        let lib_target = root_pkg.targets.iter().find(|target| {
            target
                .crate_types
                .iter()
                .any(|crate_type| crate::artifact::LIB_CRATE_TYPES.contains(crate_type))
        });
        if let Some(target) = lib_target {
            targets.push(target.clone());
        }
    }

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

fn validate_extension_layout_for_bridge(
    bridge: &BridgeModel,
    extension_layout: crate::ExtensionLayout,
) -> Result<()> {
    if bridge.is_bin() && extension_layout != crate::ExtensionLayout::Auto {
        bail!(
            "`extension-layout` cannot be set with `bin` bindings (only `\"auto\"` is supported)"
        );
    }
    Ok(())
}

/// Checks for bridge/platform type edge cases
fn validate_bridge_type(
    bridge: &BridgeModel,
    target: &Target,
    platform_tags: &[PlatformTag],
) -> Result<()> {
    match bridge {
        BridgeModel::Bin(None) => {
            // Only support two different kind of platform tags when compiling to musl target without any binding crates
            if platform_tags.iter().any(|tag| tag.is_musllinux()) && !target.is_musl_libc() {
                bail!(
                    "Cannot mix musllinux and manylinux platform tags when compiling to {}",
                    target.target_triple()
                );
            }

            if platform_tags.len() > 2 {
                bail!(
                    "Expected only one or two platform tags but found {}",
                    platform_tags.len()
                );
            } else if platform_tags.len() == 2 {
                // The two platform tags can't be the same kind
                let tag_types = platform_tags
                    .iter()
                    .map(|tag| tag.is_musllinux())
                    .collect::<HashSet<_>>();
                if tag_types.len() == 1 {
                    bail!(
                        "Expected only one platform tag but found {}",
                        platform_tags.len()
                    );
                }
            }
        }
        _ => {
            if platform_tags.len() > 1 {
                bail!(
                    "Expected only one platform tag but found {}",
                    platform_tags.len()
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn pyproject_with_compatibility(compatibility: &str) -> PyProjectToml {
        toml::from_str(&format!(
            r#"
            [build-system]
            requires = ["maturin"]
            build-backend = "maturin"

            [tool.maturin]
            compatibility = "{compatibility}"
            "#
        ))
        .unwrap()
    }

    fn resolve_for_test(
        user_tags: Vec<CompatibilityTag>,
        target: &Target,
        pyproject: Option<&PyProjectToml>,
        pyproject_options: &mut Vec<&str>,
    ) -> Result<ResolvedPlatformTags> {
        resolve_platform_tags(
            user_tags,
            target,
            &BridgeModel::Bin(None),
            pyproject,
            pyproject_options,
            #[cfg(feature = "zig")]
            false,
        )
    }

    #[test]
    fn resolve_platform_tags_filters_cli_pypi() {
        let target = Target::from_target_triple(Some(&TargetTriple::Regular(
            "x86_64-unknown-linux-gnu".to_string(),
        )))
        .unwrap();
        let mut pyproject_options = Vec::new();

        let resolved = resolve_for_test(
            vec![CompatibilityTag::Pypi],
            &target,
            None,
            &mut pyproject_options,
        )
        .unwrap();

        assert!(resolved.platform_tags.is_empty());
        assert!(resolved.pypi_validation);
        assert!(pyproject_options.is_empty());
    }

    #[test]
    fn resolve_platform_tags_filters_pyproject_pypi() {
        let target = Target::from_target_triple(Some(&TargetTriple::Regular(
            "x86_64-unknown-linux-gnu".to_string(),
        )))
        .unwrap();
        let pyproject = pyproject_with_compatibility("pypi");
        let mut pyproject_options = Vec::new();

        let resolved = resolve_for_test(
            Vec::new(),
            &target,
            Some(&pyproject),
            &mut pyproject_options,
        )
        .unwrap();

        assert!(resolved.platform_tags.is_empty());
        assert!(resolved.pypi_validation);
        assert_eq!(pyproject_options, vec!["compatibility"]);
    }

    #[test]
    fn resolve_platform_tags_rejects_pyproject_pypi_for_unsupported_target() {
        let target = Target::from_target_triple(Some(&TargetTriple::Regular(
            "riscv32gc-unknown-linux-gnu".to_string(),
        )))
        .unwrap();
        let pyproject = pyproject_with_compatibility("pypi");
        let mut pyproject_options = Vec::new();

        let err = resolve_for_test(
            Vec::new(),
            &target,
            Some(&pyproject),
            &mut pyproject_options,
        )
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Rust target riscv32gc-unknown-linux-gnu is not supported by PyPI"
        );
    }

    #[test]
    fn resolve_platform_tags_rejects_cli_pypi_for_unsupported_target() {
        let target = Target::from_target_triple(Some(&TargetTriple::Regular(
            "riscv32gc-unknown-linux-gnu".to_string(),
        )))
        .unwrap();
        let mut pyproject_options = Vec::new();

        let err = resolve_for_test(
            vec![CompatibilityTag::Pypi],
            &target,
            None,
            &mut pyproject_options,
        )
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Rust target riscv32gc-unknown-linux-gnu is not supported by PyPI"
        );
    }

    #[test]
    fn resolve_platform_tags_cli_pypi_with_linux_retains_linux_and_pypi_validation() {
        let target = Target::from_target_triple(Some(&TargetTriple::Regular(
            "x86_64-unknown-linux-gnu".to_string(),
        )))
        .unwrap();
        let mut pyproject_options = Vec::new();

        let resolved = resolve_for_test(
            vec![
                CompatibilityTag::Pypi,
                CompatibilityTag::Platform(PlatformTag::Linux),
            ],
            &target,
            None,
            &mut pyproject_options,
        )
        .unwrap();

        assert_eq!(resolved.platform_tags, vec![PlatformTag::Linux]);
        assert!(resolved.pypi_validation);
    }

    #[test]
    fn merge_and_dedup_sbom_includes_removes_non_adjacent_duplicates() {
        let pyproject = vec![
            PathBuf::from("a.json"),
            PathBuf::from("b.json"),
            PathBuf::from("a.json"),
        ];
        let cli: Vec<PathBuf> = Vec::new();

        let merged = merge_and_dedup_sbom_includes(&pyproject, &cli);

        assert_eq!(
            merged,
            vec![PathBuf::from("a.json"), PathBuf::from("b.json")]
        );
    }

    #[test]
    fn merge_and_dedup_sbom_includes_preserves_pyproject_then_cli_order() {
        let pyproject = vec![PathBuf::from("a.json"), PathBuf::from("b.json")];
        let cli = vec![
            PathBuf::from("b.json"),
            PathBuf::from("c.json"),
            PathBuf::from("a.json"),
        ];

        let merged = merge_and_dedup_sbom_includes(&pyproject, &cli);

        assert_eq!(
            merged,
            vec![
                PathBuf::from("a.json"),
                PathBuf::from("b.json"),
                PathBuf::from("c.json"),
            ]
        );
    }

    #[test]
    fn merge_and_dedup_sbom_includes_dedups_pyproject_only() {
        let pyproject = vec![
            PathBuf::from("a.json"),
            PathBuf::from("a.json"),
            PathBuf::from("c.json"),
            PathBuf::from("a.json"),
        ];
        let cli: Vec<PathBuf> = Vec::new();

        let merged = merge_and_dedup_sbom_includes(&pyproject, &cli);

        assert_eq!(
            merged,
            vec![PathBuf::from("a.json"), PathBuf::from("c.json")]
        );
    }

    #[test]
    fn resolve_sbom_config_preserves_explicit_empty_include() {
        // An explicitly configured `include = []` in pyproject.toml must stay
        // `Some(vec![])` after resolution, not collapse to `None`. `SbomConfig`
        // is publicly exposed via `BuildContext.artifact.sbom` and derives
        // `Serialize`, so `Some([])` vs `None` is an observable difference
        // (`[]` vs `null`) and also changes whether `SbomData::write` enters
        // its include-handling branch at all.
        let pyproject: PyProjectToml = toml::from_str(
            r#"
            [build-system]
            requires = ["maturin"]
            build-backend = "maturin"

            [tool.maturin.sbom]
            include = []
            "#,
        )
        .unwrap();
        let build_options = BuildOptions::default();

        let config = BuildContextBuilder::resolve_sbom_config(&build_options, Some(&pyproject));

        assert_eq!(config.include, Some(Vec::new()));
    }

    #[test]
    fn resolve_target_honors_archflags_for_cross_compile_on_all_hosts() {
        let (target, universal2) =
            resolve_target_with_archflags(None, None, Some("-arch x86_64 -arch arm64")).unwrap();
        assert!(universal2);
        assert_eq!(target.target_triple(), "aarch64-apple-darwin");

        let (target, universal2) =
            resolve_target_with_archflags(None, None, Some("-arch x86_64")).unwrap();
        assert!(!universal2);
        assert_eq!(target.target_triple(), "x86_64-apple-darwin");

        let (target, universal2) =
            resolve_target_with_archflags(None, None, Some("-arch arm64")).unwrap();
        assert!(!universal2);
        assert_eq!(target.target_triple(), "aarch64-apple-darwin");
    }

    #[test]
    fn resolve_build_flags_strip_overrides_include_debuginfo() {
        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let pyproject_strip: PyProjectToml = toml::from_str(
            r#"
            [build-system]
            requires = ["maturin"]
            build-backend = "maturin"

            [tool.maturin]
            strip = true
            "#,
        )
        .unwrap();
        let mut opts = BuildOptions::default();
        opts.output.include_debuginfo = true;

        // pyproject.toml strip = true disables --include-debuginfo without erroring
        let (strip, include_debuginfo, _) =
            BuildContextBuilder::resolve_build_flags(None, &opts, Some(&pyproject_strip), &target);
        assert_eq!((strip, include_debuginfo), (true, false));

        // Explicit CLI --strip disables --include-debuginfo
        let (strip, include_debuginfo, _) =
            BuildContextBuilder::resolve_build_flags(Some(true), &opts, None, &target);
        assert_eq!((strip, include_debuginfo), (true, false));

        // Explicit CLI strip = Some(false) overrides pyproject.toml strip = true
        let (strip, include_debuginfo, _) = BuildContextBuilder::resolve_build_flags(
            Some(false),
            &opts,
            Some(&pyproject_strip),
            &target,
        );
        assert_eq!((strip, include_debuginfo), (false, true));
    }

    fn synthetic_metadata_with_targets(
        targets: serde_json::Value,
        resolved_features: &[&str],
    ) -> cargo_metadata::Metadata {
        let root_id = "path+file:///ws/demo#0.1.0";
        serde_json::from_value(serde_json::json!({
            "packages": [{
                "name": "demo",
                "version": "0.1.0",
                "id": root_id,
                "dependencies": [],
                "targets": targets,
                "features": {},
                "manifest_path": "/ws/demo/Cargo.toml",
                "edition": "2021"
            }],
            "workspace_members": [root_id],
            "resolve": {
                "nodes": [{
                    "id": root_id,
                    "dependencies": [],
                    "deps": [],
                    "features": resolved_features
                }],
                "root": root_id
            },
            "target_directory": "/ws/target",
            "version": 1,
            "workspace_root": "/ws"
        }))
        .unwrap()
    }

    #[test]
    fn filter_cargo_targets_respects_bin_required_features() {
        let targets = serde_json::json!([
            {
                "kind": ["bin"],
                "crate_types": ["bin"],
                "name": "always",
                "src_path": "/ws/demo/src/main.rs",
                "edition": "2021",
                "required-features": [],
                "doc": true,
                "doctest": false,
                "test": true
            },
            {
                "kind": ["bin"],
                "crate_types": ["bin"],
                "name": "gated",
                "src_path": "/ws/demo/src/bin/gated.rs",
                "edition": "2021",
                "required-features": ["cli"],
                "doc": true,
                "doctest": false,
                "test": true
            }
        ]);

        let without_feature = synthetic_metadata_with_targets(targets.clone(), &[]);
        let selected =
            filter_cargo_targets(&without_feature, &BridgeModel::Bin(None), None).unwrap();
        let names: Vec<&str> = selected.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["always"]);

        let with_feature = synthetic_metadata_with_targets(targets, &["cli"]);
        let selected = filter_cargo_targets(&with_feature, &BridgeModel::Bin(None), None).unwrap();
        let names: Vec<&str> = selected.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["always", "gated"]);
    }

    #[test]
    fn select_compile_targets_errors_on_empty_and_unmatched_config() {
        let lib_only = synthetic_metadata_with_targets(
            serde_json::json!([{
                "kind": ["cdylib"],
                "crate_types": ["cdylib"],
                "name": "demo",
                "src_path": "/ws/demo/src/lib.rs",
                "edition": "2021",
                "required-features": [],
                "doc": true,
                "doctest": false,
                "test": true
            }]),
            &[],
        );
        let bin_only = synthetic_metadata_with_targets(
            serde_json::json!([{
                "kind": ["bin"],
                "crate_types": ["bin"],
                "name": "demo",
                "src_path": "/ws/demo/src/main.rs",
                "edition": "2021",
                "required-features": [],
                "doc": true,
                "doctest": false,
                "test": true
            }]),
            &[],
        );

        let err = select_compile_targets(&lib_only, &BridgeModel::Bin(None), None).unwrap_err();
        assert!(
            err.to_string()
                .contains("No Cargo targets to build, please check your bindings configuration"),
            "unexpected error: {err:#}"
        );

        let err = select_compile_targets(&bin_only, &BridgeModel::Cffi, None).unwrap_err();
        assert!(
            err.to_string()
                .contains("No Cargo targets to build, please check your bindings configuration"),
            "unexpected error: {err:#}"
        );

        let unmatched = [CargoTarget {
            name: "missing".to_string(),
            kind: None,
        }];
        let err =
            select_compile_targets(&lib_only, &BridgeModel::Cffi, Some(&unmatched)).unwrap_err();
        assert!(
            err.to_string().contains("No Cargo targets matched"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn validate_extension_layout_rejects_bin_and_allows_extension_bindings() {
        use crate::ExtensionLayout;
        use crate::bridge::{PyO3, PyO3Crate};

        let pyo3 = BridgeModel::PyO3(PyO3 {
            crate_name: PyO3Crate::PyO3,
            version: semver::Version::new(0, 29, 0),
            stable_abi: None,
            metadata: None,
        });
        let bin_with_pyo3 = BridgeModel::Bin(Some(PyO3 {
            crate_name: PyO3Crate::PyO3,
            version: semver::Version::new(0, 29, 0),
            stable_abi: None,
            metadata: None,
        }));

        for bin in [&BridgeModel::Bin(None), &bin_with_pyo3] {
            validate_extension_layout_for_bridge(bin, ExtensionLayout::Auto).unwrap();
            for layout in [
                ExtensionLayout::Wrapped,
                ExtensionLayout::InPackage,
                ExtensionLayout::TopLevel,
            ] {
                let err = validate_extension_layout_for_bridge(bin, layout).unwrap_err();
                assert!(
                    err.to_string()
                        .contains("`extension-layout` cannot be set with `bin` bindings"),
                    "unexpected error for {bin} + {layout:?}: {err}"
                );
            }
        }

        for bridge in [&pyo3, &BridgeModel::Cffi, &BridgeModel::UniFfi] {
            for layout in [
                ExtensionLayout::Auto,
                ExtensionLayout::Wrapped,
                ExtensionLayout::InPackage,
                ExtensionLayout::TopLevel,
            ] {
                validate_extension_layout_for_bridge(bridge, layout).unwrap();
            }
        }
    }

    #[test]
    fn build_context_rejects_explicit_bin_bindings_with_non_auto_extension_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs_err::create_dir_all(root.join("src")).unwrap();
        fs_err::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs_err::write(
            root.join("Cargo.toml"),
            r#"
[package]
name = "demo_bin"
version = "0.1.0"
edition = "2021"
"#,
        )
        .unwrap();

        let build_for_layout = |layout_val: &str| {
            fs_err::write(
                root.join("pyproject.toml"),
                format!(
                    r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[project]
name = "demo_bin"
version = "0.1.0"
[tool.maturin]
bindings = "bin"
extension-layout = "{layout_val}"
"#
                ),
            )
            .unwrap();
            BuildOptions {
                cargo: crate::CargoOptions {
                    manifest_path: Some(root.join("Cargo.toml")),
                    ..Default::default()
                },
                ..Default::default()
            }
            .into_build_context()
            .sdist_only(true)
            .build()
        };

        build_for_layout("auto").unwrap();
        for layout_val in ["wrapped", "top-level"] {
            let err = build_for_layout(layout_val).unwrap_err();
            assert!(
                err.to_string()
                    .contains("`extension-layout` cannot be set with `bin` bindings"),
                "unexpected error for explicit bindings = \"bin\" + {layout_val}: {err:#}"
            );
        }

        // Also cover `in-package` with explicit `bindings = "bin"` when a Python package exists.
        fs_err::create_dir_all(root.join("demo_bin")).unwrap();
        fs_err::write(root.join("demo_bin/__init__.py"), "").unwrap();
        let err = build_for_layout("in-package").unwrap_err();
        assert!(
            err.to_string()
                .contains("`extension-layout` cannot be set with `bin` bindings"),
            "unexpected error for explicit bindings = \"bin\" + in-package: {err:#}"
        );
    }
}
