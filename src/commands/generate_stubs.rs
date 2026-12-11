use anyhow::Result;
use fs_err as fs;
use maturin::{BuildOptions, BuildOrchestrator, CargoOptions, PythonOptions, layout_stub_files};
use std::path::{Path, PathBuf};
use tracing::instrument;

#[instrument(skip_all)]
pub fn generate_stubs(
    output: PathBuf,
    python_options: PythonOptions,
    cargo_options: CargoOptions,
) -> Result<()> {
    let build_context = BuildOptions {
        python: python_options,
        cargo: cargo_options,
        generate_stubs: true,
        ..Default::default()
    }
    .into_build_context()
    .build()?;

    let orchestrator = BuildOrchestrator::new(&build_context);
    let stubs = orchestrator.generate_stubs()?;
    let project_layout = &build_context.project.project_layout;
    let laid_out = layout_stub_files(project_layout, stubs);

    // When writing a stub directory (pure Rust package or multi-file mixed stubs),
    // clear any stale stub files in the target directory before writing.
    let stale_dir = if project_layout.python_module.is_none() {
        Some(output.join(project_layout.module_dir()))
    } else if laid_out.len() > 1
        || laid_out.keys().next().is_some_and(|p| {
            p.starts_with(
                project_layout
                    .module_dir()
                    .join(&project_layout.extension_name),
            )
        })
    {
        Some(
            output
                .join(project_layout.module_dir())
                .join(&project_layout.extension_name),
        )
    } else {
        None
    };
    if let Some(dir) = stale_dir
        && dir.exists()
    {
        fs::remove_dir_all(&dir)?;
    }

    for (rel_path, content) in laid_out {
        write_stub(&output.join(rel_path), &content)?;
    }
    Ok(())
}

fn write_stub(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, content)?;
    Ok(())
}
