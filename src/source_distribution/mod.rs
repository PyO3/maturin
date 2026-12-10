mod cargo_toml_rewrite;
mod lockfile;
mod path_deps;
mod pyproject;
mod unpack;
mod utils;

use crate::pyproject_toml::SdistGenerator;
use crate::{Metadata24, ModuleWriter, PyProjectToml, SDistWriter, VirtualWriter};
use anyhow::{Context, Result, bail};
use cargo_metadata::camino::{self, Utf8Path};
use ignore::overrides::Override;
use normpath::PathExt as _;
use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str;
use tracing::{debug, trace, warn};

use self::cargo_toml_rewrite::{
    WorkspaceManifestInheritance, parse_toml_file, parse_workspace_manifest_inheritance,
    resolve_workspace_inheritance, rewrite_cargo_toml, rewrite_cargo_toml_package_field,
    rewrite_cargo_toml_targets, strip_non_workspace_tables,
};
pub use self::path_deps::{PathDependency, find_path_deps};
use self::pyproject::{
    add_pyproject_metadata, add_pyproject_metadata_files, add_pyproject_toml, add_python_sources,
    reject_parent_relative_metadata_paths,
};
pub use self::unpack::{UnpackedSdist, unpack_sdist};
use self::utils::{common_path_prefix, is_compiled_artifact, normalize_path};

/// A file (readme or license) referenced by a Cargo.toml manifest field that
/// has been resolved to an absolute path and is ready to be added to the sdist.
#[derive(Debug)]
struct ManifestAsset {
    /// Absolute path to the resolved file on disk.
    source: PathBuf,
    /// Just the filename, used to rewrite the Cargo.toml field so it points
    /// to the copy placed next to the manifest inside the sdist.
    filename: String,
}

/// Resolve a manifest-referenced file (readme or license-file) to an absolute
/// path and validate it is within the allowed root (if given).
///
/// The file is **not** added to the writer here — the caller adds it to the
/// sdist at the appropriate target path.
fn resolve_manifest_asset(
    manifest_dir: &Path,
    field_value: &Path,
    kind: &str,
    allowed_root: Option<&Path>,
) -> Result<ManifestAsset> {
    let file = manifest_dir.join(field_value);
    let abs_file = file
        .normalize()
        .with_context(|| {
            format!(
                "{kind} path `{}` does not exist or is invalid",
                file.display()
            )
        })?
        .into_path_buf();
    if let Some(allowed_root) = allowed_root {
        let allowed_root = allowed_root
            .normalize()
            .with_context(|| {
                format!(
                    "allowed root `{}` does not exist or is invalid",
                    allowed_root.display()
                )
            })?
            .into_path_buf();
        if !abs_file.starts_with(&allowed_root) {
            bail!(
                "{kind} path `{}` resolves outside allowed root `{}`",
                file.display(),
                allowed_root.display()
            );
        }
    }
    let filename = file
        .file_name()
        .and_then(OsStr::to_str)
        .with_context(|| format!("{kind} path `{}` has no filename", file.display()))?
        .to_string();
    Ok(ManifestAsset {
        source: abs_file,
        filename,
    })
}

/// Resolve a manifest asset and immediately add it to the sdist writer.
fn resolve_and_add_manifest_asset(
    writer: &mut VirtualWriter<SDistWriter>,
    manifest_dir: &Path,
    field_value: &Path,
    target_dir: &Path,
    kind: &str,
    allowed_root: Option<&Path>,
) -> Result<ManifestAsset> {
    let asset = resolve_manifest_asset(manifest_dir, field_value, kind, allowed_root)?;
    writer.add_file(target_dir.join(&asset.filename), &asset.source, false)?;
    Ok(asset)
}

/// Run `cargo package --list --allow-dirty` and return the list of files.
fn cargo_package_file_list(
    manifest_path: &Path,
    package_name: &str,
    target_dir: &Path,
    cargo_options: &crate::CargoOptions,
) -> Result<Vec<String>> {
    debug!(
        "Getting cargo package file list for {}",
        manifest_path.display()
    );
    // A workspace root manifest can select default-members instead of the root
    // package, so select the crate whose files we are actually packaging.
    // Metadata has already resolved the source workspace. Keep its lockfile
    // unchanged while listing files, including with Cargo before 1.87, which
    // does not support `--exclude-lockfile`.
    let args = [
        "package",
        "--list",
        "--allow-dirty",
        "--locked",
        "--package",
        package_name,
        "--manifest-path",
    ];
    let cargo = env::var_os("CARGO")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "cargo".into());
    let output = Command::new(&cargo)
        .args(args)
        .arg(manifest_path)
        .arg("--target-dir")
        .arg(target_dir)
        .args(cargo_options.cargo_config_args())
        .output()
        .with_context(|| {
            format!(
                "Failed to run `cargo {} {}`",
                args.join(" "),
                manifest_path.display()
            )
        })?;
    if !output.status.success() {
        bail!(
            "Failed to query file list from cargo: {}\n--- Manifest path: {}\n--- Stdout:\n{}\n--- Stderr:\n{}",
            output.status,
            manifest_path.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
    if !output.stderr.is_empty() {
        eprintln!(
            "From `cargo {} {}`:",
            args.join(" "),
            manifest_path.display()
        );
        std::io::stderr().write_all(&output.stderr)?;
    }

    let files = str::from_utf8(&output.stdout)
        .context("Cargo printed invalid utf-8 ಠ_ಠ")?
        .lines()
        .map(String::from)
        .collect();
    Ok(files)
}

/// Options that vary between the root crate and path dependencies when
/// adding crate files to the sdist.
struct AddCrateOptions<'a> {
    /// Cargo configuration to preserve when querying the crate's file list.
    cargo_options: &'a crate::CargoOptions,
    /// When true, this is the root crate: rewrite workspace members in
    /// Cargo.toml and skip pyproject.toml (handled separately).
    is_root: bool,
    /// Path deps map — only used for the root crate's workspace.members rewrite.
    known_path_deps: Option<&'a HashMap<String, PathDependency>>,
    /// Path prefixes (relative to the manifest directory) whose files should be
    /// skipped from `cargo package --list` because they are added separately
    /// (e.g. python source directories). See <https://github.com/PyO3/maturin/issues/2383>.
    skip_prefixes: Vec<PathBuf>,
    /// When true, skip writing the (rewritten) Cargo.toml — the workspace
    /// manifest will be added separately with workspace-level rewrites.
    skip_cargo_toml: bool,
    /// Cargo metadata for this crate, used for target discovery and, when needed,
    /// inlining workspace-inherited values.
    package_metadata: &'a cargo_metadata::Package,
    /// Cached inheritance data from the dependency's parent workspace manifest,
    /// used for the pieces cargo metadata does not expose directly.
    workspace_inheritance: Option<&'a WorkspaceManifestInheritance>,
}

