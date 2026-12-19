//! Vendor the final, possibly reduced workspace, without touching the source tree.

use super::{SdistContext, lockfile, strip_prefix_with_fallback};
use crate::module_writer::{file_permission_mode, permission_is_executable};
use crate::{SDistWriter, VirtualWriter};
use anyhow::{Context, Result, bail};
use std::env;
use std::process::Command;
use walkdir::WalkDir;

pub(super) fn add_dependencies(
    writer: &mut VirtualWriter<SDistWriter>,
    ctx: &SdistContext<'_>,
) -> Result<()> {
    let options = &ctx.project.cargo_options;
    if !options.config.is_empty() {
        bail!("`--vendor` does not support `tool.maturin.config`");
    }
    // Cargo may omit dotfiles from its package list. Check the source as well
    // as the archive, including the legacy config that takes precedence.
    for dir in ctx
        .abs_manifest_dir
        .ancestors()
        .take_while(|p| p.starts_with(&ctx.sdist_root))
        .chain([ctx.pyproject_dir.as_path()])
    {
        for name in [".cargo/config", ".cargo/config.toml"] {
            let path = dir.join(name);
            if path.try_exists()? || path.is_symlink() {
                bail!(
                    "`--vendor` conflicts with existing Cargo config `{}`",
                    path.display()
                );
            }
        }
    }

    // Keep the files alive until the virtual writer commits the archive.
    let stage = writer.temp_dir()?;
    writer.write_to_directory(stage.path())?;
    let root = stage.path().join(ctx.root_dir);
    for path in ["vendor", ".cargo/config", ".cargo/config.toml"] {
        if root.join(path).try_exists()? {
            bail!("`--vendor` conflicts with existing sdist path `{path}`");
        }
    }
    let workspace =
        strip_prefix_with_fallback(ctx.workspace_root.as_std_path(), &ctx.project_root)?;
    let lock = fs_err::read_to_string(root.join(workspace).join("Cargo.lock"))
        .context("`--vendor` requires Cargo.lock in the sdist")?;
    // Do not distribute machine-specific Git URLs or private registry details.
    let lock = lockfile::parse(&lock)?;
    for package in &lock.packages {
        if let Some(source) = &package.source
            && !source.is_default_registry()
        {
            bail!(
                "`--vendor` only supports crates.io and path dependencies (found `{}`)",
                package.name
            );
        }
    }

    if lock.packages.iter().all(|package| package.source.is_none()) {
        return Ok(());
    }

    let cargo = env::var_os("CARGO")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command
        .current_dir(&root)
        // Cargo's quiet mode suppresses the source replacement on stdout.
        .env("CARGO_TERM_QUIET", "false")
        .args([
            "vendor",
            "--locked",
            "--respect-source-config",
            "--manifest-path",
        ])
        .arg(ctx.relative_main_crate_manifest_dir.join("Cargo.toml"));
    if options.offline || options.frozen {
        command.arg("--offline");
    }
    // A relative destination makes Cargo's source replacement relocatable.
    let output = command
        .arg("vendor")
        .output()
        .context("Failed to run `cargo vendor`")?;
    if !output.status.success() {
        bail!(
            "`cargo vendor` failed: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    if output.stdout.is_empty() {
        bail!("`cargo vendor` did not emit a source replacement config");
    }
    writer.add_bytes_force(
        ctx.root_dir.join(".cargo/config.toml"),
        None,
        output.stdout,
        false,
    )?;
    for entry in WalkDir::new(root.join("vendor")) {
        let entry = entry?;
        if entry.file_type().is_dir() {
            continue;
        }
        let target = entry.path().strip_prefix(stage.path())?;
        if !entry.file_type().is_file() {
            bail!("Unsupported vendored file type at `{}`", target.display());
        }
        let executable = permission_is_executable(file_permission_mode(entry.path())?);
        // Excluding even a single file can invalidate Cargo's checksums.
        writer.add_file_force(target, entry.path(), executable)?;
    }
    Ok(())
}
