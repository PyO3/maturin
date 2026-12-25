//! A pyproject.toml as specified in PEP 517

pub use crate::ci_config::{
    CIConfigOverrides, GenerateCIConfig, GitHubCIConfig, PlatformCIConfig, TargetCIConfig,
};
use crate::target::{AuditWheelMode, CompatibilityTag};
use fs_err as fs;
use pep440_rs::{Version, VersionSpecifiers};
use pep508_rs::VersionOrUrl;
use pyproject_toml::{BuildSystem, Project};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ConfigError {
    #[error("Can't read Cargo.toml at {path}")]
    ReadCargoToml { path: PathBuf, source: io::Error },
    #[error(
        "The following metadata fields in `package.metadata.maturin` section \
        of Cargo.toml are removed since maturin 0.14.0: {keys}, \
        please set them in pyproject.toml as PEP 621 specifies."
    )]
    RemovedMetadata { keys: String },
    #[error(
        "Invalid level {level} for compression method {method:?}. Use a level in range {range:?}"
    )]
    InvalidCompression {
        level: i64,
        method: crate::CompressionMethod,
        range: std::ops::RangeInclusive<i64>,
    },
    #[cfg(feature = "schemars")]
    #[error(
        "{filename} changed, please run `cargo run --features schemars -- generate-json-schema`:\n{comparison}"
    )]
    StaleSchema {
        filename: String,
        comparison: String,
    },
    #[error("{0} at {1} is invalid")]
    ParseToml(&'static str, PathBuf, #[source] Box<toml::de::Error>),
}

/// The `[tool]` section of a pyproject.toml
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(rename_all = "kebab-case")]
pub struct Tool {
    /// maturin options
    pub maturin: Option<ToolMaturin>,
}

#[derive(Copy, Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
/// The target format for the include or exclude [GlobPattern].
///
/// See [Formats].
pub enum Format {
    /// Source distribution
    Sdist,
    /// Wheel
    Wheel,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
/// A single [Format] or multiple [Format] values for a [GlobPattern].
pub enum Formats {
    /// A single [Format] value
    Single(Format),
    /// Multiple [Format] values
    Multiple(Vec<Format>),
}

impl Formats {
    /// Returns `true` if the inner [Format] value(s) target the given [Format]
    pub fn targets(&self, format: Format) -> bool {
        match self {
            Self::Single(val) if val == &format => true,
            Self::Multiple(formats) if formats.contains(&format) => true,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
/// A glob pattern for the include and exclude configuration.
///
/// See [PyProjectToml::include] and [PyProject::exclude].
///
/// Based on <https://python-poetry.org/docs/pyproject/#include-and-exclude>.
pub enum GlobPattern {
    /// A glob
    Path(String),
    /// A glob `path` with a `format` key to specify one or more [Format] values
    WithFormat {
        /// A glob
        path: String,
        /// One or more [Format] values
        format: Formats,
    },
    /// A glob `path` relative to a crate's OUT_DIR
    WithOutDir {
        /// A glob pattern relative to OUT_DIR
        path: String,
        /// Source: must be "out-dir"
        from: IncludeFrom,
        /// Target path in wheel (e.g. "my_package/")
        to: String,
        /// Optional crate name (defaults to the root crate)
        #[serde(default)]
        crate_name: Option<String>,
    },
}

/// Supported values for the `from` field in include patterns.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum IncludeFrom {
    /// Include files from the crate's OUT_DIR
    OutDir,
}

/// Information about an out-dir include pattern.
pub struct OutDirInclude<'a> {
    /// Glob pattern relative to OUT_DIR
    pub path: &'a str,
    /// Target path prefix in wheel
    pub to: &'a str,
    /// Optional crate name (defaults to root crate)
    pub crate_name: Option<&'a str>,
}

impl GlobPattern {
    /// Returns the glob pattern for this pattern if it targets the given [Format], else this returns `None`.
    pub fn targets(&self, format: Format) -> Option<&str> {
        match self {
            // Not specified defaults to both
            Self::Path(glob) => Some(glob),
            Self::WithFormat {
                path,
                format: formats,
            } if formats.targets(format) => Some(path),
            // WithOutDir is handled separately, never matched here
            Self::WithOutDir { .. } => None,
            _ => None,
        }
    }

    /// Returns the out-dir include info if this is a `WithOutDir` pattern.
    pub fn as_out_dir_include(&self) -> Option<OutDirInclude<'_>> {
        match self {
            Self::WithOutDir {
                path,
                to,
                crate_name,
                ..
            } => Some(OutDirInclude {
                path,
                to,
                crate_name: crate_name.as_deref(),
            }),
            _ => None,
        }
    }
}

/// Cargo compile target
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct CargoTarget {
    /// Name as given in the `Cargo.toml` or generated from the file name
    pub name: String,
    /// Kind of target ("bin", "cdylib")
    pub kind: Option<CargoCrateType>,
    // TODO: Add bindings option
    // Bridge model, which kind of bindings to use
    // pub bindings: Option<String>,
}

/// Supported cargo crate types
#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum CargoCrateType {
    /// Binary executable target
    #[serde(rename = "bin")]
    Bin,
    /// Dynamic system library target
    #[serde(rename = "cdylib")]
    CDyLib,
    /// Dynamic Rust library target
    #[serde(rename = "dylib")]
    DyLib,
    /// Rust library
    #[serde(rename = "lib")]
    Lib,
    /// Rust library for use as an intermediate target
    #[serde(rename = "rlib")]
    RLib,
    /// Static library
    #[serde(rename = "staticlib")]
    StaticLib,
}

impl From<CargoCrateType> for cargo_metadata::CrateType {
    fn from(value: CargoCrateType) -> Self {
        match value {
            CargoCrateType::Bin => cargo_metadata::CrateType::Bin,
            CargoCrateType::CDyLib => cargo_metadata::CrateType::CDyLib,
            CargoCrateType::DyLib => cargo_metadata::CrateType::DyLib,
            CargoCrateType::Lib => cargo_metadata::CrateType::Lib,
            CargoCrateType::RLib => cargo_metadata::CrateType::RLib,
            CargoCrateType::StaticLib => cargo_metadata::CrateType::StaticLib,
        }
    }
}