/// Copies the files of a single crate to the source distribution.
///
/// Runs `cargo package --list --allow-dirty` to obtain a list of files,
/// rewrites `Cargo.toml` as needed, and adds everything to the writer.
fn add_crate_to_source_distribution(
    writer: &mut VirtualWriter<SDistWriter>,
    manifest_path: &Path,
    prefix: &Path,
    readme: Option<&ManifestAsset>,
    license_file: Option<&ManifestAsset>,
    opts: &AddCrateOptions<'_>,
    target_dir: &Path,
) -> Result<()> {
    let file_list = cargo_package_file_list(
        manifest_path,
        &opts.package_metadata.name,
        target_dir,
        opts.cargo_options,
    )?;

    trace!("File list: {:?}", file_list);

    let manifest_dir = manifest_path.parent().unwrap();
    let target_source: Vec<_> = file_list
        .iter()
        .map(|relative_to_manifest| {
            let relative_to_cwd = manifest_dir.join(relative_to_manifest.as_str());
            (relative_to_manifest.as_str(), relative_to_cwd)
        })
        .filter(|(target, source)| {
            if *target == "Cargo.toml.orig" {
                // Skip generated files. See https://github.com/rust-lang/cargo/issues/7938#issuecomment-593280660
                // and https://github.com/PyO3/maturin/issues/449
                false
            } else if *target == "Cargo.toml" || *target == "Cargo.lock" {
                // Manifests and the authoritative workspace lockfile are added
                // separately. Cargo ignores any leftover member lockfiles.
                false
            } else if opts.is_root && *target == "pyproject.toml" {
                // pyproject.toml is handled separately because it has to be put in the root dir
                // of source distribution
                false
            } else if prefix.components().count() == 1 && *target == "pyproject.toml" {
                // Skip pyproject.toml for cases when the root is in a workspace member and both the
                // member and the root have a pyproject.toml.
                debug!(
                    "Skipping potentially non-main {}",
                    prefix.join(target).display()
                );
                false
            } else if opts
                .skip_prefixes
                .iter()
                .any(|p| Path::new(target).starts_with(p))
            {
                // Skip files that will be added separately (e.g. python source files
                // that are added by the explicit python source loop).
                // See https://github.com/PyO3/maturin/issues/2383
                debug!(
                    "Skipping {} (will be added separately)",
                    prefix.join(target).display()
                );
                false
            } else if is_compiled_artifact(Path::new(target)) {
                // Technically, `cargo package --list` should handle this,
                // but somehow it doesn't on Alpine Linux running in GitHub Actions.
                // See https://github.com/PyO3/maturin/pull/1255#issuecomment-1308838786
                debug!("Ignoring {}", target);
                false
            } else {
                // Use `is_file` instead of `exists` to work around cargo bug:
                // https://github.com/rust-lang/cargo/issues/16465
                source.is_file() && !writer.exclude(source) && !writer.exclude(prefix.join(target))
            }
        })
        .collect();

    let packaged_files: HashSet<PathBuf> = target_source
        .iter()
        .map(|(target, _)| normalize_path(Path::new(target)))
        .collect();

    // Filter out files that were already added by resolve_and_add_manifest_asset
    // (e.g. readme or license-file from Cargo.toml pointing outside the crate).
    // `cargo package --list` may include a local copy at the same target path,
    // causing a duplicate. See https://github.com/PyO3/maturin/issues/2358
    let target_source: Vec<_> = target_source
        .into_iter()
        .filter(|(target, _)| !writer.contains_target(prefix.join(target)))
        .collect();

    // Write the (potentially rewritten) Cargo.toml
    if !opts.skip_cargo_toml {
        let mut document = parse_toml_file(manifest_path, "Cargo.toml")?;
        rewrite_cargo_toml_package_field(
            &mut document,
            manifest_path,
            "readme",
            readme.map(|a| a.filename.as_str()),
        )?;
        rewrite_cargo_toml_package_field(
            &mut document,
            manifest_path,
            "license-file",
            license_file.map(|a| a.filename.as_str()),
        )?;
        if let Some(known_path_deps) = opts.known_path_deps {
            rewrite_cargo_toml(&mut document, manifest_path, known_path_deps)?;
        }
        if opts.workspace_inheritance.is_some() {
            resolve_workspace_inheritance(
                &mut document,
                opts.package_metadata,
                opts.workspace_inheritance,
            )?;
        }
        rewrite_cargo_toml_targets(
            &mut document,
            manifest_path,
            opts.package_metadata,
            &packaged_files,
        )?;
        let cargo_toml_path = prefix.join(manifest_path.file_name().unwrap());
        writer.add_bytes(
            cargo_toml_path,
            Some(manifest_path),
            document.to_string().as_bytes(),
            false,
        )?;
    }

    for (target, source) in target_source {
        writer.add_file(prefix.join(target), source, false)?;
    }

    Ok(())
}

