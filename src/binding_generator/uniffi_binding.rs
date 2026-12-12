use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::bail;
use fs_err as fs;
use normpath::PathExt as _;
use tracing::debug;

use crate::BuildArtifact;
use crate::BuildContext;
use crate::archive_source::ArchiveSource;
use crate::archive_source::FileSourceData;
use crate::archive_source::GeneratedSourceData;
use crate::binding_generator::ArtifactTarget;
use crate::target::Os;

use super::BindingGenerator;
use super::GeneratorOutput;

/// A generator for producing UniFFI bindings.
#[derive(Default)]
pub struct UniFfiBindingGenerator {}

impl BindingGenerator for UniFfiBindingGenerator {
    fn generate_bindings(
        &mut self,
        context: &BuildContext,
        artifact: &BuildArtifact,
        _module: &Path,
    ) -> Result<GeneratorOutput> {
        let base_path = context.project.project_layout.artifact_dir(true);

        let crate_dir = context.project.manifest_path.parent().with_context(|| {
            format!(
                "Manifest path `{}` has no parent directory",
                context.project.manifest_path.display()
            )
        })?;
        let UniFfiBindings {
            names: binding_names,
            cdylib,
            path: binding_dir,
        } = generate_uniffi_bindings(
            crate_dir,
            &context.project.cargo_metadata,
            &context.project.target_dir,
            &context.project.module_name,
            context.project.target.target_os(),
            &artifact.path,
        )?;
        let artifact_target = ArtifactTarget::ExtensionModule(base_path.join(cdylib));
        let mut additional_files = HashMap::new();

        let py_init = binding_names
            .iter()
            .map(|name| format!("from .{name} import *  # NOQA\n"))
            .collect::<Vec<String>>()
            .join("");
        additional_files.insert(
            base_path.join("__init__.py"),
            ArchiveSource::Generated(GeneratedSourceData {
                data: py_init.into(),
                path: None,
                executable: false,
            }),
        );

        for binding in binding_names {
            let filename = format!("{binding}.py");
            let source = FileSourceData {
                path: binding_dir.join(&filename),
                executable: false,
            };
            additional_files.insert(base_path.join(filename), ArchiveSource::File(source));
        }

        Ok(GeneratorOutput {
            artifact_target,
            artifact_source_override: None,
            additional_files,
        })
    }
}

/// uniffi.toml
#[derive(Debug, serde::Deserialize)]
struct UniFfiToml {
    #[serde(default)]
    bindings: HashMap<String, UniFfiBindingsConfig>,
}

/// `bindings` section of uniffi.toml
#[derive(Debug, serde::Deserialize)]
struct UniFfiBindingsConfig {
    cdylib_name: Option<String>,
    /// Maps external crate names to their Python package names.
    /// Bindings for these crates are provided by external packages
    /// and should not be included in the wheel.
    #[serde(default)]
    external_packages: HashMap<String, String>,
}

#[derive(Debug, Clone)]
struct UniFfiBindings {
    names: Vec<String>,
    cdylib: String,
    path: PathBuf,
}

fn uniffi_bindgen_command(
    crate_dir: &Path,
    cargo_metadata: &cargo_metadata::Metadata,
) -> Result<Command> {
    let manifest_path = crate_dir.join("Cargo.toml");
    let root_pkg = match cargo_metadata.root_package() {
        Some(pkg) => Some(pkg),
        None => cargo_metadata
            .workspace_packages()
            .into_iter()
            .find(|&p| p.manifest_path == manifest_path),
    };

    let uniffi_bindgen_target = root_pkg.and_then(|pkg| {
        pkg.targets
            .iter()
            .find(|&target| target.name == "uniffi-bindgen" && target.is_bin())
    });
    let uniffi_bindgen_workspace_target =
        cargo_metadata
            .workspace_packages()
            .into_iter()
            .find_map(|pkg| {
                pkg.targets
                    .iter()
                    .find(|&target| target.name == "uniffi-bindgen" && target.is_bin())
                    .map(|target| (pkg, target))
            });

    let command = if let Some(target) = uniffi_bindgen_target {
        let mut command = Command::new("cargo");
        command
            .args(["run", "--bin", "uniffi-bindgen", "--manifest-path"])
            .arg(&manifest_path)
            .current_dir(crate_dir)
            .env_remove("CARGO_BUILD_TARGET");
        if !target.required_features.is_empty() {
            let features = target.required_features.join(",");
            command.arg("--features").arg(features);
        }
        command
    } else if let Some((pkg, target)) = uniffi_bindgen_workspace_target {
        let mut command = Command::new("cargo");
        command
            .args(["run", "-p", pkg.name.as_str(), "--bin", "uniffi-bindgen"])
            .current_dir(&cargo_metadata.workspace_root)
            .env_remove("CARGO_BUILD_TARGET");
        if !target.required_features.is_empty() {
            let features = target.required_features.join(",");
            command.arg("--features").arg(features);
        }
        command
    } else {
        let mut command = Command::new("uniffi-bindgen");
        command.current_dir(crate_dir);
        command
    };
    Ok(command)
}

