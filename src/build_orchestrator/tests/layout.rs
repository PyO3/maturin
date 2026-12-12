use super::*;

#[test]
fn top_level_extension_packages_pregenerated_multifile_stubs_in_wheel() {
    let h = WheelTestHarness::new();
    let project = h.project(
        "pregenerated_multifile_stubs",
        r#"
[tool.maturin]
python-source = "src"
python-packages = ["my_pkg"]
module-name = "_native"
"#,
    );
    project.write("src/my_pkg/__init__.py", "");
    project.write("src/_native/__init__.pyi", "def f() -> int: ...\n");
    project.write("src/_native/sub.pyi", "def g() -> int: ...\n");

    let wheel = project.build("_native");
    assert_eq!(wheel.layout().module_dir(), Path::new(""));
    assert!(wheel.contains("_native.cpython-312-x86_64-linux-gnu.so"));
    assert!(wheel.contains("_native/__init__.pyi"));
    assert!(wheel.contains("_native/sub.pyi"));
    assert!(wheel.contains("my_pkg/__init__.py"));
}

#[test]
fn editable_build_preserves_wrapped_pure_rust_layout() {
    let h = WheelTestHarness::new();
    let project = h.project(
        "wrapped_pure",
        r#"
[tool.maturin]
module-name = "_native"
include = [
{ path = "native_gen.py", from = "out-dir", to = "_native" },
{ path = "notice.txt", from = "out-dir", to = "" },
]
"#,
    );
    let wheel = project.build_editable_with_stubs("_native", sample_stub_files());
    assert_eq!(wheel.layout().placement, crate::ExtensionPlacement::Wrapped);
    assert!(wheel.contains("_native/__init__.py"));
    assert!(wheel.contains("_native/_native.cpython-312-x86_64-linux-gnu.so"));
    assert!(wheel.contains("_native/__init__.pyi"));
    assert!(wheel.contains("_native/sub.pyi"));
    assert!(wheel.contains("_native/py.typed"));
    assert!(wheel.contains("_native/native_gen.py"));
    assert!(wheel.contains("notice.txt"));

    // Standalone `maturin generate-stubs` writing to project_root also preserves Wrapped.
    wheel
        .layout()
        .write_stubs(project.root(), sample_stub_files())
        .unwrap();
    assert_eq!(&project.resolve("_native"), wheel.layout());
}

#[test]
fn editable_build_preserves_wrapped_with_python_packages_layout() {
    let h = WheelTestHarness::new();
    let project = h.project(
        "wrapped_compat",
        r#"
[tool.maturin]
python-packages = ["helpers"]
module-name = "_native"
include = [
{ path = "pkg_gen.py", from = "out-dir", to = "helpers" },
{ path = "native_gen.py", from = "out-dir", to = "_native" },
{ path = "notice.txt", from = "out-dir", to = "" },
]
"#,
    );
    project.write("helpers/__init__.py", "");
    // OUT_DIR includes targeting `_native/` must stay in the editable wheel archive and
    // not land on disk (which would flip the next resolve from Wrapped to InPackage).
    let wheel = project.build_editable_with_stubs("_native", sample_stub_files());
    assert_eq!(wheel.layout().placement, crate::ExtensionPlacement::Wrapped);
    assert!(!project.root().join("_native").exists());
    assert!(wheel.contains("_native/__init__.py"));
    assert!(wheel.contains("_native/native_gen.py"));
    assert!(wheel.contains("helpers/pkg_gen.py"));
}

#[test]
fn editable_build_preserves_in_package_layout() {
    let h = WheelTestHarness::new();
    let project = h.project(
        "in_package",
        r#"
[tool.maturin]
python-source = "src"
module-name = "my_pkg._native"
include = [
{ path = "pkg_gen.py", from = "out-dir", to = "my_pkg" },
{ path = "notice.txt", from = "out-dir", to = "" },
]
"#,
    );
    project.write("src/my_pkg/__init__.py", "");

    let expected = crate::ExtensionPlacement::InPackage(PathBuf::from("my_pkg"));
    let wheel = project.build_editable_with_stubs("my_pkg._native", sample_stub_files());
    assert_eq!(wheel.layout().placement, expected);
    assert!(
        project
            .root()
            .join("src/my_pkg/_native.cpython-312-x86_64-linux-gnu.so")
            .is_file()
    );
    assert!(
        project
            .root()
            .join("src/my_pkg/_native/__init__.pyi")
            .is_file()
    );
    assert!(project.root().join("src/my_pkg/_native/sub.pyi").is_file());
    assert!(project.root().join("src/my_pkg/pkg_gen.py").is_file());

    // CFFI/UniFFI-style generated package under `src/my_pkg/_native/` also preserves layout.
    let cffi_wheel = project.build_editable_cffi_style("my_pkg._native");
    assert_eq!(cffi_wheel.layout(), wheel.layout());
}

