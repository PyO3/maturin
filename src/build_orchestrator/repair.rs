use crate::artifact::{BuildArtifact, CargoOutputState};
#[cfg(feature = "auditwheel")]
use crate::auditwheel::MacOSRepairer;
#[cfg(feature = "sbom")]
use crate::auditwheel::get_sysroot_path;
use crate::auditwheel::{
    AuditResult, AuditedArtifact, ElfRepairer, PatchKind, WheelRepairer, WindowsRepairer,
    log_grafted_libs, prepare_grafted_libs,
};
use crate::module_writer::WheelWriter;
use crate::target::{AuditWheelMode, PlatformTag};
use crate::{BridgeModel, PythonInterpreter, Target, VirtualWriter};
use anyhow::{Context, Result, bail};
use fs_err as fs;
use normpath::PathExt;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use super::BuildOrchestrator;

impl BuildOrchestrator<'_> {
    /// Create the appropriate platform-specific wheel repairer.
    fn make_repairer(
        &self,
        platform_tag: &[PlatformTag],
        python_interpreter: Option<&PythonInterpreter>,
    ) -> Option<Box<dyn WheelRepairer>> {
        let project = &self.context.project;
        if project.target.is_linux() {
            let mut musllinux: Vec<_> = platform_tag
                .iter()
                .filter(|tag| tag.is_musllinux())
                .copied()
                .collect();
            musllinux.sort();
            let mut others: Vec<_> = platform_tag
                .iter()
                .filter(|tag| !tag.is_musllinux())
                .copied()
                .collect();
            others.sort();

            let allow_linking_libpython = project.bridge().is_bin();

            let effective_tag = if project.bridge().is_bin() && !musllinux.is_empty() {
                Some(musllinux[0])
            } else {
                others.first().or_else(|| musllinux.first()).copied()
            };

            Some(Box::new(ElfRepairer {
                platform_tag: effective_tag,
                target: project.target.clone(),
                manifest_path: project.manifest_path.clone(),
                allow_linking_libpython,
            }))
        } else if project.target.is_macos() {
            #[cfg(feature = "auditwheel")]
            {
                Some(Box::new(MacOSRepairer {
                    target: project.target.clone(),
                }))
            }
            #[cfg(not(feature = "auditwheel"))]
            {
                None
            }
        } else if project.target.is_windows() {
            let is_pypy = python_interpreter
                .map(|p| p.interpreter_kind.is_pypy())
                .unwrap_or(false);
            Some(Box::new(WindowsRepairer { is_pypy }))
        } else {
            None
        }
    }

    pub(crate) fn auditwheel(
        &self,
        artifact: &BuildArtifact,
        platform_tag: &[PlatformTag],
        python_interpreter: Option<&PythonInterpreter>,
    ) -> Result<AuditResult> {
        if matches!(self.context.platform.auditwheel, AuditWheelMode::Skip) {
            return Ok(AuditResult::empty());
        }

        if should_skip_auditwheel_for_non_portable_interpreter(
            &self.context.project.target,
            platform_tag,
            python_interpreter,
        ) {
            let python_interpreter = python_interpreter.expect("checked above");
            crate::ui::status!(
                "🐍 Skipping auditwheel because {python_interpreter} does not support manylinux/musllinux wheels"
            );
            return Ok(AuditResult::empty());
        }

        let repairer = match self.make_repairer(platform_tag, python_interpreter) {
            Some(r) => r,
            None => return Ok(AuditResult::empty()),
        };

        let ld_paths: Vec<PathBuf> = artifact.linked_paths.iter().map(PathBuf::from).collect();
        repairer.audit(artifact, ld_paths)
    }

    /// Patch the audited artifacts to bundle their external shared library
    /// dependencies into the wheel.
    ///
    /// Before any in-place patching runs, [`copy_back_cargo_outputs`]
    /// reflinks/copies a clean copy of every artifact that the upcoming
    /// [`WheelRepairer::patch`] call will rewrite back to its cargo output
    /// path and transitions its [`CargoOutputState`] to `Patched`, so
    /// [`finalize_staged_artifacts`] knows not to overwrite the unpatched
    /// bytes with the patched ones (see #2969 / #3111). Artifacts that
    /// will not be patched keep their `Renamed` / `Mirrored` state and
    /// get the cheap rename-back in finalize as usual.
    pub(crate) fn add_external_libs(
        &self,
        writer: &mut VirtualWriter<WheelWriter>,
        audited: &mut [AuditedArtifact],
        use_shim: bool,
        python_interpreter: Option<&PythonInterpreter>,
    ) -> Result<()> {
        let project = &self.context.project;
        let platform = &self.context.platform;
        let active_interpreter =
            python_interpreter.or_else(|| self.context.python.interpreter.first());
        if project.editable {
            if let Some(repairer) = self.make_repairer(&platform.platform_tag, active_interpreter) {
                let kind = PatchKind::Editable;
                let will_patch = repairer.patch_required(audited, &kind);
                copy_back_cargo_outputs(audited, &will_patch)?;
                return repairer.patch(audited, &kind);
            }
            return Ok(());
        }
        if audited.iter().all(|a| a.external_libs.is_empty()) {
            return Ok(());
        }

        // Log which libraries need to be copied and which artifacts require them
        // before calling patchelf, so users can see this even if patchelf is missing.
        crate::ui::status!("🔗 External shared libraries to be copied into the wheel:");
        for aa in audited.iter() {
            if aa.external_libs.is_empty() {
                continue;
            }
            crate::ui::status!("  {} requires:", aa.artifact.path.display());
            for lib in &aa.external_libs {
                if let Some(path) = lib.realpath.as_ref() {
                    crate::ui::status!("    {} => {}", lib.name, path.display());
                } else {
                    crate::ui::status!("    {} => not found", lib.name);
                }
            }
        }

        match platform.auditwheel {
            AuditWheelMode::Warn => {
                crate::ui::warning!(
                    "⚠️  Warning: Your library requires copying the above external libraries. \
                     Re-run with `--auditwheel=repair` to copy them into the wheel."
                );
                // Warn mode does not modify the artifact.
                return Ok(());
            }
            AuditWheelMode::Check => {
                bail!(
                    "Your library requires copying the above external libraries. \
                     Re-run with `--auditwheel=repair` to copy them."
                );
            }
            _ => {}
        }

        let repairer = self
            .make_repairer(&platform.platform_tag, active_interpreter)
            .context("No wheel repairer available for this platform")?;

        // For bin bindings with external deps (shim mode), the real binary
        // lives in {dist_name}.scripts/ in platlib rather than .data/scripts/.
        // This gives us a predictable relative path to the bundled libs directory.
        let artifact_dir = if use_shim {
            project.metadata24.get_scripts_platlib_dir()
        } else {
            project.project_layout.artifact_dir(matches!(
                project.bridge(),
                BridgeModel::Cffi | BridgeModel::UniFfi
            ))
        };

        // Put external libs in `${distribution_name}.libs` (or `.dylibs` on macOS).
        // See https://github.com/pypa/auditwheel/issues/89.
        // Exception: on Windows, a top-level PyO3 extension has no `__init__.py`
        // to patch with `os.add_dll_directory()`. Place the bundled DLLs directly
        // alongside the `.pyd` at the wheel root so Windows'
        // `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR` finds them on `import`, and prefix
        // each filename with the distribution name so two packages bundling the
        // same DLL never collide on uninstall.
        let dist_name = project.metadata24.get_distribution_escaped();
        let place_windows_dlls_at_root = places_windows_dlls_at_root(
            &project.target,
            project.bridge(),
            use_shim,
            &project.project_layout.placement,
        );
        let (libs_dir, dll_name_prefix) =
            repair_libs_target(repairer.as_ref(), &dist_name, place_windows_dlls_at_root);

        // Merge arch_requirements from all audited artifacts (universal2 only).
        // Each artifact may have analyzed different architecture slices.
        let merged_arch_requirements: HashMap<PathBuf, HashSet<String>> = {
            let mut merged: HashMap<PathBuf, HashSet<String>> = HashMap::new();
            for aa in audited.iter() {
                for (realpath, archs) in &aa.arch_requirements {
                    merged
                        .entry(realpath.clone())
                        .or_default()
                        .extend(archs.iter().cloned());
                }
            }
            merged
        };
        let arch_requirements = if merged_arch_requirements.is_empty() {
            None
        } else {
            Some(&merged_arch_requirements)
        };

        let temp_dir = writer.temp_dir()?;
        let (grafted, libs_copied) =
            prepare_grafted_libs(audited, temp_dir.path(), arch_requirements, dll_name_prefix)?;
        // Reflink/copy a clean unpatched copy of every artifact that the
        // upcoming `repairer.patch` call will rewrite back to its cargo
        // output path before any bytes are touched, then transition its
        // staging state to `Patched` so finalize doesn't try to overwrite
        // with the patched bytes — see #2969.
        let kind = PatchKind::Repair {
            grafted: &grafted,
            libs_dir: &libs_dir,
            artifact_dir: &artifact_dir,
        };
        let will_patch = repairer.patch_required(audited, &kind);
        copy_back_cargo_outputs(audited, &will_patch)?;
        repairer.patch(audited, &kind)?;

        // Add grafted libraries to the wheel
        for lib in &grafted {
            writer.add_file_force(libs_dir.join(&lib.new_name), &lib.dest_path, true)?;
        }

        log_grafted_libs(&libs_copied, &libs_dir);

        // Apply __init__.py patch for runtime DLL discovery (Windows only).
        // The patch registers the .libs/ directory via os.add_dll_directory().
        // Skip when no libraries were actually grafted (nothing to discover),
        // for bin bridge wheels (no package __init__.py to patch), and
        // root-level artifacts.
        let depth = artifact_dir.components().count();
        if !grafted.is_empty() && depth > 0 && !project.bridge().is_bin() {
            let libs_dir_name = libs_dir.to_string_lossy().into_owned();
            if let Some(patch) = repairer.init_py_patch(&libs_dir_name, depth) {
                let init_py_path = artifact_dir.join("__init__.py");
                writer.prepend_to(init_py_path, patch.into_bytes())?;
            }
        }

        // Generate auditwheel SBOM for the grafted libraries.
        // This mirrors Python auditwheel's behaviour of writing a CycloneDX
        // SBOM to <dist-info>/sboms/auditwheel.cdx.json that records which OS
        // packages provided the grafted shared libraries.
        #[cfg(feature = "sbom")]
        {
            let auditwheel_sbom_enabled = self.context.artifact.sbom.auditwheel.unwrap_or(true);
            if auditwheel_sbom_enabled {
                // Obtain the sysroot so whichprovides can strip cross-compilation
                // prefixes when querying the host package manager.
                let sysroot =
                    get_sysroot_path(&project.target).unwrap_or_else(|_| PathBuf::from("/"));
                let mut grafted_paths: Vec<PathBuf> = libs_copied.into_iter().collect();
                grafted_paths.sort();
                if let Some(sbom_json) = crate::auditwheel::sbom::create_auditwheel_sbom(
                    &project.metadata24.name,
                    &project.metadata24.version.to_string(),
                    &grafted_paths,
                    &sysroot,
                ) {
                    let sbom_path = project
                        .metadata24
                        .get_dist_info_dir()
                        .join("sboms/auditwheel.cdx.json");
                    writer.add_bytes_force(&sbom_path, None, sbom_json, false)?;
                }
            }
        }

        Ok(())
    }

    /// Stage an artifact into a private directory so that:
    /// 1. `warn_missing_py_init` can safely mmap the file without risk of
    ///    concurrent modification by cargo / rust-analyzer.
    /// 2. Auditwheel repair can modify it in-place without altering the
    ///    original cargo build output (see #2969 / #2680).
    ///
    /// On the same filesystem `fs::rename` is atomic and the cargo output
    /// path becomes empty until [`finalize_staged_artifacts`] renames it
    /// back. On cross-device the file is reflinked/copied into staging and
    /// the original is left in place — finalize then just drops the staged
    /// duplicate, avoiding the second full copy that the previous
    /// implementation performed.
    ///
    /// The post-stage state is recorded on the artifact as a
    /// [`CargoOutputState`] (`Renamed` / `Mirrored`) so it can be restored
    /// either by [`finalize_staged_artifacts`] (cheap rename or duplicate
    /// drop, when no patching happened) or transitioned to `Patched` by
    /// [`copy_back_cargo_outputs`] (which puts a clean unpatched copy at
    /// the cargo output path before the repairer rewrites bytes in place
    /// — see #2969 / #3111).
    ///
    /// **Build errors before finalize:** if the build errors after
    /// `stage_artifact` but before [`finalize_staged_artifacts`] runs, the
    /// staged artifact stays in `target/maturin/`. The wheel is the
    /// deliverable so this is not a correctness bug, and on the next
    /// compile cargo will write a fresh artifact at the cargo output path.
    pub(crate) fn stage_artifact(&self, artifact: &mut BuildArtifact) -> Result<()> {
        let maturin_build =
            crate::compile::ensure_target_maturin_dir(&self.context.project.target_dir)?;
        let cargo_output = artifact.path.clone();
        let (staged_path, staging) = stage_file(&cargo_output, &maturin_build)?;
        artifact.path = staged_path;
        artifact.staging = staging;
        Ok(())
    }
}

