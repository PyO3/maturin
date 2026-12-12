use super::*;
use crate::cargo_options::CargoOptions;
use fs_err as fs;
use std::collections::HashMap;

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

    let without_custom = ProjectLayout::resolve_from_pyproject(root, "my_module", None).unwrap();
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

    // 2. Mixed CFFI dotted vs simple (#2219, #2233)
    let cffi_dotted = tempfile::tempdir().unwrap();
    fs::create_dir_all(cffi_dotted.path().join("foo/bar")).unwrap();
    fs::write(cffi_dotted.path().join("foo/bar/__init__.py"), "").unwrap();
    let cd_layout =
        ProjectLayout::resolve_from_pyproject(cffi_dotted.path(), "foo.bar._ext", None).unwrap();
    assert_eq!(cd_layout.generated_package_dir(), Path::new("foo/bar/_ext"));
    assert_eq!(cd_layout.module_dir(), Path::new("foo/bar"));

    let cffi_simple = tempfile::tempdir().unwrap();
    fs::create_dir_all(cffi_simple.path().join("foo")).unwrap();
    fs::write(cffi_simple.path().join("foo/__init__.py"), "").unwrap();
    let cs_layout = ProjectLayout::resolve_from_pyproject(cffi_simple.path(), "foo", None).unwrap();
    assert_eq!(cs_layout.generated_package_dir(), Path::new("foo/foo"));
    assert_eq!(cs_layout.module_dir(), Path::new("foo"));

    // 3. Pure Rust layout
    let pure = tempfile::tempdir().unwrap();
    let pure_layout = ProjectLayout::resolve_from_pyproject(pure.path(), "my_mod", None).unwrap();
    assert_eq!(pure_layout.module_dir(), Path::new("my_mod"));
    assert_eq!(pure_layout.generated_package_dir(), Path::new("my_mod"));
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
    let (cargo, pyproject, parsed) =
        ProjectResolver::resolve_manifest_paths_in(no_py.path(), None, &CargoOptions::default())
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
    let layout = ProjectLayout::resolve_from_pyproject(root, "_native", Some(&pyproject)).unwrap();
    assert!(layout.has_python_packages());
    assert_eq!(layout.placement, ExtensionPlacement::TopLevel);
    assert_eq!(layout.extension_name, "_native");
    assert_eq!(layout.module_dir(), Path::new(""));
    assert_eq!(layout.generated_package_dir(), Path::new("_native"));
    let norm_src = root.join("src").normalize().unwrap().into_path_buf();
    assert_eq!(layout.python_dir(), Some(norm_src.as_path()));
    assert_eq!(
        layout.extension_install_location(true),
        InstallLocation::Archive
    );
    // Editable OUT_DIR includes: targets inside a listed package write to
    // `python_dir`, while targets under `<ext>/` or root go into the wheel.
    assert_eq!(
        layout.include_install_location(true, Path::new("my_pkg/gen.py")),
        InstallLocation::SourceTree(norm_src.as_path())
    );
    assert_eq!(
        layout.include_install_location(false, Path::new("my_pkg/gen.py")),
        InstallLocation::Archive
    );
    assert_eq!(
        layout.include_install_location(true, Path::new("_native/gen.py")),
        InstallLocation::Archive
    );
    assert_eq!(
        layout.include_install_location(true, Path::new("notice.txt")),
        InstallLocation::Archive
    );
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
        compat_layout.include_install_location(true, Path::new("foo/gen.py")),
        InstallLocation::Archive
    );
    assert_eq!(
        compat_layout.include_install_location(true, Path::new("pkg_a/gen.py")),
        InstallLocation::Archive
    );
    assert_eq!(
        compat_layout.extension_install_location(true),
        InstallLocation::Archive
    );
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
        ProjectLayout::resolve_from_pyproject(flat.path(), "_ext", Some(&flat_pyproject)).unwrap();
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
    let curdir_clash_err =
        ProjectLayout::resolve_from_pyproject(flat.path(), "helper", Some(&curdir_clash_pyproject))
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
    assert_eq!(
        nested_py_layout.extension_install_location(true),
        InstallLocation::Archive
    );

    // 4. Layout stays stable after multi-file stubs (even alongside `.DS_Store`
    //    or editor swap files) exist in `python_dir`; only the stub files are
    //    surfaced for packaging.
    let before_stubs =
        ProjectLayout::resolve_from_pyproject(root, "_native", Some(&pyproject)).unwrap();
    assert_eq!(
        before_stubs.extension_install_location(true),
        InstallLocation::Archive
    );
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
        ProjectLayout::resolve_from_pyproject(crate_with_script.path(), "my_crate", None).unwrap();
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
    // CFFI/UniFFI place their generated `<ext>/` package at wheel root for `top-level`.
    assert_eq!(layout.generated_package_dir(), Path::new("_native"));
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
    let err =
        ProjectLayout::resolve_from_pyproject(pure_top.path(), "_native", Some(&pp)).unwrap_err();
    assert!(
        err.to_string()
            .contains("extension-layout = \"top-level\" conflicts with existing Python package"),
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
        err.to_string()
            .contains("extension-layout = \"top-level\" conflicts with existing Python package"),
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
        ProjectLayout::resolve_from_pyproject(flat_top.path(), "_native", Some(&pp_flat)).unwrap();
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
    let src_only_layout =
        ProjectLayout::resolve_from_pyproject(src_only_top.path(), "_native", Some(&pp_src_only))
            .unwrap();
    assert_eq!(src_only_layout.placement, ExtensionPlacement::TopLevel);
    assert!(src_only_layout.python_package_dirs().is_empty());
    assert_eq!(src_only_layout.python_dir(), Some(norm_src_only.as_path()));

    // 1d. `top-level` errors: dotted `module-name` and `<ext>.py` clash (including `./<ext>.py`).
    let err = ProjectLayout::resolve_from_pyproject(pure_top.path(), "my_pkg._native", Some(&pp))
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
    assert_eq!(wrapped_layout.generated_package_dir(), Path::new("_native"));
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
    assert_eq!(
        single_in_pkg.generated_package_dir(),
        Path::new("my_pkg/my_pkg")
    );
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
        dotted_in_pkg.generated_package_dir(),
        Path::new("ns_pkg/sub/_native")
    );

    // `in-package` errors:
    // - single-segment when `<module_root>/` is missing
    let err =
        ProjectLayout::resolve_from_pyproject(in_pkg_dir.path(), "missing_pkg", Some(&pp_in_pkg))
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
        ProjectLayout::resolve_from_pyproject(wrapped_dir.path(), "nonexistent", Some(&pp_auto))
            .unwrap()
            .placement,
        ExtensionPlacement::Wrapped
    );
}

