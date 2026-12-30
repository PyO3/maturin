use super::{GFM_CONTENT_TYPE, Metadata24, PLAINTEXT_CONTENT_TYPE, single_line_summary};
use crate::PyProjectToml;
use anyhow::{Context, Result, bail};
use fs_err as fs;
use normpath::PathExt;
use pep508_rs::{ExtraName, ExtraOperator, MarkerExpression, MarkerTree, MarkerValueExtra};
use pyproject_toml::{Contact, License, check_pep639_glob};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use tracing::debug;

/// Return the dotted name without its optional PEP 794 privacy marker.
fn import_name(entry: &str) -> Result<&str> {
    static IDENTIFIER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\A[_\p{XID_Start}]\p{XID_Continue}*\z").unwrap()
    });
    let name = match entry.split_once(';') {
        Some((name, marker)) if marker.trim() == "private" => name.trim_end(),
        Some(_) => bail!("invalid privacy marker in import name '{entry}'"),
        None => entry,
    };
    for part in name.split('.') {
        const KEYWORDS: &[&str] = &[
            "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class",
            "continue", "def", "del", "elif", "else", "except", "finally", "for", "from", "global",
            "if", "import", "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise",
            "return", "try", "while", "with", "yield",
        ];
        if !IDENTIFIER.is_match(part) || KEYWORDS.contains(&part) {
            bail!("'{part}' is not a valid Python import name in '{entry}'");
        }
    }
    Ok(name)
}

/// Guess a Description-Content-Type based on the file extension,
/// defaulting to plaintext if extension is unknown or empty.
///
/// See https://packaging.python.org/specifications/core-metadata/#description-content-type
pub(super) fn path_to_content_type(path: &Path) -> String {
    path.extension()
        .map_or(String::from(PLAINTEXT_CONTENT_TYPE), |ext| {
            let ext = ext.to_string_lossy().to_lowercase();
            let type_str = match ext.as_str() {
                "rst" => "text/x-rst; charset=UTF-8",
                "md" => GFM_CONTENT_TYPE,
                "markdown" => GFM_CONTENT_TYPE,
                _ => PLAINTEXT_CONTENT_TYPE,
            };
            String::from(type_str)
        })
}

pub(super) fn normalize_license_file_path(
    base_dir: &Path,
    absolute_license_path: &Path,
) -> Result<PathBuf> {
    let file_name = absolute_license_path
        .file_name()
        .context("license file path has no filename")?;

    let Ok(relative) = absolute_license_path.strip_prefix(base_dir) else {
        return Ok(PathBuf::from(file_name));
    };

    if relative
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Ok(PathBuf::from(file_name));
    }

    Ok(relative.to_path_buf())
}

fn resolve_pyproject_metadata_file(
    pyproject_dir: &Path,
    allowed_metadata_root: &Path,
    field: &str,
    path: &Path,
) -> Result<PathBuf> {
    if path
        .components()
        .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
    {
        bail!(
            "`{field}` path `{}` must be relative to pyproject.toml",
            path.display()
        );
    }
    let source = pyproject_dir.join(path);
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        // Canonicalize both paths when `..` is used so relative/symlink escapes
        // outside `allowed_metadata_root` are rejected while Windows 8.3 short
        // paths match cleanly. In-tree paths without `..` (e.g. `README.md` or
        // `LICENSE` symlinked to a workspace root or Nix store) are allowed.
        let canonical_source = dunce::canonicalize(&source).with_context(|| {
            format!(
                "Failed to resolve `{field}` path `{}` (expected at `{}`)",
                path.display(),
                source.display()
            )
        })?;
        let canonical_allowed_root =
            dunce::canonicalize(allowed_metadata_root).with_context(|| {
                format!(
                    "Failed to resolve allowed metadata root `{}`",
                    allowed_metadata_root.display()
                )
            })?;
        if !canonical_source.starts_with(&canonical_allowed_root) {
            bail!(
                "`{field}` path `{}` resolves outside allowed metadata root `{}`",
                path.display(),
                canonical_allowed_root.display()
            );
        }
        Ok(canonical_source)
    } else {
        Ok(source)
    }
}