/// Target configuration
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct TargetConfig {
    /// macOS deployment target version
    #[serde(alias = "macosx-deployment-target")]
    pub macos_deployment_target: Option<String>,
}

/// Controls where the compiled extension module is placed inside the wheel.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum ExtensionLayout {
    /// Infer extension placement from `module-name`, `python-source`, `python-packages`,
    /// and the project directory tree (default).
    #[default]
    Auto,
    /// Place the extension in a generated `<ext>/__init__.py` wrapper package at
    /// `<ext>/<ext>.<so>` (pure-Rust wrapper layout).
    Wrapped,
    /// Place the extension inside an existing Python package on disk
    /// (`<module_dir>/<ext>.<so>`).
    InPackage,
    /// Place the extension directly at the wheel root (`<ext>.<so>`) with no generated
    /// wrapper package.
    TopLevel,
}

/// Source distribution generator
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum SdistGenerator {
    /// Use `cargo package --list`
    #[default]
    Cargo,
    /// Use `git ls-files`
    Git,
}

/// SBOM configuration
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct SbomConfig {
    /// Generate an SBOM for Rust crates. Defaults to `true`.
    pub rust: Option<bool>,
    /// Generate a CycloneDX SBOM for external shared libraries grafted during
    /// auditwheel repair. Defaults to `true` when repair copies libraries.
    ///
    /// The SBOM is written to `<dist-info>/sboms/auditwheel.cdx.json` and
    /// records which OS packages (deb, rpm, apk) provided the grafted
    /// libraries, following the same convention as Python's auditwheel.
    pub auditwheel: Option<bool>,
    /// Additional SBOM files to include in the `.dist-info/sboms` directory.
    pub include: Option<Vec<PathBuf>>,
}

/// A cargo feature specification that can be either a plain feature name
/// or a conditional feature that is only enabled for certain Python versions.
///
/// # Examples
///
/// ```toml
/// [tool.maturin]
/// features = [
///   "some-feature",
///   { feature = "pyo3/abi3-py311", python-version = ">=3.11" },
///   { feature = "pyo3/abi3-py38", python-version = "<3.11" },
///   { feature = "pyo3/abi3-py311", python-version = ">=3.11", python-implementation = "cpython" },
///   { feature = "pypy-compat", python-implementation = "pypy" },
/// ]
/// ```
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(untagged, deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum FeatureSpec {
    /// A plain feature name, always enabled
    Plain(String),
    /// A feature enabled only when the conditions match
    Conditional {
        /// The cargo feature to enable
        feature: String,
        /// PEP 440 version specifier for the target Python version, e.g. ">=3.11"
        #[serde(
            rename = "python-version",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        #[cfg_attr(feature = "schemars", schemars(with = "Option<String>"))]
        python_version: Option<VersionSpecifiers>,
        /// Python implementation name, e.g. "cpython", "pypy", "graalpy"
        #[serde(
            rename = "python-implementation",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        python_implementation: Option<String>,
    },
}

/// A conditional feature with its matching criteria.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConditionalFeature {
    /// The cargo feature to enable
    pub feature: String,
    /// PEP 440 version specifier for the target Python version
    pub python_version: Option<VersionSpecifiers>,
    /// Python implementation name, e.g. "cpython", "pypy", "graalpy"
    pub python_implementation: Option<String>,
}

impl FeatureSpec {
    /// Split a list of feature specs into plain features and conditional features.
    pub fn split(specs: Vec<FeatureSpec>) -> (Vec<String>, Vec<ConditionalFeature>) {
        let mut plain = Vec::new();
        let mut conditional = Vec::new();
        for spec in specs {
            match spec {
                FeatureSpec::Plain(f) => plain.push(f),
                FeatureSpec::Conditional {
                    feature,
                    python_version: None,
                    python_implementation: None,
                } => plain.push(feature),
                FeatureSpec::Conditional {
                    feature,
                    python_version,
                    python_implementation,
                } => conditional.push(ConditionalFeature {
                    feature,
                    python_version,
                    python_implementation,
                }),
            }
        }
        (plain, conditional)
    }

    /// Resolve which conditional features should be enabled for the given
    /// build environment.
    pub fn resolve_conditional(
        conditional_features: &[ConditionalFeature],
        env: &FeatureConditionEnv,
    ) -> Vec<String> {
        let python_version = Version::new([env.major as u64, env.minor as u64]);
        conditional_features
            .iter()
            .filter(|f| {
                f.python_version
                    .as_ref()
                    .is_none_or(|s| s.contains(&python_version))
            })
            .filter(|f| {
                f.python_implementation
                    .as_ref()
                    .is_none_or(|i| i.eq_ignore_ascii_case(env.implementation_name))
            })
            .map(|f| f.feature.clone())
            .collect()
    }
}

/// The build environment used to evaluate conditional features.
///
/// TODO: add fields like `target_os`, `target_arch`, etc. for
/// Rust target-based conditions.
pub struct FeatureConditionEnv<'a> {
    /// Python major version
    pub major: usize,
    /// Python minor version
    pub minor: usize,
    /// Python implementation name, e.g. "cpython", "pypy"
    pub implementation_name: &'a str,
}

