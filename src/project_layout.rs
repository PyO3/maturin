use crate::cargo_options::CargoOptions;
use crate::{CargoToml, Metadata24, PyProjectToml};
use anyhow::{Context, Result, bail, format_err};
use cargo_metadata::{Metadata, MetadataCommand};
use normpath::PathExt as _;
use std::collections::HashSet;
use std::env;
use std::io;
use std::path::{Path, PathBuf};
use tracing::{debug, instrument, warn};

/// Returns `true` if `dir` contains only type stub files (`.pyi`, `py.typed`)
/// and subdirectories thereof (with at least one `.pyi` file and no other files).
///
/// Multi-file type stubs generated for a top-level extension (e.g.
/// `src/_native/__init__.pyi`) live in a directory sharing the extension's name
/// and must not be mistaken for a runtime Python package on subsequent builds.
fn is_stub_only_dir(dir: &Path) -> bool {
    let mut has_pyi = false;
    for entry in walkdir::WalkDir::new(dir).into_iter().flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("pyi") {
            has_pyi = true;
        } else if path.file_name().and_then(|n| n.to_str()) == Some("py.typed") {
            continue;
        } else {
            return false;
        }
    }
    has_pyi
}

/// Returns `true` when `project_root` uses the Python-first `src/` + `rust/Cargo.toml` layout.
fn has_python_src_layout(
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

const PYPROJECT_TOML: &str = "pyproject.toml";

/// Python source tree configuration for a mixed Python/Rust project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PythonLayout {
    /// Absolute path to the directory containing the Python source packages
    /// (`python-source`, auto-detected `src/`, or `project_root`).
    pub python_dir: PathBuf,
    /// Deduplicated Python package or module paths relative to `python_dir`.
    ///
    /// Every entry exists on disk under `python_dir`. Includes the top-level
    /// package inferred from `module-name` (when its directory exists) plus any
    /// entries from `[tool.maturin] python-packages`.
    pub packages: Vec<String>,
    /// Directory inside the wheel (and under `python_dir` for editable installs)
    /// where the compiled extension module is placed.
    ///
    /// Empty (`""`) when the extension is a top-level module sitting at the
    /// wheel root next to `packages`; e.g. `"my_pkg"` or `"my/ns"` when nested
    /// inside a package.
    pub extension_dir: PathBuf,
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
    /// Python source tree details for mixed Python/Rust projects; `None` for
    /// pure Rust projects.
    pub python: Option<PythonLayout>,
    /// The location of the wheel data, if any
    pub data: Option<PathBuf>,
}

/// Project resolver
#[derive(Clone, Debug)]
pub struct ProjectResolver {
    /// Project layout
    pub project_layout: ProjectLayout,
    /// Cargo.toml path
    pub cargo_toml_path: PathBuf,
    /// Parsed Cargo.toml
    pub cargo_toml: CargoToml,
    /// pyproject.toml path
    pub pyproject_toml_path: PathBuf,
    /// Parsed pyproject.toml
    pub pyproject_toml: Option<PyProjectToml>,
    /// Rust module name
    pub module_name: String,
    /// Python Package Metadata 2.3
    pub metadata24: Metadata24,
    /// Cargo options
    pub cargo_options: CargoOptions,
    /// Cargo.toml as resolved by [cargo_metadata]
    pub cargo_metadata: Metadata,
    /// maturin options applied from pyproject.toml
    pub merged_pyproject_options: crate::cargo_options::MergedPyProjectOptions,
}

