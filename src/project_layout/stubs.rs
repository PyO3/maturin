use super::ExtensionPlacement;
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
pub enum StubLayout {
    /// Wrapped pure-Rust package: stubs live directly inside `<package_dir>/`
    /// (`__init__.pyi`, submodule `.pyi` files, and `py.typed`).
    Wrapped {
        /// Wheel-relative wrapper package directory (`<extension_name>`).
        package_dir: PathBuf,
    },
    /// In-package or top-level extension: a single `__init__.pyi` is inlined as
    /// `<module_file>` (`<module_dir>/<ext>.pyi`), while multi-file stubs live
    /// inside `<package_dir>/` (`<module_dir>/<ext>/`).
    Extension {
        /// Wheel-relative single-file stub path (`<module_dir>/<ext>.pyi`).
        module_file: PathBuf,
        /// Wheel-relative multi-file stub directory (`<module_dir>/<ext>`).
        package_dir: PathBuf,
    },
}

impl StubLayout {
    pub(crate) fn from_placement(placement: &ExtensionPlacement, extension_name: &str) -> Self {
        let module_dir = placement.wheel_dir(extension_name);
        match placement {
            ExtensionPlacement::Wrapped => Self::Wrapped {
                package_dir: module_dir,
            },
            ExtensionPlacement::InPackage(_) | ExtensionPlacement::TopLevel => Self::Extension {
                module_file: module_dir.join(format!("{extension_name}.pyi")),
                package_dir: module_dir.join(extension_name),
            },
        }
    }

    /// Returns `true` if `wheel_relative_path` is a pre-existing extension stub
    /// that would be replaced when automatic stub generation is enabled, while
    /// leaving unrelated package files and stubs untouched.
    pub fn contains_stub(&self, wheel_relative_path: &Path) -> bool {
        let is_pyi = wheel_relative_path.extension().and_then(|e| e.to_str()) == Some("pyi");
        match self {
            Self::Wrapped { package_dir } => {
                wheel_relative_path.starts_with(package_dir)
                    && (is_pyi
                        || (wheel_relative_path.file_name().and_then(|n| n.to_str())
                            == Some("py.typed")
                            && wheel_relative_path.parent() == Some(package_dir.as_path())))
            }
            Self::Extension {
                module_file,
                package_dir,
            } => {
                is_pyi
                    && (wheel_relative_path == module_file
                        || wheel_relative_path.starts_with(package_dir))
            }
        }
    }

    /// Map raw introspected stub files (keyed relative to the extension package
    /// root) onto their final wheel / output-relative paths.
    pub fn layout_generated_files(
        &self,
        mut stubs: HashMap<PathBuf, String>,
    ) -> HashMap<PathBuf, String> {
        let mut laid_out = HashMap::with_capacity(stubs.len());
        match self {
            Self::Wrapped { package_dir } => {
                for (path, stub_content) in stubs {
                    laid_out.insert(package_dir.join(path), stub_content);
                }
            }
            Self::Extension {
                module_file,
                package_dir,
            } => {
                if stubs.len() == 1
                    && let Some(init_stub_content) = stubs.remove(Path::new("__init__.pyi"))
                {
                    laid_out.insert(module_file.clone(), init_stub_content);
                } else {
                    for (path, stub_content) in stubs {
                        laid_out.insert(package_dir.join(path), stub_content);
                    }
                }
            }
        }
        laid_out
    }

    /// Return the wheel/output-relative stub directory whose stale files should
    /// be cleared before writing `laid_out` stubs to disk (used by
    /// `maturin generate-stubs`).
    pub fn stale_directory(&self, laid_out: &HashMap<PathBuf, String>) -> Option<&Path> {
        match self {
            Self::Wrapped { package_dir } => Some(package_dir.as_path()),
            Self::Extension { package_dir, .. } => {
                if laid_out.len() > 1
                    || laid_out
                        .keys()
                        .next()
                        .is_some_and(|p| p.starts_with(package_dir))
                {
                    Some(package_dir.as_path())
                } else {
                    None
                }
            }
        }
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
    let StubLayout::Extension {
        module_file,
        package_dir,
    } = StubLayout::from_placement(placement, extension_name)
    else {
        return Vec::new();
    };
    let mut stubs = Vec::new();
    let stub_file = python_root.join(module_file);
    if stub_file.is_file()
        && !package_dirs
            .iter()
            .any(|p| p == &stub_file || stub_file.starts_with(p))
    {
        stubs.push(stub_file);
    }
    let stub_dir = python_root.join(package_dir);
    if stub_dir.is_dir()
        && !package_dirs
            .iter()
            .any(|p| p == &stub_dir || stub_dir.starts_with(p))
    {
        stubs.extend(collect_stub_files(&stub_dir));
    }
    stubs
}
