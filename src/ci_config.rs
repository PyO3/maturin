//! Configuration structs for `[tool.maturin.generate-ci]` in `pyproject.toml`.

use serde::{Deserialize, Serialize};

/// The `[tool.maturin.generate-ci]` section
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct GenerateCIConfig {
    /// GitHub Actions configuration
    pub github: Option<GitHubCIConfig>,
}

/// The `[tool.maturin.generate-ci.github]` section
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct GitHubCIConfig {
    /// Enable pytest
    pub pytest: Option<bool>,
    /// Use zig for cross compilation
    pub zig: Option<bool>,
    /// Skip artifact attestation
    pub skip_attestation: Option<bool>,
    /// Use PyPI trusted publishing (OpenID Connect) instead of an API token
    pub trusted_publishing: Option<bool>,
    /// Name of the GitHub Actions environment to use for the release job
    /// (typically used together with `trusted-publishing = true`)
    pub publishing_environment: Option<String>,
    /// Extra arguments to pass to maturin (applies to all platforms)
    pub args: Option<String>,
    /// Linux (manylinux) platform configuration
    pub linux: Option<PlatformCIConfig>,
    /// Musllinux platform configuration
    pub musllinux: Option<PlatformCIConfig>,
    /// Windows platform configuration
    pub windows: Option<PlatformCIConfig>,
    /// macOS platform configuration
    pub macos: Option<PlatformCIConfig>,
    /// Emscripten platform configuration
    pub emscripten: Option<PlatformCIConfig>,
    /// Android platform configuration
    pub android: Option<PlatformCIConfig>,
}

/// Shared CI configuration overrides used by both platform-level and
/// per-target CI configuration.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct CIConfigOverrides {
    /// Runner override
    pub runner: Option<String>,
    /// Manylinux version (e.g. "auto", "2_28", "musllinux_1_2")
    pub manylinux: Option<String>,
    /// Container image to use
    pub container: Option<String>,
    /// Docker options
    pub docker_options: Option<String>,
    /// Rust toolchain (e.g. "nightly", "stable")
    pub rust_toolchain: Option<String>,
    /// Rustup components to install
    pub rustup_components: Option<String>,
    /// Script to run before build on Linux
    pub before_script_linux: Option<String>,
    /// Extra arguments to pass to maturin
    pub args: Option<String>,
}

/// Per-platform CI configuration
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct PlatformCIConfig {
    /// Simple list of target architectures (mutually exclusive with `target`)
    pub targets: Option<Vec<String>>,
    /// Detailed per-target configuration (mutually exclusive with `targets`)
    pub target: Option<Vec<TargetCIConfig>>,
    /// Targets built on extra runners, appended to the default, `targets` or
    /// `target` list (e.g. a riscv64 target on a native RISC-V runner)
    pub extra_runner: Option<Vec<TargetCIConfig>>,
    /// Platform-level overrides
    #[serde(flatten)]
    pub overrides: CIConfigOverrides,
}

/// Per-target CI configuration within a platform
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct TargetCIConfig {
    /// Target architecture (e.g. "x86_64", "aarch64")
    pub arch: String,
    /// Per-target overrides
    #[serde(flatten)]
    pub overrides: CIConfigOverrides,
}