/// Place a copy of `artifact_path` into `staging_dir` and return the new
/// normalized path along with the [`CargoOutputState`] describing how the
/// move was performed.
///
/// Same-filesystem fast path (returns [`CargoOutputState::Renamed`]):
/// `fs::rename` atomically moves the file (and overwrites any stale
/// leftover from a previous build on both Unix and Windows); the cargo
/// output path is empty until [`finalize_staged_artifacts`] renames it
/// back.
///
/// Cross-device fallback (returns [`CargoOutputState::Mirrored`]):
/// reflink/copy into staging and **leave the original at the cargo output
/// path**; finalize will see the typed `Mirrored` state and drop the
/// staged duplicate, so the bytes are only copied once. The pre-clean is
/// needed here because `reflink_copy::reflink` refuses to overwrite on
/// some platforms.
///
/// Only `ErrorKind::CrossesDevices` triggers the fallback — every other
/// rename error (permission denied, I/O failure, etc.) is surfaced
/// instead of being silently masked by the copy path.
fn stage_file(artifact_path: &Path, staging_dir: &Path) -> Result<(PathBuf, CargoOutputState)> {
    let new_path = staging_dir.join(artifact_path.file_name().unwrap());
    // Break stale hardlinks before rename. If `new_path` and `artifact_path`
    // already name the same inode, Unix `rename` succeeds as a no-op and the
    // later copy-back can end up copying the file onto itself.
    let _ = fs::remove_file(&new_path);
    let staging = match fs::rename(artifact_path, &new_path) {
        Ok(()) => CargoOutputState::Renamed {
            cargo_output: artifact_path.to_path_buf(),
        },
        Err(err) if err.kind() == io::ErrorKind::CrossesDevices => {
            // Cross-device: copy into staging and leave the original alone.
            reflink_or_copy(artifact_path, &new_path)?;
            CargoOutputState::Mirrored {
                cargo_output: artifact_path.to_path_buf(),
            }
        }
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "Failed to stage {} -> {}",
                    artifact_path.display(),
                    new_path.display(),
                )
            });
        }
    };
    Ok((new_path.normalize()?.into_path_buf(), staging))
}

