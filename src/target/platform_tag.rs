//! Platform tag generation for wheel filenames.
//!
//! This module resolves the platform portion of a Python wheel filename
//! (e.g. `manylinux_2_17_x86_64`, `macosx_11_0_arm64`, `win_amd64`) from
//! the build target, environment variables, and project configuration.
//!
//! It also contains the deployment-target / version helpers for macOS, iOS,
//! Emscripten, and Android that feed into the tag generation.

use crate::target::legacy_py::ALLOWED_PLATFORMS;
use crate::target::{Arch, Os, PlatformTag, Target};
use anyhow::{Context, Result, anyhow, bail};
use once_cell::sync::Lazy;
use platform_info::*;
use regex::Regex;
use std::collections::BTreeSet;
use std::env;
use std::path::Path;

/// Optional macOS deployment target overrides from `[tool.maturin.target.<triple>]`.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacosDeploymentTargets<'a> {
    /// Override for `x86_64-apple-darwin`
    pub x86_64: Option<&'a str>,
    /// Override for `aarch64-apple-darwin`
    pub arm64: Option<&'a str>,
}

/// Returns the platform tags for the given target.
///
/// This is a standalone function so that it can be called without a full
/// `BuildContext`.  The `ProjectContext::get_platform_tag` method delegates
/// here.
pub fn get_platform_tag(
    target: &Target,
    platform_tags: &[PlatformTag],
    universal2: bool,
    macos_deployment_targets: MacosDeploymentTargets<'_>,
    manifest_path: &Path,
    is_bin: bool,
) -> Result<BTreeSet<String>> {
    get_platform_tag_with_env(
        target,
        platform_tags,
        universal2,
        macos_deployment_targets,
        manifest_path,
        is_bin,
        |key| env::var(key).ok(),
    )
}

fn get_platform_tag_with_env(
    target: &Target,
    platform_tags: &[PlatformTag],
    universal2: bool,
    macos_deployment_targets: MacosDeploymentTargets<'_>,
    manifest_path: &Path,
    is_bin: bool,
    env_var: impl Fn(&str) -> Option<String>,
) -> Result<BTreeSet<String>> {
    if let Some(host_platform) = env_var("_PYTHON_HOST_PLATFORM") {
        let override_platform = host_platform.replace(['.', '-'], "_");
        eprintln!(
            "🚉 Overriding platform tag from _PYTHON_HOST_PLATFORM environment variable as {override_platform}."
        );
        return Ok(BTreeSet::from([override_platform]));
    }

    let tag = match (&target.target_os(), &target.target_arch()) {
        // Windows
        (Os::Windows, Arch::X86) => "win32".to_string(),
        (Os::Windows, Arch::X86_64) => "win_amd64".to_string(),
        (Os::Windows, Arch::Aarch64) => "win_arm64".to_string(),
        // Android
        (Os::Android, _) => {
            let arch = target.get_platform_arch()?;
            let android_arch = match arch.as_str() {
                "armv7l" => "armeabi_v7a",
                "aarch64" => "arm64_v8a",
                "i686" => "x86",
                "x86_64" => "x86_64",
                _ => bail!("Unsupported Android architecture: {}", arch),
            };
            let api_level =
                find_android_api_level_with_env(target.target_triple(), manifest_path, &env_var)?;
            format!("android_{}_{}", api_level, android_arch)
        }
        // Linux
        (Os::Linux, _) => {
            let arch = target.get_platform_arch()?;
            let mut tags = BTreeSet::new();
            for platform_tag in platform_tags {
                tags.insert(format!("{platform_tag}_{arch}"));
                for alias in platform_tag.aliases() {
                    let alias_tag = format!("{alias}_{arch}");
                    // Only add legacy aliases if they're in PyPI's static allow-list,
                    // e.g. manylinux2014 was never defined for riscv64
                    if ALLOWED_PLATFORMS.contains(&alias_tag.as_str()) {
                        tags.insert(alias_tag);
                    }
                }
            }
            return Ok(tags);
        }
        // macOS
        (Os::Macos, Arch::X86_64) | (Os::Macos, Arch::Aarch64) => {
            let env_deploy = env_var("MACOSX_DEPLOYMENT_TARGET");
            let ((x86_64_major, x86_64_minor), (arm64_major, arm64_minor)) =
                macosx_deployment_target(env_deploy.as_deref(), universal2)?;
            let x86_64_tag = if let Some(deployment_target) = macos_deployment_targets.x86_64 {
                let parsed = parse_apple_deployment_target(
                    deployment_target,
                    "macos-deployment-target is invalid",
                )?;
                let (major, minor) = python_macosx_target_version(parsed);
                format!("{major}_{minor}")
            } else {
                format!("{x86_64_major}_{x86_64_minor}")
            };
            let arm64_tag = if let Some(deployment_target) = macos_deployment_targets.arm64 {
                let parsed = parse_apple_deployment_target(
                    deployment_target,
                    "macos-deployment-target is invalid",
                )?;
                let (major, minor) = python_macosx_target_version(parsed);
                format!("{major}_{minor}")
            } else {
                format!("{arm64_major}_{arm64_minor}")
            };
            if universal2 {
                return Ok(BTreeSet::from([
                    format!("macosx_{x86_64_tag}_x86_64"),
                    format!("macosx_{arm64_tag}_arm64"),
                    format!("macosx_{x86_64_tag}_universal2"),
                ]));
            } else if target.target_arch() == Arch::Aarch64 {
                format!("macosx_{arm64_tag}_arm64")
            } else {
                format!("macosx_{x86_64_tag}_x86_64")
            }
        }
        // iOS (simulator and device)
        (Os::Ios, Arch::X86_64) | (Os::Ios, Arch::Aarch64) => {
            let arch = if target.target_arch() == Arch::Aarch64 {
                "arm64"
            } else {
                "x86_64"
            };
            let abi = if target.target_arch() == Arch::X86_64
                || target.target_triple().ends_with("-sim")
            {
                "iphonesimulator"
            } else {
                "iphoneos"
            };
            let (min_sdk_major, min_sdk_minor) =
                iphoneos_deployment_target(env_var("IPHONEOS_DEPLOYMENT_TARGET").as_deref())?;
            format!("ios_{min_sdk_major}_{min_sdk_minor}_{arch}_{abi}")
        }
        // FreeBSD
        (Os::FreeBsd, _) => {
            format!(
                "{}_{}_{}",
                target.target_os().to_string().to_ascii_lowercase(),
                target
                    .get_platform_release_with_env(&env_var)?
                    .to_ascii_lowercase(),
                target.target_arch().machine(),
            )
        }
        // NetBSD
        (Os::NetBsd, _)
        // OpenBSD
        | (Os::OpenBsd, _) => {
            let release = target.get_platform_release_with_env(&env_var)?;
            format!(
                "{}_{}_{}",
                target.target_os().to_string().to_ascii_lowercase(),
                release,
                target.target_arch().machine(),
            )
        }
        // DragonFly
        (Os::Dragonfly, Arch::X86_64)
        // Haiku
        | (Os::Haiku, Arch::X86_64) => {
            let release = target.get_platform_release_with_env(&env_var)?;
            format!(
                "{}_{}_{}",
                target.target_os().to_string().to_ascii_lowercase(),
                release.to_ascii_lowercase(),
                "x86_64"
            )
        }
        // Emscripten
        (Os::Emscripten, Arch::Wasm32) => emscripten_platform_tag()?,
        (Os::Wasi, Arch::Wasm32) => wasi_platform_tag(is_bin),
        // Cygwin. Native builds use the interpreter's `sysconfig.get_platform()`
        // instead (see `PythonInterpreter::get_wheel_tag`); this is the fallback
        // without one. Take the arch from the target, not `uname`: the `libc`
        // crate's Cygwin `utsname` layout is off by one byte, so `uname` reports
        // `86_64` (https://github.com/rust-lang/libc/pull/5099).
        (Os::Cygwin, _) => {
            format!(
                "{}_{}",
                target.target_os().to_string().to_ascii_lowercase(),
                target.target_arch(),
            )
        }
        // AIX
        (Os::Aix, _) => aix_platform_tag(target)?,
        // Solaris / illumos when cross compiling: every release Rust supports
        // reports `uname -r` 5.11, and `uname -m` is `i86pc` on x86_64 and `sun4v` on SPARC
        (Os::Solaris | Os::Illumos, _) if target.cross_compiling() => {
            let machine = if target.target_arch() == Arch::X86_64 { "i86pc" } else { "sun4v" };
            posix_fallback_platform_tag(target.target_os(), "5.11", machine)?
        }
        // osname_release_machine fallback for any POSIX system
        (_, _) => {
            let info = PlatformInfo::new()
                .map_err(|e| anyhow!("Failed to fetch platform information: {e}"))?;
            let release = info.release().to_string_lossy();
            let machine = info.machine().to_string_lossy();
            posix_fallback_platform_tag(target.target_os(), &release, &machine)?
        }
    };
    Ok(BTreeSet::from([tag]))
}

