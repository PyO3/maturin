use std::fmt::Write as _;
use std::io::Read as _;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::bail;
use fs_err as fs;
use ignore::WalkBuilder;
use indexmap::IndexMap;
use normpath::PathExt as _;
use tracing::debug;

use crate::Metadata24;
use crate::PyProjectToml;
use crate::archive_source::ArchiveSource;
use crate::archive_source::FileSourceData;
use crate::archive_source::GeneratedSourceData;
use crate::project_layout::ProjectLayout;
use crate::pyproject_toml::Format;
use crate::target::WheelTag;

pub(crate) mod glob;
#[cfg(test)]
mod mock_writer;
mod path_writer;
mod py_preamble;
mod sdist_writer;
mod util;
mod virtual_writer;
mod wheel_writer;

pub use path_writer::PathWriter;
pub use sdist_writer::SDistWriter;
pub use virtual_writer::VirtualWriter;
pub use wheel_writer::WheelWriter;

mod private {
    pub trait Sealed {}
}

/// Allows writing the module to a wheel or add it directly to the virtualenv
pub trait ModuleWriterInternal: private::Sealed {
    /// Adds an entry into the archive
    fn add_entry(&mut self, target: impl AsRef<Path>, source: ArchiveSource) -> Result<()>;
}

/// Extension trait with convenience methods for interacting with a [ModuleWriterInternal]
pub trait ModuleWriter: private::Sealed {
    /// Adds a file with data as content in target relative to the module base path while setting
    /// the appropriate unix permissions
    ///
    /// For generated files, `source` is `None`.
    fn add_bytes(
        &mut self,
        target: impl AsRef<Path>,
        source: Option<&Path>,
        data: impl Into<Vec<u8>>,
        executable: bool,
    ) -> Result<()>;

    /// Copies the source file the target path relative to the module base path while setting
    /// the given unix permissions
    fn add_file(
        &mut self,
        target: impl AsRef<Path>,
        source: impl AsRef<Path>,
        executable: bool,
    ) -> Result<()>;

    /// Add an empty file to the target path
    #[inline]
    fn add_empty_file(&mut self, target: impl AsRef<Path>) -> Result<()> {
        self.add_bytes(target, None, Vec::new(), false)
    }
}

/// This blanket impl makes it impossible to overwrite the methods in [ModuleWriter]
impl<T: ModuleWriterInternal> ModuleWriter for T {
    fn add_bytes(
        &mut self,
        target: impl AsRef<Path>,
        source: Option<&Path>,
        data: impl Into<Vec<u8>>,
        executable: bool,
    ) -> Result<()> {
        self.add_entry(
            target,
            ArchiveSource::Generated(GeneratedSourceData {
                data: data.into(),
                path: source.map(ToOwned::to_owned),
                executable,
            }),
        )
    }

    fn add_file(
        &mut self,
        target: impl AsRef<Path>,
        source: impl AsRef<Path>,
        executable: bool,
    ) -> Result<()> {
        let target = target.as_ref();
        let source = source.as_ref();
        debug!("Adding {} from {}", target.display(), source.display());

        self.add_entry(
            target,
            ArchiveSource::File(FileSourceData {
                path: source.to_path_buf(),
                executable,
            }),
        )
    }
}

/// Returns a filter for [WalkBuilder::filter_entry] that skips the cargo target directory and
/// cache directories tagged with `CACHEDIR.TAG`, unless they contain a python package (#3319)
///
/// See https://bford.info/cachedir/
pub(crate) fn skip_build_dirs(
    target_dir: &Path,
    python_packages: &[PathBuf],
) -> impl Fn(&ignore::DirEntry) -> bool + Send + Sync + 'static {
    let target_dir = target_dir.normalize().ok().map(|dir| dir.into_path_buf());
    let python_packages = python_packages.to_vec();
    move |entry| {
        let is_build_dir = target_dir.as_deref() == Some(entry.path())
            || (entry
                .file_type()
                .is_some_and(|file_type| file_type.is_dir())
                && has_cachedir_tag(entry.path()));
        !is_build_dir
            || python_packages
                .iter()
                .any(|package| package.starts_with(entry.path()))
    }
}

/// Signature that a `CACHEDIR.TAG` file starts with
const CACHEDIR_TAG_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// Whether the directory has a `CACHEDIR.TAG` file starting with the signature
fn has_cachedir_tag(dir: &Path) -> bool {
    let tag = dir.join("CACHEDIR.TAG");
    if !fs::symlink_metadata(&tag).is_ok_and(|metadata| metadata.is_file()) {
        return false;
    }
    let mut signature = [0; CACHEDIR_TAG_SIGNATURE.len()];
    fs::File::open(&tag)
        .and_then(|mut file| file.read_exact(&mut signature))
        .is_ok_and(|()| signature == CACHEDIR_TAG_SIGNATURE)
}

fn build_dir_gitignore(dir: &Path, in_git_repo: bool) -> Option<ignore::gitignore::Gitignore> {
    let mut gb = ignore::gitignore::GitignoreBuilder::new(dir);
    let mut added = false;
    if in_git_repo {
        let gitignore = dir.join(".gitignore");
        if gitignore.is_file() {
            if let Some(err) = gb.add(&gitignore) {
                debug!("Ignoring error in {}: {err}", gitignore.display());
            }
            added = true;
        }
    }
    let ignore_file = dir.join(".ignore");
    if ignore_file.is_file() {
        if let Some(err) = gb.add(&ignore_file) {
            debug!("Ignoring error in {}: {err}", ignore_file.display());
        }
        added = true;
    }
    if !added {
        return None;
    }
    match gb.build() {
        Ok(gi) => Some(gi),
        Err(err) => {
            debug!(
                "Failed to build ignore matcher for {}: {err}",
                dir.display()
            );
            None
        }
    }
}

