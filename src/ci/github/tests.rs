use expect_test::expect_file;
use semver::Version;

use super::{generate_github, generate_github_from_cli, resolve_config};
use crate::ci::{GenerateCI, Platform};
use crate::pyproject_toml::{CIConfigOverrides, GitHubCIConfig, PlatformCIConfig, TargetCIConfig};
use crate::{BridgeModel, PyO3, StableAbi, bridge::PyO3Crate};

const PROJECT_NAME: &str = "example";

/// Strip the first 5 header lines and return the rest with a trailing newline
/// so the snapshot files are compatible with the `fix end of files` pre-commit hook.
fn strip_header(output: &str) -> String {
    let mut stripped = output.lines().skip(5).collect::<Vec<_>>().join("\n");
    stripped.push('\n');
    stripped
}

fn assert_snapshot(output: &str, snapshot: &str) {
    let conf = strip_header(output);
    match snapshot {
        "github_default.yml" => expect_file!["__snapshot__/github_default.yml"].assert_eq(&conf),
        "github_abi3.yml" => expect_file!["__snapshot__/github_abi3.yml"].assert_eq(&conf),
        "github_no_attestations.yml" => {
            expect_file!["__snapshot__/github_no_attestations.yml"].assert_eq(&conf)
        }
        "github_zig_pytest.yml" => {
            expect_file!["__snapshot__/github_zig_pytest.yml"].assert_eq(&conf)
        }
        "github_bin_no_binding.yml" => {
            expect_file!["__snapshot__/github_bin_no_binding.yml"].assert_eq(&conf)
        }
        "github_pyproject_simple_targets.yml" => {
            expect_file!["__snapshot__/github_pyproject_simple_targets.yml"].assert_eq(&conf)
        }
        "github_pyproject_detailed_targets.yml" => {
            expect_file!["__snapshot__/github_pyproject_detailed_targets.yml"].assert_eq(&conf)
        }
        "github_pyproject_extra_runner.yml" => {
            expect_file!["__snapshot__/github_pyproject_extra_runner.yml"].assert_eq(&conf)
        }
        "github_emscripten.yml" => {
            expect_file!["__snapshot__/github_emscripten.yml"].assert_eq(&conf);
        }
        _ => panic!("unknown snapshot: {snapshot}"),
    }
}

fn pyo3_bridge(stable_abi: Option<StableAbi>) -> BridgeModel {
    BridgeModel::PyO3(PyO3 {
        crate_name: PyO3Crate::PyO3,
        version: Version::new(0, 23, 0),
        stable_abi,
        metadata: None,
    })
}

fn target(arch: &str) -> TargetCIConfig {
    TargetCIConfig {
        arch: arch.to_string(),
        overrides: CIConfigOverrides::default(),
    }
}

fn render_with_config(
    cli: &GenerateCI,
    github_config: Option<&GitHubCIConfig>,
    bridge: &BridgeModel,
    sdist: bool,
) -> String {
    let resolved = resolve_config(cli, github_config, bridge).unwrap();
    generate_github(cli, &resolved, PROJECT_NAME, bridge, sdist, None).unwrap()
}

#[test]
fn test_generate_github() {
    let conf = generate_github_from_cli(
        &GenerateCI::default(),
        PROJECT_NAME,
        &pyo3_bridge(None),
        true,
    )
    .unwrap();
    assert_snapshot(&conf, "github_default.yml");
}

#[test]
fn test_generate_github_abi3() {
    let conf = generate_github_from_cli(
        &GenerateCI::default(),
        PROJECT_NAME,
        &pyo3_bridge(Some(StableAbi::from_abi3_version(3, 7))),
        false,
    )
    .unwrap();
    assert_snapshot(&conf, "github_abi3.yml");
}

