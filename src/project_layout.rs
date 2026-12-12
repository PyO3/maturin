use crate::cargo_options::CargoOptions;
use crate::pyproject_toml::ExtensionLayout;
use crate::util::normalize_lexical;
use crate::{CargoToml, Metadata24, PyProjectToml};
use anyhow::{Context, Result, bail, format_err};
use cargo_metadata::{Metadata, MetadataCommand};
use normpath::PathExt as _;
use std::collections::{HashMap, HashSet};
use std::env;
use std::io;
use std::path::{Path, PathBuf};
use tracing::{debug, instrument, warn};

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

    /// Directory holding the compiled artifact, relative to the wheel root.
    ///
    /// CFFI and UniFFI nest their generated package inside `<wheel_dir>/<ext>/`
    /// when not wrapped; PyO3 and wrapped projects place it directly in `wheel_dir`.
    pub fn artifact_dir(&self, extension_name: &str, nest_in_mixed: bool) -> PathBuf {
        match self {
            Self::Wrapped => PathBuf::from(extension_name),
            Self::InPackage(dir) if nest_in_mixed => dir.join(extension_name),
            Self::InPackage(dir) => dir.clone(),
            Self::TopLevel if nest_in_mixed => PathBuf::from(extension_name),
            Self::TopLevel => PathBuf::new(),
        }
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

    /// Discover pre-existing top-level stub files (`<ext>.pyi` and `.pyi` /
    /// `py.typed` files under a non-package `<ext>/` directory) not already
    /// covered by `package_dirs`.
    pub(crate) fn discover_top_level_stubs(
        &self,
        python_root: &Path,
        package_dirs: &[PathBuf],
    ) -> Vec<PathBuf> {
        let Self::Extension {
            module_file,
            package_dir,
        } = self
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
}

/// Validated Python source tree configuration for a project with Python packages.
///
/// Fields are private so the invariants established during resolution
/// (normalized, deduplicated existing package paths and pre-discovered
/// top-level stub files) cannot be broken after construction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PythonLayout {
    python_dir: PathBuf,
    package_dirs: Vec<PathBuf>,
    top_level_stubs: Vec<PathBuf>,
}

impl PythonLayout {
    /// Create a `PythonLayout` from already-validated paths (for unit tests).
    #[cfg(test)]
    pub(crate) fn for_test(python_dir: PathBuf, package_dirs: Vec<PathBuf>) -> Self {
        Self {
            python_dir,
            package_dirs: deduplicate_package_dirs(package_dirs),
            top_level_stubs: Vec::new(),
        }
    }

