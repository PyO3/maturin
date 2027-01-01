use super::*;

#[test]
fn test_should_use_bin_shim_only_for_repair_with_external_libs() {
    assert!(should_use_bin_shim(AuditWheelMode::Repair, false, true));

    assert!(!should_use_bin_shim(AuditWheelMode::Warn, false, true));
    assert!(!should_use_bin_shim(AuditWheelMode::Check, false, true));
    assert!(!should_use_bin_shim(AuditWheelMode::Skip, false, true));
    assert!(!should_use_bin_shim(AuditWheelMode::Repair, true, true));
    assert!(!should_use_bin_shim(AuditWheelMode::Repair, false, false));
}

#[test]
fn combined_abi3_and_abi3t_wheel_tags_and_extension_filenames() {
    let tmp = tempfile::tempdir().unwrap();
    fs_err::write(
        tmp.path().join("Cargo.toml"),
        "[package]\nname = \"pyo3-abi3-and-abi3t\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let dummy_cdylib = tmp.path().join("libpyo3_abi3_and_abi3t.so");
    fs_err::write(&dummy_cdylib, b"").unwrap();
    let mut target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
    target.set_cross_compiling(false);

    let abi3t_variants = [
        StableAbi::from_abi3t_version(3, 15),
        StableAbi {
            kind: StableAbiKind::Abi3t,
            version: StableAbiVersion::CurrentPython,
        },
    ];

    for abi3t in abi3t_variants {
        let cases = [
            (
                StableAbi::from_abi3_version(3, 8),
                vec![linux_cpython(&target, 12, "", Some("x86_64-linux-gnu"))],
                vec!["cp38-abi3-linux_x86_64"],
                vec!["pyo3_abi3_and_abi3t/pyo3_abi3_and_abi3t.abi3.so"],
            ),
            (
                StableAbi::from_abi3_version(3, 8),
                vec![linux_cpython(&target, 14, "t", Some("x86_64-linux-gnu"))],
                vec!["cp314-cp314t-linux_x86_64"],
                vec!["pyo3_abi3_and_abi3t/pyo3_abi3_and_abi3t.cpython-314t-x86_64-linux-gnu.so"],
            ),
            (
                abi3t,
                vec![linux_cpython(&target, 15, "", Some("x86_64-linux-gnu"))],
                vec!["cp315-abi3.abi3t-linux_x86_64"],
                vec!["pyo3_abi3_and_abi3t/pyo3_abi3_and_abi3t.abi3t-x86_64-linux-gnu.so"],
            ),
            (
                abi3t,
                vec![linux_cpython(
                    &target,
                    15,
                    "t",
                    Some("x86_64-custom-linux-gnu"),
                )],
                vec!["cp315-abi3.abi3t-linux_x86_64"],
                vec!["pyo3_abi3_and_abi3t/pyo3_abi3_and_abi3t.abi3t-x86_64-custom-linux-gnu.so"],
            ),
            (
                abi3t,
                vec![linux_cpython(&target, 15, "t", None)],
                vec!["cp315-abi3.abi3t-linux_x86_64"],
                vec!["pyo3_abi3_and_abi3t/pyo3_abi3_and_abi3t.abi3t-x86_64-linux-gnu.so"],
            ),
            (
                abi3t,
                vec![
                    linux_cpython(&target, 14, "", Some("x86_64-linux-gnu")),
                    linux_cpython(&target, 15, "t", Some("x86_64-linux-gnu")),
                ],
                vec!["cp315-abi3.abi3t-linux_x86_64", "cp314-cp314-linux_x86_64"],
                vec![
                    "pyo3_abi3_and_abi3t/pyo3_abi3_and_abi3t.abi3t-x86_64-linux-gnu.so",
                    "pyo3_abi3_and_abi3t/pyo3_abi3_and_abi3t.cpython-314-x86_64-linux-gnu.so",
                ],
            ),
        ];

        for (selected_abi, interps, expected_tags, expected_so) in cases {
            let ctx =
                synthetic_pyo3_context(tmp.path(), target.clone(), Some(selected_abi), interps);
            let orchestrator = BuildOrchestrator::new(&ctx);
            let tags: Vec<String> = orchestrator
                .tags_from_bridge()
                .unwrap()
                .into_iter()
                .map(|t| t.to_string())
                .collect();
            assert_eq!(tags, expected_tags);

            let plan = orchestrator.plan_stable_abi_wheels(selected_abi);
            let make_audited = || {
                [AuditedArtifact {
                    artifact: BuildArtifact {
                        path: dummy_cdylib.clone(),
                        import_lib_path: None,
                        debuginfo_path: None,
                        linked_paths: Vec::new(),
                        thin_artifacts: Vec::new(),
                        staging: CargoOutputState::NotStaged,
                    },
                    external_libs: Vec::new(),
                    arch_requirements: HashMap::new(),
                }]
            };
            let platform_tags = [PlatformTag::Linux];
            let mut wheel_paths = Vec::new();
            if let Some((stable_interps, major, minor)) = plan.stable_abi {
                let mut audited = make_audited();
                let (wheel_path, _) = orchestrator
                    .write_pyo3_wheel_stable_abi(
                        selected_abi,
                        stable_interps.first().copied(),
                        major,
                        minor,
                        &mut audited,
                        &platform_tags,
                        &None,
                        &HashMap::new(),
                    )
                    .unwrap();
                wheel_paths.push(wheel_path);
            }
            for interp in plan.version_specific {
                let mut audited = make_audited();
                let (wheel_path, _) = orchestrator
                    .write_pyo3_wheel(interp, &mut audited, &platform_tags, &None, &HashMap::new())
                    .unwrap();
                wheel_paths.push(wheel_path);
            }
            let extensions: Vec<String> = wheel_paths
                .iter()
                .flat_map(|wheel_path| {
                    let archive =
                        zip::ZipArchive::new(fs_err::File::open(wheel_path).unwrap()).unwrap();
                    archive
                        .file_names()
                        .collect::<zip::result::ZipResult<Vec<_>>>()
                        .unwrap()
                        .into_iter()
                        .filter(|name| name.ends_with(".so"))
                        .map(|name| name.into_owned())
                        .collect::<Vec<_>>()
                })
                .collect();
            assert_eq!(extensions, expected_so);
        }
    }
}

#[test]
fn current_python_abi3_and_abi3t_tags_use_resolved_interpreter_version() {
    let tmp = tempfile::tempdir().unwrap();
    let mut target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
    target.set_cross_compiling(false);

    let abi3_current = StableAbi {
        kind: StableAbiKind::Abi3,
        version: StableAbiVersion::CurrentPython,
    };
    let ctx = synthetic_pyo3_context(
        tmp.path(),
        target.clone(),
        Some(abi3_current),
        vec![linux_cpython(&target, 12, "", Some("x86_64-linux-gnu"))],
    );
    let tags: Vec<String> = BuildOrchestrator::new(&ctx)
        .tags_from_bridge()
        .unwrap()
        .into_iter()
        .map(|t| t.to_string())
        .collect();
    assert_eq!(tags, ["cp312-abi3-linux_x86_64"]);

    let abi3t_current = StableAbi {
        kind: StableAbiKind::Abi3t,
        version: StableAbiVersion::CurrentPython,
    };
    let ctx = synthetic_pyo3_context(
        tmp.path(),
        target.clone(),
        Some(abi3t_current),
        vec![linux_cpython(&target, 15, "t", Some("x86_64-linux-gnu"))],
    );
    let tags: Vec<String> = BuildOrchestrator::new(&ctx)
        .tags_from_bridge()
        .unwrap()
        .into_iter()
        .map(|t| t.to_string())
        .collect();
    assert_eq!(tags, ["cp315-abi3.abi3t-linux_x86_64"]);
}

#[test]
fn validate_wheels_for_pypi_rejects_linux_platform_tag() {
    let tmp = tempfile::tempdir().unwrap();
    let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
    let mut ctx = synthetic_pyo3_context(tmp.path(), target, None, Vec::new());
    ctx.platform.pypi_validation = true;

    let bad_wheel = crate::BuiltWheel {
        path: tmp
            .path()
            .join("hello_world-0.1.0-py3-none-linux_x86_64.whl"),
        tag: crate::BuiltArtifactTag::Universal,
    };
    let err = BuildOrchestrator::new(&ctx)
        .validate_wheels_for_pypi(&[bad_wheel])
        .unwrap_err();
    assert!(
        err.to_string().contains("PyPI validation failed"),
        "unexpected error: {err}"
    );

    let good_wheel = crate::BuiltWheel {
        path: tmp
            .path()
            .join("hello_world-0.1.0-py3-none-manylinux_2_17_x86_64.whl"),
        tag: crate::BuiltArtifactTag::Universal,
    };
    BuildOrchestrator::new(&ctx)
        .validate_wheels_for_pypi(&[good_wheel])
        .unwrap();
}

#[test]
fn mixed_project_wheel_include_exclude_and_out_dir_files() {
    use crate::{CargoToml, PyProjectToml, WheelTag};
    use std::collections::BTreeSet;
    use std::io::Read as _;

    let tmp = tempfile::tempdir().unwrap();
    let dummy_cdylib = tmp.path().join("libext.so");
    fs_err::write(&dummy_cdylib, b"").unwrap();
    let out_dir = tmp.path().join("out_dir");
    fs_err::create_dir_all(&out_dir).unwrap();
    fs_err::write(out_dir.join("generated_info.txt"), b"hello from build.rs").unwrap();

    let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
    let interp = linux_cpython(&target, 12, "", Some("x86_64-linux-gnu"));
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));

    let cases: &[(&str, &[&str], &str)] = &[
        (
            "test-crates/pyo3-mixed-include-exclude",
            &[
                "README.md",
                "pyo3_mixed_include_exclude-2.1.3.dist-info/METADATA",
                "pyo3_mixed_include_exclude-2.1.3.dist-info/RECORD",
                "pyo3_mixed_include_exclude-2.1.3.dist-info/WHEEL",
                "pyo3_mixed_include_exclude-2.1.3.dist-info/entry_points.txt",
                "pyo3_mixed_include_exclude/__init__.py",
                "pyo3_mixed_include_exclude/generated_info.txt",
                "pyo3_mixed_include_exclude/include_this_file",
                "pyo3_mixed_include_exclude/python_module/__init__.py",
                "pyo3_mixed_include_exclude/python_module/double.py",
            ],
            "pyo3_mixed_include_exclude/pyo3_mixed_include_exclude.cpython-312-x86_64-linux-gnu.so",
        ),
        (
            "test-crates/pyo3-mixed-py-subdir",
            &[
                "assets/extra_data.txt",
                "pyo3_mixed_py_subdir-2.1.3.dist-info/METADATA",
                "pyo3_mixed_py_subdir-2.1.3.dist-info/RECORD",
                "pyo3_mixed_py_subdir-2.1.3.dist-info/WHEEL",
                "pyo3_mixed_py_subdir-2.1.3.dist-info/entry_points.txt",
                "pyo3_mixed_py_subdir/__init__.py",
                "pyo3_mixed_py_subdir/python_module/__init__.py",
                "pyo3_mixed_py_subdir/python_module/double.py",
            ],
            "pyo3_mixed_py_subdir/_pyo3_mixed.cpython-312-x86_64-linux-gnu.so",
        ),
        (
            "test-crates/pyo3-mixed-top-level",
            &[
                "_pyo3_mixed_top_level.pyi",
                "pyo3_mixed_top_level-2.1.3.dist-info/METADATA",
                "pyo3_mixed_top_level-2.1.3.dist-info/RECORD",
                "pyo3_mixed_top_level-2.1.3.dist-info/WHEEL",
                "pyo3_mixed_top_level/__init__.py",
            ],
            "_pyo3_mixed_top_level.cpython-312-x86_64-linux-gnu.so",
        ),
    ];

    for (rel_pkg, expected_non_ext, expected_ext) in cases {
        let pkg_root = repo_root.join(rel_pkg);
        let pyproject_path = pkg_root.join("pyproject.toml");
        let pyproject = PyProjectToml::new(&pyproject_path).unwrap();
        let cargo_toml_path = pyproject
            .manifest_path()
            .map(|p| pkg_root.join(p))
            .unwrap_or_else(|| pkg_root.join("Cargo.toml"));
        let cargo_toml = CargoToml::from_path(&cargo_toml_path).unwrap();
        let crate_name = cargo_toml.package.name.clone();
        let module_name = pyproject
            .module_name()
            .or(cargo_toml.lib.as_ref().and_then(|l| l.name.as_deref()))
            .unwrap_or(&crate_name)
            .to_string();
        let layout =
            ProjectLayout::resolve_from_pyproject(&pkg_root, &module_name, Some(&pyproject))
                .unwrap();

        let raw_cargo_toml: toml::Value =
            toml::from_str(&fs_err::read_to_string(&cargo_toml_path).unwrap()).unwrap();
        let version: Version = raw_cargo_toml["package"]["version"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let mut metadata24 = Metadata24::new(crate_name.clone(), version);
        metadata24
            .merge_pyproject_toml(&pkg_root, &pyproject)
            .unwrap();

        let mut ctx = synthetic_pyo3_context(&pkg_root, target.clone(), None, vec![interp.clone()]);
        ctx.project.project_layout = layout;
        ctx.project.pyproject_toml_path = pyproject_path;
        ctx.project.pyproject_toml = Some(pyproject);
        ctx.project.metadata24 = metadata24;
        ctx.project.crate_name = crate_name.clone();
        ctx.project.module_name = module_name;
        ctx.project.manifest_path = cargo_toml_path;
        ctx.project.target_dir = tmp.path().join("target");
        ctx.artifact.out = tmp.path().join("wheels").join(&crate_name);

        let mut audited = [AuditedArtifact {
            artifact: BuildArtifact {
                path: dummy_cdylib.clone(),
                import_lib_path: None,
                debuginfo_path: None,
                linked_paths: Vec::new(),
                thin_artifacts: Vec::new(),
                staging: CargoOutputState::NotStaged,
            },
            external_libs: Vec::new(),
            arch_requirements: HashMap::new(),
        }];
        let out_dirs = HashMap::from([(crate_name, out_dir.clone())]);
        let tag = WheelTag::new(
            ["cp312".to_string()],
            ["cp312".to_string()],
            ["linux_x86_64".to_string()],
        );
        let wheel_path = BuildOrchestrator::new(&ctx)
            .write_wheel(
                &tag,
                &mut audited,
                Some(&interp),
                |td| Pyo3BindingGenerator::new_version_specific(&interp, td),
                &None,
                &out_dirs,
            )
            .unwrap();

        let mut wheel = zip::ZipArchive::new(fs_err::File::open(&wheel_path).unwrap()).unwrap();
        let file_names = wheel
            .file_names()
            .map(|n| n.unwrap().into_owned())
            .collect::<Vec<_>>();
        let record_name = file_names
            .iter()
            .find(|name| name.ends_with(".dist-info/RECORD"))
            .unwrap()
            .clone();
        let mut record_contents = String::new();
        wheel
            .by_name(&record_name)
            .unwrap()
            .read_to_string(&mut record_contents)
            .unwrap();
        assert!(
            !record_contents.contains('\\'),
            "{record_name} contains backslashes:\n{record_contents}"
        );

        assert!(
            file_names.iter().any(|name| name == expected_ext),
            "expected extension {expected_ext} in wheel for {rel_pkg}, got: {file_names:?}"
        );
        let actual: BTreeSet<String> = file_names
            .into_iter()
            .filter(|name| !name.ends_with(".so") && !name.ends_with(".pyc"))
            .collect();
        let expected: BTreeSet<String> =
            expected_non_ext.iter().copied().map(String::from).collect();
        assert_eq!(actual, expected, "mismatch for {rel_pkg}");
    }
}