impl ProjectResolver {
    /// Resolve project layout
    pub fn resolve(
        cargo_manifest_path: Option<PathBuf>,
        mut cargo_options: CargoOptions,
        editable_install: bool,
        pyproject_toml_path: Option<PathBuf>,
        all_features_for_path_deps: bool,
    ) -> Result<Self> {
        let (manifest_file, pyproject_file, parsed_pyproject) =
            if let Some(pyproject_path) = pyproject_toml_path {
                // When an explicit pyproject.toml path is provided (e.g. from an
                // unpacked sdist), use it directly instead of discovering it by
                // walking up from the manifest.  This is needed when the Cargo
                // crate is excluded from the workspace and the pyproject.toml
                // lives outside the cargo workspace boundary.
                let cargo_toml = cargo_manifest_path
                    .context("manifest_path must be set when pyproject_toml_path is provided")?;
                let cargo_toml = cargo_toml
                    .normalize()
                    .with_context(|| {
                        format!(
                            "manifest path `{}` does not exist or is invalid",
                            cargo_toml.display()
                        )
                    })?
                    .into_path_buf();
                let pyproject_path = pyproject_path
                    .normalize()
                    .with_context(|| {
                        format!(
                            "pyproject.toml path `{}` does not exist or is invalid",
                            pyproject_path.display()
                        )
                    })?
                    .into_path_buf();
                (cargo_toml, pyproject_path, None)
            } else {
                Self::resolve_manifest_paths(cargo_manifest_path, &cargo_options)?
            };
        if !manifest_file.is_file() {
            bail!(
                "{} is not the path to a Cargo.toml",
                manifest_file.display()
            );
        }
        // Sanity checks in debug build
        debug_assert!(
            manifest_file.is_absolute(),
            "manifest_file {} is not absolute",
            manifest_file.display()
        );
        debug_assert!(
            pyproject_file.is_absolute(),
            "pyproject_file {} is not absolute",
            pyproject_file.display()
        );

        // Set Cargo manifest path
        cargo_options.manifest_path = Some(manifest_file.clone());

        let cargo_toml = CargoToml::from_path(&manifest_file)?;
        cargo_toml.check_removed_python_metadata()?;

        let manifest_dir = manifest_file.parent().unwrap();
        let pyproject_toml: Option<PyProjectToml> = if let Some(pyproject) = parsed_pyproject {
            pyproject.warn_bad_maturin_version();
            pyproject.warn_missing_build_backend();
            Some(pyproject)
        } else if pyproject_file.is_file() {
            let pyproject = PyProjectToml::new(&pyproject_file)?;
            pyproject.warn_bad_maturin_version();
            pyproject.warn_missing_build_backend();
            Some(pyproject)
        } else {
            None
        };
        let pyproject = pyproject_toml.as_ref();
        let tool_maturin = pyproject.and_then(|p| p.maturin());

        let mut merged_pyproject_options = if let Some(tool_maturin) = tool_maturin {
            cargo_options.merge_with_pyproject_toml(tool_maturin.clone(), editable_install)
        } else {
            crate::cargo_options::MergedPyProjectOptions::default()
        };

        // For standalone `maturin sdist` builds, enable `--all-features` when local path
        // dependencies exist so optional path dependencies are resolved and packaged into
        // the source distribution even if `[tool.maturin] features` is configured.
        if all_features_for_path_deps
            && !cargo_options.all_features
            && Self::has_path_dependencies(&manifest_file, &cargo_options)
        {
            cargo_options.all_features = true;
            merged_pyproject_options
                .applied
                .retain(|opt| *opt != "all-features");
        }

        let cargo_metadata = Self::resolve_cargo_metadata(&manifest_file, &cargo_options)?;

        let mut metadata24 = Metadata24::from_cargo_toml(manifest_dir, &cargo_metadata)
            .context("Failed to parse Cargo.toml into python metadata")?;
        if let Some(pyproject) = pyproject {
            let pyproject_dir = pyproject_file.parent().unwrap();
            let workspace_root = cargo_metadata.workspace_root.as_std_path();
            let allowed_metadata_root = if pyproject_dir.starts_with(workspace_root) {
                workspace_root
            } else {
                pyproject_dir
            };
            metadata24.merge_pyproject_toml_with_metadata_root(
                pyproject_dir,
                allowed_metadata_root,
                pyproject,
            )?;
        }

        let crate_name = &cargo_toml.package.name;

        // If the package name contains minuses, you must declare a module with
        // underscores as lib name
        // Precedence:
        //  * Explicitly declared pyproject.toml `tool.maturin.module-name`
        //  * Cargo.toml `lib.name`
        //  * pyproject.toml `project.name`
        //  * Cargo.toml `package.name`
        let module_name = pyproject
            .and_then(|x| x.module_name())
            .or(cargo_toml.lib.as_ref().and_then(|lib| lib.name.as_deref()))
            .or(pyproject
                .and_then(|pyproject| pyproject.project.as_ref())
                .map(|project| project.name.as_str()))
            .unwrap_or(crate_name)
            .to_owned();

        let project_root = if pyproject_file.is_file() {
            pyproject_file.parent().unwrap_or(manifest_dir)
        } else {
            manifest_dir
        };
        let project_layout =
            ProjectLayout::resolve_from_pyproject(project_root, &module_name, pyproject)?;
        Ok(Self {
            project_layout,
            cargo_toml_path: manifest_file,
            cargo_toml,
            pyproject_toml_path: pyproject_file,
            pyproject_toml,
            module_name,
            metadata24,
            cargo_options,
            cargo_metadata,
            merged_pyproject_options,
        })
    }

    /// Get cargo manifest file path and pyproject.toml path, reusing the parsed
    /// `PyProjectToml` when it had to be loaded during discovery.
    fn resolve_manifest_paths(
        cargo_manifest_path: Option<PathBuf>,
        cargo_options: &CargoOptions,
    ) -> Result<(PathBuf, PathBuf, Option<PyProjectToml>)> {
        // Avoid querying `current_dir` when an explicit manifest path was supplied.
        if cargo_manifest_path.is_some() {
            return Self::resolve_manifest_paths_in(
                Path::new(""),
                cargo_manifest_path,
                cargo_options,
            );
        }
        let current_dir = env::current_dir()
            .context("Failed to detect current directory ಠ_ಠ")?
            .normalize()?
            .into_path_buf();
        Self::resolve_manifest_paths_in(&current_dir, None, cargo_options)
    }

