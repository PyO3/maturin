mod placement;
mod resolver;
mod stubs;
#[cfg(test)]
mod tests;

pub use placement::ExtensionPlacement;
pub use resolver::ProjectResolver;
pub(crate) use stubs::StubLayout;

use crate::PyProjectToml;
use crate::pyproject_toml::ExtensionLayout;
use crate::util::normalize_lexical;
use anyhow::{Context, Result, bail};
use normpath::PathExt as _;
use placement::{ModuleName, resolve_extension_placement};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tracing::debug;

/// Deduplicate paths so nested entries (e.g. `pkg` and `pkg/sub`) are never
/// walked twice.
fn deduplicate_package_dirs(mut dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut unique = Vec::with_capacity(dirs.len());
    for dir in dirs.drain(..) {
        if !unique.contains(&dir) {
            unique.push(dir);
        }
    }
    let all = unique.clone();
    unique.retain(|pkg| {
        !all.iter()
            .any(|other| other != pkg && pkg.starts_with(other))
    });
    unique
}

/// Returns `true` when `project_root` uses the Python-first `src/` + `rust/Cargo.toml` layout.
pub(super) fn has_python_src_layout(
    project_root: &Path,
    project_name: &str,
    python_packages: &[String],
) -> bool {
    if !project_root.join("rust").join("Cargo.toml").is_file() {
        return false;
    }
    let import_name = project_name.replace('-', "_");
    let mut package_init = HashSet::new();
    package_init.insert(
        project_root
            .join("src")
            .join(import_name)
            .join("__init__.py"),
    );
    for package in python_packages {
        package_init.insert(project_root.join("src").join(package).join("__init__.py"));
    }
    package_init.iter().any(|x| x.is_file())
}

/// Validated Python source tree configuration for a project with Python packages.
///
/// Fields are private so the invariants established during resolution
/// (normalized, deduplicated existing package paths and pre-discovered
/// top-level stub files) cannot be broken after construction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PythonLayout {
    python_dir: PathBuf,
    configured_packages: Vec<PathBuf>,
    package_dirs: Vec<PathBuf>,
    top_level_stubs: Vec<PathBuf>,
}

impl PythonLayout {
    /// Create a `PythonLayout` from already-validated paths (for unit tests).
    #[cfg(test)]
    pub(crate) fn for_test(python_dir: PathBuf, package_dirs: Vec<PathBuf>) -> Self {
        Self {
            python_dir,
            configured_packages: package_dirs.clone(),
            package_dirs: deduplicate_package_dirs(package_dirs),
            top_level_stubs: Vec::new(),
        }
    }

    /// Root directory containing the Python source packages (`python-source`,
    /// auto-detected `src/`, or `project_root`).
    pub fn python_dir(&self) -> &Path {
        &self.python_dir
    }

    /// Normalized paths explicitly listed in `[tool.maturin] python-packages`
    /// (retained prior to deduplication so cleanup can preserve every path
    /// required by `pyproject.toml`).
    pub(crate) fn configured_packages(&self) -> &[PathBuf] {
        &self.configured_packages
    }

    /// Normalized, deduplicated Python package/module paths on disk to copy
    /// into wheels and sdists.
    pub fn package_dirs(&self) -> &[PathBuf] {
        &self.package_dirs
    }

    /// Pre-existing top-level stub files (`<extension_name>.pyi` and/or `.pyi` /
    /// `py.typed` files inside a non-package `<extension_name>/` directory) to
    /// package alongside a [`ExtensionPlacement::TopLevel`] extension.
    pub fn top_level_stubs(&self) -> &[PathBuf] {
        &self.top_level_stubs
    }
}

/// Where a build artifact or generated file should be installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InstallLocation<'a> {
    /// Install into the wheel archive.
    Archive,
    /// Install directly into the Python source tree on disk (editable builds).
    SourceTree(&'a Path),
}

/// Resolved layout of a maturin project (pure Rust or mixed Python/Rust) and
/// whether it has wheel data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectLayout {
    /// Contains the absolute path to the project root directory
    pub project_root: PathBuf,
    /// Leaf name of the compiled Rust extension module (e.g. `"_native"` for
    /// `module-name = "my_pkg._native"` or `"_native"`).
    pub extension_name: String,
    /// Where the compiled extension module is placed inside the wheel.
    pub placement: ExtensionPlacement,
    /// Python source tree details when `python-source` is configured, Python
    /// packages exist, or top-level stubs are present; `None` otherwise.
    pub python: Option<PythonLayout>,
    /// The location of the wheel data, if any
    pub data: Option<PathBuf>,
}

