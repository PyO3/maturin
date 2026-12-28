#![cfg(test)]

use super::merge::{escape_email_with_display_name, path_to_content_type};
use super::*;
use crate::PyProjectToml;
use crate::test_utils::test_crate_path;
use cargo_metadata::MetadataCommand;
use expect_test::{Expect, expect};
use indoc::indoc;
use pretty_assertions::assert_eq;
use tempfile::TempDir;

#[test]
fn test_import_name_metadata() {
    let merge = |fields: &str| -> Result<Metadata24> {
        let pyproject: PyProjectToml = toml::from_str(&format!(
            "[build-system]\nrequires = ['maturin']\n[project]\nname = 'demo'\ndynamic = ['version']\n{fields}"
        ))?;
        let mut metadata = Metadata24::new("demo".into(), Version::from_str("1.0")?);
        metadata.merge_pyproject_toml(".", &pyproject)?;
        Ok(metadata)
    };

    let missing = merge("").unwrap();
    assert_eq!(missing.metadata_version, "2.4");
    assert!(!missing.to_file_contents().unwrap().contains("Import-Name"));

    let empty = merge("import-names = []").unwrap();
    assert_eq!(empty.metadata_version, "2.5");
    assert!(
        empty
            .to_file_contents()
            .unwrap()
            .contains("Import-Name: \n")
    );

    let declared = merge(
        r#"import-names = ["acme.widgets", "_工具 ; private"]
import-namespaces = ["acme"]"#,
    )
    .unwrap();
    let fields = declared.to_file_contents().unwrap();
    assert!(fields.contains("Metadata-Version: 2.5\n"));
    assert!(fields.contains("Import-Name: acme.widgets\nImport-Name: _工具 ; private\n"));
    assert!(fields.contains("Import-Namespace: acme\n"));

    let padded = merge("import-names = ['acme;private ']").unwrap();
    assert!(
        padded
            .to_file_contents()
            .unwrap()
            .contains("Import-Name: acme;private")
    );

    let shared = merge("import-namespaces = ['acme']").unwrap();
    assert_eq!(shared.metadata_version, "2.5");
    assert!(!shared.to_file_contents().unwrap().contains("Import-Name:"));

    for invalid in [
        "import-namespaces = []",
        "import-names = ['']",
        "import-names = ['acme ; private']\nimport-namespaces = ['acme']",
        "import-names = ['a..b']",
        "import-names = ['for']",
        "import-namespaces = ['acme ; maybe']",
        "import-names = ['acme', 'acme ; private']",
        "import-namespaces = ['acme', 'acme']",
    ] {
        assert!(merge(invalid).is_err(), "{invalid}");
    }
}

fn assert_metadata_from_cargo_toml(readme: &str, cargo_toml: &str, expected: Expect) -> Metadata24 {
    let crate_dir = tempfile::tempdir().unwrap();
    let crate_path = crate_dir.path();
    let manifest_path = crate_path.join("Cargo.toml");
    fs::create_dir(crate_path.join("src")).unwrap();
    fs::write(crate_path.join("src/lib.rs"), "").unwrap();

    let readme_path = crate_path.join("README.md");
    fs::write(&readme_path, readme.as_bytes()).unwrap();

    let readme_path = if cfg!(windows) {
        readme_path.to_str().unwrap().replace('\\', "/")
    } else {
        readme_path.to_str().unwrap().to_string()
    };

    let toml_with_path = cargo_toml.replace("REPLACE_README_PATH", &readme_path);
    fs::write(&manifest_path, toml_with_path).unwrap();

    let cargo_metadata = MetadataCommand::new()
        .manifest_path(manifest_path)
        .exec()
        .unwrap();

    let metadata = Metadata24::from_cargo_toml(crate_path, &cargo_metadata).unwrap();

    let actual = metadata.to_file_contents().unwrap();

    expected.assert_eq(&actual);

    // get_dist_info_dir test checks against hard-coded values - check that they are as expected in the source first
    assert!(
        cargo_toml.contains("name = \"info-project\"")
            && cargo_toml.contains("version = \"0.1.0\""),
        "cargo_toml name and version string do not match hardcoded values, test will fail",
    );

    metadata
}