/// Adds the Python source packages of a project to the writer.
pub(crate) fn write_python_packages(
    writer: &mut impl ModuleWriter,
    project_layout: &ProjectLayout,
    lib_name: Option<&str>,
    target_dir: &Path,
    generate_stubs: bool,
) -> Result<()> {
    let Some(python_dir) = project_layout.python_dir() else {
        return Ok(());
    };
    let python_packages = project_layout.python_package_dirs();
    let stub_layout = generate_stubs.then(|| project_layout.stub_layout());

    // Walk each Python package directory directly rather than walking all of `project_root`.
    // This supports `python-source` directories located outside `project_root` (e.g. `../python`)
    // and avoids scanning unrelated project trees (such as `node_modules` or sibling crates).
    // Keep `.parents(false)` so ancestor ignore files above `project_root` (e.g. a monorepo
    // `.gitignore` ignoring `vendor/`) cannot silently exclude this project's Python sources;
    // instead, apply ignore files only from `project_root` down to `package_root.parent()`.
    let in_git_repo = project_layout
        .project_root
        .ancestors()
        .any(|dir| dir.join(".git").exists() || dir.join(".jj").exists());
    for package_root in python_packages {
        let mut ignore_dirs = Vec::new();
        if let Ok(rel) = package_root.strip_prefix(&project_layout.project_root) {
            let mut cur = project_layout.project_root.clone();
            if rel.components().next().is_some() {
                ignore_dirs.push(cur.clone());
                if let Some(parent_rel) = rel.parent() {
                    for comp in parent_rel.components() {
                        cur.push(comp);
                        ignore_dirs.push(cur.clone());
                    }
                }
            }
        }
        // Build per-directory `Gitignore` matchers anchored at each ancestor dir
        // between `project_root` and `package_root.parent()` so anchored patterns
        // like `pkg/sub` in `project_root/.gitignore` resolve relative to `project_root`
        // rather than `package_root` (unlike `WalkBuilder::add_ignore`).
        let ancestor_ignores: Vec<_> = ignore_dirs
            .iter()
            .filter_map(|dir| build_dir_gitignore(dir, in_git_repo))
            .collect();
        let pkg_root_owned = package_root.clone();
        let child_ignore_cache: std::sync::Mutex<
            std::collections::HashMap<PathBuf, Option<ignore::gitignore::Gitignore>>,
        > = std::sync::Mutex::new(std::collections::HashMap::new());
        let skip_build = skip_build_dirs(target_dir, python_packages);
        let mut builder = WalkBuilder::new(package_root);
        builder
            .hidden(false)
            .parents(false)
            .git_global(false)
            .git_exclude(false)
            .filter_entry(move |entry| {
                if !skip_build(entry) {
                    return false;
                }
                if ancestor_ignores.is_empty() {
                    return true;
                }
                let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
                let ancestor_ignored = ancestor_ignores.iter().rev().find_map(|gi| {
                    match gi.matched_path_or_any_parents(entry.path(), is_dir) {
                        ignore::Match::Ignore(_) => Some(true),
                        ignore::Match::Whitelist(_) => Some(false),
                        ignore::Match::None => None,
                    }
                });
                if ancestor_ignored != Some(true) {
                    return true;
                }
                // Before honoring an ancestor ignore rule, check whether any `.gitignore`
                // / `.ignore` inside `package_root` overrides it with a `!negation` rule
                // (preserving git's child-before-parent precedence).
                let mut cache = child_ignore_cache.lock().unwrap();
                let mut dir = entry.path().parent();
                while let Some(d) = dir {
                    if !d.starts_with(&pkg_root_owned) {
                        break;
                    }
                    let matcher = cache
                        .entry(d.to_path_buf())
                        .or_insert_with(|| build_dir_gitignore(d, in_git_repo));
                    if let Some(gi) = matcher {
                        match gi.matched_path_or_any_parents(entry.path(), is_dir) {
                            ignore::Match::Whitelist(_) => return true,
                            ignore::Match::Ignore(_) => return false,
                            ignore::Match::None => {}
                        }
                    }
                    if d == pkg_root_owned {
                        break;
                    }
                    dir = d.parent();
                }
                false
            });
        for entry in builder.build() {
            let absolute = entry?.into_path();
            if absolute.is_dir() {
                continue;
            }
            let relative = absolute.strip_prefix(python_dir).with_context(|| {
                format!(
                    "Python source file {} is not under python dir {}",
                    absolute.display(),
                    python_dir.display()
                )
            })?;
            if is_develop_build_artifact(relative, &project_layout.extension_name, lib_name) {
                debug!("Ignoring develop build artifact {}", relative.display());
                continue;
            }
            if stub_layout
                .as_ref()
                .is_some_and(|stubs| stubs.contains_stub(relative))
            {
                crate::ui::warning!(
                    "⚠️  Warning: Ignoring the type stub file at {}, stubs are automatically generated instead",
                    relative.display()
                );
                continue;
            }
            let mode = file_permission_mode(&absolute)?;
            writer
                .add_file(relative, &absolute, permission_is_executable(mode))
                .with_context(|| format!("Failed to add file from {}", absolute.display()))?;
        }
    }

    Ok(())
}

/// Adds files matched by `[tool.maturin] include` for wheel builds to the writer.
///
/// Kept separate from [`write_python_packages`] so pure Rust projects (where
/// `project_layout.python_dir()` is `None`) still package wheel `include` files.
pub(crate) fn write_included_files(
    writer: &mut impl ModuleWriter,
    project_layout: &ProjectLayout,
    pyproject_toml: Option<&PyProjectToml>,
) -> Result<()> {
    let Some(pyproject) = pyproject_toml else {
        return Ok(());
    };
    let Some(glob_patterns) = pyproject.include() else {
        return Ok(());
    };
    let project_root = &project_layout.project_root;
    let python_dir = project_layout
        .python_dir()
        .unwrap_or(&project_layout.project_root);
    for pattern in glob_patterns
        .iter()
        .filter_map(|glob_pattern| glob_pattern.targets(Format::Wheel))
    {
        crate::ui::status!("📦 Including files matching \"{pattern}\"");
        let matches =
            glob::resolve_include_matches(pattern, Format::Wheel, project_root, python_dir)?;
        for m in matches {
            let mode = file_permission_mode(m.source.as_ref())?;
            writer.add_file(m.target, m.source, permission_is_executable(mode))?;
        }
    }

    Ok(())
}

/// If any, copies the data files from the data directory, resolving symlinks to their source.
/// We resolve symlinks since we require this rather rigid structure while people might need
/// to save or generate the data in other places
///
/// See https://peps.python.org/pep-0427/#file-contents
pub fn add_data(
    writer: &mut impl ModuleWriter,
    metadata24: &Metadata24,
    data: Option<&Path>,
) -> Result<()> {
    let possible_data_dir_names = ["data", "scripts", "headers", "purelib", "platlib"];
    if let Some(data) = data {
        for subdir in fs::read_dir(data).context("Failed to read data dir")? {
            let subdir = subdir?;
            let dir_name = subdir
                .file_name()
                .to_str()
                .context("Invalid data dir name")?
                .to_string();
            if !subdir.path().is_dir() || !possible_data_dir_names.contains(&dir_name.as_str()) {
                bail!(
                    "Invalid data dir entry {}. Possible are directories named {}",
                    subdir.path().display(),
                    possible_data_dir_names.join(", ")
                );
            }
            debug!("Adding data from {}", subdir.path().display());
            add_data_subdir(writer, subdir.path().as_path(), data, metadata24)
                .with_context(|| format!("Failed to include data from {}", data.display()))?
        }
    }
    Ok(())
}

