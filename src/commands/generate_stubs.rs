use anyhow::Result;
use maturin::{BuildOptions, BuildOrchestrator, CargoOptions, PythonOptions};
use std::path::PathBuf;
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
    build_context
        .project
        .project_layout
        .write_stubs(&output, stubs)
}