impl Metadata24 {
    /// Merge metadata with pyproject.toml, where pyproject.toml takes precedence
    ///
    /// pyproject_dir must be the directory containing pyproject.toml
    pub fn merge_pyproject_toml(
        &mut self,
        pyproject_dir: impl AsRef<Path>,
        pyproject_toml: &PyProjectToml,
    ) -> Result<()> {
        self.merge_pyproject_toml_with_metadata_root(
            pyproject_dir.as_ref(),
            pyproject_dir.as_ref(),
            pyproject_toml,
        )
    }

    /// Merge pyproject metadata while allowing parent-relative metadata files
    /// under `allowed_metadata_root`.
    pub(crate) fn merge_pyproject_toml_with_metadata_root(
        &mut self,
        pyproject_dir: &Path,
        allowed_metadata_root: &Path,
        pyproject_toml: &PyProjectToml,
    ) -> Result<()> {
        if let Some(project) = &pyproject_toml.project {
            let dynamic: HashSet<&str> = project
                .dynamic
                .as_ref()
                .map(|x| x.iter().map(AsRef::as_ref).collect())
                .unwrap_or_default();
            if dynamic.contains("name") {
                bail!("`project.dynamic` must not specify `name` in pyproject.toml");
            }

            self.clear_non_dynamic_fields(&dynamic);
            self.name.clone_from(&project.name);

            self.merge_version(pyproject_toml, project)?;
            self.merge_readme(pyproject_dir, allowed_metadata_root, project)?;
            self.merge_license(pyproject_dir, allowed_metadata_root, project)?;
            self.merge_people(project);
            self.merge_import_names(project, &dynamic)?;

            if let Some(description) = &project.description {
                self.summary = Some(single_line_summary(description));
            }
            if let Some(requires_python) = &project.requires_python {
                self.requires_python = Some(requires_python.clone());
            }
            if let Some(keywords) = &project.keywords {
                self.keywords = Some(keywords.join(","));
            }
            if let Some(classifiers) = &project.classifiers {
                self.classifiers.clone_from(classifiers);
            }
            if let Some(urls) = &project.urls {
                self.project_url.clone_from(urls);
            }
            if let Some(dependencies) = &project.dependencies {
                self.requires_dist.clone_from(dependencies);
            }

            self.merge_optional_dependencies(project)?;
            self.merge_entry_points(project)?;
        }

        self.normalize_license_paths(pyproject_dir)?;
        Ok(())
    }

    fn merge_import_names(
        &mut self,
        project: &pyproject_toml::Project,
        dynamic: &HashSet<&str>,
    ) -> Result<()> {
        if dynamic.contains("import-names") || dynamic.contains("import-namespaces") {
            bail!(
                "maturin does not infer dynamic import names or namespaces; \
                 remove them from `project.dynamic` and list them in \
                 `project.import-names` or `project.import-namespaces` instead"
            );
        }
        let names = project.import_names.as_deref();
        let namespaces = project.import_namespaces.as_deref();
        if namespaces == Some(&[]) {
            bail!("project.import-namespaces must not be empty");
        }
        let mut exclusive = HashSet::new();
        for entry in names.unwrap_or_default() {
            let name = import_name(entry)?;
            if !exclusive.insert(name) {
                bail!("'{name}' occurs more than once in project.import-names");
            }
        }
        let mut shared = HashSet::new();
        for entry in namespaces.unwrap_or_default() {
            let name = import_name(entry)?;
            if !shared.insert(name) {
                bail!("'{name}' occurs more than once in project.import-namespaces");
            }
            if exclusive.contains(name) {
                bail!("'{name}' occurs in both project.import-names and project.import-namespaces");
            }
        }

        self.metadata_version = if names.is_some() || namespaces.is_some() {
            "2.5"
        } else {
            "2.4"
        }
        .into();
        self.import_names.clone_from(&project.import_names);
        self.import_namespaces = namespaces.unwrap_or_default().to_vec();
        Ok(())
    }

