#[cfg(feature = "zig")]
use super::ensure_target_maturin_dir;
use super::pyo3_env::{should_generate_pyo3_config, user_pyo3_config_file};
use crate::python_interpreter::InterpreterKind;
use crate::target::{Arch, RUST_1_93_0};
use crate::{BridgeModel, PythonInterpreter, Target};
use anyhow::{Context, Result, bail};
#[cfg(feature = "zig")]
use fs_err as fs;
#[cfg(feature = "zig")]
use std::path::Path;
use tracing::debug;

/// Configure --bin / --lib flags and musl-related rustflags.
pub(super) fn configure_bin_lib_flags(
    cargo_rustc: &mut cargo_options::Rustc,
    rustflags: &mut cargo_config2::Flags,
    cargo_target: &cargo_metadata::Target,
    bridge_model: &BridgeModel,
    target: &Target,
) {
    match bridge_model {
        BridgeModel::Bin(..) => {
            cargo_rustc.bin.push(cargo_target.name.clone());
        }
        BridgeModel::Cffi | BridgeModel::UniFfi | BridgeModel::PyO3 { .. } => {
            cargo_rustc.lib = true;
            // https://github.com/rust-lang/rust/issues/59302#issue-422994250
            // We must only do this for libraries as it breaks binaries
            // For some reason this value is ignored when passed as rustc argument
            if target.is_musl_libc()
                && !rustflags
                    .flags
                    .iter()
                    .any(|f| f == "target-feature=-crt-static")
            {
                debug!("Setting `-C target-features=-crt-static` for musl dylib");
                rustflags.push("-C");
                rustflags.push("target-feature=-crt-static");
            }
        }
    }
}

/// Configure platform-specific linker arguments (macOS/iOS PyO3, Emscripten, Windows GNU + zig).
#[allow(clippy::too_many_arguments)]
pub(super) fn configure_platform_linker_args(
    cargo_rustc: &mut cargo_options::Rustc,
    rustflags: &mut cargo_config2::Flags,
    target: &Target,
    bridge_model: &BridgeModel,
    module_name: &str,
    #[cfg(feature = "zig")] extension_name: &str,
    python_interpreter: Option<&PythonInterpreter>,
    #[cfg(feature = "zig")] zig: bool,
    #[cfg(feature = "zig")] target_dir: &Path,
) -> Result<()> {
    if target.is_macos() || target.is_ios() {
        if let BridgeModel::PyO3 { .. } = bridge_model {
            if target.is_macos() {
                configure_macos_pyo3_linker_args(rustflags);
            }
            configure_apple_pyo3_linker_args(
                cargo_rustc,
                target,
                bridge_model,
                module_name,
                python_interpreter,
            )?;
        }
    } else if target.is_android() {
        if let BridgeModel::PyO3 { .. } = bridge_model
            && let Some(interpreter) = python_interpreter
        {
            configure_android_pyo3_linker_args(
                cargo_rustc,
                target.cross_compiling(),
                bridge_model,
                interpreter,
                user_pyo3_config_file(),
            );
        }
        configure_android_page_size_linker_args(cargo_rustc, rustflags, target);
    } else if target.is_emscripten() {
        configure_emscripten_args(cargo_rustc, rustflags, target);
    }

    // When using zig as the linker for windows-gnu targets, the PyInit symbol
    // is not exported. Work around this by generating a .def file that explicitly
    // exports the symbol.
    // See https://github.com/PyO3/maturin/issues/922
    #[cfg(feature = "zig")]
    if zig
        && target.is_windows()
        && !target.is_msvc()
        && matches!(bridge_model, BridgeModel::PyO3 { .. } | BridgeModel::Cffi)
    {
        let py_init = format!("PyInit_{extension_name}");
        let maturin_dir = ensure_target_maturin_dir(target_dir)?;
        let def_path = maturin_dir.join(format!("{module_name}.def"));
        let def_contents = format!("LIBRARY {module_name}\nEXPORTS\n    {py_init}\n");
        if let Err(e) = fs::write(&def_path, def_contents) {
            crate::ui::warning!(
                "⚠️  Warning: Failed to write .def file for zig windows-gnu workaround: {e}"
            );
        } else {
            debug!(
                "Generated .def file at {} for zig windows-gnu export workaround",
                def_path.display()
            );
            // Only the extension exports PyInit. Global rustflags would require
            // dependency cdylibs to export the same symbol.
            cargo_rustc
                .args
                .extend(["-C".to_string(), format!("link-arg={}", def_path.display())]);
        }
    }
    Ok(())
}

