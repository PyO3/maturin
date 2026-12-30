mod builder;

pub use builder::BuildContextBuilder;

use crate::cargo_options::CargoOptions;
use crate::compression::CompressionOptions;
use crate::project_layout::ProjectLayout;
use crate::pyproject_toml::ConditionalFeature;
use crate::target::{AuditWheelMode, MacosDeploymentTargets, PlatformTag, WheelTag};
use crate::{
    BridgeModel, Metadata24, PyProjectToml, PythonInterpreter, Target, pyproject_toml::SbomConfig,
};
use anyhow::Result;
use cargo_metadata::Metadata;
use itertools::Itertools;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

/// The input part of the build context.
///
/// Contains static information about the project being built, such as its
/// filesystem layout, manifest paths, and resolved metadata. This information
/// is generally independent of the target Python interpreter.
#[derive(Clone, Debug)]
pub struct ProjectContext {
    /// The bridge model used by this project
    pub bridge: BridgeModel,
    /// The platform, i.e. os and pointer width
    pub target: Target,
    /// Whether this project is pure rust or rust mixed with python
    pub project_layout: ProjectLayout,
    /// The path to pyproject.toml. Required for the source distribution
    pub pyproject_toml_path: PathBuf,
    /// Parsed pyproject.toml if any
    pub pyproject_toml: Option<PyProjectToml>,
    /// Python Package Metadata 2.4
    pub metadata24: Metadata24,
    /// The name of the crate
    pub crate_name: String,
    /// The name of the module
    pub module_name: String,
    /// The path to the Cargo.toml. Required for the cargo invocations
    pub manifest_path: PathBuf,
    /// Directory for all generated artifacts
    pub target_dir: PathBuf,
    /// Cargo.toml as resolved by [cargo_metadata]
    pub cargo_metadata: Arc<Metadata>,
    /// Whether to use universal2 or use the native macOS tag (off)
    pub universal2: bool,
    /// Build editable wheels
    pub editable: bool,
    /// Cargo build options
    pub cargo_options: CargoOptions,
    /// Cargo features conditionally enabled based on the target Python version/implementation
    pub conditional_features: Vec<ConditionalFeature>,
    /// List of Cargo targets to compile
    pub compile_targets: Vec<cargo_metadata::Target>,
}

impl ProjectContext {
    /// Bridge model
    pub fn bridge(&self) -> &BridgeModel {
        &self.bridge
    }

    /// Name of the cargo lib target being compiled, if any.
    ///
    /// rustc names debug info files (`.pdb`, `.dwp`, `.dSYM`) after it, which can
    /// differ from the extension module name.
    pub(crate) fn lib_target_name(&self) -> Option<&str> {
        self.compile_targets
            .iter()
            .find(|target| !target.is_bin())
            .map(|target| target.name.as_str())
    }

    /// Directory holding the compiled artifact relative to the wheel root.
    ///
    /// CFFI and UniFFI generate a wrapper package directory (`generated_package_dir`),
    /// whereas PyO3 places the extension directly in `module_dir`.
    pub fn artifact_dir(&self) -> PathBuf {
        match self.bridge() {
            BridgeModel::Cffi | BridgeModel::UniFfi => self.project_layout.generated_package_dir(),
            _ => self.project_layout.module_dir(),
        }
    }

    /// Returns the platform tags for the wheel name
    pub fn get_platform_tag(&self, platform_tags: &[PlatformTag]) -> Result<BTreeSet<String>> {
        let macos_deployment_targets = MacosDeploymentTargets {
            x86_64: self
                .pyproject_toml
                .as_ref()
                .and_then(|p| p.target_config("x86_64-apple-darwin"))
                .and_then(|c| c.macos_deployment_target.as_deref()),
            arm64: self
                .pyproject_toml
                .as_ref()
                .and_then(|p| p.target_config("aarch64-apple-darwin"))
                .and_then(|c| c.macos_deployment_target.as_deref()),
        };
        crate::target::get_platform_tag(
            &self.target,
            platform_tags,
            self.universal2,
            macos_deployment_targets,
            &self.manifest_path,
            self.bridge.is_bin(),
        )
    }