    /// Clear metadata fields that are not listed in `[project.dynamic]`.
    fn clear_non_dynamic_fields(&mut self, dynamic: &HashSet<&str>) {
        if !dynamic.contains("description") {
            self.summary = None;
        }
        if !dynamic.contains("authors") {
            self.author = None;
            self.author_email = None;
        }
        if !dynamic.contains("maintainers") {
            self.maintainer = None;
            self.maintainer_email = None;
        }
        if !dynamic.contains("keywords") {
            self.keywords = None;
        }
        if !dynamic.contains("urls") {
            self.project_url.clear();
            self.home_page = None;
        }
        if !dynamic.contains("license") {
            self.license = None;
            self.license_expression = None;
        }
        if !dynamic.contains("classifiers") {
            self.classifiers.clear();
        }
        if !dynamic.contains("readme") {
            self.description = None;
            self.description_content_type = None;
        }
        if !dynamic.contains("requires-python") {
            self.requires_python = None;
        }
    }

    /// Merge version information from pyproject.toml.
    fn merge_version(
        &mut self,
        pyproject_toml: &PyProjectToml,
        project: &pyproject_toml::Project,
    ) -> Result<()> {
        let version_ok = pyproject_toml.warn_invalid_version_info();
        if !version_ok {
            let current_major = env!("CARGO_PKG_VERSION_MAJOR").parse::<usize>().unwrap();
            if current_major > 1 {
                bail!("Invalid version information in pyproject.toml.");
            }
        }
        if let Some(version) = &project.version {
            self.version = version.clone();
        }
        Ok(())
    }

    /// Merge readme from pyproject.toml.
    fn merge_readme(
        &mut self,
        pyproject_dir: &Path,
        allowed_metadata_root: &Path,
        project: &pyproject_toml::Project,
    ) -> Result<()> {
        match &project.readme {
            Some(pyproject_toml::ReadMe::RelativePath(readme_path)) => {
                let readme_path = resolve_pyproject_metadata_file(
                    pyproject_dir,
                    allowed_metadata_root,
                    "project.readme",
                    Path::new(readme_path),
                )?;
                let description = Some(fs::read_to_string(&readme_path).context(format!(
                    "Failed to read readme specified in pyproject.toml, which should be at {}",
                    readme_path.display()
                ))?);
                self.description = description;
                self.description_content_type = Some(path_to_content_type(&readme_path));
            }
            Some(pyproject_toml::ReadMe::Table {
                file,
                text,
                content_type,
            }) => {
                if file.is_some() && text.is_some() {
                    bail!(
                        "file and text fields of 'project.readme' are mutually-exclusive, only one of them should be specified"
                    );
                }
                if let Some(readme_path) = file {
                    let readme_path = resolve_pyproject_metadata_file(
                        pyproject_dir,
                        allowed_metadata_root,
                        "project.readme.file",
                        Path::new(readme_path),
                    )?;
                    let description = Some(fs::read_to_string(&readme_path).context(format!(
                        "Failed to read readme specified in pyproject.toml, which should be at {}",
                        readme_path.display()
                    ))?);
                    self.description = description;
                }
                if let Some(description) = text {
                    self.description = Some(description.clone());
                }
                self.description_content_type.clone_from(content_type);
            }
            None => {}
        }
        Ok(())
    }