/// Copy the clean unpatched bytes back to every artifact's cargo output
/// path **before** the platform-specific repairer rewrites bytes in place,
/// then transition the artifact's [`CargoOutputState`] to `Patched` so
/// [`finalize_staged_artifacts`] doesn't try to overwrite the unpatched
/// bytes with the patched ones.
///
/// `will_patch[i] == false` artifacts are left alone — they keep their
/// `Renamed` / `Mirrored` state and get the cheap rename-back (or
/// duplicate drop) in finalize.
///
/// For artifacts marked `will_patch[i] == true`:
///
/// - **Mirrored** ([`stage_file`] was cross-device): the cargo output
///   path already holds the unpatched original, so we only flip the
///   state — no I/O needed.
/// - **Renamed** ([`stage_file`] used `fs::rename`): rename the staged
///   artifact back to the cargo output path first, restoring the
///   original inode. Cargo hard-links a cdylib's `deps/` copy (and a
///   binary's hash-suffixed `deps/` copy) to the uplifted artifact, so
///   any such twin keeps clean bytes automatically, no matter where
///   cargo keeps its build copy (#3359). Then reflink/copy the restored
///   original to the staging path — the repairer patches that unlinked
///   copy in place. This is one rename plus one reflink (O(1) on
///   apfs/btrfs/xfs/refs, a real copy on ext4) per patched artifact,
///   scoped only to artifacts that genuinely need patching.
/// - **NotStaged** / **Patched**: no-op. `NotStaged` shouldn't happen on
///   an audited artifact (we always stage before auditing) but we
///   degrade gracefully; `Patched` means a previous call already did
///   the work.
fn copy_back_cargo_outputs(audited: &mut [AuditedArtifact], will_patch: &[bool]) -> Result<()> {
    for (aa, &will_patch) in audited.iter_mut().zip(will_patch) {
        if !will_patch {
            continue;
        }
        match &aa.artifact.staging {
            CargoOutputState::Renamed { cargo_output } => {
                let cargo_output = cargo_output.clone();
                // Put cargo's original inode back before patching. Hard-linked
                // twins cargo created (`deps/` copies) stay attached to it.
                let _ = fs::remove_file(&cargo_output);
                fs::rename(&aa.artifact.path, &cargo_output).with_context(|| {
                    format!(
                        "Failed to restore original cargo output {} from staged artifact {}",
                        cargo_output.display(),
                        aa.artifact.path.display(),
                    )
                })?;
                reflink_or_copy(&cargo_output, &aa.artifact.path).with_context(|| {
                    format!(
                        "Failed to create repair copy of cargo output {} at {}",
                        cargo_output.display(),
                        aa.artifact.path.display(),
                    )
                })?;
                tracing::debug!(
                    "copy_back_cargo_outputs: restored cargo output {} and staged a clean copy for patching",
                    cargo_output.display()
                );
                aa.artifact.staging = CargoOutputState::Patched;
            }
            CargoOutputState::Mirrored { cargo_output } => {
                tracing::debug!(
                    "copy_back_cargo_outputs: {} already holds unpatched original (cross-device staging), no-op",
                    cargo_output.display()
                );
                aa.artifact.staging = CargoOutputState::Patched;
            }
            CargoOutputState::NotStaged | CargoOutputState::Patched => {}
        }
    }
    Ok(())
}