#[test]
fn stub_layout_maps_filters_and_finds_stale_files_across_placements() {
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
    assert_eq!(wrapped.stale_file(&wrapped_single), None);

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
    assert_eq!(in_pkg.stale_file(&in_pkg_single), None);

    let in_pkg_multi = in_pkg.layout_generated_files(multi());
    assert!(in_pkg_multi.contains_key(Path::new("my_pkg/_native/__init__.pyi")));
    assert!(in_pkg_multi.contains_key(Path::new("my_pkg/_native/sub.pyi")));
    assert_eq!(
        in_pkg.stale_file(&in_pkg_multi),
        Some(Path::new("my_pkg/_native.pyi"))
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
    assert_eq!(top_level.stale_file(&top_single), None);

    let top_multi = top_level.layout_generated_files(multi());
    assert!(top_multi.contains_key(Path::new("_native/__init__.pyi")));
    assert!(top_multi.contains_key(Path::new("_native/sub.pyi")));
    assert_eq!(
        top_level.stale_file(&top_multi),
        Some(Path::new("_native.pyi"))
    );

    // 4. discover_top_level_stubs is a no-op unless placement is TopLevel.
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("my_pkg")).unwrap();
    fs::write(tmp.path().join("my_pkg/_native.pyi"), "x: int\n").unwrap();
    fs::write(tmp.path().join("_native.pyi"), "x: int\n").unwrap();
    assert!(
        stubs::discover_top_level_stubs(
            tmp.path(),
            &ExtensionPlacement::InPackage(PathBuf::from("my_pkg")),
            "_native",
            &[],
        )
        .is_empty()
    );
    assert!(
        stubs::discover_top_level_stubs(tmp.path(), &ExtensionPlacement::Wrapped, "_native", &[])
            .is_empty()
    );
    assert_eq!(
        stubs::discover_top_level_stubs(tmp.path(), &ExtensionPlacement::TopLevel, "_native", &[]),
        vec![tmp.path().join("_native.pyi")]
    );
}

fn single_stub(content: &str) -> HashMap<PathBuf, String> {
    HashMap::from([(PathBuf::from("__init__.pyi"), content.to_string())])
}

fn marked_stub(content: &str) -> String {
    format!("# Generated by maturin. Do not edit.\n{content}")
}

fn multi_stubs(sub_name: &str) -> HashMap<PathBuf, String> {
    HashMap::from([
        (
            PathBuf::from("__init__.pyi"),
            "def f() -> int: ...\n".into(),
        ),
        (PathBuf::from(sub_name), "def g() -> int: ...\n".into()),
    ])
}