/// Copies git-tracked files to a source distribution.
///
/// Runs `git ls-files -z` to obtain a list of files to package.
fn add_git_tracked_files_to_sdist(
    pyproject_toml_path: &Path,
    writer: &mut VirtualWriter<SDistWriter>,
    prefix: impl AsRef<Path>,
) -> Result<()> {
    let pyproject_dir = pyproject_toml_path.parent().unwrap();
    let output = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(pyproject_dir)
        .output()
        .context("Failed to run `git ls-files -z`")?;
    if !output.status.success() {
        bail!(
            "Failed to query file list from git: {}\n--- Project Path: {}\n--- Stdout:\n{}\n--- Stderr:\n{}",
            output.status,
            pyproject_dir.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    let prefix = prefix.as_ref();
    let file_paths = str::from_utf8(&output.stdout)
        .context("git printed invalid utf-8 ಠ_ಠ")?
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(Path::new);
    for source in file_paths {
        let full_path = pyproject_dir.join(source);
        // Skip directories (e.g. git submodules) and deleted-in-worktree entries
        if !full_path.is_file() {
            debug!(
                "Skipping non-file git tracked entry {}",
                full_path.display()
            );
            continue;
        }
        writer.add_file(prefix.join(source), full_path, false)?;
    }
    Ok(())
}

/// Shared context for building a source distribution from cargo packages.
///
/// Groups the common parameters needed when adding crates and path dependencies
/// to the sdist, avoiding excessive argument counts.
struct SdistContext<'a> {
    project: &'a crate::ProjectContext,
    root_dir: &'a Path,
    workspace_root: &'a Utf8Path,
    workspace_manifest_path: camino::Utf8PathBuf,
    known_path_deps: HashMap<String, PathDependency>,
    sdist_root: PathBuf,
    abs_manifest_dir: PathBuf,
    relative_main_crate_manifest_dir: PathBuf,
    project_root: PathBuf,
    pyproject_dir: PathBuf,
    workspace_manifest_cache: HashMap<PathBuf, WorkspaceManifestInheritance>,
}
impl<'a> SdistContext<'a> {
    fn new(
        project: &'a crate::ProjectContext,
        pyproject_toml_path: &Path,
        root_dir: &'a Path,
    ) -> Result<Self> {
        let manifest_path = &project.manifest_path;
        let workspace_root = &project.cargo_metadata.workspace_root;
        let workspace_manifest_path = workspace_root.join("Cargo.toml");

        let known_path_deps = find_path_deps(&project.cargo_metadata)?;
        debug!(
            "Found path dependencies: {:?}",
            known_path_deps.keys().collect::<Vec<_>>()
        );

        let sdist_root = compute_sdist_root(
            workspace_root,
            pyproject_toml_path,
            &project.project_layout.python_dir,
            &known_path_deps,
        )?;
        debug!("Found sdist root: {}", sdist_root.display());

        let abs_manifest_path = manifest_path
            .normalize()
            .with_context(|| {
                format!(
                    "manifest path `{}` does not exist or is invalid",
                    manifest_path.display()
                )
            })?
            .into_path_buf();
        let abs_manifest_dir = abs_manifest_path
            .parent()
            .with_context(|| {
                format!(
                    "manifest path `{}` has no parent directory",
                    abs_manifest_path.display()
                )
            })?
            .to_path_buf();
        let manifest_parent = manifest_path.parent().with_context(|| {
            format!(
                "manifest path `{}` has no parent directory",
                manifest_path.display()
            )
        })?;
        let relative_main_crate_manifest_dir =
            strip_prefix_with_fallback(manifest_parent, &sdist_root)?.to_path_buf();
        let project_root = compute_project_root(pyproject_toml_path, &sdist_root)?.to_path_buf();
        let pyproject_dir = pyproject_toml_path
            .parent()
            .with_context(|| {
                format!(
                    "pyproject.toml path `{}` has no parent directory",
                    pyproject_toml_path.display()
                )
            })?
            .to_path_buf();
        let workspace_manifest_cache =
            build_workspace_manifest_cache(&known_path_deps, workspace_root)?;

        Ok(Self {
            project,
            root_dir,
            workspace_root,
            workspace_manifest_path,
            known_path_deps,
            sdist_root,
            abs_manifest_dir,
            relative_main_crate_manifest_dir,
            project_root,
            pyproject_dir,
            workspace_manifest_cache,
        })
    }
}

fn build_workspace_manifest_cache(
    known_path_deps: &HashMap<String, PathDependency>,
    root_workspace: &Utf8Path,
) -> Result<HashMap<PathBuf, WorkspaceManifestInheritance>> {
    let mut cache = HashMap::new();
    for path_dep in known_path_deps.values() {
        if path_dep.workspace_root.as_path() == root_workspace.as_std_path() {
            continue;
        }
        let workspace_manifest_path = path_dep.workspace_root.join("Cargo.toml");
        if cache.contains_key(&workspace_manifest_path) {
            continue;
        }
        cache.insert(
            workspace_manifest_path.clone(),
            parse_workspace_manifest_inheritance(&workspace_manifest_path)?,
        );
    }
    Ok(cache)
}

pub(super) fn strip_prefix_with_fallback(path: &Path, prefix: &Path) -> Result<PathBuf> {
    if let Ok(rel) = path.strip_prefix(prefix) {
        return Ok(rel.to_path_buf());
    }
    if let (Ok(norm_path), Ok(norm_prefix)) = (path.normalize(), prefix.normalize())
        && let Ok(rel) = norm_path.as_path().strip_prefix(norm_prefix.as_path())
    {
        return Ok(rel.to_path_buf());
    }
    bail!(
        "Path `{}` is not under `{}`",
        path.display(),
        prefix.display()
    );
}

/// Resolve sdist_root — the common ancestor of all files that need to be in the sdist.
fn compute_sdist_root(
    workspace_root: &Utf8Path,
    pyproject_toml_path: &Path,
    python_dir: &Path,
    known_path_deps: &HashMap<String, PathDependency>,
) -> Result<PathBuf> {
    let norm_workspace = workspace_root
        .as_std_path()
        .normalize()
        .map(|p| p.into_path_buf())
        .unwrap_or_else(|_| workspace_root.as_std_path().to_path_buf());
    let mut sdist_root = common_path_prefix(workspace_root.as_std_path(), pyproject_toml_path)
        .filter(|p| p.parent().is_some())
        .or_else(|| common_path_prefix(&norm_workspace, pyproject_toml_path))
        .or_else(|| common_path_prefix(workspace_root.as_std_path(), pyproject_toml_path))
        .with_context(|| {
            format!(
                "Failed to determine common path prefix of workspace root `{}` and pyproject.toml `{}`",
                workspace_root,
                pyproject_toml_path.display()
            )
        })?;
    for path_dep in known_path_deps.values() {
        let dep_dir = path_dep.manifest_path.parent().with_context(|| {
            format!(
                "Path dependency manifest `{}` has no parent directory",
                path_dep.manifest_path.display()
            )
        })?;
        let norm_dep_dir = dep_dir
            .normalize()
            .map(|p| p.into_path_buf())
            .unwrap_or_else(|_| dep_dir.to_path_buf());
        if let Some(prefix) = common_path_prefix(&sdist_root, dep_dir)
            .filter(|p| p.parent().is_some())
            .or_else(|| common_path_prefix(&sdist_root, &norm_dep_dir))
            .or_else(|| common_path_prefix(&sdist_root, dep_dir))
        {
            sdist_root = prefix;
        } else {
            bail!("Failed to determine common path prefix of path dependencies");
        }
    }
    // Expand sdist_root to also cover python_dir when python-source points
    // outside the workspace/pyproject directory tree (issue #2202).
    if !python_dir.starts_with(&sdist_root)
        && let Some(prefix) = common_path_prefix(&sdist_root, python_dir)
    {
        sdist_root = prefix;
    }
    Ok(sdist_root)
}

/// Determine the outermost project root for computing relative paths inside
/// the sdist. This covers both pyproject.toml and the sdist_root.
fn compute_project_root<'a>(
    pyproject_toml_path: &'a Path,
    sdist_root: &'a Path,
) -> Result<&'a Path> {
    let pyproject_root = pyproject_toml_path.parent().with_context(|| {
        format!(
            "pyproject.toml path `{}` has no parent directory",
            pyproject_toml_path.display()
        )
    })?;
    if pyproject_root == sdist_root || pyproject_root.starts_with(sdist_root) {
        Ok(sdist_root)
    } else if sdist_root.starts_with(pyproject_root) {
        Ok(pyproject_root)
    } else {
        bail!(
            "pyproject.toml directory `{}` and sdist root `{}` do not share a containment relationship",
            pyproject_root.display(),
            sdist_root.display()
        );
    }
}