/// Walk a single data subdirectory and add its files to the writer.
fn add_data_subdir(
    writer: &mut impl ModuleWriter,
    subdir_path: &Path,
    data: &Path,
    metadata24: &Metadata24,
) -> Result<()> {
    for file in WalkBuilder::new(subdir_path)
        .standard_filters(false)
        .follow_links(true)
        .build()
    {
        let file = file?;
        let relative_path = file.path().strip_prefix(data).with_context(|| {
            format!(
                "Data file {} is not under data dir {}",
                file.path().display(),
                data.display()
            )
        })?;
        let relative = metadata24.get_data_dir().join(relative_path);

        let file_type = file.file_type();
        if file_type.is_some_and(|ft| ft.is_file()) {
            let mode = file_permission_mode(file.path())?;
            writer.add_file(relative, file.path(), permission_is_executable(mode))?;
        } else if file_type.is_some_and(|ft| ft.is_dir()) {
            // Intentionally ignored
        } else {
            bail!("Can't handle data dir entry {}", file.path().display());
        }
    }
    Ok(())
}

/// Creates the .dist-info directory and fills it with all metadata files except RECORD.
pub fn write_dist_info(
    writer: &mut VirtualWriter<impl ModuleWriterInternal>,
    pyproject_dir: &Path,
    metadata24: &Metadata24,
    tags: &[WheelTag],
) -> Result<PathBuf> {
    write_dist_info_with_preexisting(writer, pyproject_dir, metadata24, tags, None)
}

/// Creates the .dist-info directory and fills it with all metadata files except RECORD.
///
/// If `pre_existing_metadata_dir` is `Some`, copies the pre-generated metadata files
/// from that directory instead of regenerating them (per PEP 517 `metadata_directory`),
/// while always regenerating `WHEEL` to ensure correct tags.
pub fn write_dist_info_with_preexisting(
    writer: &mut VirtualWriter<impl ModuleWriterInternal>,
    pyproject_dir: &Path,
    metadata24: &Metadata24,
    tags: &[WheelTag],
    pre_existing_metadata_dir: Option<&Path>,
) -> Result<PathBuf> {
    let dist_info_dir = metadata24.get_dist_info_dir();

    if let Some(metadata_path) = pre_existing_metadata_dir {
        // Support both forms:
        //   1. Direct .dist-info path (pip's behavior)
        //   2. Parent directory containing the .dist-info subdirectory (per PEP 517 spec)
        let pre_existing = if metadata_path.is_dir()
            && metadata_path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with(".dist-info"))
        {
            metadata_path.to_path_buf()
        } else {
            let nested = metadata_path.join(&dist_info_dir);
            if nested.is_dir() {
                nested
            } else {
                bail!(
                    "Pre-existing metadata directory '{}' does not contain a .dist-info directory \
                     (tried both '{}' directly and '{}')",
                    metadata_path.display(),
                    metadata_path.display(),
                    metadata_path.join(&dist_info_dir).display(),
                );
            }
        };
        debug!(
            "Using pre-generated metadata from {}",
            pre_existing.display()
        );
        return write_dist_info_from_dir(writer, &dist_info_dir, &pre_existing, tags);
    }

    // Structural wheel metadata files must never be dropped by user `exclude` globs.
    writer.add_bytes_force(
        dist_info_dir.join("METADATA"),
        None,
        metadata24.to_file_contents()?.as_bytes(),
        false,
    )?;

    writer.add_bytes_force(
        dist_info_dir.join("WHEEL"),
        None,
        wheel_file(tags)?.as_bytes(),
        false,
    )?;

    let mut merged_entry_points: IndexMap<&str, IndexMap<&str, &str>> = IndexMap::new();
    if !metadata24.scripts.is_empty() {
        let group = merged_entry_points.entry("console_scripts").or_default();
        for (k, v) in &metadata24.scripts {
            group.insert(k.as_str(), v.as_str());
        }
    }
    if !metadata24.gui_scripts.is_empty() {
        let group = merged_entry_points.entry("gui_scripts").or_default();
        for (k, v) in &metadata24.gui_scripts {
            group.insert(k.as_str(), v.as_str());
        }
    }
    for (entry_type, scripts) in &metadata24.entry_points {
        if scripts.is_empty() {
            continue;
        }
        let group = merged_entry_points.entry(entry_type.as_str()).or_default();
        for (k, v) in scripts {
            group.insert(k.as_str(), v.as_str());
        }
    }
    let mut entry_points = String::new();
    for (entry_type, scripts) in &merged_entry_points {
        if !scripts.is_empty() {
            entry_points.push_str(&entry_points_txt(entry_type, scripts));
        }
    }
    if !entry_points.is_empty() {
        writer.add_bytes_force(
            dist_info_dir.join("entry_points.txt"),
            None,
            entry_points.as_bytes(),
            false,
        )?;
    }

    if !metadata24.license_files.is_empty() {
        let license_files_dir = dist_info_dir.join("licenses");
        for path in &metadata24.license_files {
            if path.is_absolute()
                || path.components().any(|c| {
                    matches!(
                        c,
                        std::path::Component::ParentDir
                            | std::path::Component::Prefix(_)
                            | std::path::Component::RootDir
                    )
                })
            {
                bail!(
                    "Refusing to write license file with unsafe path `{}` into wheel",
                    path.display()
                );
            }

            let source = metadata24
                .license_file_sources
                .get(path)
                .cloned()
                .unwrap_or_else(|| pyproject_dir.join(path));
            writer.add_file_force(license_files_dir.join(path), source, false)?;
        }
    }

    Ok(dist_info_dir)
}