#[test]
fn write_stubs_cleans_up_when_switching_between_single_file_and_multi_file() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path();
    fs::create_dir_all(out.join("my_pkg")).unwrap();
    fs::write(out.join("my_pkg/__init__.py"), "X = 1\n").unwrap();

    let in_pkg = ProjectLayout::resolve_from_pyproject(out, "my_pkg._native", None).unwrap();

    // 1. Single-file stub written first.
    in_pkg.write_stubs(out, single_stub("a: int\n")).unwrap();
    assert!(out.join("my_pkg/_native.pyi").is_file());
    assert!(!out.join("my_pkg/_native").exists());

    // 2. Switch single-file -> multi-file: old `my_pkg/_native.pyi` is removed.
    in_pkg.write_stubs(out, multi_stubs("sub_a.pyi")).unwrap();
    assert!(!out.join("my_pkg/_native.pyi").exists());
    assert!(out.join("my_pkg/_native/__init__.pyi").is_file());
    assert!(out.join("my_pkg/_native/sub_a.pyi").is_file());

    // 3. Multi-file -> multi-file with different submodule: stale `sub_a.pyi` is removed.
    in_pkg.write_stubs(out, multi_stubs("sub_b.pyi")).unwrap();
    assert!(!out.join("my_pkg/_native/sub_a.pyi").exists());
    assert!(out.join("my_pkg/_native/sub_b.pyi").is_file());

    // 4. Switch multi-file -> single-file: old `my_pkg/_native/` dir is pruned once empty.
    in_pkg.write_stubs(out, single_stub("b: int\n")).unwrap();
    assert!(out.join("my_pkg/_native.pyi").is_file());
    assert!(!out.join("my_pkg/_native").exists());
    assert_eq!(
        fs::read_to_string(out.join("my_pkg/_native.pyi")).unwrap(),
        marked_stub("b: int\n")
    );
    assert_eq!(
        fs::read_to_string(out.join("my_pkg/__init__.py")).unwrap(),
        "X = 1\n"
    );

    // 5. TopLevel and Wrapped layouts also clean stale files cleanly.
    let top_dir = tempfile::tempdir().unwrap();
    let top_pyproject: PyProjectToml = toml::from_str(
        "[build-system]\nrequires = [\"maturin\"]\nbuild-backend = \"maturin\"\n\
         [tool.maturin]\nextension-layout = \"top-level\"\n",
    )
    .unwrap();
    let top_level =
        ProjectLayout::resolve_from_pyproject(top_dir.path(), "_native", Some(&top_pyproject))
            .unwrap();
    top_level
        .write_stubs(top_dir.path(), single_stub("a: int\n"))
        .unwrap();
    assert!(top_dir.path().join("_native.pyi").is_file());
    top_level
        .write_stubs(top_dir.path(), multi_stubs("sub.pyi"))
        .unwrap();
    assert!(!top_dir.path().join("_native.pyi").exists());
    assert!(top_dir.path().join("_native/sub.pyi").is_file());
    top_level
        .write_stubs(top_dir.path(), single_stub("b: int\n"))
        .unwrap();
    assert!(top_dir.path().join("_native.pyi").is_file());
    assert!(!top_dir.path().join("_native").exists());

    let wrapped_dir = tempfile::tempdir().unwrap();
    let wrapped = ProjectLayout::resolve_from_pyproject(wrapped_dir.path(), "pkg", None).unwrap();
    wrapped
        .write_stubs(wrapped_dir.path(), multi_stubs("old.pyi"))
        .unwrap();
    assert!(wrapped_dir.path().join("pkg/old.pyi").is_file());
    wrapped
        .write_stubs(wrapped_dir.path(), single_stub("c: int\n"))
        .unwrap();
    assert!(wrapped_dir.path().join("pkg/__init__.pyi").is_file());
    assert!(!wrapped_dir.path().join("pkg/old.pyi").exists());
}