/// Add a single path dependency to the sdist.
fn add_path_dep(
    writer: &mut VirtualWriter<SDistWriter>,
    ctx: &SdistContext<'_>,
    name: &str,
    path_dep: &PathDependency,
) -> Result<()> {
    debug!(
        "Adding path dependency: {} at {}",
        name,
        path_dep.manifest_path.display()
    );
    let path_dep_manifest_dir = path_dep.manifest_path.parent().with_context(|| {
        format!(
            "Path dependency manifest `{}` has no parent directory",
            path_dep.manifest_path.display()
        )
    })?;
    let relative_path_dep_manifest_dir =
        strip_prefix_with_fallback(path_dep_manifest_dir, &ctx.sdist_root)?;
    // we may need to rewrite workspace Cargo.toml later so don't add it to sdist yet
    let skip_cargo_toml =
        ctx.workspace_manifest_path.as_std_path() == path_dep.manifest_path.as_path();

    // Handle possible relative readme / license-file fields in Cargo.toml
    let target_dir = ctx.root_dir.join(&relative_path_dep_manifest_dir);
    let readme = path_dep
        .readme
        .as_ref()
        .map(|readme| {
            resolve_and_add_manifest_asset(
                writer,
                path_dep_manifest_dir,
                readme,
                &target_dir,
                "readme",
                None,
            )
        })
        .transpose()?;
    let license_file = path_dep
        .license_file
        .as_ref()
        .map(|lf| {
            resolve_and_add_manifest_asset(
                writer,
                path_dep_manifest_dir,
                lf,
                &target_dir,
                "license-file",
                Some(&path_dep.workspace_root),
            )
        })
        .transpose()?;

    // Check if the dependency's workspace manifest is outside the sdist root.
    // When it is, we need to inline workspace-inherited fields since we can't
    // include the parent workspace manifest in the sdist.
    let has_different_workspace =
        path_dep.workspace_root.as_path() != ctx.workspace_root.as_std_path();
    let path_dep_workspace_manifest =
        has_different_workspace.then(|| path_dep.workspace_root.join("Cargo.toml"));
    let workspace_outside_sdist = path_dep_workspace_manifest
        .as_ref()
        .is_some_and(|m| strip_prefix_with_fallback(m, &ctx.sdist_root).is_err());

    let package_metadata = path_dep
        .resolved_package
        .as_ref()
        .or_else(|| {
            ctx.project
                .cargo_metadata
                .packages
                .iter()
                .find(|pkg| pkg.manifest_path.as_std_path() == path_dep.manifest_path.as_path())
        })
        .with_context(|| {
            format!(
                "Failed to find cargo metadata for path dependency at {}",
                path_dep.manifest_path.display()
            )
        })?;

    add_crate_to_source_distribution(
        writer,
        &path_dep.manifest_path,
        &ctx.root_dir.join(relative_path_dep_manifest_dir),
        readme.as_ref(),
        license_file.as_ref(),
        &AddCrateOptions {
            cargo_options: &ctx.project.cargo_options,
            is_root: false,
            known_path_deps: None,
            skip_prefixes: Vec::new(),
            skip_cargo_toml,
            package_metadata,
            workspace_inheritance: workspace_outside_sdist.then(|| {
                path_dep_workspace_manifest
                    .as_ref()
                    .and_then(|path| ctx.workspace_manifest_cache.get(path.as_path()))
                    .expect("workspace inheritance cache missing entry")
            }),
        },
        &ctx.project.target_dir,
    )
    .with_context(|| {
        format!(
            "Failed to add local dependency {} at {} to the source distribution",
            name,
            path_dep.manifest_path.display()
        )
    })?;

    // Handle different workspace manifest
    if let Some(path_dep_workspace_manifest) = path_dep_workspace_manifest {
        if let Ok(relative_path_dep_workspace_manifest) =
            strip_prefix_with_fallback(&path_dep_workspace_manifest, &ctx.sdist_root)
        {
            writer.add_file(
                ctx.root_dir.join(relative_path_dep_workspace_manifest),
                &path_dep_workspace_manifest,
                false,
            )?;
        } else {
            debug!(
                "Skipping workspace manifest at {} (outside sdist root), \
                 workspace-inherited fields have been inlined",
                path_dep_workspace_manifest.display()
            );
        }
    }
    Ok(())
}