/// Allow unresolved Python symbols in macOS PyO3 extension modules; they are
/// resolved against the host interpreter at load time.
///
/// Passed via `CARGO_ENCODED_RUSTFLAGS` so they apply to all crates in the
/// dependency graph, not just the top-level crate. This fixes link errors when
/// a dependency also uses pyo3 with a cdylib target.
/// See https://github.com/PyO3/maturin/issues/1080
///
/// Not used on iOS, where extension modules link against `Python.framework`.
fn configure_macos_pyo3_linker_args(rustflags: &mut cargo_config2::Flags) {
    let has_undefined = rustflags
        .flags
        .iter()
        .any(|f| f == "link-arg=-undefined" || f == "-Clink-arg=-undefined");
    let has_dynamic_lookup = rustflags
        .flags
        .iter()
        .any(|f| f == "link-arg=dynamic_lookup" || f == "-Clink-arg=dynamic_lookup");
    if !has_undefined {
        rustflags.push("-C");
        rustflags.push("link-arg=-undefined");
    }
    if !has_dynamic_lookup {
        rustflags.push("-C");
        rustflags.push("link-arg=dynamic_lookup");
    }
}

/// Set the LC_ID_DYLIB (install name) of Apple (macOS, iOS) PyO3 extension
/// modules to `@rpath/<final .so name>`.
///
/// Without this, the install name is rustc's default: an absolute path into
/// the build machine's `target/` directory, which leaks build paths and
/// refers to a non-existent library.
/// See https://github.com/PyO3/pyo3/issues/88#issuecomment-337744403
/// See https://github.com/PyO3/setuptools-rust/issues/106 for detail
fn configure_apple_pyo3_linker_args(
    cargo_rustc: &mut cargo_options::Rustc,
    target: &Target,
    bridge_model: &BridgeModel,
    module_name: &str,
    python_interpreter: Option<&PythonInterpreter>,
) -> Result<()> {
    // install_name is specific to the top-level output, so keep it in cargo_rustc.args
    let stable_abi_suffix = if let Some(i) = python_interpreter {
        bridge_model
            .stable_abi_for_interpreter(i)
            .map(|stable_abi| {
                let min_version = stable_abi
                    .version
                    .min_version()
                    .unwrap_or((i.major as u8, i.minor as u8));
                crate::python_interpreter::stable_abi_extension_suffix(
                    target,
                    stable_abi.kind,
                    min_version,
                    Some(i),
                )
            })
    } else {
        bridge_model
            .pyo3()
            .and_then(|p| p.stable_abi)
            .and_then(|stable_abi| {
                let min_version = stable_abi.version.min_version()?;
                Some(crate::python_interpreter::stable_abi_extension_suffix(
                    target,
                    stable_abi.kind,
                    min_version,
                    None,
                ))
            })
    };

    let so_filename = if let Some(suffix) = stable_abi_suffix {
        format!("{module_name}{suffix}")
    } else {
        python_interpreter
            .context("missing python interpreter for non-abi3 wheel build")?
            .get_library_name(module_name)
    };
    let dylib_install_name = format!("link-args=-Wl,-install_name,@rpath/{so_filename}");
    let install_name_args = ["-C".to_string(), dylib_install_name];
    debug!(
        "Setting Apple install_name via cargo rustc args: {:?}",
        install_name_args
    );
    cargo_rustc.args.extend(install_name_args);
    Ok(())
}