/// Restore staged artifacts to their cargo output paths after a successful
/// wheel write.
///
/// Dispatches on the artifact's [`CargoOutputState`] (set deterministically
/// by [`stage_file`] / [`copy_back_cargo_outputs`]) so the staging mode is
/// never re-inferred from `cargo_output.exists()`:
///
/// - `NotStaged`: no staging happened, nothing to do.
/// - `Renamed { cargo_output }`: rename the staged file back to
///   `cargo_output`. If rename fails (extremely rare — e.g. `target/`
///   was relocated to a different mount point mid-build), fall back to
///   reflink+remove.
/// - `Mirrored { cargo_output }`: `cargo_output` already holds the
///   unpatched original from the cross-device branch of `stage_file`;
///   drop the staged duplicate.
/// - `Patched`: [`copy_back_cargo_outputs`] already restored unpatched
///   bytes at the cargo output path; the staged artifact (which now
///   holds patched bytes) must NOT be moved back. Leave the staged
///   file in `target/maturin/` (overwritten on the next build) — see
///   #2969 for why patched bytes must not flow back to cargo's
///   incremental cache.
///
/// Per-artifact precision means a multi-bin project where only some
/// bins bundle external libraries still gets the cheap rename-back for
/// the unpatched bins.
///
/// Failures are logged and swallowed: the wheel is the deliverable, the
/// cargo-path restore is a UX convenience, and the staged artifact is
/// still recoverable from `target/maturin/`.
/// Restore a single staged artifact to its cargo output path.
pub(crate) fn finalize_staged_artifact(artifact: &BuildArtifact) {
    match &artifact.staging {
        CargoOutputState::NotStaged | CargoOutputState::Patched => {}
        CargoOutputState::Renamed { cargo_output } => {
            if let Err(err) = restore_renamed(&artifact.path, cargo_output) {
                tracing::warn!(
                    "Could not restore artifact to cargo output path {}: {err:#}",
                    cargo_output.display()
                );
            }
        }
        CargoOutputState::Mirrored { cargo_output } => {
            let _ = fs::remove_file(&artifact.path);
            tracing::debug!(
                "Dropped staged duplicate of cross-device artifact at {}",
                cargo_output.display()
            );
        }
    }
}