    fn resolve_manifest_paths_in(
        current_dir: &Path,
        cargo_manifest_path: Option<PathBuf>,
        cargo_options: &CargoOptions,
    ) -> Result<(PathBuf, PathBuf, Option<PyProjectToml>)> {
        // use command line argument if specified
        if let Some(path) = cargo_manifest_path {
            let path = path
                .normalize()
                .with_context(|| {
                    format!(
                        "manifest path `{}` does not exist or is invalid",
                        path.display()
                    )
                })?
                .into_path_buf();
            debug!(
                "Using cargo manifest path from command line argument: {:?}",
                path
            );
            // Probe only the workspace root with `--no-deps` so we don't resolve
            // the full dependency graph twice.
            let workspace_root = Self::resolve_workspace_root(&path, cargo_options)?;
            let workspace_parent = workspace_root.parent().unwrap_or(&workspace_root);
            for parent in path.ancestors().skip(1) {
                // Allow looking outside to the parent directory of Cargo workspace root
                if !dunce::simplified(parent).starts_with(workspace_parent) {
                    break;
                }
                let pyproject_file = parent.join(PYPROJECT_TOML);
                if pyproject_file.is_file() {
                    debug!("Found pyproject.toml at {:?}", pyproject_file);
                    return Ok((path, pyproject_file, None));
                }
            }
            let pyproject_file = path.parent().unwrap().join(PYPROJECT_TOML);
            debug!("Trying pyproject.toml at {:?}", pyproject_file);
            return Ok((path, pyproject_file, None));
        }
        // check `manifest-path` option in pyproject.toml
        let pyproject_file = current_dir.join(PYPROJECT_TOML);
        if pyproject_file.is_file() {
            debug!(
                "Found pyproject.toml in working directory at {:?}",
                pyproject_file
            );
            let pyproject = PyProjectToml::new(&pyproject_file)?;
            if let Some(path) = pyproject.manifest_path() {
                debug!("Using cargo manifest path from pyproject.toml {:?}", path);
                let normalized = path
                    .normalize()
                    .with_context(|| {
                        format!(
                            "manifest path `{}` does not exist or is invalid",
                            path.display()
                        )
                    })?
                    .into_path_buf();
                return Ok((normalized, pyproject_file, Some(pyproject)));
            } else {
                // Detect src layout:
                //
                // my-project
                // ├── README.md
                // ├── pyproject.toml
                // ├── src
                // │   └── my_project
                // │       ├── __init__.py
                // │       └── bar.py
                // └── rust
                //     ├── Cargo.toml
                //     └── src
                //         └── lib.rs
                let path = current_dir.join("rust").join("Cargo.toml");
                if path.is_file() {
                    debug!("Python first src-layout detected");
                    if pyproject.python_source().is_some() {
                        // python source directory is specified in pyproject.toml
                        return Ok((path, pyproject_file, Some(pyproject)));
                    } else if let Some(project_name) = pyproject.project_name() {
                        let python_packages = pyproject.python_packages().unwrap_or_default();
                        if has_python_src_layout(current_dir, project_name, python_packages) {
                            return Ok((path, pyproject_file, Some(pyproject)));
                        }
                    }
                }
            }
            let cargo_path = current_dir.join("Cargo.toml");
            if cargo_path.exists() {
                debug!(
                    "Using cargo manifest path from working directory: {:?}",
                    cargo_path
                );
                return Ok((cargo_path, pyproject_file, Some(pyproject)));
            }
            return Err(format_err!(
                "Can't find {} (in {})",
                cargo_path.display(),
                current_dir.display()
            ));
        }
        // check Cargo.toml in current directory
        let path = current_dir.join("Cargo.toml");
        if path.exists() {
            debug!(
                "Using cargo manifest path from working directory: {:?}",
                path
            );
            Ok((path, current_dir.join(PYPROJECT_TOML), None))
        } else {
            Err(format_err!(
                "Can't find {} (in {})",
                path.display(),
                current_dir.display()
            ))
        }
    }

    fn no_deps_extra_args(cargo_options: &CargoOptions) -> Vec<String> {
        let mut args = Vec::new();
        if cargo_options.frozen {
            args.push("--frozen".to_string());
        }
        if cargo_options.locked {
            args.push("--locked".to_string());
        }
        if cargo_options.offline {
            args.push("--offline".to_string());
        }
        for flag in &cargo_options.unstable_flags {
            args.push("-Z".to_string());
            args.push(flag.clone());
        }
        args.extend(cargo_options.cargo_config_args().map(str::to_string));
        args
    }

    fn resolve_workspace_root(
        manifest_path: &Path,
        cargo_options: &CargoOptions,
    ) -> Result<cargo_metadata::camino::Utf8PathBuf> {
        let extra_args = Self::no_deps_extra_args(cargo_options);
        let result = MetadataCommand::new()
            .cargo_path("cargo")
            .manifest_path(manifest_path)
            .no_deps()
            .other_options(extra_args)
            .verbose(true)
            .exec();
        match result {
            Ok(metadata) => Ok(metadata.workspace_root),
            Err(cargo_metadata::Error::Io(inner)) if inner.kind() == io::ErrorKind::NotFound => {
                Err(inner).context("Cargo metadata failed. Do you have cargo in your PATH?")
            }
            Err(err) => Err(err)
                .context("Cargo metadata failed. Does your crate compile with `cargo build`?"),
        }
    }

    fn has_path_dependencies(manifest_path: &Path, cargo_options: &CargoOptions) -> bool {
        let extra_args = Self::no_deps_extra_args(cargo_options);
        let Ok(metadata) = MetadataCommand::new()
            // Match `resolve_cargo_metadata`: always use `cargo` rather than `$CARGO`.
            .cargo_path("cargo")
            .manifest_path(manifest_path)
            .no_deps()
            .other_options(extra_args)
            .verbose(true)
            .exec()
        else {
            return false;
        };
        let Ok(canonical_manifest) = dunce::canonicalize(manifest_path) else {
            return false;
        };
        metadata
            .workspace_packages()
            .into_iter()
            .find(|package| {
                dunce::canonicalize(&package.manifest_path).ok().as_ref()
                    == Some(&canonical_manifest)
            })
            .is_some_and(|root| root.dependencies.iter().any(|dep| dep.path.is_some()))
    }

    #[instrument(skip_all)]
    fn resolve_cargo_metadata(
        manifest_path: &Path,
        cargo_options: &CargoOptions,
    ) -> Result<Metadata> {
        debug!("Resolving cargo metadata from {:?}", manifest_path);
        let cargo_metadata_extra_args = cargo_options.cargo_metadata_args()?;
        let result = MetadataCommand::new()
            // Force resolving metadata using cargo instead of instead of $CARGO env var
            // to avoid getting wrong file path like target directory, for example `cross` would
            // output paths in docker while we want paths on host.
            .cargo_path("cargo")
            .manifest_path(manifest_path)
            .verbose(true)
            .other_options(cargo_metadata_extra_args)
            .exec();

        let cargo_metadata = match result {
            Ok(cargo_metadata) => cargo_metadata,
            Err(cargo_metadata::Error::Io(inner)) if inner.kind() == io::ErrorKind::NotFound => {
                // NotFound is the specific error when cargo is not in PATH
                return Err(inner)
                    .context("Cargo metadata failed. Do you have cargo in your PATH?");
            }
            Err(err) => {
                return Err(err)
                    .context("Cargo metadata failed. Does your crate compile with `cargo build`?");
            }
        };
        Ok(cargo_metadata)
    }
}