fn posix_fallback_platform_tag(os: Os, raw_release: &str, raw_machine: &str) -> Result<String> {
    let mut release = raw_release.replace(['.', '-'], "_");
    let mut machine = raw_machine.replace([' ', '/'], "_");

    let mut os_name = os.to_string().to_ascii_lowercase();
    // See https://github.com/python/cpython/blob/46c8d915715aa2bd4d697482aa051fe974d440e1/Lib/sysconfig.py#L722-L730
    if os == Os::Solaris || os == Os::Illumos {
        // Solaris / Illumos
        if let Some((major, other)) = release.split_once('_') {
            let major_ver: u64 = major
                .parse()
                .context("illumos major version is not a number")?;
            if major_ver >= 5 {
                // SunOS 5 == Solaris 2
                os_name = "solaris".to_string();
                release = format!("{}_{}", major_ver - 3, other);
                machine = format!("{machine}_64bit");
            }
        }
    }
    Ok(format!("{os_name}_{release}_{machine}"))
}

/// Parse an Apple deployment target string like `"14.2"` or `"14.2.1"`.
fn parse_apple_deployment_target(deploy_target: &str, err_ctx: &str) -> Result<(u16, u16)> {
    let mut parts = deploy_target.trim().split('.');
    let major: u16 = parts
        .next()
        .context(err_ctx.to_string())?
        .parse()
        .context(err_ctx.to_string())?;
    let minor: u16 = parts
        .next()
        .context(err_ctx.to_string())?
        .parse()
        .context(err_ctx.to_string())?;
    Ok((major, minor))
}

/// Get the default macOS deployment target version
fn macosx_deployment_target(
    deploy_target: Option<&str>,
    universal2: bool,
) -> Result<((u16, u16), (u16, u16))> {
    let x86_64_default_rustc = rustc_macosx_target_version("x86_64-apple-darwin");
    let x86_64_default = if universal2 && x86_64_default_rustc.1 < 9 {
        (10, 9)
    } else {
        x86_64_default_rustc
    };
    let arm64_default = rustc_macosx_target_version("aarch64-apple-darwin");
    let mut x86_64_ver = x86_64_default;
    let mut arm64_ver = arm64_default;
    if let Some(deploy_target) = deploy_target {
        let (major, minor) =
            parse_apple_deployment_target(deploy_target, "MACOSX_DEPLOYMENT_TARGET is invalid")?;
        if (major, minor) > x86_64_default {
            x86_64_ver = (major, minor);
        }
        if (major, minor) > arm64_default {
            arm64_ver = (major, minor);
        }
    }
    Ok((
        python_macosx_target_version(x86_64_ver),
        python_macosx_target_version(arm64_ver),
    ))
}