impl ProjectLayout {
    /// Returns `true` if the project has Python packages to copy into wheels
    /// (or expose via `.pth` in editable installs).
    pub fn has_python_packages(&self) -> bool {
        !self.python_package_dirs().is_empty()
    }

    // Path accessors — which one to use:
    // - `python_dir()`: root of the Python source tree (for `.pth`, copying
    //   `python_package_dirs()`, and sdist path computation).
    // - `extension_install_location(editable)`: where compiled extensions and
    //   generated bindings go (`SourceTree` only for editable `InPackage`).
    // - `include_install_location(editable, target)`: where an `OUT_DIR`
    //   include goes (`SourceTree` for editable `InPackage`, or editable
    //   `TopLevel` when `target` lands inside a listed `python-packages` dir).

    /// Root directory for Python sources, if the project has Python packages.
    ///
    /// Returns `None` for pure-Rust projects with no Python packages (callers
    /// that need a fallback root for sdist path calculations should explicitly
    /// use `.unwrap_or(&project_layout.project_root)`).
    pub fn python_dir(&self) -> Option<&Path> {
        self.python.as_ref().map(PythonLayout::python_dir)
    }

    /// Normalized, deduplicated Python package/module paths on disk to copy
    /// into wheels and sdists (empty when there are no Python packages).
    pub fn python_package_dirs(&self) -> &[PathBuf] {
        self.python.as_ref().map_or(&[], PythonLayout::package_dirs)
    }

    /// Pre-existing top-level stub files to package alongside a
    /// [`ExtensionPlacement::TopLevel`] extension.
    pub fn top_level_stubs(&self) -> &[PathBuf] {
        self.python
            .as_ref()
            .map_or(&[], PythonLayout::top_level_stubs)
    }

