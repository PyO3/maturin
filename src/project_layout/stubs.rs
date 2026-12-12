use super::ExtensionPlacement;
use anyhow::Result;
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

    /// Return the wheel/output-relative stub directory whose stale files should
    /// be cleared before writing `laid_out` stubs to disk (used by
    /// `maturin generate-stubs`).
    pub(crate) fn stale_directory(&self, laid_out: &HashMap<PathBuf, String>) -> Option<&Path> {
        if self.module_file.is_none()
            || laid_out.len() > 1
            || laid_out
                .keys()
                .next()
                .is_some_and(|p| p.starts_with(&self.package_dir))
        {
            Some(self.package_dir.as_path())
        } else {
            None
        }
    }

    /// Write introspected stub files to `output` on disk, clearing any stale
    /// stub directory before writing.
    pub(crate) fn write_to_dir(
        &self,
        output: &Path,
        stubs: HashMap<PathBuf, String>,
    ) -> Result<()> {
        let laid_out = self.layout_generated_files(stubs);

        if let Some(rel_dir) = self.stale_directory(&laid_out) {
            let dir = output.join(rel_dir);
            if dir.exists() {
                fs::remove_dir_all(&dir)?;
            }
        }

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