/// Get the iOS deployment target version
fn iphoneos_deployment_target(deploy_target: Option<&str>) -> Result<(u16, u16)> {
    let (major, minor) = if let Some(deploy_target) = deploy_target {
        parse_apple_deployment_target(deploy_target, "IPHONEOS_DEPLOYMENT_TARGET is invalid")?
    } else {
        (13, 0)
    };

    Ok((major, minor))
}

#[inline]
fn python_macosx_target_version(version: (u16, u16)) -> (u16, u16) {
    let (major, minor) = version;
    if major >= 11 {
        // pip only supports (major, 0) for macOS 11+
        (major, 0)
    } else {
        (major, minor)
    }
}

/// Query `rustc` for its default macOS deployment target for the given target triple.
///
/// This is also used by `compile::pyo3_env` to set `MACOSX_DEPLOYMENT_TARGET` for
/// the cargo build, so it has `pub(crate)` visibility.
pub(crate) fn rustc_macosx_target_version(target: &str) -> (u16, u16) {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::sync::{Mutex, OnceLock};

    type CacheKey = (String, Option<OsString>, Option<OsString>, Option<OsString>);
    static CACHE: OnceLock<Mutex<HashMap<CacheKey, (u16, u16)>>> = OnceLock::new();
    let rustc_env = env::var_os("RUSTC").filter(|v| !v.is_empty());
    let key = (
        target.to_string(),
        rustc_env.clone(),
        env::var_os("RUSTUP_TOOLCHAIN"),
        env::var_os("PATH"),
    );
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(&cached) = guard.get(&key)
    {
        return cached;
    }

    let rustc_bin = rustc_env.unwrap_or_else(|| OsString::from("rustc"));
    let fallback_version = if target == "aarch64-apple-darwin" {
        (11, 0)
    } else {
        (10, 7)
    };

    let probed = probe_rustc_macosx_target_version(&rustc_bin, target);

    if let Some(resolved) = probed {
        if let Ok(mut guard) = cache.lock() {
            guard.insert(key, resolved);
        }
        resolved
    } else {
        fallback_version
    }
}

fn rustc_deployment_target_command(
    rustc_bin: &std::ffi::OsStr,
    target: &str,
) -> std::process::Command {
    use std::process::{Command, Stdio};

    let mut cmd = Command::new(rustc_bin);
    cmd.stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .env_remove("MACOSX_DEPLOYMENT_TARGET")
        .args(["--target", target])
        .args(["--print", "deployment-target"]);
    cmd
}

fn rustc_target_spec_command(rustc_bin: &std::ffi::OsStr, target: &str) -> std::process::Command {
    use std::process::Command;

    let mut cmd = Command::new(rustc_bin);
    cmd.arg("-Z")
        .arg("unstable-options")
        .arg("--print")
        .arg("target-spec-json")
        .arg("--target")
        .arg(target)
        .env("RUSTC_BOOTSTRAP", "1")
        .env_remove("MACOSX_DEPLOYMENT_TARGET");
    cmd
}

fn probe_rustc_macosx_target_version(
    rustc_bin: &std::ffi::OsStr,
    target: &str,
) -> Option<(u16, u16)> {
    use target_lexicon::OperatingSystem;

    // On rustc 1.71.0+ we can use `rustc --print deployment-target`
    if let Ok(output) = rustc_deployment_target_command(rustc_bin, target).output()
        && output.status.success()
        && let Ok(stdout) = std::str::from_utf8(&output.stdout)
        && let Some((major, minor)) = stdout
            .split('=')
            .next_back()
            .and_then(|v| v.trim().split_once('.'))
        && let (Ok(major), Ok(minor)) = (major.parse::<u16>(), minor.parse::<u16>())
    {
        return Some((major, minor));
    }

    let cmd = rustc_target_spec_command(rustc_bin, target).output().ok()?;
    let stdout = String::from_utf8(cmd.stdout).ok()?;
    let spec: serde_json::Value = serde_json::from_str(&stdout).ok()?;
    let llvm_target = spec.as_object()?.get("llvm-target")?.as_str()?;
    let triple = llvm_target.parse::<target_lexicon::Triple>().ok()?;
    match triple.operating_system {
        OperatingSystem::MacOSX(Some(deployment_target))
        | OperatingSystem::Darwin(Some(deployment_target)) => {
            Some((deployment_target.major, u16::from(deployment_target.minor)))
        }
        _ => None,
    }
}

/// Resolve the platform tag for `wasm32-unknown-emscripten`.
///
/// This implements the priority cascade required to support both
/// [PEP 783](https://peps.python.org/pep-0783/) and older Pyodide config
/// variable names:
///
/// 1. **PEP 783 env override** — emit `pyemscripten_{YEAR}_{PATCH}_wasm32`
///    from `MATURIN_PYEMSCRIPTEN_PLATFORM_VERSION` /
///    `PYEMSCRIPTEN_PLATFORM_VERSION` (the sysconfig variable named by
///    PEP 783).
/// 2. **Historical Pyodide env override** — emit the same PEP 783 tag from
///    `MATURIN_PYODIDE_ABI_VERSION` / `PYODIDE_ABI_VERSION`. Pyodide used to
///    refer to the same platform version as `pyodide_{YEAR}_{PATCH}`, but PyPI
///    only accepts the PEP 783 `pyemscripten_*` platform tag.
/// 3. **Pyodide config auto-detection** — try `pyodide config get
///    pyemscripten_platform_version`, then `pyodide config get
///    pyodide_abi_version`.
/// 4. **Legacy** (Pyodide <= 0.27) — emit
///    `emscripten_{EMCC_VERSION}_wasm32`. Resolved from
///    `MATURIN_EMSCRIPTEN_VERSION` or `emcc -dumpversion`. Emits a warning
///    explaining that the tag is not PEP 783 compliant.
fn emscripten_platform_tag() -> Result<String> {
    if let Some(ver) = first_non_empty_env(&[
        "MATURIN_PYEMSCRIPTEN_PLATFORM_VERSION",
        "PYEMSCRIPTEN_PLATFORM_VERSION",
    ]) {
        return Ok(pep783_emscripten_platform_tag(&ver));
    }
    if let Some(ver) = first_non_empty_env(&["MATURIN_PYODIDE_ABI_VERSION", "PYODIDE_ABI_VERSION"])
    {
        return Ok(pep783_emscripten_platform_tag(&ver));
    }
    if let Some(ver) = pyodide_config_get("pyemscripten_platform_version") {
        return Ok(pep783_emscripten_platform_tag(&ver));
    }
    if let Some(ver) = pyodide_config_get("pyodide_abi_version") {
        return Ok(pep783_emscripten_platform_tag(&ver));
    }
    let release = emscripten_version()?.replace(['.', '-'], "_");
    eprintln!(
        "⚠️  Falling back to legacy `emscripten_{release}_wasm32` platform tag. \
         This wheel will not be installable on PEP 783-compliant Pyodide runtimes. \
         Set `MATURIN_PYEMSCRIPTEN_PLATFORM_VERSION` (PEP 783) or \
         `MATURIN_PYODIDE_ABI_VERSION` (historical Pyodide ABI version env var) \
         to produce a portable tag."
    );
    Ok(format!("emscripten_{release}_wasm32"))
}

