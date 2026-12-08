//! Identify which OS package provides a shared library file.
//!
//! This is a Rust port of Python auditwheel's `_vendor/whichprovides` module.
//! It queries the system package manager (dpkg, rpm, apk) to discover which
//! OS-level package "owns" a given file path, then returns a typed record
//! containing the package name, version, distro, and a Package URL (PURL).
//!
//! # Differences from Python auditwheel
//!
//! * **No `apt-file` provider** – Python auditwheel includes an `AptFileProvider`
//!   as a slow fallback for Debian-family systems.  We omit it because `dpkg -S`
//!   already covers all *installed* packages (which is the relevant set during
//!   `auditwheel repair` — the library must be present on disk to be grafted).
//!
//! * **Cross-compilation sysroot awareness** – Python auditwheel always runs
//!   natively inside a manylinux/musllinux container.  Maturin can cross-compile
//!   from a host machine using a foreign sysroot.  When a sysroot is provided:
//!
//!   - Library paths are first queried as-is (they may live in a dpkg multiarch
//!     directory like `/usr/aarch64-linux-gnu/lib/` which dpkg tracks natively).
//!   - If that fails and the path starts with the sysroot prefix, the prefix is
//!     stripped and the host-relative path (e.g. `/usr/lib/...`) is tried instead.
//!   - The distro ID is read from `<sysroot>/etc/os-release` when the sysroot
//!     differs from `/`, falling back to the host's `/etc/os-release`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use once_cell::sync::Lazy;
use regex::Regex;

static OS_RELEASE_ID_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r#"(?m)^ID=(?:"([^"]*)"|(.*))\s*$"#).unwrap());
static DPKG_SEARCH_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^([^:]+):").unwrap());
static DPKG_VERSION_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?m)^Version:\s*(\S+)").unwrap());
static APK_WHO_OWNS_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r" is owned by (.+)-(\d[^\s]*)$").unwrap());

/// Information about the OS package that provides a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvidedBy {
    /// Package type identifier (e.g. "deb", "rpm", "apk").
    pub package_type: String,
    /// Package name as reported by the package manager.
    pub package_name: String,
    /// Package version string.
    pub package_version: String,
    /// Distro identifier from `/etc/os-release` `ID=` (e.g. "ubuntu", "alpine").
    pub distro: Option<String>,
}

impl ProvidedBy {
    /// Returns a [Package URL (PURL)](https://github.com/package-url/purl-spec)
    /// for this package: `pkg:<type>[/<distro>]/<name>@<version>`.
    pub fn purl(&self) -> String {
        let mut s = format!("pkg:{}/", self.package_type);
        if let Some(distro) = &self.distro {
            s.push_str(&purl_encode(distro));
            s.push('/');
        }
        s.push_str(&purl_encode(&self.package_name));
        s.push('@');
        s.push_str(&purl_encode(&self.package_version));
        s
    }
}

/// Percent-encode a value for use in a PURL component.
pub(super) fn purl_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Provider implementations
// ---------------------------------------------------------------------------

/// Try `dpkg -S <path>` then `dpkg -s <package>` (Debian/Ubuntu), caching
/// package versions across libraries.
fn dpkg_provides(
    filepath: &str,
    distro: &str,
    sysroot: Option<&Path>,
    version_cache: &mut HashMap<String, Option<String>>,
) -> Option<ProvidedBy> {
    let mut search_cmd = Command::new("dpkg");
    if let Some(root) = sysroot {
        search_cmd.arg(format!("--root={}", root.display()));
    }
    let out = search_cmd.args(["-S", filepath]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first_line = stdout
        .lines()
        .find(|line| !line.starts_with("diversion "))?;
    let package_name = DPKG_SEARCH_RE
        .captures(first_line)?
        .get(1)?
        .as_str()
        .split(',')
        .next()?
        .trim();

    let version = if let Some(cached) = version_cache.get(package_name) {
        cached.clone()?
    } else {
        let mut status_cmd = Command::new("dpkg");
        if let Some(root) = sysroot {
            status_cmd.arg(format!("--root={}", root.display()));
        }
        let version = status_cmd
            .args(["-s", package_name])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| {
                let stdout = String::from_utf8_lossy(&out.stdout);
                DPKG_VERSION_RE
                    .captures(&stdout)
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str().to_string())
            });
        version_cache.insert(package_name.to_string(), version.clone());
        version?
    };

    Some(ProvidedBy {
        package_type: "deb".into(),
        package_name: package_name.into(),
        package_version: version,
        distro: Some(distro.into()),
    })
}