/// Force `DT_NEEDED` for `libpython3.so` on Android stable-ABI PyO3 builds.
///
/// CPython's `libpython3.so` on Android is an empty ELF stub that exports no
/// symbols of its own and only carries a `DT_NEEDED` entry for
/// `libpython3.X.so`. Because `rustc` passes `--as-needed` before native
/// libraries on GNU-like ELF targets, the linker silently drops `libpython3.so`
/// from `DT_NEEDED` when it is only passed via `cargo:rustc-link-lib=python3`,
/// causing `dlopen` to fail at runtime with unresolved `Py*` symbols.
///
/// Repeating `-lpython3` inside `--push-state,--no-as-needed` / `--pop-state`
/// in `cargo rustc` arguments ensures the top-level `cdylib` retains
/// `DT_NEEDED: libpython3.so` and restores the linker's previous `--as-needed`
/// state afterwards (passing `--no-as-needed` alone would not work because
/// `rustc` appends user `-C link-arg` flags after upstream
/// `cargo:rustc-link-lib` flags, and
/// `cargo:rustc-link-lib=dylib:-as-needed=...` is still unstable). These are
/// `cargo rustc` arguments rather than rustflags so they only apply to the
/// extension module, not to build scripts or dependencies.
/// See https://github.com/PyO3/maturin/issues/3376
pub(super) fn configure_android_pyo3_linker_args(
    cargo_rustc: &mut cargo_options::Rustc,
    cross_compiling: bool,
    bridge_model: &BridgeModel,
    interpreter: &PythonInterpreter,
    user_pyo3_config_file: bool,
) {
    // Only stable-ABI builds link the symbol-less `libpython3.so` stub;
    // version-specific builds link `libpython3.X.so`, which `--as-needed`
    // keeps. Without a maturin-generated config, PyO3 probes the interpreter
    // and links the versioned library as well.
    if interpreter.interpreter_kind != InterpreterKind::CPython
        || bridge_model
            .stable_abi_for_interpreter(interpreter)
            .is_none()
        || !should_generate_pyo3_config(
            cross_compiling,
            bridge_model,
            interpreter,
            user_pyo3_config_file,
        )
    {
        return;
    }
    let lib_arg = format!("link-arg=-lpython{}", interpreter.major);
    let android_args = [
        "-C".to_string(),
        "link-arg=-Wl,--push-state,--no-as-needed".to_string(),
        "-C".to_string(),
        lib_arg,
        "-C".to_string(),
        "link-arg=-Wl,--pop-state".to_string(),
    ];
    debug!(
        "Setting Android stable-ABI libpython linker args: {:?}",
        android_args
    );
    cargo_rustc.args.extend(android_args);
}

/// Link 64-bit Android extension modules and binaries with 16 KB page alignment.
///
/// Android 15+ supports 16 KB page size devices, where the dynamic linker
/// refuses ELF files whose `PT_LOAD` segments are aligned to less than the page
/// size. The NDK r28+ clang driver passes `-z max-page-size=16384` for
/// `aarch64` and `x86_64` by default, but NDK r27 and older do not, and rustc
/// adds no such flag, so the output ends up 4 KB aligned. The flag is harmless
/// with newer NDKs and on 4 KB page size devices.
///
/// The flag is passed as `-z max-page-size=16384` rather than `-Wl,...`
/// because both cc-style linker drivers and a linker invoked directly, such as
/// `ld.lld`, accept the `-z` form.
///
/// Skipped when the user already sets `max-page-size` in rustflags or in the
/// `cargo rustc` args, so their choice is neither overridden nor duplicated.
/// A value set through `cargo --config` or inside a linker wrapper script is
/// not seen, so the linker then also receives this flag.
/// See https://developer.android.com/guide/practices/page-sizes
fn configure_android_page_size_linker_args(
    cargo_rustc: &mut cargo_options::Rustc,
    rustflags: &cargo_config2::Flags,
    target: &Target,
) {
    if !matches!(target.target_arch(), Arch::Aarch64 | Arch::X86_64) {
        return;
    }
    let user_set = rustflags
        .flags
        .iter()
        .chain(&cargo_rustc.args)
        .any(|f| f.contains("max-page-size"));
    if user_set {
        return;
    }
    let page_size_args = [
        "-C".to_string(),
        "link-arg=-z".to_string(),
        "-C".to_string(),
        "link-arg=max-page-size=16384".to_string(),
    ];
    debug!(
        "Setting Android 16 KB page size linker args: {:?}",
        page_size_args
    );
    cargo_rustc.args.extend(page_size_args);
}

