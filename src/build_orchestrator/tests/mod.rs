mod layout;
mod wheel;

use super::{
    BuildOrchestrator, extract_bin_artifacts, extract_cdylib_artifact, should_use_bin_shim,
};
use crate::artifact::CargoOutputState;
use crate::auditwheel::AuditedArtifact;
use crate::binding_generator::Pyo3BindingGenerator;
use crate::bridge::{PyO3, PyO3Crate, StableAbi, StableAbiKind, StableAbiVersion};
use crate::pyproject_toml::Format;
use crate::python_interpreter::{InterpreterKind, TargetPythonAbi};
use crate::target::PlatformTag;
use crate::{
    ArtifactContext, AuditWheelMode, BridgeModel, BuildArtifact, BuildContext, CargoOptions,
    CompressionOptions, Metadata24, PlatformContext, ProjectContext, ProjectLayout, PythonContext,
    PythonInterpreter, Target,
};
use cargo_metadata::CrateType;
use pep440_rs::Version;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn empty_cargo_metadata(root: &Path) -> Arc<cargo_metadata::Metadata> {
    let json = serde_json::json!({
        "packages": [],
        "workspace_members": [],
        "workspace_default_members": [],
        "resolve": null,
        "target_directory": root.join("target"),
        "version": 1,
        "workspace_root": root,
        "metadata": null,
    });
    Arc::new(serde_json::from_value(json).unwrap())
}

pub(crate) fn synthetic_pyo3_context(
    root: &Path,
    target: Target,
    stable_abi: Option<StableAbi>,
    interpreters: Vec<PythonInterpreter>,
) -> BuildContext {
    let bridge = BridgeModel::PyO3(PyO3 {
        crate_name: PyO3Crate::PyO3,
        version: semver::Version::new(0, 29, 3),
        stable_abi,
        metadata: None,
    });
    let layout = ProjectLayout {
        project_root: root.to_path_buf(),
        extension_name: "pyo3_abi3_and_abi3t".to_string(),
        placement: crate::ExtensionPlacement::Wrapped,
        python: None,
        data: None,
    };
    BuildContext {
        project: ProjectContext {
            bridge,
            target,
            project_layout: layout,
            pyproject_toml_path: root.join("pyproject.toml"),
            pyproject_toml: None,
            metadata24: Metadata24::new("pyo3-abi3-and-abi3t".to_string(), Version::new([0, 1, 0])),
            crate_name: "pyo3-abi3-and-abi3t".to_string(),
            module_name: "pyo3_abi3_and_abi3t".to_string(),
            manifest_path: root.join("Cargo.toml"),
            target_dir: root.join("target"),
            cargo_metadata: empty_cargo_metadata(root),
            universal2: false,
            editable: false,
            cargo_options: CargoOptions::default(),
            conditional_features: Vec::new(),
            compile_targets: Vec::new(),
        },
        platform: PlatformContext {
            auditwheel: AuditWheelMode::Skip,
            #[cfg(feature = "zig")]
            zig: false,
            platform_tag: vec![PlatformTag::Linux],
            pypi_validation: false,
        },
        python: PythonContext {
            interpreter: interpreters,
            host_python: None,
        },
        artifact: ArtifactContext {
            out: root.join("dist"),
            strip: false,
            compression: CompressionOptions::default(),
            sbom: Default::default(),
            include_import_lib: false,
            include_debuginfo: false,
            pgo_command: None,
            generate_stubs: false,
            pre_existing_metadata_dir: None,
        },
    }
}

fn linux_cpython(
    target: &Target,
    minor: usize,
    abiflags: &str,
    soabi_platform: Option<&str>,
) -> PythonInterpreter {
    let mut interp = PythonInterpreter::from_config(
        TargetPythonAbi::lookup_one(target, InterpreterKind::CPython, (3, minor), abiflags)
            .unwrap(),
    );
    interp.soabi_platform = soabi_platform.map(str::to_string);
    interp
}

struct CffiStylePackageGenerator<'a> {
    interpreter: &'a PythonInterpreter,
}

impl crate::binding_generator::BindingGenerator for CffiStylePackageGenerator<'_> {
    fn generate_bindings(
        &mut self,
        context: &BuildContext,
        _artifact: &BuildArtifact,
        _module: &Path,
    ) -> anyhow::Result<crate::binding_generator::GeneratorOutput> {
        use crate::archive_source::{ArchiveSource, GeneratedSourceData};
        use crate::binding_generator::{ArtifactTarget, GeneratorOutput};

        let layout = &context.project.project_layout;
        let so_name = self.interpreter.get_library_name(&layout.extension_name);
        let base = context.project.artifact_dir();
        let mut additional_files = HashMap::new();
        for (name, data) in [
            ("__init__.py", "from .ffi import *\n"),
            ("ffi.py", "X = 1\n"),
        ] {
            additional_files.insert(
                base.join(name),
                ArchiveSource::Generated(GeneratedSourceData {
                    data: data.as_bytes().to_vec(),
                    path: None,
                    executable: false,
                }),
            );
        }
        Ok(GeneratorOutput::for_test(
            ArtifactTarget::ExtensionModule(base.join(so_name)),
            additional_files,
        ))
    }
}