#[test]
fn editable_build_preserves_top_level_layout() {
    let h = WheelTestHarness::new();
    let project = h.project(
        "top_level",
        r#"
[tool.maturin]
python-source = "src"
python-packages = ["my_pkg"]
module-name = "_native"
include = [
{ path = "pkg_gen.py", from = "out-dir", to = "my_pkg" },
{ path = "native_gen.py", from = "out-dir", to = "_native" },
{ path = "notice.txt", from = "out-dir", to = "" },
]
"#,
    );
    project.write("src/my_pkg/__init__.py", "");

    let wheel = project.build_editable_with_stubs("_native", sample_stub_files());
    let before = wheel.layout();
    assert_eq!(before.placement, crate::ExtensionPlacement::TopLevel);
    assert!(project.root().join("src/my_pkg/pkg_gen.py").is_file());
    assert!(!project.root().join("src/_native").exists());
    assert!(wheel.contains("_native.cpython-312-x86_64-linux-gnu.so"));
    assert!(wheel.contains("_native/__init__.pyi"));
    assert!(wheel.contains("_native/sub.pyi"));
    assert!(wheel.contains("_native/native_gen.py"));
    assert!(wheel.contains("notice.txt"));

    // CFFI/UniFFI-style generated package stays in the wheel and preserves TopLevel.
    let cffi_wheel = project.build_editable_cffi_style("_native");
    assert!(!project.root().join("src/_native").exists());
    assert!(cffi_wheel.contains("_native/__init__.py"));
    assert!(cffi_wheel.contains("_native/ffi.py"));

    // Standalone `maturin generate-stubs -o src` writes multi-file stubs into `src/_native/`;
    // placement and package dirs stay identical while stubs are surfaced for wheel packaging,
    // and a subsequent editable build keeps that resolved layout unchanged.
    before
        .write_stubs(&project.root().join("src"), sample_stub_files())
        .unwrap();
    let after_disk_stubs = project.resolve("_native");
    assert_eq!(after_disk_stubs.placement, before.placement);
    assert_eq!(after_disk_stubs.python_dir(), before.python_dir());
    assert_eq!(
        after_disk_stubs.python_package_dirs(),
        before.python_package_dirs()
    );
    assert_eq!(after_disk_stubs.module_dir(), before.module_dir());
    assert_eq!(
        after_disk_stubs.extension_install_location(true),
        before.extension_install_location(true)
    );
    assert_eq!(after_disk_stubs.top_level_stubs().len(), 2);
    let second_editable = project.build_editable_with_stubs("_native", sample_stub_files());
    assert_eq!(second_editable.layout(), &after_disk_stubs);
}

