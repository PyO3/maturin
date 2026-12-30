use std::borrow::Borrow;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use anyhow::Result;
use fs_err as fs;
use tracing::{debug, warn};

use crate::BuildArtifact;
use crate::BuildContext;
use crate::ModuleWriter;
use crate::PathWriter;
use crate::VirtualWriter;
use crate::archive_source::{ArchiveSource, FileSourceData};
use crate::module_writer::{
    ModuleWriterInternal, file_permission_mode, permission_is_executable, write_included_files,
    write_python_packages,
};
use crate::project_layout::InstallLocation;
use walkdir::WalkDir;

mod bin_binding;
mod cffi_binding;
mod pyo3_binding;
mod uniffi_binding;

pub use bin_binding::BinBindingGenerator;
pub use cffi_binding::CffiBindingGenerator;
pub use pyo3_binding::{Pyo3BindingGenerator, layout_stub_files};
pub use uniffi_binding::UniFfiBindingGenerator;

use crate::target::Os;

/// Returns the platform-specific cdylib filename for the given library name.
///
/// For example, `cdylib_filename("foo", Os::Macos)` returns `"libfoo.dylib"`.
pub(crate) fn cdylib_filename(name: &str, os: Os) -> String {
    match os {
        Os::Macos => format!("lib{name}.dylib"),
        Os::Windows => format!("{name}.dll"),
        _ => format!("lib{name}.so"),
    }
}

/// A trait to generate the binding files to be included in the built module
///
/// This trait is used to generate the support files necessary to build a python
/// module for any [crate::BridgeModel]
pub(crate) trait BindingGenerator {
    fn generate_bindings(
        &mut self,
        context: &BuildContext,
        artifact: &BuildArtifact,
        module: &Path,
    ) -> Result<GeneratorOutput>;
}

#[derive(Debug)]
pub(crate) enum ArtifactTarget {
    /// A binary executable that should be installed in scripts
    Binary(PathBuf),
    /// An extension module
    ExtensionModule(PathBuf),
}

impl ArtifactTarget {
    pub(crate) fn path(&self) -> &Path {
        match self {
            ArtifactTarget::Binary(path) | ArtifactTarget::ExtensionModule(path) => path,
        }
    }
}

#[derive(Debug)]
pub(crate) struct GeneratorOutput {
    /// The path, relative to the archive root, where the built artifact/module
    /// should be installed
    artifact_target: ArtifactTarget,

    /// In some cases, the source path of the artifact is altered
    /// (e.g. when the build output is an archive which needs to be unpacked)
    artifact_source_override: Option<PathBuf>,

    /// Additional files to be installed (e.g. __init__.py)
    /// The provided PathBuf should be relative to the archive root
    additional_files: HashMap<PathBuf, ArchiveSource>,
}

#[cfg(test)]
impl GeneratorOutput {
    pub(crate) fn for_test(
        artifact_target: ArtifactTarget,
        additional_files: HashMap<PathBuf, ArchiveSource>,
    ) -> Self {
        Self {
            artifact_target,
            artifact_source_override: None,
            additional_files,
        }
    }
}

enum InstallDest<'writer, 'base, W: ModuleWriterInternal> {
    Editable {
        writer: &'writer mut VirtualWriter<W>,
        fs_writer: PathWriter,
        base_path: &'base Path,
    },
    Archive {
        writer: &'writer mut VirtualWriter<W>,
    },
}

impl<'writer, 'base, W: ModuleWriterInternal> InstallDest<'writer, 'base, W> {
    fn new(writer: &'writer mut VirtualWriter<W>, location: InstallLocation<'base>) -> Self {
        match location {
            InstallLocation::SourceTree(base_path) => Self::Editable {
                writer,
                fs_writer: PathWriter::from_path(base_path),
                base_path,
            },
            InstallLocation::Archive => Self::Archive { writer },
        }
    }