#[test]
fn write_stubs_migrates_only_regenerated_paths_and_respects_removed_markers() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path();
    let dir = out.join("pkg/_native");
    fs::create_dir_all(&dir).unwrap();
    let layout = ProjectLayout::resolve_from_pyproject(out, "pkg._native", None).unwrap();
    let module = out.join("pkg/_native.pyi");
    let init = dir.join("__init__.pyi");
    let sub = dir.join("sub.pyi");

    // Neither legacy layout can be distinguished from handwritten stubs.
    fs::write(&init, "legacy: int\n").unwrap();
    fs::write(&module, "previous: int\n").unwrap();
    layout.write_stubs(out, single_stub("new: int\n")).unwrap();
    assert_eq!(fs::read_to_string(&init).unwrap(), "legacy: int\n");
    assert_eq!(
        fs::read_to_string(&module).unwrap(),
        marked_stub("new: int\n")
    );

    // Removing the header opts out of deletion when switching layouts.
    fs::write(&module, "new: int\n").unwrap();
    layout.write_stubs(out, multi_stubs("sub.pyi")).unwrap();
    assert_eq!(fs::read_to_string(&module).unwrap(), "new: int\n");
    assert_eq!(
        fs::read_to_string(&init).unwrap(),
        marked_stub("def f() -> int: ...\n")
    );

    // Clean up each marked file independently, including after a CRLF checkout.
    fs::write(&sub, marked_stub("old: int\n").replace('\n', "\r\n")).unwrap();
    fs::write(&init, "# Generated by maturin. Do not edit. (customized)\n").unwrap();
    layout.write_stubs(out, single_stub("last: int\n")).unwrap();
    assert!(!sub.exists());
    assert!(init.is_file());
}

#[test]
fn write_stubs_preserves_unrelated_files_inside_extension_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path();

    let ext_dir = out.join("my_pkg/_native");
    fs::create_dir_all(ext_dir.join("sub")).unwrap();
    fs::create_dir_all(ext_dir.join("empty_user_dir")).unwrap();
    fs::write(out.join("my_pkg/__init__.py"), "").unwrap();
    fs::write(ext_dir.join("helper.py"), "HELPER = 1\n").unwrap();
    fs::write(ext_dir.join("helper.pyi"), "HELPER: int\n").unwrap();
    fs::write(ext_dir.join("handwritten.rs"), "// keep\n").unwrap();

    let in_pkg = ProjectLayout::resolve_from_pyproject(out, "my_pkg._native", None).unwrap();

    // 1. First-time single-file stub generation must not touch unrelated files or dirs.
    in_pkg.write_stubs(out, single_stub("x: int\n")).unwrap();
    assert_eq!(
        fs::read_to_string(out.join("my_pkg/_native.pyi")).unwrap(),
        marked_stub("x: int\n")
    );
    assert_eq!(
        fs::read_to_string(ext_dir.join("helper.py")).unwrap(),
        "HELPER = 1\n"
    );
    assert_eq!(
        fs::read_to_string(ext_dir.join("helper.pyi")).unwrap(),
        "HELPER: int\n"
    );
    assert_eq!(
        fs::read_to_string(ext_dir.join("handwritten.rs")).unwrap(),
        "// keep\n"
    );
    assert!(ext_dir.join("empty_user_dir").is_dir());

    // 2. Repeated multi-file generation must preserve handwritten siblings.
    for _ in 0..2 {
        in_pkg
            .write_stubs(out, multi_stubs("sub/stale.pyi"))
            .unwrap();
        assert_eq!(
            fs::read_to_string(ext_dir.join("helper.pyi")).unwrap(),
            "HELPER: int\n"
        );
    }
    in_pkg.write_stubs(out, single_stub("y: int\n")).unwrap();
    assert!(!ext_dir.join("__init__.pyi").exists());
    assert!(!ext_dir.join("sub").exists());
    assert!(ext_dir.join("helper.pyi").is_file());
    assert!(ext_dir.join("helper.py").is_file());
    assert!(ext_dir.join("handwritten.rs").is_file());
    assert!(ext_dir.join("empty_user_dir").is_dir());

    // 3. Multi-file generation also preserves unrelated files inside `<pkg>/<ext>/`.
    in_pkg.write_stubs(out, multi_stubs("mod_a.pyi")).unwrap();
    assert!(!out.join("my_pkg/_native.pyi").exists());
    assert!(ext_dir.join("__init__.pyi").is_file());
    assert!(ext_dir.join("mod_a.pyi").is_file());
    assert!(ext_dir.join("helper.py").is_file());
    assert!(ext_dir.join("handwritten.rs").is_file());

    // 4. Wrapped layout also preserves handwritten stubs across runs.
    let wrapped_root = tempfile::tempdir().unwrap();
    let wrapped_dir = wrapped_root.path().join("wrapped_pkg");
    fs::create_dir_all(&wrapped_dir).unwrap();
    fs::write(wrapped_dir.join("py.typed"), "").unwrap();
    fs::write(wrapped_dir.join("notes.txt"), "keep\n").unwrap();
    fs::write(wrapped_dir.join("handwritten.pyi"), "HANDWRITTEN: int\n").unwrap();
    let wrapped =
        ProjectLayout::resolve_from_pyproject(wrapped_root.path(), "wrapped_pkg", None).unwrap();
    wrapped
        .write_stubs(wrapped_root.path(), multi_stubs("old.pyi"))
        .unwrap();
    assert!(wrapped_dir.join("__init__.pyi").is_file());
    assert!(wrapped_dir.join("handwritten.pyi").is_file());
    assert!(wrapped_dir.join("py.typed").is_file());
    assert!(wrapped_dir.join("notes.txt").is_file());

    wrapped
        .write_stubs(wrapped_root.path(), single_stub("z2: int\n"))
        .unwrap();
    assert!(!wrapped_dir.join("old.pyi").exists());
    assert!(wrapped_dir.join("handwritten.pyi").is_file());
    assert!(wrapped_dir.join("__init__.pyi").is_file());
    assert!(wrapped_dir.join("py.typed").is_file());
    assert!(wrapped_dir.join("notes.txt").is_file());
}

