use super::{compile_targets, ensure_target_maturin_dir, missing_cdylib_error};
use crate::artifact::{BuildArtifact, CargoOutputState, ThinArtifact};
use crate::compile::CompileResult;
use crate::pgo::PgoPhase;
use crate::{BuildContext, PythonInterpreter, Target};
use anyhow::{Context, Result, anyhow};
use cargo_metadata::CrateType;
use fat_macho::FatWriter;
use fs_err as fs;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// Build an universal2 wheel for macos which contains both an x86 and an aarch64 binary
pub(super) fn compile_universal2(
    context: &BuildContext,
    python_interpreter: Option<&PythonInterpreter>,
    targets: &[cargo_metadata::Target],
    pgo_phase: Option<&PgoPhase>,
) -> Result<CompileResult> {
    let mut aarch64_context = context.clone();
    aarch64_context.project.target = Target::from_resolved_target_triple("aarch64-apple-darwin")?;

    let aarch64_result = compile_targets(&aarch64_context, python_interpreter, targets, pgo_phase)
        .context("Failed to build a aarch64 library through cargo")?;
    let mut x86_64_context = context.clone();
    x86_64_context.project.target = Target::from_resolved_target_triple("x86_64-apple-darwin")?;

    let x86_64_result = compile_targets(&x86_64_context, python_interpreter, targets, pgo_phase)
        .context("Failed to build a x86_64 library through cargo")?;

    let mut universal_artifacts = Vec::with_capacity(targets.len());
    let build_type = if context.project.bridge().is_bin() {
        CrateType::Bin
    } else {
        CrateType::CDyLib
    };
    for (aarch64_artifact, x86_64_artifact) in aarch64_result
        .artifacts
        .iter()
        .zip(&x86_64_result.artifacts)
    {
        let aarch64_artifact = aarch64_artifact.get(&build_type).cloned().ok_or_else(|| {
            if build_type == CrateType::CDyLib {
                missing_cdylib_error(Some("aarch64"))
            } else {
                anyhow!("Cargo didn't build an aarch64 bin.")
            }
        })?;
        let x86_64_artifact = x86_64_artifact.get(&build_type).cloned().ok_or_else(|| {
            if build_type == CrateType::CDyLib {
                missing_cdylib_error(Some("x86_64"))
            } else {
                anyhow!("Cargo didn't build a x86_64 bin.")
            }
        })?;
        // Create a universal2 dylib without clobbering either thin binary.
        // Only strip `aarch64-apple-darwin` within `target_dir` so an ancestor
        // directory sharing that name is never stripped.
        let mut output_path = aarch64_artifact
            .path
            .strip_prefix(&context.project.target_dir)
            .ok()
            .and_then(|rel| {
                let mut comps = rel.components();
                match comps.next() {
                    Some(std::path::Component::Normal(s)) if s == "aarch64-apple-darwin" => {
                        Some(context.project.target_dir.join(comps.as_path()))
                    }
                    _ => None,
                }
            })
            .unwrap_or_else(|| aarch64_artifact.path.clone());
        if output_path == aarch64_artifact.path {
            let file_name = aarch64_artifact
                .path
                .file_name()
                .context("aarch64 artifact path has no file name")?;
            output_path = ensure_target_maturin_dir(&context.project.target_dir)?
                .join("universal2")
                .join(file_name);
        }
        if let Some(parent) = output_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut writer = FatWriter::new();
        let aarch64_file = fs::read(&aarch64_artifact.path)?;
        let x86_64_file = fs::read(&x86_64_artifact.path)?;
        writer
            .add(aarch64_file)
            .map_err(|e| anyhow!("Failed to add aarch64 cdylib: {:?}", e))?;
        writer
            .add(x86_64_file)
            .map_err(|e| anyhow!("Failed to add x86_64 cdylib: {:?}", e))?;
        writer
            .write_to_file(&output_path)
            .map_err(|e| anyhow!("Failed to create universal cdylib: {:?}", e))?;

        let mut result = HashMap::new();
        // Union linked_paths from both architectures for editable installs
        // (patch_editable uses these to set RPATH to cargo target dirs).
        // Use a HashSet to deduplicate in O(n) instead of O(n²).
        let mut seen_paths: HashSet<&str> = HashSet::new();
        let mut linked_paths = Vec::new();
        for p in aarch64_artifact
            .linked_paths
            .iter()
            .chain(&x86_64_artifact.linked_paths)
        {
            if seen_paths.insert(p.as_str()) {
                linked_paths.push(p.clone());
            }
        }
        // Store per-arch thin binaries for accurate dependency analysis.
        // Each arch may have different dependencies (e.g., arch-specific
        // native libraries), and lddtree can only analyze one arch at a time.
        let thin_artifacts = vec![
            ThinArtifact {
                arch: "arm64".to_string(),
                path: aarch64_artifact.path.clone(),
                linked_paths: aarch64_artifact.linked_paths.clone(),
            },
            ThinArtifact {
                arch: "x86_64".to_string(),
                path: x86_64_artifact.path.clone(),
                linked_paths: x86_64_artifact.linked_paths.clone(),
            },
        ];
        let universal_artifact = BuildArtifact {
            path: output_path,
            import_lib_path: None,
            debuginfo_path: None,
            linked_paths,
            thin_artifacts,
            staging: CargoOutputState::NotStaged,
        };
        result.insert(build_type.clone(), universal_artifact);
        universal_artifacts.push(result);
    }
    // Note: we use x86_64 OUT_DIR paths for universal2 builds.
    // OUT_DIR files are expected to be architecture-independent (e.g. generated
    // Python code or data); architecture-specific generated files are not
    // supported in universal2 mode.
    Ok(CompileResult {
        artifacts: universal_artifacts,
        out_dirs: x86_64_result.out_dirs,
    })
}
