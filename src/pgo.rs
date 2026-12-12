use crate::install_backend::{find_uv_bin, find_uv_python};
use crate::{PyProjectToml, PythonInterpreter, Target};
use anyhow::{Context, Result, bail};
use fs_err as fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;
use tracing::debug;

/// The current phase of a PGO build
#[derive(Debug, Clone)]
pub enum PgoPhase {
    /// Instrumented build: `-Cprofile-generate=<dir>`
    Generate(PathBuf),
    /// Optimized build: `-Cprofile-use=<path>`
    Use(PathBuf),
}

/// Manages the PGO profiling environment: profdata directory, llvm-profdata
/// resolution, instrumentation execution, and profile merging.
///
/// Build orchestration (the three-phase PGO loop) lives in the build orchestrator;
/// this struct is only responsible for the profiling toolchain mechanics.
pub struct PgoContext {
    profdata_dir: PathBuf,
    /// Path to the merged .profdata file
    merged_profdata: PathBuf,
    /// The instrumentation command to run
    pgo_command: String,
    /// Exclusive lock on `profdata_dir`, held for the whole PGO cycle so concurrent builds
    /// sharing a target directory don't delete or merge each other's profiles.
    _lock: fs::File,
}

impl PgoContext {
    /// Create a PGO context that stores profiles in `profdata_dir`.
    ///
    /// Blocks until no other PGO build uses `profdata_dir`, then removes profiles left over
    /// from earlier cycles.
    pub(crate) fn new(profdata_dir: PathBuf, pgo_command: String) -> Result<Self> {
        fs::create_dir_all(&profdata_dir).context("Failed to create PGO profdata directory")?;
        let lock_path = profdata_dir.join(".lock");
        let lock = fs::File::create(&lock_path)?;
        match lock.file().try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                crate::ui::status!(
                    "⏳ Waiting for another PGO build using {}",
                    profdata_dir.display()
                );
                lock.file()
                    .lock()
                    .with_context(|| format!("Failed to lock {}", lock_path.display()))?;
            }
            Err(std::fs::TryLockError::Error(err)) => {
                return Err(err).with_context(|| format!("Failed to lock {}", lock_path.display()));
            }
        }
        let merged_profdata = profdata_dir.join("merged.profdata");
        let ctx = Self {
            profdata_dir,
            merged_profdata,
            pgo_command,
            _lock: lock,
        };
        ctx.clear_profraw_files()?;
        if ctx.merged_profdata.is_file() {
            fs::remove_file(&ctx.merged_profdata)
                .context("Failed to remove stale merged profdata file")?;
        }
        Ok(ctx)
    }

    /// Returns the path to the profdata directory
    pub(crate) fn profdata_dir_path(&self) -> &Path {
        &self.profdata_dir
    }

    /// Returns the path to the merged profdata file
    pub(crate) fn merged_profdata_path(&self) -> &Path {
        &self.merged_profdata
    }

    /// Find the `llvm-profdata` binary.
    ///
    /// Strategy:
    /// 1. Look in the rustup toolchain sysroot
    /// 2. Fall back to PATH
    pub(crate) fn find_llvm_profdata() -> Result<PathBuf> {
        static CACHED: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
        if let Some(cached) = CACHED.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return Ok(cached);
        }

        // Try rustup toolchain first
        let found = if let Ok(path) = Self::find_llvm_profdata_from_rustup() {
            path
        } else {
            // Fall back to PATH
            let profdata_name = format!("llvm-profdata{}", std::env::consts::EXE_SUFFIX);
            if let Ok(output) = Command::new(&profdata_name).arg("--version").output()
                && output.status.success()
            {
                debug!("Found llvm-profdata in PATH");
                PathBuf::from(profdata_name)
            } else {
                bail!(
                    "Could not find `llvm-profdata`. Install it with:\n\
                     \n  rustup component add llvm-tools\n"
                )
            }
        };

        *CACHED.lock().unwrap_or_else(|e| e.into_inner()) = Some(found.clone());
        Ok(found)
    }

    fn find_llvm_profdata_from_rustup() -> Result<PathBuf> {
        let sysroot_output = Command::new("rustc")
            .arg("--print")
            .arg("sysroot")
            .output()
            .context("Failed to run `rustc --print sysroot`")?;
        if !sysroot_output.status.success() {
            bail!("rustc --print sysroot failed");
        }
        let sysroot = std::str::from_utf8(&sysroot_output.stdout)
            .context("Invalid UTF-8 from rustc --print sysroot")?
            .trim();

        let verbose_output = Command::new("rustc")
            .arg("-vV")
            .output()
            .context("Failed to run `rustc -vV`")?;
        if !verbose_output.status.success() {
            bail!("rustc -vV failed");
        }
        let verbose =
            std::str::from_utf8(&verbose_output.stdout).context("Invalid UTF-8 from rustc -vV")?;
        let host = verbose
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .context("Could not determine host triple from `rustc -vV`")?;

        let profdata_name = format!("llvm-profdata{}", std::env::consts::EXE_SUFFIX);
        let profdata_path = PathBuf::from(sysroot)
            .join("lib")
            .join("rustlib")
            .join(host)
            .join("bin")
            .join(profdata_name);

        if profdata_path.exists() {
            debug!("Found llvm-profdata at {}", profdata_path.display());
            return Ok(profdata_path);
        }

        bail!("llvm-profdata not found at {}", profdata_path.display())
    }

    /// Run the PGO instrumentation workload.
    ///
    /// 1. Create a temporary venv (using `uv` when available, otherwise `python -m venv`)
    /// 2. Install the instrumented wheel
    /// 3. Install dependencies
    /// 4. Run the instrumentation command
    pub(crate) fn run_instrumentation(
        &self,
        python: &PythonInterpreter,
        wheel_path: &Path,
        project_root: &Path,
        pyproject_toml_path: &Path,
        pyproject_toml: Option<&PyProjectToml>,
        requires_dist: &[pep508_rs::Requirement],
    ) -> Result<()> {
        let venv_dir = TempDir::new().context("Failed to create temporary venv directory")?;
        let venv_path = venv_dir.path();

        // Detect uv: try the Python module first, then the binary on PATH
        let uv = python
            .executable()
            .and_then(|executable| find_uv_python(executable).ok())
            .or_else(|| find_uv_bin().ok());

        // Create venv
        if let Some((uv_path, uv_args)) = &uv {
            debug!("Creating venv with uv");
            let status = Command::new(uv_path)
                .args(uv_args.iter().copied())
                .args(["venv", "--python"])
                .arg(python.as_uv_python_arg())
                .arg(venv_path)
                .status()
                .context("Failed to create virtual environment with uv")?;
            if !status.success() {
                bail!("Failed to create virtual environment with uv (exit status: {status})");
            }
        } else if let Some(executable) = python.executable() {
            let status = Command::new(executable)
                .args(["-m", "venv"])
                .arg(venv_path)
                .status()
                .context("Failed to create virtual environment")?;
            if !status.success() {
                bail!("Failed to create virtual environment (exit status: {status})");
            }
        } else {
            bail!(
                "Python interpreter {} is not runnable, cannot create virtual environment for PGO instrumentation",
                python
            );
        }
        debug!("Created temporary venv at {}", venv_path.display());

        let host_target = Target::from_target_triple(None)?;
        let venv_python = host_target.get_venv_python(venv_path);
        let venv_bin_dir = host_target.get_venv_bin_dir(venv_path);
        let project_dir = project_root;

        // Install the instrumented wheel
        crate::ui::status!("📦 Installing instrumented wheel into temporary venv...");
        let status = self.pip_install(
            &uv,
            &venv_python,
            &["--force-reinstall", "--no-deps"],
            &[wheel_path],
        )?;
        if !status.success() {
            bail!("Failed to install instrumented wheel (exit status: {status})");
        }

        // Install requires_dist dependencies
        if !requires_dist.is_empty() {
            debug!("Installing requires_dist dependencies");
            let deps: Vec<String> = requires_dist.iter().map(|x| x.to_string()).collect();
            let dep_refs: Vec<&Path> = deps.iter().map(|s| Path::new(s.as_str())).collect();
            let status = self.pip_install(&uv, &venv_python, &[], &dep_refs)?;
            if !status.success() {
                bail!("Failed to install dependencies (exit status: {status})");
            }
        }

        // Install the configured PGO dependency group, defaulting to `dev`.
        // With uv, export the group first so the project's lockfile is respected
        // without syncing away the already-installed instrumented wheel.
        let dependency_group = pyproject_toml
            .and_then(|p| p.pgo_dependency_group())
            .unwrap_or("dev");
        let has_dependency_group = pyproject_toml
            .and_then(|p| p.dependency_groups.as_ref())
            .is_some_and(|dg| dg.0.contains_key(dependency_group));
        if has_dependency_group {
            if let Some((uv_path, uv_args)) = &uv {
                let requirements_path = venv_path.join("pgo-requirements.txt");
                debug!("Exporting {dependency_group} dependency group with uv");
                let status = Command::new(uv_path)
                    .args(uv_args.iter().copied())
                    .args(["export", "--group", dependency_group, "--no-emit-workspace"])
                    .args(["--no-hashes", "--no-header", "--no-annotate", "-o"])
                    .arg(&requirements_path)
                    .current_dir(project_dir)
                    .status()
                    .context("Failed to export PGO dependency group with uv")?;
                if !status.success() {
                    crate::ui::warning!(
                        "⚠️  Warning: failed to export {dependency_group} dependency group with uv"
                    );
                } else {
                    debug!("Installing {dependency_group} dependency group from uv export");
                    let status = self.pip_install(
                        &uv,
                        &venv_python,
                        &["-r"],
                        &[requirements_path.as_path()],
                    )?;
                    if !status.success() {
                        crate::ui::warning!(
                            "⚠️  Warning: failed to install {dependency_group} dependency group"
                        );
                    }
                }
            } else {
                let pyproject_group = format!(
                    "{}:{dependency_group}",
                    dunce::simplified(pyproject_toml_path).display()
                );
                debug!("Installing {dependency_group} dependency group");
                let status = Command::new(&venv_python)
                    .args(["-m", "pip", "install", "--group", &pyproject_group])
                    .status()
                    .context("Failed to install PGO dependency group")?;
                if !status.success() {
                    crate::ui::warning!(
                        "⚠️  Warning: failed to install {dependency_group} dependency group \
                         (pip >= 25.1 required for --group support)"
                    );
                }
            }
        }

        self.run_pgo_command(project_dir, venv_path, &venv_bin_dir, &venv_python)?;

        crate::ui::status!("✅ PGO instrumentation completed successfully");
        Ok(())
    }

    /// Execute `self.pgo_command` with `LLVM_PROFILE_FILE` and venv environment variables.
    fn run_pgo_command(
        &self,
        project_dir: &Path,
        venv_path: &Path,
        venv_bin_dir: &Path,
        venv_python: &Path,
    ) -> Result<()> {
        // Discard any .profraw files produced during the instrumented build
        // (e.g. by proc macros or build scripts) before running the training command.
        self.clear_profraw_files()?;

        crate::ui::status!("🏃 Running instrumentation command: {}", self.pgo_command);
        let profraw_pattern = self
            .profdata_dir
            .join("%m_%p.profraw")
            .to_string_lossy()
            .to_string();

        let existing_paths: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        let path_env =
            std::env::join_paths(std::iter::once(venv_bin_dir.to_path_buf()).chain(existing_paths))
                .context("Failed to construct PATH for PGO instrumentation command")?;

        // Run through the system shell with the venv's bin dir prepended to PATH,
        // so that `python`, `pytest`, etc. resolve to the venv's copies.
        let mut cmd = if cfg!(windows) {
            let mut cmd = Command::new("cmd");
            cmd.args(["/C", &self.pgo_command]);
            cmd
        } else {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", &self.pgo_command]);
            cmd
        };

        cmd.current_dir(project_dir)
            .env("LLVM_PROFILE_FILE", &profraw_pattern)
            .env("PATH", &path_env)
            .env("VIRTUAL_ENV", venv_path)
            .env("UV_PYTHON", venv_python)
            .env_remove("MATURIN_PEP517_METADATA_DIR")
            .env_remove("MATURIN_PEP517_RESULT_FILE");

        let status = cmd.status().with_context(|| {
            format!(
                "Failed to run PGO instrumentation command: {}",
                self.pgo_command
            )
        })?;
        if !status.success() {
            bail!(
                "PGO instrumentation command failed (exit status: {}): {}",
                status,
                self.pgo_command
            );
        }

        Ok(())
    }

    /// Collect all `.profraw` files directly inside the profdata directory.
    fn collect_profraw_files(&self) -> Result<Vec<PathBuf>> {
        let mut profraws = Vec::new();
        for entry in
            fs::read_dir(&self.profdata_dir).context("Failed to read profdata directory")?
        {
            let entry = entry.context("Failed to read entry in profdata directory")?;
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "profraw")
                && entry
                    .file_type()
                    .context("Failed to read file type in profdata directory")?
                    .is_file()
            {
                profraws.push(path);
            }
        }
        Ok(profraws)
    }

    /// Remove any `.profraw` files already present in the profdata directory.
    ///
    /// When Cargo compiles without an explicit `--target`, `-Cprofile-generate`
    /// in `CARGO_ENCODED_RUSTFLAGS` also applies to host artifacts (proc macros
    /// and build scripts), which write `.profraw` files into `profdata_dir`
    /// during the instrumented build. Clearing them before running `pgo_command`
    /// ensures only profiles from the training workload are merged.
    pub(crate) fn clear_profraw_files(&self) -> Result<usize> {
        let profraws = self.collect_profraw_files()?;
        for path in &profraws {
            fs::remove_file(path).with_context(|| {
                format!(
                    "Failed to remove build-time .profraw file {}",
                    path.display()
                )
            })?;
        }
        if !profraws.is_empty() {
            debug!(
                "Removed {} build-time .profraw file(s) from {} before instrumentation",
                profraws.len(),
                self.profdata_dir.display()
            );
        }
        Ok(profraws.len())
    }

    /// Run `pip install` or `uv pip install` depending on what's available.
    fn pip_install(
        &self,
        uv: &Option<(PathBuf, Vec<&'static str>)>,
        venv_python: &Path,
        extra_args: &[&str],
        packages: &[&Path],
    ) -> Result<std::process::ExitStatus> {
        let status = if let Some((uv_path, uv_args)) = uv {
            Command::new(uv_path)
                .args(uv_args.iter().copied())
                .args(["pip", "install", "--python"])
                .arg(venv_python)
                .args(extra_args)
                .args(packages)
                .status()
                .context("Failed to run uv pip install")?
        } else {
            Command::new(venv_python)
                .args(["-m", "pip", "install"])
                .args(extra_args)
                .args(packages)
                .status()
                .context("Failed to run pip install")?
        };
        Ok(status)
    }

    /// Merge .profraw files into a single .profdata file
    pub(crate) fn merge_profiles(&self) -> Result<()> {
        crate::ui::status!("🔗 Merging PGO profiles...");

        let llvm_profdata = Self::find_llvm_profdata()?;

        // Collect .profraw files, propagating any IO errors
        let profraws = self.collect_profraw_files()?;

        if profraws.is_empty() {
            bail!(
                "PGO instrumentation completed but no .profraw files were generated.\n\
                 Make sure the instrumentation command exercises the compiled code."
            );
        }

        debug!("Found {} .profraw file(s) to merge", profraws.len());

        let status = Command::new(&llvm_profdata)
            .arg("merge")
            .arg("-o")
            .arg(&self.merged_profdata)
            .args(&profraws)
            .status()
            .with_context(|| format!("Failed to run `{} merge`", llvm_profdata.display()))?;
        if !status.success() {
            bail!("llvm-profdata merge failed (exit status: {})", status);
        }

        if !self.merged_profdata.exists() {
            bail!(
                "Merged profdata file not found at {}",
                self.merged_profdata.display()
            );
        }

        let metadata = fs::metadata(&self.merged_profdata)
            .context("Failed to read merged profdata metadata")?;
        debug!(
            "Merged profdata: {} ({} bytes)",
            self.merged_profdata.display(),
            metadata.len()
        );
        crate::ui::status!("✅ Merged PGO profiles successfully");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clear_profraw_files_empty_dir() {
        let tmp = TempDir::new().unwrap();
        let pgo_ctx = PgoContext::new(tmp.path().to_path_buf(), "true".to_string()).unwrap();
        assert_eq!(pgo_ctx.clear_profraw_files().unwrap(), 0);
        assert!(pgo_ctx.collect_profraw_files().unwrap().is_empty());
    }

    #[test]
    fn test_clear_profraw_files_removes_only_top_level_profraw_files() {
        let tmp = TempDir::new().unwrap();
        let pgo_ctx = PgoContext::new(tmp.path().to_path_buf(), "true".to_string()).unwrap();
        let dir = pgo_ctx.profdata_dir_path();

        let build_1 = dir.join("default_1_100.profraw");
        let build_2 = dir.join("default_2_101.profraw");
        let non_profraw = dir.join("keep.txt");
        let merged = pgo_ctx.merged_profdata_path().to_path_buf();
        let nested_dir = dir.join("nested.profraw");
        let nested_file = nested_dir.join("inside.profraw");

        fs::write(&build_1, b"build1").unwrap();
        fs::write(&build_2, b"build2").unwrap();
        fs::write(&non_profraw, b"keep").unwrap();
        fs::write(&merged, b"merged").unwrap();
        fs::create_dir(&nested_dir).unwrap();
        fs::write(&nested_file, b"nested").unwrap();

        assert_eq!(pgo_ctx.clear_profraw_files().unwrap(), 2);
        assert!(!build_1.exists());
        assert!(!build_2.exists());
        assert!(non_profraw.exists());
        assert!(merged.exists());
        assert!(nested_file.exists());
        assert!(pgo_ctx.collect_profraw_files().unwrap().is_empty());
    }

    #[test]
    fn test_run_pgo_command_clears_build_time_profraws_before_training() {
        let tmp = TempDir::new().unwrap();
        let mut pgo_ctx = PgoContext::new(tmp.path().to_path_buf(), String::new()).unwrap();
        let dir = pgo_ctx.profdata_dir_path().to_path_buf();

        let stale_1 = dir.join("default_1_100.profraw");
        let stale_2 = dir.join("default_2_101.profraw");
        let non_profraw = dir.join("keep.txt");
        let training = dir.join("training_42.profraw");

        fs::write(&stale_1, b"proc-macro-noise").unwrap();
        fs::write(&stale_2, b"build-script-noise").unwrap();
        fs::write(&non_profraw, b"keep").unwrap();

        // Run with `dir` as the working directory so relative filenames avoid
        // shell quoting differences under Windows `cmd /C`.
        pgo_ctx.pgo_command = if cfg!(windows) {
            "if exist default_1_100.profraw (exit /b 1) else (type nul > training_42.profraw)"
                .to_string()
        } else {
            "test ! -e default_1_100.profraw && : > training_42.profraw".to_string()
        };

        let venv_dir = TempDir::new().unwrap();
        let host_target = Target::from_target_triple(None).unwrap();
        let venv_bin_dir = host_target.get_venv_bin_dir(venv_dir.path());
        let venv_python = host_target.get_venv_python(venv_dir.path());

        pgo_ctx
            .run_pgo_command(&dir, venv_dir.path(), &venv_bin_dir, &venv_python)
            .unwrap();

        assert!(!stale_1.exists());
        assert!(!stale_2.exists());
        assert!(non_profraw.exists());
        assert_eq!(pgo_ctx.collect_profraw_files().unwrap(), vec![training]);
    }

    #[test]
    fn test_new_creates_dir_clears_stale_profiles_and_preserves_path() {
        let root = TempDir::new().unwrap();
        let profdata_dir = root.path().join("maturin").join("pgo");
        assert!(!profdata_dir.exists());

        let first = PgoContext::new(profdata_dir.clone(), "true".to_string()).unwrap();
        assert!(profdata_dir.is_dir());
        assert_eq!(first.profdata_dir_path(), profdata_dir.as_path());
        assert_eq!(
            first.merged_profdata_path(),
            profdata_dir.join("merged.profdata").as_path()
        );

        let stale_profraw = profdata_dir.join("stale_1.profraw");
        let stale_merged = first.merged_profdata_path().to_path_buf();
        let unrelated = profdata_dir.join("keep.txt");
        fs::write(&stale_profraw, b"old-profraw").unwrap();
        fs::write(&stale_merged, b"old-merged").unwrap();
        fs::write(&unrelated, b"keep").unwrap();

        drop(first);
        assert!(profdata_dir.is_dir());

        let second = PgoContext::new(profdata_dir.clone(), "true".to_string()).unwrap();
        assert_eq!(second.profdata_dir_path(), profdata_dir.as_path());
        assert!(!stale_profraw.exists());
        assert!(!stale_merged.exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn test_new_waits_for_concurrent_cycle_on_same_dir() {
        let root = TempDir::new().unwrap();
        let profdata_dir = root.path().join("pgo");
        let first = PgoContext::new(profdata_dir.clone(), "true".to_string()).unwrap();
        let in_flight = profdata_dir.join("in_flight_1.profraw");
        fs::write(&in_flight, b"profile").unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn({
            let profdata_dir = profdata_dir.clone();
            move || {
                let ctx = PgoContext::new(profdata_dir, "true".to_string()).unwrap();
                tx.send(()).unwrap();
                ctx
            }
        });

        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(500))
                .is_err(),
            "second PgoContext must wait while the first cycle holds the lock"
        );
        assert!(in_flight.exists(), "in-flight profile was deleted");

        drop(first);
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("second PgoContext should proceed once the first is dropped");
        waiter.join().unwrap();
        assert!(!in_flight.exists());
    }
}