#[cfg(unix)]
#[test]
fn write_stubs_does_not_follow_symlinks_during_cleanup_or_write() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let outside = root.join("outside_stubs");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("handwritten.pyi"), "KEEP: int\n").unwrap();

    let py_dir = root.join("python");
    fs::create_dir_all(py_dir.join("my_pkg")).unwrap();
    fs::write(py_dir.join("my_pkg/__init__.py"), "").unwrap();
    symlink(&outside, py_dir.join("my_pkg/_native")).unwrap();

    let pyproject: PyProjectToml = toml::from_str(
        "[build-system]\nrequires = [\"maturin\"]\nbuild-backend = \"maturin\"\n\
         [tool.maturin]\npython-source = \"python\"\n",
    )
    .unwrap();
    let layout =
        ProjectLayout::resolve_from_pyproject(root, "my_pkg._native", Some(&pyproject)).unwrap();

    // 1. Symlinked `<ext>/` dir + single-file output: cleanup skips the symlink,
    //    leaves outside files untouched, and writes `my_pkg/_native.pyi`.
    layout
        .write_stubs(&py_dir, single_stub("x: int\n"))
        .unwrap();
    assert_eq!(
        fs::read_to_string(outside.join("handwritten.pyi")).unwrap(),
        "KEEP: int\n"
    );
    assert!(py_dir.join("my_pkg/_native").is_symlink());
    assert_eq!(
        fs::read_to_string(py_dir.join("my_pkg/_native.pyi")).unwrap(),
        marked_stub("x: int\n")
    );

    // 2. Symlinked `<ext>/` dir + multi-file output: refuses before deleting
    //    `my_pkg/_native.pyi` or writing through the symlink into `outside`.
    let err = layout
        .write_stubs(&py_dir, multi_stubs("sub.pyi"))
        .unwrap_err();
    assert!(
        err.to_string().contains("through symlink"),
        "unexpected error: {err}"
    );
    assert!(!outside.join("__init__.pyi").exists());
    assert!(!outside.join("sub.pyi").exists());
    assert_eq!(
        fs::read_to_string(outside.join("handwritten.pyi")).unwrap(),
        "KEEP: int\n"
    );
    assert_eq!(
        fs::read_to_string(py_dir.join("my_pkg/_native.pyi")).unwrap(),
        marked_stub("x: int\n")
    );

    // 3. Real `<ext>/` dir containing a symlinked `.pyi` file:
    //    multi-file output refuses to overwrite through the file symlink and
    //    leaves existing stale files untouched.
    fs::remove_file(py_dir.join("my_pkg/_native")).unwrap();
    fs::create_dir_all(py_dir.join("my_pkg/_native")).unwrap();
    symlink(
        outside.join("handwritten.pyi"),
        py_dir.join("my_pkg/_native/__init__.pyi"),
    )
    .unwrap();
    let err = layout
        .write_stubs(&py_dir, multi_stubs("sub.pyi"))
        .unwrap_err();
    assert!(
        err.to_string().contains("through symlink"),
        "unexpected error: {err}"
    );
    assert_eq!(
        fs::read_to_string(outside.join("handwritten.pyi")).unwrap(),
        "KEEP: int\n"
    );
    assert!(!py_dir.join("my_pkg/_native/sub.pyi").exists());
    assert!(py_dir.join("my_pkg/_native.pyi").is_file());

    // 4. Symlinked `<ext>.pyi` file (pointing to an existing file):
    //    - single-file output refuses to write through the symlink;
    //    - multi-file output does not delete the symlink during cleanup.
    fs::remove_dir_all(py_dir.join("my_pkg/_native")).unwrap();
    fs::remove_file(py_dir.join("my_pkg/_native.pyi")).unwrap();
    symlink(
        outside.join("handwritten.pyi"),
        py_dir.join("my_pkg/_native.pyi"),
    )
    .unwrap();
    let err = layout
        .write_stubs(&py_dir, single_stub("overwrite: int\n"))
        .unwrap_err();
    assert!(
        err.to_string().contains("through symlink"),
        "unexpected error: {err}"
    );
    assert_eq!(
        fs::read_to_string(outside.join("handwritten.pyi")).unwrap(),
        "KEEP: int\n"
    );
    layout.write_stubs(&py_dir, multi_stubs("sub.pyi")).unwrap();
    assert!(py_dir.join("my_pkg/_native.pyi").is_symlink());
    assert!(py_dir.join("my_pkg/_native/__init__.pyi").is_file());
    assert!(py_dir.join("my_pkg/_native/sub.pyi").is_file());

    // 5. Dangling `<ext>.pyi` symlink + single-file output: refuses without
    //    creating the dangling target or deleting existing multi-file stubs.
    fs::remove_file(py_dir.join("my_pkg/_native.pyi")).unwrap();
    let dangling_target = outside.join("dangling.pyi");
    symlink(&dangling_target, py_dir.join("my_pkg/_native.pyi")).unwrap();
    let err = layout
        .write_stubs(&py_dir, single_stub("dangling: int\n"))
        .unwrap_err();
    assert!(
        err.to_string().contains("through symlink"),
        "unexpected error: {err}"
    );
    assert!(!dangling_target.exists());
    assert!(py_dir.join("my_pkg/_native/__init__.pyi").is_file());
    assert!(py_dir.join("my_pkg/_native/sub.pyi").is_file());
}

