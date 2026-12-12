use std::io;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use fs_err as fs;
use fs_err::File;
#[cfg(unix)]
use fs_err::OpenOptions;
#[cfg(unix)]
use fs_err::os::unix::fs::OpenOptionsExt as _;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;

use crate::archive_source::ArchiveSource;

use super::ModuleWriterInternal;
#[cfg(unix)]
use super::default_permission;

/// A [ModuleWriter] that adds the module somewhere in the filesystem, e.g. in a virtualenv
pub struct PathWriter {
    base_path: PathBuf,
}

impl super::private::Sealed for PathWriter {}

impl PathWriter {
    /// Validate that `target` stays within `self.base_path` and return the joined path.
    pub(crate) fn validate_target(&self, target: &Path) -> Result<PathBuf> {
        let has_normal = target
            .components()
            .any(|c| matches!(c, Component::Normal(_)));
        if !has_normal
            || target.is_absolute()
            || target.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            bail!(
                "Refusing to write unsafe target path `{}` outside {}",
                target.display(),
                self.base_path.display()
            );
        }
        Ok(self.base_path.join(target))
    }
}

impl ModuleWriterInternal for PathWriter {
    fn add_entry(&mut self, target: impl AsRef<Path>, source: ArchiveSource) -> Result<()> {
        let target = self.validate_target(target.as_ref())?;
        if let Some(parent_dir) = target.parent() {
            fs::create_dir_all(parent_dir)
                .with_context(|| format!("Failed to create directory {parent_dir:?}"))?;
        }

        // We only need to set the executable bit on unix
        #[cfg(unix)]
        let mode = default_permission(source.executable());
        let mut file = {
            #[cfg(unix)]
            {
                OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .mode(mode)
                    .open(&target)
            }
            #[cfg(not(unix))]
            {
                File::create(&target)
            }
        }
        .with_context(|| format!("Failed to create a file at {target:?}"))?;

        #[cfg(unix)]
        if source.executable() {
            // `OpenOptions::mode` only applies when creating a new file; if we
            // overwrote an existing non-executable file with an executable
            // entry, add execute bits matching its read bits without clobbering
            // group/other write permissions or umask on non-executable writes.
            let current_mode = file
                .metadata()
                .with_context(|| format!("Failed to read metadata for {target:?}"))?
                .permissions()
                .mode();
            if current_mode & 0o100 == 0 {
                let exec_mode = current_mode | ((current_mode & 0o444) >> 2);
                file.set_permissions(std::fs::Permissions::from_mode(exec_mode))
                    .with_context(|| format!("Failed to set permissions on {target:?}"))?;
            }
        }

        match source {
            ArchiveSource::Generated(source) => io::copy(&mut source.data.as_slice(), &mut file),
            ArchiveSource::File(source) => {
                let mut source_file =
                    File::options()
                        .read(true)
                        .open(&source.path)
                        .with_context(|| {
                            format!("Failed to open file at {:?} for reading", source.path)
                        })?;

                io::copy(&mut source_file, &mut file)
            }
        }
        .context("Failed to copy entry to target")?;

        Ok(())
    }
}

impl PathWriter {
    /// Writes the module to the given path
    pub fn from_path(path: impl AsRef<Path>) -> Self {
        Self {
            base_path: path.as_ref().to_path_buf(),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::archive_source::GeneratedSourceData;
    use tempfile::TempDir;

    #[test]
    fn preserves_existing_permissions_on_non_executable_overwrite() -> Result<()> {
        let dir = TempDir::new()?;
        let mut writer = PathWriter::from_path(dir.path());
        let file_path = dir.path().join("pkg").join("__init__.py");
        fs::create_dir_all(file_path.parent().unwrap())?;
        fs::write(&file_path, b"old")?;
        fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o664))?;

        writer.add_entry(
            "pkg/__init__.py",
            ArchiveSource::Generated(GeneratedSourceData {
                data: b"new".to_vec(),
                path: None,
                executable: false,
            }),
        )?;

        let mode = fs::metadata(&file_path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o664);
        assert_eq!(fs::read(&file_path)?, b"new");
        Ok(())
    }

    #[test]
    fn adds_execute_bit_without_dropping_group_write_on_executable_overwrite() -> Result<()> {
        let dir = TempDir::new()?;
        let mut writer = PathWriter::from_path(dir.path());
        let file_path = dir.path().join("pkg").join("mod.so");
        fs::create_dir_all(file_path.parent().unwrap())?;
        fs::write(&file_path, b"old")?;
        fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o664))?;

        writer.add_entry(
            "pkg/mod.so",
            ArchiveSource::Generated(GeneratedSourceData {
                data: b"new".to_vec(),
                path: None,
                executable: true,
            }),
        )?;

        let mode = fs::metadata(&file_path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o775);
        assert_eq!(fs::read(&file_path)?, b"new");
        Ok(())
    }
}

#[cfg(test)]
mod cross_platform_tests {
    use super::PathWriter;
    use crate::archive_source::{ArchiveSource, GeneratedSourceData};
    use crate::module_writer::ModuleWriterInternal;
    use anyhow::Result;
    use fs_err as fs;
    use tempfile::TempDir;

    #[test]
    fn truncates_existing_file_on_shorter_overwrite() -> Result<()> {
        let dir = TempDir::new()?;
        let mut writer = PathWriter::from_path(dir.path());
        let file_path = dir.path().join("pkg").join("data.txt");
        fs::create_dir_all(file_path.parent().unwrap())?;
        fs::write(&file_path, b"0123456789_old_trailing_bytes")?;

        writer.add_entry(
            "pkg/data.txt",
            ArchiveSource::Generated(GeneratedSourceData {
                data: b"new".to_vec(),
                path: None,
                executable: false,
            }),
        )?;

        assert_eq!(fs::read(&file_path)?, b"new");
        Ok(())
    }
}