pub(crate) fn finalize_staged_artifacts(audited: &[AuditedArtifact]) {
    for aa in audited {
        finalize_staged_artifact(&aa.artifact);
    }
}

/// Restore a `Renamed` staged artifact back to its cargo output path.
///
/// Must only be called when the staged artifact has not been modified by
/// auditwheel / patchelf / patch_macho / pe_patch — see #2969. The typed
/// `Renamed` state guarantees that: `copy_back_cargo_outputs` transitions
/// to `Patched` *before* the repairer rewrites bytes.
///
/// 1. Same-filesystem: O(1) `fs::rename` puts the staged file back.
/// 2. Fallback (rare — e.g. `target/` straddles a mount point added
///    after staging): `reflink_or_copy` + `remove_file`.
fn restore_renamed(staged: &Path, cargo_output: &Path) -> Result<()> {
    if fs::rename(staged, cargo_output).is_ok() {
        tracing::debug!(
            "Restored {} to {}",
            staged.display(),
            cargo_output.display()
        );
        return Ok(());
    }
    reflink_or_copy(staged, cargo_output).with_context(|| {
        format!(
            "Failed to restore staged artifact from {} to {}",
            staged.display(),
            cargo_output.display(),
        )
    })?;
    let _ = fs::remove_file(staged);
    Ok(())
}

/// Reflink (copy-on-write) a file, preserving permissions, and fall back to
/// a regular copy if reflink fails for any reason.
///
/// On macOS `clonefile` preserves all metadata natively.  On Linux
/// `ioctl_ficlone` only clones data blocks so we must copy permissions
/// ourselves.
///
/// Adapted from uv's `reflink_with_permissions` implementation:
/// <https://github.com/astral-sh/uv/blob/main/crates/uv-fs/src/link.rs>
/// See also: <https://github.com/astral-sh/uv/issues/18181>
fn reflink_or_copy(from: &Path, to: &Path) -> Result<()> {
    if reflink_with_permissions(from, to).is_err() {
        fs::copy(from, to)?;
    }
    Ok(())
}

/// Attempt a reflink while preserving the source file's permissions.
///
/// On Linux, `ioctl_ficlone` does not copy metadata, so we reflink first
/// then copy permissions from the source to the destination.
/// On other platforms we delegate to `reflink_copy::reflink` which preserves
/// metadata natively (macOS `clonefile`).
///
/// Based on uv's approach which uses `rustix::fs::ioctl_ficlone` directly
/// with `fchmod` on the open file descriptor to avoid TOCTOU races.  We
/// simplify here by calling `reflink_copy::reflink` followed by
/// `set_permissions`, since the staged artifact lives in a private
/// directory where TOCTOU is not a concern.
/// <https://github.com/astral-sh/uv/blob/main/crates/uv-fs/src/link.rs>
#[cfg(target_os = "linux")]
fn reflink_with_permissions(from: &Path, to: &Path) -> std::io::Result<()> {
    reflink_copy::reflink(from, to)?;
    let perms = fs::metadata(from)?.permissions();
    fs::set_permissions(to, perms)?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn reflink_with_permissions(from: &Path, to: &Path) -> std::io::Result<()> {
    reflink_copy::reflink(from, to)
}

/// Whether grafted Windows DLLs must be placed directly at the wheel root
/// (alongside a top-level `.pyd`) because there is no package `__init__.py`
/// to patch with `os.add_dll_directory()`.
fn places_windows_dlls_at_root(
    target: &Target,
    bridge: &BridgeModel,
    use_shim: bool,
    placement: &crate::ExtensionPlacement,
) -> bool {
    target.is_windows()
        && !use_shim
        && !bridge.is_bin()
        && !matches!(bridge, BridgeModel::Cffi | BridgeModel::UniFfi)
        && placement.is_top_level()
}

/// Determine the wheel directory and optional filename prefix for grafted
/// shared libraries.
///
/// Normally libraries go into `<dist>.libs/` (or `<dist>.dylibs/` on macOS)
/// with no extra filename prefix. For Windows top-level extensions
/// (`place_at_root == true`), libraries go at the wheel root alongside the
/// `.pyd` and are prefixed with `<dist>-` so two distributions bundling the
/// same DLL do not collide on uninstall.
fn repair_libs_target<'a>(
    repairer: &dyn WheelRepairer,
    dist_name: &'a str,
    place_at_root: bool,
) -> (PathBuf, Option<&'a str>) {
    if place_at_root {
        (PathBuf::new(), Some(dist_name))
    } else {
        (repairer.libs_dir(dist_name), None)
    }
}

/// Returns whether auditwheel should be skipped because a native Linux
/// interpreter reports no manylinux/musllinux wheel support.
///
/// Never runs when cross-compiling: the probed interpreter belongs to the host
/// machine, so its `pip debug` tags reflect the host OS rather than the Linux
/// build target.
fn should_skip_auditwheel_for_non_portable_interpreter(
    target: &Target,
    platform_tag: &[PlatformTag],
    python_interpreter: Option<&PythonInterpreter>,
) -> bool {
    should_skip_auditwheel_for_non_portable_interpreter_with(
        target,
        platform_tag,
        python_interpreter,
        PythonInterpreter::support_portable_wheels,
    )
}