/// Copies pre-generated metadata files from a `.dist-info` directory on disk into the wheel,
/// but always regenerates the WHEEL file to ensure correct tags.
fn write_dist_info_from_dir(
    writer: &mut VirtualWriter<impl ModuleWriterInternal>,
    dist_info_dir: &Path,
    source_dir: &Path,
    tags: &[WheelTag],
) -> Result<PathBuf> {
    // Always regenerate WHEEL to ensure correct tags for the built wheel
    writer.add_bytes_force(
        dist_info_dir.join("WHEEL"),
        None,
        wheel_file(tags)?.as_bytes(),
        false,
    )?;

    // Copy all other files from the pre-generated .dist-info directory
    for entry in fs::read_dir(source_dir)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let file_name_str = file_name.to_string_lossy();

        // Skip WHEEL (already regenerated) and RECORD (will be regenerated by WheelWriter)
        if file_name_str == "WHEEL" || file_name_str == "RECORD" {
            continue;
        }

        let entry_path = entry.path();
        if entry_path.is_dir() {
            // Recursively add subdirectories (e.g. licenses/)
            for sub_entry in walkdir::WalkDir::new(&entry_path) {
                let sub_entry = sub_entry?;
                if sub_entry.file_type().is_file() {
                    let rel = sub_entry.path().strip_prefix(source_dir).with_context(|| {
                        format!(
                            "walkdir entry '{}' is not under source dir '{}'",
                            sub_entry.path().display(),
                            source_dir.display()
                        )
                    })?;
                    writer.add_file_force(dist_info_dir.join(rel), sub_entry.path(), false)?;
                }
            }
        } else {
            writer.add_file_force(dist_info_dir.join(&file_name), &entry_path, false)?;
        }
    }

    Ok(dist_info_dir.to_owned())
}

/// Add a pth file to wheel root for editable installs
pub fn write_pth(
    writer: &mut VirtualWriter<impl ModuleWriterInternal>,
    project_layout: &ProjectLayout,
    metadata24: &Metadata24,
) -> Result<()> {
    if project_layout.has_python_packages()
        && let Some(python_dir) = project_layout.python_dir()
    {
        let absolute_path = python_dir
            .normalize()
            .with_context(|| {
                format!(
                    "python dir path `{}` does not exist or is invalid",
                    python_dir.display()
                )
            })?
            .into_path_buf();
        if let Some(python_path) = absolute_path.to_str() {
            let name = metadata24.get_distribution_escaped();
            let target = format!("{name}.pth");
            debug!("Adding {} from {}", target, python_path);
            writer.add_bytes_force(target, None, python_path, false)?;
        } else {
            crate::ui::warning!(
                "⚠️ source code path contains non-Unicode sequences, editable installs may not work."
            );
        }
    }
    Ok(())
}

/// Check if a file is a build artifact left behind by `maturin develop`.
///
/// `maturin develop` copies compiled extension modules (`.so`, `.pyd`, `.dll`, `.dylib`)
/// and their associated debug info files (`.pdb`, `.dSYM`, `.dwp`) directly into the
/// Python source tree for editable installs. When `maturin build` later walks the same
/// source tree to collect files for the wheel, these artifacts must be skipped to avoid
/// conflicts with the freshly compiled library being added to the wheel.
///
/// The native library artifacts follow different naming conventions depending on the
/// binding type:
/// - **PyO3/pyo3-ffi**: `{ext_name}.cpython-3XX-*.so`, `{ext_name}.abi3.so`,
///   `{ext_name}.abi3-{platform}.so` (3.15+), `{ext_name}.pyd`
/// - **CFFI**: `lib{ext_name}.so`, `lib{ext_name}.dylib` (Unix), `{ext_name}.dll` (Windows)
/// - **UniFFI**: `lib{ext_name}.so`, `lib{ext_name}.dylib` (Unix), `{ext_name}.dll` (Windows)
///
/// Debug info files (`.pdb`, `.dwp`, or files inside `.dSYM` bundles) are also excluded
/// when their name matches the extension name or the cargo lib target name (rustc names
/// them after the lib target, which can differ from the module name), since they are
/// re-added from the fresh build output when appropriate.
fn matches_extension_stem(name: &str, extension_name: &str) -> bool {
    let check = |stem: &str| {
        stem == extension_name
            || stem
                .strip_prefix(extension_name)
                .is_some_and(|rest| rest.starts_with('.') || rest.starts_with("_d."))
    };
    check(name) || name.strip_prefix("lib").is_some_and(check)
}

pub(crate) fn is_develop_build_artifact(
    relative_path: &Path,
    extension_name: &str,
    lib_name: Option<&str>,
) -> bool {
    let Some(file_name) = relative_path.file_name() else {
        return false;
    };
    let file_name = file_name.to_string_lossy();
    let matches_debuginfo_stem = |name: &str| {
        matches_extension_stem(name, extension_name)
            || lib_name.is_some_and(|lib_name| matches_extension_stem(name, lib_name))
    };

    // Files inside a .dSYM bundle (macOS debug info directory) — match on the
    // bundle directory name rather than the leaf filename (which can be
    // Info.plist, a DWARF data file, etc.)
    let dsym_bundle = relative_path
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .find(|c| c.ends_with(".dSYM"));
    if let Some(bundle) = dsym_bundle {
        let bundle = bundle.strip_suffix(".dSYM").unwrap_or(&bundle);
        return matches_debuginfo_stem(bundle);
    }

    let is_native_ext = file_name.ends_with(".so")
        || file_name.ends_with(".pyd")
        || file_name.ends_with(".dll")
        || file_name.ends_with(".dylib");
    let is_import_lib = file_name.ends_with(".dll.lib") || file_name.ends_with(".dll.a");
    let is_debuginfo = file_name.ends_with(".pdb") || file_name.ends_with(".dwp");
    ((is_native_ext || is_import_lib) && matches_extension_stem(&file_name, extension_name))
        || (is_debuginfo && matches_debuginfo_stem(&file_name))
}

fn wheel_file(tags: &[WheelTag]) -> Result<String> {
    let mut wheel_file = format!(
        "Wheel-Version: 1.0
Generator: {name} ({version})
Root-Is-Purelib: false
",
        name = env!("CARGO_PKG_NAME"),
        version = env!("CARGO_PKG_VERSION"),
    );

    for tag in tags {
        for expanded_tag in tag.expand() {
            writeln!(wheel_file, "Tag: {expanded_tag}")?;
        }
    }

    Ok(wheel_file)
}

/// https://packaging.python.org/specifications/entry-points/
fn entry_points_txt<K: AsRef<str>, V: AsRef<str>>(
    entry_type: &str,
    entrypoints: &IndexMap<K, V, impl std::hash::BuildHasher>,
) -> String {
    entrypoints
        .iter()
        .fold(format!("[{entry_type}]\n"), |text, (k, v)| {
            text + k.as_ref() + "=" + v.as_ref() + "\n"
        })
}