    /// Merge license and license-files from pyproject.toml.
    fn merge_license(
        &mut self,
        pyproject_dir: &Path,
        allowed_metadata_root: &Path,
        project: &pyproject_toml::Project,
    ) -> Result<()> {
        if let Some(license) = &project.license {
            match license {
                // PEP 639
                License::Spdx(license_expr) => {
                    self.license = None;
                    self.license_expression = Some(license_expr.clone());
                }
                // Deprecated by PEP 639
                License::File { file } => {
                    let source = resolve_pyproject_metadata_file(
                        pyproject_dir,
                        allowed_metadata_root,
                        "project.license.file",
                        file,
                    )?;
                    let target = if file.components().any(|c| matches!(c, Component::ParentDir)) {
                        let allowed_metadata_root = dunce::canonicalize(allowed_metadata_root)
                            .with_context(|| {
                                format!(
                                    "Failed to resolve allowed metadata root `{}`",
                                    allowed_metadata_root.display()
                                )
                            })?;
                        source
                            .strip_prefix(&allowed_metadata_root)
                            .with_context(|| {
                                format!(
                                    "`project.license.file` path `{}` resolves outside allowed metadata root `{}`",
                                    file.display(),
                                    allowed_metadata_root.display()
                                )
                            })?
                            .to_path_buf()
                    } else {
                        normalize_license_file_path(pyproject_dir, &source)?
                    };
                    self.license_file_sources.remove(&target);
                    if target != *file {
                        self.license_file_sources.insert(target.clone(), source);
                    }
                    if !self.license_files.contains(&target) {
                        self.license_files.push(target);
                    }
                }
                License::Text { text } => {
                    self.license = Some(text.clone());
                    self.license_expression = None;
                }
            }
        }

        let pyproject_dir_str = pyproject_dir.to_str().with_context(|| {
            format!(
                "project path is not valid UTF-8: {}",
                pyproject_dir.display()
            )
        })?;

        let norm_pyproject_dir = pyproject_dir
            .normalize()
            .map(|p| p.into_path_buf())
            .unwrap_or_else(|_| pyproject_dir.to_path_buf());
        let strip_pyproject_prefix = |license_path: &Path| -> Result<PathBuf> {
            if let Ok(rel) = license_path.strip_prefix(pyproject_dir) {
                return Ok(rel.to_path_buf());
            }
            if let Ok(norm) = license_path.normalize()
                && let Ok(rel) = norm.as_path().strip_prefix(&norm_pyproject_dir)
            {
                return Ok(rel.to_path_buf());
            }
            bail!(
                "Matched license file `{}` is not under `{}`",
                license_path.display(),
                pyproject_dir.display()
            );
        };

        if let Some(license_files) = &project.license_files {
            let escaped_pyproject_dir = PathBuf::from(glob::Pattern::escape(pyproject_dir_str));
            for license_glob in license_files {
                check_pep639_glob(license_glob)?;
                for license_path in
                    glob::glob(&escaped_pyproject_dir.join(license_glob).to_string_lossy())?
                {
                    let license_path = license_path?;
                    if !license_path.is_file() {
                        continue;
                    }
                    let license_path = strip_pyproject_prefix(&license_path)?;
                    self.license_file_sources.remove(&license_path);
                    if !self.license_files.contains(&license_path) {
                        debug!("Including license file `{}`", license_path.display());
                        self.license_files.push(license_path);
                    }
                }
            }
        } else {
            // Auto-discovery of license files for backwards compatibility
            let license_include_targets = ["LICEN[CS]E*", "COPYING*", "NOTICE*", "AUTHORS*"];
            let escaped_manifest_string = glob::Pattern::escape(pyproject_dir_str);
            let escaped_manifest_path = Path::new(&escaped_manifest_string);
            for pattern in license_include_targets.iter() {
                for license_path in
                    glob::glob(&escaped_manifest_path.join(pattern).to_string_lossy())?
                        .filter_map(Result::ok)
                {
                    if !license_path.is_file() {
                        continue;
                    }
                    let license_path = strip_pyproject_prefix(&license_path)?;
                    if !self.license_files.contains(&license_path) {
                        eprintln!("📦 Including license file `{}`", license_path.display());
                        self.license_files.push(license_path);
                    }
                }
            }
        }

        Ok(())
    }

    /// Merge author and maintainer contacts from pyproject.toml.
    fn merge_people(&mut self, project: &pyproject_toml::Project) {
        if let Some(authors) = &project.authors {
            let (names, emails) = split_contacts(authors);
            if names.is_some() {
                self.author = names;
            }
            if emails.is_some() {
                self.author_email = emails;
            }
        }

        if let Some(maintainers) = &project.maintainers {
            let (names, emails) = split_contacts(maintainers);
            if names.is_some() {
                self.maintainer = names;
            }
            if emails.is_some() {
                self.maintainer_email = emails;
            }
        }
    }

