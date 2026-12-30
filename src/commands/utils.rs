use anyhow::{Context, Result};
use maturin::{
    BuildOptions, BuildOrchestrator, CargoOptions, OutputOptions, UnpackedSdist, unpack_sdist,
};
use std::path::PathBuf;

/// Result of unpacking an sdist for wheel building
pub struct UnpackedBuild {
    /// Must be kept alive for the duration of the build
    _tmpdir: tempfile::TempDir,
    pub pyproject_toml_path: Option<PathBuf>,
}

/// Build a source distribution directly from a manifest path and output directory.
///
/// With `force_all_features`, `--all-features` is always enabled so that every optional
/// path dependency is packaged (matching PEP 517 `build_sdist` behavior). Otherwise
/// `ProjectResolver` enables `--all-features` only after resolving the manifest and
/// merging `[tool.maturin]` options if optional local path dependencies exist.
pub fn build_sdist_from_manifest(
    manifest_path: Option<PathBuf>,
    out: Option<PathBuf>,
    force_all_features: bool,
    vendor: bool,
) -> Result<PathBuf> {
    let build_options = BuildOptions {
        output: OutputOptions {
            out,
            ..Default::default()
        },
        cargo: CargoOptions {
            manifest_path,
            all_features: force_all_features,
            ..Default::default()
        },
        ..Default::default()
    };
    build_sdist_with_options(build_options, Some(false), !force_all_features, vendor)
}

/// Build a source distribution from the given build options, returning the sdist path.
pub fn build_sdist(build: &BuildOptions, strip: Option<bool>) -> Result<PathBuf> {
    build_sdist_with_options(build.clone(), strip, false, false)
}

fn build_sdist_with_options(
    sdist_options: BuildOptions,
    strip: Option<bool>,
    all_features_for_path_deps: bool,
    vendor: bool,
) -> Result<PathBuf> {
    let sdist_context = sdist_options
        .into_build_context()
        .strip(strip)
        .editable(false)
        .sdist_only(true)
        .all_features_for_path_deps(all_features_for_path_deps)
        .build()?;

    let orchestrator = BuildOrchestrator::new(&sdist_context);
    let sdist = orchestrator
        .build_source_distribution_with_vendor(vendor)?
        .context("Failed to build source distribution, pyproject.toml not found")?;
    Ok(sdist.path)
}

/// Build an sdist, unpack it, and point build options at the unpacked source.
///
/// Returns the sdist path and the temporary directory holding the unpacked tree.
pub fn unpack_sdist_for_build(
    build: &mut BuildOptions,
    strip: Option<bool>,
) -> Result<(PathBuf, UnpackedBuild)> {
    let sdist_path = build_sdist(build, strip)?;
    // Preserve the original output directory so that wheels built
    // from the unpacked sdist still land in the user-visible
    // `target/wheels` (or the explicit `--out` directory) instead
    // of the temporary directory's target.
    if build.output.out.is_none() {
        build.output.out = sdist_path.parent().map(PathBuf::from);
    }
    let UnpackedSdist {
        tmpdir,
        cargo_toml,
        pyproject_toml,
    } = unpack_sdist(&sdist_path)?;
    eprintln!(
        "📦 Building wheels from source distribution at {}",
        cargo_toml.parent().unwrap().display()
    );
    build.cargo.manifest_path = Some(cargo_toml);
    Ok((
        sdist_path,
        UnpackedBuild {
            _tmpdir: tmpdir,
            pyproject_toml_path: Some(pyproject_toml),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn test_unpack_sdist_for_build_preserves_output_dir() {
        let temp_dir = tempfile::tempdir().unwrap();
        let target_dir = dunce::canonicalize(temp_dir.path()).unwrap().join("target");
        let manifest_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("test-crates/hello-world/Cargo.toml");

        let mut build_options = BuildOptions {
            output: OutputOptions {
                out: None,
                ..Default::default()
            },
            cargo: CargoOptions {
                manifest_path: Some(manifest_path),
                quiet: true,
                target_dir: Some(target_dir.clone()),
                ..Default::default()
            },
            ..Default::default()
        };

        let (sdist_path, unpacked) =
            unpack_sdist_for_build(&mut build_options, Some(false)).unwrap();
        assert!(sdist_path.is_file());
        assert_eq!(build_options.output.out, Some(target_dir.join("wheels")));
        let unpacked_manifest =
            dunce::canonicalize(build_options.cargo.manifest_path.as_ref().unwrap()).unwrap();
        let unpacked_root = dunce::canonicalize(unpacked._tmpdir.path()).unwrap();
        assert!(unpacked_manifest.starts_with(&unpacked_root));
    }
}
