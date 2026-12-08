use anyhow::{Context, Result};
use maturin::{
    BuildOptions, BuildOrchestrator, CargoOptions, OutputOptions, UnpackedSdist,
    has_path_dependencies, unpack_sdist,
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
/// path dependency is packaged. PEP 517 `build_sdist` needs this: it only receives a
/// manifest path when one is passed through config-settings, so a path-dependency probe
/// on `./Cargo.toml` would miss crates located via `[tool.maturin] manifest-path` or the
/// `rust/Cargo.toml` layout. Otherwise `--all-features` is enabled only when the crate
/// declares local path dependencies.
pub fn build_sdist_from_manifest(
    manifest_path: Option<PathBuf>,
    out: Option<PathBuf>,
    force_all_features: bool,
) -> Result<PathBuf> {
    let all_features = force_all_features || has_path_dependencies(manifest_path.as_deref());
    let build_options = BuildOptions {
        output: OutputOptions {
            out,
            ..Default::default()
        },
        cargo: CargoOptions {
            manifest_path,
            all_features,
            ..Default::default()
        },
        ..Default::default()
    };
    build_sdist_with_options(build_options, Some(false))
}

/// Build a source distribution from the given build options, returning the sdist path.
pub fn build_sdist(build: &BuildOptions, strip: Option<bool>) -> Result<PathBuf> {
    let mut sdist_options = build.clone();
    if !sdist_options.cargo.all_features
        && sdist_options.cargo.features.is_empty()
        && !sdist_options.cargo.no_default_features
        && has_path_dependencies(sdist_options.cargo.manifest_path.as_deref())
    {
        sdist_options.cargo.all_features = true;
    }
    build_sdist_with_options(sdist_options, strip)
}

fn build_sdist_with_options(sdist_options: BuildOptions, strip: Option<bool>) -> Result<PathBuf> {
    let sdist_context = sdist_options
        .into_build_context()
        .strip(strip)
        .editable(false)
        .sdist_only(true)
        .build()?;

    let orchestrator = BuildOrchestrator::new(&sdist_context);
    let sdist = orchestrator
        .build_source_distribution()?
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