    /// Merge optional dependencies into requires_dist with extra markers.
    fn merge_optional_dependencies(&mut self, project: &pyproject_toml::Project) -> Result<()> {
        if let Some(dependencies) = &project.optional_dependencies {
            for (extra, deps) in dependencies {
                let extra_name = ExtraName::new(extra.clone())
                    .with_context(|| format!("invalid extra name: {extra}"))?;
                // Metadata 2.3+ only allows normalized names in `Provides-Extra`
                // (PEP 685), the same form the `extra == ...` markers use.
                let normalized = extra_name.to_string();
                if !self.provides_extra.contains(&normalized) {
                    self.provides_extra.push(normalized);
                }
                for dep in deps {
                    let mut dep = dep.clone();
                    let new_extra = MarkerExpression::Extra {
                        operator: ExtraOperator::Equal,
                        name: MarkerValueExtra::Extra(extra_name.clone()),
                    };
                    dep.marker.and(MarkerTree::expression(new_extra));
                    self.requires_dist.push(dep);
                }
            }
        }
        Ok(())
    }

    /// Merge scripts, gui-scripts, and entry-points from pyproject.toml.
    fn merge_entry_points(&mut self, project: &pyproject_toml::Project) -> Result<()> {
        if let Some(scripts) = &project.scripts {
            self.scripts.clone_from(scripts);
        }
        if let Some(gui_scripts) = &project.gui_scripts {
            self.gui_scripts.clone_from(gui_scripts);
        }
        if let Some(entry_points) = &project.entry_points {
            if entry_points.contains_key("console_scripts") {
                bail!("console_scripts is not allowed in project.entry-points table");
            }
            if entry_points.contains_key("gui_scripts") {
                bail!("gui_scripts is not allowed in project.entry-points table");
            }
            self.entry_points.clone_from(entry_points);
        }
        Ok(())
    }

    /// Normalize absolute license file paths to be relative to pyproject_dir.
    fn normalize_license_paths(&mut self, pyproject_dir: &Path) -> Result<()> {
        let absolute_license_files = self
            .license_files
            .iter()
            .filter(|p| p.is_absolute())
            .cloned()
            .collect::<Vec<_>>();
        if !absolute_license_files.is_empty() {
            self.license_files.retain(|p| !p.is_absolute());
            for absolute_license_file in absolute_license_files {
                let wheel_path =
                    normalize_license_file_path(pyproject_dir, &absolute_license_file)?;
                if !self.license_files.contains(&wheel_path) {
                    self.license_file_sources
                        .insert(wheel_path.clone(), absolute_license_file);
                    self.license_files.push(wheel_path);
                }
            }
        }
        Ok(())
    }
}

/// Split a list of contacts (authors or maintainers) into separate
/// name and email strings, following PEP 621 conventions.
fn split_contacts(contacts: &[Contact]) -> (Option<String>, Option<String>) {
    let mut names = Vec::with_capacity(contacts.len());
    let mut emails = Vec::with_capacity(contacts.len());
    for contact in contacts {
        match (contact.name(), contact.email()) {
            (Some(name), Some(email)) => {
                emails.push(escape_email_with_display_name(name, email));
            }
            (Some(name), None) => {
                names.push(name.to_string());
            }
            (None, Some(email)) => {
                emails.push(email.to_string());
            }
            (None, None) => {}
        }
    }
    let names = if names.is_empty() {
        None
    } else {
        Some(names.join(", "))
    };
    let emails = if emails.is_empty() {
        None
    } else {
        Some(emails.join(", "))
    };
    (names, emails)
}

/// Escape email addresses with display name if necessary
/// according to RFC 822 Section 3.3. "specials".
pub(super) fn escape_email_with_display_name(display_name: &str, email: &str) -> String {
    let display_name = single_line_summary(display_name);
    let email = single_line_summary(email);
    if display_name.chars().any(|c| {
        matches!(
            c,
            '(' | ')' | '<' | '>' | '@' | ',' | ';' | ':' | '\\' | '"' | '.' | '[' | ']'
        )
    }) {
        return format!(
            "\"{}\" <{email}>",
            display_name.replace('\\', "\\\\").replace('\"', "\\\"")
        );
    }
    format!("{display_name} <{email}>")
}
