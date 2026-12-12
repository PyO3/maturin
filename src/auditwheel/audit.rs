use crate::target::Target;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

/// Get sysroot path from target C compiler
///
/// Currently only gcc is supported, clang doesn't have a `--print-sysroot` option
pub fn get_sysroot_path(target: &Target) -> Result<PathBuf> {
    use std::process::{Command, Stdio};

    if let Some(sysroot) = std::env::var_os("TARGET_SYSROOT").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(sysroot));
    }

    let host_triple = target.host_triple();
    let target_triple = target.target_triple();
    if host_triple != target_triple
        && (target.is_macos() || target.is_ios())
        && let Some(sdkroot) = std::env::var_os("SDKROOT").filter(|v| !v.is_empty())
    {
        return Ok(PathBuf::from(sdkroot));
    }
    if host_triple != target_triple {
        let mut build = cc::Build::new();
        build
            // Suppress cargo metadata for example env vars printing
            .cargo_metadata(false)
            // opt_level, host and target are required
            .opt_level(0)
            .host(host_triple)
            .target(target_triple);
        let compiler = build
            .try_get_compiler()
            .with_context(|| format!("Failed to get compiler for {target_triple}"))?;
        // Only GNU like compilers support `--print-sysroot`
        if !compiler.is_like_gnu() {
            return Ok(PathBuf::from("/"));
        }
        let path = compiler.path();
        let out = Command::new(path)
            .arg("--print-sysroot")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .with_context(|| format!("Failed to run `{} --print-sysroot`", path.display()))?;
        if out.status.success() {
            return parse_sysroot_output(&out.stdout);
        } else {
            bail!(
                "Failed to get the sysroot path: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }
    Ok(PathBuf::from("/"))
}

fn parse_sysroot_output(stdout: &[u8]) -> Result<PathBuf> {
    let sysroot = String::from_utf8(stdout.to_vec())
        .context("Failed to read the sysroot path")?
        .trim()
        .to_owned();
    if sysroot.is_empty() {
        Ok(PathBuf::from("/"))
    } else {
        Ok(PathBuf::from(sysroot))
    }
}

/// Compute the relative path from `from` to `to`.
///
/// Both inputs must be either absolute or relative — mixing them (e.g.
/// one absolute and one relative) would otherwise produce nonsense `..`
/// chains, since their components would never match and the entire `from`
/// tail would be turned into `..` segments. That feeds the RPATH math with
/// garbage, so reject it up front with a clear error.
pub fn relpath(to: &Path, from: &Path) -> Result<PathBuf> {
    let to_is_absolute = to.is_absolute();
    let from_is_absolute = from.is_absolute();
    if to_is_absolute != from_is_absolute {
        bail!(
            "cannot compute relative path between an absolute and a relative path: `{}` and `{}`",
            from.display(),
            to.display()
        );
    }
    let mut suffix_pos = 0;
    for (f, t) in from.components().zip(to.components()) {
        if f == t {
            suffix_pos += 1;
        } else {
            break;
        }
    }
    let mut result = PathBuf::new();
    for _ in from.components().skip(suffix_pos) {
        result.push("..");
    }
    for comp in to.components().skip(suffix_pos) {
        result.push(comp.as_os_str());
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::{parse_sysroot_output, relpath};
    use pretty_assertions::assert_eq;
    use std::path::{Path, PathBuf};

    #[test]
    fn test_relpath() {
        let cases = [
            ("", "", ""),
            ("/", "/usr", ".."),
            ("/", "/usr/lib", "../.."),
            ("pkg.libs", "pkg", "../pkg.libs"),
        ];
        for (to, from, expected) in cases {
            let to = Path::new(to);
            let from = Path::new(from);
            let result = relpath(to, from).unwrap();
            assert_eq!(result, Path::new(expected));
        }
    }

    #[test]
    fn test_relpath_rejects_mixed_absolute_and_relative() {
        let abs = Path::new(if cfg!(windows) {
            r"C:\usr\lib"
        } else {
            "/usr/lib"
        });
        let rel = Path::new("pkg.libs");

        let err1 = relpath(abs, rel).unwrap_err();
        assert!(
            err1.to_string()
                .contains("cannot compute relative path between an absolute and a relative path"),
            "unexpected error: {err1}"
        );
        let err2 = relpath(rel, abs).unwrap_err();
        assert!(
            err2.to_string()
                .contains("cannot compute relative path between an absolute and a relative path"),
            "unexpected error: {err2}"
        );
    }

    #[test]
    fn test_parse_sysroot_output() {
        assert_eq!(parse_sysroot_output(b"").unwrap(), PathBuf::from("/"));
        assert_eq!(parse_sysroot_output(b"   \n").unwrap(), PathBuf::from("/"));
        assert_eq!(
            parse_sysroot_output(b"/opt/aarch64-sysroot\n").unwrap(),
            PathBuf::from("/opt/aarch64-sysroot")
        );
        assert!(parse_sysroot_output(&[0xff]).is_err());
    }
}