    /// Root directory containing the Python source packages (`python-source`,
    /// auto-detected `src/`, or `project_root`).
    pub fn python_dir(&self) -> &Path {
        &self.python_dir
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
    /// Returns `true` if the project has Python packages to copy into wheels
    /// (or expose via `.pth` in editable installs).
    pub fn has_python_packages(&self) -> bool {
        !self.python_package_dirs().is_empty()
    }

    // Path accessors — which one to use:
    // - `python_dir()`: root of the Python source tree (for `.pth`, copying
    //   `python_package_dirs()`, and sdist path computation).
    // - `editable_extension_dir()`: on-disk target for compiled extensions and
    //   generated bindings during editable installs (`InPackage` only; `None`
    //   for `Wrapped` and `TopLevel` so they install into the editable wheel).
    // - `editable_include_dir(target)`: on-disk target for an editable `OUT_DIR`
    //   include (routes into `python_dir` for `InPackage`, and for `TopLevel`
    //   only when `target` lands inside a listed `python-packages` directory;
    //   everything else installs into the editable wheel).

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

    /// On-disk base directory for an editable `OUT_DIR` include whose wheel
    /// destination is `target`.
    ///
    /// - [`ExtensionPlacement::InPackage`]: returns `Some(python_dir)`.
    /// - [`ExtensionPlacement::TopLevel`]: returns `Some(python_dir)` only when
    ///   `target` falls inside one of `python_package_dirs()` (which Python
    ///   imports from disk via `.pth`); targets outside listed packages
    ///   (including `<extension_name>/...`) return `None` so they go into the
    ///   editable wheel archive and cannot create a directory under `python_dir`
    ///   that flips layout on subsequent builds.
    /// - [`ExtensionPlacement::Wrapped`]: returns `None` (install into the
    ///   editable wheel archive).
    pub fn editable_include_dir(&self, target: &Path) -> Option<&Path> {
        let py = self.python.as_ref()?;
        match &self.placement {
            ExtensionPlacement::Wrapped => None,
            ExtensionPlacement::InPackage(_) => Some(py.python_dir()),
            ExtensionPlacement::TopLevel => {
                let candidate = normalize_lexical(&py.python_dir().join(target));
                let inside_listed_pkg = py
                    .package_dirs()
                    .iter()
                    .any(|pkg| pkg.is_dir() && candidate.starts_with(pkg));
                inside_listed_pkg.then_some(py.python_dir())
            }
        }
    }

    /// Directory where compiled extension artifacts and generated binding files
    /// are written during editable installs.
    ///
    /// Returns `Some(python_dir)` only when the extension lives inside a Python
    /// package ([`ExtensionPlacement::InPackage`]), so Python imports it from
    /// the editable package directory. For [`ExtensionPlacement::Wrapped`] and
    /// [`ExtensionPlacement::TopLevel`], returns `None` so the extension (and
    /// any generated stubs / CFFI / UniFFI wrapper package) is installed into
    /// the editable wheel archive without polluting `python_dir`.
    pub fn editable_extension_dir(&self) -> Option<&Path> {
        match (&self.placement, &self.python) {
            (ExtensionPlacement::InPackage(_), Some(py)) => Some(py.python_dir()),
            _ => None,
        }
    }

    /// Directory holding the extension module, relative to the root of the wheel.
    pub fn module_dir(&self) -> PathBuf {
        self.placement.wheel_dir(&self.extension_name)
    }

    /// Directory holding the compiled extension artifact, relative to the wheel root.
    pub fn artifact_dir(&self, nest_in_mixed: bool) -> PathBuf {
        self.placement
            .artifact_dir(&self.extension_name, nest_in_mixed)
    }

    /// Layout and precedence rules for this extension's type stub files.
    pub fn stub_layout(&self) -> StubLayout {
        StubLayout::from_placement(&self.placement, &self.extension_name)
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
}

/// Parsed representation of `[tool.maturin] module-name`.
struct ModuleName<'a> {
    /// Full module name as configured (e.g. `"my_pkg._native"` or `"_native"`).
    full: &'a str,
    /// Top-level segment (e.g. `"my_pkg"` for `"my_pkg._native"`, or `"_native"`).
    root: &'a str,
    /// Leaf extension name (e.g. `"_native"`).
    extension: &'a str,
    /// Parent package path for dotted names (e.g. `my/example` for
    /// `"my.example._native"`), or `None` for single-segment names.
    package_dir: Option<PathBuf>,
}

impl<'a> ModuleName<'a> {
    fn parse(module_name: &'a str) -> Self {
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

    fn is_dotted(&self) -> bool {
        self.package_dir.is_some()
    }

    fn in_package_dir(&self) -> PathBuf {
        self.package_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from(self.full))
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
fn resolve_extension_placement(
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

/// Build the validated [`PythonLayout`] (package directories and pre-existing
/// top-level stubs) once extension placement has been decided.
fn resolve_python_layout(
    python_root: PathBuf,
    mut raw_package_dirs: Vec<PathBuf>,
    module: &ModuleName<'_>,
    placement: &ExtensionPlacement,
    custom_python_source: bool,
) -> Result<Option<PythonLayout>> {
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
        StubLayout::from_placement(placement, module.extension)
            .discover_top_level_stubs(&python_root, &package_dirs)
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
            package_dirs,
            top_level_stubs,
        }))
    } else {
        Ok(None)
    }
}

