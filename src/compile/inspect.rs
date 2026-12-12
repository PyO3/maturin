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

#[cfg(test)]
mod tests {
    use super::native_library_has_python_entrypoint;

    fn build_macho_arm64_symtab_only(symbol_name: &str) -> Vec<u8> {
        let mut strtab = vec![0u8];
        let strx = strtab.len() as u32;
        strtab.extend_from_slice(symbol_name.as_bytes());
        strtab.push(0);
        while strtab.len() % 4 != 0 {
            strtab.push(0);
        }

        // 32-byte mach_header_64 + 24-byte LC_SYMTAB + 16-byte nlist_64 + strtab
        let symoff = 32u32 + 24u32;
        let stroff = symoff + 16u32;
        let mut buf = Vec::new();

        // mach_header_64
        buf.extend_from_slice(&0xfeed_facfu32.to_le_bytes()); // MH_MAGIC_64
        buf.extend_from_slice(&0x0100_000cu32.to_le_bytes()); // CPU_TYPE_ARM64
        buf.extend_from_slice(&0u32.to_le_bytes()); // cpusubtype
        buf.extend_from_slice(&6u32.to_le_bytes()); // MH_DYLIB
        buf.extend_from_slice(&1u32.to_le_bytes()); // ncmds
        buf.extend_from_slice(&24u32.to_le_bytes()); // sizeofcmds
        buf.extend_from_slice(&0u32.to_le_bytes()); // flags
        buf.extend_from_slice(&0u32.to_le_bytes()); // reserved

        // LC_SYMTAB (0x2), cmdsize = 24
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&24u32.to_le_bytes());
        buf.extend_from_slice(&symoff.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes()); // nsyms
        buf.extend_from_slice(&stroff.to_le_bytes());
        buf.extend_from_slice(&(strtab.len() as u32).to_le_bytes());

        // nlist_64 (16 bytes): n_strx(4), n_type(1), n_sect(1), n_desc(2), n_value(8)
        buf.extend_from_slice(&strx.to_le_bytes());
        buf.push(0x0f); // N_EXT | N_SECT
        buf.push(1);
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());

        buf.extend_from_slice(&strtab);
        buf
    }

    #[test]
    fn macho_symtab_fallback_finds_pyinit_and_pymodexport_without_export_trie() {
        let dir = tempfile::tempdir().unwrap();

        let pyinit_path = dir.path().join("libfoo.dylib");
        fs_err::write(&pyinit_path, build_macho_arm64_symtab_only("_PyInit_foo")).unwrap();
        assert!(native_library_has_python_entrypoint(&pyinit_path, "foo").unwrap());
        assert!(!native_library_has_python_entrypoint(&pyinit_path, "bar").unwrap());

        let pymodexport_path = dir.path().join("libbaz.dylib");
        fs_err::write(
            &pymodexport_path,
            build_macho_arm64_symtab_only("_PyModExport_baz"),
        )
        .unwrap();
        assert!(native_library_has_python_entrypoint(&pymodexport_path, "baz").unwrap());
    }
}