#[test]
fn pure_rust_explicit_top_level_extension_builds_bare_wheel_and_editable_without_pth() {
    let h = WheelTestHarness::new();
    let project = h.project(
        "pure_rust_top_level",
        r#"
[tool.maturin]
module-name = "_native"
extension-layout = "top-level"
"#,
    );
    project.write("_native.pyi", "def f() -> int: ...\n");

    // 1. Editable build without auto stub generation: bare extension and hand-written
    //    `_native.pyi` both go into the editable wheel (no wrapper, no stray `.pth`).
    let editable_wheel = project.build_editable("_native");
    assert_eq!(
        editable_wheel.layout().placement,
        crate::ExtensionPlacement::TopLevel
    );
    assert!(editable_wheel.contains("_native.cpython-312-x86_64-linux-gnu.so"));
    assert!(editable_wheel.contains("_native.pyi"));
    assert!(!editable_wheel.contains("_native/__init__.py"));
    assert!(
        !editable_wheel.has_pth(),
        "pure-Rust top-level editable wheel must not write a .pth file: {:?}",
        editable_wheel.names()
    );

    // 2. Editable build with auto stub generation: generated stubs replace hand-written
    //    `_native.pyi` without duplicating entries or writing a `.pth`.
    let editable_gen_stubs_wheel =
        project.build_editable_with_stubs("_native", sample_stub_files());
    assert!(editable_gen_stubs_wheel.contains("_native.cpython-312-x86_64-linux-gnu.so"));
    assert!(editable_gen_stubs_wheel.contains("_native/__init__.pyi"));
    assert!(editable_gen_stubs_wheel.contains("_native/sub.pyi"));
    assert!(!editable_gen_stubs_wheel.contains("_native.pyi"));
    assert!(!editable_gen_stubs_wheel.has_pth());

    // 3. Non-editable wheel: bare extension + hand-written `_native.pyi`, no wrapper.
    let wheel = project.build("_native");
    assert!(wheel.contains("_native.cpython-312-x86_64-linux-gnu.so"));
    assert!(wheel.contains("_native.pyi"));
    assert!(!wheel.contains("_native/__init__.py"));
}

#[test]
fn explicit_top_level_with_python_source_and_no_packages_resolves_includes() {
    let h = WheelTestHarness::new();
    let project = h.project(
        "top_level_py_source_include",
        r#"
[tool.maturin]
module-name = "_native"
extension-layout = "top-level"
python-source = "python"
include = ["helper.py"]
"#,
    );
    project.write("python/helper.py", "X = 1\n");

    let wheel = project.build("_native");
    assert_eq!(
        wheel.layout().placement,
        crate::ExtensionPlacement::TopLevel
    );
    assert!(!wheel.layout().has_python_packages());
    assert!(wheel.layout().python_dir().is_some());
    assert!(wheel.contains("_native.cpython-312-x86_64-linux-gnu.so"));
    assert!(wheel.contains("helper.py"));
    assert!(!wheel.contains("_native/__init__.py"));
}

#[test]
fn top_level_listed_stub_dir_with_generate_stubs_replaces_preexisting_stubs() {
    let h = WheelTestHarness::new();
    let project = h.project(
        "top_level_listed_stubs_gen",
        r#"
[tool.maturin]
module-name = "_native"
extension-layout = "top-level"
python-source = "python"
python-packages = ["my_pkg", "_native"]
"#,
    );
    project.write("python/my_pkg/__init__.py", "PKG = 1\n");
    project.write("python/my_pkg/__init__.pyi", "PKG: int\n");
    project.write("python/_native/__init__.pyi", "# pre-existing stub\n");
    project.write("python/_native/stale.pyi", "# stale stub\n");
    project.write("python/_native/py.typed", "");

    // 1. With `--generate-stubs`: generated multi-file stubs replace pre-existing extension
    //    stubs without failing on duplicate files, while unrelated files are preserved.
    let gen_wheel = project.build_with_stubs("_native", sample_stub_files());
    assert_eq!(
        gen_wheel.layout().placement,
        crate::ExtensionPlacement::TopLevel
    );
    assert!(gen_wheel.contains("_native.cpython-312-x86_64-linux-gnu.so"));
    assert!(gen_wheel.contains("_native/__init__.pyi"));
    assert!(gen_wheel.contains("_native/sub.pyi"));
    assert!(!gen_wheel.contains("_native/stale.pyi"));
    assert!(gen_wheel.contains("_native/py.typed"));
    assert!(gen_wheel.contains("my_pkg/__init__.py"));
    assert!(gen_wheel.contains("my_pkg/__init__.pyi"));
    assert_eq!(
        gen_wheel.read("_native/__init__.pyi"),
        "def f() -> int: ...\n"
    );

    // 2. Without `--generate-stubs`: pre-existing listed stubs are packaged as-is.
    let regular_wheel = project.build("_native");
    assert!(regular_wheel.contains("_native/__init__.pyi"));
    assert!(regular_wheel.contains("_native/stale.pyi"));
    assert_eq!(
        regular_wheel.read("_native/__init__.pyi"),
        "# pre-existing stub\n"
    );
}
