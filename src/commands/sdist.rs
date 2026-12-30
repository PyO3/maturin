use anyhow::Result;
use std::path::PathBuf;
use tracing::instrument;

#[instrument(skip_all)]
pub fn sdist(manifest_path: Option<PathBuf>, out: Option<PathBuf>, vendor: bool) -> Result<()> {
    crate::commands::utils::build_sdist_from_manifest(manifest_path, out, false, vendor)?;
    Ok(())
}
