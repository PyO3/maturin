use super::ExtensionPlacement;
use anyhow::{Context, Result, bail};
use fs_err as fs;
use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Collect `.pyi` and `py.typed` files under `dir` in deterministic order,
/// returning an empty `Vec` if no `.pyi` file is present.
fn collect_stub_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut has_pyi = false;
    for entry in walkdir::WalkDir::new(dir).into_iter().flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("pyi") {
            has_pyi = true;
            files.push(path.to_path_buf());
        } else if path.file_name().and_then(|n| n.to_str()) == Some("py.typed") {
            files.push(path.to_path_buf());
        }
    }
    if has_pyi {
        files.sort();
        files
    } else {
        Vec::new()
    }
}

/// Resolved layout and precedence rules for an extension's type stub files.
///
/// Centralizes how generated and pre-existing `.pyi` / `py.typed` files map
/// onto wheel-relative paths so binding generation, Python package filtering,
/// `maturin generate-stubs`, and top-level stub discovery all agree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StubLayout {
    /// Wheel-relative directory holding multi-file stubs (or wrapped package
    /// stubs directly inside `<extension_name>/`).
    package_dir: PathBuf,
    /// Wheel-relative single-file stub path (`<module_dir>/<ext>.pyi`) when
    /// single-file inlining is supported (`InPackage` / `TopLevel`), or `None`
    /// for `Wrapped` packages where stubs always live inside `package_dir`.
    module_file: Option<PathBuf>,
}

impl StubLayout {
    pub(crate) fn from_placement(placement: &ExtensionPlacement, extension_name: &str) -> Self {
        let module_dir = placement.wheel_dir(extension_name);
        match placement {
            ExtensionPlacement::Wrapped => Self {
                package_dir: module_dir,
                module_file: None,
            },
            ExtensionPlacement::InPackage(_) | ExtensionPlacement::TopLevel => Self {
                package_dir: module_dir.join(extension_name),
                module_file: Some(module_dir.join(format!("{extension_name}.pyi"))),
            },
        }
    }

    /// Returns `true` if `wheel_relative_path` is a pre-existing extension stub
    /// that would be replaced when automatic stub generation is enabled, while
    /// leaving unrelated package files and stubs untouched.
    pub(crate) fn contains_stub(&self, wheel_relative_path: &Path) -> bool {
        let is_pyi = wheel_relative_path.extension().and_then(|e| e.to_str()) == Some("pyi");
        match &self.module_file {
            None => {
                wheel_relative_path.starts_with(&self.package_dir)
                    && (is_pyi
                        || (wheel_relative_path.file_name().and_then(|n| n.to_str())
                            == Some("py.typed")
                            && wheel_relative_path.parent() == Some(self.package_dir.as_path())))
            }
            Some(module_file) => {
                is_pyi
                    && (wheel_relative_path == module_file
                        || wheel_relative_path.starts_with(&self.package_dir))
            }
        }
    }

    /// Map raw introspected stub files (keyed relative to the extension package
    /// root) onto their final wheel / output-relative paths.
    pub(crate) fn layout_generated_files(
        &self,
        mut stubs: HashMap<PathBuf, String>,
    ) -> HashMap<PathBuf, String> {
        if stubs.len() == 1
            && let Some(module_file) = &self.module_file
            && let Some(content) = stubs.remove(Path::new("__init__.pyi"))
        {
            return HashMap::from([(module_file.clone(), content)]);
        }
        stubs
            .into_iter()
            .map(|(path, content)| (self.package_dir.join(path), content))
            .collect()
    }

    /// Wheel/output-relative single-file stub (`<ext>.pyi`) to remove before
    /// writing `laid_out` stubs when switching away from single-file output.
    pub(crate) fn stale_file(&self, laid_out: &HashMap<PathBuf, String>) -> Option<&Path> {
        self.module_file
            .as_deref()
            .filter(|module_file| !laid_out.contains_key(*module_file))
    }