impl ProjectLayout {
    /// Returns `true` if this is a mixed Python/Rust project with Python source
    /// packages on disk.
    pub fn is_mixed(&self) -> bool {
        self.python.is_some()
    }

    /// Root directory for Python sources (`python-source`, auto-detected `src/`,
    /// or `project_root` for flat / pure-Rust projects).
    pub fn python_dir(&self) -> &Path {
        self.python
            .as_ref()
            .map_or(&self.project_root, |py| &py.python_dir)
    }

    /// Canonical list of Python package/module paths on disk to copy into
    /// wheels and sdists (empty for pure Rust projects).
    ///
    /// Nested entries (e.g. `["pkg", "pkg/sub"]`) are deduplicated so files in
    /// subdirectories are never visited twice.
    pub fn python_package_dirs(&self) -> Vec<PathBuf> {
        let Some(py) = &self.python else {
            return Vec::new();
        };
        let mut dirs: Vec<PathBuf> = Vec::with_capacity(py.packages.len());
        for package in &py.packages {
            let path = py.python_dir.join(package);
            if !dirs.contains(&path) {
                dirs.push(path);
            }
        }
        let all = dirs.clone();
        dirs.retain(|pkg| {
            !all.iter()
                .any(|other| other != pkg && pkg.starts_with(other))
        });
        dirs
    }

    /// Top-level stub paths (`<extension_name>.pyi` file and/or a stub-only
    /// `<extension_name>/` directory) sitting alongside a top-level extension
    /// module in a mixed project, excluding any already covered by
    /// `python-packages`.
    pub fn top_level_stub_paths(&self) -> Vec<PathBuf> {
        let Some(py) = self.python.as_ref() else {
            return Vec::new();
        };
        if !py.extension_dir.as_os_str().is_empty() {
            return Vec::new();
        }
        let pkg_dirs = self.python_package_dirs();
        let mut stubs = Vec::new();

        let stub_file = py.python_dir.join(format!("{}.pyi", self.extension_name));
        if stub_file.is_file() && !pkg_dirs.iter().any(|p| p == &stub_file) {
            stubs.push(stub_file);
        }

        let stub_dir = py.python_dir.join(&self.extension_name);
        if stub_dir.is_dir()
            && is_stub_only_dir(&stub_dir)
            && !pkg_dirs.iter().any(|p| p == &stub_dir)
        {
            stubs.push(stub_dir);
        }

        stubs
    }

    /// Directory the wheel's contents are resolved against, for a mixed python/rust project.
    ///
    /// `None` for a pure Rust project, where there is no python source tree to be relative to.
    pub fn base_path(&self) -> Option<&Path> {
        self.python.as_ref().map(|py| py.python_dir.as_path())
    }

    /// Directory where compiled extension artifacts and generated binding files
    /// are written during editable installs.
    ///
    /// Returns `Some(python_dir)` when the extension lives inside a Python
    /// package (so Python imports it from the editable package directory), and
    /// `None` for pure Rust projects or top-level extensions (`extension_dir == ""`).
    /// Installing top-level extensions (and their generated stubs / CFFI / UniFFI
    /// wrapper packages) into the editable wheel archive avoids polluting
    /// `python_dir` with generated files that would alter subsequent builds.
    pub fn editable_extension_base_path(&self) -> Option<&Path> {
        self.python
            .as_ref()
            .filter(|py| !py.extension_dir.as_os_str().is_empty())
            .map(|py| py.python_dir.as_path())
    }

    /// Directory holding the extension module, relative to the root of the wheel.
    ///
    /// - For `module-name = "a.b.c"` in a mixed project, this is `a/b`.
    /// - For a top-level extension next to `python-packages` (`module-name = "_native"`
    ///   without a `_native/` directory), this is `""` (the wheel root).
    /// - For a pure Rust project, this is `extension_name`, which is the wrapper
    ///   package maturin generates around it.
    pub fn module_dir(&self) -> PathBuf {
        match &self.python {
            Some(py) => py.extension_dir.clone(),
            None => PathBuf::from(&self.extension_name),
        }
    }

    /// Directory holding the compiled extension artifact, relative to the wheel root.
    ///
    /// CFFI and UniFFI mixed projects nest their generated package (and `.so`/`.dll`)
    /// in `<module_dir>/<extension_name>/`; pure Rust projects and PyO3 extensions
    /// place the artifact directly in `module_dir()`.
    pub fn artifact_dir(&self, nest_in_mixed: bool) -> PathBuf {
        match &self.python {
            Some(py) if nest_in_mixed => py.extension_dir.join(&self.extension_name),
            Some(py) => py.extension_dir.clone(),
            None => PathBuf::from(&self.extension_name),
        }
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
        Self::determine(
            project_root,
            module_name,
            py_root,
            python_packages,
            data,
            custom_python_source,
        )
    }