/// Try `rpm -qf` (RHEL/CentOS/Fedora/SUSE).
fn rpm_provides(filepath: &str, distro: &str, sysroot: Option<&Path>) -> Option<ProvidedBy> {
    let mut cmd = Command::new("rpm");
    if let Some(root) = sysroot {
        cmd.arg("--root").arg(root);
    }
    let out = cmd
        .args([
            "-qf",
            "--queryformat",
            "%{NAME} %{VERSION} %{RELEASE}",
            filepath,
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut parts = stdout.trim().splitn(3, ' ');
    let name = parts.next()?;
    let version = parts.next()?;
    let release = parts.next()?;

    Some(ProvidedBy {
        package_type: "rpm".into(),
        package_name: name.into(),
        package_version: format!("{version}-{release}"),
        distro: Some(distro.into()),
    })
}

/// Try `apk info --who-owns` (Alpine).
fn apk_provides(filepath: &str, distro: &str, sysroot: Option<&Path>) -> Option<ProvidedBy> {
    let mut cmd = Command::new("apk");
    if let Some(root) = sysroot {
        cmd.arg("--root").arg(root);
    }
    let out = cmd.args(["info", "--who-owns", filepath]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let caps = APK_WHO_OWNS_RE.captures(stdout.trim())?;

    Some(ProvidedBy {
        package_type: "apk".into(),
        package_name: caps[1].into(),
        package_version: caps[2].into(),
        distro: Some(distro.into()),
    })
}

#[derive(Clone, Copy)]
enum PackageManager {
    Dpkg,
    Rpm,
    Apk,
}

fn select_package_manager(distro: &str) -> Option<PackageManager> {
    let preferred = match distro {
        "debian" | "ubuntu" | "linuxmint" | "pop" | "kali" | "raspbian" => {
            Some(PackageManager::Dpkg)
        }
        "rhel"
        | "centos"
        | "fedora"
        | "almalinux"
        | "rocky"
        | "ol"
        | "opensuse"
        | "opensuse-leap"
        | "opensuse-tumbleweed"
        | "sles"
        | "amzn" => Some(PackageManager::Rpm),
        "alpine" | "postmarketos" | "chimera" => Some(PackageManager::Apk),
        _ => None,
    };
    let check = |pm: PackageManager| match pm {
        PackageManager::Dpkg => which::which("dpkg").is_ok(),
        PackageManager::Rpm => which::which("rpm").is_ok(),
        PackageManager::Apk => which::which("apk").is_ok(),
    };
    if let Some(pm) = preferred {
        return check(pm).then_some(pm);
    }
    [
        PackageManager::Dpkg,
        PackageManager::Rpm,
        PackageManager::Apk,
    ]
    .into_iter()
    .find(|&pm| check(pm))
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Identify which OS package provides each of the given file paths.
///
/// `sysroot` is the root directory used by `lddtree` for library resolution
/// (typically `/` for native builds or a cross-compiler sysroot path). When
/// the sysroot is not `/`, queries are scoped to `--root=<sysroot>` so host
/// packages are never misattributed to a target sysroot.
///
/// Paths whose owning package cannot be determined are silently omitted.
pub fn whichprovides(filepaths: &[PathBuf], sysroot: &Path) -> HashMap<PathBuf, ProvidedBy> {
    let mut results = HashMap::new();

    let canon_sysroot = sysroot.canonicalize().unwrap_or_else(|_| sysroot.into());
    let is_custom_sysroot = canon_sysroot != Path::new("/");

    // For custom sysroots, read only the sysroot's `/etc/os-release` so we never
    // mix host distro identity with target binaries.
    let distro = if is_custom_sysroot {
        read_os_release_id(&canon_sysroot.join("etc/os-release"))
    } else {
        read_os_release_id(Path::new("/etc/os-release"))
    };
    let Some(distro) = distro else {
        return results;
    };

    let Some(pm) = select_package_manager(&distro) else {
        return results;
    };

    let root_arg = is_custom_sysroot.then_some(canon_sysroot.as_path());
    let mut dpkg_version_cache = HashMap::new();

    for filepath in filepaths {
        let resolved = filepath.canonicalize().unwrap_or_else(|_| filepath.clone());
        let query_path = if is_custom_sysroot {
            let Ok(rel) = resolved.strip_prefix(&canon_sysroot) else {
                continue;
            };
            Path::new("/").join(rel)
        } else {
            resolved
        };
        let query_str = query_path.to_string_lossy();

        let provided_by = match pm {
            PackageManager::Dpkg => {
                dpkg_provides(&query_str, &distro, root_arg, &mut dpkg_version_cache)
            }
            PackageManager::Rpm => rpm_provides(&query_str, &distro, root_arg),
            PackageManager::Apk => apk_provides(&query_str, &distro, root_arg),
        };
        if let Some(provided_by) = provided_by {
            results.insert(filepath.clone(), provided_by);
        }
    }

    results
}

fn read_os_release_id(path: &Path) -> Option<String> {
    let content = fs_err::read_to_string(path).ok()?;
    let caps = OS_RELEASE_ID_RE.captures(&content)?;
    caps.get(1)
        .or_else(|| caps.get(2))
        .map(|m| m.as_str().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_purl_encode() {
        assert_eq!(purl_encode("zlib1g"), "zlib1g");
        assert_eq!(purl_encode("foo bar"), "foo%20bar");
        assert_eq!(purl_encode("a/b"), "a%2Fb");
    }

    #[test]
    fn test_purl_with_distro() {
        let p = ProvidedBy {
            package_type: "deb".into(),
            package_name: "zlib1g".into(),
            package_version: "1:1.2.11".into(),
            distro: Some("ubuntu".into()),
        };
        assert_eq!(p.purl(), "pkg:deb/ubuntu/zlib1g@1%3A1.2.11");
    }

    #[test]
    fn test_purl_without_distro() {
        let p = ProvidedBy {
            package_type: "rpm".into(),
            package_name: "zlib".into(),
            package_version: "1.2.11-31.el9".into(),
            distro: None,
        };
        assert_eq!(p.purl(), "pkg:rpm/zlib@1.2.11-31.el9");
    }

    #[test]
    fn test_whichprovides_empty_input() {
        assert!(whichprovides(&[], Path::new("/")).is_empty());
    }
}