    /// Write introspected stub files to `output` on disk, cleaning only stale
    /// `.pyi` files and pruning directories emptied by their removal while
    /// preserving unrelated files, symlinks, hard-linked targets, and exact
    /// paths in `protected_paths`.
    ///
    /// Cleanup is conservative:
    /// - `<ext>/` is only scanned for stale `.pyi` files when `<ext>/__init__.pyi`
    ///   already exists as a regular file (indicating previous generated stub
    ///   output), so unrelated handwritten `.pyi` files are preserved on
    ///   first-time generation.
    /// - Protection is exact-path only: it keeps entries listed in
    ///   `python-packages` existing on disk so subsequent `pyproject.toml`
    ///   resolution stays valid (stale `.pyi` files inside a listed stub
    ///   directory are still cleaned, while the directory itself is not pruned).
    /// - Preflight checks fail before mutating disk if a stale `.pyi` file is
    ///   listed in `protected_paths` or if any write target traverses a symlink.
    /// - Replacement stubs are written atomically (temp file + rename) before
    ///   removing stale files, so a write failure preserves previous working
    ///   stubs and hard-linked files outside `output` are never overwritten.
    pub(crate) fn write_to_dir(
        &self,
        output: &Path,
        protected_paths: &[PathBuf],
        stubs: HashMap<PathBuf, String>,
    ) -> Result<()> {
        let laid_out = self.layout_generated_files(stubs);
        let stub_dir = output.join(&self.package_dir);

        // Refuse to write through a symlinked target file, `<ext>/`, or any
        // directory inside it. Ancestors above `<ext>/` may be symlinks.
        let mut ordered_writes: Vec<(&PathBuf, &String)> = laid_out.iter().collect();
        ordered_writes.sort_by_key(|(a, _)| *a);
        for (rel, _) in &ordered_writes {
            let target = output.join(rel);
            let mut checked = target
                .ancestors()
                .take_while(|p| *p == target.as_path() || p.starts_with(&stub_dir));
            if let Some(link) = checked.find(|p| p.is_symlink()) {
                bail!(
                    "Refusing to write generated stub `{}` through symlink `{}`. \
                     Remove or replace the symlink before running `maturin generate-stubs`.",
                    target.display(),
                    link.display()
                );
            }
        }

        let protected = canonicalize_protected_paths(protected_paths)?;

        // Collect stale stubs in one pass before writing or deleting anything:
        // `<ext>.pyi` when no longer generated, plus stale `.pyi` files under a
        // real `<ext>/` that already contains a regular `__init__.pyi`.
        let mut stale_files = Vec::new();
        let mut skipped_symlinks = Vec::new();
        let mut record_stale = |path: PathBuf, is_file: bool, is_symlink: bool| -> Result<()> {
            if is_symlink {
                skipped_symlinks.push(path);
            } else if is_file {
                if is_protected_path(&path, &protected)? {
                    bail!(
                        "Cannot remove stale stub file `{}` because it is listed directly in `python-packages`, \
                         so deleting it would break subsequent builds. Remove the entry from `python-packages` \
                         in pyproject.toml and re-run `maturin generate-stubs`.",
                        path.display()
                    );
                }
                stale_files.push(path);
            }
            Ok(())
        };

        if let Some(rel) = self.stale_file(&laid_out) {
            let path = output.join(rel);
            if let Ok(meta) = path.symlink_metadata() {
                record_stale(path, meta.is_file(), meta.is_symlink())?;
            }
        }

        let has_generated_stub_dir = stub_dir.symlink_metadata().is_ok_and(|m| m.is_dir())
            && stub_dir
                .join("__init__.pyi")
                .symlink_metadata()
                .is_ok_and(|m| m.is_file());
        if has_generated_stub_dir {
            for entry in walkdir::WalkDir::new(&stub_dir).follow_root_links(false) {
                let entry = entry?;
                let file_type = entry.file_type();
                if (!file_type.is_file() && !file_type.is_symlink())
                    || entry.path().extension().and_then(|e| e.to_str()) != Some("pyi")
                {
                    continue;
                }
                let path = entry.into_path();
                let rel = path
                    .strip_prefix(output)
                    .expect("WalkDir entry under stub_dir is prefixed by output");
                if !laid_out.contains_key(rel) {
                    record_stale(path, file_type.is_file(), file_type.is_symlink())?;
                }
            }
        }

        // Write replacement stubs atomically before removing stale files so a
        // write error preserves previous working stubs and hard-linked files
        // outside `output` are never modified in place.
        for (rel_path, content) in ordered_writes {
            let path = output.join(rel_path);
            write_file_atomically(&path, content)?;
        }

        for path in &skipped_symlinks {
            crate::ui::warning!(
                "⚠️  Warning: Skipping symlink `{}` during stale stub cleanup; remove it manually if it is no longer needed",
                path.display()
            );
        }
        for path in &stale_files {
            fs::remove_file(path)?;
        }
        prune_empty_dirs(&stale_files, &stub_dir, &protected)?;
        Ok(())
    }
}

