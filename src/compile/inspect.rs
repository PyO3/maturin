use anyhow::{Context, Result};
use fs_err::File;
use std::path::Path;
use tracing::instrument;

/// Checks that the native library contains a Python extension entrypoint and warns if it's missing.
///
/// `PyInit_<module name>` is the traditional entrypoint. Free-threaded stable ABI builds can
/// expose `PyModExport_<module name>` instead.
///
/// Currently the check is only run on linux, macOS and Windows
#[instrument(skip_all)]
pub fn warn_missing_py_init(artifact: &Path, module_name: &str) -> Result<()> {
    let py_init = format!("PyInit_{module_name}");
    let py_modexport = format!("PyModExport_{module_name}");
    let found = native_library_has_python_entrypoint(artifact, module_name)?;

    if !found {
        crate::ui::warning!(
            "⚠️  Warning: Couldn't find the symbol `{py_init}` or `{py_modexport}` in the native library. \
             Python will fail to import this module. \
             If you're using pyo3, check that `#[pymodule]` uses `{module_name}` as module name"
        )
    }

    Ok(())
}

fn native_library_has_python_entrypoint(artifact: &Path, module_name: &str) -> Result<bool> {
    let py_init = format!("PyInit_{module_name}");
    let py_modexport = format!("PyModExport_{module_name}");
    let fd = File::open(artifact)?;
    // SAFETY: The caller stages (moves or copies) the artifact into a
    // private directory before invoking this function, so no concurrent
    // process (e.g. cargo / rust-analyzer) can modify it while we have
    // it mapped.
    let mmap = unsafe { memmap2::Mmap::map(&fd).context("mmap failed")? };
    let found = match goblin::Object::parse(&mmap)? {
        goblin::Object::Elf(elf) => elf.dynsyms.iter().any(|dyn_sym| {
            elf.dynstrtab
                .get_at(dyn_sym.st_name)
                .is_some_and(|sym_name| {
                    is_python_entrypoint_symbol(sym_name, &py_init, &py_modexport)
                })
        }),
        goblin::Object::Mach(mach) => {
            match mach {
                goblin::mach::Mach::Binary(macho) => {
                    let mut found = false;
                    for sym in macho.exports()? {
                        let sym_name = sym.name;
                        let sym_name = sym_name.strip_prefix('_').unwrap_or(&sym_name);
                        if is_python_entrypoint_symbol(sym_name, &py_init, &py_modexport) {
                            found = true;
                            break;
                        }
                    }
                    if !found {
                        for sym in macho.symbols() {
                            let (sym_name, _) = sym?;
                            let sym_name = sym_name.strip_prefix('_').unwrap_or(sym_name);
                            if is_python_entrypoint_symbol(sym_name, &py_init, &py_modexport) {
                                found = true;
                                break;
                            }
                        }
                    }
                    found
                }
                goblin::mach::Mach::Fat(_) => {
                    // Ignore fat macho,
                    // we only generate them by combining thin binaries which is handled above
                    true
                }
            }
        }
        goblin::Object::PE(pe) => pe.exports.iter().any(|sym| {
            sym.name.is_some_and(|sym_name| {
                is_python_entrypoint_symbol(sym_name, &py_init, &py_modexport)
            })
        }),
        _ => {
            // Currently, only linux, macOS and Windows are implemented
            true
        }
    };

    Ok(found)
}

pub(super) fn is_python_entrypoint_symbol(
    sym_name: &str,
    py_init: &str,
    py_modexport: &str,
) -> bool {
    sym_name == py_init || sym_name == py_modexport
}
