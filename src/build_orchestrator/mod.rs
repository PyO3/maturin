mod repair;

use self::repair::{finalize_staged_artifact, finalize_staged_artifacts};
use crate::auditwheel::{AuditedArtifact, Policy};
use crate::binding_generator::{
    BinBindingGenerator, BindingGenerator, CffiBindingGenerator, Pyo3BindingGenerator,
    UniFfiBindingGenerator, generate_binding,
};
use crate::compile::{
    compile_with_pgo, missing_cdylib_error, missing_cdylib_message, warn_missing_py_init,
};
use crate::module_writer::{WheelWriter, add_data, write_pth};
use crate::pgo::{PgoContext, PgoPhase};
use crate::sbom::SbomData;
use crate::source_distribution::source_distribution;
use crate::target::{AuditWheelMode, PlatformTag, WheelTag, validate_wheel_filename_for_pypi};
use crate::ui;
use crate::util::zip_mtime;
use crate::{
    BridgeModel, BuildArtifact, BuildContext, BuiltArtifactTag, BuiltWheel, Metadata24,
    PythonInterpreter, StableAbi, VirtualWriter, pyproject_toml::Format,
};
use anyhow::{Context, Result, anyhow, bail};
use cargo_metadata::CrateType;
use fs_err as fs;
use ignore::overrides::{Override, OverrideBuilder};
use itertools::Itertools;
use normpath::PathExt;
use pyo3_introspection::{introspect_cdylib, module_stub_files};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use tracing::instrument;

/// Orchestrates the build process using the data provided by [BuildContext].
///
/// This struct decouples the high-level build logic (the "verbs") from the
/// partitioned data contexts (the "nouns").
pub struct BuildOrchestrator<'a> {
    context: &'a BuildContext,
    pgo_phase: Option<PgoPhase>,
}

impl<'a> BuildOrchestrator<'a> {
    /// Creates a new orchestrator for the given build context.
    pub fn new(context: &'a BuildContext) -> Self {
        Self {
            context,
            pgo_phase: None,
        }
    }

    fn with_pgo_phase(context: &'a BuildContext, phase: PgoPhase) -> Self {
        Self {
            context,
            pgo_phase: Some(phase),
        }
    }

    /// Returns the underlying build context.
    pub fn context(&self) -> &BuildContext {
        self.context
    }

    /// Checks which kind of bindings we have (pyo3 or cffi or bin) and calls the
    /// correct builder.
    #[instrument(skip_all)]
    pub fn build_wheels(&self) -> Result<Vec<BuiltWheel>> {
        if self.context.artifact.pgo_command.is_some() {
            ui::status!("🚀 Starting PGO build...");
            PgoContext::find_llvm_profdata()?;
        }
        let wheels = self.build_wheels_inner()?;
        if self.context.artifact.pgo_command.is_some() {
            ui::status!("🎉 PGO build complete!");
        }
        Ok(wheels)
    }

