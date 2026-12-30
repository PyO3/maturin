mod merge;
mod serialize;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, bail, format_err};
use fs_err as fs;
use indexmap::IndexMap;
use merge::{normalize_license_file_path, path_to_content_type};
use normpath::PathExt;
use pep440_rs::{Version, VersionSpecifiers};
use pep508_rs::Requirement;
use serde::{Deserialize, Serialize};
use serialize::single_line_summary;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// Python Package Metadata 2.4 as specified in
/// https://packaging.python.org/specifications/core-metadata/
/// Maturin writes static metadata and does not support dynamic fields atm.
#[derive(Serialize, Deserialize, Debug, Clone, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
#[allow(missing_docs)]
pub struct Metadata24 {
    // Mandatory fields
    pub metadata_version: String,
    pub name: String,
    pub version: Version,
    // Optional fields
    pub platform: Vec<String>,
    pub supported_platform: Vec<String>,
    pub summary: Option<String>,
    pub description: Option<String>,
    pub description_content_type: Option<String>,
    pub keywords: Option<String>,
    pub home_page: Option<String>,
    pub download_url: Option<String>,
    pub author: Option<String>,
    pub author_email: Option<String>,
    pub maintainer: Option<String>,
    pub maintainer_email: Option<String>,
    pub license: Option<String>,
    pub license_expression: Option<String>,
    pub license_files: Vec<PathBuf>,
    /// Mapping from relative license path to absolute source path on disk.
    /// Used for license files that live outside the pyproject directory (e.g. workspace-level).
    #[serde(skip)]
    pub license_file_sources: HashMap<PathBuf, PathBuf>,
    pub classifiers: Vec<String>,
    pub requires_dist: Vec<Requirement>,
    pub provides_dist: Vec<String>,
    pub obsoletes_dist: Vec<String>,
    pub requires_python: Option<VersionSpecifiers>,
    pub requires_external: Vec<String>,
    pub project_url: IndexMap<String, String>,
    pub provides_extra: Vec<String>,
    pub import_names: Option<Vec<String>>,
    pub import_namespaces: Vec<String>,
    pub scripts: IndexMap<String, String>,
    pub gui_scripts: IndexMap<String, String>,
    pub entry_points: IndexMap<String, IndexMap<String, String>>,
}

impl Metadata24 {
    /// Initializes with name, version and otherwise the defaults
    pub fn new(name: String, version: Version) -> Self {
        Self {
            metadata_version: "2.4".to_string(),
            name,
            version,
            platform: Vec::new(),
            supported_platform: Vec::new(),
            summary: None,
            description: None,
            description_content_type: None,
            keywords: None,
            home_page: None,
            download_url: None,
            author: None,
            author_email: None,
            maintainer: None,
            maintainer_email: None,
            license: None,
            license_expression: None,
            license_files: Vec::new(),
            license_file_sources: HashMap::new(),
            classifiers: Vec::new(),
            requires_dist: Vec::new(),
            provides_dist: Vec::new(),
            obsoletes_dist: Vec::new(),
            requires_python: None,
            requires_external: Vec::new(),
            project_url: IndexMap::new(),
            provides_extra: Vec::new(),
            import_names: None,
            import_namespaces: Vec::new(),
            scripts: IndexMap::new(),
            gui_scripts: IndexMap::new(),
            entry_points: IndexMap::new(),
        }
    }
}

pub(super) const PLAINTEXT_CONTENT_TYPE: &str = "text/plain; charset=UTF-8";
pub(super) const GFM_CONTENT_TYPE: &str = "text/markdown; charset=UTF-8; variant=GFM";

fn is_python_license_expression(value: &str) -> bool {
    spdx::Expression::parse(value).is_ok_and(|expression| {
        // Python metadata supports local LicenseRef identifiers and listed exceptions.
        expression.requirements().all(|requirement| {
            !matches!(&requirement.req.license, spdx::LicenseItem::Other(reference) if reference.doc_ref.is_some())
                && !matches!(requirement.req.addition, Some(spdx::AdditionItem::Other(_)))
        })
    })
}