fn should_skip_auditwheel_for_non_portable_interpreter_with(
    target: &Target,
    platform_tag: &[PlatformTag],
    python_interpreter: Option<&PythonInterpreter>,
    supports_portable: impl FnOnce(&PythonInterpreter) -> bool,
) -> bool {
    let Some(python_interpreter) = python_interpreter else {
        return false;
    };
    platform_tag.is_empty()
        && target.is_linux()
        && !target.cross_compiling()
        && !supports_portable(python_interpreter)
}

#[cfg(test)]
mod auditwheel_cross_tests {
    use super::*;

    #[test]
    fn auditwheel_does_not_probe_host_interpreter_when_cross_compiling_to_linux() {
        let mut cross_linux =
            Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        cross_linux.set_cross_compiling(true);
        let mut host_interp = PythonInterpreter::placeholder(3, 12, &cross_linux);
        host_interp.probe = Some(crate::python_interpreter::InterpreterProbe {
            executable: PathBuf::from("/usr/bin/python3"),
            platform: Some("macosx_11_0_arm64".to_string()),
            is_prerelease: false,
        });

        let mut probed = false;
        let skipped = should_skip_auditwheel_for_non_portable_interpreter_with(
            &cross_linux,
            &[],
            Some(&host_interp),
            |_| {
                probed = true;
                false
            },
        );
        assert!(
            !skipped,
            "cross-compiling to Linux must not skip auditwheel"
        );
        assert!(
            !probed,
            "cross-compiling to Linux must not invoke support_portable_wheels() on the host probe"
        );

        let mut native_linux =
            Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        native_linux.set_cross_compiling(false);
        let skipped_native = should_skip_auditwheel_for_non_portable_interpreter_with(
            &native_linux,
            &[],
            Some(&host_interp),
            |_| {
                probed = true;
                false
            },
        );
        assert!(skipped_native);
        assert!(probed);
    }

    #[test]
    fn finalize_staged_artifact_handles_renamed_mirrored_patched_and_not_staged() {
        let temp_dir = tempfile::tempdir().unwrap();
        let cargo_dir = temp_dir.path().join("target/release");
        let staging_dir = temp_dir.path().join("target/maturin");
        fs::create_dir_all(&cargo_dir).unwrap();
        fs::create_dir_all(&staging_dir).unwrap();

        // 1. Renamed -> restored back to cargo_output, staged path removed
        let renamed_cargo = cargo_dir.join("librenamed.so");
        let renamed_staged = staging_dir.join("librenamed.so");
        fs::write(&renamed_staged, b"unpatched").unwrap();
        let artifact = BuildArtifact {
            path: renamed_staged.clone(),
            import_lib_path: None,
            debuginfo_path: None,
            linked_paths: Vec::new(),
            thin_artifacts: Vec::new(),
            staging: CargoOutputState::Renamed {
                cargo_output: renamed_cargo.clone(),
            },
        };
        finalize_staged_artifact(&artifact);
        assert_eq!(fs::read(&renamed_cargo).unwrap(), b"unpatched");
        assert!(!renamed_staged.exists());

        // 2. Patched -> cargo_output untouched, staged patched bytes not copied back
        let patched_cargo = cargo_dir.join("libpatched.so");
        let patched_staged = staging_dir.join("libpatched.so");
        fs::write(&patched_cargo, b"clean").unwrap();
        fs::write(&patched_staged, b"patched").unwrap();
        let artifact = BuildArtifact {
            path: patched_staged.clone(),
            import_lib_path: None,
            debuginfo_path: None,
            linked_paths: Vec::new(),
            thin_artifacts: Vec::new(),
            staging: CargoOutputState::Patched,
        };
        finalize_staged_artifact(&artifact);
        assert_eq!(fs::read(&patched_cargo).unwrap(), b"clean");
        assert_eq!(fs::read(&patched_staged).unwrap(), b"patched");

        // 3. Mirrored -> cargo_output untouched, staged duplicate removed
        let mirrored_cargo = cargo_dir.join("libmirrored.so");
        let mirrored_staged = staging_dir.join("libmirrored.so");
        fs::write(&mirrored_cargo, b"clean").unwrap();
        fs::write(&mirrored_staged, b"clean").unwrap();
        let artifact = BuildArtifact {
            path: mirrored_staged.clone(),
            import_lib_path: None,
            debuginfo_path: None,
            linked_paths: Vec::new(),
            thin_artifacts: Vec::new(),
            staging: CargoOutputState::Mirrored {
                cargo_output: mirrored_cargo.clone(),
            },
        };
        finalize_staged_artifact(&artifact);
        assert_eq!(fs::read(&mirrored_cargo).unwrap(), b"clean");
        assert!(!mirrored_staged.exists());

        // 4. NotStaged -> no-op
        let unstaged = cargo_dir.join("libunstaged.so");
        fs::write(&unstaged, b"plain").unwrap();
        let artifact = BuildArtifact {
            path: unstaged.clone(),
            import_lib_path: None,
            debuginfo_path: None,
            linked_paths: Vec::new(),
            thin_artifacts: Vec::new(),
            staging: CargoOutputState::NotStaged,
        };
        finalize_staged_artifact(&artifact);
        assert_eq!(fs::read(&unstaged).unwrap(), b"plain");
    }