fn generate_uniffi_bindings(
    crate_dir: &Path,
    cargo_metadata: &cargo_metadata::Metadata,
    target_dir: &Path,
    module_name: &str,
    target_os: Os,
    artifact: &Path,
) -> Result<UniFfiBindings> {
    // `binding_dir` must use absolute path because we chdir to `crate_dir`
    // when running uniffi-bindgen. Clean any stale `.py` files from previous builds.
    let binding_dir = prepare_uniffi_binding_dir(target_dir, module_name)?;

    let (cdylib_name, external_package_names, config_file) = load_uniffi_config(crate_dir)?;
    let mut cmd = build_uniffi_generate_command(
        crate_dir,
        cargo_metadata,
        &binding_dir,
        config_file.as_deref(),
        artifact,
    )?;

    debug!("Running {:?}", cmd);
    let mut child = cmd.spawn().context(
        "Failed to run uniffi-bindgen, did you install it? Try `pip install uniffi-bindgen`",
    )?;
    let exit_status = child.wait().context("Failed to run uniffi-bindgen")?;
    if !exit_status.success() {
        bail!("Command {:?} failed", cmd);
    }

    let cdylib = resolve_uniffi_cdylib_name(cdylib_name.as_deref(), artifact, target_os)?;
    let py_bindings = collect_uniffi_py_bindings(&binding_dir, &external_package_names)?;

    if !external_package_names.is_empty() {
        debug!(
            "Excluding external UniFFI bindings: {:?}",
            external_package_names
        );
    }

    Ok(UniFfiBindings {
        names: py_bindings,
        cdylib,
        path: binding_dir,
    })
}

fn prepare_uniffi_binding_dir(target_dir: &Path, module_name: &str) -> Result<PathBuf> {
    let binding_dir = target_dir
        .normalize()?
        .join(env!("CARGO_PKG_NAME"))
        .join("uniffi")
        .join(module_name)
        .into_path_buf();
    if binding_dir.exists() {
        fs::remove_dir_all(&binding_dir)?;
    }
    fs::create_dir_all(&binding_dir)?;
    Ok(binding_dir)
}

fn load_uniffi_config(crate_dir: &Path) -> Result<(Option<String>, Vec<String>, Option<PathBuf>)> {
    let config_file = crate_dir.join("uniffi.toml");
    if !config_file.is_file() {
        return Ok((None, Vec::new(), None));
    }
    let uniffi_toml: UniFfiToml = toml::from_str(&fs::read_to_string(&config_file)?)?;
    let mut cdylib_name = None;
    let mut external_package_names = Vec::new();
    if let Some(py_config) = uniffi_toml.bindings.get("python") {
        cdylib_name = py_config.cdylib_name.clone();
        external_package_names = py_config.external_packages.keys().cloned().collect();
    }
    Ok((cdylib_name, external_package_names, Some(config_file)))
}

fn build_uniffi_generate_command(
    crate_dir: &Path,
    cargo_metadata: &cargo_metadata::Metadata,
    binding_dir: &Path,
    config_file: Option<&Path>,
    artifact: &Path,
) -> Result<Command> {
    let mut cmd = uniffi_bindgen_command(crate_dir, cargo_metadata)?;
    cmd.args([
        "generate",
        "--no-format",
        "--language",
        "python",
        "--out-dir",
    ]);
    cmd.arg(binding_dir);
    if let Some(config_file) = config_file {
        cmd.arg("--config");
        cmd.arg(config_file);
    }
    cmd.arg("--library");
    cmd.arg(artifact);
    Ok(cmd)
}

fn resolve_uniffi_cdylib_name(
    cdylib_name: Option<&str>,
    artifact: &Path,
    target_os: Os,
) -> Result<String> {
    match cdylib_name {
        Some(name) => Ok(super::cdylib_filename(name, target_os)),
        None => artifact
            .file_name()
            .and_then(|n| n.to_str())
            .with_context(|| {
                format!(
                    "Artifact path `{}` has no valid UTF-8 filename",
                    artifact.display()
                )
            })
            .map(ToString::to_string),
    }
}