#[test]
fn test_generate_github_no_attestations() {
    let cli = GenerateCI {
        skip_attestation: true,
        ..Default::default()
    };
    let conf = generate_github_from_cli(
        &cli,
        PROJECT_NAME,
        &pyo3_bridge(Some(StableAbi::from_abi3_version(3, 7))),
        false,
    )
    .unwrap();
    assert_snapshot(&conf, "github_no_attestations.yml");
}

#[test]
fn test_generate_github_zig_pytest() {
    let r#gen = GenerateCI {
        zig: true,
        pytest: true,
        ..Default::default()
    };
    let conf = generate_github_from_cli(&r#gen, PROJECT_NAME, &pyo3_bridge(None), true).unwrap();
    assert_snapshot(&conf, "github_zig_pytest.yml");
}

#[test]
fn test_generate_github_bin_no_binding() {
    let conf = generate_github_from_cli(
        &GenerateCI::default(),
        PROJECT_NAME,
        &BridgeModel::Bin(None),
        true,
    )
    .unwrap();
    assert_snapshot(&conf, "github_bin_no_binding.yml");
}

#[test]
fn test_generate_github_bin_skips_cli_emscripten() {
    let cli = GenerateCI {
        platforms: vec![Platform::Emscripten],
        ..Default::default()
    };
    let resolved = resolve_config(&cli, None, &BridgeModel::Bin(None)).unwrap();

    assert!(
        !resolved
            .platform_targets
            .contains_key(&Platform::Emscripten)
    );
}

#[test]
fn test_generate_emscripten() {
    let github_config = GitHubCIConfig {
        pytest: Some(false),
        zig: Some(false),
        skip_attestation: None,
        trusted_publishing: Some(true),
        publishing_environment: Some("release".to_string()),
        emscripten: Some(PlatformCIConfig {
            ..Default::default()
        }),
        ..Default::default()
    };

    let conf = render_with_config(
        &GenerateCI::default(),
        Some(&github_config),
        &pyo3_bridge(None),
        true,
    );
    assert_snapshot(&conf, "github_emscripten.yml");
}

