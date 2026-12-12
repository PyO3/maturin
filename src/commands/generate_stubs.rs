use anyhow::Result;
use fs_err as fs;
use maturin::{BuildOptions, BuildOrchestrator, CargoOptions, PythonOptions};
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
    let stub_layout = build_context.project.project_layout.stub_layout();
    let laid_out = stub_layout.layout_generated_files(stubs);

    // When writing a stub directory (wrapped package or multi-file extension stubs),
    // clear any stale stub files in the target directory before writing.
    if let Some(rel_dir) = stub_layout.stale_directory(&laid_out) {
        let dir = output.join(rel_dir);
        if dir.exists() {
            fs::remove_dir_all(&dir)?;
        }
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