fn collect_uniffi_py_bindings(
    binding_dir: &Path,
    external_package_names: &[String],
) -> Result<Vec<String>> {
    let mut py_bindings = Vec::new();
    for entry in fs::read_dir(binding_dir)? {
        let path = entry?.path();
        if path.extension().and_then(std::ffi::OsStr::to_str) != Some("py") {
            continue;
        }
        let Some(stem) = path.file_stem() else {
            continue;
        };
        let name = stem.to_string_lossy().into_owned();
        if !external_package_names.contains(&name) {
            py_bindings.push(name);
        }
    }
    py_bindings.sort();
    Ok(py_bindings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn virtual_workspace_metadata(
        workspace_root: &Path,
        packages: serde_json::Value,
        workspace_members: Vec<&str>,
    ) -> cargo_metadata::Metadata {
        serde_json::from_value(serde_json::json!({
            "packages": packages,
            "workspace_members": workspace_members,
            "workspace_default_members": [],
            "resolve": null,
            "target_directory": workspace_root.join("target"),
            "version": 1,
            "workspace_root": workspace_root,
            "metadata": null,
        }))
        .unwrap()
    }

    #[test]
    fn uniffi_external_packages_per_module_dir_library_mode_and_virtual_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path().join("target");
        fs::create_dir_all(&target_dir).unwrap();

        // 1. Per-module binding dir isolation & stale file cleanup (#2348)
        let dir_a = prepare_uniffi_binding_dir(&target_dir, "mod_a").unwrap();
        let dir_b = prepare_uniffi_binding_dir(&target_dir, "mod_b").unwrap();
        assert_ne!(dir_a, dir_b);
        assert!(dir_a.ends_with("uniffi/mod_a") || dir_a.ends_with(r"uniffi\mod_a"));
        fs::write(dir_a.join("stale.py"), "# stale\n").unwrap();
        fs::write(dir_b.join("keep.py"), "# keep\n").unwrap();
        let dir_a_clean = prepare_uniffi_binding_dir(&target_dir, "mod_a").unwrap();
        assert!(!dir_a_clean.join("stale.py").exists());
        assert!(dir_b.join("keep.py").exists());

        // 2. external_packages exclusion & cdylib name resolution (#3013, #2840)
        let crate_dir = tmp.path().join("my-uniffi");
        fs::create_dir_all(crate_dir.join("src")).unwrap();
        fs::write(crate_dir.join("src/math.udl"), "namespace math {};\n").unwrap();
        fs::write(
            crate_dir.join("uniffi.toml"),
            "[bindings.python]\ncdylib_name = \"custom_lib\"\n[bindings.python.external_packages]\next_crate = \"ext_pkg\"\n",
        )
        .unwrap();
        let (cdylib_name, external, cfg_path) = load_uniffi_config(&crate_dir).unwrap();
        assert_eq!(cdylib_name.as_deref(), Some("custom_lib"));
        assert_eq!(external, vec!["ext_crate"]);
        assert_eq!(cfg_path, Some(crate_dir.join("uniffi.toml")));

        fs::write(dir_a_clean.join("my_crate.py"), "").unwrap();
        fs::write(dir_a_clean.join("ext_crate.py"), "").unwrap();
        fs::write(dir_a_clean.join("ignored.txt"), "").unwrap();
        assert_eq!(
            collect_uniffi_py_bindings(&dir_a_clean, &external).unwrap(),
            vec!["my_crate"]
        );

        assert_eq!(
            resolve_uniffi_cdylib_name(Some("custom_lib"), Path::new("/t/libfoo.so"), Os::Linux)
                .unwrap(),
            "libcustom_lib.so"
        );
        assert_eq!(
            resolve_uniffi_cdylib_name(None, Path::new("/t/libfoo.so"), Os::Linux).unwrap(),
            "libfoo.so"
        );

        // 3. Always passes --library <artifact> + --config even when src/*.udl exists (#2840),
        //    and handles cargo_metadata.root_package() == None without panicking (#1797)
        let meta_no_bindgen = virtual_workspace_metadata(tmp.path(), serde_json::json!([]), vec![]);
        let artifact = target_dir.join("release/libmy_crate.so");
        let cmd = build_uniffi_generate_command(
            &crate_dir,
            &meta_no_bindgen,
            &dir_a_clean,
            cfg_path.as_deref(),
            &artifact,
        )
        .unwrap();
        assert_eq!(cmd.get_program(), "uniffi-bindgen");
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.windows(2)
                .any(|w| w == ["--library", &artifact.to_string_lossy()])
        );
        assert!(args.contains(&"--config".to_string()));
        assert!(!args.iter().any(|a| a.contains("math.udl")));

        // Sibling workspace member providing uniffi-bindgen with required-features (#1797)
        let bindgen_id = "path+file:///ws/bindgen#uniffi-bindgen@0.1.0";
        let meta_sibling = virtual_workspace_metadata(
            tmp.path(),
            serde_json::json!([{
                "name": "uniffi-bindgen",
                "version": "0.1.0",
                "id": bindgen_id,
                "dependencies": [],
                "targets": [{
                    "kind": ["bin"],
                    "crate_types": ["bin"],
                    "name": "uniffi-bindgen",
                    "required-features": ["cli"],
                    "src_path": tmp.path().join("bindgen/main.rs"),
                    "edition": "2021",
                    "doc": false,
                    "doctest": false,
                    "test": false,
                }],
                "features": {},
                "manifest_path": tmp.path().join("bindgen/Cargo.toml"),
            }]),
            vec![bindgen_id],
        );
        let cmd_sibling = uniffi_bindgen_command(&crate_dir, &meta_sibling).unwrap();
        assert_eq!(cmd_sibling.get_program(), "cargo");
        let sib_args: Vec<String> = cmd_sibling
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(sib_args.windows(2).any(|w| w == ["-p", "uniffi-bindgen"]));
        assert!(sib_args.windows(2).any(|w| w == ["--features", "cli"]));
    }
}