impl Metadata24 {
    /// Uses a Cargo.toml to create the metadata for python packages
    ///
    /// manifest_path must be the directory, not the file
    pub fn from_cargo_toml(
        manifest_path: impl AsRef<Path>,
        cargo_metadata: &cargo_metadata::Metadata,
    ) -> Result<Metadata24> {
        let package = cargo_metadata
            .root_package()
            .context("Expected cargo to return metadata with root_package")?;
        let authors = package.authors.join(", ");
        let author_email = if authors.contains('@') {
            Some(authors.clone())
        } else {
            None
        };

        let mut description: Option<String> = None;
        let mut description_content_type: Option<String> = None;
        // See https://packaging.python.org/specifications/core-metadata/#description
        // and https://doc.rust-lang.org/cargo/reference/manifest.html#the-readme-field
        if package.readme == Some("false".into()) {
            // > You can suppress this behavior by setting this field to false
        } else if let Some(ref readme) = package.readme {
            let readme_path = manifest_path.as_ref().join(readme);
            description = Some(fs::read_to_string(&readme_path).context(format!(
                "Failed to read Readme specified in Cargo.toml, which should be at {}",
                readme_path.display()
            ))?);

            description_content_type = Some(path_to_content_type(&readme_path));
        } else {
            // > If no value is specified for this field, and a file named
            // > README.md, README.txt or README exists in the package root
            // Even though it's not what cargo does, we also search for README.rst
            // since it's still popular in the python world
            for readme_guess in ["README.md", "README.txt", "README.rst", "README"] {
                let guessed_readme = manifest_path.as_ref().join(readme_guess);
                if guessed_readme.exists() {
                    let context = format!(
                        "Readme at {} exists, but can't be read",
                        guessed_readme.display()
                    );
                    description = Some(fs::read_to_string(&guessed_readme).context(context)?);
                    description_content_type = Some(path_to_content_type(&guessed_readme));
                    break;
                }
            }
        };
        let name = package.name.clone();
        let mut project_url = IndexMap::new();
        if let Some(homepage) = package.homepage.as_ref() {
            project_url.insert("Homepage".to_string(), homepage.clone());
        }
        if let Some(documentation) = package.documentation.as_ref() {
            project_url.insert("Documentation".to_string(), documentation.clone());
        }
        if let Some(repository) = package.repository.as_ref() {
            project_url.insert("Source Code".to_string(), repository.clone());
        }
        let mut license_file_sources = HashMap::new();
        let license_files = if let Some(license_file) = package.license_file.as_ref() {
            let absolute_license_path = manifest_path
                .as_ref()
                .join(license_file)
                .normalize()?
                .into_path_buf();
            let workspace_root = cargo_metadata
                .workspace_root
                .as_std_path()
                .normalize()?
                .into_path_buf();
            if !absolute_license_path.starts_with(&workspace_root) {
                bail!(
                    "license file `{license_file}` specified in `{}` resolves outside Cargo workspace root `{}`",
                    manifest_path.as_ref().display(),
                    workspace_root.display()
                );
            }
            if !absolute_license_path.is_file() {
                bail!(
                    "license file `{license_file}` specified in `{}` is not a file",
                    manifest_path.as_ref().display()
                );
            }
            let manifest_dir = manifest_path.as_ref().normalize()?.into_path_buf();
            let wheel_path = normalize_license_file_path(&manifest_dir, &absolute_license_path)?;
            // Always keep the absolute source path so write_dist_info can copy
            // correctly even when pyproject.toml lives above Cargo.toml.
            license_file_sources.insert(wheel_path.clone(), absolute_license_path);
            vec![wheel_path]
        } else {
            Vec::new()
        };

        let version = Version::from_str(&package.version.to_string()).map_err(|err| {
            format_err!(
                "Rust version used in Cargo.toml is not a valid python version: {}. \
                    Note that rust uses [SemVer](https://semver.org/) while python uses \
                    [PEP 440](https://peps.python.org/pep-0440/), which have e.g. some differences \
                    when declaring prereleases.",
                err
            )
        })?;
        let (license_expression, license) = match &package.license {
            Some(value) if is_python_license_expression(value) => (Some(value.clone()), None),
            license => (None, license.clone()),
        };
        let metadata = Metadata24 {
            // name, version and metadata_version are added through metadata24::new()
            // Mapped from cargo metadata
            summary: package.description.as_deref().map(single_line_summary),
            description,
            description_content_type,
            keywords: if package.keywords.is_empty() {
                None
            } else {
                Some(package.keywords.join(","))
            },
            home_page: package.homepage.clone(),
            download_url: None,
            // Cargo.toml has no distinction between author and author email
            author: if package.authors.is_empty() {
                None
            } else {
                Some(authors)
            },
            author_email,
            license,
            license_expression,
            license_files,
            license_file_sources,
            project_url,
            ..Metadata24::new(name.to_string(), version)
        };
        Ok(metadata)
    }

    /// Returns the distribution name normalized according to the PyPA Binary
    /// Distribution Format specification.
    ///
    /// This is the name that will be used in the wheel filename and for the
    /// `.dist-info` directory name. It is also the name that will be used in
    /// the source distribution (sdist) filename.
    ///
    /// See https://packaging.python.org/en/latest/specifications/binary-distribution-format/#escaping-and-unicode
    pub fn get_distribution_escaped(&self) -> String {
        crate::util::normalize_pep503_name(&self.name).replace('-', "_")
    }

    /// Returns the version encoded according to PEP 427, Section "Escaping
    /// and Unicode"
    pub fn get_version_escaped(&self) -> String {
        self.version.to_string().replace('-', "_")
    }

    /// Returns the name of the .dist-info directory as defined in the wheel specification
    pub fn get_dist_info_dir(&self) -> PathBuf {
        PathBuf::from(format!(
            "{}-{}.dist-info",
            self.get_distribution_escaped(),
            self.get_version_escaped()
        ))
    }

    /// Returns the name of the .data directory as defined in the wheel specification
    pub fn get_data_dir(&self) -> PathBuf {
        PathBuf::from(format!(
            "{}-{}.data",
            self.get_distribution_escaped(),
            self.get_version_escaped()
        ))
    }

    /// Returns the platlib directory for relocated scripts.
    ///
    /// When bin bindings have external shared library dependencies, the real
    /// binary is moved from `.data/scripts/` into this directory in platlib
    /// so that it has a predictable relative path to the bundled shared
    /// libraries directory (`.libs/` on Linux/Windows, `.dylibs/` on macOS).
    /// A Python shim replaces the original script entry.
    ///
    /// See <https://github.com/pypa/auditwheel/pull/443>.
    pub fn get_scripts_platlib_dir(&self) -> PathBuf {
        PathBuf::from(format!("{}.scripts", self.get_distribution_escaped()))
    }
}
