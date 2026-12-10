use crate::BuildContext;
use crate::module_writer::ModuleWriter;
#[cfg(feature = "sbom")]
use anyhow::anyhow;
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tracing::instrument;

#[cfg(feature = "sbom")]
use cargo_cyclonedx::config::SbomConfig as CyclonedxConfig;
#[cfg(feature = "sbom")]
use cargo_cyclonedx::generator::SbomGenerator;
#[cfg(feature = "sbom")]
use cyclonedx_bom::models::bom::SpecVersion;

/// Pre-generated SBOM data that can be reused across multiple wheel writes.
///
/// Since the Rust dependency graph is the same regardless of the target Python
/// interpreter, we generate the SBOM once per `BuildContext` build and reuse
/// the resulting bytes for every wheel.
pub struct SbomData {
    /// Generated Rust SBOM entries: (package_name, json_bytes).
    pub rust_sboms: Vec<(String, Vec<u8>)>,
}

impl SbomData {
    /// Generate Rust SBOMs from the build context.
    #[instrument(skip_all)]
    pub(crate) fn generate(context: &BuildContext) -> Result<Option<SbomData>> {
        // Check if Rust SBOM generation is explicitly disabled
        let rust_sbom_enabled = context.artifact.sbom.rust.unwrap_or(true);

        #[cfg(feature = "sbom")]
        {
            if !rust_sbom_enabled {
                return Ok(Some(SbomData {
                    rust_sboms: Vec::new(),
                }));
            }

            let config = CyclonedxConfig {
                target: Some(cargo_cyclonedx::config::Target::AllTargets),
                ..CyclonedxConfig::empty_config()
            };
            let metadata = context.project.cargo_metadata.as_ref().clone();
            // Captured before `create_sboms` consumes the metadata; used to
            // strip the absolute workspace path from generated SBOMs below.
            let workspace_root = metadata.workspace_root.clone();
            let sboms = SbomGenerator::create_sboms(metadata, &config)
                .map_err(|e| anyhow!("Failed to generate Rust SBOM: {}", e))?;

            let mut rust_sboms = Vec::new();
            for sbom in sboms {
                // Only keep the SBOM for the crate being built into a wheel.
                // Each member's SBOM already contains the full transitive
                // dependency graph, so filtering is safe.
                if sbom.package_name != context.project.crate_name {
                    continue;
                }
                let mut buf = Vec::new();
                sbom.bom
                    .output_as_json(&mut buf, SpecVersion::V1_5)
                    .map_err(|e| anyhow!("Failed to serialize SBOM: {}", e))?;
                // cargo-cyclonedx derives `bom-ref`/`ref` ids from Cargo
                // package IDs, which embed the absolute workspace path
                // (`path+file:///<workspace>#crate@version`). Strip the
                // workspace-root prefix so the SBOM — and therefore the
                // wheel — does not depend on the build directory.
                let buf = strip_workspace_root_from_sbom(&buf, workspace_root.as_std_path());
                rust_sboms.push((sbom.package_name, buf));
            }

            Ok(Some(SbomData { rust_sboms }))
        }

        #[cfg(not(feature = "sbom"))]
        {
            let _ = rust_sbom_enabled;
            Ok(None)
        }
    }

    /// Writes SBOMs into the wheel via the given writer.
    pub(crate) fn write(
        sbom_data: Option<&SbomData>,
        context: &BuildContext,
        writer: &mut impl ModuleWriter,
        dist_info_dir: &Path,
    ) -> Result<()> {
        // 1. Write pre-generated Rust SBOMs
        if let Some(data) = sbom_data {
            for (package_name, json_bytes) in &data.rust_sboms {
                let target = dist_info_dir.join(format!("sboms/{package_name}.cyclonedx.json"));
                writer.add_bytes(&target, None, json_bytes.clone(), false)?;
            }
        }

        // 2. Include additional SBOM files (only when explicitly configured)
        if let Some(include) = context.artifact.sbom.include.as_ref() {
            // Canonicalize project root once and enforce all includes stay within it.
            let project_root = context
                .project
                .project_layout
                .project_root
                .canonicalize()
                .context("Failed to canonicalize project root for SBOM includes")?;

            let mut seen_filenames = HashSet::new();
            for path in include {
                let resolved_path = resolve_sbom_include(path, &project_root)?;

                let filename = resolved_path.file_name().context("Invalid SBOM path")?;
                if !seen_filenames.insert(filename.to_os_string()) {
                    anyhow::bail!(
                        "Duplicate SBOM filename '{}' from include path '{}'. \
                         Multiple includes must have unique filenames.",
                        filename.to_string_lossy(),
                        path.display()
                    );
                }
                let target = dist_info_dir.join("sboms").join(filename);
                writer.add_file(&target, &resolved_path, false)?;
            }
        }

        Ok(())
    }
}