    #[test]
    fn stage_artifact_uses_target_dir_maturin_not_profile_dir_maturin() {
        let temp_dir = tempfile::tempdir().unwrap();
        let target_dir = temp_dir.path().join("target");
        let release_dir = target_dir.join("release");
        fs::create_dir_all(&release_dir).unwrap();
        // Simulate a `maturin` binary sitting at target/release/maturin (#2582).
        let maturin_bin = release_dir.join("maturin");
        fs::write(&maturin_bin, b"maturin-binary").unwrap();
        let lib = release_dir.join("libdemo.so");
        fs::write(&lib, b"demo-bytes").unwrap();

        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let mut ctx = crate::build_orchestrator::tests::synthetic_pyo3_context(
            temp_dir.path(),
            target,
            None,
            Vec::new(),
        );
        ctx.project.target_dir = target_dir.clone();

        let mut artifact = BuildArtifact {
            path: lib.clone(),
            import_lib_path: None,
            debuginfo_path: None,
            linked_paths: Vec::new(),
            thin_artifacts: Vec::new(),
            staging: CargoOutputState::NotStaged,
        };
        BuildOrchestrator::new(&ctx)
            .stage_artifact(&mut artifact)
            .unwrap();

        assert_eq!(
            artifact.path.parent().unwrap().file_name().unwrap(),
            "maturin"
        );
        assert_eq!(
            artifact.path.parent().unwrap().parent().unwrap(),
            target_dir.normalize().unwrap().as_path()
        );
        assert_eq!(fs::read(&maturin_bin).unwrap(), b"maturin-binary");
        assert!(matches!(
            artifact.staging,
            CargoOutputState::Renamed { .. } | CargoOutputState::Mirrored { .. }
        ));
    }