fn sample_stub_files() -> HashMap<PathBuf, String> {
    HashMap::from([
        (
            PathBuf::from("__init__.pyi"),
            "def f() -> int: ...\n".into(),
        ),
        (PathBuf::from("sub.pyi"), "def g() -> int: ...\n".into()),
    ])
}

struct BuiltTestWheel {
    layout: ProjectLayout,
    wheel_path: PathBuf,
    names: std::collections::BTreeSet<String>,
}

impl BuiltTestWheel {
    fn layout(&self) -> &ProjectLayout {
        &self.layout
    }

    fn contains(&self, path: &str) -> bool {
        self.names.contains(path)
    }

    fn has_pth(&self) -> bool {
        self.names.iter().any(|name| name.ends_with(".pth"))
    }

    fn names(&self) -> &std::collections::BTreeSet<String> {
        &self.names
    }

    fn read(&self, path: &str) -> String {
        use std::io::Read as _;

        let mut archive =
            zip::ZipArchive::new(fs_err::File::open(&self.wheel_path).unwrap()).unwrap();
        let mut content = String::new();
        archive
            .by_name(path)
            .unwrap_or_else(|e| panic!("missing {path} in wheel {:?}: {e}", self.names))
            .read_to_string(&mut content)
            .unwrap();
        content
    }
}

struct WheelTestHarness {
    tmp: tempfile::TempDir,
    dummy_cdylib: PathBuf,
    out_dir: PathBuf,
    target: Target,
    interp: PythonInterpreter,
    tag: crate::WheelTag,
    build_counter: std::cell::Cell<usize>,
}

impl WheelTestHarness {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dummy_cdylib = tmp.path().join("lib_native.so");
        fs_err::write(&dummy_cdylib, b"\x7fELFdummy").unwrap();

        let out_dir = tmp.path().join("cargo_out_dir");
        fs_err::create_dir_all(&out_dir).unwrap();
        fs_err::write(out_dir.join("pkg_gen.py"), "PKG_GEN = 1\n").unwrap();
        fs_err::write(out_dir.join("native_gen.py"), "NATIVE_GEN = 1\n").unwrap();
        fs_err::write(out_dir.join("notice.txt"), "NOTICE\n").unwrap();

        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let interp = linux_cpython(&target, 12, "", Some("x86_64-linux-gnu"));
        let tag = crate::WheelTag::new(
            ["cp312".to_string()],
            ["cp312".to_string()],
            ["linux_x86_64".to_string()],
        );
        Self {
            tmp,
            dummy_cdylib,
            out_dir,
            target,
            interp,
            tag,
            build_counter: std::cell::Cell::new(0),
        }
    }

    fn project(&self, name: &str, maturin_toml: &str) -> TestProject<'_> {
        let root = self.tmp.path().join(name);
        fs_err::create_dir_all(&root).unwrap();
        let pyproject_path = root.join("pyproject.toml");
        let full_toml = format!(
            "[build-system]\nrequires = [\"maturin\"]\nbuild-backend = \"maturin\"\n\
             [project]\nname = \"demo-pkg\"\nversion = \"0.1.0\"\n\
             {maturin_toml}\n"
        );
        fs_err::write(&pyproject_path, full_toml).unwrap();
        TestProject {
            harness: self,
            root,
            pyproject_path,
        }
    }
}

struct TestProject<'a> {
    harness: &'a WheelTestHarness,
    root: PathBuf,
    pyproject_path: PathBuf,
}

