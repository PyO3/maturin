use crate::pyproject_toml::ExtensionLayout;
use anyhow::{Result, bail};
use std::path::{Path, PathBuf};
use tracing::debug;

/// Where the compiled extension module is placed inside the wheel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtensionPlacement {
    /// Pure-Rust wrapper package: maturin generates `<extension_name>/__init__.py`
    /// and places the extension at `<extension_name>/<extension_name>.<ext>`.
    Wrapped,
    /// Extension placed inside an existing Python package directory
    /// (e.g. `my_pkg` or `my/example/namespace`).
    InPackage(PathBuf),
    /// Top-level extension module at the wheel root (`<extension_name>.<ext>`),
    /// next to `python-packages`.
    TopLevel,
}

impl ExtensionPlacement {
    /// Returns `true` if maturin generates a wrapper package around the extension.
    pub fn is_wrapped(&self) -> bool {
        matches!(self, Self::Wrapped)
    }

    /// Returns `true` if the extension sits at the wheel root next to `python-packages`.
    pub fn is_top_level(&self) -> bool {
        matches!(self, Self::TopLevel)
    }

    /// Directory holding the extension module, relative to the wheel root.
    pub fn wheel_dir(&self, extension_name: &str) -> PathBuf {
        match self {
            Self::Wrapped => PathBuf::from(extension_name),
            Self::InPackage(dir) => dir.clone(),
            Self::TopLevel => PathBuf::new(),
        }
    }

    /// Directory holding a bridge-generated package (CFFI / UniFFI), relative
    /// to the wheel root.
    ///
    /// Both `Wrapped` and `TopLevel` place the generated `<extension_name>/`
    /// package at the wheel root; `InPackage(dir)` nests it inside `<dir>/<extension_name>/`.
    pub fn generated_package_dir(&self, extension_name: &str) -> PathBuf {
        match self {
            Self::Wrapped | Self::TopLevel => PathBuf::from(extension_name),
            Self::InPackage(dir) => dir.join(extension_name),
        }
    }
}

/// Parsed representation of `[tool.maturin] module-name`.
pub(super) struct ModuleName<'a> {
    /// Full module name as configured (e.g. `"my_pkg._native"` or `"_native"`).
    pub(super) full: &'a str,
    /// Top-level segment (e.g. `"my_pkg"` for `"my_pkg._native"`, or `"_native"`).
    pub(super) root: &'a str,
    /// Leaf extension name (e.g. `"_native"`).
    pub(super) extension: &'a str,
    /// Parent package path for dotted names (e.g. `my/example` for
    /// `"my.example._native"`), or `None` for single-segment names.
    package_dir: Option<PathBuf>,
}

impl<'a> ModuleName<'a> {
    pub(super) fn parse(module_name: &'a str) -> Self {
        let parts: Vec<&str> = module_name.split('.').collect();
        let root = parts[0];
        let extension = parts[parts.len() - 1];
        let package_dir = (parts.len() > 1).then(|| parts[..parts.len() - 1].iter().collect());
        Self {
            full: module_name,
            root,
            extension,
            package_dir,
        }
    }

    pub(super) fn is_dotted(&self) -> bool {
        self.package_dir.is_some()
    }

    pub(super) fn in_package_dir(&self) -> PathBuf {
        self.package_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from(self.full))
    }
}

/// Returns `true` if `dir` contains at least one runtime Python module (`.py`
/// file, recursively).
///
/// Unknown files (such as macOS `.DS_Store` or editor swap files), type stubs
/// (`.pyi`, `py.typed`), and Rust crate files (`Cargo.toml`) do not make a
/// directory a runtime Python package.
fn contains_python_source(dir: &Path) -> bool {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .flatten()
        .any(|entry| {
            entry.file_type().is_file()
                && entry.path().extension().and_then(|e| e.to_str()) == Some("py")
        })
}