#[test]
fn consecutive_write_stubs_preserves_configured_python_packages_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let pyproject: PyProjectToml = toml::from_str(
        r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[tool.maturin]
module-name = "_native"
extension-layout = "top-level"
python-source = "python"
python-packages = ["my_pkg", "_native"]
"#,
    )
    .unwrap();
    let py_dir = root.join("python");
    fs::create_dir_all(py_dir.join("my_pkg")).unwrap();
    fs::write(py_dir.join("my_pkg/__init__.py"), "").unwrap();
    fs::create_dir_all(py_dir.join("_native/sub")).unwrap();
    fs::write(py_dir.join("_native/__init__.pyi"), marked_stub("# old\n")).unwrap();
    fs::write(
        py_dir.join("_native/sub/old.pyi"),
        marked_stub("# old sub\n"),
    )
    .unwrap();

    // 1. Multi-file -> single-file removes stale `.pyi` files and empty
    //    subdirectories, but keeps the configured `_native/` directory.
    let l1 = ProjectLayout::resolve_from_pyproject(root, "_native", Some(&pyproject)).unwrap();
    l1.write_stubs(&py_dir, single_stub("a: int\n")).unwrap();
    assert!(py_dir.join("_native.pyi").is_file());
    assert!(py_dir.join("_native").is_dir());
    assert!(!py_dir.join("_native/__init__.pyi").exists());
    assert!(!py_dir.join("_native/sub").exists());

    // 2. Next invocation still resolves `python-packages = ["my_pkg", "_native"]`.
    let l2 = ProjectLayout::resolve_from_pyproject(root, "_native", Some(&pyproject)).unwrap();
    l2.write_stubs(&py_dir, single_stub("b: int\n")).unwrap();
    assert_eq!(
        fs::read_to_string(py_dir.join("_native.pyi")).unwrap(),
        marked_stub("b: int\n")
    );
    assert!(py_dir.join("_native").is_dir());

    // 3. Switching back to multi-file removes `_native.pyi` and writes into `_native/`.
    let l3 = ProjectLayout::resolve_from_pyproject(root, "_native", Some(&pyproject)).unwrap();
    l3.write_stubs(&py_dir, multi_stubs("sub2.pyi")).unwrap();
    assert!(!py_dir.join("_native.pyi").exists());
    assert!(py_dir.join("_native/__init__.pyi").is_file());
    assert!(py_dir.join("_native/sub2.pyi").is_file());

    // 4. Subsequent project resolution continues to succeed.
    ProjectLayout::resolve_from_pyproject(root, "_native", Some(&pyproject)).unwrap();
}