/// The `[tool.maturin]` section of a pyproject.toml
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct ToolMaturin {
    // maturin specific options
    /// Module name, accepts setuptools style import name like `foo.bar`
    pub module_name: Option<String>,
    /// Controls where the compiled extension module is placed inside the wheel.
    #[serde(default)]
    pub extension_layout: ExtensionLayout,
    /// Include files matching the given glob pattern(s).
    /// Patterns are resolved relative to the directory containing `pyproject.toml`.
    /// When `python-source` is configured, patterns are also tried relative to
    /// that directory if no matches are found.
    pub include: Option<Vec<GlobPattern>>,
    /// Exclude files matching the given glob pattern(s).
    /// Patterns are resolved relative to the directory containing `pyproject.toml`.
    pub exclude: Option<Vec<GlobPattern>>,
    /// Bindings type
    pub bindings: Option<Bindings>,
    /// Platform compatibility
    #[serde(alias = "manylinux")]
    pub compatibility: Option<CompatibilityTag>,
    /// Audit wheel mode
    pub auditwheel: Option<AuditWheelMode>,
    /// Skip audit wheel
    #[serde(default)]
    pub skip_auditwheel: bool,
    /// Strip the final binary
    #[serde(default)]
    pub strip: bool,
    /// Source distribution generator
    #[serde(default)]
    pub sdist_generator: SdistGenerator,
    /// The directory with python module, contains `<module_name>/__init__.py`
    pub python_source: Option<PathBuf>,
    /// Python packages to include
    pub python_packages: Option<Vec<String>>,
    /// Path to the wheel directory, defaults to `<module_name>.data`
    pub data: Option<PathBuf>,
    /// Cargo compile targets
    pub targets: Option<Vec<CargoTarget>>,
    /// Target configuration
    #[serde(default, rename = "target")]
    pub target_config: HashMap<String, TargetConfig>,
    // Some customizable cargo options
    /// Build artifacts with the specified Cargo profile
    pub profile: Option<String>,
    /// Same as `profile` but for "editable" builds
    pub editable_profile: Option<String>,
    /// List of features to activate.
    /// Each entry can be a plain feature name string, or a conditional object
    /// with `feature` and `python-version` keys.
    pub features: Option<Vec<FeatureSpec>>,
    /// Activate all available features
    pub all_features: Option<bool>,
    /// Do not activate the `default` feature
    pub no_default_features: Option<bool>,
    /// Path to Cargo.toml
    pub manifest_path: Option<PathBuf>,
    /// Require Cargo.lock and cache are up to date
    pub frozen: Option<bool>,
    /// Require Cargo.lock is up to date
    pub locked: Option<bool>,
    /// Override a configuration value (unstable)
    pub config: Option<Vec<String>>,
    /// Unstable (nightly-only) flags to Cargo, see 'cargo -Z help' for details
    pub unstable_flags: Option<Vec<String>>,
    /// Additional rustc arguments
    pub rustc_args: Option<Vec<String>>,
    /// Use base Python executable instead of venv Python executable in PEP 517 build.
    //
    // This can help avoid unnecessary rebuilds, as the Python executable does not change
    // every time. It should not be set when the sdist build requires packages installed
    // in venv.
    #[serde(default)]
    pub use_base_python: bool,
    /// SBOM configuration
    pub sbom: Option<SbomConfig>,
    /// Include the import library (.dll.lib) in the wheel on Windows
    #[serde(default)]
    pub include_import_lib: bool,
    /// Command to run for PGO profile generation.
    /// Executed in a temporary virtualenv with the instrumented wheel installed.
    /// Example: `python -m pytest tests/benchmarks`
    pub pgo_command: Option<String>,
    /// Dependency group to install before PGO profile generation.
    /// Defaults to `dev`.
    pub pgo_dependency_group: Option<String>,
    /// CI generation configuration
    pub generate_ci: Option<GenerateCIConfig>,
}

/// The `bindings` input spelling accepted on the CLI (`--bindings`) and in
/// `[tool.maturin] bindings`.
///
/// This is the raw, user-facing choice of binding model, kept deliberately
/// distinct from the resolved `BridgeModel`: auto-detection and resolved PyO3
/// metadata are semantic build states, whereas this enum only names the
/// accepted input spellings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bindings {
    /// pyo3
    PyO3,
    /// pyo3-ffi
    PyO3Ffi,
    /// cffi
    Cffi,
    /// uniffi
    UniFfi,
    /// bin
    Bin,
}

impl Bindings {
    /// All accepted bindings, in declaration order.
    pub const ALL: [Bindings; 5] = [
        Bindings::PyO3,
        Bindings::PyO3Ffi,
        Bindings::Cffi,
        Bindings::UniFfi,
        Bindings::Bin,
    ];

    /// The accepted spellings as strings, derived from [`Bindings::as_str`].
    ///
    /// This is the single list handed to serde, clap and schemars when they
    /// need to enumerate or reject variants.
    pub const VARIANTS: [&'static str; 5] = [
        Bindings::PyO3.as_str(),
        Bindings::PyO3Ffi.as_str(),
        Bindings::Cffi.as_str(),
        Bindings::UniFfi.as_str(),
        Bindings::Bin.as_str(),
    ];

    /// Returns the canonical spelling of this bindings type.
    ///
    /// This is the one place each spelling is written; `FromStr`, `Display`,
    /// serde, clap and schemars all derive from it.
    pub const fn as_str(self) -> &'static str {
        match self {
            Bindings::PyO3 => "pyo3",
            Bindings::PyO3Ffi => "pyo3-ffi",
            Bindings::Cffi => "cffi",
            Bindings::UniFfi => "uniffi",
            Bindings::Bin => "bin",
        }
    }

    /// A one-line human description of this bindings type, used as the
    /// per-variant documentation in the generated JSON schema.
    pub const fn description(self) -> &'static str {
        match self {
            Bindings::PyO3 => "PyO3 bindings",
            Bindings::PyO3Ffi => "pyo3-ffi (raw FFI) bindings",
            Bindings::Cffi => "CFFI bindings",
            Bindings::UniFfi => "UniFFI bindings",
            Bindings::Bin => "Rust binary",
        }
    }
}

impl fmt::Display for Bindings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An unrecognized binding type.
#[derive(Debug, thiserror::Error)]
#[error("unknown bindings type `{0}`, expected one of {choices}", choices = Bindings::VARIANTS.join(", "))]
pub struct UnknownBindings(String);

impl std::str::FromStr for Bindings {
    type Err = UnknownBindings;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Bindings::ALL
            .into_iter()
            .find(|binding| binding.as_str() == s)
            .ok_or_else(|| UnknownBindings(s.to_owned()))
    }
}

impl Serialize for Bindings {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Bindings {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct BindingsVisitor;

        impl serde::de::Visitor<'_> for BindingsVisitor {
            type Value = Bindings;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a bindings type")
            }