impl TestProject<'_> {
    fn root(&self) -> &Path {
        &self.root
    }

    fn write(&self, rel: impl AsRef<Path>, content: impl AsRef<[u8]>) {
        let dest = self.root.join(rel);
        if let Some(parent) = dest.parent() {
            fs_err::create_dir_all(parent).unwrap();
        }
        fs_err::write(dest, content).unwrap();
    }

    fn resolve(&self, module_name: &str) -> ProjectLayout {
        let pyproject = crate::PyProjectToml::new(&self.pyproject_path).unwrap();
        ProjectLayout::resolve_from_pyproject(&self.root, module_name, Some(&pyproject)).unwrap()
    }

    fn run_build<F, G>(
        &self,
        module_name: &str,
        bridge: Option<BridgeModel>,
        editable: bool,
        generate_stubs: bool,
        make_generator: F,
    ) -> BuiltTestWheel
    where
        F: FnOnce(std::rc::Rc<tempfile::TempDir>) -> anyhow::Result<G>,
        G: crate::binding_generator::BindingGenerator,
    {
        let pyproject = crate::PyProjectToml::new(&self.pyproject_path).unwrap();
        let before =
            ProjectLayout::resolve_from_pyproject(&self.root, module_name, Some(&pyproject))
                .unwrap();

        let build_id = self.harness.build_counter.get();
        self.harness.build_counter.set(build_id + 1);

        let mut ctx = synthetic_pyo3_context(
            &self.root,
            self.harness.target.clone(),
            None,
            vec![self.harness.interp.clone()],
        );
        if let Some(bridge) = bridge {
            ctx.project.bridge = bridge;
        }
        ctx.project.project_layout = before.clone();
        ctx.project.pyproject_toml_path = self.pyproject_path.clone();
        ctx.project.pyproject_toml = Some(pyproject.clone());
        ctx.project.metadata24 = Metadata24::new("demo-pkg".to_string(), Version::new([0, 1, 0]));
        ctx.project.crate_name = "demo-pkg".to_string();
        ctx.project.module_name = module_name.to_string();
        ctx.project.editable = editable;
        ctx.project.target_dir = self.harness.tmp.path().join("target");
        ctx.artifact.out = self
            .harness
            .tmp
            .path()
            .join("wheels")
            .join(format!("build-{build_id}"));
        ctx.artifact.generate_stubs = generate_stubs;

        let mut audited = [AuditedArtifact {
            artifact: BuildArtifact {
                path: self.harness.dummy_cdylib.clone(),
                import_lib_path: None,
                debuginfo_path: None,
                linked_paths: Vec::new(),
                thin_artifacts: Vec::new(),
                staging: CargoOutputState::NotStaged,
            },
            external_libs: Vec::new(),
            arch_requirements: HashMap::new(),
        }];
        let out_dirs = HashMap::from([("demo-pkg".to_string(), self.harness.out_dir.clone())]);
        let wheel_path = BuildOrchestrator::new(&ctx)
            .write_wheel(
                &self.harness.tag,
                &mut audited,
                Some(&self.harness.interp),
                make_generator,
                &None,
                &out_dirs,
            )
            .unwrap();

        if editable {
            let after =
                ProjectLayout::resolve_from_pyproject(&self.root, module_name, Some(&pyproject))
                    .unwrap();
            assert_eq!(
                after,
                before,
                "editable build mutated resolved layout for {}",
                self.root.display()
            );
        }

        let wheel = zip::ZipArchive::new(fs_err::File::open(&wheel_path).unwrap()).unwrap();
        let names = wheel
            .file_names()
            .map(|n| n.unwrap().into_owned())
            .collect();
        BuiltTestWheel {
            layout: before,
            wheel_path,
            names,
        }
    }

    fn build(&self, module_name: &str) -> BuiltTestWheel {
        self.run_build(module_name, None, false, false, |td| {
            Ok(Pyo3BindingGenerator::new_version_specific(
                &self.harness.interp,
                td,
            ))
        })
    }

    fn build_with_stubs(
        &self,
        module_name: &str,
        stubs: HashMap<PathBuf, String>,
    ) -> BuiltTestWheel {
        self.run_build(module_name, None, false, true, |td| {
            Ok(
                Pyo3BindingGenerator::new_version_specific(&self.harness.interp, td)
                    .with_stub_files(stubs),
            )
        })
    }

    fn build_editable(&self, module_name: &str) -> BuiltTestWheel {
        self.run_build(module_name, None, true, false, |td| {
            Ok(Pyo3BindingGenerator::new_version_specific(
                &self.harness.interp,
                td,
            ))
        })
    }

    fn build_editable_with_stubs(
        &self,
        module_name: &str,
        stubs: HashMap<PathBuf, String>,
    ) -> BuiltTestWheel {
        self.run_build(module_name, None, true, true, |td| {
            Ok(
                Pyo3BindingGenerator::new_version_specific(&self.harness.interp, td)
                    .with_stub_files(stubs),
            )
        })
    }

    fn build_editable_cffi_style(&self, module_name: &str) -> BuiltTestWheel {
        self.run_build(module_name, Some(BridgeModel::Cffi), true, false, |_| {
            Ok(CffiStylePackageGenerator {
                interpreter: &self.harness.interp,
            })
        })
    }
}

fn write_disk_stubs(layout: &ProjectLayout, output_root: &Path) {
    for (rel, content) in layout
        .stub_layout()
        .layout_generated_files(sample_stub_files())
    {
        let dest = output_root.join(rel);
        fs_err::create_dir_all(dest.parent().unwrap()).unwrap();
        fs_err::write(dest, content).unwrap();
    }
}