    /// Resolve whether the project is pure Rust or mixed Python/Rust, which
    /// Python packages live under `python_root`, and where the compiled
    /// extension lands in the wheel.
    fn determine(
        project_root: &Path,
        module_name: &str,
        python_root: PathBuf,
        configured_packages: Vec<String>,
        data: Option<PathBuf>,
        custom_python_source: bool,
    ) -> Result<ProjectLayout> {
        let parts: Vec<&str> = module_name.split('.').collect();
        let module_root = parts[0];
        let extension_name = parts[parts.len() - 1].to_string();

        // Check whether `<python_root>/<module_root>` is a Python package
        // directory. Skip Rust crate directories that happen to share the name
        // (contain `Cargo.toml` and no `__init__.py`), and for top-level module
        // names skip stub-only directories (e.g. multi-file `.pyi` stubs written
        // by `maturin generate-stubs`).
        let module_pkg_path = python_root.join(module_root);
        let has_module_pkg = if !module_pkg_path.is_dir() {
            false
        } else if !module_pkg_path.join("__init__.py").is_file()
            && module_pkg_path.join("Cargo.toml").is_file()
        {
            debug!("No __init__.py file found in {}", module_pkg_path.display());
            false
        } else if parts.len() == 1 && is_stub_only_dir(&module_pkg_path) {
            debug!(
                "Ignoring stub-only directory {} as Python package",
                module_pkg_path.display()
            );
            false
        } else {
            true
        };

        // Build the unified list of Python packages under `python_root`.
        let mut packages = Vec::new();
        if has_module_pkg {
            packages.push(module_root.to_string());
        }
        for package in configured_packages {
            let package_path = python_root.join(&package);
            if !package_path.exists() {
                bail!(
                    "python-packages entry `{package}` does not exist at `{}`",
                    package_path.display()
                );
            }
            if !packages.contains(&package) {
                packages.push(package);
            }
        }

        let data = if let Some(data) = data {
            if !data.is_dir() {
                bail!("No such data directory {}", data.display());
            }
            Some(data)
        } else if project_root.join(format!("{module_name}.data")).is_dir() {
            Some(project_root.join(format!("{module_name}.data")))
        } else {
            None
        };

        let python = if !packages.is_empty() {
            let extension_dir = if parts.len() > 1 {
                if !has_module_pkg {
                    bail!(
                        "module-name `{module_name}` refers to package `{module_root}`, \
                        which does not exist at `{}`.",
                        module_pkg_path.display()
                    );
                }
                parts[..parts.len() - 1].iter().collect()
            } else if has_module_pkg {
                PathBuf::from(module_name)
            } else {
                // Top-level extension module sitting at the wheel root next to
                // `python-packages`. Reject clashes with a top-level `.py` file
                // of the same name (nested paths like `my_pkg/_native.py` have a
                // distinct import path and are allowed; joining onto
                // `python_root` normalizes leading `./` segments).
                let top_level_py = python_root.join(format!("{extension_name}.py"));
                for package in &packages {
                    let pkg_path = python_root.join(package);
                    if pkg_path == top_level_py && pkg_path.is_file() {
                        bail!(
                            "module-name `{extension_name}` conflicts with Python module `{package}` in `python-packages`"
                        );
                    }
                }
                PathBuf::new()
            };

            crate::ui::status!("🍹 Building a mixed python/rust project");
            Some(PythonLayout {
                python_dir: python_root,
                packages,
                extension_dir,
            })
        } else {
            if custom_python_source {
                bail!(
                    "python-source is set to `{}`, but the python module at `{}` \
                    does not exist. Either create the Python module, specify \
                    `python-packages`, or remove the `python-source` setting \
                    from pyproject.toml.",
                    python_root.display(),
                    module_pkg_path.display()
                );
            }
            None
        };

        debug!(
            project_root = %project_root.display(),
            extension_name = %extension_name,
            module_name = %module_name,
            python = ?python,
            "Project layout resolved"
        );

        Ok(ProjectLayout {
            project_root: project_root.to_path_buf(),
            extension_name,
            python,
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs_err as fs;

    #[test]
    fn test_no_deps_extra_args_forwards_lock_and_offline_flags() {
        let cargo_options = CargoOptions {
            frozen: true,
            locked: true,
            offline: true,
            unstable_flags: vec!["bindeps".to_string()],
            config: vec!["net.offline=true".to_string()],
            ..Default::default()
        };
        let args = ProjectResolver::no_deps_extra_args(&cargo_options);
        assert_eq!(
            args,
            vec![
                "--frozen",
                "--locked",
                "--offline",
                "-Z",
                "bindeps",
                "--config",
                "net.offline=true",
            ]
        );
    }

    #[test]
    fn test_has_path_dependencies_scopes_to_root_workspace_member() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crate_no_path\", \"crate_with_path\", \"helper\"]\nresolver = \"2\"\n",
        )
        .unwrap();

        for name in ["crate_no_path", "crate_with_path", "helper"] {
            fs::create_dir_all(root.join(name).join("src")).unwrap();
            fs::write(root.join(name).join("src/lib.rs"), "").unwrap();
        }
        fs::write(
            root.join("helper/Cargo.toml"),
            "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            root.join("crate_no_path/Cargo.toml"),
            "[package]\nname = \"crate_no_path\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            root.join("crate_with_path/Cargo.toml"),
            "[package]\nname = \"crate_with_path\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\nhelper = { path = \"../helper\", optional = true }\n",
        )
        .unwrap();

        let cargo_options = CargoOptions::default();
        assert!(
            !ProjectResolver::has_path_dependencies(
                &root.join("crate_no_path/Cargo.toml"),
                &cargo_options
            ),
            "unrelated workspace member's optional path dependency must not trigger --all-features"
        );
        assert!(ProjectResolver::has_path_dependencies(
            &root.join("crate_with_path/Cargo.toml"),
            &cargo_options
        ));

        // When `all-features = false` in pyproject.toml is overridden to `true`
        // for standalone sdist path-dep resolution, don't log `all-features` as
        // having been applied from pyproject.toml.
        fs::write(
            root.join("crate_with_path/pyproject.toml"),
            "[build-system]\nrequires = [\"maturin>=1.0,<2.0\"]\nbuild-backend = \"maturin\"\n\
             [project]\nname = \"crate_with_path\"\nversion = \"0.1.0\"\n\
             [tool.maturin]\nall-features = false\n",
        )
        .unwrap();
        let resolved = ProjectResolver::resolve(
            Some(root.join("crate_with_path/Cargo.toml")),
            CargoOptions::default(),
            false,
            None,
            true,
        )
        .unwrap();
        assert!(resolved.cargo_options.all_features);
        assert!(
            !resolved
                .merged_pyproject_options
                .applied
                .contains(&"all-features"),
            "overridden all-features=false must not be reported as applied from pyproject.toml: {:?}",
            resolved.merged_pyproject_options.applied
        );
    }

    #[test]
    fn custom_python_source_errors_when_directory_or_module_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pyproject: PyProjectToml = toml::from_str(
            "[build-system]\nrequires = [\"maturin\"]\nbuild-backend = \"maturin\"\n[tool.maturin]\npython-source = \"python\"\n",
        )
        .unwrap();

        let missing_dir_err =
            ProjectLayout::resolve_from_pyproject(root, "my_module", Some(&pyproject)).unwrap_err();
        assert!(
            missing_dir_err
                .to_string()
                .contains("python-source is set to `python` but the directory does not exist"),
            "unexpected error: {missing_dir_err}"
        );

        let py_root = root.join("python");
        fs::create_dir_all(&py_root).unwrap();
        let missing_mod_err =
            ProjectLayout::resolve_from_pyproject(root, "my_module", Some(&pyproject)).unwrap_err();
        assert!(
            missing_mod_err
                .to_string()
                .contains("python-source is set to"),
            "unexpected error: {missing_mod_err}"
        );
        assert!(
            missing_mod_err
                .to_string()
                .contains("but the python module at"),
            "unexpected error: {missing_mod_err}"
        );

        let without_custom =
            ProjectLayout::resolve_from_pyproject(root, "my_module", None).unwrap();
        assert!(!without_custom.is_mixed());
    }

