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
    let canonical_tmp = dunce::canonicalize(tmp.path())
        .context("Failed to canonicalize temporary sdist unpack directory")?;
    let gz = flate2::read::GzDecoder::new(
        fs::File::open(sdist_path)
            .with_context(|| format!("Failed to open sdist {}", sdist_path.display()))?,
    );
    let mut archive = tar::Archive::new(gz);
    // Unpack entries manually so symlink targets are validated too (`tar::Archive::unpack`
    // validates hard links, but creates symlinks verbatim without checking target containment).
    // Defer directory entries until after descendants (matching `tar::Archive::unpack`) so
    // read-only directory permissions (e.g. `0555`) do not block extracting their children.
    let mut saw_symlinks = false;
    let mut directories = Vec::new();
    for entry in archive
        .entries()
        .context("Failed to read entries from source distribution")?
    {
        let mut entry = entry.context("Failed to read entry from source distribution")?;
        let entry_path = entry
            .path()
            .context("Failed to read entry path in source distribution")?
            .into_owned();
        if entry_path.is_absolute()
            || entry_path.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            })
        {
            bail!(
                "Invalid path `{}` in source distribution archive",
                entry_path.display()
            );
        }
        let entry_type = entry.header().entry_type();
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            let link_target = entry
                .link_name()
                .context("Failed to read link target in source distribution")?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Link entry `{}` in source distribution is missing a link target",
                        entry_path.display()
                    )
                })?
                .into_owned();
            if link_target.is_absolute()
                || link_target.components().any(|c| {
                    matches!(
                        c,
                        std::path::Component::RootDir | std::path::Component::Prefix(_)
                    )
                })
            {
                bail!(
                    "Invalid link target `{}` for `{}` in source distribution",
                    link_target.display(),
                    entry_path.display()
                );
            }
            let resolved = if entry_type.is_symlink() {
                let parent = entry_path.parent().unwrap_or_else(|| Path::new(""));
                super::utils::normalize_path(&parent.join(&link_target))
            } else {
                super::utils::normalize_path(&link_target)
            };
            if matches!(
                resolved.components().next(),
                Some(std::path::Component::ParentDir)
            ) {
                bail!(
                    "Link `{}` -> `{}` escapes the unpacked source distribution root",
                    entry_path.display(),
                    link_target.display()
                );
            }
            if entry_type.is_symlink() {
                saw_symlinks = true;
            }
        }
        if entry_type.is_dir() {
            directories.push((entry_path, entry));
        } else {
            entry.unpack_in(&canonical_tmp).with_context(|| {
                format!(
                    "Failed to unpack `{}` from source distribution",
                    entry_path.display()
                )
            })?;
        }
    }

    // Apply directory entries in reverse path order so child directories are unpacked
    // before more restrictive permissions are applied to their parent directories.
    directories.sort_by(|a, b| b.1.path_bytes().cmp(&a.1.path_bytes()));
    for (entry_path, mut dir) in directories {
        dir.unpack_in(&canonical_tmp).with_context(|| {
            format!(
                "Failed to unpack `{}` from source distribution",
                entry_path.display()
            )
        })?;
    }

    if saw_symlinks {
        // Verify chained/relative symlinks cannot escape `canonical_tmp` once unpacked.
        for walk_entry in walkdir::WalkDir::new(&canonical_tmp) {
            let walk_entry = walk_entry.context("Failed to inspect unpacked sdist entries")?;
            if walk_entry.path_is_symlink() {
                match dunce::canonicalize(walk_entry.path()) {
                    Ok(target) => {
                        if !target.starts_with(&canonical_tmp) {
                            bail!(
                                "Symlink `{}` resolves outside the unpacked source distribution root",
                                walk_entry.path().display()
                            );
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        // Allow harmless dangling relative symlinks (e.g. test fixtures)
                        // as long as their parent and lexically normalized target stay
                        // inside `canonical_tmp`.
                        let link_target = fs::read_link(walk_entry.path()).with_context(|| {
                            format!(
                                "Failed to inspect dangling symlink `{}` in unpacked source distribution",
                                walk_entry.path().display()
                            )
                        })?;
                        if link_target.is_absolute()
                            || link_target.components().any(|c| {
                                matches!(
                                    c,
                                    std::path::Component::RootDir | std::path::Component::Prefix(_)
                                )
                            })
                        {
                            bail!(
                                "Symlink `{}` resolves outside the unpacked source distribution root",
                                walk_entry.path().display()
                            );
                        }
                        let parent = walk_entry
                            .path()
                            .parent()
                            .and_then(|p| dunce::canonicalize(p).ok())
                            .with_context(|| {
                                format!(
                                    "Failed to resolve parent of symlink `{}` in unpacked source distribution",
                                    walk_entry.path().display()
                                )
                            })?;
                        let resolved = super::utils::normalize_path(&parent.join(&link_target));
                        if !resolved.starts_with(&canonical_tmp) {
                            bail!(
                                "Symlink `{}` resolves outside the unpacked source distribution root",
                                walk_entry.path().display()
                            );
                        }
                    }
                    Err(err) => {
                        return Err(err).with_context(|| {
                            format!(
                                "Failed to resolve symlink `{}` in unpacked source distribution",
                                walk_entry.path().display()
                            )
                        });
                    }
                }
            }
        }
    }

    // The sdist contains a single top-level directory named <name>-<version>.
    let mut entries = Vec::new();
    for entry in fs::read_dir(&canonical_tmp).context("Failed to read unpacked sdist directory")? {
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
        1 => dunce::canonicalize(entries[0].path()).with_context(|| {
            format!(
                "Failed to canonicalize unpacked sdist directory {}",
                entries[0].path().display()
            )
        })?,
        n => bail!(
            "Expected exactly one top-level directory in sdist, found {}",
            n
        ),
    };
    if !top_dir.starts_with(&canonical_tmp) {
        bail!("Unpacked sdist root directory escapes temporary unpack directory");
    }

    // Resolve the Cargo.toml path: check pyproject.toml for [tool.maturin.manifest-path],
    // otherwise default to Cargo.toml at the sdist root.
    let pyproject_file = top_dir.join("pyproject.toml");
    let cargo_toml = if pyproject_file.exists() {
        let canonical_pyproject = dunce::canonicalize(&pyproject_file).with_context(|| {
            format!(
                "Failed to resolve pyproject.toml in unpacked sdist at {}",
                pyproject_file.display()
            )
        })?;
        if !canonical_pyproject.starts_with(&top_dir) {
            bail!("`pyproject.toml` in unpacked sdist resolves outside the sdist root");
        }
        if canonical_pyproject.is_file() {
            let pyproject = PyProjectToml::new(&canonical_pyproject)?;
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
        }
    } else {
        top_dir.join("Cargo.toml")
    };
    let cargo_toml = dunce::canonicalize(&cargo_toml).with_context(|| {
        format!(
            "Cargo.toml not found in unpacked sdist at {}",
            cargo_toml.display()
        )
    })?;
    if !cargo_toml.starts_with(&top_dir) {
        bail!("`Cargo.toml` in unpacked sdist resolves outside the sdist root");
    }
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

    #[test]
    fn unpack_sdist_rejects_escaping_symlinks() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let gz = GzEncoder::new(tmp.reopen().unwrap(), Compression::fast());
        let mut tar = tar::Builder::new(gz);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        header.set_cksum();
        tar.append_link(&mut header, "pkg-0.1.0/Cargo.toml", "/etc/hosts")
            .unwrap();
        tar.into_inner().unwrap().finish().unwrap();

        let err = unpack_sdist(tmp.path()).unwrap_err();
        assert!(
            err.to_string().contains("Invalid link target"),
            "unexpected error: {err:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unpack_sdist_allows_dangling_relative_symlink_inside_root() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let gz = GzEncoder::new(tmp.reopen().unwrap(), Compression::fast());
        let mut tar = tar::Builder::new(gz);

        let cargo_toml = b"[package]\nname = \"pkg\"\nversion = \"0.1.0\"\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(cargo_toml.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, "pkg-0.1.0/Cargo.toml", &cargo_toml[..])
            .unwrap();

        let mut link_header = tar::Header::new_gnu();
        link_header.set_entry_type(tar::EntryType::Symlink);
        link_header.set_size(0);
        link_header.set_mode(0o777);
        link_header.set_cksum();
        tar.append_link(&mut link_header, "pkg-0.1.0/tests/broken", "nonexistent")
            .unwrap();
        tar.into_inner().unwrap().finish().unwrap();

        let unpacked = unpack_sdist(tmp.path()).unwrap();
        assert!(unpacked.cargo_toml.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn unpack_sdist_handles_readonly_directory_entries() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::NamedTempFile::new().unwrap();
        let gz = GzEncoder::new(tmp.reopen().unwrap(), Compression::fast());
        let mut tar = tar::Builder::new(gz);

        let mut dir_header = tar::Header::new_gnu();
        dir_header.set_entry_type(tar::EntryType::Directory);
        dir_header.set_size(0);
        dir_header.set_mode(0o555);
        dir_header.set_cksum();
        tar.append_data(&mut dir_header, "pkg-0.1.0/src/", std::io::empty())
            .unwrap();

        let lib_rs = b"pub fn hello() {}\n";
        let mut file_header = tar::Header::new_gnu();
        file_header.set_size(lib_rs.len() as u64);
        file_header.set_mode(0o644);
        file_header.set_cksum();
        tar.append_data(&mut file_header, "pkg-0.1.0/src/lib.rs", &lib_rs[..])
            .unwrap();

        let cargo_toml = b"[package]\nname = \"pkg\"\nversion = \"0.1.0\"\n";
        let mut cargo_header = tar::Header::new_gnu();
        cargo_header.set_size(cargo_toml.len() as u64);
        cargo_header.set_mode(0o644);
        cargo_header.set_cksum();
        tar.append_data(&mut cargo_header, "pkg-0.1.0/Cargo.toml", &cargo_toml[..])
            .unwrap();

        tar.into_inner().unwrap().finish().unwrap();

        let unpacked = unpack_sdist(tmp.path()).unwrap();
        let src_dir = unpacked.cargo_toml.parent().unwrap().join("src");
        assert!(src_dir.join("lib.rs").is_file());
        // Restore write permission so TempDir cleanup succeeds for non-root users.
        fs_err::set_permissions(&src_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}