#[inline]
pub(crate) fn permission_is_executable(mode: u32) -> bool {
    (0o100 & mode) == 0o100
}

/// Returns the Unix permission mode of a file, or 0o644 on non-Unix platforms.
#[inline]
pub(crate) fn file_permission_mode(path: &std::path::Path) -> std::io::Result<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Ok(path.metadata()?.permissions().mode())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(0o644)
    }
}

#[inline]
pub(crate) fn default_permission(executable: bool) -> u32 {
    match executable {
        true => 0o755,
        false => 0o644,
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::io::Read as _;
    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use anyhow::Result;
    use fs_err as fs;
    use ignore::overrides::Override;
    use pep440_rs::Version;
    use tempfile::TempDir;
    use zip::ZipArchive;
    use zip::write::SimpleFileOptions;

    use super::VirtualWriter;
    use super::WheelWriter;
    #[cfg(unix)]
    use super::add_data;
    use super::wheel_file;
    use crate::Metadata24;
    use crate::WheelTag;

    #[test]
    fn wheel_file_compressed_tags() -> Result<()> {
        let expected = format!(
            "Wheel-Version: 1.0
Generator: {name} ({version})
Root-Is-Purelib: false
Tag: py2-none-any
Tag: py3-none-any
Tag: pre-expanded-tag
Tag: cp37-abi3-manylinux2014_x86_64
Tag: cp37-abi3-manylinux_2_17_x86_64
",
            name = env!("CARGO_PKG_NAME"),
            version = env!("CARGO_PKG_VERSION"),
        );
        let actual = wheel_file(&[
            WheelTag::new(
                ["py2".to_string(), "py3".to_string()],
                ["none".to_string()],
                ["any".to_string()],
            ),
            WheelTag::new(
                ["pre".to_string()],
                ["expanded".to_string()],
                ["tag".to_string()],
            ),
            WheelTag::new(
                ["cp37".to_string()],
                ["abi3".to_string()],
                [
                    "manylinux_2_17_x86_64".to_string(),
                    "manylinux2014_x86_64".to_string(),
                ],
            ),
        ])?;
        assert_eq!(expected, actual);

        Ok(())
    }

    #[test]
    fn wheel_file_abi3t_expands_to_abi3_and_abi3t() -> Result<()> {
        // abi3t wheels declare a compressed `abi3.abi3t` ABI tag because a single
        // abi3t shared object is importable on both abi3-capable (GIL-enabled
        // 3.15+) and free-threaded interpreters. The WHEEL file must expand the
        // compressed tag into one Tag line per ABI.
        let expected = format!(
            "Wheel-Version: 1.0
Generator: {name} ({version})
Root-Is-Purelib: false
Tag: cp315-abi3-manylinux_2_17_x86_64
Tag: cp315-abi3t-manylinux_2_17_x86_64
",
            name = env!("CARGO_PKG_NAME"),
            version = env!("CARGO_PKG_VERSION"),
        );
        let actual = wheel_file(&[WheelTag::new(
            ["cp315".to_string()],
            ["abi3".to_string(), "abi3t".to_string()],
            ["manylinux_2_17_x86_64".to_string()],
        )])?;
        assert_eq!(expected, actual);

        Ok(())
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn add_data_resolves_symlink_targets_and_uses_source_permissions() -> Result<()> {
        let tmp_dir = TempDir::new()?;
        let source = tmp_dir.path().join("README.md");
        fs::write(&source, b"hello from symlink target")?;
        fs::set_permissions(&source, std::fs::Permissions::from_mode(0o644))?;

        let data_dir = tmp_dir.path().join("test-pkg.data");
        let linked_dir = data_dir.join("data/data");
        fs::create_dir_all(&linked_dir)?;
        symlink("../../../README.md", linked_dir.join("README.md"))?;

        let metadata = Metadata24::new("test-pkg".to_string(), Version::new([1, 0]));
        let wheel_dir = tmp_dir.path().join("dist");
        fs::create_dir_all(&wheel_dir)?;

        let wheel_writer = WheelWriter::new(
            "py3-none-any",
            &wheel_dir,
            &metadata,
            SimpleFileOptions::default(),
        )?;
        let mut writer = VirtualWriter::new(wheel_writer, Override::empty());
        let wheel_path = {
            add_data(&mut writer, &metadata, Some(&data_dir))?;
            writer.finish(
                &metadata,
                tmp_dir.path(),
                &[WheelTag::new(
                    ["py3".to_string()],
                    ["none".to_string()],
                    ["any".to_string()],
                )],
                None,
            )?
        };

        let mut wheel = ZipArchive::new(fs::File::open(&wheel_path)?)?;
        let entry_name = metadata
            .get_data_dir()
            .join("data/data/README.md")
            .to_string_lossy()
            .replace('\\', "/");
        {
            let mut entry = wheel.by_name(&entry_name)?;
            assert_eq!(entry.unix_mode().map(|mode| mode & 0o777), Some(0o644));

            let mut content = String::new();
            entry.read_to_string(&mut content)?;
            assert_eq!(content, "hello from symlink target");
        }

        let record_name = metadata
            .get_dist_info_dir()
            .join("RECORD")
            .to_string_lossy()
            .replace('\\', "/");
        assert!(wheel.by_name(&record_name).is_ok());

        tmp_dir.close()?;
        Ok(())
    }

    #[test]
    fn test_write_python_packages_respects_project_gitignore_not_ancestor() -> Result<()> {
        use super::{ProjectLayout, write_python_packages};

        let outer = TempDir::new()?;
        // Simulate a monorepo `.git` + `.gitignore` ignoring `vendor/` above `project_root`.
        fs::create_dir_all(outer.path().join(".git"))?;
        fs::write(outer.path().join(".gitignore"), "vendor/\n")?;

        let project_root = outer.path().join("vendor").join("my-pkg");
        let pkg_dir = project_root.join("my_pkg");
        let generated_dir = pkg_dir.join("my_pkg");
        fs::create_dir_all(&generated_dir)?;
        // Anchored pattern relative to `project_root` (mirrors cffi-mixed / uniffi-mixed).
        fs::write(
            project_root.join(".gitignore"),
            "my_pkg/my_pkg\n*.generated.py\n",
        )?;
        fs::write(pkg_dir.join(".gitignore"), "!keep.generated.py\n")?;
        fs::write(pkg_dir.join("__init__.py"), "# kept\n")?;
        fs::write(
            pkg_dir.join("keep.generated.py"),
            "# whitelisted by child\n",
        )?;
        fs::write(pkg_dir.join("drop.generated.py"), "# ignored by project\n")?;
        fs::write(
            generated_dir.join("math.py"),
            "# ignored generated binding\n",
        )?;

        let layout = ProjectLayout {
            project_root: project_root.clone(),
            extension_name: "my_pkg".to_string(),
            placement: crate::ExtensionPlacement::InPackage(std::path::PathBuf::from("my_pkg")),
            python: Some(crate::PythonLayout::for_test(
                project_root.clone(),
                vec![pkg_dir],
            )),
            data: None,
        };
        let metadata = Metadata24::new("my-pkg".to_string(), Version::new([0, 1, 0]));
        let wheel_dir = outer.path().join("dist");
        fs::create_dir_all(&wheel_dir)?;
        let target_dir = project_root.join("target");

        let wheel_writer = WheelWriter::new(
            "py3-none-any",
            &wheel_dir,
            &metadata,
            SimpleFileOptions::default(),
        )?;
        let mut writer = VirtualWriter::new(wheel_writer, Override::empty());
        write_python_packages(&mut writer, &layout, None, &target_dir, false)?;
        let wheel_path = writer.finish(
            &metadata,
            &project_root,
            &[WheelTag::new(
                ["py3".to_string()],
                ["none".to_string()],
                ["any".to_string()],
            )],
            None,
        )?;

        let mut wheel = ZipArchive::new(fs::File::open(&wheel_path)?)?;
        assert!(
            wheel.by_name("my_pkg/__init__.py").is_ok(),
            "ancestor `.gitignore` above project_root must not exclude Python sources"
        );
        assert!(
            wheel.by_name("my_pkg/my_pkg/math.py").is_err(),
            "anchored `my_pkg/my_pkg` in project_root/.gitignore must exclude generated dir"
        );
        assert!(
            wheel.by_name("my_pkg/keep.generated.py").is_ok(),
            "child `.gitignore` negation `!keep.generated.py` must override project_root/.gitignore"
        );
        assert!(
            wheel.by_name("my_pkg/drop.generated.py").is_err(),
            "`*.generated.py` in project_root/.gitignore must exclude non-negated files"
        );
        Ok(())
    }

    #[test]
    fn test_write_python_packages_skips_target_and_cachedir_tag() -> Result<()> {
        use super::{ProjectLayout, write_python_packages};
        use normpath::PathExt as _;

        let temp_dir = TempDir::new()?;
        let project_root = temp_dir
            .path()
            .normalize()?
            .into_path_buf()
            .join("bin-with-python-module");
        let pkg_dir = project_root.join("bin_with_python_module");
        fs::create_dir_all(&pkg_dir)?;
        fs::write(pkg_dir.join("__init__.py"), "x = 1\n")?;

        let target_dir = pkg_dir.join("target");
        fs::create_dir_all(&target_dir)?;
        fs::write(target_dir.join("stale.rlib"), b"")?;

        let cache_dir = pkg_dir.join("cache");
        fs::create_dir_all(&cache_dir)?;
        fs::write(
            cache_dir.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )?;
        fs::write(cache_dir.join("cached.txt"), "skip me\n")?;

        let data_dir = pkg_dir.join("data");
        fs::create_dir_all(&data_dir)?;
        fs::write(
            data_dir.join("CACHEDIR.TAG"),
            "Signature: ffffffffffffffffffffffffffffffff\n",
        )?;

        #[cfg(unix)]
        {
            let symlink_dir = pkg_dir.join("symlink");
            fs::create_dir_all(&symlink_dir)?;
            symlink(
                cache_dir.join("CACHEDIR.TAG"),
                symlink_dir.join("CACHEDIR.TAG"),
            )?;
        }

        let layout = ProjectLayout {
            project_root: project_root.clone(),
            extension_name: "bin_with_python_module".to_string(),
            placement: crate::ExtensionPlacement::InPackage(std::path::PathBuf::from(
                "bin_with_python_module",
            )),
            python: Some(crate::PythonLayout::for_test(
                project_root.clone(),
                vec![pkg_dir],
            )),
            data: None,
        };
        let metadata = Metadata24::new(
            "bin-with-python-module".to_string(),
            Version::new([0, 1, 0]),
        );
        let wheel_dir = temp_dir.path().join("dist");
        fs::create_dir_all(&wheel_dir)?;
        let wheel_writer = WheelWriter::new(
            "py3-none-any",
            &wheel_dir,
            &metadata,
            SimpleFileOptions::default(),
        )?;
        let mut writer = VirtualWriter::new(wheel_writer, Override::empty());
        write_python_packages(&mut writer, &layout, None, &target_dir, false)?;
        let wheel_path = writer.finish(
            &metadata,
            &project_root,
            &[WheelTag::new(
                ["py3".to_string()],
                ["none".to_string()],
                ["any".to_string()],
            )],
            None,
        )?;

        let wheel = ZipArchive::new(fs::File::open(&wheel_path)?)?;
        let mut package_files: Vec<_> = wheel
            .file_names()
            .collect::<zip::result::ZipResult<Vec<_>>>()?
            .into_iter()
            .filter(|name| name.starts_with("bin_with_python_module/"))
            .collect();
        package_files.sort();

        let expected = [
            "bin_with_python_module/__init__.py",
            "bin_with_python_module/data/CACHEDIR.TAG",
            #[cfg(unix)]
            "bin_with_python_module/symlink/CACHEDIR.TAG",
        ];

        assert_eq!(package_files, expected);
        Ok(())
    }

    #[test]
    fn test_write_python_packages_develop_artifacts_nested_module_and_format_includes() -> Result<()>
    {
        use super::{
            ProjectLayout, is_develop_build_artifact, write_included_files, write_python_packages,
        };
        use normpath::PathExt as _;
        use std::path::Path;

        // Direct unit coverage for is_develop_build_artifact (#3025, #3026)
        for skipped in [
            "pkg/my_ext.cpython-312-x86_64-linux-gnu.so",
            "pkg/my_ext.abi3.so",
            "pkg/my_ext.pyd",
            "pkg/my_ext_d.pyd",
            "pkg/my_ext.dll",
            "pkg/libmy_ext.so",
            "pkg/libmy_ext.dylib",
            "pkg/my_ext.pdb",
            "pkg/libmy_ext.dylib.dSYM/Contents/Info.plist",
        ] {
            assert!(
                is_develop_build_artifact(Path::new(skipped), "my_ext", None),
                "expected {skipped} to be ignored"
            );
        }
        for kept in [
            "pkg/vendor.so",
            "pkg/third_party.dll",
            "pkg/my_ext_helper.so",
            "pkg/my_ext.py",
        ] {
            assert!(
                !is_develop_build_artifact(Path::new(kept), "my_ext", None),
                "expected {kept} to be kept"
            );
        }

        let temp_dir = TempDir::new()?;
        let project_root = temp_dir.path().normalize()?.into_path_buf();
        let pkg_dir = project_root.join("my_ext");
        fs::create_dir_all(pkg_dir.join("my_ext"))?;
        fs::write(pkg_dir.join("__init__.py"), "")?;
        // Nested dir sharing the module's own name must be retained (#771)
        fs::write(pkg_dir.join("my_ext").join("__init__.pyi"), "x: int\n")?;
        // Develop artifacts vs unrelated bundled shared libraries (#3025, #3026)
        fs::write(pkg_dir.join("my_ext.pyd"), b"dev")?;
        fs::write(pkg_dir.join("libmy_ext.so"), b"dev")?;
        fs::write(pkg_dir.join("libmy_ext.dylib"), b"dev")?;
        fs::write(pkg_dir.join("my_ext.dll"), b"dev")?;
        fs::write(pkg_dir.join("third_party.so"), b"keep")?;

        // Format-scoped includes (#bcb208f5bd)
        fs::write(project_root.join("wheel_only.txt"), "w")?;
        fs::write(project_root.join("sdist_only.txt"), "s")?;
        fs::write(project_root.join("both.txt"), "b")?;
        let pyproject: crate::PyProjectToml = toml::from_str(
            r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"

[tool.maturin]
include = [
    { path = "wheel_only.txt", format = "wheel" },
    { path = "sdist_only.txt", format = "sdist" },
    "both.txt",
]
"#,
        )?;

        let layout = ProjectLayout {
            project_root: project_root.clone(),
            extension_name: "my_ext".to_string(),
            placement: crate::ExtensionPlacement::InPackage(std::path::PathBuf::from("my_ext")),
            python: Some(crate::PythonLayout::for_test(
                project_root.clone(),
                vec![pkg_dir],
            )),
            data: None,
        };
        let metadata = Metadata24::new("my-ext".to_string(), Version::new([0, 1, 0]));
        let wheel_dir = temp_dir.path().join("dist");
        fs::create_dir_all(&wheel_dir)?;
        let wheel_writer = WheelWriter::new(
            "py3-none-any",
            &wheel_dir,
            &metadata,
            SimpleFileOptions::default(),
        )?;
        let mut writer = VirtualWriter::new(wheel_writer, Override::empty());
        write_python_packages(
            &mut writer,
            &layout,
            None,
            &temp_dir.path().join("target"),
            false,
        )?;
        write_included_files(&mut writer, &layout, Some(&pyproject))?;
        let wheel_path = writer.finish(
            &metadata,
            &project_root,
            &[WheelTag::new(
                ["py3".to_string()],
                ["none".to_string()],
                ["any".to_string()],
            )],
            None,
        )?;

        let mut wheel = ZipArchive::new(fs::File::open(&wheel_path)?)?;
        assert!(wheel.by_name("my_ext/__init__.py").is_ok());
        assert!(wheel.by_name("my_ext/my_ext/__init__.pyi").is_ok());
        assert!(wheel.by_name("my_ext/third_party.so").is_ok());
        assert!(wheel.by_name("my_ext/my_ext.pyd").is_err());
        assert!(wheel.by_name("my_ext/libmy_ext.so").is_err());
        assert!(wheel.by_name("my_ext/libmy_ext.dylib").is_err());
        assert!(wheel.by_name("my_ext/my_ext.dll").is_err());
        assert!(wheel.by_name("wheel_only.txt").is_ok());
        assert!(wheel.by_name("both.txt").is_ok());
        assert!(wheel.by_name("sdist_only.txt").is_err());
        Ok(())
    }

    #[test]
    fn test_is_develop_build_artifact_debuginfo_named_after_lib_target() {
        use super::is_develop_build_artifact;
        use std::path::Path;

        // `module-name = "pkg._core"` with `[lib] name = "pkg_py"`: the debug info
        // left by `maturin develop` is named after the lib target (#3411)
        for skipped in [
            "pkg/pkg_py.pdb",
            "pkg/libpkg_py.so.dwp",
            "pkg/libpkg_py.dylib.dSYM/Contents/Info.plist",
            "pkg/_core.pdb",
            "pkg/_core.pyd",
        ] {
            assert!(
                is_develop_build_artifact(Path::new(skipped), "_core", Some("pkg_py")),
                "expected {skipped} to be ignored"
            );
        }
        for kept in [
            "pkg/pkg_py.pyd",
            "pkg/pkg_py.so",
            "pkg/libpkg_py.so",
            "pkg/pkg_py.dll",
            "pkg/pkg_py_helper.pdb",
            "pkg/vendor.pdb",
        ] {
            assert!(
                !is_develop_build_artifact(Path::new(kept), "_core", Some("pkg_py")),
                "expected {kept} to be kept"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_write_python_packages_and_add_data_preserve_executable_permissions() -> Result<()> {
        use super::{ProjectLayout, add_data, write_included_files, write_python_packages};
        use normpath::PathExt as _;
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = TempDir::new()?;
        let project_root = temp_dir.path().normalize()?.into_path_buf();
        let pkg_dir = project_root.join("my_pkg");
        let extra_dir = project_root.join("extra");
        let data_scripts = project_root.join("my-pkg.data").join("scripts");
        fs::create_dir_all(&pkg_dir)?;
        fs::create_dir_all(&extra_dir)?;
        fs::create_dir_all(&data_scripts)?;

        fs::write(pkg_dir.join("__init__.py"), "")?;
        fs::set_permissions(
            pkg_dir.join("__init__.py"),
            std::fs::Permissions::from_mode(0o644),
        )?;

        let pkg_script = pkg_dir.join("run.sh");
        fs::write(&pkg_script, "#!/bin/sh\n")?;
        fs::set_permissions(&pkg_script, std::fs::Permissions::from_mode(0o755))?;

        let inc_script = extra_dir.join("tool.sh");
        fs::write(&inc_script, "#!/bin/sh\n")?;
        fs::set_permissions(&inc_script, std::fs::Permissions::from_mode(0o755))?;

        let data_cli = data_scripts.join("cli");
        fs::write(&data_cli, "#!/bin/sh\n")?;
        fs::set_permissions(&data_cli, std::fs::Permissions::from_mode(0o755))?;

        let pyproject: crate::PyProjectToml = toml::from_str(
            "[build-system]\nrequires = [\"maturin\"]\nbuild-backend = \"maturin\"\n[tool.maturin]\ninclude = [\"extra/tool.sh\"]\n",
        )?;
        let layout = ProjectLayout {
            project_root: project_root.clone(),
            extension_name: "my_pkg".to_string(),
            placement: crate::ExtensionPlacement::InPackage(std::path::PathBuf::from("my_pkg")),
            python: Some(crate::PythonLayout::for_test(
                project_root.clone(),
                vec![pkg_dir],
            )),
            data: Some(project_root.join("my-pkg.data")),
        };
        let metadata = Metadata24::new("my-pkg".to_string(), Version::new([1, 0, 0]));
        let wheel_dir = temp_dir.path().join("dist");
        fs::create_dir_all(&wheel_dir)?;
        let wheel_writer = WheelWriter::new(
            "py3-none-any",
            &wheel_dir,
            &metadata,
            SimpleFileOptions::default(),
        )?;
        let mut writer = VirtualWriter::new(wheel_writer, Override::empty());
        write_python_packages(
            &mut writer,
            &layout,
            None,
            &temp_dir.path().join("target"),
            false,
        )?;
        write_included_files(&mut writer, &layout, Some(&pyproject))?;
        add_data(&mut writer, &metadata, layout.data.as_deref())?;
        let wheel_path = writer.finish(
            &metadata,
            &project_root,
            &[WheelTag::new(
                ["py3".to_string()],
                ["none".to_string()],
                ["any".to_string()],
            )],
            None,
        )?;

        let mut wheel = ZipArchive::new(fs::File::open(&wheel_path)?)?;
        assert_eq!(
            wheel.by_name("my_pkg/__init__.py")?.unix_mode().unwrap() & 0o777,
            0o644
        );
        assert_eq!(
            wheel.by_name("my_pkg/run.sh")?.unix_mode().unwrap() & 0o777,
            0o755
        );
        assert_eq!(
            wheel.by_name("extra/tool.sh")?.unix_mode().unwrap() & 0o777,
            0o755
        );
        assert_eq!(
            wheel
                .by_name("my_pkg-1.0.0.data/scripts/cli")?
                .unix_mode()
                .unwrap()
                & 0o777,
            0o755
        );
        Ok(())
    }

    #[test]
    fn test_write_included_files_for_pure_rust_wheel() -> Result<()> {
        use super::{ProjectLayout, write_included_files, write_python_packages};
        use normpath::PathExt as _;

        let temp_dir = TempDir::new()?;
        let project_root = temp_dir.path().normalize()?.into_path_buf();
        fs::write(project_root.join("notice.txt"), "third-party notice\n")?;
        let pyproject: crate::PyProjectToml = toml::from_str(
            r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[tool.maturin]
include = [{ path = "notice.txt", format = "wheel" }]
"#,
        )?;
        let layout = ProjectLayout {
            project_root: project_root.clone(),
            extension_name: "pure_ext".to_string(),
            placement: crate::ExtensionPlacement::Wrapped,
            python: None,
            data: None,
        };
        let metadata = Metadata24::new("pure-ext".to_string(), Version::new([0, 1, 0]));
        let wheel_dir = temp_dir.path().join("dist");
        fs::create_dir_all(&wheel_dir)?;
        let wheel_writer = WheelWriter::new(
            "py3-none-any",
            &wheel_dir,
            &metadata,
            SimpleFileOptions::default(),
        )?;
        let mut writer = VirtualWriter::new(wheel_writer, Override::empty());
        write_python_packages(
            &mut writer,
            &layout,
            None,
            &temp_dir.path().join("target"),
            false,
        )?;
        write_included_files(&mut writer, &layout, Some(&pyproject))?;
        let wheel_path = writer.finish(
            &metadata,
            &project_root,
            &[WheelTag::new(
                ["py3".to_string()],
                ["none".to_string()],
                ["any".to_string()],
            )],
            None,
        )?;
        let mut wheel = ZipArchive::new(fs::File::open(&wheel_path)?)?;
        assert!(wheel.by_name("notice.txt").is_ok());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_write_python_packages_preserves_symlinked_python_packages() -> Result<()> {
        use super::{ProjectLayout, write_python_packages};
        use normpath::PathExt as _;

        let outer = TempDir::new()?;
        let shared = outer.path().join("shared/shared_pkg");
        fs::create_dir_all(&shared)?;
        fs::write(shared.join("__init__.py"), "VALUE = 42\n")?;

        let project_root = outer.path().join("proj");
        fs::create_dir_all(project_root.join("src"))?;
        std::os::unix::fs::symlink(&shared, project_root.join("src/shared_pkg"))?;

        let project_root = project_root.normalize()?.into_path_buf();
        let pyproject: crate::PyProjectToml = toml::from_str(
            r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[tool.maturin]
python-source = "src"
python-packages = ["shared_pkg"]
module-name = "_native"
"#,
        )?;
        let layout =
            ProjectLayout::resolve_from_pyproject(&project_root, "_native", Some(&pyproject))?;
        assert_eq!(layout.placement, crate::ExtensionPlacement::TopLevel);
        assert_eq!(
            layout.python_package_dirs(),
            &[project_root.join("src/shared_pkg")]
        );

        let metadata = Metadata24::new("proj".to_string(), Version::new([0, 1, 0]));
        let wheel_dir = outer.path().join("dist");
        fs::create_dir_all(&wheel_dir)?;
        let wheel_writer = WheelWriter::new(
            "py3-none-any",
            &wheel_dir,
            &metadata,
            SimpleFileOptions::default(),
        )?;
        let mut writer = VirtualWriter::new(wheel_writer, Override::empty());
        write_python_packages(
            &mut writer,
            &layout,
            None,
            &project_root.join("target"),
            false,
        )?;
        let wheel_path = writer.finish(
            &metadata,
            &project_root,
            &[WheelTag::new(
                ["py3".to_string()],
                ["none".to_string()],
                ["any".to_string()],
            )],
            None,
        )?;
        let mut wheel = ZipArchive::new(fs::File::open(&wheel_path)?)?;
        assert!(wheel.by_name("shared_pkg/__init__.py").is_ok());
        Ok(())
    }
}