/// Add the root crate's files to the sdist.
fn add_main_crate(writer: &mut VirtualWriter<SDistWriter>, ctx: &SdistContext<'_>) -> Result<()> {
    let manifest_path = &ctx.project.manifest_path;
    let main_crate = ctx
        .project
        .cargo_metadata
        .root_package()
        .context("Expected cargo to return metadata with root_package")?;

    debug!("Adding the main crate {}", manifest_path.display());

    // Resolve readme / license-file
    let target_dir = ctx.root_dir.join(&ctx.relative_main_crate_manifest_dir);
    let readme = main_crate
        .readme
        .as_ref()
        .map(|readme| {
            resolve_and_add_manifest_asset(
                writer,
                &ctx.abs_manifest_dir,
                readme.as_std_path(),
                &target_dir,
                "readme",
                None,
            )
        })
        .transpose()?;
    let license_file = main_crate
        .license_file
        .as_ref()
        .map(|lf| {
            resolve_and_add_manifest_asset(
                writer,
                &ctx.abs_manifest_dir,
                lf.as_std_path(),
                &target_dir,
                "license-file",
                Some(ctx.workspace_root.as_std_path()),
            )
        })
        .transpose()?;

    // Compute python source directories relative to the manifest directory.
    // When the crate is a workspace member in a subdirectory, `cargo package --list`
    // includes python source files that will also be added by the explicit python
    // source loop (relative to pyproject_dir). We skip them here to avoid duplicates.
    // See https://github.com/PyO3/maturin/issues/2383
    let skip_prefixes: Vec<PathBuf> =
        if !ctx.relative_main_crate_manifest_dir.as_os_str().is_empty() {
            let mut prefixes = Vec::new();
            if let Some(python_module) = ctx.project.project_layout.python_module.as_ref()
                && let Ok(rel) = python_module.strip_prefix(&ctx.abs_manifest_dir)
            {
                prefixes.push(rel.to_path_buf());
            }
            for package in &ctx.project.project_layout.python_packages {
                let package_path = ctx.project.project_layout.python_dir.join(package);
                if let Ok(rel) = package_path.strip_prefix(&ctx.abs_manifest_dir)
                    && !prefixes.contains(&rel.to_path_buf())
                {
                    prefixes.push(rel.to_path_buf());
                }
            }
            prefixes
        } else {
            Vec::new()
        };

    add_crate_to_source_distribution(
        writer,
        manifest_path,
        &ctx.root_dir.join(&ctx.relative_main_crate_manifest_dir),
        readme.as_ref(),
        license_file.as_ref(),
        &AddCrateOptions {
            cargo_options: &ctx.project.cargo_options,
            is_root: true,
            known_path_deps: Some(&ctx.known_path_deps),
            skip_prefixes,
            skip_cargo_toml: false,
            package_metadata: main_crate,
            workspace_inheritance: None,
        },
        &ctx.project.target_dir,
    )?;

    Ok(())
}

/// Archive-relative paths needed to reconcile a lockfile with a reduced workspace.
struct SdistCargoLock {
    path: PathBuf,
    manifest_path: PathBuf,
}