            fn visit_str<E>(self, value: &str) -> Result<Bindings, E>
            where
                E: serde::de::Error,
            {
                Bindings::ALL
                    .into_iter()
                    .find(|binding| binding.as_str() == value)
                    .ok_or_else(|| E::unknown_variant(value, &Bindings::VARIANTS))
            }
        }

        deserializer.deserialize_str(BindingsVisitor)
    }
}

impl clap::ValueEnum for Bindings {
    fn value_variants<'a>() -> &'a [Self] {
        &Bindings::ALL
    }

    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        Some(clap::builder::PossibleValue::new(self.as_str()))
    }
}

#[cfg(feature = "schemars")]
impl schemars::JsonSchema for Bindings {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Bindings".into()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        "maturin::Bindings".into()
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        // Document the string form (e.g. "pyo3", "cffi") so the schema matches
        // serde Deserialize/Serialize rather than an externally-tagged object.
        // Emit one `const` per variant with a description, mirroring the house
        // style of the other documented string enums (e.g. `CargoCrateType`).
        let one_of: Vec<serde_json::Value> = Bindings::ALL
            .iter()
            .map(|binding| {
                serde_json::json!({
                    "description": binding.description(),
                    "type": "string",
                    "const": binding.as_str(),
                })
            })
            .collect();
        schemars::json_schema!({
            "description": "The kind of bindings to use.",
            "oneOf": one_of,
        })
    }
}

/// A pyproject.toml as specified in PEP 517
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "kebab-case")]
pub struct PyProjectToml {
    /// Build-related data
    pub build_system: BuildSystem,
    /// Project metadata
    pub project: Option<Project>,
    /// PEP 518: The `[tool]` table is where any tool related to your Python project, not just build
    /// tools, can have users specify configuration data as long as they use a sub-table within
    /// `[tool]`, e.g. the flit tool would store its configuration in `[tool.flit]`.
    ///
    /// We use it for `[tool.maturin]`
    pub tool: Option<Tool>,
    /// PEP 735: Dependency groups
    pub dependency_groups: Option<pyproject_toml::DependencyGroups>,
}

impl PyProjectToml {
    /// Returns the contents of a pyproject.toml with a `[build-system]` entry or an error
    ///
    /// Does no specific error handling because it's only used to check whether or not to build
    /// source distributions
    pub fn new(pyproject_file: impl AsRef<Path>) -> Result<PyProjectToml, crate::Error> {
        let path = pyproject_file.as_ref();
        Ok(Self::parse(path, &fs::read_to_string(path)?)?)
    }

    pub(crate) fn parse(path: &Path, contents: &str) -> Result<Self, ConfigError> {
        let pyproject = toml::from_str(contents).map_err(|source| {
            ConfigError::ParseToml("pyproject.toml", path.to_path_buf(), Box::new(source))
        })?;
        Ok(pyproject)
    }

    /// Returns the value of `[project.name]` in pyproject.toml
    pub fn project_name(&self) -> Option<&str> {
        self.project.as_ref().map(|project| project.name.as_str())
    }

    /// Returns the values of `[tool.maturin]` in pyproject.toml
    #[inline]
    pub fn maturin(&self) -> Option<&ToolMaturin> {
        self.tool.as_ref()?.maturin.as_ref()
    }

    /// Returns the value of `[tool.maturin.module-name]` in pyproject.toml
    pub fn module_name(&self) -> Option<&str> {
        self.maturin()?.module_name.as_deref()
    }

    /// Returns the value of `[tool.maturin.extension-layout]` in pyproject.toml
    pub fn extension_layout(&self) -> ExtensionLayout {
        self.maturin()
            .map(|maturin| maturin.extension_layout)
            .unwrap_or_default()
    }

    /// Returns the value of `[tool.maturin.include]` in pyproject.toml
    pub fn include(&self) -> Option<&[GlobPattern]> {
        self.maturin()?.include.as_ref().map(AsRef::as_ref)
    }

    /// Returns the value of `[tool.maturin.exclude]` in pyproject.toml
    pub fn exclude(&self) -> Option<&[GlobPattern]> {
        self.maturin()?.exclude.as_ref().map(AsRef::as_ref)
    }

    /// Returns the value of `[tool.maturin.bindings]` in pyproject.toml
    pub fn bindings(&self) -> Option<Bindings> {
        self.maturin()?.bindings
    }

    /// Returns the PGO training command from `[tool.maturin]`
    pub fn pgo_command(&self) -> Option<&str> {
        self.maturin().and_then(|m| m.pgo_command.as_deref())
    }

    /// Returns the PGO dependency group from `[tool.maturin]`
    pub fn pgo_dependency_group(&self) -> Option<&str> {
        self.maturin()
            .and_then(|m| m.pgo_dependency_group.as_deref())
    }

    /// Returns the value of `[tool.maturin.compatibility]` in pyproject.toml
    pub fn compatibility(&self) -> Option<CompatibilityTag> {
        self.maturin()?.compatibility
    }

    /// Returns the value of `[tool.maturin.auditwheel]` in pyproject.toml
    pub fn auditwheel(&self) -> Option<AuditWheelMode> {
        self.maturin()
            .map(|maturin| maturin.auditwheel)
            .unwrap_or_default()
    }

    /// Returns the value of `[tool.maturin.skip-auditwheel]` in pyproject.toml
    pub fn skip_auditwheel(&self) -> bool {
        self.maturin()
            .map(|maturin| maturin.skip_auditwheel)
            .unwrap_or_default()
    }

    /// Returns the value of `[tool.maturin.strip]` in pyproject.toml
    pub fn strip(&self) -> bool {
        self.maturin()
            .map(|maturin| maturin.strip)
            .unwrap_or_default()
    }

    /// Returns the value of `[tool.maturin.sdist-generator]` in pyproject.toml
    pub fn sdist_generator(&self) -> SdistGenerator {
        self.maturin()
            .map(|maturin| maturin.sdist_generator)
            .unwrap_or_default()
    }

    /// Returns the value of `[tool.maturin.python-source]` in pyproject.toml
    pub fn python_source(&self) -> Option<&Path> {
        self.maturin()
            .and_then(|maturin| maturin.python_source.as_deref())
    }

