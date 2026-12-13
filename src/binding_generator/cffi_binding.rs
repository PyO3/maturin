use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::rc::Rc;
use std::str;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::bail;
use fs_err as fs;
use tempfile::TempDir;
use tracing::debug;

use crate::BuildArtifact;
use crate::BuildContext;
use crate::PythonInterpreter;
use crate::archive_source::ArchiveSource;
use crate::archive_source::GeneratedSourceData;
use crate::binding_generator::ArtifactTarget;

use super::BindingGenerator;
use super::GeneratorOutput;

/// A generator for producing Cffi bindings.
pub struct CffiBindingGenerator<'a> {
    interpreter: &'a PythonInterpreter,
    tempdir: Rc<TempDir>,
}

impl<'a> CffiBindingGenerator<'a> {
    pub fn new(interpreter: &'a PythonInterpreter, tempdir: Rc<TempDir>) -> Result<Self> {
        Ok(Self {
            interpreter,
            tempdir,
        })
    }
}

impl<'a> BindingGenerator for CffiBindingGenerator<'a> {
    fn generate_bindings(
        &mut self,
        context: &BuildContext,
        _artifact: &BuildArtifact,
        _module: &Path,
    ) -> Result<GeneratorOutput> {
        let cffi_module_file_name = {
            let extension_name = &context.project.project_layout.extension_name;
            // https://cffi.readthedocs.io/en/stable/embedding.html#issues-about-using-the-so
            super::cdylib_filename(extension_name, context.project.target.target_os())
        };
        let base_path = context.project.artifact_dir();
        let artifact_target =
            ArtifactTarget::ExtensionModule(base_path.join(&cffi_module_file_name));

        let mut additional_files = HashMap::new();
        additional_files.insert(
            base_path.join("__init__.py"),
            ArchiveSource::Generated(GeneratedSourceData {
                data: cffi_init_file(&cffi_module_file_name).into(),
                path: None,
                executable: false,
            }),
        );

        let manifest_dir = context.project.manifest_path.parent().with_context(|| {
            format!(
                "Cargo.toml path `{}` has no parent directory",
                context.project.manifest_path.display()
            )
        })?;
        let declarations = generate_cffi_declarations(
            manifest_dir,
            &context.project.target_dir,
            self.interpreter.executable().with_context(|| {
                format!(
                    "cffi bindings need a runnable Python interpreter, but {} isn't runnable",
                    self.interpreter
                )
            })?,
            &self.tempdir,
        )?;
        additional_files.insert(
            base_path.join("ffi.py"),
            ArchiveSource::Generated(GeneratedSourceData {
                data: declarations.into(),
                path: None,
                executable: false,
            }),
        );

        Ok(GeneratorOutput {
            artifact_target,
            artifact_source_override: None,
            additional_files,
        })
    }
}

/// Glue code that exposes `lib`.
fn cffi_init_file(cffi_module_file_name: &str) -> String {
    format!(
        r#"__all__ = ["lib", "ffi"]

import os
from .ffi import ffi

lib = ffi.dlopen(os.path.join(os.path.dirname(__file__), '{cffi_module_file_name}'))
del os
"#
    )
}

/// Wraps some boilerplate around error handling when calling python
fn call_python<I, S>(python: &Path, args: I) -> Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    Command::new(python)
        .args(args)
        .output()
        .context(format!("Failed to run python at {python:?}"))
}

/// Checks if user has provided their own header at `target/header.h`, otherwise
/// we run cbindgen to generate one.
fn cffi_header(crate_dir: &Path, target_dir: &Path, tempdir: &TempDir) -> Result<PathBuf> {
    let maybe_header = target_dir.join("header.h");

    if maybe_header.is_file() {
        eprintln!("💼 Using the existing header at {}", maybe_header.display());
        Ok(maybe_header)
    } else {
        if crate_dir.join("cbindgen.toml").is_file() {
            eprintln!(
                "💼 Using the existing cbindgen.toml configuration.\n\
                 💼 Enforcing the following settings:\n   \
                 - language = \"C\" \n   \
                 - no_includes = true, sys_includes = []\n     \
                   (#include is not yet supported by CFFI)\n   \
                 - defines = [], include_guard = None, pragma_once = false, cpp_compat = false\n     \
                   (#define, #ifdef, etc. is not yet supported by CFFI)\n"
            );
        }

        let mut config = cbindgen::Config::from_root_or_default(crate_dir);
        config.language = cbindgen::Language::C;
        config.no_includes = true;
        config.sys_includes = Vec::new();
        config.defines = HashMap::new();
        config.include_guard = None;
        config.pragma_once = false;
        config.cpp_compat = false;

        let bindings = cbindgen::Builder::new()
            .with_config(config)
            .with_crate(crate_dir)
            .with_language(cbindgen::Language::C)
            .with_no_includes()
            .generate()
            .context("Failed to run cbindgen")?;

        let header = tempdir.as_ref().join("header.h");
        let mut raw = Vec::new();
        bindings.write(&mut raw);
        let raw = String::from_utf8(raw).context("cbindgen produced non-UTF-8 header")?;
        let cleaned = strip_c23_conditionals(&raw);
        fs::write(&header, cleaned)?;
        debug!("Generated header.h at {}", header.display());
        Ok(header)
    }
}