#[test]
fn build_stable_abi_wheels_bails_on_empty_interpreters() {
    let tmp = tempfile::tempdir().unwrap();
    let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();

    let abi3_fixed = StableAbi::from_abi3_version(3, 9);
    let ctx = synthetic_pyo3_context(tmp.path(), target.clone(), Some(abi3_fixed), Vec::new());
    let err = BuildOrchestrator::new(&ctx)
        .build_stable_abi_wheels(&abi3_fixed, &None)
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("No Python interpreters found for abi3 build (minimum version >= 3.9)"),
        "unexpected error: {err:#}"
    );

    let abi3_current = StableAbi {
        kind: StableAbiKind::Abi3,
        version: StableAbiVersion::CurrentPython,
    };
    let ctx = synthetic_pyo3_context(tmp.path(), target, Some(abi3_current), Vec::new());
    let err = BuildOrchestrator::new(&ctx)
        .build_stable_abi_wheels(&abi3_current, &None)
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("No Python interpreters found for abi3 build."),
        "unexpected error: {err:#}"
    );
}

#[test]
fn excludes_sdist_filters_own_tarball_only() {
    use normpath::PathExt as _;

    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().normalize().unwrap().into_path_buf();
    let root = parent.join("demo");
    let dist_dir = root.join("dist");
    fs_err::create_dir_all(&dist_dir).unwrap();
    fs_err::write(root.join("Cargo.toml"), "").unwrap();

    let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
    let mut ctx = synthetic_pyo3_context(&root, target, None, Vec::new());

    let own_tarball = dist_dir.join("pyo3_abi3_and_abi3t-0.1.0.tar.gz");
    let other_tarball = dist_dir.join("other_pkg-0.1.0.tar.gz");
    let own_wheel = dist_dir.join("pyo3_abi3_and_abi3t-0.1.0-cp39-abi3-manylinux_2_17_x86_64.whl");
    let other_wheel = dist_dir.join("other_pkg-0.1.0-py3-none-any.whl");

    ctx.artifact.out = dist_dir.clone();
    let sdist_excludes = BuildOrchestrator::new(&ctx)
        .excludes(Format::Sdist)
        .unwrap();
    assert!(sdist_excludes.matched(&own_tarball, false).is_whitelist());
    assert!(!sdist_excludes.matched(&other_tarball, false).is_whitelist());
    assert!(sdist_excludes.matched(&own_wheel, false).is_whitelist());
    assert!(!sdist_excludes.matched(&other_wheel, false).is_whitelist());

    // Output directory equal to project root anchors at root, not subdirs
    ctx.artifact.out = root.clone();
    let root_excludes = BuildOrchestrator::new(&ctx)
        .excludes(Format::Sdist)
        .unwrap();
    assert!(
        root_excludes
            .matched(root.join("pyo3_abi3_and_abi3t-0.1.0.tar.gz"), false)
            .is_whitelist()
    );
    assert!(!root_excludes.matched(&own_tarball, false).is_whitelist());

    // Globset metacharacters including brackets, braces, and unclosed braces are literal
    for dir_name in ["dist[1]", "dist{a,b}", "dist{"] {
        let meta_dir = root.join(dir_name);
        fs_err::create_dir_all(&meta_dir).unwrap();
        ctx.artifact.out = meta_dir.clone();
        let meta_excludes = BuildOrchestrator::new(&ctx)
            .excludes(Format::Sdist)
            .unwrap();
        assert!(
            meta_excludes
                .matched(meta_dir.join("pyo3_abi3_and_abi3t-0.1.0.tar.gz"), false)
                .is_whitelist(),
            "expected literal match for `{dir_name}`"
        );
        assert!(
            !meta_excludes
                .matched(
                    root.join("dista").join("pyo3_abi3_and_abi3t-0.1.0.tar.gz"),
                    false
                )
                .is_whitelist(),
            "brace pattern must not expand for `{dir_name}`"
        );
    }

    // Symlinked out_dir with `..` resolves the symlink before `..` (e.g. `alias/..`)
    #[cfg(unix)]
    {
        let target_sub = root.join("distlink").join("sub");
        fs_err::create_dir_all(&target_sub).unwrap();
        let alias = parent.join("alias");
        std::os::unix::fs::symlink(&target_sub, &alias).unwrap();
        ctx.artifact.out = alias.join("..");
        let symlink_excludes = BuildOrchestrator::new(&ctx)
            .excludes(Format::Sdist)
            .unwrap();
        assert!(
            symlink_excludes
                .matched(
                    root.join("distlink")
                        .join("pyo3_abi3_and_abi3t-0.1.0.tar.gz"),
                    false
                )
                .is_whitelist()
        );
    }

    // Out-of-tree output directory (even with glob metacharacters) does not error
    let outside_tmp = tempfile::tempdir().unwrap();
    let outside_dir = outside_tmp.path().join("job[1]").join("dist{");
    fs_err::create_dir_all(&outside_dir).unwrap();
    ctx.artifact.out = outside_dir;
    let outside_excludes = BuildOrchestrator::new(&ctx)
        .excludes(Format::Sdist)
        .unwrap();
    assert!(!outside_excludes.matched(&own_tarball, false).is_whitelist());

    ctx.artifact.out = dist_dir;
    let wheel_excludes = BuildOrchestrator::new(&ctx)
        .excludes(Format::Wheel)
        .unwrap();
    assert!(!wheel_excludes.matched(&own_tarball, false).is_whitelist());
}

