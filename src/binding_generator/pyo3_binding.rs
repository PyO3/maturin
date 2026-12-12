use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use pyo3_introspection::{introspect_cdylib, module_stub_files};
use tempfile::TempDir;
use tracing::debug;

use crate::BuildArtifact;
use crate::BuildContext;
use crate::PythonInterpreter;
use crate::StableAbiKind;
use crate::Target;
use crate::archive_source::ArchiveSource;
use crate::archive_source::GeneratedSourceData;
use crate::binding_generator::ArtifactTarget;
use crate::project_layout::ProjectLayout;

use super::BindingGenerator;
use super::GeneratorOutput;

/// A generator for producing PyO3 bindings.
///
/// This struct is responsible for generating Python bindings for modules using PyO3.
/// The `binding_type` field determines whether the generated bindings use the stable PyO3 "abi3" interface,
/// which allows compatibility with multiple Python versions and allows targeting a specific python
/// interpreter.
pub struct Pyo3BindingGenerator<'a> {
    binding_type: BindingType<'a>,
    tempdir: Rc<TempDir>,
    #[cfg(test)]
    stub_files_override: Option<HashMap<PathBuf, String>>,
}

enum BindingType<'a> {
    StableAbi {
        kind: StableAbiKind,
        interpreter: Option<&'a PythonInterpreter>,
        min_version: (u8, u8),
    },
    VersionSpecific(&'a PythonInterpreter),
}

impl<'a> Pyo3BindingGenerator<'a> {
    pub fn new_stable_abi(
        kind: StableAbiKind,
        min_version: (u8, u8),
        interpreter: Option<&'a PythonInterpreter>,
        tempdir: Rc<TempDir>,
    ) -> Self {
        Self {
            binding_type: BindingType::StableAbi {
                kind,
                interpreter,
                min_version,
            },
            tempdir,
            #[cfg(test)]
            stub_files_override: None,
        }
    }

