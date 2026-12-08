use crate::PyProjectToml;
use anyhow::{Context, Result, bail};
use fs_err as fs;
use std::path::{Path, PathBuf};

/// The result of unpacking an sdist tarball.
#[derive(Debug)]
pub struct UnpackedSdist {
    /// Must be kept alive for the duration of the build.
    pub tmpdir: tempfile::TempDir,
    /// Path to Cargo.toml inside the unpacked sdist.
    pub cargo_toml: PathBuf,
    /// Path to pyproject.toml inside the unpacked sdist.
    pub pyproject_toml: PathBuf,
}

/// Unpacks an sdist tarball into a temporary directory and returns the path
/// to the Cargo.toml and pyproject.toml inside it, along with the tempdir
/// handle (which must be kept alive for the duration of the build).
///
/// The Cargo.toml path is resolved by checking `[tool.maturin.manifest-path]`
/// in the sdist's `pyproject.toml`, falling back to `Cargo.toml` at the
/// sdist root directory.
pub fn unpack_sdist(sdist_path: &Path) -> Result<UnpackedSdist> {
    let tmp = tempfile::tempdir().context("Failed to create temporary directory")?;
    let gz = flate2::read::GzDecoder::new(
        fs::File::open(sdist_path)
            .with_context(|| format!("Failed to open sdist {}", sdist_path.display()))?,
    );
    let mut archive = tar::Archive::new(gz);
    // `tar` already validates unpack destinations and rejects entries that
    // would escape `tmp.path()` (for example via `..` traversal or unsafe link
    // targets), so an additional path-safety layer is not required here.
    archive
        .unpack(tmp.path())
        .context("Failed to unpack source distribution")?;

    // The sdist contains a single top-level directory named <name>-<version>.
    let mut entries = Vec::new();
    for entry in fs::read_dir(tmp.path()).context("Failed to read unpacked sdist directory")? {
        let entry = entry.context("Failed to read entry in unpacked sdist directory")?;
        if entry
            .file_type()
            .context("Failed to inspect entry type in unpacked sdist directory")?
            .is_dir()
        {
            entries.push(entry);
        }
    }
    let top_dir = match entries.len() {
        // Canonicalize to resolve symlinks (e.g. /var -> /private/var on macOS).
        // Without this, `project_root` and `python_dir` may disagree after
        // `normalize()` is applied to only some paths, causing python source
        // files to be silently excluded from wheels.
        1 => dunce::canonicalize(entries[0].path()).unwrap_or_else(|_| entries[0].path()),
        n => bail!(
            "Expected exactly one top-level directory in sdist, found {}",
            n
        ),
    };

    // Resolve the Cargo.toml path: check pyproject.toml for [tool.maturin.manifest-path],
    // otherwise default to Cargo.toml at the sdist root.
    let pyproject_file = top_dir.join("pyproject.toml");
    let cargo_toml = if pyproject_file.is_file() {
        let pyproject = PyProjectToml::new(&pyproject_file)?;
        if let Some(manifest_path) = pyproject.manifest_path() {
            if manifest_path.is_absolute()
                || manifest_path.components().any(|c| {
                    matches!(
                        c,
                        std::path::Component::ParentDir
                            | std::path::Component::RootDir
                            | std::path::Component::Prefix(_)
                    )
                })
            {
                bail!(
                    "Invalid `[tool.maturin.manifest-path]` `{}` in unpacked sdist: \
                     must be a relative path within the sdist root",
                    manifest_path.display()
                );
            }
            let joined = top_dir.join(manifest_path);
            let canonical = dunce::canonicalize(&joined).with_context(|| {
                format!(
                    "Cargo.toml not found in unpacked sdist at {}",
                    joined.display()
                )
            })?;
            if !canonical.starts_with(&top_dir) {
                bail!(
                    "`[tool.maturin.manifest-path]` `{}` resolves outside the unpacked sdist root",
                    manifest_path.display()
                );
            }
            canonical
        } else {
            top_dir.join("Cargo.toml")
        }
    } else {
        top_dir.join("Cargo.toml")
    };
    if !cargo_toml.is_file() {
        bail!(
            "Cargo.toml not found in unpacked sdist at {}",
            cargo_toml.display()
        );
    }
    Ok(UnpackedSdist {
        tmpdir: tmp,
        cargo_toml,
        pyproject_toml: pyproject_file,
    })
}

#[cfg(test)]
mod tests {
    use super::unpack_sdist;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    fn write_sdist_with_pyproject(pyproject_toml: &str) -> tempfile::NamedTempFile {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let gz = GzEncoder::new(tmp.reopen().unwrap(), Compression::fast());
        let mut tar = tar::Builder::new(gz);
        let bytes = pyproject_toml.as_bytes();
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, "pkg-0.1.0/pyproject.toml", bytes)
            .unwrap();
        tar.into_inner().unwrap().finish().unwrap();
        tmp
    }

    #[test]
    fn unpack_sdist_rejects_absolute_and_parent_manifest_path() {
        let abs = write_sdist_with_pyproject(
            "[build-system]\nrequires = [\"maturin\"]\nbuild-backend = \"maturin\"\n\n[tool.maturin]\nmanifest-path = \"/etc/hosts\"\n",
        );
        let err = unpack_sdist(abs.path()).unwrap_err();
        assert!(
            err.to_string().contains("must be a relative path"),
            "unexpected error: {err:#}"
        );

        let parent = write_sdist_with_pyproject(
            "[build-system]\nrequires = [\"maturin\"]\nbuild-backend = \"maturin\"\n\n[tool.maturin]\nmanifest-path = \"../Cargo.toml\"\n",
        );
        let err = unpack_sdist(parent.path()).unwrap_err();
        assert!(
            err.to_string().contains("must be a relative path"),
            "unexpected error: {err:#}"
        );
    }
}