#[test]
fn consecutive_write_stubs_rejects_removing_configured_stub_file_before_cleanup() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let pyproject: PyProjectToml = toml::from_str(
        r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[tool.maturin]
module-name = "_native"
extension-layout = "top-level"
python-source = "python"
python-packages = ["my_pkg", "_native.pyi"]
"#,
    )
    .unwrap();
    let py_dir = root.join("python");
    fs::create_dir_all(py_dir.join("my_pkg")).unwrap();
    fs::write(py_dir.join("my_pkg/__init__.py"), "").unwrap();
    fs::write(py_dir.join("_native.pyi"), "old: int\n").unwrap();

    // 1. Single-file stub updates `_native.pyi` in place without conflict.
    let l1 = ProjectLayout::resolve_from_pyproject(root, "_native", Some(&pyproject)).unwrap();
    l1.write_stubs(&py_dir, single_stub("updated: int\n"))
        .unwrap();
    assert_eq!(
        fs::read_to_string(py_dir.join("_native.pyi")).unwrap(),
        marked_stub("updated: int\n")
    );

    // 2. Multi-file stubs would require deleting configured `_native.pyi`:
    //    must fail BEFORE any destructive cleanup or writes.
    let l2 = ProjectLayout::resolve_from_pyproject(root, "_native", Some(&pyproject)).unwrap();
    let err = l2.write_stubs(&py_dir, multi_stubs("sub.pyi")).unwrap_err();
    assert!(
        err.to_string().contains("python-packages"),
        "unexpected error: {err}"
    );
    assert_eq!(
        fs::read_to_string(py_dir.join("_native.pyi")).unwrap(),
        marked_stub("updated: int\n")
    );
    assert!(!py_dir.join("_native").exists());

    // 3. Project still resolves cleanly because `_native.pyi` was not deleted.
    let l3 = ProjectLayout::resolve_from_pyproject(root, "_native", Some(&pyproject)).unwrap();

    // 4. Writing to a separate output directory does not conflict with `python/_native.pyi`.
    let other_out = root.join("other-stubs");
    fs::create_dir_all(&other_out).unwrap();
    fs::write(other_out.join("_native.pyi"), marked_stub("copy: int\n")).unwrap();
    l3.write_stubs(&other_out, multi_stubs("sub.pyi")).unwrap();
    assert!(!other_out.join("_native.pyi").exists());
    assert!(other_out.join("_native/__init__.pyi").is_file());
    assert!(other_out.join("_native/sub.pyi").is_file());
    assert!(py_dir.join("_native.pyi").is_file());
}

#[test]
fn write_stubs_rejects_removing_deduplicated_normalized_configured_stub_file() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let pyproject: PyProjectToml = toml::from_str(
        r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[tool.maturin]
module-name = "my_pkg._native"
python-source = "python"
python-packages = ["missing/../my_pkg/_native.pyi"]
"#,
    )
    .unwrap();
    let py_dir = root.join("python");
    fs::create_dir_all(py_dir.join("my_pkg")).unwrap();
    fs::write(py_dir.join("my_pkg/__init__.py"), "").unwrap();
    fs::write(py_dir.join("my_pkg/_native.pyi"), marked_stub("old: int\n")).unwrap();

    // `missing/../my_pkg/_native.pyi` normalizes to `my_pkg/_native.pyi` and is
    // deduplicated out of `package_dirs()` by `my_pkg`, yet `pyproject.toml`
    // still requires it to exist on disk.
    let layout =
        ProjectLayout::resolve_from_pyproject(root, "my_pkg._native", Some(&pyproject)).unwrap();
    let err = layout
        .write_stubs(&py_dir, multi_stubs("sub.pyi"))
        .unwrap_err();
    assert!(
        err.to_string().contains("python-packages"),
        "unexpected error: {err}"
    );
    assert!(py_dir.join("my_pkg/_native.pyi").is_file());
    assert!(!py_dir.join("my_pkg/_native").exists());

    // Subsequent project resolution still succeeds.
    ProjectLayout::resolve_from_pyproject(root, "my_pkg._native", Some(&pyproject)).unwrap();
}