    /// Wrapper around a single wheel build that runs a PGO cycle if needed
    fn build_single_wheel<F>(
        &self,
        instrumentation_python: Option<&PythonInterpreter>,
        build: F,
    ) -> Result<BuiltWheel>
    where
        F: for<'ctx> Fn(&BuildOrchestrator<'ctx>) -> Result<BuiltWheel>,
    {
        let Some(pgo_command) = self.context.artifact.pgo_command.clone() else {
            return build(self);
        };
        let instrumentation_python = instrumentation_python.context(
            "PGO builds require a Python interpreter. Please specify one with `--interpreter`.",
        )?;

        self.run_pgo_cycle(
            pgo_command,
            instrumentation_python,
            |instrumented| Ok(build(instrumented)?.path),
            |optimized| build(optimized),
        )
    }

    /// Runs the shared PGO cycle: instrumented build, instrumentation, then optimized build.
    fn run_pgo_cycle<T, BuildInstrumented, BuildOptimized>(
        &self,
        pgo_command: String,
        instrumentation_python: &PythonInterpreter,
        build_instrumented_wheel: BuildInstrumented,
        build_optimized_wheels: BuildOptimized,
    ) -> Result<T>
    where
        BuildInstrumented: for<'ctx> FnOnce(&BuildOrchestrator<'ctx>) -> Result<PathBuf>,
        BuildOptimized: for<'ctx> FnOnce(&BuildOrchestrator<'ctx>) -> Result<T>,
    {
        let pgo_ctx = PgoContext::new(
            self.context.project.target_dir.join("maturin").join("pgo"),
            pgo_command,
        )?;

        ui::status!("📊 Phase 1/3: Building instrumented wheel...");
        let mut instrumented_ctx = self.clone_context_without_pgo();
        let instrumented_out =
            tempfile::TempDir::new().context("Failed to create temp dir for instrumented wheel")?;
        instrumented_ctx.artifact.out = instrumented_out.path().to_path_buf();

        let instrumented_orchestrator = BuildOrchestrator::with_pgo_phase(
            &instrumented_ctx,
            PgoPhase::Generate(pgo_ctx.profdata_dir_path().to_path_buf()),
        );
        let instrumented_wheel_path = build_instrumented_wheel(&instrumented_orchestrator)?;

        ui::status!("🔬 Phase 2/3: Running PGO instrumentation...");
        pgo_ctx.run_instrumentation(
            instrumentation_python,
            &instrumented_wheel_path,
            &self.context.project.project_layout.project_root,
            &self.context.project.pyproject_toml_path,
            self.context.project.pyproject_toml.as_ref(),
            &self.context.project.metadata24.requires_dist,
        )?;
        pgo_ctx.merge_profiles()?;

        ui::status!("⚡ Phase 3/3: Building PGO-optimized wheel...");
        let optimized_ctx = self.clone_context_without_pgo();
        let optimized_orchestrator = BuildOrchestrator::with_pgo_phase(
            &optimized_ctx,
            PgoPhase::Use(pgo_ctx.merged_profdata_path().to_path_buf()),
        );
        build_optimized_wheels(&optimized_orchestrator)
    }

    /// Standard wheel build pipeline (no PGO).
    #[instrument(skip_all)]
    pub(crate) fn build_wheels_inner(&self) -> Result<Vec<BuiltWheel>> {
        // Generate SBOM data once for all wheels (the Rust dependency graph
        // is the same regardless of the target Python interpreter).
        let sbom_data = SbomData::generate(self.context)?;

        let interpreters: Vec<_> = self.context.python.interpreter.iter().collect();
        let wheels =
            match self.context.project.bridge() {
                BridgeModel::Bin(None) => vec![
                    self.build_single_wheel(interpreters.first().copied(), |orchestrator| {
                        orchestrator.build_bin_wheel(None, &sbom_data)
                    })?,
                ],
                BridgeModel::Bin(Some(..)) => self.build_bin_wheels(&interpreters, &sbom_data)?,
                BridgeModel::PyO3(crate::PyO3 { stable_abi, .. }) => match stable_abi {
                    Some(stable_abi) => self.build_stable_abi_wheels(stable_abi, &sbom_data)?,
                    None => self.build_pyo3_wheels(&interpreters, &sbom_data)?,
                },
                BridgeModel::Cffi => vec![self.build_single_wheel(
                    self.context.python.interpreter.first(),
                    |orchestrator| orchestrator.build_cffi_wheel(&sbom_data),
                )?],
                BridgeModel::UniFfi => vec![
                    self.build_single_wheel(interpreters.first().copied(), |orchestrator| {
                        orchestrator.build_uniffi_wheel(&sbom_data)
                    })?,
                ],
            };

        self.validate_wheels_for_pypi(&wheels)?;

        Ok(wheels)
    }

    /// Validates built wheel filenames against PyPI platform tag rules when
    /// `--compatibility pypi` validation was requested.
    fn validate_wheels_for_pypi(&self, wheels: &[BuiltWheel]) -> Result<()> {
        if self.context.platform.pypi_validation {
            for wheel in wheels {
                let filename = wheel
                    .path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or_else(|| anyhow!("Invalid wheel filename: {:?}", wheel.path))?;

                if let Err(error) = validate_wheel_filename_for_pypi(filename) {
                    bail!("PyPI validation failed: {}", error);
                }
            }
        }
        Ok(())
    }

    /// Clone the context with `pgo_command` disabled so PGO phases don't recurse.
    fn clone_context_without_pgo(&self) -> BuildContext {
        let mut ctx = self.context.clone();
        ctx.artifact.pgo_command = None;
        ctx
    }

    /// Builds a source distribution and returns the same metadata as [BuildOrchestrator::build_wheels]
    #[instrument(skip_all)]
    pub fn build_source_distribution(&self) -> Result<Option<BuiltWheel>> {
        fs::create_dir_all(&self.context.artifact.out)
            .context("Failed to create the target directory for the source distribution")?;

        match self.context.project.pyproject_toml.as_ref() {
            Some(pyproject) => {
                let sdist_path = source_distribution(
                    &self.context.project,
                    &self.context.artifact,
                    pyproject,
                    self.excludes(Format::Sdist)?,
                )
                .context("Failed to build source distribution")?;
                Ok(Some(BuiltWheel {
                    path: sdist_path,
                    tag: BuiltArtifactTag::Source,
                }))
            }
            None => Ok(None),
        }
    }

    /// Return the tags of the wheel that this build context builds.
    pub fn tags_from_bridge(&self) -> Result<Vec<WheelTag>> {
        let bridge = self.context.project.bridge();
        let platform_tags: &[PlatformTag] = if self.context.platform.platform_tag.is_empty() {
            &[PlatformTag::Linux]
        } else {
            &self.context.platform.platform_tag
        };
        let tags = match bridge {
            BridgeModel::PyO3(bindings) | BridgeModel::Bin(Some(bindings)) => {
                let platform = self.context.project.get_platform_tag(platform_tags)?;
                let interp = self
                    .context
                    .python
                    .interpreter
                    .first()
                    .context("no python interpreter resolved for tag computation")?;
                match bindings.stable_abi {
                    Some(stable_abi) => {
                        let plan = self.plan_stable_abi_wheels(stable_abi);
                        let abi_tag = stable_abi.kind.wheel_tag();
                        let stable_abi_tag = plan.stable_abi.map(|(_, major, minor)| {
                            WheelTag::new([format!("cp{major}{minor}")], abi_tag, platform.clone())
                        });
                        // Some interpreters in this build may not support the selected stable ABI
                        // family, e.g. 3.14t when abi3t was selected for 3.15.
                        let version_specific_tags = plan
                            .version_specific
                            .iter()
                            .map(|interpreter| {
                                self.context
                                    .project
                                    .get_wheel_tag(interpreter, platform_tags)
                            })
                            .collect::<Result<Vec<_>>>()?;
                        let tags = stable_abi_tag
                            .into_iter()
                            .chain(version_specific_tags)
                            .collect::<Vec<_>>();
                        if tags.is_empty() {
                            bail!("No compatible Python interpreters found for stable ABI build");
                        }
                        tags
                    }
                    None => {
                        vec![self.context.project.get_wheel_tag(interp, platform_tags)?]
                    }
                }
            }
            BridgeModel::Bin(None) | BridgeModel::Cffi | BridgeModel::UniFfi => {
                vec![self.get_universal_tag(platform_tags)?]
            }
        };
        Ok(tags)
    }

    fn add_pth(&self, writer: &mut VirtualWriter<WheelWriter>) -> Result<()> {
        if self.context.project.editable {
            write_pth(
                writer,
                &self.context.project.project_layout,
                &self.context.project.metadata24,
            )?;
        }
        Ok(())
    }

    fn excludes(&self, format: Format) -> Result<Override> {
        let project_dir = match self.context.project.pyproject_toml_path.normalize() {
            Ok(pyproject_toml_path) => pyproject_toml_path.into_path_buf(),
            Err(_) => self
                .context
                .project
                .manifest_path
                .normalize()?
                .into_path_buf(),
        };
        let project_root = project_dir
            .parent()
            .context("Project manifest path has no parent directory")?;
        let mut excludes = OverrideBuilder::new(project_root);
        if let Some(pyproject) = self.context.project.pyproject_toml.as_ref()
            && let Some(glob_patterns) = &pyproject.exclude()
        {
            for glob in glob_patterns
                .iter()
                .filter_map(|glob_pattern| glob_pattern.targets(format))
            {
                excludes.add(glob)?;
            }
        }
        // Ignore sdist output files so that we don't include them in the sdist
        if matches!(format, Format::Sdist)
            && let Some(glob_pattern) = sdist_output_exclude_pattern(
                project_root,
                &self.context.artifact.out,
                &self.context.project.metadata24.get_distribution_escaped(),
            )
        {
            excludes.add(&glob_pattern)?;
        }
        Ok(excludes.build()?)
    }

    /// Returns the universal Python 3 wheel tag for the given platform tags.
    fn get_universal_tag(&self, platform_tags: &[PlatformTag]) -> Result<WheelTag> {
        let platform = self.context.project.get_platform_tag(platform_tags)?;
        Ok(WheelTag::new(
            ["py3".to_string()],
            ["none".to_string()],
            platform,
        ))
    }

    /// Returns user-specified platform tags, or falls back to the auditwheel
    /// policy tag (or `PlatformTag::Linux` on non-Linux / skipped builds) when
    /// no explicit tags were provided.
    fn resolve_platform_tags(&self, policy: Option<&Policy>) -> Vec<PlatformTag> {
        if self.context.platform.platform_tag.is_empty() {
            vec![policy.map_or(PlatformTag::Linux, Policy::platform_tag)]
        } else {
            self.context.platform.platform_tag.clone()
        }
    }

    /// Partitions resolved interpreters into the optional stable-ABI wheel
    /// (its matching interpreters and resolved minimum `(major, minor)` version)
    /// and any remaining interpreters that fall back to version-specific wheels.
    fn plan_stable_abi_wheels(&self, stable_abi: StableAbi) -> StableAbiWheelPlan<'_> {
        let min_version = stable_abi.version.min_version();
        // With mixed abi3 and abi3t features, selecting abi3t for a 3.15+
        // interpreter intentionally sends older interpreters to version-specific wheels.
        let bridge = self.context.project.bridge();
        let (stable_abi_interps, version_specific): (Vec<_>, Vec<_>) = self
            .context
            .python
            .interpreter
            .iter()
            .partition(|interp| bridge.is_stable_abi_for_interpreter(interp));
        let stable_abi = stable_abi_interps.first().copied().map(|first| {
            let (major, minor) = min_version.unwrap_or((first.major as u8, first.minor as u8));
            (stable_abi_interps, major, minor)
        });
        StableAbiWheelPlan {
            stable_abi,
            version_specific,
        }
    }

    /// Build at most one stable ABI wheel, with non-matching interpreters
    /// falling back to version-specific wheels.
    #[instrument(skip_all)]
    pub(crate) fn build_stable_abi_wheels(
        &self,
        stable_abi: &StableAbi,
        sbom_data: &Option<SbomData>,
    ) -> Result<Vec<BuiltWheel>> {
        let plan = self.plan_stable_abi_wheels(*stable_abi);

        if plan.stable_abi.is_none() && plan.version_specific.is_empty() {
            if let Some((major, minor)) = stable_abi.version.min_version() {
                bail!(
                    "No Python interpreters found for {} build (minimum version >= {}.{}). \
                     Please install a compatible Python interpreter or specify one with `--interpreter`.",
                    stable_abi.kind,
                    major,
                    minor,
                );
            } else {
                bail!(
                    "No Python interpreters found for {} build. \
                     Please install a compatible Python interpreter or specify one with `--interpreter`.",
                    stable_abi.kind,
                );
            }
        }

        let mut built_wheels = Vec::new();
        if let Some((stable_abi_interps, major, minor)) = plan.stable_abi {
            let first = stable_abi_interps[0];
            built_wheels.push(self.build_single_wheel(Some(first), |orchestrator| {
                orchestrator.build_pyo3_wheel_stable_abi(
                    &stable_abi_interps,
                    *stable_abi,
                    major,
                    minor,
                    sbom_data,
                )
            })?);
        }
        let version_specific_abi_interps = plan.version_specific;
        if !version_specific_abi_interps.is_empty() {
            let interp_names: HashSet<_> = version_specific_abi_interps
                .iter()
                .map(|interp| interp.to_string())
                .collect();
            ui::warning!(
                "⚠️ Warning: {} does not yet support {} so the build artifacts will be version-specific.",
                stable_abi.kind,
                interp_names.iter().join(", ")
            );
            built_wheels.extend(self.build_pyo3_wheels(&version_specific_abi_interps, sbom_data)?);
        }
        Ok(built_wheels)
    }

    /// Single shared wheel-writing pipeline used by extension and binary wheels.
    ///
    /// `metadata24` is a parameter because binary wheels write a locally mutated metadata copy.
    #[allow(clippy::too_many_arguments)]
    fn write_wheel_inner<F, G>(
        &self,
        tag: &WheelTag,
        metadata24: &Metadata24,
        audited: &mut [AuditedArtifact],
        use_external_lib_shim: bool,
        python_interpreter: Option<&PythonInterpreter>,
        make_generator: F,
        sbom_data: &Option<SbomData>,
        out_dirs: &HashMap<String, PathBuf>,
    ) -> Result<PathBuf>
    where
        F: FnOnce(Rc<tempfile::TempDir>) -> Result<G>,
        G: BindingGenerator,
    {
        let file_options = self
            .context
            .artifact
            .compression
            .get_file_options()
            .last_modified_time(zip_mtime());
        let tag_string = tag.to_string();
        fs::create_dir_all(&self.context.artifact.out)
            .context("Failed to create the target directory for the wheels")?;
        let writer = WheelWriter::new(
            &tag_string,
            &self.context.artifact.out,
            metadata24,
            file_options,
        )?;
        let mut writer = VirtualWriter::new(writer, self.excludes(Format::Wheel)?);
        self.add_external_libs(
            &mut writer,
            audited,
            use_external_lib_shim,
            python_interpreter,
        )?;

        let temp_dir = writer.temp_dir()?;
        let mut generator = make_generator(temp_dir)?;
        generate_binding(&mut writer, &mut generator, self.context, audited, out_dirs)
            .context("Failed to add the files to the wheel")?;

        self.add_pth(&mut writer)?;
        add_data(
            &mut writer,
            metadata24,
            self.context.project.project_layout.data.as_deref(),
        )?;

        SbomData::write(
            sbom_data.as_ref(),
            self.context,
            &mut writer,
            &metadata24.get_dist_info_dir(),
        )?;

        let wheel_path = writer.finish(
            metadata24,
            &self.context.project.project_layout.project_root,
            std::slice::from_ref(tag),
            self.context.artifact.pre_existing_metadata_dir.as_deref(),
        )?;
        finalize_staged_artifacts(audited);
        Ok(wheel_path)
    }

    /// The extension-wheel writing loop. Handles metadata generation, file compression,
    /// and writing the final .whl archive to the output directory.
    fn write_wheel<F, G>(
        &self,
        tag: &WheelTag,
        audited: &mut [AuditedArtifact],
        python_interpreter: Option<&PythonInterpreter>,
        make_generator: F,
        sbom_data: &Option<SbomData>,
        out_dirs: &HashMap<String, PathBuf>,
    ) -> Result<PathBuf>
    where
        F: FnOnce(Rc<tempfile::TempDir>) -> Result<G>,
        G: BindingGenerator,
    {
        self.write_wheel_inner(
            tag,
            &self.context.project.metadata24,
            audited,
            false,
            python_interpreter,
            make_generator,
            sbom_data,
            out_dirs,
        )
    }

    /// Writes a PyO3 wheel for a stable ABI (`abi3` or `abi3t`).
    #[allow(clippy::too_many_arguments)]
    fn write_pyo3_wheel_stable_abi(
        &self,
        stable_abi: StableAbi,
        python_interpreter: Option<&PythonInterpreter>,
        major: u8,
        min_minor: u8,
        audited: &mut [AuditedArtifact],
        platform_tags: &[PlatformTag],
        sbom_data: &Option<SbomData>,
        out_dirs: &HashMap<String, PathBuf>,
    ) -> Result<(PathBuf, WheelTag)> {
        let platform = self.context.project.get_platform_tag(platform_tags)?;
        let abi_tag = stable_abi.kind.wheel_tag();
        let tag = WheelTag::new([format!("cp{major}{min_minor}")], abi_tag, platform);

        let path = self.write_wheel(
            &tag,
            audited,
            python_interpreter,
            |temp_dir| {
                Ok(Pyo3BindingGenerator::new_stable_abi(
                    stable_abi.kind,
                    (major, min_minor),
                    python_interpreter,
                    temp_dir,
                ))
            },
            sbom_data,
            out_dirs,
        )?;
        Ok((path, tag))
    }

    /// For abi3 and abi3t we only need to build a single wheel and we don't
    /// even need a python interpreter for it
    #[instrument(skip_all)]
    pub(crate) fn build_pyo3_wheel_stable_abi(
        &self,
        interpreters: &[&PythonInterpreter],
        stable_abi: StableAbi,
        major: u8,
        min_minor: u8,
        sbom_data: &Option<SbomData>,
    ) -> Result<BuiltWheel> {
        let python_interpreter = interpreters.first().copied();
        let (audited_artifact, policy, out_dirs) = self.compile_and_audit(
            python_interpreter,
            Some(&self.context.project.project_layout.extension_name),
        )?;
        let platform_tags = self.resolve_platform_tags(policy.as_ref());

        let mut audited = [audited_artifact];
        let (wheel_path, tag) = self.write_pyo3_wheel_stable_abi(
            stable_abi,
            python_interpreter,
            major,
            min_minor,
            &mut audited,
            &platform_tags,
            sbom_data,
            &out_dirs,
        )?;

        ui::status!(
            "📦 Built wheel for {} Python ≥ {}.{} to {}",
            stable_abi.kind,
            major,
            min_minor,
            wheel_path.display()
        );
        Ok(BuiltWheel {
            path: wheel_path,
            tag: BuiltArtifactTag::interpreter(tag.python().clone()),
        })
    }

    /// Writes a PyO3 wheel for a specific Python interpreter.
    fn write_pyo3_wheel(
        &self,
        python_interpreter: &PythonInterpreter,
        audited: &mut [AuditedArtifact],
        platform_tags: &[PlatformTag],
        sbom_data: &Option<SbomData>,
        out_dirs: &HashMap<String, PathBuf>,
    ) -> Result<(PathBuf, WheelTag)> {
        let tag = self
            .context
            .project
            .get_wheel_tag(python_interpreter, platform_tags)?;

        let path = self.write_wheel(
            &tag,
            audited,
            Some(python_interpreter),
            |temp_dir| {
                Ok(Pyo3BindingGenerator::new_version_specific(
                    python_interpreter,
                    temp_dir,
                ))
            },
            sbom_data,
            out_dirs,
        )?;
        Ok((path, tag))
    }

    /// Compile, audit, and write a single PyO3 wheel for one interpreter.
    #[instrument(skip_all)]
    pub(crate) fn build_single_pyo3_wheel(
        &self,
        python_interpreter: &PythonInterpreter,
        sbom_data: &Option<SbomData>,
    ) -> Result<BuiltWheel> {
        let (audited_artifact, policy, out_dirs) = self.compile_and_audit(
            Some(python_interpreter),
            Some(&self.context.project.project_layout.extension_name),
        )?;
        let platform_tags = self.resolve_platform_tags(policy.as_ref());
        let mut audited = [audited_artifact];
        let (wheel_path, tag) = self.write_pyo3_wheel(
            python_interpreter,
            &mut audited,
            &platform_tags,
            sbom_data,
            &out_dirs,
        )?;
        Ok(BuiltWheel {
            path: wheel_path,
            tag: BuiltArtifactTag::interpreter(tag.python().clone()),
        })
    }

    /// Builds wheels for a pyo3 extension for all given python versions.
    #[instrument(skip_all)]
    pub(crate) fn build_pyo3_wheels(
        &self,
        interpreters: &[&PythonInterpreter],
        sbom_data: &Option<SbomData>,
    ) -> Result<Vec<BuiltWheel>> {
        let mut wheels = Vec::new();
        for &python_interpreter in interpreters {
            let wheel = self.build_single_wheel(Some(python_interpreter), |orchestrator| {
                orchestrator.build_single_pyo3_wheel(python_interpreter, sbom_data)
            })?;
            ui::status!(
                "📦 Built wheel for {} {}.{}{} to {}",
                python_interpreter.interpreter_kind,
                python_interpreter.major,
                python_interpreter.minor,
                python_interpreter.abiflags,
                wheel.path.display()
            );
            wheels.push(wheel);
        }

        Ok(wheels)
    }

    /// Runs cargo build, extracts the cdylib from the output and returns the path to it
    #[instrument(skip_all)]
    pub(crate) fn compile_cdylib(
        &self,
        python_interpreter: Option<&PythonInterpreter>,
        extension_name: Option<&str>,
    ) -> Result<(BuildArtifact, HashMap<String, PathBuf>)> {
        let result = compile_with_pgo(
            self.context,
            python_interpreter,
            &self.context.project.compile_targets,
            self.pgo_phase.as_ref(),
        )
        .context("Failed to build a native library through cargo")?;
        let mut artifact = extract_cdylib_artifact(&result.artifacts)?;

        self.stage_artifact(&mut artifact)?;

        if let Some(extension_name) = extension_name {
            let _ = warn_missing_py_init(&artifact.path, extension_name);
        }
        Ok((artifact, result.out_dirs))
    }

    /// Compiles the cdylib, runs auditwheel, and bundles the audited artifact,
    /// selected policy, and OUT_DIR map for wheel writing.
    fn compile_and_audit(
        &self,
        python_interpreter: Option<&PythonInterpreter>,
        extension_name: Option<&str>,
    ) -> Result<(AuditedArtifact, Option<Policy>, HashMap<String, PathBuf>)> {
        let (artifact, out_dirs) = self.compile_cdylib(python_interpreter, extension_name)?;
        let audit_result = self.auditwheel(
            &artifact,
            &self.context.platform.platform_tag,
            python_interpreter,
        )?;
        Ok((
            AuditedArtifact {
                artifact,
                external_libs: audit_result.external_libs,
                arch_requirements: audit_result.arch_requirements,
            },
            audit_result.policy,
            out_dirs,
        ))
    }

    /// Compiles a cdylib and builds a wheel for it.
    fn build_cdylib_wheel<F, G>(
        &self,
        make_generator: F,
        sbom_data: &Option<SbomData>,
    ) -> Result<(PathBuf, HashMap<String, PathBuf>)>
    where
        F: FnOnce(Rc<tempfile::TempDir>) -> Result<G>,
        G: BindingGenerator,
    {
        let (audited_artifact, policy, out_dirs) = self.compile_and_audit(None, None)?;
        let platform_tags = self.resolve_platform_tags(policy.as_ref());
        let tag = self.get_universal_tag(&platform_tags)?;
        let mut audited = [audited_artifact];
        let wheel_path = self.write_wheel(
            &tag,
            &mut audited,
            None,
            make_generator,
            sbom_data,
            &out_dirs,
        )?;
        Ok((wheel_path, out_dirs))
    }

    /// Builds a wheel with cffi bindings
    #[instrument(skip_all)]
    fn build_cffi_wheel(&self, sbom_data: &Option<SbomData>) -> Result<BuiltWheel> {
        let interpreter = self.context.python.interpreter.first().ok_or_else(|| {
            anyhow!("A python interpreter is required for cffi builds but one was not provided")
        })?;
        let (wheel_path, _) = self.build_cdylib_wheel(
            |temp_dir| {
                CffiBindingGenerator::new(interpreter, temp_dir)
                    .context("Failed to initialize Cffi binding generator")
            },
            sbom_data,
        )?;

        if !self
            .context
            .project
            .metadata24
            .requires_dist
            .iter()
            .any(|requirement| requirement.name.as_ref() == "cffi")
        {
            ui::warning!(
                "⚠️  Warning: missing cffi package dependency, please add it to pyproject.toml. \
                e.g: `dependencies = [\"cffi\"]`. This will become an error."
            );
        }

        ui::status!("📦 Built wheel to {}", wheel_path.display());
        Ok(BuiltWheel {
            path: wheel_path,
            tag: BuiltArtifactTag::Universal,
        })
    }

    /// Builds a wheel with uniffi bindings
    #[instrument(skip_all)]
    fn build_uniffi_wheel(&self, sbom_data: &Option<SbomData>) -> Result<BuiltWheel> {
        let (wheel_path, _) =
            self.build_cdylib_wheel(|_temp_dir| Ok(UniFfiBindingGenerator::default()), sbom_data)?;

        ui::status!("📦 Built wheel to {}", wheel_path.display());
        Ok(BuiltWheel {
            path: wheel_path,
            tag: BuiltArtifactTag::Universal,
        })
    }

    /// Internal implementation for writing a binary wheel.
    fn write_bin_wheel(
        &self,
        python_interpreter: Option<&PythonInterpreter>,
        audited: &mut [AuditedArtifact],
        platform_tags: &[PlatformTag],
        sbom_data: &Option<SbomData>,
        out_dirs: &HashMap<String, PathBuf>,
    ) -> Result<(PathBuf, WheelTag)> {
        if !self.context.project.metadata24.scripts.is_empty() {
            bail!("Defining scripts and working with a binary doesn't mix well");
        }

        if self.context.project.target.is_wasi() {
            ui::warning!("⚠️  Warning: wasi support is experimental");
            if !self.context.project.metadata24.entry_points.is_empty() {
                bail!("You can't define entrypoints yourself for a binary project");
            }

            if self.context.project.project_layout.python.is_some() {
                bail!("Sorry, adding python code to a wasm binary is currently not supported")
            }
        }

        let tag = match (self.context.project.bridge(), python_interpreter) {
            (BridgeModel::Bin(None), _) => self.get_universal_tag(platform_tags)?,
            (BridgeModel::Bin(Some(..)), Some(python_interpreter)) => self
                .context
                .project
                .get_wheel_tag(python_interpreter, platform_tags)?,
            _ => unreachable!(),
        };

        let mut metadata24 = self.context.project.metadata24.clone();
        // When repair mode bundles external shared library dependencies, use
        // the shim approach: move the real binary to {dist}.scripts/ in
        // platlib (where it has a predictable relative path to the bundled
        // libs directory) and place a Python shim in .data/scripts/ that execs
        // the real binary.
        // WASI targets use their own launcher mechanism and cannot be shimmed.
        let has_external_libs = audited.iter().any(|a| !a.external_libs.is_empty());
        let use_shim = should_use_bin_shim(
            self.context.platform.auditwheel,
            self.context.project.target.is_wasi(),
            has_external_libs,
        );
        BinBindingGenerator::prepare_metadata(&mut metadata24, self.context, audited)
            .context("Failed to add the files to the wheel")?;

        let path = self.write_wheel_inner(
            &tag,
            &metadata24,
            audited,
            use_shim,
            python_interpreter,
            |_temp_dir| Ok(BinBindingGenerator::new(&metadata24, use_shim)),
            sbom_data,
            out_dirs,
        )?;
        Ok((path, tag))
    }

    /// Builds a wheel that contains a binary
    #[instrument(skip_all)]
    fn build_bin_wheel(
        &self,
        python_interpreter: Option<&PythonInterpreter>,
        sbom_data: &Option<SbomData>,
    ) -> Result<BuiltWheel> {
        let result = compile_with_pgo(
            self.context,
            python_interpreter,
            &self.context.project.compile_targets,
            self.pgo_phase.as_ref(),
        )
        .context("Failed to build a binary through cargo")?;
        let bin_artifacts = extract_bin_artifacts(result.artifacts)?;
        let mut policies = Vec::with_capacity(bin_artifacts.len());
        let mut audited_artifacts = Vec::new();
        for mut artifact in bin_artifacts {
            self.stage_artifact(&mut artifact)?;
            let audit_result = self.auditwheel(
                &artifact,
                &self.context.platform.platform_tag,
                python_interpreter,
            )?;
            policies.push(audit_result.policy);
            audited_artifacts.push(AuditedArtifact {
                artifact,
                external_libs: audit_result.external_libs,
                arch_requirements: audit_result.arch_requirements,
            });
        }
        let policy = policies.iter().flatten().min_by_key(|p| p.priority);
        let platform_tags = self.resolve_platform_tags(policy);

        let (wheel_path, tag) = self.write_bin_wheel(
            python_interpreter,
            &mut audited_artifacts,
            &platform_tags,
            sbom_data,
            &result.out_dirs,
        )?;
        ui::status!("📦 Built wheel to {}", wheel_path.display());
        // Interpreter-bound binary wheels (pyo3-bin) carry a real python tag; pure
        // standalone bins remain universal (`py3`).
        let artifact_tag = if python_interpreter.is_some() {
            BuiltArtifactTag::interpreter(tag.python().clone())
        } else {
            BuiltArtifactTag::Universal
        };
        Ok(BuiltWheel {
            path: wheel_path,
            tag: artifact_tag,
        })
    }

    /// Builds wheels for a binary project for all given python versions.
    #[instrument(skip_all)]
    pub(crate) fn build_bin_wheels(
        &self,
        interpreters: &[&PythonInterpreter],
        sbom_data: &Option<SbomData>,
    ) -> Result<Vec<BuiltWheel>> {
        let mut wheels = Vec::new();
        for &python_interpreter in interpreters {
            wheels.push(
                self.build_single_wheel(Some(python_interpreter), |orchestrator| {
                    orchestrator.build_bin_wheel(Some(python_interpreter), sbom_data)
                })?,
            );
        }
        Ok(wheels)
    }

    /// Generate stub files by building the project then extracting the stubs from the build output
    #[instrument(skip_all)]
    pub fn generate_stubs(&self) -> Result<HashMap<PathBuf, String>> {
        match self.context.project.bridge() {
            BridgeModel::PyO3(_) => {
                let python_interpreter = self.context.python.interpreter.first();
                let extension_name = &self.context.project.project_layout.extension_name;
                let (artifact, _) =
                    self.compile_cdylib(python_interpreter, Some(extension_name))?;
                let module_introspection = introspect_cdylib(&artifact.path, extension_name)
                    .context(
                        "Failed to introspect the built libraries to generate type stubs, \
                         have you enabled the \"experimental-inspect\" PyO3 Cargo feature?",
                    );
                finalize_staged_artifact(&artifact);
                Ok(module_stub_files(&module_introspection?))
            }
            _ => bail!("Stub generation is only possible in PyO3 projects"),
        }
    }
}