/// Strip `#if __STDC_VERSION__ >= 202311L` blocks emitted by `cbindgen` >= 0.29.4
/// for sized C enums, keeping the pre-C23 `#else` fallback branch so Python's
/// `cffi` (`pycparser`) can parse the header without a C preprocessor.
fn strip_c23_conditionals(header: &str) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Outside,
        InThen { nested: usize },
        InElse { nested: usize },
    }

    let mut state = State::Outside;
    let mut out = String::with_capacity(header.len());

    for line in header.lines() {
        let trimmed = line.trim();
        match state {
            State::Outside => {
                if trimmed == "#if __STDC_VERSION__ >= 202311L" {
                    state = State::InThen { nested: 0 };
                } else {
                    out.push_str(line);
                    out.push('\n');
                }
            }
            State::InThen { nested } => {
                if trimmed.starts_with("#if") {
                    state = State::InThen { nested: nested + 1 };
                } else if trimmed.starts_with("#endif") {
                    if nested == 0 {
                        state = State::Outside;
                    } else {
                        state = State::InThen { nested: nested - 1 };
                    }
                } else if nested == 0 && trimmed == "#else" {
                    state = State::InElse { nested: 0 };
                }
            }
            State::InElse { nested } => {
                if trimmed.starts_with("#if") {
                    state = State::InElse { nested: nested + 1 };
                    out.push_str(line);
                    out.push('\n');
                } else if trimmed.starts_with("#endif") {
                    if nested == 0 {
                        state = State::Outside;
                    } else {
                        state = State::InElse { nested: nested - 1 };
                        out.push_str(line);
                        out.push('\n');
                    }
                } else {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
    }

    out
}

/// Returns the content of what will become ffi.py by invoking cbindgen and cffi
///
/// Checks if user has provided their own header at `target/header.h`, otherwise
/// we run cbindgen to generate one. Installs cffi if it's missing and we're inside a virtualenv
///
/// We're using the cffi recompiler, which reads the header, translates them into instructions
/// how to load the shared library without the header and then writes those instructions to a
/// file called `ffi.py`. This `ffi.py` will expose an object called `ffi`. This object is used
/// in `__init__.py` to load the shared library into a module called `lib`.
fn generate_cffi_declarations(
    crate_dir: &Path,
    target_dir: &Path,
    python: &Path,
    tempdir: &TempDir,
) -> Result<String> {
    let header = cffi_header(crate_dir, target_dir, tempdir)?;

    let ffi_py = tempdir.as_ref().join("ffi.py");

    // Pass paths via sys.argv rather than string interpolation so quotes, backslashes,
    // or special characters in directory names cannot break or inject Python code.
    const CFFI_SCRIPT: &str = "\
import sys
import cffi
from cffi import recompiler

ffi = cffi.FFI()
with open(sys.argv[1]) as header:
    ffi.cdef(header.read())
recompiler.make_py_source(ffi, 'ffi', sys.argv[2])
";

    let cffi_args = [
        std::ffi::OsStr::new("-c"),
        std::ffi::OsStr::new(CFFI_SCRIPT),
        header.as_os_str(),
        ffi_py.as_os_str(),
    ];
    let output = call_python(python, cffi_args)?;
    let install_cffi = if !output.status.success() {
        // First, check whether the error was cffi not being installed
        let stderr = String::from_utf8_lossy(&output.stderr);
        let last_line = stderr.lines().last().unwrap_or("");
        if last_line == "ModuleNotFoundError: No module named 'cffi'" {
            // Then check whether we're running in a virtualenv.
            // We don't want to modify any global environment
            // https://stackoverflow.com/a/42580137/3549270
            let output = call_python(
                python,
                ["-c", "import sys\nprint(sys.base_prefix != sys.prefix)"],
            )?;

            match String::from_utf8_lossy(&output.stdout).trim() {
                "True" => true,
                "False" => false,
                _ => {
                    eprintln!(
                        "⚠️ Failed to determine whether python at {python:?} is running inside a virtualenv",
                    );
                    false
                }
            }
        } else {
            false
        }
    } else {
        false
    };

    // If there was success or an error that was not missing cffi, return here
    if !install_cffi {
        return handle_cffi_call_result(python, &ffi_py, &output);
    }

    eprintln!("⚠️ cffi not found. Trying to install it");
    // Call pip through python to don't do the wrong thing when python and pip
    // are coming from different environments
    let output = call_python(
        python,
        [
            "-m",
            "pip",
            "install",
            "--disable-pip-version-check",
            "cffi",
        ],
    )?;
    if !output.status.success() {
        bail!(
            "Installing cffi with `{python:?} -m pip install cffi` failed: {}\n--- Stdout:\n{}\n--- Stderr:\n{}\n---\nPlease install cffi yourself.",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    eprintln!("🎁 Installed cffi");

    // Try again
    let output = call_python(python, cffi_args)?;
    handle_cffi_call_result(python, &ffi_py, &output)
}

/// Extracted into a function because this is needed twice
fn handle_cffi_call_result(python: &Path, ffi_py: &Path, output: &Output) -> Result<String> {
    if !output.status.success() {
        bail!(
            "Failed to generate cffi declarations using {}: {}\n--- Stdout:\n{}\n--- Stderr:\n{}",
            python.display(),
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    } else {
        // Don't swallow warnings
        io::stderr().write_all(&output.stderr)?;

        let ffi_py_content = fs::read_to_string(ffi_py)?;
        Ok(ffi_py_content)
    }
}

#[cfg(test)]
mod tests {
    use super::{cffi_header, strip_c23_conditionals};
    use fs_err as fs;
    use std::path::Path;
    use tempfile::TempDir;

    #[test]
    fn cffi_header_finds_custom_header_in_workspace_target_dir() {
        let workspace = TempDir::new().unwrap();
        let crate_dir = workspace.path().join("crates/my-cffi");
        let target_dir = workspace.path().join("target");
        fs::create_dir_all(&crate_dir).unwrap();
        fs::create_dir_all(&target_dir).unwrap();
        let custom_header = target_dir.join("header.h");
        fs::write(&custom_header, "int add(int a, int b);\n").unwrap();

        let scratch = TempDir::new().unwrap();
        let found = cffi_header(&crate_dir, &target_dir, &scratch).unwrap();
        assert_eq!(found, custom_header);
    }

    #[test]
    fn strip_c23_conditionals_keeps_pre_c23_enum_fallback() {
        let input = "\
enum Foo
#if __STDC_VERSION__ >= 202311L
  : uint32_t
#endif // __STDC_VERSION__ >= 202311L
 {
  A = 1,
  B,
  C,
};
#if __STDC_VERSION__ >= 202311L
typedef enum Foo Foo;
#else
typedef uint32_t Foo;
#endif // __STDC_VERSION__ >= 202311L
";
        let expected = "\
enum Foo
 {
  A = 1,
  B,
  C,
};
typedef uint32_t Foo;
";
        assert_eq!(strip_c23_conditionals(input), expected);
    }

    #[test]
    fn cffi_header_strips_c23_conditionals_for_sized_enums() {
        let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("test-crates/cffi-pure");
        let empty_target = TempDir::new().unwrap();
        let scratch = TempDir::new().unwrap();
        let header_path = cffi_header(&crate_dir, empty_target.path(), &scratch).unwrap();
        let header = fs::read_to_string(&header_path).unwrap();
        assert!(
            !header.contains("#if"),
            "generated cffi header must not contain preprocessor #if directives:\n{header}"
        );
        assert!(
            header.contains("typedef uint32_t Foo;"),
            "expected pre-C23 enum typedef fallback in header:\n{header}"
        );
    }
}