#[test]
fn test_metadata_from_cargo_toml() {
    let readme = indoc!(
        r#"
        # Some test package

        This is the readme for a test package
    "#
    );

    let cargo_toml = indoc!(
        r#"
        [package]
        authors = ["konstin <konstin@mailbox.org>"]
        name = "info-project"
        version = "0.1.0"
        description = """
A test project
        """
        homepage = "https://example.org"
        readme = "REPLACE_README_PATH"
        keywords = ["ffi", "test"]

        [lib]
        crate-type = ["cdylib"]
        name = "pyo3_pure"
    "#
    );

    let expected = expect![[r#"
        Metadata-Version: 2.4
        Name: info-project
        Version: 0.1.0
        Summary: A test project
        Keywords: ffi,test
        Home-Page: https://example.org
        Author: konstin <konstin@mailbox.org>
        Author-email: konstin <konstin@mailbox.org>
        Description-Content-Type: text/markdown; charset=UTF-8; variant=GFM
        Project-URL: Homepage, https://example.org

        # Some test package

        This is the readme for a test package

    "#]];

    assert_metadata_from_cargo_toml(readme, cargo_toml, expected);
}

#[test]
fn test_multiline_description_from_cargo_toml() {
    let readme = "readme";

    // A line break inside `Summary` would end the header block early and
    // turn every following field into part of the description.
    let cargo_toml = indoc!(
        r#"
        [package]
        name = "info-project"
        version = "0.1.0"
        description = """
        A test project
        written in Rust
            for Python
        """
        homepage = "https://example.org"
        readme = "REPLACE_README_PATH"
        keywords = ["ffi", "test"]

        [lib]
        crate-type = ["cdylib"]
        name = "pyo3_pure"
    "#
    );

    let expected = expect![[r#"
        Metadata-Version: 2.4
        Name: info-project
        Version: 0.1.0
        Summary: A test project written in Rust for Python
        Keywords: ffi,test
        Home-Page: https://example.org
        Description-Content-Type: text/markdown; charset=UTF-8; variant=GFM
        Project-URL: Homepage, https://example.org

        readme
    "#]];

    assert_metadata_from_cargo_toml(readme, cargo_toml, expected);
}

#[test]
fn test_multiline_description_from_pyproject_toml() {
    let temp_dir = TempDir::new().unwrap();
    let crate_path = temp_dir.path();
    let manifest_path = crate_path.join("Cargo.toml");
    let pyproject_path = crate_path.join("pyproject.toml");

    fs::create_dir(crate_path.join("src")).unwrap();
    fs::write(crate_path.join("src/lib.rs"), "").unwrap();
    let cargo_toml = indoc!(
        r#"
        [package]
        name = "test-package"
        version = "0.1.0"

        [lib]
        crate-type = ["cdylib"]
        "#
    );
    fs::write(&manifest_path, cargo_toml).unwrap();
    let pyproject_toml_content = indoc!(
        r#"
        [build-system]
        requires = ["maturin>=1.0,<2.0"]
        build-backend = "maturin"

        [project]
        name = "test-package"
        version = "0.1.0"
        description = """
        A test project
        written in Rust"""
        requires-python = ">=3.9"
        "#
    );
    fs::write(&pyproject_path, pyproject_toml_content).unwrap();

    let cargo_metadata = MetadataCommand::new()
        .manifest_path(&manifest_path)
        .exec()
        .unwrap();
    let mut metadata = Metadata24::from_cargo_toml(crate_path, &cargo_metadata).unwrap();
    let pyproject_toml = PyProjectToml::new(&pyproject_path).unwrap();
    metadata
        .merge_pyproject_toml(crate_path, &pyproject_toml)
        .unwrap();

    assert_eq!(
        metadata.summary.as_deref(),
        Some("A test project written in Rust")
    );
    let contents = metadata.to_file_contents().unwrap();
    assert!(
        contents.contains("Summary: A test project written in Rust\nRequires-Python: >=3.9\n"),
        "unexpected METADATA:\n{contents}"
    );
}

#[test]
fn test_path_to_content_type() {
    for (filename, expected) in &[
        ("r.md", GFM_CONTENT_TYPE),
        ("r.markdown", GFM_CONTENT_TYPE),
        ("r.mArKdOwN", GFM_CONTENT_TYPE),
        ("r.rst", "text/x-rst; charset=UTF-8"),
        ("r.somethingelse", PLAINTEXT_CONTENT_TYPE),
        ("r", PLAINTEXT_CONTENT_TYPE),
    ] {
        let result = path_to_content_type(&PathBuf::from(filename));
        assert_eq!(
            &result.as_str(),
            expected,
            "Wrong content type for file '{}'. Expected '{}', got '{}'",
            filename,
            expected,
            result
        );
    }
}

#[test]
fn test_merge_metadata_from_pyproject_toml() {
    let manifest_dir = test_crate_path("pyo3-pure");
    let cargo_metadata = MetadataCommand::new()
        .manifest_path(manifest_dir.join("Cargo.toml"))
        .exec()
        .unwrap();
    let mut metadata = Metadata24::from_cargo_toml(&manifest_dir, &cargo_metadata).unwrap();
    let pyproject_toml = PyProjectToml::new(manifest_dir.join("pyproject.toml")).unwrap();
    metadata
        .merge_pyproject_toml(&manifest_dir, &pyproject_toml)
        .unwrap();
    assert_eq!(
        metadata.summary,
        Some("Implements a dummy function in Rust".to_string())
    );
    assert_eq!(
        metadata.description,
        Some(fs_err::read_to_string(manifest_dir.join("README.md")).unwrap())
    );
    assert_eq!(metadata.classifiers, &["Programming Language :: Rust"]);
    assert_eq!(
        metadata.maintainer_email,
        Some("messense <messense@icloud.com>".to_string())
    );
    assert_eq!(metadata.scripts["get_42"], "pyo3_pure:DummyClass.get_42");
    assert_eq!(
        metadata.gui_scripts["get_42_gui"],
        "pyo3_pure:DummyClass.get_42"
    );
    assert_eq!(metadata.provides_extra, &["test"]);
    assert_eq!(
        metadata.requires_dist,
        &[
            Requirement::from_str("attrs; extra == 'test'",).unwrap(),
            Requirement::from_str("boltons; (sys_platform == 'win32') and extra == 'test'")
                .unwrap(),
        ]
    );
    assert_eq!(metadata.license_expression.as_deref(), Some("MIT"));
    assert!(metadata.license.is_none());

    let license_file = &metadata.license_files[0];
    assert_eq!(license_file.file_name().unwrap(), "LICENSE");

    let content = metadata.to_file_contents().unwrap();
    let pkginfo: Result<python_pkginfo::Metadata, _> = content.parse();
    assert!(pkginfo.is_ok());
}

#[test]
fn test_merge_metadata_from_pyproject_toml_with_customized_python_source_dir() {
    let manifest_dir = test_crate_path("pyo3-mixed-py-subdir");
    let cargo_metadata = MetadataCommand::new()
        .manifest_path(manifest_dir.join("Cargo.toml"))
        .exec()
        .unwrap();
    let mut metadata = Metadata24::from_cargo_toml(&manifest_dir, &cargo_metadata).unwrap();
    let pyproject_toml = PyProjectToml::new(manifest_dir.join("pyproject.toml")).unwrap();
    metadata
        .merge_pyproject_toml(&manifest_dir, &pyproject_toml)
        .unwrap();
    // defined in Cargo.toml
    assert_eq!(
        metadata.summary,
        Some("Implements a dummy function combining rust and python".to_string())
    );
    // defined in pyproject.toml
    assert_eq!(metadata.scripts["get_42"], "pyo3_mixed_py_subdir:get_42");
}

#[test]
fn test_implicit_readme() {
    let manifest_dir = test_crate_path("pyo3-mixed");
    let cargo_metadata = MetadataCommand::new()
        .manifest_path(manifest_dir.join("Cargo.toml"))
        .exec()
        .unwrap();
    let metadata = Metadata24::from_cargo_toml(&manifest_dir, &cargo_metadata).unwrap();
    assert!(metadata.description.unwrap().starts_with("# pyo3-mixed"));
    assert_eq!(
        metadata.description_content_type.unwrap(),
        "text/markdown; charset=UTF-8; variant=GFM"
    );
}

#[test]
fn test_pep639() {
    let manifest_dir = test_crate_path("pyo3-mixed");
    let cargo_metadata = MetadataCommand::new()
        .manifest_path(manifest_dir.join("Cargo.toml"))
        .exec()
        .unwrap();
    let mut metadata = Metadata24::from_cargo_toml(&manifest_dir, &cargo_metadata).unwrap();
    let pyproject_toml = PyProjectToml::new(manifest_dir.join("pyproject.toml")).unwrap();
    metadata
        .merge_pyproject_toml(&manifest_dir, &pyproject_toml)
        .unwrap();

    assert_eq!(metadata.license_expression.as_ref().unwrap(), "MIT");
    assert_eq!(metadata.license.as_ref(), None);
}

#[test]
fn test_cargo_license_metadata() {
    let manifest_dir = test_crate_path("license-test");
    let mut cargo_metadata = MetadataCommand::new()
        .manifest_path(manifest_dir.join("Cargo.toml"))
        .no_deps()
        .exec()
        .unwrap();

    for (cargo_license, project_license, expected) in [
        (
            "MIT OR Apache-2.0",
            "dynamic = ['license']",
            Some(("License-Expression", "MIT OR Apache-2.0")),
        ),
        (
            "MIT/Apache-2.0",
            "dynamic = ['license']",
            Some(("License", "MIT/Apache-2.0")),
        ),
        (
            "DocumentRef-External:LicenseRef-Custom",
            "dynamic = ['license']",
            Some(("License", "DocumentRef-External:LicenseRef-Custom")),
        ),
        (
            "MIT",
            "license = 'Apache-2.0'",
            Some(("License-Expression", "Apache-2.0")),
        ),
        (
            "MIT/Apache-2.0",
            "dynamic = ['license']\nlicense = 'BSD-3-Clause'",
            Some(("License-Expression", "BSD-3-Clause")),
        ),
        (
            "MIT",
            "license = { text = 'Custom terms' }",
            Some(("License", "Custom terms")),
        ),
        (
            "MIT",
            "dynamic = ['license']\nlicense = { text = 'Custom terms' }",
            Some(("License", "Custom terms")),
        ),
        ("MIT", "", None),
    ] {
        cargo_metadata.packages[0].license = Some(cargo_license.to_string());
        let pyproject: PyProjectToml = toml::from_str(&format!(
            "[build-system]\nrequires = ['maturin']\n[project]\nname = 'license-test'\nversion = '0.1.0'\n{project_license}"
        ))
        .unwrap();
        let mut metadata = Metadata24::from_cargo_toml(&manifest_dir, &cargo_metadata).unwrap();
        metadata
            .merge_pyproject_toml(&manifest_dir, &pyproject)
            .unwrap();

        let fields = metadata.to_vec();
        let license_fields: Vec<_> = fields
            .iter()
            .filter(|(name, _)| matches!(name.as_str(), "License" | "License-Expression"))
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        assert_eq!(
            license_fields,
            expected.as_slice(),
            "Cargo license {cargo_license:?} with project setting {project_license:?}"
        );
    }
}

#[test]
fn test_merge_metadata_from_pyproject_dynamic_license_test() {
    let manifest_dir = test_crate_path("license-test");
    let cargo_metadata = MetadataCommand::new()
        .manifest_path(manifest_dir.join("Cargo.toml"))
        .exec()
        .unwrap();
    let mut metadata = Metadata24::from_cargo_toml(&manifest_dir, &cargo_metadata).unwrap();
    let pyproject_toml = PyProjectToml::new(manifest_dir.join("pyproject.toml")).unwrap();
    metadata
        .merge_pyproject_toml(&manifest_dir, &pyproject_toml)
        .unwrap();

    // verify Cargo.toml value came through
    assert_eq!(metadata.license_expression.as_deref(), Some("MIT"));
    assert!(metadata.license.is_none());

    // verify we have the total number of expected licenses
    assert_eq!(4, metadata.license_files.len());

    // Verify pyproject.toml license = {file = ...} worked
    assert_eq!(metadata.license_files[0], PathBuf::from("LICENCE.txt"));

    // Verify the default licenses were included
    assert_eq!(metadata.license_files[1], PathBuf::from("LICENSE"));
    assert_eq!(metadata.license_files[2], PathBuf::from("NOTICE.md"));
    assert_eq!(metadata.license_files[3], PathBuf::from("AUTHORS.txt"));
}

#[test]
fn test_provides_extra_is_normalized() {
    let temp_dir = TempDir::new().unwrap();
    let crate_path = temp_dir.path();
    let manifest_path = crate_path.join("Cargo.toml");
    let pyproject_path = crate_path.join("pyproject.toml");

    fs::create_dir(crate_path.join("src")).unwrap();
    fs::write(crate_path.join("src/lib.rs"), "").unwrap();
    let cargo_toml = indoc!(
        r#"
        [package]
        name = "test-package"
        version = "0.1.0"

        [lib]
        crate-type = ["cdylib"]
        "#
    );
    fs::write(&manifest_path, cargo_toml).unwrap();
    let pyproject_toml_content = indoc!(
        r#"
        [build-system]
        requires = ["maturin>=1.0,<2.0"]
        build-backend = "maturin"

        [project]
        name = "test-package"
        version = "0.1.0"

        [project.optional-dependencies]
        Dev_Tools = ["attrs"]
        "dev.tools" = ["boltons"]
        "#
    );
    fs::write(&pyproject_path, pyproject_toml_content).unwrap();

    let cargo_metadata = MetadataCommand::new()
        .manifest_path(&manifest_path)
        .exec()
        .unwrap();
    let mut metadata = Metadata24::from_cargo_toml(crate_path, &cargo_metadata).unwrap();
    let pyproject_toml = PyProjectToml::new(&pyproject_path).unwrap();
    metadata
        .merge_pyproject_toml(crate_path, &pyproject_toml)
        .unwrap();

    // Metadata 2.3+ requires normalized extra names (PEP 685), and they
    // have to match the names used in the `extra == ...` markers.
    assert_eq!(metadata.provides_extra, &["dev-tools"]);
    assert_eq!(
        metadata.requires_dist,
        &[
            Requirement::from_str("attrs; extra == 'dev-tools'").unwrap(),
            Requirement::from_str("boltons; extra == 'dev-tools'").unwrap(),
        ]
    );
}

#[test]
fn test_escape_email_with_display_name_without_special_characters() {
    let display_name = "Foo Bar !#$%&'*+-/=?^_`{|}~ 123";
    let email = "foobar-123@example.com";
    let result = escape_email_with_display_name(display_name, email);
    assert_eq!(
        result,
        "Foo Bar !#$%&'*+-/=?^_`{|}~ 123 <foobar-123@example.com>"
    );
}

#[test]
fn test_escape_email_with_display_name_with_special_characters() {
    let tests = [
        ("Foo ( Bar", "\"Foo ( Bar\""),
        ("Foo ) Bar", "\"Foo ) Bar\""),
        ("Foo < Bar", "\"Foo < Bar\""),
        ("Foo > Bar", "\"Foo > Bar\""),
        ("Foo @ Bar", "\"Foo @ Bar\""),
        ("Foo , Bar", "\"Foo , Bar\""),
        ("Foo ; Bar", "\"Foo ; Bar\""),
        ("Foo : Bar", "\"Foo : Bar\""),
        ("Foo \\ Bar", "\"Foo \\\\ Bar\""),
        ("Foo \" Bar", "\"Foo \\\" Bar\""),
        ("Foo . Bar", "\"Foo . Bar\""),
        ("Foo [ Bar", "\"Foo [ Bar\""),
        ("Foo ] Bar", "\"Foo ] Bar\""),
        ("Foo ) Bar", "\"Foo ) Bar\""),
        ("Foo ) Bar", "\"Foo ) Bar\""),
        ("Foo, Bar", "\"Foo, Bar\""),
    ];
    for (display_name, expected_name) in tests {
        let email = "foobar-123@example.com";
        let result = escape_email_with_display_name(display_name, email);
        let expected = format!("{expected_name} <{email}>");
        assert_eq!(result, expected);
    }
}

#[test]
fn test_license_file_normalization_outside_pyproject_dir() {
    // Simulate a workspace-level license file that lives outside pyproject_dir.
    // merge_pyproject_toml should normalize it to just the filename and record
    // the absolute source in license_file_sources.
    let temp_dir = TempDir::new().unwrap();
    let workspace_root = temp_dir.path();
    let crate_dir = workspace_root.join("crates/my-crate");
    fs::create_dir_all(crate_dir.join("src")).unwrap();
    fs::write(crate_dir.join("src/lib.rs"), "").unwrap();

    // Workspace-level LICENSE
    fs::write(workspace_root.join("LICENSE"), "MIT License").unwrap();

    let cargo_toml = indoc!(
        r#"
        [package]
        name = "my-crate"
        version = "0.1.0"
        edition = "2021"

        [lib]
        crate-type = ["cdylib"]
        "#
    );
    fs::write(crate_dir.join("Cargo.toml"), cargo_toml).unwrap();

    let pyproject_toml_content = indoc!(
        r#"
        [build-system]
        requires = ["maturin>=1.0,<2.0"]
        build-backend = "maturin"

        [project]
        name = "my-crate"
        version = "0.1.0"
        "#
    );
    fs::write(crate_dir.join("pyproject.toml"), pyproject_toml_content).unwrap();

    let mut metadata = Metadata24::new("my-crate".to_string(), Version::from_str("0.1.0").unwrap());
    // Simulate an absolute license file from Cargo.toml (workspace-level)
    let abs_license = workspace_root
        .join("LICENSE")
        .normalize()
        .unwrap()
        .into_path_buf();
    metadata.license_files.push(abs_license.clone());

    let pyproject_toml = PyProjectToml::new(crate_dir.join("pyproject.toml")).unwrap();
    metadata
        .merge_pyproject_toml(&crate_dir, &pyproject_toml)
        .unwrap();

    // Should be normalized to just the filename
    assert!(
        metadata
            .license_files
            .iter()
            .any(|p| p == Path::new("LICENSE")),
        "expected relative LICENSE in license_files, got: {:?}",
        metadata.license_files
    );
    // Should have the absolute source recorded
    assert_eq!(
        metadata.license_file_sources.get(Path::new("LICENSE")),
        Some(&abs_license),
    );
}

#[test]
fn test_license_normalization_without_project_table() {
    // When pyproject.toml has no [project] table, license file normalization
    // should still run (the fix moved it outside the if-let guard).
    let temp_dir = TempDir::new().unwrap();
    let crate_dir = temp_dir.path();
    fs::create_dir(crate_dir.join("src")).unwrap();
    fs::write(crate_dir.join("src/lib.rs"), "").unwrap();

    let cargo_toml = indoc!(
        r#"
        [package]
        name = "no-project"
        version = "0.1.0"
        edition = "2021"

        [lib]
        crate-type = ["cdylib"]
        "#
    );
    fs::write(crate_dir.join("Cargo.toml"), cargo_toml).unwrap();

    // pyproject.toml with NO [project] table
    let pyproject_toml_content = indoc!(
        r#"
        [build-system]
        requires = ["maturin>=1.0,<2.0"]
        build-backend = "maturin"
        "#
    );
    fs::write(crate_dir.join("pyproject.toml"), pyproject_toml_content).unwrap();

    // Create a license file inside the crate
    fs::write(crate_dir.join("LICENSE"), "MIT").unwrap();

    let mut metadata = Metadata24::new(
        "no-project".to_string(),
        Version::from_str("0.1.0").unwrap(),
    );
    // Add absolute path (as from_cargo_toml would)
    let abs_license = crate_dir
        .join("LICENSE")
        .normalize()
        .unwrap()
        .into_path_buf();
    metadata.license_files.push(abs_license);

    let normalized_crate_dir = crate_dir.normalize().unwrap().into_path_buf();
    let pyproject_toml = PyProjectToml::new(crate_dir.join("pyproject.toml")).unwrap();
    metadata
        .merge_pyproject_toml(&normalized_crate_dir, &pyproject_toml)
        .unwrap();

    // Should still be normalized to relative even without [project]
    assert!(
        metadata.license_files.contains(&PathBuf::from("LICENSE")),
        "expected relative LICENSE, got: {:?}",
        metadata.license_files
    );
    // No absolute paths should remain
    assert!(
        metadata.license_files.iter().all(|p| p.is_relative()),
        "all license_files should be relative: {:?}",
        metadata.license_files
    );
}

#[test]
fn test_pyproject_license_file_overrides_cargo_source_mapping() {
    let temp_dir = TempDir::new().unwrap();
    let workspace_root = temp_dir.path();
    let crate_dir = workspace_root.join("crate");
    fs::create_dir_all(crate_dir.join("src")).unwrap();
    fs::write(crate_dir.join("src/lib.rs"), "").unwrap();

    // Different contents so we can tell which source path wins.
    fs::write(workspace_root.join("LICENSE"), "workspace license").unwrap();
    fs::write(crate_dir.join("LICENSE"), "crate license").unwrap();

    let pyproject_toml_content = indoc!(
        r#"
        [build-system]
        requires = ["maturin>=1.0,<2.0"]
        build-backend = "maturin"

        [project]
        name = "my-crate"
        version = "0.1.0"
        license = { file = "LICENSE" }
        "#
    );
    fs::write(crate_dir.join("pyproject.toml"), pyproject_toml_content).unwrap();

    let mut metadata = Metadata24::new("my-crate".to_string(), Version::from_str("0.1.0").unwrap());
    metadata.license_files.push(PathBuf::from("LICENSE"));
    metadata
        .license_file_sources
        .insert(PathBuf::from("LICENSE"), workspace_root.join("LICENSE"));

    let pyproject_toml = PyProjectToml::new(crate_dir.join("pyproject.toml")).unwrap();
    metadata
        .merge_pyproject_toml(&crate_dir, &pyproject_toml)
        .unwrap();

    assert_eq!(
        metadata
            .license_files
            .iter()
            .filter(|path| path.as_path() == Path::new("LICENSE"))
            .count(),
        1,
        "expected exactly one LICENSE entry, got {:?}",
        metadata.license_files
    );
    assert!(
        !metadata
            .license_file_sources
            .contains_key(Path::new("LICENSE")),
        "expected pyproject license file to override Cargo source mapping"
    );

    let metadata_text = metadata.to_file_contents().unwrap();
    assert_eq!(
        metadata_text
            .lines()
            .filter(|line| *line == "License-File: LICENSE")
            .count(),
        1,
        "expected a single License-File header, got:\n{metadata_text}"
    );
}

#[test]
fn test_pyproject_license_files_override_cargo_source_mapping() {
    let temp_dir = TempDir::new().unwrap();
    let workspace_root = temp_dir.path();
    let crate_dir = workspace_root.join("crate");
    fs::create_dir_all(crate_dir.join("src")).unwrap();
    fs::write(crate_dir.join("src/lib.rs"), "").unwrap();

    fs::write(workspace_root.join("LICENSE"), "workspace license").unwrap();
    fs::write(crate_dir.join("LICENSE"), "crate license").unwrap();

    let pyproject_toml_content = indoc!(
        r#"
        [build-system]
        requires = ["maturin>=1.0,<2.0"]
        build-backend = "maturin"

        [project]
        name = "my-crate"
        version = "0.1.0"
        license-files = ["LICENSE"]
        "#
    );
    fs::write(crate_dir.join("pyproject.toml"), pyproject_toml_content).unwrap();

    let mut metadata = Metadata24::new("my-crate".to_string(), Version::from_str("0.1.0").unwrap());
    metadata.license_files.push(PathBuf::from("LICENSE"));
    metadata
        .license_file_sources
        .insert(PathBuf::from("LICENSE"), workspace_root.join("LICENSE"));

    let pyproject_toml = PyProjectToml::new(crate_dir.join("pyproject.toml")).unwrap();
    metadata
        .merge_pyproject_toml(&crate_dir, &pyproject_toml)
        .unwrap();

    assert!(
        !metadata
            .license_file_sources
            .contains_key(Path::new("LICENSE")),
        "expected pyproject license-files to override Cargo source mapping"
    );
    assert_eq!(
        metadata
            .license_files
            .iter()
            .filter(|path| path.as_path() == Path::new("LICENSE"))
            .count(),
        1,
        "expected exactly one LICENSE entry, got {:?}",
        metadata.license_files
    );
}

#[test]
fn test_from_cargo_toml_records_license_source_for_in_tree_license_file() {
    let temp_dir = TempDir::new().unwrap();
    let workspace_root = temp_dir.path();
    let crate_dir = workspace_root.join("rust");
    fs::create_dir_all(crate_dir.join("src")).unwrap();
    fs::write(crate_dir.join("src/lib.rs"), "").unwrap();
    fs::write(crate_dir.join("LICENSE"), "crate license").unwrap();
    fs::write(workspace_root.join("LICENSE"), "workspace license").unwrap();

    let cargo_toml = indoc!(
        r#"
        [package]
        name = "my-crate"
        version = "0.1.0"
        edition = "2021"
        license-file = "LICENSE"

        [lib]
        crate-type = ["cdylib"]
        "#
    );
    fs::write(crate_dir.join("Cargo.toml"), cargo_toml).unwrap();

    let cargo_metadata = MetadataCommand::new()
        .manifest_path(crate_dir.join("Cargo.toml"))
        .exec()
        .unwrap();
    let mut metadata = Metadata24::from_cargo_toml(&crate_dir, &cargo_metadata).unwrap();

    assert_eq!(metadata.license_files, vec![PathBuf::from("LICENSE")]);
    let expected_source = crate_dir
        .join("LICENSE")
        .normalize()
        .unwrap()
        .into_path_buf();
    assert_eq!(
        metadata.license_file_sources.get(Path::new("LICENSE")),
        Some(&expected_source)
    );

    let pyproject_toml_content = indoc!(
        r#"
        [build-system]
        requires = ["maturin>=1.0,<2.0"]
        build-backend = "maturin"

        [project]
        name = "my-crate"
        version = "0.1.0"
        "#
    );
    fs::write(
        workspace_root.join("pyproject.toml"),
        pyproject_toml_content,
    )
    .unwrap();
    let pyproject_toml = PyProjectToml::new(workspace_root.join("pyproject.toml")).unwrap();
    metadata
        .merge_pyproject_toml(workspace_root, &pyproject_toml)
        .unwrap();

    assert_eq!(
        metadata.license_file_sources.get(Path::new("LICENSE")),
        Some(&expected_source)
    );
}

#[test]
fn test_from_cargo_toml_rejects_license_file_outside_workspace_root() {
    let temp_dir = TempDir::new().unwrap();
    let workspace_root = temp_dir.path().join("workspace");
    let crate_dir = workspace_root.join("crate");
    let outside_license = temp_dir.path().join("SECRET_LICENSE");

    fs::create_dir_all(crate_dir.join("src")).unwrap();
    fs::write(crate_dir.join("src/lib.rs"), "").unwrap();
    fs::write(&outside_license, "secret").unwrap();

    fs::write(
        workspace_root.join("Cargo.toml"),
        indoc!(
            r#"
            [workspace]
            resolver = "2"
            members = ["crate"]
            "#
        ),
    )
    .unwrap();
    fs::write(
        crate_dir.join("Cargo.toml"),
        indoc!(
            r#"
            [package]
            name = "crate"
            version = "0.1.0"
            edition = "2021"
            license-file = "../../SECRET_LICENSE"

            [lib]
            crate-type = ["rlib"]
            "#
        ),
    )
    .unwrap();

    let cargo_metadata = MetadataCommand::new()
        .manifest_path(crate_dir.join("Cargo.toml"))
        .exec()
        .unwrap();
    let err = Metadata24::from_cargo_toml(&crate_dir, &cargo_metadata).unwrap_err();
    assert!(
        err.to_string().contains("outside Cargo workspace root"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn test_reject_unsafe_project_license_file_path() {
    let temp_dir = TempDir::new().unwrap();
    let workspace_root = temp_dir.path().join("workspace");
    let crate_dir = workspace_root.join("crate");
    fs::create_dir_all(&crate_dir).unwrap();
    fs::write(temp_dir.path().join("LICENSE"), "secret license").unwrap();

    let pyproject_toml_content = indoc!(
        r#"
        [build-system]
        requires = ["maturin>=1.0,<2.0"]
        build-backend = "maturin"

        [project]
        name = "my-crate"
        version = "0.1.0"
        license = { file = "../../LICENSE" }
        "#
    );
    fs::write(crate_dir.join("pyproject.toml"), pyproject_toml_content).unwrap();

    let pyproject_toml = PyProjectToml::new(crate_dir.join("pyproject.toml")).unwrap();
    let mut metadata = Metadata24::new("my-crate".to_string(), Version::from_str("0.1.0").unwrap());
    let err = metadata
        .merge_pyproject_toml(crate_dir, &pyproject_toml)
        .unwrap_err();
    assert!(
        err.to_string().contains("outside allowed metadata root"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn test_issue_2544_respect_pyproject_dynamic_without_dynamic_fields() {
    let temp_dir = TempDir::new().unwrap();
    let crate_path = temp_dir.path();
    let manifest_path = crate_path.join("Cargo.toml");
    let pyproject_path = crate_path.join("pyproject.toml");

    // Create basic src structure
    fs::create_dir(crate_path.join("src")).unwrap();
    fs::write(crate_path.join("src/lib.rs"), "").unwrap();

    // Write Cargo.toml with metadata that should NOT be included
    // because pyproject.toml doesn't declare them as dynamic
    let cargo_toml = indoc!(
        r#"
        [package]
        name = "test-package"
        version = "0.1.0"
        description = "Description from Cargo.toml - should not appear"
        authors = ["author from cargo.toml <author@example.com>"]
        keywords = ["cargo", "toml", "keyword"]
        repository = "https://github.com/example/repo"

        [lib]
        crate-type = ["cdylib"]
        "#
    );
    fs::write(&manifest_path, cargo_toml).unwrap();

    // Write pyproject.toml WITHOUT declaring the fields as dynamic
    let pyproject_toml_content = indoc!(
        r#"
        [build-system]
        requires = ["maturin>=1.0,<2.0"]
        build-backend = "maturin"

        [project]
        name = "test-package"
        version = "0.1.0"
        # Note: no description, authors, keywords, urls in dynamic list
        # dynamic = []  # Not specified, so defaults to empty
        "#
    );
    fs::write(&pyproject_path, pyproject_toml_content).unwrap();

    // Load metadata as maturin does
    let cargo_metadata = MetadataCommand::new()
        .manifest_path(&manifest_path)
        .exec()
        .unwrap();
    let mut metadata = Metadata24::from_cargo_toml(crate_path, &cargo_metadata).unwrap();
    let pyproject_toml = PyProjectToml::new(&pyproject_path).unwrap();
    metadata
        .merge_pyproject_toml(crate_path, &pyproject_toml)
        .unwrap();

    assert_eq!(
        metadata.summary, None,
        "summary should be None when not in dynamic list"
    );
    assert_eq!(
        metadata.author, None,
        "author should be None when not in dynamic list"
    );
    assert_eq!(
        metadata.keywords, None,
        "keywords should be None when not in dynamic list"
    );
    assert!(
        metadata.project_url.is_empty(),
        "project_url should be empty when not in dynamic list"
    );
}

#[test]
fn test_issue_2544_respect_pyproject_dynamic_with_dynamic_fields() {
    let temp_dir = TempDir::new().unwrap();
    let crate_path = temp_dir.path();
    let manifest_path = crate_path.join("Cargo.toml");
    let pyproject_path = crate_path.join("pyproject.toml");

    // Create basic src structure
    fs::create_dir(crate_path.join("src")).unwrap();
    fs::write(crate_path.join("src/lib.rs"), "").unwrap();

    // Write Cargo.toml with metadata
    let cargo_toml = indoc!(
        r#"
        [package]
        name = "test-package"
        version = "0.1.0"
        description = "Description from Cargo.toml - should appear"
        authors = ["author from cargo.toml <author@example.com>"]
        keywords = ["cargo", "toml", "keyword"]
        repository = "https://github.com/example/repo"

        [lib]
        crate-type = ["cdylib"]
        "#
    );
    fs::write(&manifest_path, cargo_toml).unwrap();

    // Write pyproject.toml WITH fields declared as dynamic
    let pyproject_toml_content = indoc!(
        r#"
        [build-system]
        requires = ["maturin>=1.0,<2.0"]
        build-backend = "maturin"

        [project]
        name = "test-package"
        version = "0.1.0"
        # Fields declared as dynamic - should come from Cargo.toml
        dynamic = ["description", "authors", "keywords", "urls"]
        "#
    );
    fs::write(&pyproject_path, pyproject_toml_content).unwrap();

    // Load metadata as maturin does
    let cargo_metadata = MetadataCommand::new()
        .manifest_path(&manifest_path)
        .exec()
        .unwrap();
    let mut metadata = Metadata24::from_cargo_toml(crate_path, &cargo_metadata).unwrap();
    let pyproject_toml = PyProjectToml::new(&pyproject_path).unwrap();
    metadata
        .merge_pyproject_toml(crate_path, &pyproject_toml)
        .unwrap();

    // These fields SHOULD be set because they are in dynamic list
    assert_eq!(
        metadata.summary,
        Some("Description from Cargo.toml - should appear".to_string())
    );
    assert_eq!(
        metadata.author,
        Some("author from cargo.toml <author@example.com>".to_string())
    );
    assert_eq!(metadata.keywords, Some("cargo,toml,keyword".to_string()));
    assert_eq!(
        metadata.project_url.get("Source Code"),
        Some(&"https://github.com/example/repo".to_string())
    );
}

#[test]
fn test_fold_header_neutralizes_bare_cr() {
    let folded = super::serialize::fold_header("MIT\rRequires-Dist: evil-pkg\r\rBody");
    assert!(
        !folded.contains('\r'),
        "folded header contained bare CR: {folded:?}"
    );
    assert!(folded.contains("\n\tRequires-Dist: evil-pkg"));
}

#[test]
fn test_merge_version_invalid_info_non_fatal_on_1x() {
    let temp_dir = tempfile::tempdir().unwrap();
    let major: usize = env!("CARGO_PKG_VERSION_MAJOR").parse().unwrap();

    let missing_version: PyProjectToml = toml::from_str(
        r#"
        [build-system]
        requires = ["maturin"]
        build-backend = "maturin"

        [project]
        name = "demo"
        "#,
    )
    .unwrap();
    let mut meta_missing = Metadata24::new("demo".into(), Version::from_str("1.0.0").unwrap());
    let res_missing = meta_missing.merge_pyproject_toml(temp_dir.path(), &missing_version);
    if major <= 1 {
        res_missing.unwrap();
        assert_eq!(meta_missing.version, Version::from_str("1.0.0").unwrap());
    } else {
        assert!(res_missing.is_err());
    }

    let conflicting_version: PyProjectToml = toml::from_str(
        r#"
        [build-system]
        requires = ["maturin"]
        build-backend = "maturin"

        [project]
        name = "demo"
        version = "2.0.0"
        dynamic = ["version"]
        "#,
    )
    .unwrap();
    let mut meta_conflict = Metadata24::new("demo".into(), Version::from_str("1.0.0").unwrap());
    let res_conflict = meta_conflict.merge_pyproject_toml(temp_dir.path(), &conflicting_version);
    if major <= 1 {
        res_conflict.unwrap();
        assert_eq!(meta_conflict.version, Version::from_str("2.0.0").unwrap());
    } else {
        assert!(res_conflict.is_err());
    }
}

#[test]
fn test_merge_license_skips_directories() {
    let temp_dir = tempfile::tempdir().unwrap();
    let root = temp_dir.path();
    fs::create_dir_all(root.join("LICENSES/nested")).unwrap();
    fs::write(root.join("LICENSES/MIT.txt"), "MIT").unwrap();
    fs::write(root.join("LICENSE"), "Apache-2.0").unwrap();

    let auto_pyproject: PyProjectToml = toml::from_str(
        r#"
        [build-system]
        requires = ["maturin"]
        build-backend = "maturin"

        [project]
        name = "demo"
        version = "1.0.0"
        "#,
    )
    .unwrap();
    let mut auto_meta = Metadata24::new("demo".into(), Version::from_str("1.0.0").unwrap());
    auto_meta
        .merge_pyproject_toml(root, &auto_pyproject)
        .unwrap();
    assert_eq!(auto_meta.license_files, vec![PathBuf::from("LICENSE")]);

    let explicit_pyproject: PyProjectToml = toml::from_str(
        r#"
        [build-system]
        requires = ["maturin"]
        build-backend = "maturin"

        [project]
        name = "demo"
        version = "1.0.0"
        license-files = ["LICENSES/*"]
        "#,
    )
    .unwrap();
    let mut explicit_meta = Metadata24::new("demo".into(), Version::from_str("1.0.0").unwrap());
    explicit_meta
        .merge_pyproject_toml(root, &explicit_pyproject)
        .unwrap();
    assert_eq!(
        explicit_meta.license_files,
        vec![PathBuf::from("LICENSES/MIT.txt")]
    );
}

#[test]
fn test_merge_license_escapes_glob_metacharacters_in_project_dir() {
    let temp_dir = tempfile::tempdir().unwrap();
    let project_dir = temp_dir.path().join("project[1]");
    fs::create_dir_all(&project_dir).unwrap();
    fs::write(project_dir.join("LICENSE"), "MIT").unwrap();

    let auto_pyproject: PyProjectToml = toml::from_str(
        r#"
        [build-system]
        requires = ["maturin"]
        build-backend = "maturin"

        [project]
        name = "demo"
        version = "1.0.0"
        "#,
    )
    .unwrap();
    let mut auto_meta = Metadata24::new("demo".into(), Version::from_str("1.0.0").unwrap());
    auto_meta
        .merge_pyproject_toml(&project_dir, &auto_pyproject)
        .unwrap();
    assert_eq!(auto_meta.license_files, vec![PathBuf::from("LICENSE")]);

    let explicit_pyproject: PyProjectToml = toml::from_str(
        r#"
        [build-system]
        requires = ["maturin"]
        build-backend = "maturin"

        [project]
        name = "demo"
        version = "1.0.0"
        license-files = ["LICENSE*"]
        "#,
    )
    .unwrap();
    let mut explicit_meta = Metadata24::new("demo".into(), Version::from_str("1.0.0").unwrap());
    explicit_meta
        .merge_pyproject_toml(&project_dir, &explicit_pyproject)
        .unwrap();
    assert_eq!(explicit_meta.license_files, vec![PathBuf::from("LICENSE")]);
}

#[test]
fn test_fold_header_crlf_trailing_spaces_and_blank_lines() {
    let raw = "Copyright (c) 2024   \r\n\r\nPermission is hereby granted.  \r\n   \r\nAll rights reserved.";
    let folded = super::serialize::fold_header(raw);
    assert!(!folded.contains('\r'));
    assert_eq!(
        folded,
        "Copyright (c) 2024\n\t\n\tPermission is hereby granted.\n\t\n\tAll rights reserved."
    );

    let mut meta = Metadata24::new("demo".into(), Version::from_str("1.0.0").unwrap());
    meta.license = Some(raw.to_string());
    let contents = meta.to_file_contents().unwrap();
    contents
        .parse::<python_pkginfo::Metadata>()
        .expect("METADATA with folded CRLF license should parse cleanly");
}

#[test]
fn test_metadata_header_casing_and_non_duplicate_supported_platform() {
    let mut meta = Metadata24::new("demo".into(), Version::from_str("1.0.0").unwrap());
    meta.supported_platform = vec!["Linux".to_string()];
    meta.download_url = Some("https://example.org/demo-1.0.0.tar.gz".to_string());
    meta.author_email = Some("Author <a@example.org>".to_string());
    meta.maintainer_email = Some("Maintainer <m@example.org>".to_string());

    let contents = meta.to_file_contents().unwrap();
    let lines: Vec<&str> = contents.lines().collect();
    assert_eq!(
        lines
            .iter()
            .filter(|l| **l == "Supported-Platform: Linux")
            .count(),
        1
    );
    assert!(lines.contains(&"Download-URL: https://example.org/demo-1.0.0.tar.gz"));
    assert!(lines.contains(&"Author-email: Author <a@example.org>"));
    assert!(lines.contains(&"Maintainer-email: Maintainer <m@example.org>"));
}

#[test]
fn test_metadata_classifier_singular_and_pkginfo_roundtrip() {
    let mut meta = Metadata24::new("demo".into(), Version::from_str("1.0.0").unwrap());
    meta.classifiers = vec![
        "Programming Language :: Rust".to_string(),
        "Programming Language :: Python".to_string(),
    ];

    let contents = meta.to_file_contents().unwrap();
    assert!(contents.contains("Classifier: Programming Language :: Rust\n"));
    assert!(contents.contains("Classifier: Programming Language :: Python\n"));
    assert!(!contents.contains("Classifiers:"));

    let parsed = contents.parse::<python_pkginfo::Metadata>().unwrap();
    assert_eq!(parsed.classifiers, meta.classifiers);
}

#[test]
fn test_merge_pyproject_keywords_comma_joined() {
    let temp_dir = tempfile::tempdir().unwrap();
    let pyproject: PyProjectToml = toml::from_str(
        r#"
        [build-system]
        requires = ["maturin"]
        build-backend = "maturin"

        [project]
        name = "demo"
        version = "1.0.0"
        keywords = ["rust", "python", "ffi"]
        "#,
    )
    .unwrap();
    let mut meta = Metadata24::new("demo".into(), Version::from_str("1.0.0").unwrap());
    meta.merge_pyproject_toml(temp_dir.path(), &pyproject)
        .unwrap();
    assert_eq!(meta.keywords.as_deref(), Some("rust,python,ffi"));
    assert!(
        meta.to_file_contents()
            .unwrap()
            .contains("Keywords: rust,python,ffi\n")
    );
}

#[test]
fn test_get_distribution_escaped_pypa_normalization() {
    let dotted = Metadata24::new("asimov.py".into(), Version::from_str("1.0.0").unwrap());
    assert_eq!(dotted.get_distribution_escaped(), "asimov_py");

    let mixed = Metadata24::new(
        "My.Pkg--Name__Foo".into(),
        Version::from_str("1.0.0").unwrap(),
    );
    assert_eq!(mixed.get_distribution_escaped(), "my_pkg_name_foo");
}