    /// Returns the value of `[tool.maturin.python-packages]` in pyproject.toml
    pub fn python_packages(&self) -> Option<&[String]> {
        self.maturin()
            .and_then(|maturin| maturin.python_packages.as_deref())
    }

    /// Returns the value of `[tool.maturin.data]` in pyproject.toml
    pub fn data(&self) -> Option<&Path> {
        self.maturin().and_then(|maturin| maturin.data.as_deref())
    }

    /// Returns the value of `[tool.maturin.targets]` in pyproject.toml
    pub fn targets(&self) -> Option<&[CargoTarget]> {
        self.maturin()
            .and_then(|maturin| maturin.targets.as_deref())
    }

    /// Returns the value of `[tool.maturin.target.<target>]` in pyproject.toml
    pub fn target_config(&self, target: &str) -> Option<&TargetConfig> {
        self.maturin()
            .and_then(|maturin| maturin.target_config.get(target))
    }

    /// Returns the value of `[tool.maturin.manifest-path]` in pyproject.toml
    pub fn manifest_path(&self) -> Option<&Path> {
        self.maturin()?.manifest_path.as_deref()
    }

    /// Returns the value of `[tool.maturin.include-import-lib]` in pyproject.toml
    pub fn include_import_lib(&self) -> bool {
        self.maturin()
            .map(|maturin| maturin.include_import_lib)
            .unwrap_or_default()
    }

    /// Returns the value of `[tool.maturin.generate-ci]` in pyproject.toml
    pub fn generate_ci(&self) -> Option<&GenerateCIConfig> {
        self.maturin()?.generate_ci.as_ref()
    }

    /// Warn about `build-system.requires` mismatching expectations.
    ///
    /// Having a pyproject.toml without a version constraint is a bad idea
    /// because at some point we'll have to do breaking changes and then source
    /// distributions would break.
    ///
    /// The second problem we check for is the current maturin version not matching the constraint.
    ///
    /// Returns false if a warning was emitted.
    pub fn warn_bad_maturin_version(&self) -> bool {
        let maturin = env!("CARGO_PKG_NAME");
        let current_major = env!("CARGO_PKG_VERSION_MAJOR").parse::<usize>().unwrap();
        let self_version = Version::from_str(env!("CARGO_PKG_VERSION")).unwrap();
        let requires_maturin = self
            .build_system
            .requires
            .iter()
            .find(|x| x.name.as_ref() == maturin);
        if let Some(requires_maturin) = requires_maturin {
            match requires_maturin.version_or_url.as_ref() {
                Some(VersionOrUrl::VersionSpecifier(version_specifier)) => {
                    if !version_specifier.contains(&self_version) {
                        eprintln!(
                            "⚠️  Warning: You specified {requires_maturin} in pyproject.toml under \
                            `build-system.requires`, but the current {maturin} version is {self_version}",
                        );
                        return false;
                    }
                }
                Some(VersionOrUrl::Url(_)) => {
                    // We can't check this
                }
                None => {
                    eprintln!(
                        "⚠️  Warning: Please use {maturin} in pyproject.toml with a version constraint, \
                        e.g. `requires = [\"{maturin}>={current}.0,<{next}.0\"]`. \
                        This will become an error.",
                        maturin = maturin,
                        current = current_major,
                        next = current_major + 1,
                    );
                    return false;
                }
            }
        }
        true
    }

    /// Having a pyproject.toml without `build-backend` set to `maturin`
    /// may result in build errors when build from source distribution
    ///
    /// Returns true if the pyproject.toml has `build-backend` set to `maturin`
    pub fn warn_missing_build_backend(&self) -> bool {
        let maturin = env!("CARGO_PKG_NAME");
        if self.build_system.build_backend.as_deref() == Some(maturin) {
            return true;
        }

        if std::env::var("MATURIN_NO_MISSING_BUILD_BACKEND_WARNING").is_ok() {
            return false;
        }

        eprintln!(
            "⚠️  Warning: `build-backend` in pyproject.toml is not set to `{maturin}`, \
                packaging tools such as pip will not use maturin to build this project."
        );
        false
    }

    /// Returns true if version information is specified correctly or no project table is present.
    pub fn has_valid_version_info(&self) -> bool {
        let Some(project) = &self.project else {
            return true;
        };
        let has_static_version = project.version.is_some();
        let has_dynamic_version = project
            .dynamic
            .as_ref()
            .is_some_and(|d| d.iter().any(|s| s == "version"));
        has_static_version != has_dynamic_version
    }

