use crate::common::{
    BuildTargetDir, PreparedEnv, TestEnvKind, TestPackageCopy, VenvPipMode, check_installed,
    cleanup_case, has_uv, manifest_path_for_package, prepare_case_package, prepare_test_env,
};
use anyhow::Result;
use maturin::{CargoOptions, DevelopOptions, develop};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevelopBackend {
    Auto,
    Pip,
    Uv { install_uv_package: bool },
}

/// A table-driven `maturin develop` scenario.
///
/// The case id is used to derive isolated virtualenv and cargo target paths, so it should stay
/// stable and descriptive when possible.
#[derive(Clone, Copy)]
pub struct DevelopCase<'a> {
    /// Stable identifier used for derived test paths and failure messages.
    pub id: &'a str,
    /// Repo-relative path to the package under test.
    pub package: &'a str,
    /// Optional copied-workspace configuration for fixtures that generate files in-tree.
    pub package_copy: Option<TestPackageCopy<'a>>,
    /// Optional explicit bindings override passed to `maturin develop`.
    pub bindings: Option<&'a str>,
    /// The environment kind used for installation and verification.
    pub env_kind: TestEnvKind,
    /// How `maturin develop` installs the package: `Auto` lets maturin pick from the venv (a bare
    /// `uv venv` selects uv), `Pip` forces pip in a venv without `uv =` in `pyvenv.cfg`, and `Uv`
    /// passes `--uv`, optionally installing the `uv` package into the venv to cover `python -m uv`.
    pub backend: DevelopBackend,
    /// Extra Python packages that must be installed into the test environment first.
    pub prereq_packages: &'a [&'a str],
    /// Dependency groups passed to `maturin develop` as `--group` (e.g. `dev` or
    /// `<path-to-pyproject.toml>:<group>`).
    pub group: &'a [&'a str],
}

impl<'a> DevelopCase<'a> {
    pub fn auto(id: &'a str, package: &'a str) -> Self {
        Self {
            id,
            package,
            package_copy: None,
            bindings: None,
            env_kind: TestEnvKind::Venv,
            backend: DevelopBackend::Auto,
            prereq_packages: &[],
            group: &[],
        }
    }

    pub fn pip(id: &'a str, package: &'a str) -> Self {
        Self {
            backend: DevelopBackend::Pip,
            ..Self::auto(id, package)
        }
    }

    pub fn uv(id: &'a str, package: &'a str) -> Self {
        Self {
            backend: DevelopBackend::Uv {
                install_uv_package: false,
            },
            ..Self::auto(id, package)
        }
    }

    pub fn uv_in_venv(id: &'a str, package: &'a str) -> Self {
        Self {
            backend: DevelopBackend::Uv {
                install_uv_package: true,
            },
            prereq_packages: &["uv"],
            ..Self::auto(id, package)
        }
    }

    pub fn copied(mut self, copy: TestPackageCopy<'a>) -> Self {
        self.package_copy = Some(copy);
        self
    }

    pub fn prereqs(mut self, packages: &'a [&'a str]) -> Self {
        self.prereq_packages = packages;
        self
    }

    /// Pass explicit dependency groups to `maturin develop` as `--group` arguments.
    pub fn with_groups(mut self, groups: &'a [&'a str]) -> Self {
        self.group = groups;
        self
    }

    pub fn conda(mut self, major: usize, minor: usize) -> Self {
        self.env_kind = TestEnvKind::Conda { major, minor };
        self
    }
}

/// Creates a virtualenv and activates it, checks that the package isn't installed, uses
/// "maturin develop" to install it and checks it is working
pub fn test_develop(case: &DevelopCase<'_>) -> Result<()> {
    let package_path = prepare_case_package(case.id, case.package, case.package_copy)?;
    let package = package_path.as_path();
    let (uv, pip_mode) = match case.backend {
        DevelopBackend::Auto => (false, VenvPipMode::BareUv),
        DevelopBackend::Pip => (false, VenvPipMode::NonUvPip),
        DevelopBackend::Uv { .. } => (true, VenvPipMode::BareUv),
    };
    let supported_uv_platform = cfg!(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "windows"
    ));
    let fallback_uv_prereq: &[&str] = &["uv"];
    let prereq_packages = match case.backend {
        DevelopBackend::Uv {
            install_uv_package: true,
        } if !supported_uv_platform && has_uv() => &[][..],
        DevelopBackend::Uv {
            install_uv_package: false,
        } if !has_uv() && supported_uv_platform && case.prereq_packages.is_empty() => {
            fallback_uv_prereq
        }
        _ => case.prereq_packages,
    };
    let PreparedEnv {
        env_dir: venv_dir,
        python,
    } = prepare_test_env(case.id, case.env_kind, pip_mode, prereq_packages, None)?;

    // Ensure the test doesn't wrongly pass
    check_installed(package, &python).unwrap_err();

    if uv && !supported_uv_platform {
        assert!(has_uv(), "uv backend requires uv binary on this platform");
    }

    // Conda cases build against a different interpreter than everything else, which would
    // invalidate pyo3 build script fingerprints back and forth in a shared target dir.
    let target_dir = match case.env_kind {
        TestEnvKind::Venv => BuildTargetDir::shared(case.package),
        TestEnvKind::Conda { .. } => BuildTargetDir::isolated(case.id),
    };
    let fixture_lock = target_dir.lock()?;
    let develop_options = DevelopOptions {
        bindings: case
            .bindings
            .map(|binding| binding.parse().expect("valid bindings spelling")),
        release: false,
        pgo: false,
        strip: false,
        extras: Vec::new(),
        group: case.group.iter().map(|s| s.to_string()).collect(),
        skip_install: false,
        pip_path: None,
        cargo_options: CargoOptions {
            manifest_path: Some(manifest_path_for_package(package)),
            quiet: true,
            target_dir: Some(target_dir.path().to_path_buf()),
            ..Default::default()
        },
        uv,
        compression: Default::default(),
        generate_stubs: false,
    };
    develop(develop_options, &venv_dir)?;
    drop(fixture_lock);

    check_installed(package, &python)?;
    cleanup_case(case.id);
    Ok(())
}