    /// Where an `OUT_DIR` include file targeting `target` (wheel-relative) is
    /// installed for this build.
    ///
    /// - Non-editable builds or [`ExtensionPlacement::Wrapped`]:
    ///   [`InstallLocation::Archive`].
    /// - Editable [`ExtensionPlacement::InPackage`]:
    ///   [`InstallLocation::SourceTree`].
    /// - Editable [`ExtensionPlacement::TopLevel`]:
    ///   [`InstallLocation::SourceTree`] only when `target` falls inside one of
    ///   `python_package_dirs()` (which Python imports from disk via `.pth`);
    ///   targets outside listed packages (including `<extension_name>/...`)
    ///   return [`InstallLocation::Archive`] so they cannot create a directory
    ///   under `python_dir` that flips layout on subsequent builds.
    pub(crate) fn include_install_location(
        &self,
        editable: bool,
        target: &Path,
    ) -> InstallLocation<'_> {
        if !editable {
            return InstallLocation::Archive;
        }
        let Some(py) = self.python.as_ref() else {
            return InstallLocation::Archive;
        };
        match &self.placement {
            ExtensionPlacement::Wrapped => InstallLocation::Archive,
            ExtensionPlacement::InPackage(_) => InstallLocation::SourceTree(py.python_dir()),
            ExtensionPlacement::TopLevel => {
                let candidate = normalize_lexical(&py.python_dir().join(target));
                let inside_listed_pkg = py
                    .package_dirs()
                    .iter()
                    .any(|pkg| pkg.is_dir() && candidate.starts_with(pkg));
                if inside_listed_pkg {
                    InstallLocation::SourceTree(py.python_dir())
                } else {
                    InstallLocation::Archive
                }
            }
        }
    }

    /// Where compiled extension artifacts and generated binding files are
    /// installed for this build.
    ///
    /// Returns [`InstallLocation::SourceTree`] only for editable builds where
    /// the extension lives inside a Python package ([`ExtensionPlacement::InPackage`]),
    /// so Python imports it from the editable package directory. Non-editable
    /// builds, [`ExtensionPlacement::Wrapped`], and [`ExtensionPlacement::TopLevel`]
    /// return [`InstallLocation::Archive`] so the extension (and any generated
    /// stubs / CFFI / UniFFI wrapper package) goes into the wheel archive
    /// without polluting `python_dir`.
    pub(crate) fn extension_install_location(&self, editable: bool) -> InstallLocation<'_> {
        if !editable {
            return InstallLocation::Archive;
        }
        match (&self.placement, &self.python) {
            (ExtensionPlacement::InPackage(_), Some(py)) => {
                InstallLocation::SourceTree(py.python_dir())
            }
            _ => InstallLocation::Archive,
        }
    }

    /// Directory holding the extension module, relative to the root of the wheel.
    pub fn module_dir(&self) -> PathBuf {
        self.placement.wheel_dir(&self.extension_name)
    }

    /// Directory holding a bridge-generated package (CFFI / UniFFI), relative
    /// to the wheel root.
    pub fn generated_package_dir(&self) -> PathBuf {
        self.placement.generated_package_dir(&self.extension_name)
    }

    /// Layout and precedence rules for this extension's type stub files.
    pub(crate) fn stub_layout(&self) -> StubLayout {
        StubLayout::from_placement(&self.placement, &self.extension_name)
    }

    /// Write introspected stub files to `output` according to this layout,
    /// removing stale `.pyi` files while preserving unrelated files, symlinks,
    /// and the exact paths listed in `python-packages` (so subsequent
    /// `pyproject.toml` resolution stays valid; stale `.pyi` files inside a
    /// listed stub directory are still cleaned).
    pub fn write_stubs(&self, output: &Path, stubs: HashMap<PathBuf, String>) -> Result<()> {
        let protected: Vec<&Path> = self
            .python
            .as_ref()
            .map(|py| {
                py.configured_packages()
                    .iter()
                    .map(PathBuf::as_path)
                    .collect()
            })
            .unwrap_or_default();
        self.stub_layout().write_to_dir(output, &protected, stubs)
    }

    pub(crate) fn resolve_from_pyproject(
        project_root: &Path,
        module_name: &str,
        pyproject: Option<&PyProjectToml>,
    ) -> Result<ProjectLayout> {
        let python_packages = pyproject
            .and_then(|x| x.python_packages())
            .unwrap_or_default()
            .to_vec();
        let py_root = match pyproject.and_then(|x| x.python_source()) {
            Some(py_src) => project_root
                .join(py_src)
                .normalize()
                .with_context(|| {
                    format!(
                        "python-source is set to `{}` but the directory does not exist. \
                        Either create the directory or remove the `python-source` setting \
                        from pyproject.toml.",
                        py_src.display()
                    )
                })?
                .into_path_buf(),
            None => match pyproject.and_then(|x| x.project_name()) {
                Some(project_name) => {
                    if has_python_src_layout(project_root, project_name, &python_packages) {
                        project_root.join("src")
                    } else {
                        project_root.to_path_buf()
                    }
                }
                None => project_root.to_path_buf(),
            },
        };
        let data = pyproject.and_then(|x| x.data()).map(|data| {
            if data.is_absolute() {
                data.to_path_buf()
            } else {
                project_root.join(data)
            }
        });
        let custom_python_source = pyproject.and_then(|x| x.python_source()).is_some();
        let extension_layout = pyproject.map(|x| x.extension_layout()).unwrap_or_default();
        Self::determine(
            project_root,
            module_name,
            py_root,
            python_packages,
            data,
            custom_python_source,
            extension_layout,
        )
    }

    /// Resolve whether the project uses a wrapped pure-Rust layout, an
    /// in-package mixed layout, or a top-level extension module.
    fn determine(
        project_root: &Path,
        module_name: &str,
        python_root: PathBuf,
        configured_packages: Vec<String>,
        data: Option<PathBuf>,
        custom_python_source: bool,
        extension_layout: ExtensionLayout,
    ) -> Result<ProjectLayout> {
        let module = ModuleName::parse(module_name);
        let python_root = normalize_lexical(&python_root);
        let packages = resolve_python_packages(&python_root, &configured_packages)?;

        let placement = resolve_extension_placement(
            extension_layout,
            &module,
            &python_root,
            &packages,
            custom_python_source,
        )?;

        let python = resolve_python_layout(
            python_root,
            packages,
            &module,
            &placement,
            custom_python_source,
        )?;

        let data = resolve_data_dir(project_root, module_name, data)?;

        debug!(
            project_root = %project_root.display(),
            extension_name = %module.extension,
            module_name = %module_name,
            placement = ?placement,
            python = ?python,
            "Project layout resolved"
        );

        Ok(ProjectLayout {
            project_root: project_root.to_path_buf(),
            extension_name: module.extension.to_owned(),
            placement,
            python,
            data,
        })
    }
}