#[test]
fn write_stubs_does_not_overwrite_hard_linked_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let outside = root.join("outside.pyi");
    fs::write(&outside, "EXTERNAL: int\n").unwrap();

    let py_dir = root.join("python");
    fs::create_dir_all(py_dir.join("my_pkg/_native")).unwrap();
    fs::write(py_dir.join("my_pkg/__init__.py"), "").unwrap();
    fs::hard_link(&outside, py_dir.join("my_pkg/_native/sub.pyi")).unwrap();
    fs::hard_link(&outside, py_dir.join("my_pkg/_native.pyi")).unwrap();

    let pyproject: PyProjectToml = toml::from_str(
        "[build-system]\nrequires = [\"maturin\"]\nbuild-backend = \"maturin\"\n\
         [tool.maturin]\npython-source = \"python\"\n",
    )
    .unwrap();
    let layout =
        ProjectLayout::resolve_from_pyproject(root, "my_pkg._native", Some(&pyproject)).unwrap();

    // 1. Multi-file write replaces `my_pkg/_native/sub.pyi` atomically without
    //    modifying the hard-linked external file.
    layout.write_stubs(&py_dir, multi_stubs("sub.pyi")).unwrap();
    assert_eq!(fs::read_to_string(&outside).unwrap(), "EXTERNAL: int\n");
    assert_eq!(
        fs::read_to_string(py_dir.join("my_pkg/_native/sub.pyi")).unwrap(),
        marked_stub("def g() -> int: ...\n")
    );

    // 2. Single-file write replaces a hard-linked `my_pkg/_native.pyi` atomically
    //    without modifying the hard-linked external file.
    assert!(py_dir.join("my_pkg/_native.pyi").is_file());
    layout
        .write_stubs(&py_dir, single_stub("GENERATED: int\n"))
        .unwrap();
    assert_eq!(fs::read_to_string(&outside).unwrap(), "EXTERNAL: int\n");
    assert_eq!(
        fs::read_to_string(py_dir.join("my_pkg/_native.pyi")).unwrap(),
        marked_stub("GENERATED: int\n")
    );
}

#[test]
fn write_stubs_preserves_previous_stubs_when_write_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let py_dir = root.join("python");
    fs::create_dir_all(py_dir.join("my_pkg")).unwrap();
    fs::write(py_dir.join("my_pkg/__init__.py"), "").unwrap();
    fs::write(
        py_dir.join("my_pkg/_native.pyi"),
        marked_stub("WORKING: int\n"),
    )
    .unwrap();
    // An unrelated regular file named `_native` blocks creating `_native/` for multi-file stubs.
    fs::write(py_dir.join("my_pkg/_native"), "not a directory\n").unwrap();

    let pyproject: PyProjectToml = toml::from_str(
        "[build-system]\nrequires = [\"maturin\"]\nbuild-backend = \"maturin\"\n\
         [tool.maturin]\npython-source = \"python\"\n",
    )
    .unwrap();
    let layout =
        ProjectLayout::resolve_from_pyproject(root, "my_pkg._native", Some(&pyproject)).unwrap();

    let err = layout
        .write_stubs(&py_dir, multi_stubs("sub.pyi"))
        .unwrap_err();
    assert!(
        err.to_string().contains("_native"),
        "unexpected error: {err}"
    );
    // Previous working `_native.pyi` must remain untouched because writes run before cleanup.
    assert_eq!(
        fs::read_to_string(py_dir.join("my_pkg/_native.pyi")).unwrap(),
        marked_stub("WORKING: int\n")
    );
    assert_eq!(
        fs::read_to_string(py_dir.join("my_pkg/_native")).unwrap(),
        "not a directory\n"
    );
}

#[cfg(unix)]
#[test]
fn write_stubs_protects_unreadable_configured_stub_file() {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let pyproject: PyProjectToml = toml::from_str(
        r#"
[build-system]
requires = ["maturin"]
build-backend = "maturin"
[tool.maturin]
module-name = "_native"
extension-layout = "top-level"
python-source = "python"
python-packages = ["my_pkg", "_native.pyi"]
"#,
    )
    .unwrap();
    let py_dir = root.join("python");
    fs::create_dir_all(py_dir.join("my_pkg")).unwrap();
    fs::write(py_dir.join("my_pkg/__init__.py"), "").unwrap();
    let stub_path = py_dir.join("_native.pyi");
    fs::write(&stub_path, marked_stub("PROTECTED: int\n")).unwrap();
    fs::set_permissions(&stub_path, std::fs::Permissions::from_mode(0o000)).unwrap();

    let layout = ProjectLayout::resolve_from_pyproject(root, "_native", Some(&pyproject)).unwrap();
    let result = layout.write_stubs(&py_dir, multi_stubs("sub.pyi"));

    // Restore permissions before assertions so tempdir cleanup always succeeds.
    let _ = fs::set_permissions(&stub_path, std::fs::Permissions::from_mode(0o644));

    let err = result.unwrap_err();
    assert!(
        err.to_string().contains("python-packages"),
        "unexpected error: {err}"
    );
    assert!(stub_path.is_file());
    assert!(!py_dir.join("_native").exists());
    // Subsequent project resolution still succeeds.
    ProjectLayout::resolve_from_pyproject(root, "_native", Some(&pyproject)).unwrap();
}