    /// Having a pyproject.toml project table with neither `version` nor `dynamic = ['version']`
    /// violates https://packaging.python.org/en/latest/specifications/pyproject-toml/#dynamic.
    ///
    /// Returns true if version information is specified correctly or no project table is present.
    pub fn warn_invalid_version_info(&self) -> bool {
        let Some(project) = &self.project else {
            return true;
        };
        let has_static_version = project.version.is_some();
        let has_dynamic_version = project
            .dynamic
            .as_ref()
            .is_some_and(|d| d.iter().any(|s| s == "version"));
        if has_static_version && has_dynamic_version {
            eprintln!(
                "⚠️  Warning: `project.dynamic` must not specify `version` when `project.version` is present in pyproject.toml"
            );
            return false;
        }
        if !has_static_version && !has_dynamic_version {
            eprintln!(
                "⚠️  Warning: `project.version` field is required in pyproject.toml unless it is present in the `project.dynamic` list"
            );
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        Bindings, CompatibilityTag, PyProjectToml,
        pyproject_toml::{
            FeatureConditionEnv, FeatureSpec, Format, Formats, GlobPattern, ToolMaturin,
        },
        test_utils::test_crate_path,
    };
    use expect_test::expect;
    use fs_err as fs;
    use indoc::indoc;
    use pretty_assertions::assert_eq;
    use std::path::Path;
    use tempfile::TempDir;

    #[test]
    fn test_parse_tool_maturin() {
        let tmp_dir = TempDir::new().unwrap();
        let pyproject_file = tmp_dir.path().join("pyproject.toml");

        fs::write(
            &pyproject_file,
            r#"[build-system]
            requires = ["maturin"]
            build-backend = "maturin"

            [tool.maturin]
            manylinux = "2010"
            python-packages = ["foo", "bar"]
            manifest-path = "Cargo.toml"
            profile = "dev"
            features = ["foo", "bar"]
            no-default-features = true
            locked = true
            rustc-args = ["-Z", "unstable-options"]

            [[tool.maturin.targets]]
            name = "pyo3_pure"
            kind = "lib"
            bindings = "pyo3"

            [tool.maturin.target."x86_64-apple-darwin"]
            macos-deployment-target = "10.12"
            "#,
        )
        .unwrap();
        let pyproject = PyProjectToml::new(pyproject_file).unwrap();
        assert_eq!(pyproject.manifest_path(), Some(Path::new("Cargo.toml")));

        let maturin = pyproject.maturin().unwrap();
        assert_eq!(maturin.profile.as_deref(), Some("dev"));
        assert_eq!(
            maturin.features,
            Some(vec![
                FeatureSpec::Plain("foo".to_string()),
                FeatureSpec::Plain("bar".to_string()),
            ])
        );
        assert!(maturin.all_features.is_none());
        assert_eq!(maturin.no_default_features, Some(true));
        assert_eq!(maturin.locked, Some(true));
        assert!(maturin.frozen.is_none());
        assert_eq!(
            maturin.rustc_args,
            Some(vec!["-Z".to_string(), "unstable-options".to_string()])
        );
        assert_eq!(
            maturin.python_packages,
            Some(vec!["foo".to_string(), "bar".to_string()])
        );
        let targets = maturin.targets.as_ref().unwrap();
        assert_eq!("pyo3_pure", targets[0].name);
        let target_config = pyproject.target_config("x86_64-apple-darwin").unwrap();
        assert_eq!(
            target_config.macos_deployment_target.as_deref(),
            Some("10.12")
        );
    }

    #[test]
    fn test_warn_missing_maturin_version() {
        let with_constraint =
            PyProjectToml::new(test_crate_path("pyo3-pure").join("pyproject.toml")).unwrap();
        assert!(with_constraint.warn_bad_maturin_version());
        let without_constraint_dir = TempDir::new().unwrap();
        let pyproject_file = without_constraint_dir.path().join("pyproject.toml");

        fs::write(
            &pyproject_file,
            r#"[build-system]
            requires = ["maturin"]
            build-backend = "maturin"

            [tool.maturin]
            manylinux = "2010"
            "#,
        )
        .unwrap();
        let without_constraint = PyProjectToml::new(pyproject_file).unwrap();
        assert!(!without_constraint.warn_bad_maturin_version());
    }

    #[test]
    fn test_warn_incorrect_maturin_version() {
        let without_constraint_dir = TempDir::new().unwrap();
        let pyproject_file = without_constraint_dir.path().join("pyproject.toml");

        fs::write(
            &pyproject_file,
            r#"[build-system]
            requires = ["maturin==0.0.1"]
            build-backend = "maturin"

            [tool.maturin]
            manylinux = "2010"
            "#,
        )
        .unwrap();
        let without_constraint = PyProjectToml::new(pyproject_file).unwrap();
        assert!(!without_constraint.warn_bad_maturin_version());
    }

    #[test]
    fn test_warn_invalid_version_info_conflict() {
        let conflict = toml::from_str::<PyProjectToml>(
            r#"[build-system]
            requires = ["maturin==1.0.0"]

            [project]
            name = "..."
            version = "1.2.3"
            dynamic = ['version']
            "#,
        )
        .unwrap();
        assert!(!conflict.warn_invalid_version_info());
    }

    #[test]
    fn test_warn_invalid_version_info_missing() {
        let missing = toml::from_str::<PyProjectToml>(
            r#"[build-system]
            requires = ["maturin==1.0.0"]

            [project]
            name = "..."
            "#,
        )
        .unwrap();
        assert!(!missing.warn_invalid_version_info());
    }

    #[test]
    fn test_warn_invalid_version_info_ok() {
        let static_ver = toml::from_str::<PyProjectToml>(
            r#"[build-system]
            requires = ["maturin==1.0.0"]

            [project]
            name = "..."
            version = "1.2.3"
            "#,
        )
        .unwrap();
        assert!(static_ver.warn_invalid_version_info());
        let dynamic_ver = toml::from_str::<PyProjectToml>(
            r#"[build-system]
            requires = ["maturin==1.0.0"]

            [project]
            name = "..."
            dynamic = ['version']
            "#,
        )
        .unwrap();
        assert!(dynamic_ver.warn_invalid_version_info());
    }

    #[test]
    fn deserialize_include_exclude() {
        let single = r#"include = ["single"]"#;
        assert_eq!(
            toml::from_str::<ToolMaturin>(single).unwrap().include,
            Some(vec![GlobPattern::Path("single".to_string())])
        );

        let multiple = r#"include = ["one", "two"]"#;
        assert_eq!(
            toml::from_str::<ToolMaturin>(multiple).unwrap().include,
            Some(vec![
                GlobPattern::Path("one".to_string()),
                GlobPattern::Path("two".to_string())
            ])
        );

        let single_format = r#"include = [{path = "path", format="sdist"}]"#;
        assert_eq!(
            toml::from_str::<ToolMaturin>(single_format)
                .unwrap()
                .include,
            Some(vec![GlobPattern::WithFormat {
                path: "path".to_string(),
                format: Formats::Single(Format::Sdist)
            },])
        );

        let multiple_formats = r#"include = [{path = "path", format=["sdist", "wheel"]}]"#;
        assert_eq!(
            toml::from_str::<ToolMaturin>(multiple_formats)
                .unwrap()
                .include,
            Some(vec![GlobPattern::WithFormat {
                path: "path".to_string(),
                format: Formats::Multiple(vec![Format::Sdist, Format::Wheel])
            },])
        );

        let mixed = r#"include = ["one", {path = "two", format="sdist"}, {path = "three", format=["sdist", "wheel"]}]"#;
        assert_eq!(
            toml::from_str::<ToolMaturin>(mixed).unwrap().include,
            Some(vec![
                GlobPattern::Path("one".to_string()),
                GlobPattern::WithFormat {
                    path: "two".to_string(),
                    format: Formats::Single(Format::Sdist),
                },
                GlobPattern::WithFormat {
                    path: "three".to_string(),
                    format: Formats::Multiple(vec![Format::Sdist, Format::Wheel])
                }
            ])
        );
    }

    #[test]
    fn test_gh_1615() {
        let source = indoc!(
            r#"[build-system]
            requires = [ "maturin>=0.14", "numpy", "wheel", "patchelf",]
            build-backend = "maturin"

            [project]
            name = "..."
            license-files = [ "license.txt",]
            requires-python = ">=3.8"
            requires-dist = [ "maturin>=0.14", "...",]
            dependencies = [ "packaging", "...",]
            zip-safe = false
            version = "..."
            readme = "..."
            description = "..."
            classifiers = [ "...",]
        "#
        );
        let temp_dir = TempDir::new().unwrap();
        let pyproject_toml = temp_dir.path().join("pyproject.toml");
        fs::write(&pyproject_toml, source).unwrap();
        let outer_error = PyProjectToml::new(&pyproject_toml).unwrap_err();
        let inner_error = outer_error.source().unwrap();

        let expected = expect![[r#"
            TOML parse error at line 10, column 16
               |
            10 | dependencies = [ "packaging", "...",]
               |                ^^^^^^^^^^^^^^^^^^^^^^
            URL requirement must be preceded by a package name. Add the name of the package before the URL (e.g., `package_name @ /path/to/file`).
            ...
            ^^^
        "#]];
        expected.assert_eq(&inner_error.to_string());
    }

    #[test]
    fn test_resolve_conditional_features() {
        let specs = vec![
            FeatureSpec::Conditional {
                feature: "pyo3/abi3-py311".to_string(),
                python_version: Some(">=3.11".parse().unwrap()),
                python_implementation: None,
            },
            FeatureSpec::Conditional {
                feature: "pyo3/abi3-py38".to_string(),
                python_version: Some("<3.11".parse().unwrap()),
                python_implementation: None,
            },
            FeatureSpec::Conditional {
                feature: "fast-buffer".to_string(),
                python_version: Some(">=3.11".parse().unwrap()),
                python_implementation: None,
            },
        ];
        let (_plain, conditional) = FeatureSpec::split(specs);

        let cpython = |major, minor| FeatureConditionEnv {
            major,
            minor,
            implementation_name: "cpython",
        };

        // Python 3.12 should match >=3.11
        let resolved = FeatureSpec::resolve_conditional(&conditional, &cpython(3, 12));
        assert_eq!(resolved, vec!["pyo3/abi3-py311", "fast-buffer"]);

        // Python 3.11 should match >=3.11
        let resolved = FeatureSpec::resolve_conditional(&conditional, &cpython(3, 11));
        assert_eq!(resolved, vec!["pyo3/abi3-py311", "fast-buffer"]);

        // Python 3.9 should match <3.11
        let resolved = FeatureSpec::resolve_conditional(&conditional, &cpython(3, 9));
        assert_eq!(resolved, vec!["pyo3/abi3-py38"]);

        // Python 3.8 should match <3.11
        let resolved = FeatureSpec::resolve_conditional(&conditional, &cpython(3, 8));
        assert_eq!(resolved, vec!["pyo3/abi3-py38"]);
    }

    #[test]
    fn test_resolve_conditional_features_with_implementation() {
        let specs = vec![
            FeatureSpec::Conditional {
                feature: "pyo3/abi3-py311".to_string(),
                python_version: Some(">=3.11".parse().unwrap()),
                python_implementation: Some("cpython".to_string()),
            },
            FeatureSpec::Conditional {
                feature: "pypy-compat".to_string(),
                python_version: None,
                python_implementation: Some("pypy".to_string()),
            },
            FeatureSpec::Conditional {
                feature: "always-conditional".to_string(),
                python_version: Some(">=3.10".parse().unwrap()),
                python_implementation: None,
            },
        ];
        let (_plain, conditional) = FeatureSpec::split(specs);

        let env = |major, minor, impl_name| FeatureConditionEnv {
            major,
            minor,
            implementation_name: impl_name,
        };

        // CPython 3.12 should match abi3 and always-conditional
        let resolved = FeatureSpec::resolve_conditional(&conditional, &env(3, 12, "cpython"));
        assert_eq!(resolved, vec!["pyo3/abi3-py311", "always-conditional"]);

        // PyPy 3.10 should match pypy-compat and always-conditional
        let resolved = FeatureSpec::resolve_conditional(&conditional, &env(3, 10, "pypy"));
        assert_eq!(resolved, vec!["pypy-compat", "always-conditional"]);

        // CPython 3.10 should only match always-conditional (not abi3 due to version)
        let resolved = FeatureSpec::resolve_conditional(&conditional, &env(3, 10, "cpython"));
        assert_eq!(resolved, vec!["always-conditional"]);

        // PyPy 3.9 should only match pypy-compat (version too low for always-conditional)
        let resolved = FeatureSpec::resolve_conditional(&conditional, &env(3, 9, "pypy"));
        assert_eq!(resolved, vec!["pypy-compat"]);
    }

    #[test]
    fn test_feature_spec_deserialize_mixed() {
        let toml_str = r#"
            features = [
                "plain-feature",
                { feature = "pyo3/abi3-py311", python-version = ">=3.11" },
            ]
        "#;
        let maturin: ToolMaturin = toml::from_str(toml_str).unwrap();
        assert_eq!(
            maturin.features,
            Some(vec![
                FeatureSpec::Plain("plain-feature".to_string()),
                FeatureSpec::Conditional {
                    feature: "pyo3/abi3-py311".to_string(),
                    python_version: Some(">=3.11".parse().unwrap()),
                    python_implementation: None,
                },
            ])
        );
    }

    #[test]
    fn test_compatibility_pypi_deserializes() {
        let toml_str = r#"
            compatibility = "pypi"
        "#;
        let maturin: ToolMaturin = toml::from_str(toml_str).unwrap();
        assert_eq!(maturin.compatibility, Some(CompatibilityTag::Pypi));
    }

    #[test]
    fn test_bindings_deserializes_every_spelling() {
        for binding in Bindings::ALL {
            let toml_str = format!("bindings = {:?}\n", binding.as_str());
            let maturin: ToolMaturin = toml::from_str(&toml_str).unwrap();
            assert_eq!(maturin.bindings, Some(binding));
        }

        // Omitting `bindings` keeps auto-detection (None).
        let maturin: ToolMaturin = toml::from_str("").unwrap();
        assert_eq!(maturin.bindings, None);
    }

    #[test]
    fn test_bindings_rejects_unknown() {
        let err = toml::from_str::<ToolMaturin>("bindings = \"foo\"\n").unwrap_err();
        // serde's default unknown-variant message names every accepted spelling.
        assert!(
            err.to_string().contains(
                "unknown variant `foo`, expected one of `pyo3`, `pyo3-ffi`, `cffi`, `uniffi`, `bin`"
            ),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_feature_spec_deserialize_with_implementation() {
        let toml_str = r#"
            features = [
                { feature = "pyo3/abi3-py311", python-version = ">=3.11", python-implementation = "cpython" },
                { feature = "pypy-compat", python-implementation = "pypy" },
            ]
        "#;
        let maturin: ToolMaturin = toml::from_str(toml_str).unwrap();
        assert_eq!(
            maturin.features,
            Some(vec![
                FeatureSpec::Conditional {
                    feature: "pyo3/abi3-py311".to_string(),
                    python_version: Some(">=3.11".parse().unwrap()),
                    python_implementation: Some("cpython".to_string()),
                },
                FeatureSpec::Conditional {
                    feature: "pypy-compat".to_string(),
                    python_version: None,
                    python_implementation: Some("pypy".to_string()),
                },
            ])
        );
    }

    #[test]
    fn test_feature_spec_deserialize_invalid_specifier() {
        let toml_str = r#"
            features = [
                { feature = "foo", python-version = "not-a-version" },
            ]
        "#;
        let result: Result<ToolMaturin, _> = toml::from_str(toml_str);
        assert!(result.is_err());
    }

    #[test]
    fn test_generate_ci_config_deserialization() {
        let toml_str = r#"
            [generate-ci.github]
            pytest = true
            zig = true
            skip-attestation = false

            [generate-ci.github.linux]
            runner = "ubuntu-22.04"
            manylinux = "2_28"
            targets = ["x86_64", "aarch64"]

            [generate-ci.github.macos]
            targets = ["aarch64"]
        "#;
        let maturin: ToolMaturin = toml::from_str(toml_str).unwrap();
        let ci = maturin.generate_ci.unwrap();
        let gh = ci.github.unwrap();
        assert_eq!(gh.pytest, Some(true));
        assert_eq!(gh.zig, Some(true));
        assert_eq!(gh.skip_attestation, Some(false));
        let linux = gh.linux.unwrap();
        assert_eq!(linux.overrides.runner, Some("ubuntu-22.04".to_string()));
        assert_eq!(linux.overrides.manylinux, Some("2_28".to_string()));
        assert_eq!(
            linux.targets,
            Some(vec!["x86_64".to_string(), "aarch64".to_string()])
        );
        let macos = gh.macos.unwrap();
        assert_eq!(macos.targets, Some(vec!["aarch64".to_string()]));
        assert!(gh.windows.is_none());
    }

    #[test]
    fn test_generate_ci_config_detailed_targets() {
        let toml_str = r#"
            [[generate-ci.github.linux.target]]
            arch = "x86_64"
            manylinux = "2_28"

            [[generate-ci.github.linux.target]]
            arch = "aarch64"
            runner = "self-hosted-arm64"
            manylinux = "2_17"
            before-script-linux = "yum install -y openssl-devel"
        "#;
        let maturin: ToolMaturin = toml::from_str(toml_str).unwrap();
        let ci = maturin.generate_ci.unwrap();
        let gh = ci.github.unwrap();
        let linux = gh.linux.unwrap();
        assert!(linux.targets.is_none());
        let detailed = linux.target.unwrap();
        assert_eq!(detailed.len(), 2);
        assert_eq!(detailed[0].arch, "x86_64");
        assert_eq!(detailed[0].overrides.manylinux, Some("2_28".to_string()));
        assert_eq!(detailed[1].arch, "aarch64");
        assert_eq!(
            detailed[1].overrides.runner,
            Some("self-hosted-arm64".to_string())
        );
        assert_eq!(
            detailed[1].overrides.before_script_linux,
            Some("yum install -y openssl-devel".to_string())
        );
    }

    #[test]
    fn test_pgo_command() {
        let tmp_dir = TempDir::new().unwrap();
        let pyproject_file = tmp_dir.path().join("pyproject.toml");

        fs::write(
            &pyproject_file,
            r#"[build-system]
            requires = ["maturin"]
            build-backend = "maturin"

            [tool.maturin]
            pgo-command = "python -m pytest tests/benchmarks"
            pgo-dependency-group = "testing-extra"
            "#,
        )
        .unwrap();
        let pyproject = PyProjectToml::new(pyproject_file).unwrap();
        assert_eq!(
            pyproject.pgo_command(),
            Some("python -m pytest tests/benchmarks")
        );
        assert_eq!(pyproject.pgo_dependency_group(), Some("testing-extra"));
    }

    #[test]
    fn test_pgo_command_absent() {
        let tmp_dir = TempDir::new().unwrap();
        let pyproject_file = tmp_dir.path().join("pyproject.toml");

        fs::write(
            &pyproject_file,
            r#"[build-system]
            requires = ["maturin"]
            build-backend = "maturin"

            [tool.maturin]
            manylinux = "2010"
            "#,
        )
        .unwrap();
        let pyproject = PyProjectToml::new(pyproject_file).unwrap();
        assert_eq!(pyproject.pgo_command(), None);
        assert_eq!(pyproject.pgo_dependency_group(), None);
    }
}