struct StableAbiWheelPlan<'a> {
    stable_abi: Option<(Vec<&'a PythonInterpreter>, u8, u8)>,
    version_specific: Vec<&'a PythonInterpreter>,
}

/// Escape characters that `globset` (used by `ignore::overrides::OverrideBuilder`)
/// interprets as glob syntax so a path segment is matched literally.
fn escape_globset_literal(segment: &str) -> String {
    let mut escaped = String::with_capacity(segment.len());
    for ch in segment.chars() {
        if matches!(ch, '*' | '?' | '[' | ']' | '{' | '}' | '\\') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

/// Build an anchored `globset` exclude pattern matching `{dist}-*.tar.gz`
/// inside `out_dir` when `out_dir` resolves inside `project_root`.
///
/// Uses `out_dir.normalize()` directly (matching `SDistWriter::new`, which
/// runs after `build_source_distribution` creates `out_dir`) so relative paths
/// and symlinks (such as `alias/..`) resolve identically to the written archive.
fn sdist_output_exclude_pattern(
    project_root: &std::path::Path,
    out_dir: &std::path::Path,
    dist_escaped: &str,
) -> Option<String> {
    let abs_out = out_dir.normalize().ok()?.into_path_buf();
    let rel_out = abs_out.strip_prefix(project_root).ok()?;
    let mut parts = Vec::new();
    for component in rel_out.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(seg) => {
                parts.push(escape_globset_literal(&seg.to_string_lossy()));
            }
            _ => return None,
        }
    }
    if parts.is_empty() {
        Some(format!("/{dist_escaped}-*.tar.gz"))
    } else {
        Some(format!("/{}/{dist_escaped}-*.tar.gz", parts.join("/")))
    }
}