/// Configure Emscripten-specific linker arguments and rustflags.
fn configure_emscripten_args(
    cargo_rustc: &mut cargo_options::Rustc,
    rustflags: &mut cargo_config2::Flags,
    target: &Target,
) {
    // The -Z link-native-libraries=no flag is needed for older Rust versions
    // where Emscripten builds fail without it due to the behavior that it links
    // libc automatically.
    // From Rust 1.93.0, it is possible to build Emscripten with stable toolchain
    // and this flag can be and should be removed.
    if target.rustc_version.semver < RUST_1_93_0
        && !rustflags
            .flags
            .iter()
            .any(|f| f.contains("link-native-libraries"))
    {
        debug!("Setting `-Z link-native-libraries=no` for Emscripten (rust < 1.93.0)");
        rustflags.push("-Z");
        rustflags.push("link-native-libraries=no");
    }
    let mut emscripten_args = Vec::new();
    // Allow user to override these default settings
    if !cargo_rustc
        .args
        .iter()
        .any(|arg| arg.contains("SIDE_MODULE"))
    {
        emscripten_args.push("-C".to_string());
        emscripten_args.push("link-arg=-sSIDE_MODULE=2".to_string());
    }
    if !cargo_rustc
        .args
        .iter()
        .any(|arg| arg.contains("WASM_BIGINT"))
    {
        emscripten_args.push("-C".to_string());
        emscripten_args.push("link-arg=-sWASM_BIGINT".to_string());
    }
    debug!(
        "Setting additional linker args for Emscripten: {:?}",
        emscripten_args
    );
    cargo_rustc.args.extend(emscripten_args);
}

/// Configure split-debuginfo rustflags when --include-debuginfo is enabled.
pub(super) fn configure_debuginfo_flags(
    rustflags: &mut cargo_config2::Flags,
    target: &Target,
    include_debuginfo: bool,
) -> Result<()> {
    if !include_debuginfo {
        return Ok(());
    }
    // When including debug info, ensure split-debuginfo is set appropriately.
    // The only incompatible case is `unpacked` on Linux, where debug info is
    // scattered into .dwo files that cargo doesn't report in its output.
    // On macOS `unpacked` still produces .dSYM bundles, and `off` (embedded)
    // is fine everywhere — the debug info lives in the binary itself.
    let has_split_debuginfo = rustflags
        .flags
        .iter()
        .any(|f| f.contains("split-debuginfo"));
    if has_split_debuginfo {
        let has_unpacked = rustflags
            .flags
            .iter()
            .any(|f| f.contains("split-debuginfo=unpacked"));
        if has_unpacked && target.is_linux() {
            bail!(
                "split-debuginfo=unpacked is incompatible with --include-debuginfo on Linux \
                 because debug info is scattered into .dwo files that cannot be included. \
                 Use `-C split-debuginfo=packed` or `-C split-debuginfo=off` instead."
            );
        }
    } else if target.is_macos() {
        // On macOS the Cargo default is `unpacked`. Use `packed` to
        // produce .dSYM bundles that cargo reports in its output.
        debug!("Setting `-C split-debuginfo=packed` for --include-debuginfo on macOS");
        rustflags.push("-C");
        rustflags.push("split-debuginfo=packed");
    }
    // On Linux the default is `off` (embedded), on Windows MSVC it is
    // `packed` (.pdb) — both are fine as-is.
    Ok(())
}