impl SdistCargoLock {
    fn update(
        &self,
        writer: &mut VirtualWriter<SDistWriter>,
        cargo_options: &crate::CargoOptions,
    ) -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        writer.write_to_directory(temp_dir.path())?;
        let lockfile_path = temp_dir.path().join(&self.path);
        let original_lockfile = lockfile::parse(&fs_err::read_to_string(&lockfile_path)?)
            .context("Failed to read the source distribution lockfile")?;
        let cargo_bin = env::var_os("CARGO")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "cargo".into());
        let cargo_version = cargo_config2::Config::load_with_options(
            env::current_dir()?,
            cargo_config2::ResolveOptions::default().cargo(&cargo_bin),
        )?
        .cargo_version()?;
        if original_lockfile.version < cargo_lock::ResolveVersion::V4
            && cargo_version.major_minor() >= (1, 78)
        {
            // Cargo can lose legacy Git pins when it must resolve a changed
            // workspace. Give it unambiguous v4 sources in the staged copy.
            // Prebuilt Maturin can run with Cargo older than Maturin's MSRV;
            // leave the staged format alone if that Cargo cannot read v4.
            let mut staged_lockfile = original_lockfile.clone();
            staged_lockfile.version = cargo_lock::ResolveVersion::V4;
            fs_err::write(&lockfile_path, staged_lockfile.to_string())?;
        }

        // Resolve the packaged manifests offline, never the source workspace,
        // so removing workspace members only changes the lockfile in the sdist.
        // Keep the caller's working directory for Cargo config discovery and
        // relative `--config` paths, just like the initial metadata query.
        let resolve_options = crate::CargoOptions {
            // Only the staged lockfile may change. Retain the original feature
            // and platform selection so metadata needs no additional downloads.
            locked: false,
            frozen: false,
            offline: true,
            ..cargo_options.clone()
        };
        let metadata_command = |directory: &Path| -> Result<Command> {
            let mut command = Command::new(&cargo_bin);
            command
                .args(["metadata", "--format-version", "1", "--manifest-path"])
                .arg(directory.join(&self.manifest_path))
                .args(resolve_options.cargo_metadata_args()?)
                .stdout(std::process::Stdio::null());
            Ok(command)
        };
        let output = metadata_command(temp_dir.path())?
            .output()
            .context("Failed to run cargo to update the source distribution lockfile")?;
        if !output.status.success() {
            bail!(
                "Failed to update the source distribution lockfile: {}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        debug!("{}", String::from_utf8_lossy(&output.stderr));
        let updated_contents = fs_err::read_to_string(&lockfile_path)?;
        let mut updated_lockfile = lockfile::parse(&updated_contents)
            .context("Failed to read the updated source distribution lockfile")?;
        lockfile::validate_pins(&original_lockfile, &updated_lockfile)?;
        let contents = if updated_lockfile.version != original_lockfile.version {
            updated_lockfile.version = original_lockfile.version;
            updated_lockfile.to_string()
        } else {
            updated_contents
        };

        writer.replace_file_contents(&self.path, contents.into_bytes())?;
        // Validate a fresh copy of the final archive entries, including any
        // conversion back from the temporary v4 representation. Files created
        // by the first Cargo query must not hide an incomplete archive.
        let validation_dir = tempfile::tempdir()?;
        writer.write_to_directory(validation_dir.path())?;
        let output = metadata_command(validation_dir.path())?
            .arg("--locked")
            .output()
            .context("Failed to run cargo to validate the source distribution lockfile")?;
        if !output.status.success() {
            bail!(
                "Failed to validate the source distribution lockfile: {}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        debug!("{}", String::from_utf8_lossy(&output.stderr));
        Ok(())
    }
}

/// Add Cargo.lock to the sdist and identify workspaces that need it updated.
fn add_cargo_lock(
    writer: &mut VirtualWriter<SDistWriter>,
    ctx: &SdistContext<'_>,
) -> Result<Option<SdistCargoLock>> {
    // Cargo uses one lockfile at the workspace root, ignoring member lockfiles.
    // Its metadata also reports the logical root for standalone crates and
    // symlinked manifests, consistent with `project_root` (#3177).
    let cargo_lock_path = ctx.workspace_root.join("Cargo.lock").into_std_path_buf();
    let cargo_lock_required = ctx.project.cargo_options.locked || ctx.project.cargo_options.frozen;

    if cargo_lock_path.is_file() {
        let relative_cargo_lock = strip_prefix_with_fallback(&cargo_lock_path, &ctx.project_root)?;
        let path = ctx.root_dir.join(relative_cargo_lock);
        writer.add_file(&path, &cargo_lock_path, false)?;

        let metadata = &ctx.project.cargo_metadata;
        let root_package = metadata.root_package().context("Missing root package")?;
        // Keeping the original lockfile after pruning workspace members can
        // invalidate version-qualified dependency references (issue #2609).
        let removed_workspace_member = metadata.packages.iter().any(|package| {
            metadata.workspace_members.contains(&package.id)
                && package.id != root_package.id
                && !ctx
                    .known_path_deps
                    .values()
                    .any(|dep| dep.manifest_path.as_path() == package.manifest_path.as_std_path())
        });
        if removed_workspace_member && writer.contains_target(&path) {
            return Ok(Some(SdistCargoLock {
                path,
                manifest_path: ctx
                    .root_dir
                    .join(&ctx.relative_main_crate_manifest_dir)
                    .join("Cargo.toml"),
            }));
        }
    } else if cargo_lock_required {
        bail!("Cargo.lock is required by `--locked`/`--frozen` but it's not found.");
    } else {
        eprintln!(
            "⚠️  Warning: Cargo.lock is not found, it is recommended \
            to include it in the source distribution"
        );
    }
    Ok(None)
}

/// Add the workspace Cargo.toml (when the crate is a workspace member).
fn add_workspace_manifest(
    writer: &mut VirtualWriter<SDistWriter>,
    ctx: &SdistContext<'_>,
) -> Result<()> {
    // Without the workspace Cargo.toml, cargo can't resolve workspace-level deps.
    // Note: when a crate is `exclude`d from a workspace, `cargo metadata` reports
    // the crate's own directory as `workspace_root`, so this check correctly
    // skips adding the parent workspace Cargo.toml for excluded crates.
    //
    // `abs_manifest_dir` is canonicalized while `workspace_root` (from cargo
    // metadata) is not. Comparing them directly produces a false positive when
    // `Cargo.toml` is a symlink pointing outside the workspace, so use the
    // logical absolute manifest dir from `project.manifest_path` instead
    // (#3177).
    let logical_manifest_dir = ctx
        .project
        .manifest_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| ctx.abs_manifest_dir.clone());
    let is_in_workspace = ctx.workspace_root.as_std_path() != logical_manifest_dir
        && !same_file::is_same_file(ctx.workspace_root.as_std_path(), &logical_manifest_dir)
            .unwrap_or(false);
    if !is_in_workspace {
        return Ok(());
    }

    let relative_workspace_cargo_toml =
        strip_prefix_with_fallback(ctx.workspace_manifest_path.as_std_path(), &ctx.project_root)?;

    // Collect all crates that must remain in `workspace.members`:
    // the known path dependencies plus the main Python binding crate itself.
    let mut deps_to_keep = ctx.known_path_deps.clone();
    let main_member_name =
        strip_prefix_with_fallback(&logical_manifest_dir, ctx.workspace_root.as_std_path())
            .with_context(|| {
                format!(
                    "Failed to strip workspace root `{}` from manifest dir `{}`",
                    ctx.workspace_root,
                    logical_manifest_dir.display()
                )
            })?
            .to_string_lossy()
            .into_owned();
    deps_to_keep.insert(
        main_member_name,
        PathDependency {
            manifest_path: ctx.project.manifest_path.to_path_buf(),
            workspace_root: ctx.workspace_root.as_std_path().to_path_buf(),
            readme: None,
            license_file: None,
            resolved_package: None,
        },
    );

    // Rewrite workspace Cargo.toml to only include relevant members.
    let mut document = parse_toml_file(ctx.workspace_manifest_path.as_std_path(), "Cargo.toml")?;
    rewrite_cargo_toml(
        &mut document,
        ctx.workspace_manifest_path.as_std_path(),
        &deps_to_keep,
    )?;

    // When the workspace root Cargo.toml is also a [package] (virtual
    // workspaces don't have one), the package's source files are typically
    // not included in the sdist. Strip the [package] section so cargo
    // treats it as a virtual workspace.
    let workspace_root_is_path_dep = ctx
        .known_path_deps
        .values()
        .any(|dep| dep.manifest_path.as_path() == ctx.workspace_manifest_path.as_std_path());
    if !workspace_root_is_path_dep && document.contains_key("package") {
        strip_non_workspace_tables(&mut document, ctx.workspace_manifest_path.as_std_path());
    }

    writer.add_bytes(
        ctx.root_dir.join(relative_workspace_cargo_toml),
        Some(ctx.workspace_manifest_path.as_std_path()),
        document.to_string().as_bytes(),
        false,
    )?;
    Ok(())
}

/// Orchestrates adding all cargo package files to the sdist.
///
/// Delegates to focused helpers for each phase:
/// 1. Path dependencies
/// 2. Main crate
/// 3. Cargo.lock
/// 4. Workspace manifest
/// 5. pyproject.toml
/// 6. Python sources
fn add_cargo_package_files_to_sdist(
    project: &crate::ProjectContext,
    pyproject: &PyProjectToml,
    pyproject_toml_path: &Path,
    writer: &mut VirtualWriter<SDistWriter>,
    root_dir: &Path,
) -> Result<Option<SdistCargoLock>> {
    let ctx = SdistContext::new(project, pyproject_toml_path, root_dir)?;
    let workspace_root = project.cargo_metadata.workspace_root.as_std_path();
    let normalized_pyproject_dir = ctx.pyproject_dir.normalize()?.into_path_buf();
    let normalized_workspace_root = workspace_root.normalize()?.into_path_buf();
    let allowed_metadata_root = if normalized_pyproject_dir.starts_with(&normalized_workspace_root)
    {
        workspace_root
    } else {
        &ctx.pyproject_dir
    };

    // 1. Add local path dependencies
    for (name, path_dep) in ctx.known_path_deps.iter() {
        add_path_dep(writer, &ctx, name, path_dep)?;
    }

    // 2. Add the main crate
    add_main_crate(writer, &ctx)?;

    // 3. Add Cargo.lock
    let cargo_lock = add_cargo_lock(writer, &ctx)?;

    // 4. Add workspace Cargo.toml (if applicable)
    add_workspace_manifest(writer, &ctx)?;

    // 5. Add pyproject.toml metadata files and collect path rewrites.
    let metadata_rewrites =
        add_pyproject_metadata_files(writer, pyproject, &ctx, allowed_metadata_root)?;

    // 6. Add pyproject.toml
    add_pyproject_toml(writer, &ctx, pyproject_toml_path, &metadata_rewrites)?;

    // 7. Add python source files
    add_python_sources(writer, &ctx)?;

    Ok(cargo_lock)
}

/// Add every license file recorded in `PKG-INFO` at its `License-File` path.
///
/// `License-File` paths are relative to the sdist root. Explicit
/// `project.license-files` are already copied there by
/// [`add_pyproject_metadata`], but auto-discovered license files and Cargo's
/// `license-file` are only packaged next to their crate, which is not the sdist
/// root when `pyproject.toml` is moved up, e.g. for a cargo workspace member.
///
/// A file already present at the target path is kept, since replacing it could
/// break the crate it was packaged for; we only warn if its content differs.
fn add_license_files(
    writer: &mut VirtualWriter<SDistWriter>,
    metadata24: &Metadata24,
    pyproject_dir: &Path,
    root_dir: &Path,
) -> Result<()> {
    for path in &metadata24.license_files {
        let target = root_dir.join(path);
        let source = metadata24
            .license_file_sources
            .get(path)
            .cloned()
            .unwrap_or_else(|| pyproject_dir.join(path));
        if writer.contains_target(&target) {
            if let Some(existing) = writer.target_source(&target)
                && !matches!(
                    (fs_err::read(existing), fs_err::read(&source)),
                    (Ok(a), Ok(b)) if a == b
                )
            {
                eprintln!(
                    "⚠️  Warning: `License-File: {}` in the source distribution refers to `{}` \
                    instead of `{}`, because a different file was already added at that path",
                    path.display(),
                    existing.display(),
                    source.display()
                );
            }
            continue;
        }
        debug!("Including license file `{}`", path.display());
        writer.add_file(target, source, false)?;
    }
    Ok(())
}

/// Inspect the crate's declared dependencies (without resolving them) to check
/// whether any local path dependencies exist.
///
/// Used by sdist builders to decide whether `--all-features` is needed so that
/// optional path dependencies are included in the source distribution.
pub fn has_path_dependencies(manifest_path: Option<&Path>) -> bool {
    let checked_manifest = manifest_path.unwrap_or_else(|| Path::new("Cargo.toml"));
    let cargo_program = env::var_os("CARGO")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "cargo".into());
    let cargo_metadata_result = cargo_metadata::MetadataCommand::new()
        .cargo_path(cargo_program)
        .manifest_path(checked_manifest)
        .no_deps()
        .verbose(true)
        .exec();

    cargo_metadata_result
        .ok()
        .and_then(|metadata| {
            let checked_manifest = fs_err::canonicalize(checked_manifest).ok()?;
            metadata.packages.into_iter().find(|package| {
                fs_err::canonicalize(&package.manifest_path).ok().as_ref()
                    == Some(&checked_manifest)
            })
        })
        .map(|package| package.dependencies.iter().any(|dep| dep.path.is_some()))
        .unwrap_or(false)
}

