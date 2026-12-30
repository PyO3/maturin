use crate::module_writer::skip_build_dirs;
use crate::pyproject_toml::Format;
use crate::{ModuleWriter, PyProjectToml, SDistWriter, VirtualWriter};
use anyhow::{Context, Result, bail};
use ignore::WalkBuilder;
use path_slash::PathExt as _;
use pyproject_toml::check_pep639_glob;
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use tracing::{debug, trace};

use super::SdistContext;
use super::cargo_toml_rewrite::parse_toml_file;
use super::utils::{is_compiled_artifact, normalize_path};

pub(super) type PyprojectPathRewrite = (&'static str, String);

fn parent_relative_metadata_path(field: &str, path: &Path) -> Result<bool> {
    if path
        .components()
        .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
    {
        bail!(
            "`{field}` path `{}` must be relative to pyproject.toml",
            path.display()
        );
    }
    Ok(path.components().any(|c| matches!(c, Component::ParentDir)))
}

fn project_metadata_paths(
    project: &pyproject_toml::Project,
) -> Vec<(&'static str, &'static str, &Path)> {
    let mut paths = Vec::new();
    match project.readme.as_ref() {
        Some(pyproject_toml::ReadMe::RelativePath(file)) => {
            paths.push(("readme", "project.readme", Path::new(file.as_str())));
        }
        Some(pyproject_toml::ReadMe::Table {
            file: Some(file), ..
        }) => {
            paths.push(("readme", "project.readme.file", Path::new(file.as_str())));
        }
        _ => {}
    }
    if let Some(pyproject_toml::License::File { file }) = project.license.as_ref() {
        paths.push(("license", "project.license.file", file.as_path()));
    }
    paths
}

/// Add readme/license files referenced from `[project]` metadata.
///
/// Because the generated `pyproject.toml` always lives at the sdist root, a
/// metadata path must be rewritten to the referenced file's archive path when
/// it is parent-relative or `pyproject.toml` was moved up from a workspace
/// member. Otherwise a `README.md` beside the member's `pyproject.toml` would
/// resolve to the workspace root's file. The source is still constrained by
/// `allowed_metadata_root`.
pub(super) fn add_pyproject_metadata_files(
    writer: &mut VirtualWriter<SDistWriter>,
    pyproject: &PyProjectToml,
    ctx: &SdistContext<'_>,
    allowed_metadata_root: &Path,
) -> Result<Vec<PyprojectPathRewrite>> {
    let mut rewrites = Vec::new();
    let Some(project) = pyproject.project.as_ref() else {
        return Ok(rewrites);
    };
    let allowed_metadata_root = dunce::canonicalize(allowed_metadata_root).with_context(|| {
        format!(
            "Failed to resolve allowed metadata root `{}`",
            allowed_metadata_root.display()
        )
    })?;
    let project_root = dunce::canonicalize(&ctx.project_root).with_context(|| {
        format!(
            "Failed to resolve sdist project root `{}`",
            ctx.project_root.display()
        )
    })?;
    let pyproject_dir = dunce::canonicalize(&ctx.pyproject_dir).with_context(|| {
        format!(
            "Failed to resolve pyproject.toml directory `{}`",
            ctx.pyproject_dir.display()
        )
    })?;
    let pyproject_moved = pyproject_dir != project_root;

    for (field, field_name, path) in project_metadata_paths(project) {
        let mut source = ctx.pyproject_dir.join(path);
        let mut target_relative = path.to_path_buf();
        if parent_relative_metadata_path(field_name, path)? || pyproject_moved {
            if ctx.pyproject_dir == ctx.sdist_root {
                bail!(
                    "`{field_name}` path `{}` must not contain `..` when pyproject.toml is already at the sdist root",
                    path.display()
                );
            }
            let canonical_source = dunce::canonicalize(&source).with_context(|| {
                format!(
                    "Failed to resolve `{field_name}` path `{}` (expected at `{}`)",
                    path.display(),
                    source.display()
                )
            })?;
            if !canonical_source.starts_with(&allowed_metadata_root) {
                bail!(
                    "`{field_name}` path `{}` resolves outside allowed metadata root `{}`",
                    path.display(),
                    allowed_metadata_root.display()
                );
            }
            source = canonical_source;
            target_relative = source
                .strip_prefix(&project_root)
                .with_context(|| {
                    format!(
                        "`{field_name}` path `{}` resolves outside sdist project root `{}`",
                        path.display(),
                        project_root.display()
                    )
                })?
                .to_path_buf();
            let rewrite_path = target_relative
                .to_slash()
                .with_context(|| {
                    format!(
                        "`{field_name}` path `{}` is not valid UTF-8",
                        path.display()
                    )
                })?
                .into_owned();
            rewrites.push((field, rewrite_path));
        }

        let target = ctx.root_dir.join(target_relative);
        if !writer.contains_target(&target) {
            writer.add_file(target, source, false)?;
        }
    }
    Ok(rewrites)
}

/// Reject parent-relative pyproject metadata paths for the git sdist generator.
///
/// Git sdists are intentionally faithful to `git ls-files` from the
/// `pyproject.toml` directory. Since `pyproject.toml` must be placed at the
/// sdist root, parent-relative metadata paths cannot remain valid without
/// copying and rewriting extra files outside that file list.
pub(super) fn reject_parent_relative_metadata_paths(pyproject: &PyProjectToml) -> Result<()> {
    let Some(project) = pyproject.project.as_ref() else {
        return Ok(());
    };
    for (_, field_name, path) in project_metadata_paths(project) {
        if parent_relative_metadata_path(field_name, path)? {
            bail!(
                "`{field_name}` path `{}` must not contain `..` when using the git sdist generator",
                path.display()
            );
        }
    }
    Ok(())
}

/// Add pyproject.toml to the sdist (rewriting paths if necessary).
pub(super) fn add_pyproject_toml(
    writer: &mut VirtualWriter<SDistWriter>,
    ctx: &SdistContext<'_>,
    pyproject_toml_path: &Path,
    metadata_rewrites: &[PyprojectPathRewrite],
) -> Result<()> {
    let mut data = parse_toml_file(pyproject_toml_path, "pyproject.toml")?;
    rewrite_cargo_config_paths(
        writer,
        &ctx.pyproject_dir,
        &ctx.project_root,
        ctx.root_dir,
        &mut data,
    )?;
    if ctx.pyproject_dir != ctx.sdist_root {
        let relative_manifest_path = ctx.relative_main_crate_manifest_dir.join("Cargo.toml");
        let python_dir = ctx
            .project
            .project_layout
            .python_dir()
            .unwrap_or(&ctx.project.project_layout.project_root);
        // Compute python-source relative to pyproject_dir.  When python_dir is
        // outside pyproject_dir, compute the path relative to project_root instead.
        let relative_python_source = if python_dir != ctx.pyproject_dir {
            python_dir
                .strip_prefix(&ctx.pyproject_dir)
                .or_else(|_| python_dir.strip_prefix(&ctx.project_root))
                .ok()
                .map(|p| {
                    if p.as_os_str().is_empty() {
                        PathBuf::from(".")
                    } else {
                        p.to_path_buf()
                    }
                })
        } else {
            None
        };
        let rewritten = rewrite_pyproject_toml(
            data,
            pyproject_toml_path,
            &relative_manifest_path,
            relative_python_source.as_deref(),
            metadata_rewrites,
        )?;
        writer.add_bytes(
            ctx.root_dir.join("pyproject.toml"),
            Some(pyproject_toml_path),
            rewritten.as_bytes(),
            false,
        )?;
    } else {
        writer.add_bytes(
            ctx.root_dir.join("pyproject.toml"),
            Some(pyproject_toml_path),
            data.to_string().as_bytes(),
            false,
        )?;
    }
    Ok(())
}

/// Preserve config files at their original archive locations, so paths inside
/// them retain Cargo's config-relative semantics in both standalone and
/// workspace sdists.
fn rewrite_cargo_config_paths(
    writer: &mut VirtualWriter<SDistWriter>,
    pyproject_dir: &Path,
    project_root: &Path,
    root_dir: &Path,
    data: &mut toml_edit::DocumentMut,
) -> Result<()> {
    let Some(configs) = data
        .get_mut("tool")
        .and_then(|tool| tool.get_mut("maturin"))
        .and_then(|maturin| maturin.get_mut("config"))
        .and_then(toml_edit::Item::as_array_mut)
    else {
        return Ok(());
    };
    for config in configs.iter_mut() {
        let value = config
            .as_str()
            .context("`tool.maturin.config` must contain strings")?;
        let source = pyproject_dir.join(value);
        // Cargo accepts both file paths and inline TOML overrides. Check for
        // a file rather than `=`, which is also valid in config filenames.
        // Absolute paths refer to the caller's environment; leave them alone.
        if Path::new(value).is_absolute() || !source.is_file() {
            continue;
        }
        // Normalize only the archive destination. Resolving `..` lexically
        // before opening a source path can select a different file if a
        // preceding component is a symlink.
        let destination = normalize_path(&source);
        let relative = destination.strip_prefix(project_root).with_context(|| {
            format!(
                "Relative Cargo config `{value}` is outside source distribution root `{}`",
                project_root.display()
            )
        })?;
        let target = root_dir.join(relative);
        writer.add_file(&target, &source, false)?;
        if !writer.contains_target(&target) {
            bail!("Cargo config `{value}` is excluded from the source distribution");
        }

        // Cargo bases paths in a config on the parent of its containing
        // directory, before resolving `..`. For `alias/../config.toml`, that
        // base is `alias`, so reducing the reference to `config.toml` changes
        // its meaning. Retain the traversal and the directories it needs.
        let reference = pyproject_dir.strip_prefix(project_root)?.join(value);
        let config_base = reference.parent().and_then(Path::parent);
        let archive_base = relative.parent().and_then(Path::parent);
        let reference = if config_base.map(normalize_path) == archive_base.map(Path::to_path_buf) {
            relative
        } else {
            let mut directory = PathBuf::new();
            for component in reference.components() {
                if component == Component::ParentDir {
                    writer.add_directory(&root_dir.join(&directory))?;
                    if !directory.pop() {
                        bail!(
                            "Cargo config `{value}` traverses outside the source distribution root"
                        );
                    }
                } else {
                    directory.push(component);
                }
            }
            &reference
        };
        *config = toml_edit::Value::from(
            reference
                .to_slash()
                .with_context(|| format!("Cargo config path `{value}` is not valid UTF-8"))?
                .as_ref(),
        );
    }
    Ok(())
}

/// Add python source files to the sdist.
pub(super) fn add_python_sources(
    writer: &mut VirtualWriter<SDistWriter>,
    ctx: &SdistContext<'_>,
) -> Result<()> {
    add_python_sources_from_layout(
        writer,
        &ctx.project.project_layout,
        &ctx.project.target_dir,
        &ctx.pyproject_dir,
        &ctx.project_root,
        ctx.root_dir,
    )
}

pub(super) fn add_python_sources_from_layout(
    writer: &mut VirtualWriter<SDistWriter>,
    project_layout: &crate::ProjectLayout,
    target_dir: &Path,
    pyproject_dir: &Path,
    project_root: &Path,
    root_dir: &Path,
) -> Result<()> {
    let mut python_packages = project_layout.python_package_dirs().to_vec();
    python_packages.extend_from_slice(project_layout.top_level_stubs());
    for package_path in &python_packages {
        trace!("Resolved python package: {}", package_path.display());
    }

    for package in &python_packages {
        for entry in WalkBuilder::new(package)
            .hidden(false)
            .filter_entry(skip_build_dirs(target_dir, &python_packages))
            .build()
        {
            let source = entry?.into_path();
            if is_compiled_artifact(&source)
                || crate::module_writer::is_develop_build_artifact(
                    &source,
                    &project_layout.extension_name,
                )
            {
                debug!("Ignoring {}", source.display());
                continue;
            }
            // When python-source points outside pyproject_dir, strip from
            // project_root instead (issue #2202).
            let relative = source
                .strip_prefix(pyproject_dir)
                .or_else(|_| source.strip_prefix(project_root))
                .with_context(|| {
                    format!(
                        "Python source file `{}` is outside both pyproject dir `{}` and project root `{}`",
                        source.display(),
                        pyproject_dir.display(),
                        project_root.display(),
                    )
                })?;
            if !source.is_dir() {
                writer.add_file(root_dir.join(relative), &source, false)?;
            }
        }
    }

    // A pure-Rust project's type stub is looked up beside `pyproject.toml`,
    // which is at the sdist root even when it was moved up from a workspace
    // member.
    if project_layout.placement.is_wrapped() {
        let stub_name = format!("{}.pyi", project_layout.extension_name);
        let source = project_layout.project_root.join(&stub_name);
        let target = root_dir.join(&stub_name);
        if source.is_file() && !writer.contains_target(&target) {
            writer.add_file(target, &source, false)?;
        }
    }
    Ok(())
}

/// Add `license-files` globs and explicit include patterns from
/// `pyproject.toml` metadata.
///
/// Readme and `license.file` references are handled earlier for Cargo sdists;
/// for git sdists they are expected to come from `git ls-files`.
pub(super) fn add_pyproject_metadata(
    writer: &mut VirtualWriter<SDistWriter>,
    pyproject: &PyProjectToml,
    pyproject_dir: &Path,
    root_dir: &Path,
    python_dir: &Path,
) -> Result<()> {
    if let Some(project) = pyproject.project.as_ref()
        && let Some(license_files) = &project.license_files
    {
        let pyproject_dir_str = pyproject_dir.to_str().with_context(|| {
            format!(
                "project path is not valid UTF-8: {}",
                pyproject_dir.display()
            )
        })?;
        let escaped_pyproject_dir = PathBuf::from(glob::Pattern::escape(pyproject_dir_str));
        let mut seen = HashSet::new();
        for license_glob in license_files {
            check_pep639_glob(license_glob)?;
            for license_path in
                glob::glob(&escaped_pyproject_dir.join(license_glob).to_string_lossy())?
            {
                let license_path = license_path?;
                if !license_path.is_file() {
                    continue;
                }
                let license_path = super::strip_prefix_with_fallback(&license_path, pyproject_dir)?;
                if seen.insert(license_path.clone()) {
                    let target = root_dir.join(&license_path);
                    let source = pyproject_dir.join(&license_path);
                    // A path dependency in a parent directory moves the sdist root up to
                    // its crate, which may already have put the same file at this path.
                    // A file with different content is an error: an explicit license
                    // must never be silently replaced by another crate's file.
                    if let Some(existing) = writer.target_source(&target) {
                        if fs_err::read(existing)? == fs_err::read(&source)? {
                            debug!(
                                "License file `{}` is already in the sdist from `{}`",
                                license_path.display(),
                                existing.display()
                            );
                            continue;
                        }
                        bail!(
                            "`project.license-files` entry `{}` would be packaged at `{}` in the \
                             source distribution, but `{}` was already added at that path with \
                             different content. This usually happens when a path dependency in a \
                             parent directory moves the sdist root up to its crate. Make the two \
                             files identical or rename the license file.",
                            license_path.display(),
                            target.display(),
                            existing.display()
                        );
                    }
                    debug!("Including license file `{}`", license_path.display());
                    writer.add_file(target, source, false)?;
                }
            }
        }
    }

    if let Some(glob_patterns) = pyproject.include() {
        for pattern in glob_patterns
            .iter()
            .filter_map(|glob_pattern| glob_pattern.targets(Format::Sdist))
        {
            eprintln!("📦 Including files matching \"{pattern}\"");
            let matches = crate::module_writer::glob::resolve_include_matches(
                pattern,
                Format::Sdist,
                pyproject_dir,
                python_dir,
            )?;
            for m in matches {
                writer.add_file(root_dir.join(&m.target), m.source, false)?;
            }
        }
    }

    Ok(())
}

/// Rewrite `pyproject.toml` paths for the sdist layout.
///
/// When `pyproject.toml` lives inside the Cargo workspace root (not at the
/// sdist root), we update `tool.maturin.manifest-path` and optionally
/// `tool.maturin.python-source` so they resolve correctly from the new
/// relative position inside the archive.
///
/// `metadata` provides additional rewrites for `[project.readme]` and
/// `[project.license]` `file` paths that were elevated to the sdist root.
fn rewrite_pyproject_toml(
    mut data: toml_edit::DocumentMut,
    pyproject_toml_path: &Path,
    relative_manifest_path: &Path,
    relative_python_source: Option<&Path>,
    metadata_rewrites: &[PyprojectPathRewrite],
) -> Result<String> {
    let tool = data
        .entry("tool")
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_like_mut()
        .with_context(|| {
            format!(
                "`[tool]` must be a table in {}",
                pyproject_toml_path.display()
            )
        })?;
    let maturin = tool
        .entry("maturin")
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_like_mut()
        .with_context(|| {
            format!(
                "`[tool.maturin]` must be a table in {}",
                pyproject_toml_path.display()
            )
        })?;

    maturin.remove("manifest-path");
    let manifest_path_str = relative_manifest_path.to_slash().with_context(|| {
        format!(
            "manifest-path `{}` is not valid UTF-8",
            relative_manifest_path.display()
        )
    })?;
    maturin.insert(
        "manifest-path",
        toml_edit::value(manifest_path_str.as_ref()),
    );

    if let Some(python_source) = relative_python_source {
        maturin.remove("python-source");
        let python_source_str = python_source.to_slash().with_context(|| {
            format!(
                "python-source path `{}` is not valid UTF-8",
                python_source.display()
            )
        })?;
        maturin.insert(
            "python-source",
            toml_edit::value(python_source_str.as_ref()),
        );
    }

    if !metadata_rewrites.is_empty() {
        let project = data
            .entry("project")
            .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
            .as_table_like_mut()
            .with_context(|| {
                format!(
                    "`[project]` must be a table in {}",
                    pyproject_toml_path.display()
                )
            })?;
        for rewrite in metadata_rewrites {
            rewrite_pyproject_field_path(project, rewrite.0, "file", &rewrite.1)?;
        }
    }

    Ok(data.to_string())
}

/// Update a path field in `pyproject.toml`. The string form is replaced
/// wholesale; table or inline-table forms have only their `inner_field`
/// (e.g. `file`) updated so other keys like `content-type` are preserved.
fn rewrite_pyproject_field_path(
    project: &mut dyn toml_edit::TableLike,
    field: &str,
    inner_field: &str,
    new_path: &str,
) -> Result<()> {
    let Some(item) = project.get_mut(field) else {
        return Ok(());
    };
    match item {
        toml_edit::Item::Value(toml_edit::Value::String(s)) => {
            *s = toml_edit::Formatted::new(new_path.to_string());
        }
        toml_edit::Item::Value(toml_edit::Value::InlineTable(table)) => {
            table.insert(
                inner_field,
                toml_edit::Value::String(toml_edit::Formatted::new(new_path.to_string())),
            );
        }
        toml_edit::Item::Table(table) => {
            table.insert(inner_field, toml_edit::value(new_path));
        }
        _ => bail!("unexpected shape for `project.{field}` in pyproject.toml"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Metadata24, ProjectLayout};
    use flate2::read::GzDecoder;
    use fs_err as fs;
    use ignore::overrides::Override;
    use pep440_rs::Version;
    use tar::Archive;
    use tempfile::TempDir;

    #[test]
    fn test_add_python_sources_skips_target_and_cachedir_tag() -> Result<()> {
        use normpath::PathExt as _;

        let temp_dir = TempDir::new()?;
        let project_root = temp_dir
            .path()
            .normalize()?
            .into_path_buf()
            .join("pyo3-mixed-src");
        let pkg_dir = project_root.join("src/pyo3_mixed_src");
        fs::create_dir_all(pkg_dir.join("python_module"))?;
        fs::write(pkg_dir.join("__init__.py"), "")?;
        fs::write(pkg_dir.join("python_module/__init__.py"), "")?;
        fs::write(pkg_dir.join("python_module/double.py"), "")?;

        let target_dir = pkg_dir.join("target");
        fs::create_dir_all(target_dir.join("debug"))?;
        fs::write(target_dir.join("debug/libpyo3_mixed_src.rlib"), "")?;

        let cache_dir = pkg_dir.join("cache");
        fs::create_dir_all(&cache_dir)?;
        fs::write(
            cache_dir.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )?;
        fs::write(cache_dir.join("stale.txt"), "skip")?;

        let layout = ProjectLayout {
            project_root: project_root.clone(),
            extension_name: "pyo3_mixed_src".to_string(),
            placement: crate::ExtensionPlacement::InPackage(PathBuf::from("pyo3_mixed_src")),
            python: Some(crate::PythonLayout::for_test(
                project_root.join("src"),
                vec![pkg_dir],
            )),
            data: None,
        };
        let metadata = Metadata24::new("pyo3-mixed-src".to_string(), Version::new([2, 1, 3]));
        let out_dir = temp_dir.path().join("dist");
        let sdist = SDistWriter::new(&out_dir, &metadata, None)?;
        let mut writer = VirtualWriter::new(sdist, Override::empty());
        let root_dir = PathBuf::from("pyo3_mixed_src-2.1.3");
        add_python_sources_from_layout(
            &mut writer,
            &layout,
            &target_dir,
            &project_root,
            &project_root,
            &root_dir,
        )?;
        let pkg_info = root_dir.join("PKG-INFO");
        writer.add_bytes(&pkg_info, None, b"Metadata-Version: 2.4\n", false)?;
        let sdist_path = writer.finish(&pkg_info)?;

        let mut archive = Archive::new(GzDecoder::new(fs::File::open(&sdist_path)?));
        let mut package_files = Vec::new();
        for entry in archive.entries()? {
            let path = entry?.path()?.to_string_lossy().into_owned();
            if path.starts_with("pyo3_mixed_src-2.1.3/src/pyo3_mixed_src/") {
                package_files.push(path);
            }
        }
        assert_eq!(
            package_files,
            [
                "pyo3_mixed_src-2.1.3/src/pyo3_mixed_src/__init__.py",
                "pyo3_mixed_src-2.1.3/src/pyo3_mixed_src/python_module/__init__.py",
                "pyo3_mixed_src-2.1.3/src/pyo3_mixed_src/python_module/double.py",
            ]
        );
        Ok(())
    }

    #[test]
    fn rewrite_cargo_config_paths_rewrites_relative_parent_equals_and_inline_configs() -> Result<()>
    {
        let temp_dir = TempDir::new()?;
        let inline_config = "env.MATURIN_SDIST_INLINE=\"enabled\"";
        let cases = [
            (
                "rel",
                true,
                "config/overrides.toml",
                "py/config/overrides.toml",
            ),
            (
                "eq",
                true,
                "config/overrides=sdist.toml",
                "py/config/overrides=sdist.toml",
            ),
            (
                "parent",
                true,
                "../config/overrides.toml",
                "config/overrides.toml",
            ),
            (
                "top",
                false,
                "config/overrides.toml",
                "config/overrides.toml",
            ),
        ];

        for (id, workspace_member, config_path, expected_packaged_path) in cases {
            let workspace = temp_dir.path().join(format!("ws_{id}"));
            let pyproject_dir = if workspace_member {
                workspace.join("py")
            } else {
                workspace.clone()
            };
            fs::create_dir_all(&pyproject_dir)?;
            let config_file = pyproject_dir.join(config_path);
            fs::create_dir_all(config_file.parent().unwrap())?;
            fs::write(&config_file, "[net]\noffline = true\n")?;

            let mut doc: toml_edit::DocumentMut = format!(
                "[tool.maturin]\nconfig = {}\n",
                serde_json::json!([config_path, inline_config])
            )
            .parse()?;
            let metadata = Metadata24::new("py".to_string(), Version::new([0, 1, 0]));
            let out_dir = temp_dir.path().join(format!("dist_{id}"));
            let sdist = SDistWriter::new(&out_dir, &metadata, None)?;
            let mut writer = VirtualWriter::new(sdist, Override::empty());
            let root_dir = PathBuf::from("py-0.1.0");

            rewrite_cargo_config_paths(
                &mut writer,
                &pyproject_dir,
                &workspace,
                &root_dir,
                &mut doc,
            )?;

            let parsed: toml::Value = toml::from_str(&doc.to_string())?;
            assert_eq!(
                parsed["tool"]["maturin"]["config"][0].as_str(),
                Some(expected_packaged_path),
                "case {id}"
            );
            assert_eq!(
                parsed["tool"]["maturin"]["config"][1].as_str(),
                Some(inline_config),
                "case {id}"
            );
            assert!(writer.contains_target(root_dir.join(expected_packaged_path)));
        }

        let outside_ws = temp_dir.path().join("ws_outside");
        fs::create_dir_all(&outside_ws)?;
        let outside_cfg = temp_dir.path().join("outside.toml");
        fs::write(&outside_cfg, "[net]\noffline = true\n")?;
        let mut bad_doc: toml_edit::DocumentMut =
            "[tool.maturin]\nconfig = [\"../outside.toml\"]\n".parse()?;
        let metadata = Metadata24::new("py".to_string(), Version::new([0, 1, 0]));
        let sdist = SDistWriter::new(temp_dir.path().join("dist_outside"), &metadata, None)?;
        let mut writer = VirtualWriter::new(sdist, Override::empty());
        let err = rewrite_cargo_config_paths(
            &mut writer,
            &outside_ws,
            &outside_ws,
            Path::new("py-0.1.0"),
            &mut bad_doc,
        )
        .unwrap_err();
        assert!(err.to_string().contains("outside source distribution root"));

        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rewrite_cargo_config_paths_preserves_symlink_parent_traversal_and_directory() -> Result<()> {
        for workspace_member in [false, true] {
            let temp_dir = TempDir::new()?;
            let workspace = temp_dir.path().join("workspace");
            let pyproject_dir = if workspace_member {
                workspace.join("py")
            } else {
                workspace.clone()
            };
            fs::create_dir_all(&pyproject_dir)?;
            let shared = temp_dir.path().join("shared");
            fs::create_dir_all(shared.join("deep"))?;
            fs::os::unix::fs::symlink(shared.join("deep"), pyproject_dir.join("alias"))?;
            let good_config = "[env]\nMATURIN_CONFIG_CONTENT = \"good\"\n";
            fs::write(shared.join("overrides.toml"), good_config)?;
            fs::write(
                pyproject_dir.join("overrides.toml"),
                "[env]\nMATURIN_CONFIG_CONTENT = \"bad\"\n",
            )?;

            let mut doc: toml_edit::DocumentMut =
                "[tool.maturin]\nconfig = [\"alias/../overrides.toml\"]\n".parse()?;
            let metadata = Metadata24::new("py".to_string(), Version::new([0, 1, 0]));
            let out_dir = temp_dir.path().join("dist");
            let sdist = SDistWriter::new(&out_dir, &metadata, None)?;
            let mut writer = VirtualWriter::new(sdist, Override::empty());
            let root_dir = PathBuf::from("py-0.1.0");

            rewrite_cargo_config_paths(
                &mut writer,
                &pyproject_dir,
                &workspace,
                &root_dir,
                &mut doc,
            )?;
            let pkg_info = root_dir.join("PKG-INFO");
            writer.add_bytes(&pkg_info, None, b"Metadata-Version: 2.4\n", false)?;
            let sdist_path = writer.finish(&pkg_info)?;

            let parsed: toml::Value = toml::from_str(&doc.to_string())?;
            let expected_ref = if workspace_member {
                "py/alias/../overrides.toml"
            } else {
                "alias/../overrides.toml"
            };
            assert_eq!(
                parsed["tool"]["maturin"]["config"][0].as_str(),
                Some(expected_ref)
            );

            let extracted = temp_dir.path().join("extracted");
            Archive::new(GzDecoder::new(fs::File::open(&sdist_path)?)).unpack(&extracted)?;
            let packaged_project = if workspace_member {
                extracted.join("py-0.1.0/py")
            } else {
                extracted.join("py-0.1.0")
            };
            assert_eq!(
                fs::read_to_string(packaged_project.join("overrides.toml"))?,
                good_config
            );
            assert!(packaged_project.join("alias").is_dir());
        }
        Ok(())
    }

    #[test]
    fn test_add_python_sources_skips_compiled_artifacts() -> Result<()> {
        use normpath::PathExt as _;

        let temp_dir = TempDir::new()?;
        let project_root = temp_dir.path().normalize()?.into_path_buf().join("pkg");
        let pkg_dir = project_root.join("my_pkg");
        fs::create_dir_all(&pkg_dir)?;
        fs::write(pkg_dir.join("__init__.py"), "")?;
        for artifact in ["mod.pyc", "mod.pyo", "ext.pyd", "ext.so", "UPPER.PYC"] {
            fs::write(pkg_dir.join(artifact), b"compiled")?;
        }

        let layout = ProjectLayout {
            project_root: project_root.clone(),
            extension_name: "my_pkg".to_string(),
            placement: crate::ExtensionPlacement::InPackage(PathBuf::from("my_pkg")),
            python: Some(crate::PythonLayout::for_test(
                project_root.clone(),
                vec![pkg_dir],
            )),
            data: None,
        };
        let metadata = Metadata24::new("my-pkg".to_string(), Version::new([0, 1, 0]));
        let out_dir = temp_dir.path().join("dist");
        let sdist = SDistWriter::new(&out_dir, &metadata, None)?;
        let mut writer = VirtualWriter::new(sdist, Override::empty());
        let root_dir = PathBuf::from("my_pkg-0.1.0");
        let target_dir = project_root.join("target");
        add_python_sources_from_layout(
            &mut writer,
            &layout,
            &target_dir,
            &project_root,
            &project_root,
            &root_dir,
        )?;
        let pkg_info = root_dir.join("PKG-INFO");
        writer.add_bytes(&pkg_info, None, b"Metadata-Version: 2.4\n", false)?;
        let sdist_path = writer.finish(&pkg_info)?;

        let mut archive = Archive::new(GzDecoder::new(fs::File::open(&sdist_path)?));
        let mut package_files = Vec::new();
        for entry in archive.entries()? {
            let path = entry?.path()?.to_string_lossy().into_owned();
            if path.starts_with("my_pkg-0.1.0/my_pkg/") {
                package_files.push(path);
            }
        }
        assert_eq!(package_files, ["my_pkg-0.1.0/my_pkg/__init__.py"]);
        Ok(())
    }

    #[test]
    fn test_rewrite_pyproject_toml_updates_manifest_python_source_and_metadata() -> Result<()> {
        let doc: toml_edit::DocumentMut = indoc::indoc!(
            r#"
            [project]
            name = "my-pkg"
            version = "0.1.0"
            readme = "../README.md"

            [project.license]
            file = "../LICENSE"

            [tool.maturin]
            bindings = "bin"
            "#
        )
        .parse()?;

        let rewritten = rewrite_pyproject_toml(
            doc,
            Path::new("crates/my-pkg/pyproject.toml"),
            Path::new("crates/my-pkg/Cargo.toml"),
            Some(Path::new("src")),
            &[
                ("readme", "README.md".to_string()),
                ("license", "LICENSE".to_string()),
            ],
        )?;
        let parsed: toml::Value = toml::from_str(&rewritten)?;
        assert_eq!(
            parsed["tool"]["maturin"]["manifest-path"].as_str(),
            Some("crates/my-pkg/Cargo.toml")
        );
        assert_eq!(
            parsed["tool"]["maturin"]["python-source"].as_str(),
            Some("src")
        );
        assert_eq!(parsed["project"]["readme"].as_str(), Some("README.md"));
        assert_eq!(
            parsed["project"]["license"]["file"].as_str(),
            Some("LICENSE")
        );
        Ok(())
    }
}