/// Write `content` to a temporary file in `path`'s parent directory and
/// atomically rename it into place so existing hard links are unlinked rather
/// than overwritten in place.
fn write_file_atomically(path: &Path, content: &str) -> Result<()> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent)?;

    // Request `0o666` on Unix so `open(2)` applies the process umask (matching
    // `fs::write`, typically yielding `0o644`) instead of `NamedTempFile`'s `0o600`.
    let mut temp_builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        temp_builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    let mut temp_file = temp_builder.tempfile_in(parent).with_context(|| {
        format!(
            "Failed to create temporary stub file in `{}`",
            parent.display()
        )
    })?;
    temp_file.write_all(content.as_bytes())?;
    temp_file
        .persist(path)
        .map_err(|err| err.error)
        .with_context(|| format!("Failed to write stub file `{}`", path.display()))?;
    Ok(())
}

/// Resolve existing `python-packages` entries to canonical paths once.
///
/// Uses `canonicalize` rather than opening files for reading so unreadable
/// (e.g. `0000`) configured files are still protected, and propagates any
/// non-`NotFound` I/O error instead of silently disabling protection.
fn canonicalize_protected_paths(protected_paths: &[PathBuf]) -> Result<HashSet<PathBuf>> {
    let mut canonical = HashSet::with_capacity(protected_paths.len());
    for path in protected_paths {
        match fs::canonicalize(path) {
            Ok(resolved) => {
                canonical.insert(resolved);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "Failed to resolve protected `python-packages` path `{}`",
                        path.display()
                    )
                });
            }
        }
    }
    Ok(canonical)
}

fn is_protected_path(path: &Path, protected_paths: &HashSet<PathBuf>) -> Result<bool> {
    if protected_paths.is_empty() {
        return Ok(false);
    }
    let canonical = fs::canonicalize(path).with_context(|| {
        format!(
            "Failed to resolve path `{}` while checking `python-packages` protection",
            path.display()
        )
    })?;
    Ok(protected_paths.contains(&canonical))
}

/// Remove directories under `stop_at` (inclusive) left empty by deleting
/// `removed_files`, walking upward and keeping any directory in
/// `protected_paths`.
fn prune_empty_dirs(
    removed_files: &[PathBuf],
    stop_at: &Path,
    protected_paths: &HashSet<PathBuf>,
) -> Result<()> {
    for file in removed_files {
        for dir in file.ancestors().skip(1) {
            if !dir.starts_with(stop_at)
                || !dir.symlink_metadata().is_ok_and(|m| m.is_dir())
                || is_protected_path(dir, protected_paths)?
                || fs::read_dir(dir)?.next().is_some()
            {
                break;
            }
            fs::remove_dir(dir)?;
        }
    }
    Ok(())
}

/// Discover pre-existing top-level stub files (`<ext>.pyi` and `.pyi` /
/// `py.typed` files under a non-package `<ext>/` directory) not already
/// covered by `package_dirs`.
///
/// Returns an empty `Vec` unless `placement` is [`ExtensionPlacement::TopLevel`].
pub(super) fn discover_top_level_stubs(
    python_root: &Path,
    placement: &ExtensionPlacement,
    extension_name: &str,
    package_dirs: &[PathBuf],
) -> Vec<PathBuf> {
    if !placement.is_top_level() {
        return Vec::new();
    }
    let layout = StubLayout::from_placement(placement, extension_name);
    let mut stubs = Vec::new();
    if let Some(module_file) = layout.module_file {
        let stub_file = python_root.join(module_file);
        if stub_file.is_file()
            && !package_dirs
                .iter()
                .any(|p| p == &stub_file || stub_file.starts_with(p))
        {
            stubs.push(stub_file);
        }
    }
    let stub_dir = python_root.join(layout.package_dir);
    if stub_dir.is_dir()
        && !package_dirs
            .iter()
            .any(|p| p == &stub_dir || stub_dir.starts_with(p))
    {
        stubs.extend(collect_stub_files(&stub_dir));
    }
    stubs
}