fn should_use_bin_shim(auditwheel: AuditWheelMode, is_wasi: bool, has_external_libs: bool) -> bool {
    matches!(auditwheel, AuditWheelMode::Repair) && !is_wasi && has_external_libs
}

fn extract_cdylib_artifact(
    artifacts: &[HashMap<CrateType, BuildArtifact>],
) -> Result<BuildArtifact> {
    let first = artifacts
        .first()
        .with_context(|| missing_cdylib_message(None))?;
    first
        .get(&CrateType::CDyLib)
        .cloned()
        .ok_or_else(|| missing_cdylib_error(None))
}

fn extract_bin_artifacts(
    artifacts: Vec<HashMap<CrateType, BuildArtifact>>,
) -> Result<Vec<BuildArtifact>> {
    if artifacts.is_empty() {
        bail!("Cargo didn't build a binary")
    }
    artifacts
        .into_iter()
        .map(|artifact| {
            artifact
                .get(&CrateType::Bin)
                .cloned()
                .ok_or_else(|| anyhow!("Cargo didn't build a binary"))
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{
        BuildOrchestrator, extract_bin_artifacts, extract_cdylib_artifact, should_use_bin_shim,
    };
    use crate::artifact::CargoOutputState;
    use crate::auditwheel::AuditedArtifact;
    use crate::binding_generator::Pyo3BindingGenerator;
    use crate::bridge::{PyO3, PyO3Crate, StableAbi, StableAbiKind, StableAbiVersion};
    use crate::pyproject_toml::Format;
    use crate::python_interpreter::{InterpreterKind, TargetPythonAbi};
    use crate::target::PlatformTag;
    use crate::{
        ArtifactContext, AuditWheelMode, BridgeModel, BuildArtifact, BuildContext, CargoOptions,
        CompressionOptions, Metadata24, PlatformContext, ProjectContext, ProjectLayout,
        PythonContext, PythonInterpreter, Target,
    };
    use cargo_metadata::CrateType;
    use pep440_rs::Version;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    fn empty_cargo_metadata(root: &Path) -> Arc<cargo_metadata::Metadata> {
        let json = serde_json::json!({
            "packages": [],
            "workspace_members": [],
            "workspace_default_members": [],
            "resolve": null,
            "target_directory": root.join("target"),
            "version": 1,
            "workspace_root": root,
            "metadata": null,
        });
        Arc::new(serde_json::from_value(json).unwrap())
    }

    pub(crate) fn synthetic_pyo3_context(
        root: &Path,
        target: Target,
        stable_abi: Option<StableAbi>,
        interpreters: Vec<PythonInterpreter>,
    ) -> BuildContext {
        let bridge = BridgeModel::PyO3(PyO3 {
            crate_name: PyO3Crate::PyO3,
            version: semver::Version::new(0, 29, 3),
            stable_abi,
            metadata: None,
        });
        let layout = ProjectLayout {
            project_root: root.to_path_buf(),
            extension_name: "pyo3_abi3_and_abi3t".to_string(),
            placement: crate::ExtensionPlacement::Wrapped,
            python: None,
            data: None,
        };
        BuildContext {
            project: ProjectContext {
                bridge,
                target,
                project_layout: layout,
                pyproject_toml_path: root.join("pyproject.toml"),
                pyproject_toml: None,
                metadata24: Metadata24::new(
                    "pyo3-abi3-and-abi3t".to_string(),
                    Version::new([0, 1, 0]),
                ),
                crate_name: "pyo3-abi3-and-abi3t".to_string(),
                module_name: "pyo3_abi3_and_abi3t".to_string(),
                manifest_path: root.join("Cargo.toml"),
                target_dir: root.join("target"),
                cargo_metadata: empty_cargo_metadata(root),
                universal2: false,
                editable: false,
                cargo_options: CargoOptions::default(),
                conditional_features: Vec::new(),
                compile_targets: Vec::new(),
            },
            platform: PlatformContext {
                auditwheel: AuditWheelMode::Skip,
                #[cfg(feature = "zig")]
                zig: false,
                platform_tag: vec![PlatformTag::Linux],
                pypi_validation: false,
            },
            python: PythonContext {
                interpreter: interpreters,
                host_python: None,
            },
            artifact: ArtifactContext {
                out: root.join("dist"),
                strip: false,
                compression: CompressionOptions::default(),
                sbom: Default::default(),
                include_import_lib: false,
                include_debuginfo: false,
                pgo_command: None,
                generate_stubs: false,
                pre_existing_metadata_dir: None,
            },
        }
    }

    fn linux_cpython(
        target: &Target,
        minor: usize,
        abiflags: &str,
        soabi_platform: Option<&str>,
    ) -> PythonInterpreter {
        let mut interp = PythonInterpreter::from_config(
            TargetPythonAbi::lookup_one(target, InterpreterKind::CPython, (3, minor), abiflags)
                .unwrap(),
        );
        interp.soabi_platform = soabi_platform.map(str::to_string);
        interp
    }

    #[test]
    fn test_should_use_bin_shim_only_for_repair_with_external_libs() {
        assert!(should_use_bin_shim(AuditWheelMode::Repair, false, true));

        assert!(!should_use_bin_shim(AuditWheelMode::Warn, false, true));
        assert!(!should_use_bin_shim(AuditWheelMode::Check, false, true));
        assert!(!should_use_bin_shim(AuditWheelMode::Skip, false, true));
        assert!(!should_use_bin_shim(AuditWheelMode::Repair, true, true));
        assert!(!should_use_bin_shim(AuditWheelMode::Repair, false, false));
    }

    #[test]
    fn combined_abi3_and_abi3t_wheel_tags_and_extension_filenames() {
        let tmp = tempfile::tempdir().unwrap();
        fs_err::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname = \"pyo3-abi3-and-abi3t\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let dummy_cdylib = tmp.path().join("libpyo3_abi3_and_abi3t.so");
        fs_err::write(&dummy_cdylib, b"").unwrap();
        let mut target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        target.set_cross_compiling(false);

        let abi3t_variants = [
            StableAbi::from_abi3t_version(3, 15),
            StableAbi {
                kind: StableAbiKind::Abi3t,
                version: StableAbiVersion::CurrentPython,
            },
        ];

        for abi3t in abi3t_variants {
            let cases = [
                (
                    StableAbi::from_abi3_version(3, 8),
                    vec![linux_cpython(&target, 12, "", Some("x86_64-linux-gnu"))],
                    vec!["cp38-abi3-linux_x86_64"],
                    vec!["pyo3_abi3_and_abi3t/pyo3_abi3_and_abi3t.abi3.so"],
                ),
                (
                    StableAbi::from_abi3_version(3, 8),
                    vec![linux_cpython(&target, 14, "t", Some("x86_64-linux-gnu"))],
                    vec!["cp314-cp314t-linux_x86_64"],
                    vec![
                        "pyo3_abi3_and_abi3t/pyo3_abi3_and_abi3t.cpython-314t-x86_64-linux-gnu.so",
                    ],
                ),
                (
                    abi3t,
                    vec![linux_cpython(&target, 15, "", Some("x86_64-linux-gnu"))],
                    vec!["cp315-abi3.abi3t-linux_x86_64"],
                    vec!["pyo3_abi3_and_abi3t/pyo3_abi3_and_abi3t.abi3t-x86_64-linux-gnu.so"],
                ),
                (
                    abi3t,
                    vec![linux_cpython(
                        &target,
                        15,
                        "t",
                        Some("x86_64-custom-linux-gnu"),
                    )],
                    vec!["cp315-abi3.abi3t-linux_x86_64"],
                    vec![
                        "pyo3_abi3_and_abi3t/pyo3_abi3_and_abi3t.abi3t-x86_64-custom-linux-gnu.so",
                    ],
                ),
                (
                    abi3t,
                    vec![linux_cpython(&target, 15, "t", None)],
                    vec!["cp315-abi3.abi3t-linux_x86_64"],
                    vec!["pyo3_abi3_and_abi3t/pyo3_abi3_and_abi3t.abi3t-x86_64-linux-gnu.so"],
                ),
                (
                    abi3t,
                    vec![
                        linux_cpython(&target, 14, "", Some("x86_64-linux-gnu")),
                        linux_cpython(&target, 15, "t", Some("x86_64-linux-gnu")),
                    ],
                    vec!["cp315-abi3.abi3t-linux_x86_64", "cp314-cp314-linux_x86_64"],
                    vec![
                        "pyo3_abi3_and_abi3t/pyo3_abi3_and_abi3t.abi3t-x86_64-linux-gnu.so",
                        "pyo3_abi3_and_abi3t/pyo3_abi3_and_abi3t.cpython-314-x86_64-linux-gnu.so",
                    ],
                ),
            ];

            for (selected_abi, interps, expected_tags, expected_so) in cases {
                let ctx =
                    synthetic_pyo3_context(tmp.path(), target.clone(), Some(selected_abi), interps);
                let orchestrator = BuildOrchestrator::new(&ctx);
                let tags: Vec<String> = orchestrator
                    .tags_from_bridge()
                    .unwrap()
                    .into_iter()
                    .map(|t| t.to_string())
                    .collect();
                assert_eq!(tags, expected_tags);

                let plan = orchestrator.plan_stable_abi_wheels(selected_abi);
                let make_audited = || {
                    [AuditedArtifact {
                        artifact: BuildArtifact {
                            path: dummy_cdylib.clone(),
                            import_lib_path: None,
                            debuginfo_path: None,
                            linked_paths: Vec::new(),
                            thin_artifacts: Vec::new(),
                            staging: CargoOutputState::NotStaged,
                        },
                        external_libs: Vec::new(),
                        arch_requirements: HashMap::new(),
                    }]
                };
                let platform_tags = [PlatformTag::Linux];
                let mut wheel_paths = Vec::new();
                if let Some((stable_interps, major, minor)) = plan.stable_abi {
                    let mut audited = make_audited();
                    let (wheel_path, _) = orchestrator
                        .write_pyo3_wheel_stable_abi(
                            selected_abi,
                            stable_interps.first().copied(),
                            major,
                            minor,
                            &mut audited,
                            &platform_tags,
                            &None,
                            &HashMap::new(),
                        )
                        .unwrap();
                    wheel_paths.push(wheel_path);
                }
                for interp in plan.version_specific {
                    let mut audited = make_audited();
                    let (wheel_path, _) = orchestrator
                        .write_pyo3_wheel(
                            interp,
                            &mut audited,
                            &platform_tags,
                            &None,
                            &HashMap::new(),
                        )
                        .unwrap();
                    wheel_paths.push(wheel_path);
                }
                let extensions: Vec<String> = wheel_paths
                    .iter()
                    .flat_map(|wheel_path| {
                        let archive =
                            zip::ZipArchive::new(fs_err::File::open(wheel_path).unwrap()).unwrap();
                        archive
                            .file_names()
                            .collect::<zip::result::ZipResult<Vec<_>>>()
                            .unwrap()
                            .into_iter()
                            .filter(|name| name.ends_with(".so"))
                            .map(|name| name.into_owned())
                            .collect::<Vec<_>>()
                    })
                    .collect();
                assert_eq!(extensions, expected_so);
            }
        }
    }

    #[test]
    fn current_python_abi3_and_abi3t_tags_use_resolved_interpreter_version() {
        let tmp = tempfile::tempdir().unwrap();
        let mut target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        target.set_cross_compiling(false);

        let abi3_current = StableAbi {
            kind: StableAbiKind::Abi3,
            version: StableAbiVersion::CurrentPython,
        };
        let ctx = synthetic_pyo3_context(
            tmp.path(),
            target.clone(),
            Some(abi3_current),
            vec![linux_cpython(&target, 12, "", Some("x86_64-linux-gnu"))],
        );
        let tags: Vec<String> = BuildOrchestrator::new(&ctx)
            .tags_from_bridge()
            .unwrap()
            .into_iter()
            .map(|t| t.to_string())
            .collect();
        assert_eq!(tags, ["cp312-abi3-linux_x86_64"]);

        let abi3t_current = StableAbi {
            kind: StableAbiKind::Abi3t,
            version: StableAbiVersion::CurrentPython,
        };
        let ctx = synthetic_pyo3_context(
            tmp.path(),
            target.clone(),
            Some(abi3t_current),
            vec![linux_cpython(&target, 15, "t", Some("x86_64-linux-gnu"))],
        );
        let tags: Vec<String> = BuildOrchestrator::new(&ctx)
            .tags_from_bridge()
            .unwrap()
            .into_iter()
            .map(|t| t.to_string())
            .collect();
        assert_eq!(tags, ["cp315-abi3.abi3t-linux_x86_64"]);
    }

    #[test]
    fn validate_wheels_for_pypi_rejects_linux_platform_tag() {
        let tmp = tempfile::tempdir().unwrap();
        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let mut ctx = synthetic_pyo3_context(tmp.path(), target, None, Vec::new());
        ctx.platform.pypi_validation = true;

        let bad_wheel = crate::BuiltWheel {
            path: tmp
                .path()
                .join("hello_world-0.1.0-py3-none-linux_x86_64.whl"),
            tag: crate::BuiltArtifactTag::Universal,
        };
        let err = BuildOrchestrator::new(&ctx)
            .validate_wheels_for_pypi(&[bad_wheel])
            .unwrap_err();
        assert!(
            err.to_string().contains("PyPI validation failed"),
            "unexpected error: {err}"
        );

        let good_wheel = crate::BuiltWheel {
            path: tmp
                .path()
                .join("hello_world-0.1.0-py3-none-manylinux_2_17_x86_64.whl"),
            tag: crate::BuiltArtifactTag::Universal,
        };
        BuildOrchestrator::new(&ctx)
            .validate_wheels_for_pypi(&[good_wheel])
            .unwrap();
    }

    #[test]
    fn mixed_project_wheel_include_exclude_and_out_dir_files() {
        use crate::{CargoToml, PyProjectToml, WheelTag};
        use std::collections::BTreeSet;
        use std::io::Read as _;

        let tmp = tempfile::tempdir().unwrap();
        let dummy_cdylib = tmp.path().join("libext.so");
        fs_err::write(&dummy_cdylib, b"").unwrap();
        let out_dir = tmp.path().join("out_dir");
        fs_err::create_dir_all(&out_dir).unwrap();
        fs_err::write(out_dir.join("generated_info.txt"), b"hello from build.rs").unwrap();

        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let interp = linux_cpython(&target, 12, "", Some("x86_64-linux-gnu"));
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));

        let cases: &[(&str, &[&str], &str)] = &[
            (
                "test-crates/pyo3-mixed-include-exclude",
                &[
                    "README.md",
                    "pyo3_mixed_include_exclude-2.1.3.dist-info/METADATA",
                    "pyo3_mixed_include_exclude-2.1.3.dist-info/RECORD",
                    "pyo3_mixed_include_exclude-2.1.3.dist-info/WHEEL",
                    "pyo3_mixed_include_exclude-2.1.3.dist-info/entry_points.txt",
                    "pyo3_mixed_include_exclude/__init__.py",
                    "pyo3_mixed_include_exclude/generated_info.txt",
                    "pyo3_mixed_include_exclude/include_this_file",
                    "pyo3_mixed_include_exclude/python_module/__init__.py",
                    "pyo3_mixed_include_exclude/python_module/double.py",
                ],
                "pyo3_mixed_include_exclude/pyo3_mixed_include_exclude.cpython-312-x86_64-linux-gnu.so",
            ),
            (
                "test-crates/pyo3-mixed-py-subdir",
                &[
                    "assets/extra_data.txt",
                    "pyo3_mixed_py_subdir-2.1.3.dist-info/METADATA",
                    "pyo3_mixed_py_subdir-2.1.3.dist-info/RECORD",
                    "pyo3_mixed_py_subdir-2.1.3.dist-info/WHEEL",
                    "pyo3_mixed_py_subdir-2.1.3.dist-info/entry_points.txt",
                    "pyo3_mixed_py_subdir/__init__.py",
                    "pyo3_mixed_py_subdir/python_module/__init__.py",
                    "pyo3_mixed_py_subdir/python_module/double.py",
                ],
                "pyo3_mixed_py_subdir/_pyo3_mixed.cpython-312-x86_64-linux-gnu.so",
            ),
            (
                "test-crates/pyo3-mixed-top-level",
                &[
                    "_pyo3_mixed_top_level.pyi",
                    "pyo3_mixed_top_level-2.1.3.dist-info/METADATA",
                    "pyo3_mixed_top_level-2.1.3.dist-info/RECORD",
                    "pyo3_mixed_top_level-2.1.3.dist-info/WHEEL",
                    "pyo3_mixed_top_level/__init__.py",
                ],
                "_pyo3_mixed_top_level.cpython-312-x86_64-linux-gnu.so",
            ),
        ];

        for (rel_pkg, expected_non_ext, expected_ext) in cases {
            let pkg_root = repo_root.join(rel_pkg);
            let pyproject_path = pkg_root.join("pyproject.toml");
            let pyproject = PyProjectToml::new(&pyproject_path).unwrap();
            let cargo_toml_path = pyproject
                .manifest_path()
                .map(|p| pkg_root.join(p))
                .unwrap_or_else(|| pkg_root.join("Cargo.toml"));
            let cargo_toml = CargoToml::from_path(&cargo_toml_path).unwrap();
            let crate_name = cargo_toml.package.name.clone();
            let module_name = pyproject
                .module_name()
                .or(cargo_toml.lib.as_ref().and_then(|l| l.name.as_deref()))
                .unwrap_or(&crate_name)
                .to_string();
            let layout =
                ProjectLayout::resolve_from_pyproject(&pkg_root, &module_name, Some(&pyproject))
                    .unwrap();

            let raw_cargo_toml: toml::Value =
                toml::from_str(&fs_err::read_to_string(&cargo_toml_path).unwrap()).unwrap();
            let version: Version = raw_cargo_toml["package"]["version"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            let mut metadata24 = Metadata24::new(crate_name.clone(), version);
            metadata24
                .merge_pyproject_toml(&pkg_root, &pyproject)
                .unwrap();

            let mut ctx =
                synthetic_pyo3_context(&pkg_root, target.clone(), None, vec![interp.clone()]);
            ctx.project.project_layout = layout;
            ctx.project.pyproject_toml_path = pyproject_path;
            ctx.project.pyproject_toml = Some(pyproject);
            ctx.project.metadata24 = metadata24;
            ctx.project.crate_name = crate_name.clone();
            ctx.project.module_name = module_name;
            ctx.project.manifest_path = cargo_toml_path;
            ctx.project.target_dir = tmp.path().join("target");
            ctx.artifact.out = tmp.path().join("wheels").join(&crate_name);

            let mut audited = [AuditedArtifact {
                artifact: BuildArtifact {
                    path: dummy_cdylib.clone(),
                    import_lib_path: None,
                    debuginfo_path: None,
                    linked_paths: Vec::new(),
                    thin_artifacts: Vec::new(),
                    staging: CargoOutputState::NotStaged,
                },
                external_libs: Vec::new(),
                arch_requirements: HashMap::new(),
            }];
            let out_dirs = HashMap::from([(crate_name, out_dir.clone())]);
            let tag = WheelTag::new(
                ["cp312".to_string()],
                ["cp312".to_string()],
                ["linux_x86_64".to_string()],
            );
            let wheel_path = BuildOrchestrator::new(&ctx)
                .write_wheel(
                    &tag,
                    &mut audited,
                    Some(&interp),
                    |td| Ok(Pyo3BindingGenerator::new_version_specific(&interp, td)),
                    &None,
                    &out_dirs,
                )
                .unwrap();

            let mut wheel = zip::ZipArchive::new(fs_err::File::open(&wheel_path).unwrap()).unwrap();
            let file_names = wheel
                .file_names()
                .map(|n| n.unwrap().into_owned())
                .collect::<Vec<_>>();
            let record_name = file_names
                .iter()
                .find(|name| name.ends_with(".dist-info/RECORD"))
                .unwrap()
                .clone();
            let mut record_contents = String::new();
            wheel
                .by_name(&record_name)
                .unwrap()
                .read_to_string(&mut record_contents)
                .unwrap();
            assert!(
                !record_contents.contains('\\'),
                "{record_name} contains backslashes:\n{record_contents}"
            );

            assert!(
                file_names.iter().any(|name| name == expected_ext),
                "expected extension {expected_ext} in wheel for {rel_pkg}, got: {file_names:?}"
            );
            let actual: BTreeSet<String> = file_names
                .into_iter()
                .filter(|name| !name.ends_with(".so") && !name.ends_with(".pyc"))
                .collect();
            let expected: BTreeSet<String> =
                expected_non_ext.iter().copied().map(String::from).collect();
            assert_eq!(actual, expected, "mismatch for {rel_pkg}");
        }
    }

    #[test]
    fn build_stable_abi_wheels_bails_on_empty_interpreters() {
        let tmp = tempfile::tempdir().unwrap();
        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();

        let abi3_fixed = StableAbi::from_abi3_version(3, 9);
        let ctx = synthetic_pyo3_context(tmp.path(), target.clone(), Some(abi3_fixed), Vec::new());
        let err = BuildOrchestrator::new(&ctx)
            .build_stable_abi_wheels(&abi3_fixed, &None)
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("No Python interpreters found for abi3 build (minimum version >= 3.9)"),
            "unexpected error: {err:#}"
        );

        let abi3_current = StableAbi {
            kind: StableAbiKind::Abi3,
            version: StableAbiVersion::CurrentPython,
        };
        let ctx = synthetic_pyo3_context(tmp.path(), target, Some(abi3_current), Vec::new());
        let err = BuildOrchestrator::new(&ctx)
            .build_stable_abi_wheels(&abi3_current, &None)
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("No Python interpreters found for abi3 build."),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn excludes_sdist_filters_own_tarball_only() {
        use normpath::PathExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().normalize().unwrap().into_path_buf();
        let root = parent.join("demo");
        let dist_dir = root.join("dist");
        fs_err::create_dir_all(&dist_dir).unwrap();
        fs_err::write(root.join("Cargo.toml"), "").unwrap();

        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let mut ctx = synthetic_pyo3_context(&root, target, None, Vec::new());

        let own_tarball = dist_dir.join("pyo3_abi3_and_abi3t-0.1.0.tar.gz");
        let other_tarball = dist_dir.join("other_pkg-0.1.0.tar.gz");

        ctx.artifact.out = dist_dir.clone();
        let sdist_excludes = BuildOrchestrator::new(&ctx)
            .excludes(Format::Sdist)
            .unwrap();
        assert!(sdist_excludes.matched(&own_tarball, false).is_whitelist());
        assert!(!sdist_excludes.matched(&other_tarball, false).is_whitelist());

        // Output directory equal to project root anchors at root, not subdirs
        ctx.artifact.out = root.clone();
        let root_excludes = BuildOrchestrator::new(&ctx)
            .excludes(Format::Sdist)
            .unwrap();
        assert!(
            root_excludes
                .matched(root.join("pyo3_abi3_and_abi3t-0.1.0.tar.gz"), false)
                .is_whitelist()
        );
        assert!(!root_excludes.matched(&own_tarball, false).is_whitelist());

        // Globset metacharacters including brackets, braces, and unclosed braces are literal
        for dir_name in ["dist[1]", "dist{a,b}", "dist{"] {
            let meta_dir = root.join(dir_name);
            fs_err::create_dir_all(&meta_dir).unwrap();
            ctx.artifact.out = meta_dir.clone();
            let meta_excludes = BuildOrchestrator::new(&ctx)
                .excludes(Format::Sdist)
                .unwrap();
            assert!(
                meta_excludes
                    .matched(meta_dir.join("pyo3_abi3_and_abi3t-0.1.0.tar.gz"), false)
                    .is_whitelist(),
                "expected literal match for `{dir_name}`"
            );
            assert!(
                !meta_excludes
                    .matched(
                        root.join("dista").join("pyo3_abi3_and_abi3t-0.1.0.tar.gz"),
                        false
                    )
                    .is_whitelist(),
                "brace pattern must not expand for `{dir_name}`"
            );
        }

        // Symlinked out_dir with `..` resolves the symlink before `..` (e.g. `alias/..`)
        #[cfg(unix)]
        {
            let target_sub = root.join("distlink").join("sub");
            fs_err::create_dir_all(&target_sub).unwrap();
            let alias = parent.join("alias");
            std::os::unix::fs::symlink(&target_sub, &alias).unwrap();
            ctx.artifact.out = alias.join("..");
            let symlink_excludes = BuildOrchestrator::new(&ctx)
                .excludes(Format::Sdist)
                .unwrap();
            assert!(
                symlink_excludes
                    .matched(
                        root.join("distlink")
                            .join("pyo3_abi3_and_abi3t-0.1.0.tar.gz"),
                        false
                    )
                    .is_whitelist()
            );
        }

        // Out-of-tree output directory (even with glob metacharacters) does not error
        let outside_tmp = tempfile::tempdir().unwrap();
        let outside_dir = outside_tmp.path().join("job[1]").join("dist{");
        fs_err::create_dir_all(&outside_dir).unwrap();
        ctx.artifact.out = outside_dir;
        let outside_excludes = BuildOrchestrator::new(&ctx)
            .excludes(Format::Sdist)
            .unwrap();
        assert!(!outside_excludes.matched(&own_tarball, false).is_whitelist());

        ctx.artifact.out = dist_dir;
        let wheel_excludes = BuildOrchestrator::new(&ctx)
            .excludes(Format::Wheel)
            .unwrap();
        assert!(!wheel_excludes.matched(&own_tarball, false).is_whitelist());
    }

    #[test]
    fn extract_cdylib_and_bin_artifacts_error_on_empty_or_wrong_crate_type() {
        let dummy = BuildArtifact {
            path: PathBuf::from("/tmp/dummy"),
            import_lib_path: None,
            debuginfo_path: None,
            linked_paths: Vec::new(),
            thin_artifacts: Vec::new(),
            staging: CargoOutputState::NotStaged,
        };

        let err = extract_cdylib_artifact(&[]).unwrap_err();
        assert!(
            err.to_string()
                .contains("Cargo didn't build a cdylib. Did you miss crate-type = [\"cdylib\"]"),
            "unexpected error: {err:#}"
        );
        let only_bin = [HashMap::from([(CrateType::Bin, dummy.clone())])];
        let err = extract_cdylib_artifact(&only_bin).unwrap_err();
        assert!(
            err.to_string()
                .contains("Cargo didn't build a cdylib. Did you miss crate-type = [\"cdylib\"]"),
            "unexpected error: {err:#}"
        );

        let err = extract_bin_artifacts(Vec::new()).unwrap_err();
        assert!(
            err.to_string().contains("Cargo didn't build a binary"),
            "unexpected error: {err:#}"
        );
        let only_cdylib = vec![HashMap::from([(CrateType::CDyLib, dummy)])];
        let err = extract_bin_artifacts(only_cdylib).unwrap_err();
        assert!(
            err.to_string().contains("Cargo didn't build a binary"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn top_level_extension_packages_pregenerated_multifile_stubs_in_wheel() {
        use crate::{PyProjectToml, WheelTag};
        use std::collections::BTreeSet;

        let tmp = tempfile::tempdir().unwrap();
        let pkg_root = tmp.path().join("proj");
        fs_err::create_dir_all(pkg_root.join("src/my_pkg")).unwrap();
        fs_err::write(pkg_root.join("src/my_pkg/__init__.py"), "").unwrap();
        fs_err::create_dir_all(pkg_root.join("src/_native")).unwrap();
        fs_err::write(
            pkg_root.join("src/_native/__init__.pyi"),
            "def f() -> int: ...\n",
        )
        .unwrap();
        fs_err::write(
            pkg_root.join("src/_native/sub.pyi"),
            "def g() -> int: ...\n",
        )
        .unwrap();
        let pyproject_path = pkg_root.join("pyproject.toml");
        fs_err::write(
            &pyproject_path,
            r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[project]
name = "my-pkg"
version = "0.1.0"
[tool.maturin]
python-source = "src"
python-packages = ["my_pkg"]
module-name = "_native"
"#,
        )
        .unwrap();
        let pyproject = PyProjectToml::new(&pyproject_path).unwrap();
        let layout =
            ProjectLayout::resolve_from_pyproject(&pkg_root, "_native", Some(&pyproject)).unwrap();
        assert_eq!(layout.module_dir(), Path::new(""));

        let dummy_cdylib = tmp.path().join("lib_native.so");
        fs_err::write(&dummy_cdylib, b"\x7fELFdummy").unwrap();
        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let interp = linux_cpython(&target, 12, "", Some("x86_64-linux-gnu"));

        let mut ctx = synthetic_pyo3_context(&pkg_root, target.clone(), None, vec![interp.clone()]);
        ctx.project.project_layout = layout;
        ctx.project.pyproject_toml_path = pyproject_path;
        ctx.project.pyproject_toml = Some(pyproject);
        ctx.project.metadata24 = Metadata24::new("my-pkg".to_string(), Version::new([0, 1, 0]));
        ctx.project.crate_name = "my-pkg".to_string();
        ctx.project.module_name = "_native".to_string();
        ctx.project.target_dir = tmp.path().join("target");
        ctx.artifact.out = tmp.path().join("wheels");

        let mut audited = [AuditedArtifact {
            artifact: BuildArtifact {
                path: dummy_cdylib,
                import_lib_path: None,
                debuginfo_path: None,
                linked_paths: Vec::new(),
                thin_artifacts: Vec::new(),
                staging: CargoOutputState::NotStaged,
            },
            external_libs: Vec::new(),
            arch_requirements: HashMap::new(),
        }];
        let tag = WheelTag::new(
            ["cp312".to_string()],
            ["cp312".to_string()],
            ["linux_x86_64".to_string()],
        );
        let wheel_path = BuildOrchestrator::new(&ctx)
            .write_wheel(
                &tag,
                &mut audited,
                Some(&interp),
                |td| Ok(Pyo3BindingGenerator::new_version_specific(&interp, td)),
                &None,
                &HashMap::new(),
            )
            .unwrap();

        let wheel = zip::ZipArchive::new(fs_err::File::open(&wheel_path).unwrap()).unwrap();
        let names: BTreeSet<String> = wheel
            .file_names()
            .map(|n| n.unwrap().into_owned())
            .collect();
        assert!(names.contains("_native.cpython-312-x86_64-linux-gnu.so"));
        assert!(names.contains("_native/__init__.pyi"));
        assert!(names.contains("_native/sub.pyi"));
        assert!(names.contains("my_pkg/__init__.py"));
    }

    struct CffiStylePackageGenerator<'a> {
        interpreter: &'a PythonInterpreter,
    }

    impl crate::binding_generator::BindingGenerator for CffiStylePackageGenerator<'_> {
        fn generate_bindings(
            &mut self,
            context: &BuildContext,
            _artifact: &BuildArtifact,
            _module: &Path,
        ) -> anyhow::Result<crate::binding_generator::GeneratorOutput> {
            use crate::archive_source::{ArchiveSource, GeneratedSourceData};
            use crate::binding_generator::{ArtifactTarget, GeneratorOutput};

            let layout = &context.project.project_layout;
            let so_name = self.interpreter.get_library_name(&layout.extension_name);
            let base = layout.artifact_dir(true);
            let mut additional_files = HashMap::new();
            for (name, data) in [
                ("__init__.py", "from .ffi import *\n"),
                ("ffi.py", "X = 1\n"),
            ] {
                additional_files.insert(
                    base.join(name),
                    ArchiveSource::Generated(GeneratedSourceData {
                        data: data.as_bytes().to_vec(),
                        path: None,
                        executable: false,
                    }),
                );
            }
            Ok(GeneratorOutput::for_test(
                ArtifactTarget::ExtensionModule(base.join(so_name)),
                additional_files,
            ))
        }
    }

    fn sample_stub_files() -> HashMap<PathBuf, String> {
        HashMap::from([
            (
                PathBuf::from("__init__.pyi"),
                "def f() -> int: ...\n".into(),
            ),
            (PathBuf::from("sub.pyi"), "def g() -> int: ...\n".into()),
        ])
    }

    struct EditableLayoutHarness {
        tmp: tempfile::TempDir,
        dummy_cdylib: PathBuf,
        out_dir: PathBuf,
        target: Target,
        interp: PythonInterpreter,
        tag: crate::WheelTag,
    }

    impl EditableLayoutHarness {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let dummy_cdylib = tmp.path().join("lib_native.so");
            fs_err::write(&dummy_cdylib, b"\x7fELFdummy").unwrap();

            let out_dir = tmp.path().join("cargo_out_dir");
            fs_err::create_dir_all(&out_dir).unwrap();
            fs_err::write(out_dir.join("pkg_gen.py"), "PKG_GEN = 1\n").unwrap();
            fs_err::write(out_dir.join("native_gen.py"), "NATIVE_GEN = 1\n").unwrap();
            fs_err::write(out_dir.join("notice.txt"), "NOTICE\n").unwrap();

            let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
            let interp = linux_cpython(&target, 12, "", Some("x86_64-linux-gnu"));
            let tag = crate::WheelTag::new(
                ["cp312".to_string()],
                ["cp312".to_string()],
                ["linux_x86_64".to_string()],
            );
            Self {
                tmp,
                dummy_cdylib,
                out_dir,
                target,
                interp,
                tag,
            }
        }

        fn project_dir(&self, name: &str) -> PathBuf {
            let dir = self.tmp.path().join(name);
            fs_err::create_dir_all(&dir).unwrap();
            dir
        }

        fn run_editable_with<F, G>(
            &self,
            pkg_root: &Path,
            module_name: &str,
            pyproject_toml: &str,
            expected_placement: crate::ExtensionPlacement,
            generate_stubs: bool,
            make_generator: F,
        ) -> (ProjectLayout, std::collections::BTreeSet<String>)
        where
            F: FnOnce(std::rc::Rc<tempfile::TempDir>) -> anyhow::Result<G>,
            G: crate::binding_generator::BindingGenerator,
        {
            let pyproject_path = pkg_root.join("pyproject.toml");
            fs_err::write(&pyproject_path, pyproject_toml).unwrap();
            let pyproject = crate::PyProjectToml::new(&pyproject_path).unwrap();

            let before =
                ProjectLayout::resolve_from_pyproject(pkg_root, module_name, Some(&pyproject))
                    .unwrap();
            assert_eq!(before.placement, expected_placement);

            let mut ctx = synthetic_pyo3_context(
                pkg_root,
                self.target.clone(),
                None,
                vec![self.interp.clone()],
            );
            ctx.project.project_layout = before.clone();
            ctx.project.pyproject_toml_path = pyproject_path;
            ctx.project.pyproject_toml = Some(pyproject.clone());
            ctx.project.metadata24 =
                Metadata24::new("demo-pkg".to_string(), Version::new([0, 1, 0]));
            ctx.project.crate_name = "demo-pkg".to_string();
            ctx.project.module_name = module_name.to_string();
            ctx.project.editable = true;
            ctx.project.target_dir = self.tmp.path().join("target");
            ctx.artifact.out = self
                .tmp
                .path()
                .join("wheels")
                .join(pkg_root.file_name().unwrap().to_string_lossy().into_owned());
            ctx.artifact.generate_stubs = generate_stubs;

            let mut audited = [AuditedArtifact {
                artifact: BuildArtifact {
                    path: self.dummy_cdylib.clone(),
                    import_lib_path: None,
                    debuginfo_path: None,
                    linked_paths: Vec::new(),
                    thin_artifacts: Vec::new(),
                    staging: CargoOutputState::NotStaged,
                },
                external_libs: Vec::new(),
                arch_requirements: HashMap::new(),
            }];
            let out_dirs = HashMap::from([("demo-pkg".to_string(), self.out_dir.clone())]);
            let wheel_path = BuildOrchestrator::new(&ctx)
                .write_wheel(
                    &self.tag,
                    &mut audited,
                    Some(&self.interp),
                    make_generator,
                    &None,
                    &out_dirs,
                )
                .unwrap();

            let after =
                ProjectLayout::resolve_from_pyproject(pkg_root, module_name, Some(&pyproject))
                    .unwrap();
            assert_eq!(
                after,
                before,
                "editable build mutated resolved layout for {}",
                pkg_root.display()
            );

            let wheel = zip::ZipArchive::new(fs_err::File::open(&wheel_path).unwrap()).unwrap();
            let wheel_names = wheel
                .file_names()
                .map(|n| n.unwrap().into_owned())
                .collect();
            (before, wheel_names)
        }

        fn run_editable_pyo3(
            &self,
            pkg_root: &Path,
            module_name: &str,
            pyproject_toml: &str,
            expected_placement: crate::ExtensionPlacement,
        ) -> (ProjectLayout, std::collections::BTreeSet<String>) {
            self.run_editable_with(
                pkg_root,
                module_name,
                pyproject_toml,
                expected_placement,
                true,
                |td| {
                    Ok(Pyo3BindingGenerator::new_version_specific(&self.interp, td)
                        .with_stub_files(sample_stub_files()))
                },
            )
        }

        fn run_editable_cffi_style(
            &self,
            pkg_root: &Path,
            module_name: &str,
            pyproject_toml: &str,
            expected_placement: crate::ExtensionPlacement,
        ) -> (ProjectLayout, std::collections::BTreeSet<String>) {
            self.run_editable_with(
                pkg_root,
                module_name,
                pyproject_toml,
                expected_placement,
                false,
                |_| {
                    Ok(CffiStylePackageGenerator {
                        interpreter: &self.interp,
                    })
                },
            )
        }
    }

    fn write_disk_stubs(layout: &ProjectLayout, output_root: &Path) {
        for (rel, content) in
            crate::binding_generator::layout_stub_files(layout, sample_stub_files())
        {
            let dest = output_root.join(rel);
            fs_err::create_dir_all(dest.parent().unwrap()).unwrap();
            fs_err::write(dest, content).unwrap();
        }
    }

    #[test]
    fn editable_build_preserves_wrapped_pure_rust_layout() {
        let h = EditableLayoutHarness::new();
        let pkg_root = h.project_dir("wrapped_pure");
        let pyproject = r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[project]
name = "demo-pkg"
version = "0.1.0"
[tool.maturin]
module-name = "_native"
include = [
    { path = "native_gen.py", from = "out-dir", to = "_native" },
    { path = "notice.txt", from = "out-dir", to = "" },
]
"#;
        let (before, wheel) = h.run_editable_pyo3(
            &pkg_root,
            "_native",
            pyproject,
            crate::ExtensionPlacement::Wrapped,
        );
        assert!(wheel.contains("_native/__init__.py"));
        assert!(wheel.contains("_native/_native.cpython-312-x86_64-linux-gnu.so"));
        assert!(wheel.contains("_native/__init__.pyi"));
        assert!(wheel.contains("_native/sub.pyi"));
        assert!(wheel.contains("_native/py.typed"));
        assert!(wheel.contains("_native/native_gen.py"));
        assert!(wheel.contains("notice.txt"));

        // Standalone `maturin generate-stubs` writing to project_root also preserves Wrapped.
        write_disk_stubs(&before, &pkg_root);
        let parsed = crate::PyProjectToml::new(pkg_root.join("pyproject.toml")).unwrap();
        assert_eq!(
            ProjectLayout::resolve_from_pyproject(&pkg_root, "_native", Some(&parsed)).unwrap(),
            before
        );
    }

    #[test]
    fn editable_build_preserves_wrapped_with_python_packages_layout() {
        let h = EditableLayoutHarness::new();
        let pkg_root = h.project_dir("wrapped_compat");
        fs_err::create_dir_all(pkg_root.join("helpers")).unwrap();
        fs_err::write(pkg_root.join("helpers/__init__.py"), "").unwrap();
        let pyproject = r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[project]
name = "demo-pkg"
version = "0.1.0"
[tool.maturin]
python-packages = ["helpers"]
module-name = "_native"
include = [
    { path = "pkg_gen.py", from = "out-dir", to = "helpers" },
    { path = "native_gen.py", from = "out-dir", to = "_native" },
    { path = "notice.txt", from = "out-dir", to = "" },
]
"#;
        // OUT_DIR includes targeting `_native/` must stay in the editable wheel archive and
        // not land on disk (which would flip the next resolve from Wrapped to InPackage).
        let (_, wheel) = h.run_editable_pyo3(
            &pkg_root,
            "_native",
            pyproject,
            crate::ExtensionPlacement::Wrapped,
        );
        assert!(!pkg_root.join("_native").exists());
        assert!(wheel.contains("_native/__init__.py"));
        assert!(wheel.contains("_native/native_gen.py"));
        assert!(wheel.contains("helpers/pkg_gen.py"));
    }

    #[test]
    fn editable_build_preserves_in_package_layout() {
        let h = EditableLayoutHarness::new();
        let pkg_root = h.project_dir("in_package");
        fs_err::create_dir_all(pkg_root.join("src/my_pkg")).unwrap();
        fs_err::write(pkg_root.join("src/my_pkg/__init__.py"), "").unwrap();
        let pyproject = r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[project]
name = "demo-pkg"
version = "0.1.0"
[tool.maturin]
python-source = "src"
module-name = "my_pkg._native"
include = [
    { path = "pkg_gen.py", from = "out-dir", to = "my_pkg" },
    { path = "notice.txt", from = "out-dir", to = "" },
]
"#;
        let expected = crate::ExtensionPlacement::InPackage(PathBuf::from("my_pkg"));
        let (before, _) =
            h.run_editable_pyo3(&pkg_root, "my_pkg._native", pyproject, expected.clone());
        assert!(
            pkg_root
                .join("src/my_pkg/_native.cpython-312-x86_64-linux-gnu.so")
                .is_file()
        );
        assert!(pkg_root.join("src/my_pkg/_native/__init__.pyi").is_file());
        assert!(pkg_root.join("src/my_pkg/_native/sub.pyi").is_file());
        assert!(pkg_root.join("src/my_pkg/pkg_gen.py").is_file());

        // CFFI/UniFFI-style generated package under `src/my_pkg/_native/` also preserves layout.
        let (after_cffi, _) =
            h.run_editable_cffi_style(&pkg_root, "my_pkg._native", pyproject, expected);
        assert_eq!(after_cffi, before);
    }

    #[test]
    fn editable_build_preserves_top_level_layout() {
        let h = EditableLayoutHarness::new();
        let pkg_root = h.project_dir("top_level");
        fs_err::create_dir_all(pkg_root.join("src/my_pkg")).unwrap();
        fs_err::write(pkg_root.join("src/my_pkg/__init__.py"), "").unwrap();
        let pyproject = r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[project]
name = "demo-pkg"
version = "0.1.0"
[tool.maturin]
python-source = "src"
python-packages = ["my_pkg"]
module-name = "_native"
include = [
    { path = "pkg_gen.py", from = "out-dir", to = "my_pkg" },
    { path = "native_gen.py", from = "out-dir", to = "_native" },
    { path = "notice.txt", from = "out-dir", to = "" },
]
"#;
        let (before, wheel) = h.run_editable_pyo3(
            &pkg_root,
            "_native",
            pyproject,
            crate::ExtensionPlacement::TopLevel,
        );
        assert!(pkg_root.join("src/my_pkg/pkg_gen.py").is_file());
        assert!(!pkg_root.join("src/_native").exists());
        assert!(wheel.contains("_native.cpython-312-x86_64-linux-gnu.so"));
        assert!(wheel.contains("_native/__init__.pyi"));
        assert!(wheel.contains("_native/sub.pyi"));
        assert!(wheel.contains("_native/native_gen.py"));
        assert!(wheel.contains("notice.txt"));

        // CFFI/UniFFI-style generated package stays in the wheel and preserves TopLevel.
        let (_, cffi_wheel) = h.run_editable_cffi_style(
            &pkg_root,
            "_native",
            pyproject,
            crate::ExtensionPlacement::TopLevel,
        );
        assert!(!pkg_root.join("src/_native").exists());
        assert!(cffi_wheel.contains("_native/__init__.py"));
        assert!(cffi_wheel.contains("_native/ffi.py"));

        // Standalone `maturin generate-stubs -o src` writes multi-file stubs into `src/_native/`;
        // placement and package dirs stay identical while stubs are surfaced for wheel packaging,
        // and a subsequent editable build keeps that resolved layout unchanged.
        write_disk_stubs(&before, &pkg_root.join("src"));
        let parsed = crate::PyProjectToml::new(pkg_root.join("pyproject.toml")).unwrap();
        let after_disk_stubs =
            ProjectLayout::resolve_from_pyproject(&pkg_root, "_native", Some(&parsed)).unwrap();
        assert_eq!(after_disk_stubs.placement, before.placement);
        assert_eq!(after_disk_stubs.python_dir(), before.python_dir());
        assert_eq!(
            after_disk_stubs.python_package_dirs(),
            before.python_package_dirs()
        );
        assert_eq!(after_disk_stubs.module_dir(), before.module_dir());
        assert_eq!(
            after_disk_stubs.editable_extension_dir(),
            before.editable_extension_dir()
        );
        assert_eq!(after_disk_stubs.top_level_stubs().len(), 2);
        let (after_second_editable, _) = h.run_editable_pyo3(
            &pkg_root,
            "_native",
            pyproject,
            crate::ExtensionPlacement::TopLevel,
        );
        assert_eq!(after_second_editable, after_disk_stubs);
    }

    #[test]
    fn pure_rust_explicit_top_level_extension_builds_bare_wheel_and_editable_without_pth() {
        let h = EditableLayoutHarness::new();
        let pkg_root = h.project_dir("pure_rust_top_level");
        fs_err::write(pkg_root.join("_native.pyi"), "def f() -> int: ...\n").unwrap();
        let pyproject = r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[project]
name = "demo-pkg"
version = "0.1.0"
[tool.maturin]
module-name = "_native"
extension-layout = "top-level"
"#;
        // 1. Editable build without auto stub generation: bare extension and hand-written
        //    `_native.pyi` both go into the editable wheel (no wrapper, no stray `.pth`).
        let (before, editable_wheel) = h.run_editable_with(
            &pkg_root,
            "_native",
            pyproject,
            crate::ExtensionPlacement::TopLevel,
            false,
            |td| Ok(Pyo3BindingGenerator::new_version_specific(&h.interp, td)),
        );
        assert!(editable_wheel.contains("_native.cpython-312-x86_64-linux-gnu.so"));
        assert!(editable_wheel.contains("_native.pyi"));
        assert!(!editable_wheel.contains("_native/__init__.py"));
        assert!(
            !editable_wheel.iter().any(|name| name.ends_with(".pth")),
            "pure-Rust top-level editable wheel must not write a .pth file: {editable_wheel:?}"
        );

        // 2. Editable build with auto stub generation: generated stubs replace hand-written
        //    `_native.pyi` without duplicating entries or writing a `.pth`.
        let (_, editable_gen_stubs_wheel) = h.run_editable_pyo3(
            &pkg_root,
            "_native",
            pyproject,
            crate::ExtensionPlacement::TopLevel,
        );
        assert!(editable_gen_stubs_wheel.contains("_native.cpython-312-x86_64-linux-gnu.so"));
        assert!(editable_gen_stubs_wheel.contains("_native/__init__.pyi"));
        assert!(editable_gen_stubs_wheel.contains("_native/sub.pyi"));
        assert!(!editable_gen_stubs_wheel.contains("_native.pyi"));
        assert!(!editable_gen_stubs_wheel.iter().any(|n| n.ends_with(".pth")));

        // 3. Non-editable wheel: bare extension + hand-written `_native.pyi`, no wrapper.
        let parsed = crate::PyProjectToml::new(pkg_root.join("pyproject.toml")).unwrap();
        let mut ctx =
            synthetic_pyo3_context(&pkg_root, h.target.clone(), None, vec![h.interp.clone()]);
        ctx.project.project_layout = before;
        ctx.project.pyproject_toml_path = pkg_root.join("pyproject.toml");
        ctx.project.pyproject_toml = Some(parsed);
        ctx.project.metadata24 = Metadata24::new("demo-pkg".to_string(), Version::new([0, 1, 0]));
        ctx.project.crate_name = "demo-pkg".to_string();
        ctx.project.module_name = "_native".to_string();
        ctx.project.target_dir = h.tmp.path().join("target");
        ctx.artifact.out = h.tmp.path().join("wheels/pure_rust_top_level_non_editable");
        let mut audited = [AuditedArtifact {
            artifact: BuildArtifact {
                path: h.dummy_cdylib.clone(),
                import_lib_path: None,
                debuginfo_path: None,
                linked_paths: Vec::new(),
                thin_artifacts: Vec::new(),
                staging: CargoOutputState::NotStaged,
            },
            external_libs: Vec::new(),
            arch_requirements: HashMap::new(),
        }];
        let wheel_path = BuildOrchestrator::new(&ctx)
            .write_wheel(
                &h.tag,
                &mut audited,
                Some(&h.interp),
                |td| Ok(Pyo3BindingGenerator::new_version_specific(&h.interp, td)),
                &None,
                &HashMap::new(),
            )
            .unwrap();
        let wheel = zip::ZipArchive::new(fs_err::File::open(&wheel_path).unwrap()).unwrap();
        let names: std::collections::BTreeSet<String> = wheel
            .file_names()
            .map(|n| n.unwrap().into_owned())
            .collect();
        assert!(names.contains("_native.cpython-312-x86_64-linux-gnu.so"));
        assert!(names.contains("_native.pyi"));
        assert!(!names.contains("_native/__init__.py"));
    }

    #[test]
    fn explicit_top_level_with_python_source_and_no_packages_resolves_includes() {
        let h = EditableLayoutHarness::new();
        let pkg_root = h.project_dir("top_level_py_source_include");
        fs_err::create_dir_all(pkg_root.join("python")).unwrap();
        fs_err::write(pkg_root.join("python/helper.py"), "X = 1\n").unwrap();
        let pyproject_path = pkg_root.join("pyproject.toml");
        fs_err::write(
            &pyproject_path,
            r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[project]
name = "demo-pkg"
version = "0.1.0"
[tool.maturin]
module-name = "_native"
extension-layout = "top-level"
python-source = "python"
include = ["helper.py"]
"#,
        )
        .unwrap();
        let parsed = crate::PyProjectToml::new(&pyproject_path).unwrap();
        let layout =
            ProjectLayout::resolve_from_pyproject(&pkg_root, "_native", Some(&parsed)).unwrap();
        assert_eq!(layout.placement, crate::ExtensionPlacement::TopLevel);
        assert!(layout.python_package_dirs().is_empty());
        assert!(layout.python_dir().is_some());

        let mut ctx =
            synthetic_pyo3_context(&pkg_root, h.target.clone(), None, vec![h.interp.clone()]);
        ctx.project.project_layout = layout;
        ctx.project.pyproject_toml_path = pyproject_path;
        ctx.project.pyproject_toml = Some(parsed);
        ctx.project.metadata24 = Metadata24::new("demo-pkg".to_string(), Version::new([0, 1, 0]));
        ctx.project.crate_name = "demo-pkg".to_string();
        ctx.project.module_name = "_native".to_string();
        ctx.project.target_dir = h.tmp.path().join("target");
        ctx.artifact.out = h.tmp.path().join("wheels/top_level_py_source_include");
        let mut audited = [AuditedArtifact {
            artifact: BuildArtifact {
                path: h.dummy_cdylib.clone(),
                import_lib_path: None,
                debuginfo_path: None,
                linked_paths: Vec::new(),
                thin_artifacts: Vec::new(),
                staging: CargoOutputState::NotStaged,
            },
            external_libs: Vec::new(),
            arch_requirements: HashMap::new(),
        }];
        let wheel_path = BuildOrchestrator::new(&ctx)
            .write_wheel(
                &h.tag,
                &mut audited,
                Some(&h.interp),
                |td| Ok(Pyo3BindingGenerator::new_version_specific(&h.interp, td)),
                &None,
                &HashMap::new(),
            )
            .unwrap();
        let wheel = zip::ZipArchive::new(fs_err::File::open(&wheel_path).unwrap()).unwrap();
        let names: std::collections::BTreeSet<String> = wheel
            .file_names()
            .map(|n| n.unwrap().into_owned())
            .collect();
        assert!(names.contains("_native.cpython-312-x86_64-linux-gnu.so"));
        assert!(names.contains("helper.py"));
        assert!(!names.contains("_native/__init__.py"));
    }

    #[test]
    fn top_level_listed_stub_dir_with_generate_stubs_replaces_preexisting_stubs() {
        use std::io::Read as _;

        let h = EditableLayoutHarness::new();
        let pkg_root = h.project_dir("top_level_listed_stubs_gen");
        fs_err::create_dir_all(pkg_root.join("python/my_pkg")).unwrap();
        fs_err::write(pkg_root.join("python/my_pkg/__init__.py"), "PKG = 1\n").unwrap();
        fs_err::write(pkg_root.join("python/my_pkg/__init__.pyi"), "PKG: int\n").unwrap();
        fs_err::create_dir_all(pkg_root.join("python/_native")).unwrap();
        fs_err::write(
            pkg_root.join("python/_native/__init__.pyi"),
            "# pre-existing stub\n",
        )
        .unwrap();
        fs_err::write(pkg_root.join("python/_native/stale.pyi"), "# stale stub\n").unwrap();
        fs_err::write(pkg_root.join("python/_native/py.typed"), "").unwrap();

        let pyproject_path = pkg_root.join("pyproject.toml");
        fs_err::write(
            &pyproject_path,
            r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[project]
name = "demo-pkg"
version = "0.1.0"
[tool.maturin]
module-name = "_native"
extension-layout = "top-level"
python-source = "python"
python-packages = ["my_pkg", "_native"]
"#,
        )
        .unwrap();
        let parsed = crate::PyProjectToml::new(&pyproject_path).unwrap();
        let layout =
            ProjectLayout::resolve_from_pyproject(&pkg_root, "_native", Some(&parsed)).unwrap();
        assert_eq!(layout.placement, crate::ExtensionPlacement::TopLevel);

        let build_wheel = |out_name: &str, generate_stubs: bool| {
            let mut ctx =
                synthetic_pyo3_context(&pkg_root, h.target.clone(), None, vec![h.interp.clone()]);
            ctx.project.project_layout = layout.clone();
            ctx.project.pyproject_toml_path = pyproject_path.clone();
            ctx.project.pyproject_toml = Some(parsed.clone());
            ctx.project.metadata24 =
                Metadata24::new("demo-pkg".to_string(), Version::new([0, 1, 0]));
            ctx.project.crate_name = "demo-pkg".to_string();
            ctx.project.module_name = "_native".to_string();
            ctx.project.target_dir = h.tmp.path().join("target");
            ctx.artifact.out = h.tmp.path().join("wheels").join(out_name);
            ctx.artifact.generate_stubs = generate_stubs;

            let mut audited = [AuditedArtifact {
                artifact: BuildArtifact {
                    path: h.dummy_cdylib.clone(),
                    import_lib_path: None,
                    debuginfo_path: None,
                    linked_paths: Vec::new(),
                    thin_artifacts: Vec::new(),
                    staging: CargoOutputState::NotStaged,
                },
                external_libs: Vec::new(),
                arch_requirements: HashMap::new(),
            }];
            BuildOrchestrator::new(&ctx)
                .write_wheel(
                    &h.tag,
                    &mut audited,
                    Some(&h.interp),
                    |td| {
                        let generator = Pyo3BindingGenerator::new_version_specific(&h.interp, td);
                        Ok(if generate_stubs {
                            generator.with_stub_files(sample_stub_files())
                        } else {
                            generator
                        })
                    },
                    &None,
                    &HashMap::new(),
                )
                .unwrap()
        };

        // 1. With `--generate-stubs`: generated multi-file stubs replace pre-existing extension
        //    stubs without failing on duplicate files, while unrelated files are preserved.
        let gen_wheel_path = build_wheel("listed_stubs_gen", true);
        let mut gen_wheel =
            zip::ZipArchive::new(fs_err::File::open(&gen_wheel_path).unwrap()).unwrap();
        let gen_names: std::collections::BTreeSet<String> = gen_wheel
            .file_names()
            .map(|n| n.unwrap().into_owned())
            .collect();
        assert!(gen_names.contains("_native.cpython-312-x86_64-linux-gnu.so"));
        assert!(gen_names.contains("_native/__init__.pyi"));
        assert!(gen_names.contains("_native/sub.pyi"));
        assert!(!gen_names.contains("_native/stale.pyi"));
        assert!(gen_names.contains("_native/py.typed"));
        assert!(gen_names.contains("my_pkg/__init__.py"));
        assert!(gen_names.contains("my_pkg/__init__.pyi"));
        let mut init_stub = String::new();
        gen_wheel
            .by_name("_native/__init__.pyi")
            .unwrap()
            .read_to_string(&mut init_stub)
            .unwrap();
        assert_eq!(init_stub, "def f() -> int: ...\n");

        // 2. Without `--generate-stubs`: pre-existing listed stubs are packaged as-is.
        let regular_wheel_path = build_wheel("listed_stubs_regular", false);
        let mut regular_wheel =
            zip::ZipArchive::new(fs_err::File::open(&regular_wheel_path).unwrap()).unwrap();
        let regular_names: std::collections::BTreeSet<String> = regular_wheel
            .file_names()
            .map(|n| n.unwrap().into_owned())
            .collect();
        assert!(regular_names.contains("_native/__init__.pyi"));
        assert!(regular_names.contains("_native/stale.pyi"));
        let mut existing_stub = String::new();
        regular_wheel
            .by_name("_native/__init__.pyi")
            .unwrap()
            .read_to_string(&mut existing_stub)
            .unwrap();
        assert_eq!(existing_stub, "# pre-existing stub\n");
    }
}