    pub fn new_version_specific(interpreter: &'a PythonInterpreter, tempdir: Rc<TempDir>) -> Self {
        Self {
            binding_type: BindingType::VersionSpecific(interpreter),
            tempdir,
            #[cfg(test)]
            stub_files_override: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_stub_files(mut self, stub_files: HashMap<PathBuf, String>) -> Self {
        self.stub_files_override = Some(stub_files);
        self
    }
}

fn ext_suffix(
    target: &Target,
    interpreter: Option<&PythonInterpreter>,
    ext_name: &str,
    kind: StableAbiKind,
    min_version: (u8, u8),
) -> String {
    if !target.is_unix() {
        match interpreter {
            Some(interpreter) if interpreter.is_windows_debug() => {
                format!("{ext_name}_d.pyd")
            }
            // Apparently there is no tag for abi3 on windows
            _ => format!("{ext_name}.pyd"),
        }
    } else {
        let suffix = crate::python_interpreter::stable_abi_extension_suffix(
            target,
            kind,
            min_version,
            interpreter,
        );
        format!("{ext_name}{suffix}")
    }
}

/// Map raw introspected stub files (keyed relative to the extension package root)
/// onto their final wheel / output paths according to `project_layout`.
///
/// - For mixed Python/Rust projects: a single `__init__.pyi` is inlined as
///   `<module_dir>/<extension_name>.pyi`; multi-file stubs go under
///   `<module_dir>/<extension_name>/`.
/// - For pure Rust projects: stubs are placed directly under `<module_dir>/`.
pub fn layout_stub_files(
    project_layout: &ProjectLayout,
    mut stubs: HashMap<PathBuf, String>,
) -> HashMap<PathBuf, String> {
    let module_dir = project_layout.module_dir();
    let ext_name = &project_layout.extension_name;
    let mut laid_out = HashMap::with_capacity(stubs.len());
    if project_layout.is_mixed() {
        if stubs.len() == 1
            && let Some(init_stub_content) = stubs.remove(Path::new("__init__.pyi"))
        {
            laid_out.insert(
                module_dir.join(format!("{ext_name}.pyi")),
                init_stub_content,
            );
        } else {
            let output_dir = module_dir.join(ext_name);
            for (path, stub_content) in stubs {
                laid_out.insert(output_dir.join(path), stub_content);
            }
        }
    } else {
        for (path, stub_content) in stubs {
            laid_out.insert(module_dir.join(path), stub_content);
        }
    }
    laid_out
}

impl<'a> BindingGenerator for Pyo3BindingGenerator<'a> {
    fn generate_bindings(
        &mut self,
        context: &BuildContext,
        artifact: &BuildArtifact,
        module: &Path,
    ) -> Result<GeneratorOutput> {
        let ext_name = &context.project.project_layout.extension_name;
        let target = &context.project.target;

        let so_filename = match self.binding_type {
            BindingType::StableAbi {
                kind,
                interpreter,
                min_version,
            } => ext_suffix(target, interpreter, ext_name, kind, min_version),
            BindingType::VersionSpecific(interpreter) => interpreter.get_library_name(ext_name),
        };
        let artifact_target = ArtifactTarget::ExtensionModule(module.join(so_filename));

        let artifact_is_big_ar = target.is_aix() && artifact.path.extension() == Some("a".as_ref());

        let artifact_source_override = if artifact_is_big_ar {
            Some(unpack_big_archive(
                target,
                &artifact.path,
                self.tempdir.path(),
            )?)
        } else {
            None
        };

        let stubs_files = if context.artifact.generate_stubs {
            #[cfg(test)]
            let override_stubs = self.stub_files_override.take();
            #[cfg(not(test))]
            let override_stubs: Option<HashMap<PathBuf, String>> = None;

            if let Some(stubs) = override_stubs {
                Some(stubs)
            } else {
                let introspect_path = artifact_source_override
                    .as_deref()
                    .unwrap_or(&artifact.path);
                let module_introspection = introspect_cdylib(introspect_path, ext_name).context("Failed to introspect the built libraries to generate type stubs, have you enabled the \"experimental-inspect\" PyO3 Cargo feature?")?;
                crate::ui::status!("📖 Type stub extracted from the built binary");
                Some(module_stub_files(&module_introspection))
            }
        } else {
            None
        };

        let mut additional_files = HashMap::new();
        if !context.project.project_layout.is_mixed() {
            add_file(
                module.join("__init__.py"),
                format!(
                    r#"from .{ext_name} import *

__doc__ = {ext_name}.__doc__
if hasattr({ext_name}, "__all__"):
    __all__ = {ext_name}.__all__"#
                ),
                &mut additional_files,
            );
        }
        if let Some(stubs_files) = stubs_files {
            for (path, stub_content) in
                layout_stub_files(&context.project.project_layout, stubs_files)
            {
                add_file(path, stub_content, &mut additional_files);
            }
            if !context.project.project_layout.is_mixed() {
                add_file(
                    module.join("py.typed"),
                    String::new(),
                    &mut additional_files,
                );
            }
        }

        Ok(GeneratorOutput {
            artifact_target,
            artifact_source_override,
            additional_files,
        })
    }
}

// Extract the shared object from a AIX big library archive
fn unpack_big_archive(target: &Target, artifact: &Path, temp_dir_path: &Path) -> Result<PathBuf> {
    // Newer rust generates archived dylibs on AIX, as shared
    // libraries are typically archived on the platform.
    if target.cross_compiling() {
        bail!("can't unpack big archive format while cross_compiling")
    }
    debug!("Unpacking archive {}", artifact.display());
    let mut ar_command = Command::new("ar");
    ar_command
        .current_dir(temp_dir_path)
        .arg("-X64")
        .arg("x")
        .arg(artifact);
    let status = ar_command.status().context("Failed to run ar")?;
    if !status.success() {
        bail!(r#"ar finished with "{}": `{:?}`"#, status, ar_command,)
    }
    let so_path = artifact.with_extension("so");
    let so_name = so_path
        .file_name()
        .with_context(|| format!("Artifact path `{}` has no file name", artifact.display()))?;
    let unpacked_artifact = temp_dir_path.join(so_name);
    Ok(unpacked_artifact)
}

fn add_file(name: PathBuf, data: String, files: &mut HashMap<PathBuf, ArchiveSource>) {
    files.insert(
        name,
        ArchiveSource::Generated(GeneratedSourceData {
            data: data.into(),
            path: None,
            executable: false,
        }),
    );
}