    fn add_artifact(&mut self, artifact_target: &ArtifactTarget, source: &Path) -> Result<()> {
        match self {
            Self::Editable {
                writer, fs_writer, ..
            } => match artifact_target {
                ArtifactTarget::Binary(path) => {
                    // Use add_file_force to bypass exclusion checks for the compiled artifact
                    writer.add_file_force(path, source, true)?;
                }
                ArtifactTarget::ExtensionModule(path) => {
                    // Validate `path` before unlinking anything on disk so unsafe paths
                    // (e.g. `..` traversal) can never delete files outside `base_path`.
                    let target = fs_writer.validate_target(path)?;
                    debug!("Removing previously built module {}", target.display());
                    // Remove existing so file to avoid triggering SIGSEGV in running process
                    // See https://github.com/PyO3/maturin/issues/758
                    let _ = fs::remove_file(&target);

                    debug!("Installing {} from {}", target.display(), source.display());
                    fs_writer
                        .add_entry(
                            path,
                            ArchiveSource::File(FileSourceData {
                                path: source.to_path_buf(),
                                executable: true,
                            }),
                        )
                        .with_context(|| {
                            format!(
                                "Failed to copy {} to {}",
                                source.display(),
                                target.display(),
                            )
                        })?;
                }
            },
            Self::Archive { writer } => {
                debug!(
                    "Adding to archive {} from {}",
                    artifact_target.path().display(),
                    source.display()
                );
                // Use add_file_force to bypass exclusion checks for the compiled artifact
                writer.add_file_force(artifact_target.path(), source, true)?;
            }
        }
        Ok(())
    }

    fn add_generated_files(
        &mut self,
        additional_files: HashMap<PathBuf, ArchiveSource>,
    ) -> Result<()> {
        for (target, source) in additional_files {
            self.add_generated_file(target, source)?;
        }
        Ok(())
    }

    fn add_generated_file(&mut self, target: PathBuf, source: ArchiveSource) -> Result<()> {
        match self {
            Self::Editable {
                writer,
                fs_writer,
                base_path,
            } => {
                // `.data/` wheel entries (e.g. shimmed binary scripts) belong in the wheel
                // archive even in editable mode, never written into the user's source tree.
                let is_wheel_data_entry = target
                    .components()
                    .next()
                    .and_then(|c| c.as_os_str().to_str())
                    .is_some_and(|first| first.ends_with(".data"));
                if is_wheel_data_entry {
                    debug!("Generating archive entry {}", target.display());
                    writer.add_entry_force(target, source)?;
                    return Ok(());
                }
                debug!("Generating file {}", base_path.join(&target).display());
                fs_writer.add_entry(&target, source)?;
            }
            Self::Archive { writer } => {
                debug!("Generating archive entry {}", target.display());
                // Use add_entry_force to bypass exclusion checks for generated binding files
                writer.add_entry_force(target, source)?;
            }
        }
        Ok(())
    }

    fn add_import_lib(&mut self, import_lib: &Path, module: &Path) -> Result<()> {
        let file_name = import_lib.file_name().with_context(|| {
            format!(
                "Import library path `{}` has no file name",
                import_lib.display()
            )
        })?;
        let dest = module.join(file_name);
        match self {
            Self::Editable {
                fs_writer,
                base_path,
                ..
            } => {
                debug!(
                    "Installing import library {}",
                    base_path.join(&dest).display()
                );
                fs_writer.add_entry(
                    &dest,
                    ArchiveSource::File(FileSourceData {
                        path: import_lib.to_path_buf(),
                        executable: false,
                    }),
                )?;
            }
            Self::Archive { writer } => {
                debug!("Adding import library to archive {}", dest.display());
                writer.add_file_force(dest, import_lib, false)?;
            }
        }
        Ok(())
    }