    #[test]
    fn has_python_src_layout_rejects_false_positives_and_accepts_valid_layouts() {
        // 1. src/my_pkg/mod.rs only (no rust/Cargo.toml, no __init__.py) -> false (#1282)
        let d1 = tempfile::tempdir().unwrap();
        fs::create_dir_all(d1.path().join("src/my_pkg")).unwrap();
        fs::write(d1.path().join("src/my_pkg/mod.rs"), "").unwrap();
        assert!(!has_python_src_layout(d1.path(), "my-pkg", &[]));
        let l1 = ProjectLayout::resolve_from_pyproject(d1.path(), "my_pkg", None).unwrap();
        assert_eq!(l1.python_dir(), d1.path());
        assert!(!l1.is_mixed());

        // 2. rust/Cargo.toml + src/my_pkg/mod.rs (no __init__.py) -> false
        fs::create_dir_all(d1.path().join("rust")).unwrap();
        fs::write(d1.path().join("rust/Cargo.toml"), "").unwrap();
        assert!(!has_python_src_layout(d1.path(), "my-pkg", &[]));

        // 3. src/my_pkg/__init__.py without rust/Cargo.toml -> false
        let d3 = tempfile::tempdir().unwrap();
        fs::create_dir_all(d3.path().join("src/my_pkg")).unwrap();
        fs::write(d3.path().join("src/my_pkg/__init__.py"), "").unwrap();
        assert!(!has_python_src_layout(d3.path(), "my-pkg", &[]));

        // 4. rust/Cargo.toml + src/my_pkg/__init__.py -> true
        fs::create_dir_all(d3.path().join("rust")).unwrap();
        fs::write(d3.path().join("rust/Cargo.toml"), "").unwrap();
        assert!(has_python_src_layout(d3.path(), "my-pkg", &[]));

        // 5. Extra python_packages under src/ -> true
        let d5 = tempfile::tempdir().unwrap();
        fs::create_dir_all(d5.path().join("rust")).unwrap();
        fs::write(d5.path().join("rust/Cargo.toml"), "").unwrap();
        fs::create_dir_all(d5.path().join("src/extra_pkg")).unwrap();
        fs::write(d5.path().join("src/extra_pkg/__init__.py"), "").unwrap();
        assert!(has_python_src_layout(
            d5.path(),
            "unrelated",
            &["extra_pkg".to_string()]
        ));
    }

