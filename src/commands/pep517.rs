use anyhow::{Context, Result, bail};
use clap::Subcommand;
use clap::builder::{OsStringValueParser, TypedValueParser as _};
use ignore::overrides::Override;
use maturin::{BuildOptions, BuildOrchestrator, PathWriter, VirtualWriter, write_dist_info};
use std::path::PathBuf;
use tracing::instrument;

use crate::commands::StripOption;

/// Parse an optional path argument while accepting an empty string (e.g.
/// `MATURIN_PEP517_RESULT_FILE=""` in the ambient environment) so clap's
/// `PathBufValueParser` does not reject it at CLI parse time.
fn optional_env_path_parser() -> impl clap::builder::TypedValueParser<Value = PathBuf> {
    OsStringValueParser::new().map(PathBuf::from)
}

fn non_empty_path(path: Option<PathBuf>) -> Option<PathBuf> {
    path.filter(|p| !p.as_os_str().is_empty())
}

/// Backend for the PEP 517 integration. Not for human consumption
///
/// The commands are meant to be called from the python PEP 517
#[derive(Debug, Subcommand)]
#[command(name = "pep517", hide = true)]
pub enum Pep517Command {
    /// The implementation of prepare_metadata_for_build_wheel
    #[command(name = "write-dist-info")]
    WriteDistInfo {
        #[command(flatten)]
        build_options: BuildOptions,
        /// The metadata_directory argument to prepare_metadata_for_build_wheel
        #[arg(long = "metadata-directory")]
        metadata_directory: PathBuf,
        #[command(flatten)]
        strip_opt: StripOption,
        /// Build with Profile-Guided Optimization (PGO)
        #[arg(long, env = "MATURIN_PGO", value_parser = clap::builder::FalseyValueParser::new())]
        pgo: bool,
        /// Optional path to write the result filename to (structured PEP 517 IPC)
        #[arg(
            long = "result-file",
            env = "MATURIN_PEP517_RESULT_FILE",
            value_parser = optional_env_path_parser()
        )]
        result_file: Option<PathBuf>,
    },
    #[command(name = "build-wheel")]
    /// Implementation of build_wheel
    BuildWheel {
        #[command(flatten)]
        build_options: BuildOptions,
        #[command(flatten)]
        strip_opt: StripOption,
        /// Build with Profile-Guided Optimization (PGO)
        #[arg(long, env = "MATURIN_PGO", value_parser = clap::builder::FalseyValueParser::new())]
        pgo: bool,
        /// Build editable wheels
        #[arg(long)]
        editable: bool,
        /// Pre-generated metadata directory from prepare_metadata_for_build_wheel
        #[arg(
            long = "metadata-directory",
            env = "MATURIN_PEP517_METADATA_DIR",
            value_parser = optional_env_path_parser()
        )]
        metadata_directory: Option<PathBuf>,
        /// Optional path to write the built wheel path to (structured PEP 517 IPC)
        #[arg(
            long = "result-file",
            env = "MATURIN_PEP517_RESULT_FILE",
            value_parser = optional_env_path_parser()
        )]
        result_file: Option<PathBuf>,
    },
    /// The implementation of build_sdist
    #[command(name = "write-sdist")]
    WriteSDist {
        /// The sdist_directory argument to build_sdist
        #[arg(long = "sdist-directory")]
        sdist_directory: PathBuf,
        #[arg(short = 'm', long = "manifest-path", value_name = "PATH")]
        /// The path to the Cargo.toml
        manifest_path: Option<PathBuf>,
        /// Optional path to write the built sdist filename to (structured PEP 517 IPC)
        #[arg(
            long = "result-file",
            env = "MATURIN_PEP517_RESULT_FILE",
            value_parser = optional_env_path_parser()
        )]
        result_file: Option<PathBuf>,
    },
}

/// Ensure a PEP 517 hook is scoped to the single interpreter running pip.
///
/// Duplicate interpreter paths can be supplied when user-set
/// `MATURIN_PEP517_ARGS=--interpreter ...` combines with the auto-injected
/// interpreter, so collapse duplicates first. Only genuinely different
/// interpreters should error here, before later hook code can panic.
fn require_single_interpreter(opts: &mut BuildOptions, cmd: &str) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    opts.python.interpreter.retain(|p| seen.insert(p.clone()));
    if opts.python.interpreter.len() > 1 {
        bail!(
            "`maturin pep517 {cmd}` expects exactly one --interpreter, got {}: {:?}",
            opts.python.interpreter.len(),
            opts.python.interpreter,
        );
    }
    Ok(())
}

#[derive(serde::Serialize)]
struct Pep517Result<'a> {
    artifact: &'a str,
}

fn emit_result(artifact: &str, result_file: Option<&std::path::Path>) -> Result<()> {
    if let Some(path) = result_file {
        let json = serde_json::to_string(&Pep517Result { artifact })?;
        fs_err::write(path, json)?;
    }
    println!("{artifact}");
    Ok(())
}