#[test]
fn test_generate_github_pyproject_simple_targets() {
    let github_config = GitHubCIConfig {
        pytest: Some(false),
        zig: Some(false),
        skip_attestation: None,
        trusted_publishing: Some(true),
        publishing_environment: Some("release".to_string()),
        linux: Some(PlatformCIConfig {
            targets: Some(vec!["x86_64".to_string(), "aarch64".to_string()]),
            ..Default::default()
        }),
        macos: Some(PlatformCIConfig {
            targets: Some(vec!["aarch64".to_string()]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let conf = render_with_config(
        &GenerateCI::default(),
        Some(&github_config),
        &pyo3_bridge(None),
        true,
    );
    assert_snapshot(&conf, "github_pyproject_simple_targets.yml");
}

#[test]
fn test_generate_github_pyproject_detailed_targets() {
    let mut aarch64 = target("aarch64");
    aarch64.overrides.runner = Some("self-hosted-arm64".to_string());
    aarch64.overrides.manylinux = Some("2_17".to_string());
    aarch64.overrides.before_script_linux = Some("yum install -y openssl-devel".to_string());

    let github_config = GitHubCIConfig {
        pytest: None,
        zig: None,
        skip_attestation: None,
        linux: Some(PlatformCIConfig {
            overrides: CIConfigOverrides {
                runner: Some("ubuntu-22.04".to_string()),
                manylinux: Some("2_28".to_string()),
                ..Default::default()
            },
            target: Some(vec![target("x86_64"), aarch64]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let conf = render_with_config(
        &GenerateCI::default(),
        Some(&github_config),
        &pyo3_bridge(None),
        false,
    );
    assert_snapshot(&conf, "github_pyproject_detailed_targets.yml");
}

#[test]
fn test_generate_github_pyproject_cli_override() {
    let github_config = GitHubCIConfig {
        pytest: Some(true),
        zig: Some(true),
        skip_attestation: Some(true),
        linux: Some(PlatformCIConfig {
            targets: Some(vec!["x86_64".to_string()]),
            ..Default::default()
        }),
        macos: Some(PlatformCIConfig {
            targets: Some(vec!["aarch64".to_string()]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let cli = GenerateCI {
        platforms: vec![Platform::Windows],
        ..Default::default()
    };
    let bridge = BridgeModel::Bin(None);
    let resolved = resolve_config(&cli, Some(&github_config), &bridge).unwrap();

    assert!(resolved.platform_targets.contains_key(&Platform::Windows));
    assert!(!resolved.platform_targets.contains_key(&Platform::ManyLinux));
    assert!(!resolved.platform_targets.contains_key(&Platform::Macos));
    assert!(resolved.pytest);
    assert!(resolved.zig);
    assert!(resolved.skip_attestation);
}

#[test]
fn test_generate_github_pyproject_booleans_from_config() {
    let github_config = GitHubCIConfig {
        pytest: Some(true),
        zig: Some(true),
        skip_attestation: Some(true),
        ..Default::default()
    };

    let cli = GenerateCI::default();
    let bridge = BridgeModel::Bin(None);
    let resolved = resolve_config(&cli, Some(&github_config), &bridge).unwrap();

    assert!(resolved.pytest);
    assert!(resolved.zig);
    assert!(resolved.skip_attestation);
}

#[test]
fn test_generate_github_pyproject_cli_bool_override() {
    let github_config = GitHubCIConfig {
        pytest: Some(false),
        zig: Some(false),
        skip_attestation: Some(false),
        ..Default::default()
    };

    let cli = GenerateCI {
        pytest: true,
        zig: true,
        skip_attestation: true,
        ..Default::default()
    };
    let bridge = BridgeModel::Bin(None);
    let resolved = resolve_config(&cli, Some(&github_config), &bridge).unwrap();

    assert!(resolved.pytest);
    assert!(resolved.zig);
    assert!(resolved.skip_attestation);
}

#[test]
fn test_generate_github_pyproject_mutual_exclusion_error() {
    let github_config = GitHubCIConfig {
        linux: Some(PlatformCIConfig {
            targets: Some(vec!["x86_64".to_string()]),
            target: Some(vec![target("x86_64")]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let cli = GenerateCI::default();
    let bridge = BridgeModel::Bin(None);
    let result = resolve_config(&cli, Some(&github_config), &bridge);
    assert!(result.is_err());
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("mutually exclusive"),
        "Expected mutual exclusion error, got: {err_msg}"
    );
}

#[test]
fn test_generate_github_pyproject_platform_level_runner() {
    let github_config = GitHubCIConfig {
        linux: Some(PlatformCIConfig {
            overrides: CIConfigOverrides {
                runner: Some("self-hosted-linux".to_string()),
                ..Default::default()
            },
            targets: Some(vec!["x86_64".to_string(), "aarch64".to_string()]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let cli = GenerateCI::default();
    let bridge = BridgeModel::Bin(None);
    let resolved = resolve_config(&cli, Some(&github_config), &bridge).unwrap();
    let targets = &resolved.platform_targets[&Platform::ManyLinux];

    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0].runner, "self-hosted-linux");
    assert_eq!(targets[1].runner, "self-hosted-linux");
}

#[test]
fn test_generate_github_pyproject_uniform_manylinux() {
    let github_config = GitHubCIConfig {
        linux: Some(PlatformCIConfig {
            overrides: CIConfigOverrides {
                manylinux: Some("2_28".to_string()),
                ..Default::default()
            },
            targets: Some(vec!["x86_64".to_string(), "aarch64".to_string()]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let cli = GenerateCI::default();
    let bridge = pyo3_bridge(None);
    let resolved = resolve_config(&cli, Some(&github_config), &bridge).unwrap();
    let conf = generate_github(&cli, &resolved, PROJECT_NAME, &bridge, false, None).unwrap();

    assert!(conf.contains("          manylinux: 2_28\n"));
    assert!(!conf.contains("matrix.platform.manylinux"));
}

#[test]
fn test_generate_github_android() {
    let github_config = GitHubCIConfig {
        android: Some(PlatformCIConfig::default()),
        ..Default::default()
    };

    let conf = render_with_config(
        &GenerateCI::default(),
        Some(&github_config),
        &pyo3_bridge(None),
        false,
    );

    assert!(conf.contains("  android:\n"));
    assert!(conf.contains("runner: ubuntu-latest"));
    assert!(conf.contains("target: aarch64-linux-android"));
    assert!(conf.contains("target: x86_64-linux-android"));
    assert!(!conf.contains("actions/setup-python"));
    assert!(!conf.contains("--find-interpreter"));
    assert!(!conf.contains("manylinux:"));
}

#[test]
fn test_generate_github_android_bin() {
    let github_config = GitHubCIConfig {
        android: Some(PlatformCIConfig::default()),
        linux: Some(PlatformCIConfig::default()),
        ..Default::default()
    };

    let conf = render_with_config(
        &GenerateCI::default(),
        Some(&github_config),
        &BridgeModel::Bin(None),
        false,
    );

    assert!(conf.contains("  android:\n"));
    assert!(conf.contains("  linux:\n"));
}

#[test]
fn test_generate_github_trusted_publishing_no_environment() {
    let github_config = GitHubCIConfig {
        trusted_publishing: Some(true),
        ..Default::default()
    };

    let cli = GenerateCI::default();
    let bridge = pyo3_bridge(None);
    let resolved = resolve_config(&cli, Some(&github_config), &bridge).unwrap();
    assert!(resolved.trusted_publishing);
    assert!(resolved.publishing_environment.is_none());

    let conf = generate_github(&cli, &resolved, PROJECT_NAME, &bridge, true, None).unwrap();
    assert!(!conf.contains("environment:"));
    assert!(conf.contains("uv publish --trusted-publishing always 'wheels-*/*'"));
    assert!(!conf.contains("UV_PUBLISH_TOKEN"));
}

#[test]
fn test_generate_github_min_python_minor() {
    let cli = GenerateCI::default();
    let bridge = pyo3_bridge(None);
    let resolved = resolve_config(&cli, None, &bridge).unwrap();

    // Test with min_python_minor = 14
    let conf = generate_github(&cli, &resolved, PROJECT_NAME, &bridge, false, Some(14)).unwrap();
    assert!(conf.contains("python-version: \"3.14\""));
    // Since 14 <= 14, free-threaded remains 3.14t if it was abi3
    // But this bridge is NOT abi3, so no free-threaded wheels.

    let abi3_bridge = pyo3_bridge(Some(StableAbi::from_abi3_version(3, 7)));
    let conf_abi3 =
        generate_github(&cli, &resolved, PROJECT_NAME, &abi3_bridge, false, Some(15)).unwrap();
    assert!(conf_abi3.contains("python-version: \"3.15\""));
    assert!(conf_abi3.contains("python-version: \"3.15t\""));
    assert!(conf_abi3.contains("-i python3.15t"));
}

#[test]
fn test_generate_github_duplicate_arch_preserves_distinct_overrides() {
    let mut first = target("x86_64");
    first.overrides.manylinux = Some("2_17".to_string());
    let mut second = target("x86_64");
    second.overrides.manylinux = Some("2_28".to_string());

    let github_config = GitHubCIConfig {
        linux: Some(PlatformCIConfig {
            target: Some(vec![first, second]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let resolved = resolve_config(
        &GenerateCI::default(),
        Some(&github_config),
        &pyo3_bridge(None),
    )
    .unwrap();
    let targets = &resolved.platform_targets[&Platform::ManyLinux];
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0].manylinux.as_deref(), Some("2_17"));
    assert_eq!(targets[1].manylinux.as_deref(), Some("2_28"));
}

#[test]
fn test_generate_github_multiline_before_script_and_yaml_quoting() {
    let github_config = GitHubCIConfig {
        linux: Some(PlatformCIConfig {
            overrides: CIConfigOverrides {
                before_script_linux: Some("apt-get update\napt-get install -y foo".to_string()),
                args: Some("--config key: value".to_string()),
                ..Default::default()
            },
            targets: Some(vec!["x86_64".to_string()]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let conf = render_with_config(
        &GenerateCI::default(),
        Some(&github_config),
        &pyo3_bridge(None),
        false,
    );
    assert!(conf.contains(
        "before-script-linux: |-\n            apt-get update\n            apt-get install -y foo\n"
    ));
}

#[test]
fn test_generate_github_abi3_skips_free_threaded_on_emscripten_and_android() {
    let github_config = GitHubCIConfig {
        emscripten: Some(PlatformCIConfig::default()),
        android: Some(PlatformCIConfig::default()),
        ..Default::default()
    };
    let abi3_bridge = pyo3_bridge(Some(StableAbi::from_abi3_version(3, 9)));
    let conf = render_with_config(
        &GenerateCI::default(),
        Some(&github_config),
        &abi3_bridge,
        false,
    );
    assert!(!conf.contains("Build free-threaded wheels"));
}

#[test]
fn test_generate_emscripten_pytest_uses_hidden_emsdk_cache() {
    let github_config = GitHubCIConfig {
        pytest: Some(true),
        emscripten: Some(PlatformCIConfig::default()),
        ..Default::default()
    };

    let conf = render_with_config(
        &GenerateCI::default(),
        Some(&github_config),
        &pyo3_bridge(None),
        false,
    );

    assert!(conf.contains("actions-cache-folder: .emsdk-cache\n"));
    assert!(!conf.contains("actions-cache-folder: emsdk-cache\n"));
    assert!(conf.contains(
        "pip install example --no-index --no-deps --find-links dist --force-reinstall\n"
    ));
    assert!(conf.contains("pip install example pytest\n"));
    assert!(conf.contains("python -m pytest\n"));
}

#[test]
fn test_generate_github_duplicate_arch_disambiguates_artifact_names() {
    let mut first = target("x86_64");
    first.overrides.manylinux = Some("2_17".to_string());
    let mut second = target("x86_64");
    second.overrides.manylinux = Some("2_28".to_string());

    let github_config = GitHubCIConfig {
        linux: Some(PlatformCIConfig {
            target: Some(vec![first, second]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let conf = render_with_config(
        &GenerateCI::default(),
        Some(&github_config),
        &pyo3_bridge(None),
        false,
    );
    assert!(conf.contains("artifact_name: x86_64-1"));
    assert!(conf.contains("artifact_name: x86_64-2"));
    assert!(conf.contains("name: wheels-linux-${{ matrix.platform.artifact_name }}"));
}

#[test]
fn test_generate_github_quotes_numeric_toolchain_and_escapes_musllinux_chdir() {
    let github_config = GitHubCIConfig {
        musllinux: Some(PlatformCIConfig {
            overrides: CIConfigOverrides {
                rust_toolchain: Some("1.80".to_string()),
                args: Some("-- -C target-cpu=native".to_string()),
                ..Default::default()
            },
            targets: Some(vec!["x86_64".to_string()]),
            ..Default::default()
        }),
        pytest: Some(true),
        ..Default::default()
    };
    let cli = GenerateCI {
        manifest_path: Some(std::path::PathBuf::from("my project/Cargo.toml")),
        ..Default::default()
    };
    let abi3_bridge = pyo3_bridge(Some(StableAbi::from_abi3_version(3, 9)));
    let conf = render_with_config(&cli, Some(&github_config), &abi3_bridge, false);
    assert!(
        conf.contains("rust-toolchain: '1.80'"),
        "numeric rust-toolchain must be quoted:\n{conf}"
    );
    assert!(
        conf.contains("cd '\\''my project'\\'' && pytest"),
        "musllinux sh -c must escape inner single quotes:\n{conf}"
    );
    assert!(
        conf.contains("args: --release --out dist --manifest-path my project/Cargo.toml -i python3.14t -- -C target-cpu=native"),
        "free-threaded -i flag must precede user extra_args with --:\n{conf}"
    );
}

#[test]
fn test_workflow_header_rewrites_new_and_init_commands() {
    use super::render::workflow_header_from_args;

    let from_new = workflow_header_from_args(
        ["/usr/local/bin/maturin", "new", "my-proj"]
            .into_iter()
            .map(String::from),
    );
    assert!(from_new.contains("#    maturin generate-ci github\n"));
    assert!(!from_new.contains("maturin new"));

    let from_init = workflow_header_from_args(
        ["/usr/local/bin/maturin", "init", "--bindings", "pyo3"]
            .into_iter()
            .map(String::from),
    );
    assert!(from_init.contains("#    maturin generate-ci github\n"));
    assert!(!from_init.contains("maturin init"));

    let from_generate_ci = workflow_header_from_args(
        [
            "/usr/local/bin/maturin",
            "generate-ci",
            "github",
            "--pytest",
        ]
        .into_iter()
        .map(String::from),
    );
    assert!(from_generate_ci.contains("#    maturin generate-ci github --pytest\n"));
}

#[test]
fn test_generate_github_pyproject_extra_runner() {
    let mut riscv64 = target("riscv64gc-unknown-linux-gnu");
    riscv64.overrides.runner = Some("ubuntu-24.04-riscv".to_string());
    let github_config = GitHubCIConfig {
        linux: Some(PlatformCIConfig {
            extra_runner: Some(vec![riscv64]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let resolved = resolve_config(
        &GenerateCI::default(),
        Some(&github_config),
        &pyo3_bridge(None),
    )
    .unwrap();
    let targets = &resolved.platform_targets[&Platform::ManyLinux];
    let arches: Vec<_> = targets.iter().map(|t| t.target.as_str()).collect();
    // The default matrix is kept, with the extra runner target appended.
    let mut expected = Platform::ManyLinux.default_targets().to_vec();
    expected.push("riscv64gc-unknown-linux-gnu");
    assert_eq!(arches, expected);
    let last = targets.last().unwrap();
    assert_eq!(last.runner, "ubuntu-24.04-riscv");
    assert_eq!(last.manylinux.as_deref(), Some("auto"));
}

#[test]
fn test_generate_github_pyproject_extra_runner_with_targets() {
    let mut riscv64 = target("riscv64gc-unknown-linux-musl");
    riscv64.overrides.runner = Some("ubuntu-24.04-riscv".to_string());
    riscv64.overrides.manylinux = Some("auto".to_string());
    let github_config = GitHubCIConfig {
        musllinux: Some(PlatformCIConfig {
            targets: Some(vec!["x86_64".to_string()]),
            extra_runner: Some(vec![riscv64]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let resolved = resolve_config(
        &GenerateCI::default(),
        Some(&github_config),
        &pyo3_bridge(None),
    )
    .unwrap();
    let targets = &resolved.platform_targets[&Platform::Musllinux];
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0].target, "x86_64");
    assert_eq!(targets[0].manylinux.as_deref(), Some("musllinux_1_2"));
    assert_eq!(targets[1].target, "riscv64gc-unknown-linux-musl");
    assert_eq!(targets[1].runner, "ubuntu-24.04-riscv");
    assert_eq!(targets[1].manylinux.as_deref(), Some("auto"));
}

#[test]
fn test_generate_github_pyproject_extra_runner_keeps_platforms() {
    let extra = |arch: &str| PlatformCIConfig {
        extra_runner: Some(vec![target(arch)]),
        ..Default::default()
    };
    let platforms = |github_config: &GitHubCIConfig| {
        resolve_config(
            &GenerateCI::default(),
            Some(github_config),
            &pyo3_bridge(None),
        )
        .unwrap()
        .platform_targets
        .into_keys()
        .collect::<Vec<_>>()
    };

    // Only `extra-runner` tables: all default platforms are kept.
    let github_config = GitHubCIConfig {
        linux: Some(extra("riscv64gc-unknown-linux-gnu")),
        ..Default::default()
    };
    assert_eq!(platforms(&github_config), Platform::defaults());

    // An empty `extra-runner` list is a plain platform table.
    let github_config = GitHubCIConfig {
        linux: Some(PlatformCIConfig {
            extra_runner: Some(vec![]),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(platforms(&github_config), [Platform::ManyLinux]);

    // Other platform tables still select platforms; `extra-runner` adds one.
    let github_config = GitHubCIConfig {
        linux: Some(PlatformCIConfig::default()),
        android: Some(extra("armv7-linux-androideabi")),
        ..Default::default()
    };
    assert_eq!(
        platforms(&github_config),
        [Platform::ManyLinux, Platform::Android]
    );
}

#[test]
fn test_generate_github_extra_runner_native_pytest() {
    let mut riscv64 = target("riscv64");
    riscv64.overrides.runner = Some("ubuntu-24.04-riscv".to_string());
    let github_config = GitHubCIConfig {
        pytest: Some(true),
        linux: Some(PlatformCIConfig {
            // Without an explicit `runner`, the target is cross-compiled.
            extra_runner: Some(vec![riscv64.clone(), target("loongarch64")]),
            ..Default::default()
        }),
        musllinux: Some(PlatformCIConfig {
            extra_runner: Some(vec![riscv64]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let conf = render_with_config(
        &GenerateCI::default(),
        Some(&github_config),
        &pyo3_bridge(None),
        false,
    );
    assert_eq!(conf.matches("native: true").count(), 2);
    assert_eq!(
        conf.matches("if: ${{ !matrix.platform.native }}").count(),
        2
    );
    assert!(conf.contains(
        "if: ${{ startsWith(matrix.platform.target, 'x86_64') || matrix.platform.native }}"
    ));
    assert!(conf.contains(
        "if: ${{ !startsWith(matrix.platform.target, 'x86') && matrix.platform.target != 'ppc64' && !matrix.platform.native }}"
    ));
    // musllinux QEMU step
    assert!(conf.contains(
        "if: ${{ !startsWith(matrix.platform.target, 'x86') && !matrix.platform.native }}"
    ));
}

#[test]
fn test_generate_github_pyproject_extra_runner_snapshot() {
    let on = |arch: &str, runner: &str| {
        let mut target = target(arch);
        target.overrides.runner = Some(runner.to_string());
        target
    };
    let mut riscv64_musl = on("riscv64gc-unknown-linux-musl", "ubuntu-24.04-riscv");
    riscv64_musl.overrides.manylinux = Some("auto".to_string());
    let github_config = GitHubCIConfig {
        pytest: Some(true),
        // `[[target]]` plus `extra-runner`: a native riscv64 runner and a
        // cross-compiled target without a `runner`.
        linux: Some(PlatformCIConfig {
            target: Some(vec![target("x86_64"), target("aarch64")]),
            extra_runner: Some(vec![
                on("riscv64", "ubuntu-24.04-riscv"),
                target("loongarch64"),
            ]),
            ..Default::default()
        }),
        // `extra-runner` only tables add their platform.
        musllinux: Some(PlatformCIConfig {
            extra_runner: Some(vec![riscv64_musl]),
            ..Default::default()
        }),
        // Not native: macOS has no QEMU path.
        macos: Some(PlatformCIConfig {
            extra_runner: Some(vec![on("aarch64", "macos-15")]),
            ..Default::default()
        }),
        ..Default::default()
    };

    let conf = render_with_config(
        &GenerateCI::default(),
        Some(&github_config),
        &pyo3_bridge(None),
        false,
    );
    assert_snapshot(&conf, "github_pyproject_extra_runner.yml");
}