    #[test]
    fn artifact_dir_and_extension_name_for_namespace_cffi_and_pure_layouts() {
        // 1. Mixed PyO3 namespace package (#2513, eb34e3834f)
        let ns = tempfile::tempdir().unwrap();
        fs::create_dir_all(ns.path().join("my/example/namespace")).unwrap();
        fs::write(ns.path().join("my/example/namespace/__init__.py"), "").unwrap();
        let ns_layout =
            ProjectLayout::resolve_from_pyproject(ns.path(), "my.example.namespace._native", None)
                .unwrap();
        assert_eq!(ns_layout.extension_name, "_native");
        assert_eq!(ns_layout.module_dir(), Path::new("my/example/namespace"));
        assert_eq!(
            ns_layout.artifact_dir(false),
            Path::new("my/example/namespace")
        );

        // 2. Mixed CFFI dotted vs simple (#2219, #2233)
        let cffi_dotted = tempfile::tempdir().unwrap();
        fs::create_dir_all(cffi_dotted.path().join("foo/bar")).unwrap();
        fs::write(cffi_dotted.path().join("foo/bar/__init__.py"), "").unwrap();
        let cd_layout =
            ProjectLayout::resolve_from_pyproject(cffi_dotted.path(), "foo.bar._ext", None)
                .unwrap();
        assert_eq!(cd_layout.artifact_dir(true), Path::new("foo/bar/_ext"));
        assert_eq!(cd_layout.artifact_dir(false), Path::new("foo/bar"));

        let cffi_simple = tempfile::tempdir().unwrap();
        fs::create_dir_all(cffi_simple.path().join("foo")).unwrap();
        fs::write(cffi_simple.path().join("foo/__init__.py"), "").unwrap();
        let cs_layout =
            ProjectLayout::resolve_from_pyproject(cffi_simple.path(), "foo", None).unwrap();
        assert_eq!(cs_layout.artifact_dir(true), Path::new("foo/foo"));
        assert_eq!(cs_layout.artifact_dir(false), Path::new("foo"));

        // 3. Pure Rust layout
        let pure = tempfile::tempdir().unwrap();
        let pure_layout =
            ProjectLayout::resolve_from_pyproject(pure.path(), "my_mod", None).unwrap();
        assert_eq!(pure_layout.artifact_dir(false), Path::new("my_mod"));
        assert_eq!(pure_layout.artifact_dir(true), Path::new("my_mod"));
    }