/// Normalize `python-packages` entries lexically (without following symlinks,
/// so symlinked packages under `python_root` stay prefixed by `python_root` for
/// `strip_prefix`) and verify each exists on disk.
fn resolve_python_packages(
    python_root: &Path,
    configured_packages: &[String],
) -> Result<Vec<PathBuf>> {
    let mut package_dirs = Vec::with_capacity(configured_packages.len());
    for package in configured_packages {
        let package_path = normalize_lexical(&python_root.join(package));
        if !package_path.exists() {
            bail!(
                "python-packages entry `{package}` does not exist at `{}`",
                package_path.display()
            );
        }
        package_dirs.push(package_path);
    }
    Ok(package_dirs)
}

/// Resolve the optional wheel `.data` directory.
fn resolve_data_dir(
    project_root: &Path,
    module_name: &str,
    data: Option<PathBuf>,
) -> Result<Option<PathBuf>> {
    if let Some(data) = data {
        if !data.is_dir() {
            bail!("No such data directory {}", data.display());
        }
        Ok(Some(data))
    } else if project_root.join(format!("{module_name}.data")).is_dir() {
        Ok(Some(project_root.join(format!("{module_name}.data"))))
    } else {
        Ok(None)
    }
}

/// Build the validated [`PythonLayout`] (package directories and pre-existing
/// top-level stubs) once extension placement has been decided.
fn resolve_python_layout(
    python_root: PathBuf,
    mut raw_package_dirs: Vec<PathBuf>,
    module: &ModuleName<'_>,
    placement: &ExtensionPlacement,
    custom_python_source: bool,
) -> Result<Option<PythonLayout>> {
    let configured_packages = raw_package_dirs.clone();
    let module_pkg_path = python_root.join(module.root);
    if matches!(placement, ExtensionPlacement::InPackage(_)) {
        raw_package_dirs.insert(0, normalize_lexical(&module_pkg_path));
    }
    let package_dirs = deduplicate_package_dirs(raw_package_dirs);

    let top_level_stubs = if placement.is_top_level() {
        // Reject clashes with a top-level `<extension_name>.py` module
        // (paths are already normalized, so `./_native.py` is caught while
        // nested `my_pkg/_native.py` is allowed). A listed `<extension_name>/`
        // directory without `__init__.py` (such as a stub-only directory) does
        // not shadow `<extension_name>.<so>` and is allowed; packages with
        // `__init__.py` are rejected during placement resolution.
        let top_level_py = normalize_lexical(&python_root.join(format!("{}.py", module.extension)));
        for pkg_path in &package_dirs {
            if pkg_path == &top_level_py && pkg_path.is_file() {
                let rel = pkg_path.strip_prefix(&python_root).unwrap_or(pkg_path);
                bail!(
                    "module-name `{}` conflicts with Python module `{}` in `python-packages`",
                    module.extension,
                    rel.display()
                );
            }
        }

        // Pre-discover top-level stubs (`<ext>.pyi` and `.pyi`/`py.typed`
        // files under a non-package `<ext>/` dir), excluding any already
        // covered by `package_dirs`.
        stubs::discover_top_level_stubs(&python_root, placement, module.extension, &package_dirs)
    } else {
        Vec::new()
    };

    if matches!(placement, ExtensionPlacement::InPackage(_))
        || (placement.is_top_level() && !package_dirs.is_empty())
    {
        crate::ui::status!("🍹 Building a mixed python/rust project");
    }

    if custom_python_source || !package_dirs.is_empty() || !top_level_stubs.is_empty() {
        Ok(Some(PythonLayout {
            python_dir: python_root,
            configured_packages,
            package_dirs,
            top_level_stubs,
        }))
    } else {
        Ok(None)
    }
}