/// Check whether `<python_root>/<module_root>` is a runtime Python package
/// directory:
/// - Always exclude Rust crate directories (`Cargo.toml` without `__init__.py`),
///   even if they contain Python utility scripts.
/// - For single-segment `module-name`, require at least one `.py` file
///   somewhere under the directory so stub-only directories (even with stray
///   `.DS_Store` / swap files) are never mistaken for runtime Python packages.
/// - For dotted `module-name` (`a.b._ext`), allow empty PEP 420 namespace
///   directories.
fn is_runtime_python_package(module_pkg_path: &Path, is_dotted: bool) -> bool {
    if !module_pkg_path.is_dir() {
        false
    } else if module_pkg_path.join("Cargo.toml").is_file()
        && !module_pkg_path.join("__init__.py").is_file()
    {
        debug!("No __init__.py file found in {}", module_pkg_path.display());
        false
    } else {
        is_dotted || contains_python_source(module_pkg_path)
    }
}

/// Select and validate where the compiled extension module will be placed.
///
/// When `extension_layout` is explicit (anything other than `auto`), validate
/// against disk/config without probing disk to pick placement.
pub(super) fn resolve_extension_placement(
    extension_layout: ExtensionLayout,
    module: &ModuleName<'_>,
    python_root: &Path,
    configured_packages: &[PathBuf],
    custom_python_source: bool,
) -> Result<ExtensionPlacement> {
    let module_pkg_path = python_root.join(module.root);
    let has_module_pkg = || is_runtime_python_package(&module_pkg_path, module.is_dotted());

    match extension_layout {
        ExtensionLayout::InPackage => {
            if !has_module_pkg() {
                if module.is_dotted() {
                    bail!(
                        "extension-layout = \"in-package\" requires package `{}` \
                         for module-name `{}`, which does not exist at `{}`.",
                        module.root,
                        module.full,
                        module_pkg_path.display()
                    );
                } else {
                    bail!(
                        "extension-layout = \"in-package\" requires `{}` to be a Python \
                         package directory (containing Python source files), but none was found.",
                        module_pkg_path.display()
                    );
                }
            }
            Ok(ExtensionPlacement::InPackage(module.in_package_dir()))
        }
        ExtensionLayout::TopLevel => {
            if module.is_dotted() {
                bail!(
                    "extension-layout = \"top-level\" requires a single-segment \
                     module-name, got `{}`.",
                    module.full
                );
            }
            if module_pkg_path.join("__init__.py").is_file() {
                bail!(
                    "extension-layout = \"top-level\" conflicts with existing Python package \
                     at `{}` (contains `__init__.py`, which would shadow the top-level \
                     extension).",
                    module_pkg_path.display()
                );
            }
            Ok(ExtensionPlacement::TopLevel)
        }
        ExtensionLayout::Wrapped => {
            if module.is_dotted() {
                bail!(
                    "extension-layout = \"wrapped\" requires a single-segment \
                     module-name, got `{}`.",
                    module.full
                );
            }
            if module_pkg_path.join("__init__.py").is_file() {
                bail!(
                    "extension-layout = \"wrapped\" conflicts with existing Python package \
                     at `{}` (contains `__init__.py`, which would collide with the generated \
                     wrapper package).",
                    module_pkg_path.display()
                );
            }
            Ok(ExtensionPlacement::Wrapped)
        }
        ExtensionLayout::Auto => {
            if has_module_pkg() {
                Ok(ExtensionPlacement::InPackage(module.in_package_dir()))
            } else if custom_python_source {
                if !configured_packages.is_empty() {
                    if module.is_dotted() {
                        bail!(
                            "module-name `{}` refers to package `{}`, \
                            which does not exist at `{}`.",
                            module.full,
                            module.root,
                            module_pkg_path.display()
                        );
                    }
                    Ok(ExtensionPlacement::TopLevel)
                } else {
                    bail!(
                        "python-source is set to `{}`, but the python module at `{}` \
                        does not exist. Either create the Python module, specify \
                        `python-packages`, or remove the `python-source` setting \
                        from pyproject.toml.",
                        python_root.display(),
                        module_pkg_path.display()
                    );
                }
            } else {
                // Pure-Rust wrapper package (`<ext>/__init__.py` + `<ext>/<ext>.<so>`).
                // Any extra `python-packages` in flat layout are still preserved in
                // `python` for full backward compatibility.
                Ok(ExtensionPlacement::Wrapped)
            }
        }
    }
}