    #[test]
    fn resolve_manifest_paths_without_pyproject_ancestor_walk_and_pyproject_features() {
        // 1. Omitting --manifest-path works when pyproject.toml does not exist (#806)
        let no_py = tempfile::tempdir().unwrap();
        fs::write(
            no_py.path().join("Cargo.toml"),
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let (cargo, pyproject, parsed) = ProjectResolver::resolve_manifest_paths_in(
            no_py.path(),
            None,
            &CargoOptions::default(),
        )
        .unwrap();
        assert_eq!(cargo, no_py.path().join("Cargo.toml"));
        assert_eq!(pyproject, no_py.path().join("pyproject.toml"));
        assert!(parsed.is_none());

        // 2. Ancestor walk finds workspace-root pyproject.toml and stops at workspace parent (#1053)
        let outer = tempfile::tempdir().unwrap();
        // Distractor pyproject.toml two levels above workspace root (must NOT be picked)
        fs::write(
            outer.path().join("pyproject.toml"),
            "[build-system]\nrequires = []\nbuild-backend = \"maturin\"\n",
        )
        .unwrap();
        let sub = outer.path().join("group");
        let ws = sub.join("ws");
        let member = ws.join("crates/member");
        fs::create_dir_all(member.join("src")).unwrap();
        fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/member\"]\n",
        )
        .unwrap();
        fs::write(
            ws.join("pyproject.toml"),
            "[build-system]\nrequires = [\"maturin>=1,<2\"]\nbuild-backend = \"maturin\"\n[project]\nname = \"member\"\nversion = \"0.1.0\"\n[tool.maturin]\nbindings = \"bin\"\nfeatures = [\"extra\"]\n",
        )
        .unwrap();
        let opt_dep = ws.join("crates/opt_dep");
        fs::create_dir_all(opt_dep.join("src")).unwrap();
        fs::write(
            opt_dep.join("Cargo.toml"),
            "[package]\nname = \"opt_dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(opt_dep.join("src/lib.rs"), "").unwrap();
        fs::write(
            member.join("Cargo.toml"),
            "[package]\nname = \"member\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[features]\nextra = [\"dep:opt_dep\"]\n[dependencies]\nopt_dep = { path = \"../opt_dep\", optional = true }\n",
        )
        .unwrap();
        fs::write(member.join("src/main.rs"), "fn main() {}\n").unwrap();

        let (resolved_cargo, resolved_pyproject, _) = ProjectResolver::resolve_manifest_paths_in(
            outer.path(),
            Some(member.join("Cargo.toml")),
            &CargoOptions::default(),
        )
        .unwrap();
        assert_eq!(
            resolved_cargo,
            member
                .join("Cargo.toml")
                .normalize()
                .unwrap()
                .into_path_buf()
        );
        assert_eq!(
            resolved_pyproject,
            ws.join("pyproject.toml")
                .normalize()
                .unwrap()
                .into_path_buf()
        );

        // 3. [tool.maturin] features are forwarded into cargo metadata (#1029)
        let resolved = ProjectResolver::resolve(
            Some(member.join("Cargo.toml")),
            CargoOptions::default(),
            false,
            None,
            false,
        )
        .unwrap();
        let root_id = resolved.cargo_metadata.root_package().unwrap().id.clone();
        let root_node = resolved
            .cargo_metadata
            .resolve
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find(|n| n.id == root_id)
            .unwrap();
        assert!(
            root_node.features.iter().any(|f| f.as_str() == "extra"),
            "expected [tool.maturin] features = [\"extra\"] in cargo metadata resolve: {:?}",
            root_node.features
        );
    }

    #[test]
    fn top_level_extension_next_to_python_packages() {
        // 1. Custom python-source + python-packages + top-level extension + hand-written .pyi stub
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src/my_pkg")).unwrap();
        fs::write(root.join("src/my_pkg/__init__.py"), "").unwrap();
        fs::write(root.join("src/_native.pyi"), "def get_21() -> int: ...\n").unwrap();

        let pyproject: PyProjectToml = toml::from_str(
            r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[tool.maturin]
python-source = "src"
python-packages = ["my_pkg"]
module-name = "_native"
"#,
        )
        .unwrap();
        let layout =
            ProjectLayout::resolve_from_pyproject(root, "_native", Some(&pyproject)).unwrap();
        assert!(layout.is_mixed());
        assert_eq!(layout.extension_name, "_native");
        assert_eq!(layout.module_dir(), Path::new(""));
        assert_eq!(layout.artifact_dir(false), Path::new(""));
        assert_eq!(layout.artifact_dir(true), Path::new("_native"));
        assert_eq!(
            layout.python_package_dirs(),
            vec![
                root.join("src")
                    .normalize()
                    .unwrap()
                    .into_path_buf()
                    .join("my_pkg")
            ]
        );
        assert_eq!(
            layout.top_level_stub_paths(),
            vec![
                root.join("src")
                    .normalize()
                    .unwrap()
                    .into_path_buf()
                    .join("_native.pyi")
            ]
        );

        // 2. Flat layout (no python-source) + python-packages + top-level extension
        let flat = tempfile::tempdir().unwrap();
        fs::create_dir_all(flat.path().join("pkg_a")).unwrap();
        fs::write(flat.path().join("pkg_a/__init__.py"), "").unwrap();
        fs::write(flat.path().join("helper.py"), "X = 1\n").unwrap();
        let flat_pyproject: PyProjectToml = toml::from_str(
            r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[tool.maturin]
python-packages = ["pkg_a", "helper.py"]
module-name = "_ext"
"#,
        )
        .unwrap();
        let flat_layout =
            ProjectLayout::resolve_from_pyproject(flat.path(), "_ext", Some(&flat_pyproject))
                .unwrap();
        assert!(flat_layout.is_mixed());
        assert_eq!(flat_layout.module_dir(), Path::new(""));
        assert_eq!(
            flat_layout.python_package_dirs(),
            vec![flat.path().join("pkg_a"), flat.path().join("helper.py")]
        );
        assert!(flat_layout.top_level_stub_paths().is_empty());

        // 3. Single-file .py clash with top-level module-name is rejected
        //    (including with a leading `./`), while nested `<pkg>/_ext.py` is
        //    a distinct import path and allowed.
        let clash_err =
            ProjectLayout::resolve_from_pyproject(flat.path(), "helper", Some(&flat_pyproject))
                .unwrap_err();
        assert!(
            clash_err
                .to_string()
                .contains("conflicts with Python module"),
            "unexpected error: {clash_err}"
        );

        let curdir_clash_pyproject: PyProjectToml = toml::from_str(
            r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[tool.maturin]
python-packages = ["pkg_a", "./helper.py"]
module-name = "helper"
"#,
        )
        .unwrap();
        let curdir_clash_err = ProjectLayout::resolve_from_pyproject(
            flat.path(),
            "helper",
            Some(&curdir_clash_pyproject),
        )
        .unwrap_err();
        assert!(
            curdir_clash_err
                .to_string()
                .contains("conflicts with Python module"),
            "unexpected error: {curdir_clash_err}"
        );

        fs::write(flat.path().join("pkg_a/_ext.py"), "Y = 2\n").unwrap();
        let nested_py_pyproject: PyProjectToml = toml::from_str(
            r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[tool.maturin]
python-packages = ["pkg_a", "pkg_a/_ext.py"]
module-name = "_ext"
"#,
        )
        .unwrap();
        let nested_py_layout =
            ProjectLayout::resolve_from_pyproject(flat.path(), "_ext", Some(&nested_py_pyproject))
                .unwrap();
        assert!(nested_py_layout.is_mixed());
        assert_eq!(nested_py_layout.module_dir(), Path::new(""));
        assert_eq!(nested_py_layout.editable_extension_base_path(), None);

        // 4. Layout stays stable after multi-file stubs are generated in `python_dir`,
        //    and the stub-only directory is still surfaced for packaging.
        let before_stubs =
            ProjectLayout::resolve_from_pyproject(root, "_native", Some(&pyproject)).unwrap();
        assert_eq!(before_stubs.editable_extension_base_path(), None);
        fs::create_dir_all(root.join("src/_native")).unwrap();
        fs::write(
            root.join("src/_native/__init__.pyi"),
            "def f() -> int: ...\n",
        )
        .unwrap();
        fs::write(root.join("src/_native/sub.pyi"), "def g() -> int: ...\n").unwrap();
        let after_stubs =
            ProjectLayout::resolve_from_pyproject(root, "_native", Some(&pyproject)).unwrap();
        assert_eq!(after_stubs, before_stubs);
        let norm_src = root.join("src").normalize().unwrap().into_path_buf();
        assert_eq!(
            after_stubs.top_level_stub_paths(),
            vec![norm_src.join("_native.pyi"), norm_src.join("_native")]
        );

        // 5. Typo in python-packages is rejected
        let typo_pkg: PyProjectToml = toml::from_str(
            r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[tool.maturin]
python-source = "src"
python-packages = ["does_not_exist"]
module-name = "_native"
"#,
        )
        .unwrap();
        let typo_err =
            ProjectLayout::resolve_from_pyproject(root, "_native", Some(&typo_pkg)).unwrap_err();
        assert!(
            typo_err
                .to_string()
                .contains("python-packages entry `does_not_exist` does not exist"),
            "unexpected error: {typo_err}"
        );

        // 5. Dotted module-name referring to a missing package is rejected
        let dotted_err =
            ProjectLayout::resolve_from_pyproject(root, "missing_pkg._native", Some(&pyproject))
                .unwrap_err();
        assert!(
            dotted_err
                .to_string()
                .contains("refers to package `missing_pkg`, which does not exist"),
            "unexpected error: {dotted_err}"
        );
    }
}