/// Validate and resolve an SBOM include path.
///
/// Absolute paths are used as-is (after canonicalization).
/// Relative paths are resolved against the project root and must stay within it.
///
/// Returns the canonicalized path on success.
pub(crate) fn resolve_sbom_include(path: &Path, project_root: &Path) -> Result<PathBuf> {
    let is_absolute = path.is_absolute();
    let resolved_path = if is_absolute {
        path.to_path_buf()
    } else {
        project_root.join(path)
    };

    let resolved_path = resolved_path.canonicalize().with_context(|| {
        format!(
            "Failed to canonicalize SBOM include path '{}'",
            resolved_path.display()
        )
    })?;

    // Only enforce the project-root constraint for relative paths
    // to prevent directory traversal (e.g. "../../etc/passwd").
    // Absolute paths are intentionally allowed to reference files
    // outside the project root.
    if !is_absolute && !resolved_path.starts_with(project_root) {
        anyhow::bail!(
            "SBOM include path '{}' escapes the project root '{}'",
            resolved_path.display(),
            project_root.display()
        );
    }

    Ok(resolved_path)
}

/// Strip the absolute `workspace_root` prefix from `path+file:///` ids in a
/// serialized CycloneDX SBOM.
///
/// cargo-cyclonedx builds `bom-ref`/`ref` identifiers from Cargo package IDs,
/// which for workspace members embed the absolute filesystem path, e.g.
/// `path+file:///home/ci/build/myproj/crates/app#app@1.0.0`. That makes the
/// SBOM — and the wheel containing it — differ between build directories
/// and leaks the build machine's path into published wheels.
///
/// Replacing `path+file:///<workspace_root>` with `path+file://` plus the
/// workspace-relative remainder (`.` for the workspace root itself) keeps
/// sub-paths distinguishable for workspace members while making the output
/// reproducible from any build directory. The replacement is purely textual
/// on the serialized JSON so the output is otherwise byte-identical.
///
/// A path-component boundary is required after the root (end of the id
/// segment, `/`, `#` or whitespace), so a root of `/tmp/repro/a` never
/// matches `/tmp/repro/ab`. Windows roots (`C:\\...`) are matched against
/// their forward-slash URL form (`C:/...`).
fn strip_workspace_root_from_sbom(json: &[u8], workspace_root: &Path) -> Vec<u8> {
    // Skip the empty root component produced by a leading `/` on Unix.
    let root_str = workspace_root.to_string_lossy().replace('\\', "/");
    let root_str = root_str.trim_end_matches('/').trim_start_matches('/');
    if root_str.is_empty() {
        return json.to_vec();
    }
    // `path+file:///<root>` as it appears in the serialized JSON.
    let needle = format!("path+file:///{root_str}");
    let needle = needle.as_bytes();
    if json.windows(needle.len()).all(|w| w != needle) {
        return json.to_vec();
    }
    let mut out = Vec::with_capacity(json.len());
    let mut i = 0;
    while i < json.len() {
        if json[i..].starts_with(needle) {
            let after = i + needle.len();
            let boundary_ok = after >= json.len()
                || matches!(
                    json[after],
                    b'/' | b'#' | b' ' | b'"' | b'\\' | b'\t' | b'\n'
                );
            if boundary_ok {
                out.extend_from_slice(b"path+file://");
                // At the workspace root itself, keep an explicit `.` segment
                // (mirroring cargo-cyclonedx's relative `file://.` purls);
                // below the root, drop the leading `/` of the remainder.
                match json.get(after) {
                    Some(b'/') => i = after + 1,
                    _ => {
                        out.push(b'.');
                        i = after;
                    }
                }
                continue;
            }
        }
        out.push(json[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs_err as fs;
    use tempfile::tempdir;

    #[test]
    fn test_reject_path_escaping_project_root() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let result = resolve_sbom_include(Path::new("../../etc/passwd"), &root);
        assert!(result.is_err());
    }

    #[test]
    fn test_accept_valid_relative_path() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let sbom_file = root.join("my_sbom.json");
        fs::write(&sbom_file, "{}").unwrap();
        let result = resolve_sbom_include(Path::new("my_sbom.json"), &root).unwrap();
        assert_eq!(result, sbom_file);
    }

    #[test]
    fn test_accept_nested_path() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let nested = root.join("sboms/vendor");
        fs::create_dir_all(&nested).unwrap();
        let sbom_file = nested.join("report.json");
        fs::write(&sbom_file, "{}").unwrap();
        let result = resolve_sbom_include(Path::new("sboms/vendor/report.json"), &root).unwrap();
        assert_eq!(result, sbom_file);
    }

    #[test]
    fn test_accept_absolute_path_outside_root() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let outside = tempdir().unwrap();
        let outside_file = outside.path().join("external.json");
        fs::write(&outside_file, "{}").unwrap();
        let result = resolve_sbom_include(&outside_file, &root).unwrap();
        assert_eq!(result, outside_file.canonicalize().unwrap());
    }
    #[test]
    fn test_reject_nonexistent_path() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let result = resolve_sbom_include(Path::new("does_not_exist.json"), &root);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Failed to canonicalize")
        );
    }

    #[test]
    fn test_strip_workspace_root_from_bom_refs() {
        let root = Path::new("/tmp/repro/a");
        let json = br#"{
  "bom-ref": "path+file:///tmp/repro/a#hello-sbom@0.1.0",
  "components": [
    { "bom-ref": "path+file:///tmp/repro/a#hello-sbom@0.1.0 bin-target-0" }
  ],
  "ref": "path+file:///tmp/repro/a#hello-sbom@0.1.0"
}"#;
        let out = strip_workspace_root_from_sbom(json, root);
        let expected = br#"{
  "bom-ref": "path+file://.#hello-sbom@0.1.0",
  "components": [
    { "bom-ref": "path+file://.#hello-sbom@0.1.0 bin-target-0" }
  ],
  "ref": "path+file://.#hello-sbom@0.1.0"
}"#;
        assert_eq!(out, expected);
    }

    #[test]
    fn test_strip_workspace_root_keeps_subpath_reproducible() {
        // Workspace member in a subdirectory: stripping the workspace root
        // leaves the same relative subpath from any build directory.
        let root = Path::new("/home/ci/work/myproj");
        let json = br#"{"bom-ref": "path+file:///home/ci/work/myproj/crates/app#app@1.0.0"}"#;
        let out = strip_workspace_root_from_sbom(json, root);
        assert_eq!(out, br#"{"bom-ref": "path+file://crates/app#app@1.0.0"}"#);
        // Same crate built at a different absolute location yields identical output.
        let other_root = Path::new("/tmp/other");
        let other_json = br#"{"bom-ref": "path+file:///tmp/other/crates/app#app@1.0.0"}"#;
        assert_eq!(strip_workspace_root_from_sbom(other_json, other_root), out);
    }

    #[test]
    fn test_strip_workspace_root_noop_without_match() {
        let root = Path::new("/tmp/repro/a");
        let json = br#"{"bom-ref": "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0", "purl": "pkg:cargo/hello-sbom@0.1.0?download_url=file://.#src/main.rs", "bom-ref2": "path+file:///tmp/other#x@1.0"}"#;
        assert_eq!(strip_workspace_root_from_sbom(json, root), json.to_vec());
    }

    #[test]
    fn test_strip_workspace_root_boundary_safe() {
        // `/tmp/repro/ab` must not be stripped by root `/tmp/repro/a`.
        let root = Path::new("/tmp/repro/a");
        let json = br#"{"bom-ref": "path+file:///tmp/repro/ab#x@1.0"}"#;
        assert_eq!(strip_workspace_root_from_sbom(json, root), json.to_vec());
    }

    #[test]
    fn test_strip_workspace_root_windows_style() {
        let root = Path::new(r"C:\Users\ci\work\proj");
        let json = br#"{"bom-ref": "path+file:///C:/Users/ci/work/proj#app@1.0.0"}"#;
        let out = strip_workspace_root_from_sbom(json, root);
        assert_eq!(out, br#"{"bom-ref": "path+file://.#app@1.0.0"}"#);
    }
}