#[test]
fn extract_cdylib_and_bin_artifacts_error_on_empty_or_wrong_crate_type() {
    let dummy = BuildArtifact {
        path: PathBuf::from("/tmp/dummy"),
        import_lib_path: None,
        debuginfo_path: None,
        linked_paths: Vec::new(),
        thin_artifacts: Vec::new(),
        staging: CargoOutputState::NotStaged,
    };

    let err = extract_cdylib_artifact(&[]).unwrap_err();
    assert!(
        err.to_string()
            .contains("Cargo didn't build a cdylib. Did you miss crate-type = [\"cdylib\"]"),
        "unexpected error: {err:#}"
    );
    let only_bin = [HashMap::from([(CrateType::Bin, dummy.clone())])];
    let err = extract_cdylib_artifact(&only_bin).unwrap_err();
    assert!(
        err.to_string()
            .contains("Cargo didn't build a cdylib. Did you miss crate-type = [\"cdylib\"]"),
        "unexpected error: {err:#}"
    );

    let err = extract_bin_artifacts(Vec::new()).unwrap_err();
    assert!(
        err.to_string().contains("Cargo didn't build a binary"),
        "unexpected error: {err:#}"
    );
    let only_cdylib = vec![HashMap::from([(CrateType::CDyLib, dummy)])];
    let err = extract_bin_artifacts(only_cdylib).unwrap_err();
    assert!(
        err.to_string().contains("Cargo didn't build a binary"),
        "unexpected error: {err:#}"
    );
}