    fn add_debuginfo(
        &mut self,
        debuginfo: &Path,
        artifact_target: &ArtifactTarget,
        module: &Path,
    ) -> Result<()> {
        match self {
            Self::Editable { writer, .. }
                if matches!(artifact_target, ArtifactTarget::Binary(_)) =>
            {
                // Binary artifacts stay in the wheel archive in editable mode, so route
                // their debug info into the archive rather than the user's source tree.
                Self::add_debuginfo_to_archive(writer, debuginfo, artifact_target, module)?;
            }
            Self::Editable {
                fs_writer,
                base_path,
                ..
            } => {
                let debuginfo_base = match artifact_target {
                    ArtifactTarget::ExtensionModule(path) => fs_writer
                        .validate_target(path)?
                        .parent()
                        .map(|p| p.to_path_buf())
                        .unwrap_or_else(|| base_path.to_path_buf()),
                    ArtifactTarget::Binary(_) => unreachable!(),
                };
                let debuginfo_name = debuginfo
                    .file_name()
                    .context("Failed to get debug info file name")?;
                let target = debuginfo_base.join(debuginfo_name);

                // Remove stale debuginfo to avoid mixed contents (mirrors the
                // "remove existing .so" logic for the extension module itself)
                if target.is_dir() {
                    let _ = fs::remove_dir_all(&target);
                } else if target.exists() {
                    let _ = fs::remove_file(&target);
                }

                if debuginfo.is_dir() {
                    // .dSYM is a directory bundle on macOS
                    debug!(
                        "Copying debug info directory {} to {}",
                        debuginfo.display(),
                        target.display()
                    );
                    copy_dir_all(debuginfo, &target)?;
                } else if debuginfo.is_file() {
                    debug!(
                        "Installing debug info {} to {}",
                        debuginfo.display(),
                        target.display()
                    );
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::copy(debuginfo, &target)?;
                } else {
                    warn!(
                        "Debug info path {} is neither a file nor a directory, skipping",
                        debuginfo.display()
                    );
                }
            }
            Self::Archive { writer } => {
                Self::add_debuginfo_to_archive(writer, debuginfo, artifact_target, module)?;
            }
        }
        Ok(())
    }

    fn add_debuginfo_to_archive(
        writer: &mut VirtualWriter<W>,
        debuginfo: &Path,
        artifact_target: &ArtifactTarget,
        module: &Path,
    ) -> Result<()> {
        // The wheel spec only permits regular files in `.data/scripts/`, so
        // a `.dSYM` directory bundle cannot be placed there. Regular debug info
        // files (`.pdb`/`.dwp`) and shimmed binaries outside `.data/scripts/` are fine.
        let is_in_data_scripts = matches!(artifact_target, ArtifactTarget::Binary(p) if p
            .components()
            .next()
            .and_then(|c| c.as_os_str().to_str())
            .is_some_and(|first| first.ends_with(".data")));
        if is_in_data_scripts && debuginfo.is_dir() {
            warn!(
                "Skipping debug info directory bundle for binary artifact in wheel: {} \
                 (directory bundles such as .dSYM are not permitted in \
                 the wheel `scripts` directory)",
                debuginfo.display()
            );
            return Ok(());
        }

        // Place debug info next to the artifact inside the wheel,
        // not at the top-level module (the artifact may be nested
        // in a subdirectory for CFFI/UniFFI mixed projects).
        let debuginfo_dir = artifact_target
            .path()
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| module.to_path_buf());
        let debuginfo_name = debuginfo
            .file_name()
            .context("Failed to get debug info file name")?;

        if debuginfo.is_dir() {
            // .dSYM is a directory bundle on macOS - add all files recursively
            for entry in WalkDir::new(debuginfo).follow_links(true) {
                let entry = entry?;
                if entry.file_type().is_file() {
                    let relative = entry
                        .path()
                        .strip_prefix(debuginfo)
                        .context("Failed to compute relative path in debug info bundle")?;
                    let dest = debuginfo_dir.join(debuginfo_name).join(relative);
                    debug!(
                        "Adding debug info {} to archive at {}",
                        entry.path().display(),
                        dest.display()
                    );
                    writer.add_file_force(dest, entry.path(), false)?;
                }
            }
        } else if debuginfo.is_file() {
            let dest = debuginfo_dir.join(debuginfo_name);
            debug!(
                "Adding debug info {} to archive at {}",
                debuginfo.display(),
                dest.display()
            );
            writer.add_file_force(dest, debuginfo, false)?;
        } else {
            warn!(
                "Debug info path {} is neither a file nor a directory, skipping",
                debuginfo.display()
            );
        }
        Ok(())
    }

    fn add_out_dir_include(&mut self, target: &Path, source: &Path) -> Result<()> {
        let mode = file_permission_mode(source)?;
        let executable = permission_is_executable(mode);
        match self {
            Self::Editable {
                fs_writer,
                base_path,
                ..
            } => {
                debug!(
                    "Installing OUT_DIR file {} from {}",
                    base_path.join(target).display(),
                    source.display()
                );
                fs_writer.add_entry(
                    target,
                    ArchiveSource::File(FileSourceData {
                        path: source.to_path_buf(),
                        executable,
                    }),
                )?;
            }
            Self::Archive { writer } => {
                writer.add_file(target, source, executable)?;
            }
        }
        Ok(())
    }
}

