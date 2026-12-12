use super::ExtensionPlacement;
use anyhow::{Result, bail};
use fs_err as fs;
use std::collections::HashMap;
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
    /// preserving unrelated files, symlinks, and exact paths in
    /// `protected_paths`.
    ///
    /// Protection is exact-path only: it keeps entries listed in
    /// `python-packages` existing on disk so subsequent `pyproject.toml`
    /// resolution stays valid (stale `.pyi` files inside a listed stub
    /// directory are still cleaned, while the directory itself is not pruned).
    /// Fails before mutating disk if a stale `.pyi` file is listed in
    /// `protected_paths` or if any write target traverses a symlink.
    pub(crate) fn write_to_dir(
        &self,
        output: &Path,
        protected_paths: &[&Path],
        stubs: HashMap<PathBuf, String>,
    ) -> Result<()> {
        let laid_out = self.layout_generated_files(stubs);
        let stub_dir = output.join(&self.package_dir);

        // Refuse to write through a symlinked target file, `<ext>/`, or any
        // directory inside it. Ancestors above `<ext>/` may be symlinks.
        let mut targets: Vec<PathBuf> = laid_out.keys().map(|rel| output.join(rel)).collect();
        targets.sort();
        for target in &targets {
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

        // Stale stubs: `<ext>.pyi` when no longer generated, plus any `.pyi`
        // under a real `<ext>/` directory that this run does not rewrite.
        let mut candidates: Vec<PathBuf> = self
            .stale_file(&laid_out)
            .map(|rel| output.join(rel))
            .into_iter()
            .collect();
        if stub_dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            for entry in walkdir::WalkDir::new(&stub_dir).follow_root_links(false) {
                let path = entry?.into_path();
                let rel = path
                    .strip_prefix(output)
                    .expect("WalkDir entry under stub_dir is prefixed by output");
                if path.extension().and_then(|e| e.to_str()) == Some("pyi")
                    && !laid_out.contains_key(rel)
                {
                    candidates.push(path);
                }
            }
        }

        let mut stale_files = Vec::new();
        let mut skipped_symlinks = Vec::new();
        for path in candidates {
            let Ok(meta) = path.symlink_metadata() else {
                continue;
            };
            if meta.is_symlink() {
                skipped_symlinks.push(path);
            } else if meta.is_file() {
                if is_protected_path(&path, protected_paths) {
                    bail!(
                        "Cannot remove stale stub file `{}` because it is listed directly in `python-packages`, \
                         so deleting it would break subsequent builds. Remove the entry from `python-packages` \
                         in pyproject.toml and re-run `maturin generate-stubs`.",
                        path.display()
                    );
                }
                stale_files.push(path);
            }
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
        prune_empty_dirs(&stale_files, &stub_dir, protected_paths)?;

        for (rel_path, content) in laid_out {
            let path = output.join(rel_path);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, content)?;
        }
        Ok(())
    }
}

fn is_protected_path(path: &Path, protected_paths: &[&Path]) -> bool {
    protected_paths
        .iter()
        .any(|protected| same_file::is_same_file(path, protected).unwrap_or(false))
}

/// Remove directories under `stop_at` (inclusive) left empty by deleting
/// `removed_files`, walking upward and keeping any directory in
/// `protected_paths`.
fn prune_empty_dirs(
    removed_files: &[PathBuf],
    stop_at: &Path,
    protected_paths: &[&Path],
) -> Result<()> {
    for file in removed_files {
        for dir in file.ancestors().skip(1) {
            if !dir.starts_with(stop_at)
                || !dir.symlink_metadata().is_ok_and(|m| m.is_dir())
                || is_protected_path(dir, protected_paths)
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