fn pep783_emscripten_platform_tag(version: &str) -> String {
    let normalized = version.replace(['.', '-'], "_");
    format!("pyemscripten_{normalized}_wasm32")
}

/// Resolve the platform tag for `wasm32-wasip1` / `wasm32-wasip2`.
///
/// Binary bridges (`bindings = "bin"`) package a `.wasm` binary behind a
/// wasmtime launcher script, so the wheel runs on any host with wasmtime
/// installed; it keeps the `any` tag it has used since WASI support was
/// added in #1107.
///
/// Native extension modules (PyO3/cffi/uniffi) are compiled directly to
/// `.wasm` and are only loadable by a WASI-capable Python build, so `any`
/// is wrong for them. There is no PEP defining a WASI wheel platform tag
/// yet (unlike Emscripten's PEP 783), but CPython's `sysconfig.get_platform()`
/// has no WASI special-case and falls back to `os.uname()`, which on WASI
/// builds of CPython returns the fixed values `sysname=wasi`,
/// `release=0.0.0`, `machine=wasm32`. That fallback is reproduced here
/// directly, rather than queried from the host's `uname`, because
/// cross-compiling to wasm32-wasip1/wasm32-wasip2 never runs on a WASI
/// host. This matches the `wasi_0_0_0_wasm32` tag that the wasi-wheels
/// project already retags built wheels to by hand.
fn wasi_platform_tag(is_bin: bool) -> String {
    if is_bin {
        "any".to_string()
    } else {
        "wasi_0_0_0_wasm32".to_string()
    }
}

/// Return the first env var in `names` that is set to a non-empty (after
/// trim) value.
fn first_non_empty_env(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        env::var(name).ok().and_then(|v| {
            let t = v.trim();
            (!t.is_empty()).then(|| t.to_string())
        })
    })
}

/// Best-effort `pyodide config get <key>` invocation.
///
/// Returns `None` if `pyodide` is not on `PATH`, the command fails, or the
/// reported value is empty / `None`.
fn pyodide_config_get(key: &str) -> Option<String> {
    use std::process::Command;

    let output = Command::new(if cfg!(windows) {
        "pyodide.bat"
    } else {
        "pyodide"
    })
    .arg("config")
    .arg("get")
    .arg(key)
    .output()
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8(output.stdout).ok()?;
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return None;
    }
    Some(trimmed.to_string())
}

/// Emscripten version
fn emscripten_version() -> Result<String> {
    let os_version = env::var("MATURIN_EMSCRIPTEN_VERSION");
    let release = match os_version {
        Ok(os_ver) => os_ver,
        Err(_) => emcc_version()?,
    };
    Ok(release)
}

fn emcc_version() -> Result<String> {
    use std::process::Command;

    let emcc = Command::new(if cfg!(windows) { "emcc.bat" } else { "emcc" })
        .arg("-dumpversion")
        .output()
        .context("Failed to run emcc to get the version")?;
    if !emcc.status.success() {
        bail!(
            "emcc -dumpversion failed with {}: {}",
            emcc.status,
            String::from_utf8_lossy(&emcc.stderr).trim()
        );
    }
    let ver = String::from_utf8(emcc.stdout)?;
    Ok(parse_emcc_version(&ver))
}

fn parse_emcc_version(stdout: &str) -> String {
    let trimmed = stdout.trim();
    trimmed.strip_suffix("-git").unwrap_or(trimmed).to_string()
}

fn extract_android_api_level(value: &str) -> Option<String> {
    static ANDROID_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"android(\d+)").unwrap());
    ANDROID_RE.captures(value).map(|caps| caps[1].to_string())
}