/// Every binding generator ultimately has to install the following:
/// 1. The python files (if any)
/// 2. The artifact
/// 3. Additional files
/// 4. Type stubs (if any/pure rust only)
///
/// Additionally, the above are installed to 2 potential locations:
/// 1. The archive
/// 2. The filesystem
///
/// For editable installs:
/// If the project is pure rust, the wheel is built as normal and installed
/// If the project has python, the artifact is installed into the project and a pth is written to the archive
///
/// So the full matrix comes down to:
/// 1. editable, has python => install to fs, write pth to archive
/// 2. everything else => install to archive/build as normal
///
/// Note: Writing the pth to the archive is handled by [BuildContext], not here
pub fn generate_binding<W, A>(
    writer: &mut VirtualWriter<W>,
    generator: &mut (impl BindingGenerator + ?Sized),
    context: &BuildContext,
    artifacts: &[A],
    out_dirs: &HashMap<String, PathBuf>,
) -> Result<()>
where
    W: ModuleWriterInternal,
    A: Borrow<BuildArtifact>,
{
    // 1. Install the python packages and wheel `include` files
    if !context.project.editable {
        write_python_packages(
            writer,
            &context.project.project_layout,
            context.project.lib_target_name(),
            &context.project.target_dir,
            context.artifact.generate_stubs,
        )
        .context("Failed to add the python module to the package")?;
        write_included_files(
            writer,
            &context.project.project_layout,
            context.project.pyproject_toml.as_ref(),
        )
        .context("Failed to add included files to the package")?;
    }

    let python_dir = context.project.project_layout.python_dir();
    let ext_location = context
        .project
        .project_layout
        .extension_install_location(context.project.editable);
    let module = context.project.project_layout.module_dir();

    {
        let mut dest = InstallDest::new(writer, ext_location);
        for artifact in artifacts {
            let artifact = artifact.borrow();
            let GeneratorOutput {
                artifact_target,
                artifact_source_override,
                additional_files,
            } = generator.generate_bindings(context, artifact, &module)?;
            let source = artifact_source_override.unwrap_or_else(|| artifact.path.clone());

            dest.add_artifact(&artifact_target, &source)?;
            dest.add_generated_files(additional_files)?;
            if let Some(import_lib) = &artifact.import_lib_path
                && context.artifact.include_import_lib
            {
                dest.add_import_lib(import_lib, &module)?;
            }
            if let Some(debuginfo) = &artifact.debuginfo_path
                && context.artifact.include_debuginfo
            {
                dest.add_debuginfo(debuginfo, &artifact_target, &module)?;
            }
        }
    }

    // 4. Install type stubs
    let ext_name = &context.project.project_layout.extension_name;
    match &context.project.project_layout.placement {
        crate::ExtensionPlacement::Wrapped => {
            let type_stub = context
                .project
                .project_layout
                .project_root
                .join(format!("{ext_name}.pyi"));
            if type_stub.exists() {
                if context.artifact.generate_stubs {
                    crate::ui::warning!(
                        "⚠️  Warning: Ignoring the type stub file at {ext_name}.pyi, stubs are automatically generated instead"
                    );
                } else {
                    crate::ui::status!("📖 Found type stub file at {ext_name}.pyi");
                    writer.add_file(module.join("__init__.pyi"), type_stub, false)?;
                    writer.add_empty_file(module.join("py.typed"))?;
                }
            }
        }
        // Include pre-existing top-level stubs in non-editable wheels, and also
        // in editable wheels when there are no Python packages (because no `.pth`
        // file is emitted to expose `python_dir` on `sys.path`).
        crate::ExtensionPlacement::TopLevel
            if !context.project.editable
                || !context.project.project_layout.has_python_packages() =>
        {
            if let Some(python_dir) = python_dir {
                for stub_file in context.project.project_layout.top_level_stubs() {
                    let rel = stub_file.strip_prefix(python_dir)?;
                    if context.artifact.generate_stubs {
                        crate::ui::warning!(
                            "⚠️  Warning: Ignoring the type stub file at {}, stubs are automatically generated instead",
                            rel.display()
                        );
                    } else {
                        crate::ui::status!("📖 Found type stub file at {}", rel.display());
                        writer.add_file(rel, stub_file, false)?;
                    }
                }
            }
        }
        crate::ExtensionPlacement::TopLevel | crate::ExtensionPlacement::InPackage(_) => {}
    }

    // 5. Include files from OUT_DIR
    if let Some(pyproject) = context.project.pyproject_toml.as_ref()
        && let Some(glob_patterns) = pyproject.include()
    {
        for inc in glob_patterns.iter().filter_map(|p| p.as_out_dir_include()) {
            let pkg_name = inc.crate_name.unwrap_or(&context.project.crate_name);
            let out_dir = out_dirs.get(pkg_name).with_context(|| {
                format!(
                    "No OUT_DIR found for crate \"{pkg_name}\". \
                     Make sure the crate has a build script (build.rs)."
                )
            })?;
            crate::ui::status!(
                "📦 Including files matching \"{}\" from OUT_DIR of \"{pkg_name}\"",
                inc.path
            );
            let matches =
                crate::module_writer::glob::resolve_out_dir_includes(inc.path, out_dir, inc.to)?;
            if matches.is_empty() {
                crate::ui::warning!(
                    "⚠️  Warning: No files matched \"{}\" in OUT_DIR ({})",
                    inc.path,
                    out_dir.display()
                );
            }
            for m in matches {
                let include_location = context
                    .project
                    .project_layout
                    .include_install_location(context.project.editable, &m.target);
                let mut dest = InstallDest::new(writer, include_location);
                dest.add_out_dir_include(&m.target, &m.source)?;
            }
        }
    }

    Ok(())
}

