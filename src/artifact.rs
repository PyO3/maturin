//! Built Rust artifact descriptors shared between compilation, wheel repair,
//! and binding generation.

use cargo_metadata::CrateType;
use std::path::PathBuf;

/// Crate types excluding `bin`, `cdylib`, and `proc-macro`.
pub(crate) const LIB_CRATE_TYPES: [CrateType; 4] = [
    CrateType::Lib,
    CrateType::DyLib,
    CrateType::RLib,
    CrateType::StaticLib,
];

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
/// build completes — so staging, copy-back, and finalization dispatch on a
/// typed state instead of inferring staging mode from `cargo_output.exists()`.
#[derive(Debug, Clone)]
pub enum CargoOutputState {
    /// The artifact has not been staged: it is still at its original
    /// cargo output path. Initial state set by every `BuildArtifact`
    /// constructor.
    NotStaged,
    /// Staging renamed the artifact away from cargo's path; the
    /// cargo output path is currently empty and finalize must rename
    /// the staged file back to it.
    Renamed {
        /// The cargo output path the staged artifact must be returned to.
        cargo_output: PathBuf,
    },
    /// Staging reflinked/copied to staging because rename hit
    /// `ErrorKind::CrossesDevices`; the cargo output path still holds
    /// the unpatched original. Finalize just drops the staged duplicate.
    Mirrored {
        /// The cargo output path that already holds the unpatched bytes.
        cargo_output: PathBuf,
    },
    /// Copy-back has restored unpatched bytes at the cargo output path and
    /// the staged artifact is about to be (or has been) rewritten in place by
    /// the platform repairer. Finalize must NOT touch the cargo output path
    /// on this artifact — see #2969.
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
    /// output path. Initially `NotStaged`; transitioned during staging,
    /// copy-back, and finalization.
    pub(crate) staging: CargoOutputState,
}