impl ProjectLayout {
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
        assert!(without_custom.placement.is_wrapped());
        assert!(!without_custom.has_python_packages());
    }

    #[test]
    fn has_python_src_layout_rejects_false_positives_and_accepts_valid_layouts() {
        // 1. src/my_pkg/mod.rs only (no rust/Cargo.toml, no __init__.py) -> false (#1282)
        let d1 = tempfile::tempdir().unwrap();
        fs::create_dir_all(d1.path().join("src/my_pkg")).unwrap();
        fs::write(d1.path().join("src/my_pkg/mod.rs"), "").unwrap();
        assert!(!has_python_src_layout(d1.path(), "my-pkg", &[]));
        let l1 = ProjectLayout::resolve_from_pyproject(d1.path(), "my_pkg", None).unwrap();
        assert_eq!(l1.python_dir(), None);
        assert!(l1.placement.is_wrapped());
        assert!(!l1.has_python_packages());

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
        assert!(layout.has_python_packages());
        assert_eq!(layout.placement, ExtensionPlacement::TopLevel);
        assert_eq!(layout.extension_name, "_native");
        assert_eq!(layout.module_dir(), Path::new(""));
        assert_eq!(layout.artifact_dir(false), Path::new(""));
        assert_eq!(layout.artifact_dir(true), Path::new("_native"));
        let norm_src = root.join("src").normalize().unwrap().into_path_buf();
        assert_eq!(layout.python_dir(), Some(norm_src.as_path()));
        assert_eq!(layout.editable_extension_dir(), None);
        // Editable OUT_DIR includes: targets inside a listed package write to
        // `python_dir`, while targets under `<ext>/` or root go into the wheel.
        assert_eq!(
            layout.editable_include_dir(Path::new("my_pkg/gen.py")),
            Some(norm_src.as_path())
        );
        assert_eq!(
            layout.editable_include_dir(Path::new("_native/gen.py")),
            None
        );
        assert_eq!(layout.editable_include_dir(Path::new("notice.txt")), None);
        assert_eq!(layout.python_package_dirs(), &[norm_src.join("my_pkg")]);
        assert_eq!(layout.top_level_stubs(), &[norm_src.join("_native.pyi")]);

        // 2a. Backward compatibility: flat layout WITHOUT `python-source` +
        //     `python-packages` keeps `ExtensionPlacement::Wrapped` while still
        //     packaging the extra Python packages.
        let flat = tempfile::tempdir().unwrap();
        let norm_flat = flat.path().normalize().unwrap().into_path_buf();
        fs::create_dir_all(flat.path().join("pkg_a")).unwrap();
        fs::write(flat.path().join("pkg_a/__init__.py"), "").unwrap();
        fs::write(flat.path().join("helper.py"), "X = 1\n").unwrap();
        let compat_flat_pyproject: PyProjectToml = toml::from_str(
            r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[tool.maturin]
python-packages = ["pkg_a"]
module-name = "foo"
"#,
        )
        .unwrap();
        let compat_layout =
            ProjectLayout::resolve_from_pyproject(flat.path(), "foo", Some(&compat_flat_pyproject))
                .unwrap();
        assert_eq!(compat_layout.placement, ExtensionPlacement::Wrapped);
        assert!(compat_layout.has_python_packages());
        assert_eq!(
            compat_layout.editable_include_dir(Path::new("foo/gen.py")),
            None
        );
        assert_eq!(
            compat_layout.editable_include_dir(Path::new("pkg_a/gen.py")),
            None
        );
        assert_eq!(compat_layout.editable_extension_dir(), None);
        assert_eq!(compat_layout.module_dir(), Path::new("foo"));
        assert_eq!(
            compat_layout.python_package_dirs(),
            &[flat.path().join("pkg_a")]
        );

        // 2b. Flat layout WITH `python-source = "."` + `python-packages` opts
        //     into `ExtensionPlacement::TopLevel`.
        let flat_pyproject: PyProjectToml = toml::from_str(
            r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[tool.maturin]
python-source = "."
python-packages = ["pkg_a", "helper.py"]
module-name = "_ext"
"#,
        )
        .unwrap();
        let flat_layout =
            ProjectLayout::resolve_from_pyproject(flat.path(), "_ext", Some(&flat_pyproject))
                .unwrap();
        assert!(flat_layout.has_python_packages());
        assert_eq!(flat_layout.placement, ExtensionPlacement::TopLevel);
        assert_eq!(flat_layout.module_dir(), Path::new(""));
        assert_eq!(
            flat_layout.python_package_dirs(),
            &[norm_flat.join("pkg_a"), norm_flat.join("helper.py")]
        );
        assert!(flat_layout.top_level_stubs().is_empty());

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
python-source = "."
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
python-source = "."
python-packages = ["pkg_a", "pkg_a/_ext.py"]
module-name = "_ext"
"#,
        )
        .unwrap();
        let nested_py_layout =
            ProjectLayout::resolve_from_pyproject(flat.path(), "_ext", Some(&nested_py_pyproject))
                .unwrap();
        assert!(nested_py_layout.has_python_packages());
        assert_eq!(nested_py_layout.placement, ExtensionPlacement::TopLevel);
        assert_eq!(nested_py_layout.module_dir(), Path::new(""));
        assert_eq!(nested_py_layout.editable_extension_dir(), None);

        // 4. Layout stays stable after multi-file stubs (even alongside `.DS_Store`
        //    or editor swap files) exist in `python_dir`; only the stub files are
        //    surfaced for packaging.
        let before_stubs =
            ProjectLayout::resolve_from_pyproject(root, "_native", Some(&pyproject)).unwrap();
        assert_eq!(before_stubs.editable_extension_dir(), None);
        fs::create_dir_all(root.join("src/_native")).unwrap();
        fs::write(
            root.join("src/_native/__init__.pyi"),
            "def f() -> int: ...\n",
        )
        .unwrap();
        fs::write(root.join("src/_native/sub.pyi"), "def g() -> int: ...\n").unwrap();
        fs::write(root.join("src/_native/.DS_Store"), b"finder junk").unwrap();
        fs::write(root.join("src/_native/.sub.pyi.swp"), b"vim swap").unwrap();
        let after_stubs =
            ProjectLayout::resolve_from_pyproject(root, "_native", Some(&pyproject)).unwrap();
        assert_eq!(after_stubs.placement, ExtensionPlacement::TopLevel);
        assert_eq!(
            after_stubs.python_package_dirs(),
            before_stubs.python_package_dirs()
        );
        assert_eq!(
            after_stubs.top_level_stubs(),
            &[
                norm_src.join("_native.pyi"),
                norm_src.join("_native/__init__.pyi"),
                norm_src.join("_native/sub.pyi"),
            ]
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

        // 6. Same-named Rust crate directory containing a Python utility script
        //    (Cargo.toml without __init__.py) is not mistaken for a Python package.
        let crate_with_script = tempfile::tempdir().unwrap();
        fs::create_dir_all(crate_with_script.path().join("my_crate/scripts")).unwrap();
        fs::write(
            crate_with_script.path().join("my_crate/Cargo.toml"),
            "[package]\nname = \"my-crate\"\n",
        )
        .unwrap();
        fs::write(
            crate_with_script.path().join("my_crate/scripts/check.py"),
            "print('ok')\n",
        )
        .unwrap();
        let crate_layout =
            ProjectLayout::resolve_from_pyproject(crate_with_script.path(), "my_crate", None)
                .unwrap();
        assert_eq!(crate_layout.placement, ExtensionPlacement::Wrapped);
        assert!(crate_layout.python.is_none());

        // 7. Dotted module-name referring to a missing package is rejected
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

    #[test]
    fn explicit_extension_layout_values_validation_and_stray_file_immunity() {
        let pyproject = |extra: &str| -> PyProjectToml {
            toml::from_str(&format!(
                "[build-system]\nrequires = [\"maturin\"]\nbuild-backend = \"maturin\"\n[tool.maturin]\n{extra}\n"
            ))
            .unwrap()
        };

        // --- 1. `top-level` ---
        // 1a. Pure Rust bare `<ext>.so` (#3204): no `python-source`, no `python-packages`.
        let pure_top = tempfile::tempdir().unwrap();
        let pp = pyproject("module-name = \"_native\"\nextension-layout = \"top-level\"");
        let layout =
            ProjectLayout::resolve_from_pyproject(pure_top.path(), "_native", Some(&pp)).unwrap();
        assert_eq!(layout.placement, ExtensionPlacement::TopLevel);
        assert_eq!(layout.module_dir(), Path::new(""));
        assert_eq!(layout.artifact_dir(false), Path::new(""));
        // CFFI/UniFFI place their generated `<ext>/` package at wheel root for `top-level`.
        assert_eq!(layout.artifact_dir(true), Path::new("_native"));
        assert!(layout.python_package_dirs().is_empty());
        assert!(layout.python.is_none());

        // Pre-existing stub `_native.pyi` is surfaced for pure-Rust `top-level` without adding packages.
        fs::write(pure_top.path().join("_native.pyi"), "def f() -> int: ...\n").unwrap();
        let layout_with_stub =
            ProjectLayout::resolve_from_pyproject(pure_top.path(), "_native", Some(&pp)).unwrap();
        assert_eq!(layout_with_stub.placement, ExtensionPlacement::TopLevel);
        assert!(layout_with_stub.python_package_dirs().is_empty());
        assert_eq!(
            layout_with_stub.top_level_stubs(),
            &[normalize_lexical(&pure_top.path().join("_native.pyi"))]
        );

        // Stray `<ext>/` directory without `__init__.py` (containing `.py` and `.DS_Store`)
        // cannot flip `top-level` into `in-package` and is not added to `python_package_dirs`.
        fs::create_dir_all(pure_top.path().join("_native")).unwrap();
        fs::write(pure_top.path().join("_native/helper.py"), "X = 2\n").unwrap();
        fs::write(pure_top.path().join("_native/.DS_Store"), b"junk").unwrap();
        let layout_with_stray =
            ProjectLayout::resolve_from_pyproject(pure_top.path(), "_native", Some(&pp)).unwrap();
        assert_eq!(layout_with_stray.placement, ExtensionPlacement::TopLevel);
        assert!(layout_with_stray.python_package_dirs().is_empty());

        // Listing a stub-only `<ext>/` directory (no `__init__.py`) in `python-packages`
        // does not shadow the extension and succeeds under both `auto` and explicit `top-level`,
        // without duplicating its stubs into `top_level_stubs()`.
        let listed_stub_dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(listed_stub_dir.path().join("src/my_pkg")).unwrap();
        fs::write(listed_stub_dir.path().join("src/my_pkg/__init__.py"), "").unwrap();
        fs::create_dir_all(listed_stub_dir.path().join("src/_native")).unwrap();
        fs::write(
            listed_stub_dir.path().join("src/_native/__init__.pyi"),
            "def f() -> int: ...\n",
        )
        .unwrap();
        let norm_stub_src = listed_stub_dir
            .path()
            .join("src")
            .normalize()
            .unwrap()
            .into_path_buf();
        for extra_layout in ["", "\nextension-layout = \"top-level\""] {
            let pp_listed_stubs = pyproject(&format!(
                "python-source = \"src\"\npython-packages = [\"my_pkg\", \"_native\"]\nmodule-name = \"_native\"{extra_layout}"
            ));
            let resolved = ProjectLayout::resolve_from_pyproject(
                listed_stub_dir.path(),
                "_native",
                Some(&pp_listed_stubs),
            )
            .unwrap();
            assert_eq!(resolved.placement, ExtensionPlacement::TopLevel);
            assert_eq!(
                resolved.python_package_dirs(),
                &[norm_stub_src.join("my_pkg"), norm_stub_src.join("_native")]
            );
            assert!(resolved.top_level_stubs().is_empty());
        }

        // An existing `<ext>/__init__.py` package shadows a top-level extension and is rejected.
        fs::write(pure_top.path().join("_native/__init__.py"), "SHADOW = 1\n").unwrap();
        let err = ProjectLayout::resolve_from_pyproject(pure_top.path(), "_native", Some(&pp))
            .unwrap_err();
        assert!(
            err.to_string().contains(
                "extension-layout = \"top-level\" conflicts with existing Python package"
            ),
            "unexpected error: {err}"
        );
        // Same when also listed in `python-packages` under `python-source`.
        let pkg_clash = tempfile::tempdir().unwrap();
        fs::create_dir_all(pkg_clash.path().join("src/_native")).unwrap();
        fs::write(pkg_clash.path().join("src/_native/__init__.py"), "").unwrap();
        let pp_pkg_clash = pyproject(
            "python-source = \"src\"\npython-packages = [\"_native\"]\nmodule-name = \"_native\"\nextension-layout = \"top-level\"",
        );
        let err =
            ProjectLayout::resolve_from_pyproject(pkg_clash.path(), "_native", Some(&pp_pkg_clash))
                .unwrap_err();
        assert!(
            err.to_string().contains(
                "extension-layout = \"top-level\" conflicts with existing Python package"
            ),
            "unexpected error: {err}"
        );

        // 1b. Flat layout with `python-packages` (no `python-source` required when explicit).
        let flat_top = tempfile::tempdir().unwrap();
        fs::create_dir_all(flat_top.path().join("helpers")).unwrap();
        fs::write(flat_top.path().join("helpers/__init__.py"), "").unwrap();
        fs::write(flat_top.path().join("_native.py"), "").unwrap();
        let pp_flat = pyproject(
            "python-packages = [\"helpers\"]\nmodule-name = \"_native\"\nextension-layout = \"top-level\"",
        );
        let flat_layout =
            ProjectLayout::resolve_from_pyproject(flat_top.path(), "_native", Some(&pp_flat))
                .unwrap();
        assert_eq!(flat_layout.placement, ExtensionPlacement::TopLevel);
        assert_eq!(
            flat_layout.python_package_dirs(),
            &[normalize_lexical(&flat_top.path().join("helpers"))]
        );

        // 1c. `python-source` set with no `python-packages` works under explicit `top-level`
        //     and preserves `python_dir()` so `[tool.maturin] include` patterns still resolve
        //     relative to `python-source`.
        let src_only_top = tempfile::tempdir().unwrap();
        fs::create_dir_all(src_only_top.path().join("src")).unwrap();
        let norm_src_only = src_only_top
            .path()
            .join("src")
            .normalize()
            .unwrap()
            .into_path_buf();
        let pp_src_only = pyproject(
            "python-source = \"src\"\nmodule-name = \"_native\"\nextension-layout = \"top-level\"",
        );
        let src_only_layout = ProjectLayout::resolve_from_pyproject(
            src_only_top.path(),
            "_native",
            Some(&pp_src_only),
        )
        .unwrap();
        assert_eq!(src_only_layout.placement, ExtensionPlacement::TopLevel);
        assert!(src_only_layout.python_package_dirs().is_empty());
        assert_eq!(src_only_layout.python_dir(), Some(norm_src_only.as_path()));

        // 1d. `top-level` errors: dotted `module-name` and `<ext>.py` clash (including `./<ext>.py`).
        let err =
            ProjectLayout::resolve_from_pyproject(pure_top.path(), "my_pkg._native", Some(&pp))
                .unwrap_err();
        assert!(
            err.to_string()
                .contains("extension-layout = \"top-level\" requires a single-segment"),
            "unexpected error: {err}"
        );
        for clash_entry in ["_native.py", "./_native.py"] {
            let pp_clash = pyproject(&format!(
                "python-packages = [\"helpers\", \"{clash_entry}\"]\nmodule-name = \"_native\"\nextension-layout = \"top-level\""
            ));
            let err =
                ProjectLayout::resolve_from_pyproject(flat_top.path(), "_native", Some(&pp_clash))
                    .unwrap_err();
            assert!(
                err.to_string().contains("conflicts with Python module"),
                "unexpected error for {clash_entry}: {err}"
            );
        }

        // --- 2. `wrapped` ---
        let wrapped_dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(wrapped_dir.path().join("helpers")).unwrap();
        fs::write(wrapped_dir.path().join("helpers/__init__.py"), "").unwrap();
        // Stray `<ext>/` dir with `.py` (no `__init__.py`) and `.DS_Store` cannot flip `wrapped`
        // and is not included as a package.
        fs::create_dir_all(wrapped_dir.path().join("_native/scripts")).unwrap();
        fs::write(
            wrapped_dir.path().join("_native/scripts/check.py"),
            "x = 1\n",
        )
        .unwrap();
        fs::write(wrapped_dir.path().join("_native/.DS_Store"), b"junk").unwrap();
        let pp_wrapped = pyproject(
            "python-packages = [\"helpers\"]\nmodule-name = \"_native\"\nextension-layout = \"wrapped\"",
        );
        let wrapped_layout =
            ProjectLayout::resolve_from_pyproject(wrapped_dir.path(), "_native", Some(&pp_wrapped))
                .unwrap();
        assert_eq!(wrapped_layout.placement, ExtensionPlacement::Wrapped);
        assert_eq!(wrapped_layout.module_dir(), Path::new("_native"));
        // CFFI/UniFFI also place their generated `<ext>/` package at wheel root for `wrapped`.
        assert_eq!(wrapped_layout.artifact_dir(true), Path::new("_native"));
        assert_eq!(
            wrapped_layout.python_package_dirs(),
            &[normalize_lexical(&wrapped_dir.path().join("helpers"))]
        );

        // `wrapped` errors: dotted `module-name` and colliding `<module_root>/__init__.py`.
        let err = ProjectLayout::resolve_from_pyproject(
            wrapped_dir.path(),
            "helpers._native",
            Some(&pp_wrapped),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("extension-layout = \"wrapped\" requires a single-segment"),
            "unexpected error: {err}"
        );
        fs::write(wrapped_dir.path().join("_native/__init__.py"), "").unwrap();
        let err =
            ProjectLayout::resolve_from_pyproject(wrapped_dir.path(), "_native", Some(&pp_wrapped))
                .unwrap_err();
        assert!(
            err.to_string()
                .contains("extension-layout = \"wrapped\" conflicts with existing Python package"),
            "unexpected error: {err}"
        );

        // --- 3. `in-package` ---
        let in_pkg_dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(in_pkg_dir.path().join("src/my_pkg")).unwrap();
        fs::write(in_pkg_dir.path().join("src/my_pkg/__init__.py"), "").unwrap();
        fs::create_dir_all(in_pkg_dir.path().join("src/helpers")).unwrap();
        fs::write(in_pkg_dir.path().join("src/helpers/__init__.py"), "").unwrap();
        // Implicit `<module_root>` discovery stays the same as `auto`: `my_pkg` need not be in `python-packages`.
        let pp_in_pkg = pyproject(
            "python-source = \"src\"\npython-packages = [\"helpers\"]\nextension-layout = \"in-package\"",
        );
        let single_in_pkg =
            ProjectLayout::resolve_from_pyproject(in_pkg_dir.path(), "my_pkg", Some(&pp_in_pkg))
                .unwrap();
        assert_eq!(
            single_in_pkg.placement,
            ExtensionPlacement::InPackage(PathBuf::from("my_pkg"))
        );
        // CFFI/UniFFI nest `<dir>/<ext>/` for `in-package`.
        assert_eq!(single_in_pkg.artifact_dir(true), Path::new("my_pkg/my_pkg"));
        let norm_src = in_pkg_dir
            .path()
            .join("src")
            .normalize()
            .unwrap()
            .into_path_buf();
        assert_eq!(
            single_in_pkg.python_package_dirs(),
            &[norm_src.join("my_pkg"), norm_src.join("helpers")]
        );

        // Dotted `module-name` with `in-package` (including PEP 420 empty namespace dir).
        fs::create_dir_all(in_pkg_dir.path().join("src/ns_pkg")).unwrap();
        let dotted_in_pkg = ProjectLayout::resolve_from_pyproject(
            in_pkg_dir.path(),
            "ns_pkg.sub._native",
            Some(&pp_in_pkg),
        )
        .unwrap();
        assert_eq!(
            dotted_in_pkg.placement,
            ExtensionPlacement::InPackage(PathBuf::from("ns_pkg/sub"))
        );
        assert_eq!(
            dotted_in_pkg.artifact_dir(true),
            Path::new("ns_pkg/sub/_native")
        );

        // `in-package` errors:
        // - single-segment when `<module_root>/` is missing
        let err = ProjectLayout::resolve_from_pyproject(
            in_pkg_dir.path(),
            "missing_pkg",
            Some(&pp_in_pkg),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("extension-layout = \"in-package\" requires"),
            "unexpected error: {err}"
        );
        // - single-segment when `<module_root>/` has only stubs / `.DS_Store` (not a Python package)
        fs::create_dir_all(in_pkg_dir.path().join("src/stub_only")).unwrap();
        fs::write(
            in_pkg_dir.path().join("src/stub_only/__init__.pyi"),
            "def f() -> int: ...\n",
        )
        .unwrap();
        fs::write(in_pkg_dir.path().join("src/stub_only/.DS_Store"), b"junk").unwrap();
        let err =
            ProjectLayout::resolve_from_pyproject(in_pkg_dir.path(), "stub_only", Some(&pp_in_pkg))
                .unwrap_err();
        assert!(
            err.to_string()
                .contains("extension-layout = \"in-package\" requires"),
            "unexpected error: {err}"
        );
        // - dotted when `<module_root>/` is missing
        let err = ProjectLayout::resolve_from_pyproject(
            in_pkg_dir.path(),
            "missing_pkg._native",
            Some(&pp_in_pkg),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("extension-layout = \"in-package\" requires package `missing_pkg`"),
            "unexpected error: {err}"
        );

        // --- 4. `auto` matches default ---
        let pp_auto = pyproject("extension-layout = \"auto\"");
        assert_eq!(
            ProjectLayout::resolve_from_pyproject(
                wrapped_dir.path(),
                "nonexistent",
                Some(&pp_auto)
            )
            .unwrap()
            .placement,
            ExtensionPlacement::Wrapped
        );
    }

    #[test]
    fn stub_layout_maps_filters_and_finds_stale_dirs_across_placements() {
        let single = || HashMap::from([(PathBuf::from("__init__.pyi"), "a: int\n".to_string())]);
        let multi = || {
            HashMap::from([
                (PathBuf::from("__init__.pyi"), "a: int\n".to_string()),
                (PathBuf::from("sub.pyi"), "b: int\n".to_string()),
            ])
        };

        // 1. Wrapped
        let wrapped = StubLayout::from_placement(&ExtensionPlacement::Wrapped, "_native");
        assert!(wrapped.contains_stub(Path::new("_native/__init__.pyi")));
        assert!(wrapped.contains_stub(Path::new("_native/sub.pyi")));
        assert!(wrapped.contains_stub(Path::new("_native/py.typed")));
        assert!(!wrapped.contains_stub(Path::new("_native/sub/py.typed")));
        assert!(!wrapped.contains_stub(Path::new("_native/__init__.py")));
        assert!(!wrapped.contains_stub(Path::new("other/__init__.pyi")));

        let wrapped_single = wrapped.layout_generated_files(single());
        assert!(wrapped_single.contains_key(Path::new("_native/__init__.pyi")));
        assert_eq!(
            wrapped.stale_directory(&wrapped_single),
            Some(Path::new("_native"))
        );

        // 2. InPackage
        let in_pkg = StubLayout::from_placement(
            &ExtensionPlacement::InPackage(PathBuf::from("my_pkg")),
            "_native",
        );
        assert!(in_pkg.contains_stub(Path::new("my_pkg/_native.pyi")));
        assert!(in_pkg.contains_stub(Path::new("my_pkg/_native/__init__.pyi")));
        assert!(in_pkg.contains_stub(Path::new("my_pkg/_native/sub.pyi")));
        assert!(!in_pkg.contains_stub(Path::new("my_pkg/_native/py.typed")));
        assert!(!in_pkg.contains_stub(Path::new("my_pkg/__init__.pyi")));

        let in_pkg_single = in_pkg.layout_generated_files(single());
        assert!(in_pkg_single.contains_key(Path::new("my_pkg/_native.pyi")));
        assert_eq!(in_pkg.stale_directory(&in_pkg_single), None);

        let in_pkg_multi = in_pkg.layout_generated_files(multi());
        assert!(in_pkg_multi.contains_key(Path::new("my_pkg/_native/__init__.pyi")));
        assert!(in_pkg_multi.contains_key(Path::new("my_pkg/_native/sub.pyi")));
        assert_eq!(
            in_pkg.stale_directory(&in_pkg_multi),
            Some(Path::new("my_pkg/_native"))
        );

        // 3. TopLevel
        let top_level = StubLayout::from_placement(&ExtensionPlacement::TopLevel, "_native");
        assert!(top_level.contains_stub(Path::new("_native.pyi")));
        assert!(top_level.contains_stub(Path::new("_native/__init__.pyi")));
        assert!(top_level.contains_stub(Path::new("_native/sub.pyi")));
        assert!(!top_level.contains_stub(Path::new("_native/py.typed")));
        assert!(!top_level.contains_stub(Path::new("my_pkg/__init__.pyi")));

        let top_single = top_level.layout_generated_files(single());
        assert!(top_single.contains_key(Path::new("_native.pyi")));
        assert_eq!(top_level.stale_directory(&top_single), None);

        let top_multi = top_level.layout_generated_files(multi());
        assert!(top_multi.contains_key(Path::new("_native/__init__.pyi")));
        assert!(top_multi.contains_key(Path::new("_native/sub.pyi")));
        assert_eq!(
            top_level.stale_directory(&top_multi),
            Some(Path::new("_native"))
        );
    }
}