/// Dispatches into the native implementations of the PEP 517 functions
///
/// The return value is written as JSON (`{"artifact": "..."}`) to
/// `MATURIN_PEP517_RESULT_FILE` when set (and also printed as the last line
/// of stdout for compatibility with older Python shims).
#[instrument(skip_all)]
pub fn pep517(subcommand: Pep517Command) -> Result<()> {
    match subcommand {
        Pep517Command::WriteDistInfo {
            mut build_options,
            metadata_directory,
            strip_opt,
            pgo,
            result_file,
        } => {
            require_single_interpreter(&mut build_options, "write-dist-info")?;
            let context = build_options
                .into_build_context()
                .strip(strip_opt.strip)
                .editable(false)
                .pgo(pgo)
                .default_profile("release")
                .build()?;

            let mut writer =
                VirtualWriter::new(PathWriter::from_path(metadata_directory), Override::empty());

            let orchestrator = BuildOrchestrator::new(&context);
            let dist_info_dir = write_dist_info(
                &mut writer,
                &context.project.project_layout.project_root,
                &context.project.metadata24,
                &orchestrator.tags_from_bridge()?,
            )?;
            writer.finish()?;
            let result_file = non_empty_path(result_file);
            emit_result(&dist_info_dir.display().to_string(), result_file.as_deref())?;
        }
        Pep517Command::BuildWheel {
            mut build_options,
            strip_opt,
            pgo,
            editable,
            metadata_directory,
            result_file,
        } => {
            let metadata_directory = non_empty_path(metadata_directory);
            let result_file = non_empty_path(result_file);
            require_single_interpreter(&mut build_options, "build-wheel")?;
            let build_context = build_options
                .into_build_context()
                .strip(strip_opt.strip)
                .editable(editable)
                .pgo(pgo)
                .pre_existing_metadata_dir(metadata_directory)
                .default_profile("release")
                .build()?;

            let orchestrator = BuildOrchestrator::new(&build_context);
            let wheels = orchestrator.build_wheels()?;
            if wheels.len() != 1 {
                bail!(
                    "expected exactly one wheel to be built, got {}: {:?}",
                    wheels.len(),
                    wheels
                        .iter()
                        .map(|wheel| wheel.path.display().to_string())
                        .collect::<Vec<_>>(),
                );
            }
            let wheel_path = wheels[0].path.to_str().with_context(|| {
                format!(
                    "wheel path is not valid UTF-8: {}",
                    wheels[0].path.display()
                )
            })?;
            emit_result(wheel_path, result_file.as_deref())?;
        }
        Pep517Command::WriteSDist {
            sdist_directory,
            manifest_path,
            result_file,
        } => {
            let sdist_path = crate::commands::utils::build_sdist_from_manifest(
                manifest_path,
                Some(sdist_directory),
                // Always package optional path dependencies (see `build_sdist_from_manifest`).
                true,
                false,
            )?;
            let filename = sdist_path
                .file_name()
                .and_then(|n| n.to_str())
                .with_context(|| {
                    format!(
                        "sdist filename is not valid UTF-8: {}",
                        sdist_path.display()
                    )
                })?;
            let result_file = non_empty_path(result_file);
            emit_result(filename, result_file.as_deref())?;
        }
    };

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct TestCli {
        #[command(subcommand)]
        cmd: Pep517Command,
    }

    #[test]
    fn pep517_accepts_empty_ipc_paths_as_none() {
        let parsed = TestCli::try_parse_from([
            "pep517",
            "build-wheel",
            "--metadata-directory",
            "",
            "--result-file",
            "",
        ])
        .expect("empty IPC paths must not fail clap parsing");
        match parsed.cmd {
            Pep517Command::BuildWheel {
                metadata_directory,
                result_file,
                ..
            } => {
                assert_eq!(non_empty_path(metadata_directory), None);
                assert_eq!(non_empty_path(result_file), None);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let parsed = TestCli::try_parse_from([
            "pep517",
            "write-sdist",
            "--sdist-directory",
            "/tmp/sdist",
            "--result-file",
            "",
        ])
        .expect("empty --result-file on write-sdist must not fail clap parsing");
        match parsed.cmd {
            Pep517Command::WriteSDist {
                manifest_path,
                result_file,
                ..
            } => {
                assert_eq!(manifest_path, None);
                assert_eq!(non_empty_path(result_file), None);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let parsed = TestCli::try_parse_from([
            "pep517",
            "write-sdist",
            "--sdist-directory",
            "/tmp/sdist",
            "--manifest-path",
            "rust/Cargo.toml",
        ])
        .unwrap();
        match parsed.cmd {
            Pep517Command::WriteSDist { manifest_path, .. } => {
                assert_eq!(manifest_path, Some(PathBuf::from("rust/Cargo.toml")));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn require_single_interpreter_dedups_and_rejects_multiple_distinct() {
        let mut empty = BuildOptions::default();
        require_single_interpreter(&mut empty, "build-wheel").unwrap();
        assert!(empty.python.interpreter.is_empty());

        let mut dup = BuildOptions::default();
        dup.python.interpreter = vec![
            PathBuf::from("/usr/bin/python3"),
            PathBuf::from("/usr/bin/python3"),
        ];
        require_single_interpreter(&mut dup, "build-wheel").unwrap();
        assert_eq!(
            dup.python.interpreter,
            vec![PathBuf::from("/usr/bin/python3")]
        );

        let mut distinct = BuildOptions::default();
        distinct.python.interpreter = vec![
            PathBuf::from("/usr/bin/python3.11"),
            PathBuf::from("/usr/bin/python3.12"),
        ];
        let err = require_single_interpreter(&mut distinct, "build-wheel").unwrap_err();
        assert!(
            err.to_string()
                .contains("`maturin pep517 build-wheel` expects exactly one --interpreter, got 2"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn emit_result_writes_artifact_json() {
        let dir = tempfile::tempdir().unwrap();
        let result_path = dir.path().join("result.json");
        let artifact = "  /tmp/my pkg/foo-0.1.0-cp312-cp312-linux_x86_64.whl";
        emit_result(artifact, Some(&result_path)).unwrap();

        let raw = fs_err::read_to_string(&result_path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, serde_json::json!({ "artifact": artifact }));
    }
}