    #[test]
    fn namespace_package_libs_dir_uses_distribution_name() {
        let metadata = crate::Metadata24::new(
            "namespace.package-repro".to_string(),
            pep440_rs::Version::new([1, 0]),
        );
        let dist_name = metadata.get_distribution_escaped();
        assert_eq!(dist_name, "namespace_package_repro");

        let linux = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let mut ctx = crate::build_orchestrator::tests::synthetic_pyo3_context(
            Path::new("."),
            linux,
            None,
            Vec::new(),
        );
        ctx.project.metadata24 = metadata;
        let repairer = BuildOrchestrator::new(&ctx)
            .make_repairer(&[PlatformTag::manylinux2014()], None)
            .unwrap();
        assert_eq!(
            repairer.libs_dir(&dist_name),
            PathBuf::from("namespace_package_repro.libs")
        );
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn stage_file_unlinks_stale_hardlinked_destination_before_rename() {
        let temp_dir = tempfile::tempdir().unwrap();
        let cargo_dir = temp_dir.path().join("target/release/deps");
        let staging_dir = temp_dir.path().join("target/maturin");
        fs::create_dir_all(&cargo_dir).unwrap();
        fs::create_dir_all(&staging_dir).unwrap();

        let cargo_output = cargo_dir.join("libdemo.so");
        let staged_output = staging_dir.join("libdemo.so");
        fs::write(&cargo_output, b"not empty").unwrap();
        fs::hard_link(&cargo_output, &staged_output).unwrap();

        let (staged, staging) = stage_file(&cargo_output, &staging_dir).unwrap();

        assert_eq!(staged, staged_output.normalize().unwrap().into_path_buf());
        assert!(!cargo_output.exists());
        assert_eq!(fs::read(&staged).unwrap(), b"not empty");
        assert!(matches!(
            staging,
            CargoOutputState::Renamed {
                cargo_output: restored
            } if restored == cargo_output
        ));
    }

    #[test]
    fn copy_back_cargo_outputs_breaks_accidental_self_hardlink() {
        let temp_dir = tempfile::tempdir().unwrap();
        let cargo_dir = temp_dir.path().join("target/release/deps");
        let staging_dir = temp_dir.path().join("target/maturin");
        fs::create_dir_all(&cargo_dir).unwrap();
        fs::create_dir_all(&staging_dir).unwrap();

        let staged_output = staging_dir.join("libdemo.so");
        let cargo_output = cargo_dir.join("libdemo.so");
        fs::write(&staged_output, b"not empty").unwrap();
        fs::hard_link(&staged_output, &cargo_output).unwrap();

        let mut audited = [AuditedArtifact {
            artifact: BuildArtifact {
                path: staged_output.clone(),
                import_lib_path: None,
                debuginfo_path: None,
                linked_paths: Vec::new(),
                thin_artifacts: Vec::new(),
                staging: CargoOutputState::Renamed {
                    cargo_output: cargo_output.clone(),
                },
            },
            external_libs: Vec::new(),
            arch_requirements: HashMap::new(),
        }];

        copy_back_cargo_outputs(&mut audited, &[true]).unwrap();

        assert_eq!(fs::read(&staged_output).unwrap(), b"not empty");
        assert_eq!(fs::read(&cargo_output).unwrap(), b"not empty");
        assert!(!same_file::is_same_file(&staged_output, &cargo_output).unwrap());
        assert!(matches!(
            audited[0].artifact.staging,
            CargoOutputState::Patched
        ));
    }

    fn assert_deps_twin_restored(file_name: &str, deps_name: &str) {
        let temp_dir = tempfile::tempdir().unwrap();
        let profile_dir = temp_dir.path().join("target/release");
        let deps_dir = profile_dir.join("deps");
        let staging_dir = temp_dir.path().join("target/maturin");
        fs::create_dir_all(&deps_dir).unwrap();
        fs::create_dir_all(&staging_dir).unwrap();

        let cargo_output = profile_dir.join(file_name);
        let deps_output = deps_dir.join(deps_name);
        fs::write(&cargo_output, b"not empty").unwrap();
        fs::hard_link(&cargo_output, &deps_output).unwrap();

        let (staged_output, staging) = stage_file(&cargo_output, &staging_dir).unwrap();
        assert!(same_file::is_same_file(&staged_output, &deps_output).unwrap());

        let mut audited = [AuditedArtifact {
            artifact: BuildArtifact {
                path: staged_output.clone(),
                import_lib_path: None,
                debuginfo_path: None,
                linked_paths: Vec::new(),
                thin_artifacts: Vec::new(),
                staging,
            },
            external_libs: Vec::new(),
            arch_requirements: HashMap::new(),
        }];

        copy_back_cargo_outputs(&mut audited, &[true]).unwrap();

        assert_eq!(fs::read(&cargo_output).unwrap(), b"not empty");
        assert_eq!(fs::read(&deps_output).unwrap(), b"not empty");
        assert!(same_file::is_same_file(&cargo_output, &deps_output).unwrap());
        assert!(!same_file::is_same_file(&staged_output, &cargo_output).unwrap());
        assert!(!same_file::is_same_file(&staged_output, &deps_output).unwrap());

        // The repairer patches the staged copy in place; cargo's output and
        // its hard-linked twin must keep the original bytes.
        fs::write(&staged_output, b"patched").unwrap();
        assert_eq!(fs::read(&cargo_output).unwrap(), b"not empty");
        assert_eq!(fs::read(&deps_output).unwrap(), b"not empty");
    }

    #[test]
    fn copy_back_cargo_outputs_restores_hardlinked_deps_twin() {
        assert_deps_twin_restored("libdemo.so", "libdemo.so");
    }

    #[test]
    fn copy_back_cargo_outputs_restores_hashed_deps_twin_for_binaries() {
        assert_deps_twin_restored("mybin", "mybin-63f52015c8769f71");
    }

    #[test]
    fn windows_root_level_extension_places_dist_prefixed_dlls_at_wheel_root() {
        let win = Target::from_resolved_target_triple("x86_64-pc-windows-msvc").unwrap();
        let linux = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let pyo3 = BridgeModel::PyO3(crate::bridge::PyO3 {
            crate_name: crate::bridge::PyO3Crate::PyO3,
            version: semver::Version::new(0, 30, 0),
            stable_abi: None,
            metadata: None,
        });
        let bin = BridgeModel::Bin(None);
        let cffi = BridgeModel::Cffi;
        let uniffi = BridgeModel::UniFfi;
        let top_level = crate::ExtensionPlacement::TopLevel;
        let in_pkg = crate::ExtensionPlacement::InPackage(PathBuf::from("my_pkg"));
        let wrapped = crate::ExtensionPlacement::Wrapped;
        let win_repairer = WindowsRepairer { is_pypy: false };
        let elf_repairer = ElfRepairer {
            platform_tag: None,
            target: linux.clone(),
            manifest_path: PathBuf::from("Cargo.toml"),
            allow_linking_libpython: false,
        };

        // Only top-level non-bin, non-CFFI/UniFFI Windows extensions place DLLs at wheel root.
        assert!(places_windows_dlls_at_root(&win, &pyo3, false, &top_level));
        assert!(!places_windows_dlls_at_root(&win, &pyo3, false, &in_pkg));
        assert!(!places_windows_dlls_at_root(&win, &pyo3, false, &wrapped));
        assert!(!places_windows_dlls_at_root(&win, &bin, false, &top_level));
        assert!(!places_windows_dlls_at_root(&win, &bin, true, &top_level));
        assert!(!places_windows_dlls_at_root(&win, &cffi, false, &top_level));
        assert!(!places_windows_dlls_at_root(
            &win, &uniffi, false, &top_level
        ));
        assert!(!places_windows_dlls_at_root(
            &linux, &pyo3, false, &top_level
        ));

        assert_eq!(
            repair_libs_target(
                &win_repairer,
                "my_pkg",
                places_windows_dlls_at_root(&win, &pyo3, false, &top_level)
            ),
            (PathBuf::new(), Some("my_pkg"))
        );
        assert_eq!(
            repair_libs_target(
                &win_repairer,
                "my_pkg",
                places_windows_dlls_at_root(&win, &pyo3, false, &in_pkg)
            ),
            (PathBuf::from("my_pkg.libs"), None)
        );
        assert_eq!(
            repair_libs_target(
                &elf_repairer,
                "my_pkg",
                places_windows_dlls_at_root(&linux, &pyo3, false, &top_level)
            ),
            (PathBuf::from("my_pkg.libs"), None)
        );
    }
}