/// Recursively copy a directory and its contents.
pub(crate) fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in WalkDir::new(src).follow_links(true) {
        let entry = entry?;
        let relative = entry
            .path()
            .strip_prefix(src)
            .context("Failed to compute relative path")?;
        let target = dst.join(relative);
        if entry.file_type().is_dir() {
            fs::create_dir_all(&target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::{ArtifactTarget, InstallDest};
    use crate::module_writer::{PathWriter, VirtualWriter};
    use fs_err as fs;
    use ignore::overrides::Override;
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    #[test]
    fn install_dest_unlinks_existing_extension_module_before_copying_in_editable_mode() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("pkg_base");
        let existing = base.join("pkg").join("ext.so");
        fs::create_dir_all(existing.parent().unwrap()).unwrap();
        fs::write(&existing, b"old-bytes").unwrap();

        let old_ino = fs::metadata(&existing).unwrap().ino();
        let mut open_old = fs::File::open(&existing).unwrap();

        let new_src = dir.path().join("built_ext.so");
        fs::write(&new_src, b"new-bytes").unwrap();

        let archive_dir = dir.path().join("archive");
        let mut writer = VirtualWriter::new(PathWriter::from_path(&archive_dir), Override::empty());
        let mut dest = InstallDest::Editable {
            writer: &mut writer,
            fs_writer: PathWriter::from_path(&base),
            base_path: &base,
        };
        dest.add_artifact(
            &ArtifactTarget::ExtensionModule(PathBuf::from("pkg/ext.so")),
            &new_src,
        )
        .unwrap();

        assert_eq!(fs::read(&existing).unwrap(), b"new-bytes");
        assert_ne!(fs::metadata(&existing).unwrap().ino(), old_ino);
        let mut still_old = Vec::new();
        open_old.read_to_end(&mut still_old).unwrap();
        assert_eq!(still_old, b"old-bytes");
    }
}