fn clang_target_triple() -> Result<String> {
    use std::process::Command;

    let output = Command::new(if cfg!(windows) { "clang.exe" } else { "clang" })
        .arg("-dumpmachine")
        .output()
        .context("Failed to run clang to get the target triple")?;
    if !output.status.success() {
        bail!(
            "clang -dumpmachine failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let target_triple = String::from_utf8(output.stdout)?;
    Ok(target_triple.trim().to_string())
}

fn find_android_api_level_with_env(
    target_triple: &str,
    manifest_path: &Path,
    env_var: impl Fn(&str) -> Option<String>,
) -> Result<String> {
    if let Some(val) = env_var("ANDROID_API_LEVEL") {
        return Ok(val);
    }

    let mut clues = Vec::new();

    // 1. Linker from cargo-config2
    if let Some(manifest_dir) = manifest_path.parent()
        && let Ok(config) = cargo_config2::Config::load_with_cwd(manifest_dir)
        && let Ok(Some(linker)) = config.linker(target_triple)
    {
        clues.push(linker.to_string_lossy().into_owned());
    }

    // 2. CC env vars
    if let Some(cc) = env_var(&format!("CC_{}", target_triple.replace('-', "_"))) {
        clues.push(cc);
    }
    if let Some(cc) = env_var("CC") {
        clues.push(cc);
    }

    for clue in clues {
        if let Some(api_level) = extract_android_api_level(&clue) {
            return Ok(api_level);
        }
    }

    // 3. Check if running on Android (e.g. Termux), then use clang's default target triple
    let is_android = cfg!(target_os = "android")
        || PlatformInfo::new()
            .map(|info| info.release().to_string_lossy().contains("android"))
            .unwrap_or(false);
    if is_android
        && let Ok(target_triple) = clang_target_triple()
        && let Some(api_level) = extract_android_api_level(&target_triple)
    {
        return Ok(api_level);
    }

    bail!(
        "Failed to determine Android API level. Please set the ANDROID_API_LEVEL environment variable."
    );
}

/// Returns the AIX platform tag, matching CPython's `_aix_support.aix_platform()`.
///
/// The tag format is `aix_{ver:x}{rel}{tl:02}_{builddate:04}_{bitsize}`, e.g.
/// `aix_7302_2419_64` for AIX 7.3 TL02 build-week 2419, 64-bit.
///
/// The version, technology level, and build date are read from
/// `/usr/bin/lslpp -Lqc bos.rte`, just like CPython does in
/// [`_aix_support.py`](https://github.com/python/cpython/blob/main/Lib/_aix_support.py).
///
/// The tag produced here matches what `sysconfig.get_platform()` returns on the
/// same host, so wheels saved with this tag are accepted by pip.
fn aix_platform_tag(target: &Target) -> Result<String> {
    use std::process::Command;

    // When cross-compiling for AIX from another host, /usr/bin/lslpp is not
    // available. The caller must set _PYTHON_HOST_PLATFORM (checked before
    // this branch is reached) to supply the correct tag manually.
    if target.cross_compiling() {
        bail!(
            "Cannot determine the AIX platform tag when cross-compiling. \
             Set the _PYTHON_HOST_PLATFORM environment variable to the target \
             platform tag (e.g. `aix_7302_2419_64`)."
        );
    }

    let output = Command::new("/usr/bin/lslpp")
        .args(["-Lqc", "bos.rte"])
        .output()
        .context("Failed to run /usr/bin/lslpp")?;

    if !output.status.success() {
        bail!(
            "lslpp -Lqc bos.rte failed (exit {}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim(),
        );
    }

    let stdout = String::from_utf8(output.stdout).context("lslpp output is not valid UTF-8")?;
    aix_tag_from_lslpp_output(&stdout)
}

/// Parse `lslpp -Lqc bos.rte` output and return the AIX platform tag.
///
/// Extracted from [`aix_platform_tag`] so it can be unit-tested without
/// requiring a real AIX system.
///
/// Output format: `filesystem:name:level:state:type:description:...:builddate`
/// where `level` (field 2) is a VRMF string like `"7.3.2.0"` and `builddate`
/// (last field) is a 4-digit build-week number like `"2419"`.
fn aix_tag_from_lslpp_output(stdout: &str) -> Result<String> {
    let line = stdout.lines().next().unwrap_or("").trim();
    let fields: Vec<&str> = line.split(':').collect();
    if fields.len() < 3 {
        bail!("Unexpected lslpp output: {line:?}");
    }

    let vrmf = fields[2]; // e.g. "7.3.2.0"
    // builddate is the last colon-separated field, e.g. "2419".
    // Matches CPython's `int(out[-1]) if out[-1] != '' else 9988`.
    let builddate: u32 = fields
        .last()
        .and_then(|f| f.trim().parse().ok())
        .unwrap_or(9988);

    // Parse V.R.M from VRMF (V=version, R=release, M=technology level)
    let parts: Vec<&str> = vrmf.splitn(4, '.').collect();
    if parts.len() < 3 {
        bail!("Unexpected VRMF format from lslpp: {vrmf:?}");
    }
    let ver: u32 = parts[0].parse().context("VRMF version is not a number")?;
    let rel: u32 = parts[1].parse().context("VRMF release is not a number")?;
    let tl: u32 = parts[2]
        .parse()
        .context("VRMF technology level is not a number")?;

    let bitsize = 64u32; // only 64-bit is supported

    // Format matching CPython's _aix_tag():
    //   "aix-{v:1x}{r:1d}{tl:02d}-{bd:04d}-{sz}" with '-' replaced by '_'
    Ok(format!("aix_{ver:x}{rel}{tl:02}_{builddate:04}_{bitsize}"))
}

#[cfg(test)]
mod tests {
    use super::{
        MacosDeploymentTargets, Os, PlatformTag, Target, aix_tag_from_lslpp_output,
        emscripten_platform_tag, extract_android_api_level, get_platform_tag,
        iphoneos_deployment_target, macosx_deployment_target, parse_emcc_version,
        pep783_emscripten_platform_tag, posix_fallback_platform_tag,
        probe_rustc_macosx_target_version, wasi_platform_tag,
    };
    use pretty_assertions::assert_eq;
    use std::collections::BTreeSet;
    use std::env;
    use std::ffi::OsString;
    use std::path::Path;

    struct EnvVarRestore {
        vars: Vec<(&'static str, Option<OsString>)>,
    }

    impl EnvVarRestore {
        fn new(names: &[&'static str]) -> Self {
            let vars = names
                .iter()
                .map(|&name| (name, env::var_os(name)))
                .collect();
            Self { vars }
        }
    }

    impl Drop for EnvVarRestore {
        fn drop(&mut self) {
            for (name, value) in &self.vars {
                unsafe {
                    if let Some(value) = value {
                        env::set_var(name, value);
                    } else {
                        env::remove_var(name);
                    }
                }
            }
        }
    }

    #[test]
    fn test_wasi_platform_tag() {
        assert_eq!(wasi_platform_tag(true), "any");
        assert_eq!(wasi_platform_tag(false), "wasi_0_0_0_wasm32");
    }

    #[test]
    fn test_get_platform_tag_wasi() {
        for triple in ["wasm32-wasip1", "wasm32-wasip2"] {
            let target = Target::from_resolved_target_triple(triple).unwrap();

            // `bindings = "bin"` ships a wasmtime launcher and stays host-portable.
            let bin_tag = get_platform_tag(
                &target,
                &[],
                false,
                MacosDeploymentTargets::default(),
                Path::new("."),
                true,
            )
            .unwrap_or_else(|e| panic!("{triple}: {e}"));
            assert_eq!(bin_tag, BTreeSet::from(["any".to_string()]), "{triple}");

            // PyO3/cffi/uniffi extension modules need a real WASI tag.
            let ext_tag = get_platform_tag(
                &target,
                &[],
                false,
                MacosDeploymentTargets::default(),
                Path::new("."),
                false,
            )
            .unwrap_or_else(|e| panic!("{triple}: {e}"));
            assert_eq!(
                ext_tag,
                BTreeSet::from(["wasi_0_0_0_wasm32".to_string()]),
                "{triple}"
            );
        }
    }

    #[test]
    fn test_pep783_emscripten_platform_tag() {
        assert_eq!(
            pep783_emscripten_platform_tag("2025_0"),
            "pyemscripten_2025_0_wasm32"
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_emscripten_platform_tag_uses_pyodide_abi_version_for_pep783() {
        let _guard = EnvVarRestore::new(&[
            "MATURIN_PYEMSCRIPTEN_PLATFORM_VERSION",
            "PYEMSCRIPTEN_PLATFORM_VERSION",
            "MATURIN_PYODIDE_ABI_VERSION",
            "PYODIDE_ABI_VERSION",
        ]);
        unsafe {
            env::remove_var("MATURIN_PYEMSCRIPTEN_PLATFORM_VERSION");
            env::remove_var("PYEMSCRIPTEN_PLATFORM_VERSION");
            env::set_var("MATURIN_PYODIDE_ABI_VERSION", "2025_0");
            env::remove_var("PYODIDE_ABI_VERSION");
        }

        assert_eq!(
            emscripten_platform_tag().unwrap(),
            "pyemscripten_2025_0_wasm32"
        );
    }

    #[test]
    fn test_macosx_deployment_target() {
        let rustc_ver = rustc_version::version().unwrap();
        let rustc_ver = (rustc_ver.major, rustc_ver.minor);
        let x86_64_minor = if rustc_ver >= (1, 74) { 12 } else { 7 };
        let universal2_minor = if rustc_ver >= (1, 74) { 12 } else { 9 };
        assert_eq!(
            macosx_deployment_target(None, false).unwrap(),
            ((10, x86_64_minor), (11, 0))
        );
        assert_eq!(
            macosx_deployment_target(None, true).unwrap(),
            ((10, universal2_minor), (11, 0))
        );
        assert_eq!(
            macosx_deployment_target(Some("10.6"), false).unwrap(),
            ((10, x86_64_minor), (11, 0))
        );
        assert_eq!(
            macosx_deployment_target(Some("10.6"), true).unwrap(),
            ((10, universal2_minor), (11, 0))
        );
        assert_eq!(
            macosx_deployment_target(Some("10.9"), false).unwrap(),
            ((10, universal2_minor), (11, 0))
        );
        assert_eq!(
            macosx_deployment_target(Some("11.0.0"), false).unwrap(),
            ((11, 0), (11, 0))
        );
        assert_eq!(
            macosx_deployment_target(Some("11.1"), false).unwrap(),
            ((11, 0), (11, 0))
        );
    }

    #[test]
    fn test_iphoneos_deployment_target() {
        // Use default when no value is provided
        assert_eq!(iphoneos_deployment_target(None).unwrap(), (13, 0));

        // Valid version strings
        assert_eq!(iphoneos_deployment_target(Some("13.0")).unwrap(), (13, 0));
        assert_eq!(iphoneos_deployment_target(Some("14.5")).unwrap(), (14, 5));
        assert_eq!(iphoneos_deployment_target(Some("15.0")).unwrap(), (15, 0));
        // Extra parts are ignored
        assert_eq!(iphoneos_deployment_target(Some("14.5.1")).unwrap(), (14, 5));

        // Invalid formats
        assert!(iphoneos_deployment_target(Some("invalid")).is_err());
        assert!(iphoneos_deployment_target(Some("13")).is_err());
        assert!(iphoneos_deployment_target(Some("13.")).is_err());
        assert!(iphoneos_deployment_target(Some(".0")).is_err());
        assert!(iphoneos_deployment_target(Some("abc.def")).is_err());
        assert!(iphoneos_deployment_target(Some("13.abc")).is_err());
        assert!(iphoneos_deployment_target(Some("")).is_err());
    }

    #[test]
    fn test_extract_android_api_level() {
        assert_eq!(
            extract_android_api_level("aarch64-linux-android24-clang"),
            Some("24".to_string())
        );
        assert_eq!(
            extract_android_api_level("aarch64-unknown-linux-android30"),
            Some("30".to_string())
        );
        assert_eq!(extract_android_api_level("clang"), None);
    }

    #[test]
    fn test_aix_tag_from_lslpp_output_typical() {
        // Typical lslpp -Lqc bos.rte output on AIX 7.3 TL02 SP01, build-week 2419.
        // Format: filesystem:name:level:state:type:description:...:builddate
        let output =
            "/usr/lib/objrepos:bos.rte:7.3.2.1:COMMITTED:I:Base Operating System Runtime:2419\n";
        assert_eq!(
            aix_tag_from_lslpp_output(output).unwrap(),
            "aix_7302_2419_64"
        );
    }

    #[test]
    fn test_aix_tag_from_lslpp_output_aix61() {
        // AIX 6.1 TL07, build-week 1415, 64-bit — matches CPython docs example.
        let output =
            "/usr/lib/objrepos:bos.rte:6.1.7.2:COMMITTED:I:Base Operating System Runtime:1415\n";
        assert_eq!(
            aix_tag_from_lslpp_output(output).unwrap(),
            "aix_6107_1415_64"
        );
    }

    #[test]
    fn test_aix_tag_from_lslpp_output_tl_zero_padded() {
        // TL single digit must be zero-padded to two digits in the tag.
        let output =
            "/usr/lib/objrepos:bos.rte:7.3.1.0:COMMITTED:I:Base Operating System Runtime:2312\n";
        assert_eq!(
            aix_tag_from_lslpp_output(output).unwrap(),
            "aix_7301_2312_64"
        );
    }

    #[test]
    fn test_aix_tag_from_lslpp_output_missing_builddate_falls_back() {
        // When the builddate field is absent or non-numeric, CPython falls back to 9988.
        let output =
            "/usr/lib/objrepos:bos.rte:7.3.2.0:COMMITTED:I:Base Operating System Runtime:\n";
        assert_eq!(
            aix_tag_from_lslpp_output(output).unwrap(),
            "aix_7302_9988_64"
        );
    }

    #[test]
    fn test_aix_tag_from_lslpp_output_extra_fields_before_builddate() {
        // Additional colon-separated fields between description and builddate
        // are fine; builddate is always the last field.
        let output =
            "/usr/lib/objrepos:bos.rte:7.3.2.0:COMMITTED:I:Base OS Runtime:extra:field:2419\n";
        assert_eq!(
            aix_tag_from_lslpp_output(output).unwrap(),
            "aix_7302_2419_64"
        );
    }

    #[test]
    fn test_aix_tag_from_lslpp_output_too_few_fields_is_error() {
        assert!(aix_tag_from_lslpp_output("bos.rte:7.3.2.0\n").is_err());
        assert!(aix_tag_from_lslpp_output("").is_err());
    }

    #[test]
    fn test_aix_tag_from_lslpp_output_bad_vrmf_is_error() {
        // VRMF with fewer than three components.
        let output =
            "/usr/lib/objrepos:bos.rte:7.3:COMMITTED:I:Base Operating System Runtime:2419\n";
        assert!(aix_tag_from_lslpp_output(output).is_err());
    }

    #[test]
    fn test_aix_tag_from_lslpp_output_non_numeric_vrmf_is_error() {
        let output =
            "/usr/lib/objrepos:bos.rte:x.y.z.0:COMMITTED:I:Base Operating System Runtime:2419\n";
        assert!(aix_tag_from_lslpp_output(output).is_err());
    }

    #[test]
    fn test_linux_platform_tag_skips_disallowed_legacy_manylinux_aliases() {
        let make_linux = |triple: &str| {
            let mut t = Target::from_resolved_target_triple(triple).unwrap();
            t.set_cross_compiling(true);
            t
        };

        let riscv = make_linux("riscv64gc-unknown-linux-gnu");
        let tags = super::get_platform_tag_with_env(
            &riscv,
            &[PlatformTag::manylinux2014()],
            false,
            MacosDeploymentTargets::default(),
            Path::new("."),
            false,
            |_| None,
        )
        .unwrap();
        assert_eq!(tags, BTreeSet::from(["manylinux_2_17_riscv64".to_string()]));

        let x86_64 = make_linux("x86_64-unknown-linux-gnu");
        let tags = super::get_platform_tag_with_env(
            &x86_64,
            &[PlatformTag::manylinux2014()],
            false,
            MacosDeploymentTargets::default(),
            Path::new("."),
            false,
            |_| None,
        )
        .unwrap();
        assert_eq!(
            tags,
            BTreeSet::from([
                "manylinux2014_x86_64".to_string(),
                "manylinux_2_17_x86_64".to_string(),
            ])
        );

        let aarch64 = make_linux("aarch64-unknown-linux-gnu");
        let tags = super::get_platform_tag_with_env(
            &aarch64,
            &[PlatformTag::manylinux2010()],
            false,
            MacosDeploymentTargets::default(),
            Path::new("."),
            false,
            |_| None,
        )
        .unwrap();
        assert_eq!(tags, BTreeSet::from(["manylinux_2_12_aarch64".to_string()]));

        let ppc64 = make_linux("powerpc64-unknown-linux-gnu");
        let tags = super::get_platform_tag_with_env(
            &ppc64,
            &[PlatformTag::manylinux2014()],
            false,
            MacosDeploymentTargets::default(),
            Path::new("."),
            false,
            |_| None,
        )
        .unwrap();
        assert_eq!(
            tags,
            BTreeSet::from([
                "manylinux2014_ppc64".to_string(),
                "manylinux_2_17_ppc64".to_string(),
            ])
        );

        let ppc64le = make_linux("powerpc64le-unknown-linux-gnu");
        let tags = super::get_platform_tag_with_env(
            &ppc64le,
            &[PlatformTag::manylinux2014()],
            false,
            MacosDeploymentTargets::default(),
            Path::new("."),
            false,
            |_| None,
        )
        .unwrap();
        assert_eq!(
            tags,
            BTreeSet::from([
                "manylinux2014_ppc64le".to_string(),
                "manylinux_2_17_ppc64le".to_string(),
            ])
        );
    }

    #[test]
    fn test_macos_platform_tag_universal2_and_deployment_targets() {
        let deploy_targets = MacosDeploymentTargets {
            x86_64: Some("10.15"),
            arm64: Some("12.3"),
        };

        for triple in ["x86_64-apple-darwin", "aarch64-apple-darwin"] {
            let target = Target::from_resolved_target_triple(triple).unwrap();
            let tags = super::get_platform_tag_with_env(
                &target,
                &[],
                true,
                deploy_targets,
                Path::new("."),
                false,
                |_| None,
            )
            .unwrap();
            assert_eq!(
                tags,
                BTreeSet::from([
                    "macosx_10_15_universal2".to_string(),
                    "macosx_10_15_x86_64".to_string(),
                    "macosx_12_0_arm64".to_string(),
                ])
            );
        }

        let x86 = Target::from_resolved_target_triple("x86_64-apple-darwin").unwrap();
        assert_eq!(
            super::get_platform_tag_with_env(
                &x86,
                &[],
                false,
                deploy_targets,
                Path::new("."),
                false,
                |_| None,
            )
            .unwrap(),
            BTreeSet::from(["macosx_10_15_x86_64".to_string()])
        );
        let arm = Target::from_resolved_target_triple("aarch64-apple-darwin").unwrap();
        assert_eq!(
            super::get_platform_tag_with_env(
                &arm,
                &[],
                false,
                deploy_targets,
                Path::new("."),
                false,
                |_| None,
            )
            .unwrap(),
            BTreeSet::from(["macosx_12_0_arm64".to_string()])
        );
    }

    #[test]
    fn test_probe_rustc_macosx_target_version_removes_env_override() {
        let rustc = env::var_os("RUSTC")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "rustc".into());

        // Both rustc probe commands must explicitly strip MACOSX_DEPLOYMENT_TARGET
        // so caller environment overrides never pollute the rustc baseline version.
        for target in ["x86_64-apple-darwin", "aarch64-apple-darwin"] {
            for cmd in [
                super::rustc_deployment_target_command(&rustc, target),
                super::rustc_target_spec_command(&rustc, target),
            ] {
                let removed = cmd
                    .get_envs()
                    .any(|(k, v)| k == "MACOSX_DEPLOYMENT_TARGET" && v.is_none());
                assert!(
                    removed,
                    "expected MACOSX_DEPLOYMENT_TARGET to be removed on {cmd:?}"
                );
            }
        }

        let x86 = probe_rustc_macosx_target_version(&rustc, "x86_64-apple-darwin").unwrap();
        let arm = probe_rustc_macosx_target_version(&rustc, "aarch64-apple-darwin").unwrap();
        assert!(x86 < (15, 0), "expected default < 15.0, got {x86:?}");
        assert_eq!(arm, (11, 0));
    }

    #[test]
    fn test_android_ios_and_freebsd_platform_tags() {
        let env_map = |key: &str| match key {
            "ANDROID_API_LEVEL" => Some("24".to_string()),
            "MATURIN_FREEBSD_VERSION" => Some("13.5-STABLE".to_string()),
            _ => None,
        };

        // Android
        for (triple, expected) in [
            ("aarch64-linux-android", "android_24_arm64_v8a"),
            ("armv7-linux-androideabi", "android_24_armeabi_v7a"),
            ("i686-linux-android", "android_24_x86"),
            ("x86_64-linux-android", "android_24_x86_64"),
        ] {
            let target = Target::from_resolved_target_triple(triple).unwrap();
            assert_eq!(
                super::get_platform_tag_with_env(
                    &target,
                    &[],
                    false,
                    MacosDeploymentTargets::default(),
                    Path::new("."),
                    false,
                    env_map,
                )
                .unwrap(),
                BTreeSet::from([expected.to_string()]),
                "{triple}"
            );
        }

        // iOS (x86_64 is always simulator)
        for (triple, expected) in [
            ("x86_64-apple-ios", "ios_13_0_x86_64_iphonesimulator"),
            ("aarch64-apple-ios-sim", "ios_13_0_arm64_iphonesimulator"),
            ("aarch64-apple-ios", "ios_13_0_arm64_iphoneos"),
        ] {
            let target = Target::from_resolved_target_triple(triple).unwrap();
            assert_eq!(
                super::get_platform_tag_with_env(
                    &target,
                    &[],
                    false,
                    MacosDeploymentTargets::default(),
                    Path::new("."),
                    false,
                    env_map,
                )
                .unwrap(),
                BTreeSet::from([expected.to_string()]),
                "{triple}"
            );
        }

        // FreeBSD: lowercase release & PowerPC machine name
        for (triple, expected) in [
            ("x86_64-unknown-freebsd", "freebsd_13_5_stable_amd64"),
            ("aarch64-unknown-freebsd", "freebsd_13_5_stable_arm64"),
            ("powerpc-unknown-freebsd", "freebsd_13_5_stable_powerpc"),
            ("powerpc64-unknown-freebsd", "freebsd_13_5_stable_powerpc"),
            ("powerpc64le-unknown-freebsd", "freebsd_13_5_stable_powerpc"),
        ] {
            let target = Target::from_resolved_target_triple(triple).unwrap();
            assert_eq!(
                super::get_platform_tag_with_env(
                    &target,
                    &[],
                    false,
                    MacosDeploymentTargets::default(),
                    Path::new("."),
                    false,
                    env_map,
                )
                .unwrap(),
                BTreeSet::from([expected.to_string()]),
                "{triple}"
            );
        }
    }

    #[test]
    fn test_solaris_illumos_fallback_and_emcc_version_parsing() {
        assert_eq!(
            posix_fallback_platform_tag(Os::Solaris, "5.11", "i86pc").unwrap(),
            "solaris_2_11_i86pc_64bit"
        );
        assert_eq!(
            posix_fallback_platform_tag(Os::Illumos, "5.11", "i86pc").unwrap(),
            "solaris_2_11_i86pc_64bit"
        );
        for (triple, expected) in [
            ("x86_64-unknown-illumos", "solaris_2_11_i86pc_64bit"),
            ("x86_64-pc-solaris", "solaris_2_11_i86pc_64bit"),
            ("sparcv9-sun-solaris", "solaris_2_11_sun4v_64bit"),
        ] {
            let mut target = Target::from_resolved_target_triple(triple).unwrap();
            target.set_cross_compiling(true);
            let tags = super::get_platform_tag_with_env(
                &target,
                &[],
                false,
                MacosDeploymentTargets::default(),
                Path::new("."),
                false,
                |_| None,
            )
            .unwrap();
            assert_eq!(tags, BTreeSet::from([expected.to_string()]), "{triple}");
        }
        assert_eq!(parse_emcc_version("3.1.58-git\n"), "3.1.58");
        assert_eq!(parse_emcc_version("3.1.58\n"), "3.1.58");
    }
}