    /// Returns the structured PEP 425 wheel tag for `interpreter` in this project.
    pub fn get_wheel_tag(
        &self,
        interpreter: &PythonInterpreter,
        platform_tags: &[PlatformTag],
    ) -> Result<WheelTag> {
        interpreter.get_wheel_tag(&self.target, platform_tags, || {
            self.get_platform_tag(platform_tags)
        })
    }
}

/// The output part of the build context.
///
/// Manages configuration for the final artifacts produced by the build,
/// such as output directories, symbol stripping, compression settings,
/// and SBOM generation.
#[derive(Clone, Debug)]
pub struct ArtifactContext {
    /// The directory to store the built wheels in
    pub out: PathBuf,
    /// Strip the library for minimum file size
    pub strip: bool,
    /// Compression options
    pub compression: CompressionOptions,
    /// SBOM configuration
    pub sbom: SbomConfig,
    /// Include the import library in the wheel on Windows
    pub include_import_lib: bool,
    /// Include debug info files (.pdb, .dSYM, .dwp) in the wheel
    pub include_debuginfo: bool,
    /// PGO training command from pyproject.toml (only set when --pgo is passed)
    pub pgo_command: Option<String>,
    /// Auto generate Python type stubs by introspecting the binary. Requires PyO3 and its "experimental-inspect" feature
    pub generate_stubs: bool,
    /// Optional pre-generated `.dist-info` directory (PEP 517 `metadata_directory`)
    pub pre_existing_metadata_dir: Option<PathBuf>,
}

/// Platform compatibility, wheel-repair, and cross-linker settings.
#[derive(Clone, Debug)]
pub struct PlatformContext {
    /// Checking the linked libraries for manylinux compliance
    pub auditwheel: AuditWheelMode,
    /// When compiling for manylinux, use zig as linker
    #[cfg(feature = "zig")]
    pub zig: bool,
    /// Whether to use the manylinux/musllinux or use the native linux tag
    pub platform_tag: Vec<PlatformTag>,
    /// Whether to validate wheels against PyPI platform tag rules
    pub pypi_validation: bool,
}

/// Resolved target and host Python interpreters for the build.
#[derive(Clone, Debug)]
pub struct PythonContext {
    /// The available python interpreters
    pub interpreter: Vec<PythonInterpreter>,
    /// Host Python to expose to PyO3 when target interpreters are not runnable.
    pub host_python: Option<PathBuf>,
}

/// The complete build context, partitioned into modular sub-contexts.
///
/// This structure reflects the build lifecycle:
/// **Input (Project) → Target/Platform & Python Constraints → Output (Artifact).**
#[derive(Clone, Debug)]
pub struct BuildContext {
    /// Project context
    pub project: ProjectContext,
    /// Platform compatibility and repair context
    pub platform: PlatformContext,
    /// Python interpreter context
    pub python: PythonContext,
    /// Artifact output context
    pub artifact: ArtifactContext,
}

/// A built distribution artifact and the high-level tag maturin associates with it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuiltWheel {
    /// Path to the built wheel or source distribution.
    pub path: PathBuf,
    /// High-level tag describing the artifact kind or bound interpreter.
    pub tag: BuiltArtifactTag,
}

/// High-level tag for a built artifact.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BuiltArtifactTag {
    /// A Python interpreter tag such as `cp312`.
    Interpreter(BTreeSet<String>),
    /// Universal Python 3 artifact tag, rendered as `py3` at string boundaries.
    Universal,
    /// Source distribution artifact tag, rendered as `source` at string boundaries.
    Source,
}

impl BuiltArtifactTag {
    pub(crate) fn interpreter(tag: impl Into<BTreeSet<String>>) -> Self {
        Self::Interpreter(tag.into())
    }
}

impl std::fmt::Display for BuiltArtifactTag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Interpreter(tag) => f.write_str(&tag.iter().join(".")),
            Self::Universal => f.write_str("py3"),
            Self::Source => f.write_str("source"),
        }
    }
}