/// Creates a source distribution, packing the root crate and all local dependencies
///
/// The source distribution format is specified in
/// [PEP 517 under "build_sdist"](https://www.python.org/dev/peps/pep-0517/#build-sdist)
/// and in
/// https://packaging.python.org/specifications/source-distribution-format/#source-distribution-file-format
pub fn source_distribution(
    project: &crate::ProjectContext,
    artifact: &crate::ArtifactContext,
    pyproject: &PyProjectToml,
    excludes: Override,
) -> Result<PathBuf> {
    let pyproject_toml_path = project
        .pyproject_toml_path
        .normalize()
        .with_context(|| {
            format!(
                "pyproject.toml path `{}` does not exist or is invalid",
                project.pyproject_toml_path.display()
            )
        })?
        .into_path_buf();

    let source_date_epoch: Option<u64> = crate::util::source_date_epoch().and_then(|epoch| {
        u64::try_from(epoch).ok().or_else(|| {
            warn!("SOURCE_DATE_EPOCH={epoch} is negative, ignoring for sdist");
            None
        })
    });

    let metadata24 = &project.metadata24;
    let writer = SDistWriter::new(&artifact.out, metadata24, source_date_epoch)?;
    let mut writer = VirtualWriter::new(writer, excludes);
    let root_dir = PathBuf::from(format!(
        "{}-{}",
        metadata24.get_distribution_escaped(),
        metadata24.get_version_escaped()
    ));

    let pyproject_dir = pyproject_toml_path.parent().unwrap();
    let cargo_lock = match pyproject.sdist_generator() {
        SdistGenerator::Cargo => add_cargo_package_files_to_sdist(
            project,
            pyproject,
            &pyproject_toml_path,
            &mut writer,
            &root_dir,
        )?,
        SdistGenerator::Git => {
            reject_parent_relative_metadata_paths(pyproject)?;
            add_git_tracked_files_to_sdist(&pyproject_toml_path, &mut writer, &root_dir)?;
            None
        }
    };

    add_pyproject_metadata(
        &mut writer,
        pyproject,
        pyproject_dir,
        &root_dir,
        &project.project_layout.python_dir,
    )?;
    add_license_files(&mut writer, metadata24, pyproject_dir, &root_dir)?;

    if let Some(cargo_lock) = cargo_lock {
        cargo_lock.update(&mut writer, &project.cargo_options)?;
    }

    let pkg_info = root_dir.join("PKG-INFO");
    writer.add_bytes(
        &pkg_info,
        None,
        metadata24.to_file_contents()?.as_bytes(),
        false,
    )?;

    let source_distribution_path = writer.finish(&pkg_info)?;

    eprintln!(
        "📦 Built source distribution to {}",
        source_distribution_path.display()
    );

    Ok(source_distribution_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs_err as fs;
    use tempfile::TempDir;

    #[test]
    fn sdist_lockfile_validation_rejects_untracked_workspace_lockfile() {
        let temp_dir = TempDir::new().unwrap();
        let metadata = Metadata24::new("py".to_string(), pep440_rs::Version::new([0, 1, 0]));
        let sdist = SDistWriter::new(temp_dir.path(), &metadata, None).unwrap();
        let mut writer = VirtualWriter::new(sdist, Override::empty());
        for (path, contents) in [
            (
                "py-0.1.0/Cargo.toml",
                "[workspace]\nresolver = \"2\"\nmembers = [\"py\"]\n",
            ),
            (
                "py-0.1.0/py/Cargo.toml",
                "[package]\nname = \"py\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("py-0.1.0/py/src/main.rs", "fn main() {}\n"),
            (
                "py-0.1.0/py/Cargo.lock",
                "version = 3\n[[package]]\nname = \"py\"\nversion = \"0.1.0\"\n",
            ),
        ] {
            writer
                .add_bytes(path, None, contents.as_bytes(), false)
                .unwrap();
        }
        // Reconciliation creates a root lockfile because the archived member
        // lockfile is ignored. Validation must not see that untracked file.
        let lockfile = SdistCargoLock {
            path: PathBuf::from("py-0.1.0/py/Cargo.lock"),
            manifest_path: PathBuf::from("py-0.1.0/py/Cargo.toml"),
        };
        let error = lockfile
            .update(&mut writer, &crate::CargoOptions::default())
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Failed to validate the source distribution lockfile")
        );
    }

    #[test]
    fn test_resolve_manifest_asset_rejects_license_outside_allowed_root() {
        let temp_dir = TempDir::new().unwrap();
        let workspace_root = temp_dir.path().join("workspace");
        let manifest_dir = workspace_root.join("crate");
        fs::create_dir_all(&manifest_dir).unwrap();
        fs::write(temp_dir.path().join("SECRET_LICENSE"), "secret").unwrap();

        let err = resolve_manifest_asset(
            &manifest_dir,
            Path::new("../../SECRET_LICENSE"),
            "license-file",
            Some(&workspace_root),
        )
        .unwrap_err();

        assert!(
            err.to_string().contains("outside allowed root"),
            "unexpected error: {err:#}"
        );
    }
}
