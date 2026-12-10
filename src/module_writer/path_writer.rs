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
        fs::set_permissions(&target, std::fs::Permissions::from_mode(mode))
            .with_context(|| format!("Failed to set permissions on {target:?}"))?;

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
