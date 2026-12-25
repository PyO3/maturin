//! Linux/ELF wheel audit and repair.
//!
//! This module implements [`WheelRepairer`] for Linux ELF binaries,
//! providing the Rust equivalent of [auditwheel](https://github.com/pypa/auditwheel).
//!
//! It contains all ELF-specific logic: manylinux/musllinux compliance
//! auditing, external dependency discovery via lddtree, versioned symbol
//! checking, and binary patching via `patchelf` (SONAME, DT_NEEDED, RPATH).

use super::audit::{get_sysroot_path, relpath};
use super::musllinux::host_musl_version;
use super::policy::{MANYLINUX_POLICIES, MUSLLINUX_POLICIES, Policy};
use super::repair::{AuditResult, AuditedArtifact, GraftedLib, PatchKind, WheelRepairer};
use super::{PlatformTag, patchelf};
use crate::artifact::BuildArtifact;
use crate::target::{Arch, Target};
use anyhow::{Context, Result, bail};
use fs_err::File;
use goblin::elf::header::EM_ARM;
use goblin::elf::{Elf, sym::STB_WEAK, sym::STT_FUNC};
use lddtree::Library;
use once_cell::sync::Lazy;
use path_slash::PathExt as _;
use regex::Regex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::io::Read;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tracing::debug;

pub(crate) static IS_LIBPYTHON: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^libpython3\.\d+m?u?t?\.so\.\d+\.\d+$").unwrap());

/// Returns `true` if the given shared-library name is a dynamic linker
/// (e.g. `ld-linux-x86-64.so.2`, `ld64.so.2`, `ld-musl-*.so.1`).
fn is_dynamic_linker(name: &str) -> bool {
    name.starts_with("ld-linux")
        || name == "ld64.so.2"
        || name == "ld64.so.1"
        || name.starts_with("ld-musl")
}

/// Error raised during auditing an elf file for manylinux/musllinux compatibility
#[derive(Error, Debug)]
#[error("Ensuring manylinux/musllinux compliance failed")]
pub enum AuditWheelError {
    /// The wheel couldn't be read
    #[error("Failed to read the wheel")]
    IoError(#[source] io::Error),
    /// Reexports goblin parsing errors
    #[error("Goblin failed to parse the elf file")]
    GoblinError(#[source] goblin::error::Error),
    /// The elf file isn't manylinux/musllinux compatible. Contains the list of offending
    /// libraries.
    #[error(
        "Your library links libpython ({0}), which libraries must not do. Have you forgotten to activate the extension-module feature?"
    )]
    LinksLibPythonError(String),
    /// The elf file isn't manylinux/musllinux compatible. Contains the list of offending
    /// libraries.
    #[error(
        "Your library is not {0} compliant because it links the following forbidden libraries: {1:?}"
    )]
    LinksForbiddenLibrariesError(Box<Policy>, Vec<String>),
    /// The elf file isn't manylinux/musllinux compatible. Contains the list of offending
    /// libraries.
    #[error(
        "Your library is not {0} compliant because of the presence of too-recent versioned symbols: {1:?}. Consider building in a manylinux docker container"
    )]
    VersionedSymbolTooNewError(Box<Policy>, Vec<String>),
    /// The elf file isn't manylinux/musllinux compatible. Contains the list of offending
    /// libraries with blacked-list symbols.
    #[error("Your library is not {0} compliant because it depends on black-listed symbols: {1:?}")]
    BlackListedSymbolsError(Box<Policy>, Vec<String>),
    /// The elf file isn't manylinux/musllinux compatible. Contains unsupported architecture
    #[error("Your library is not {0} compliant because it has unsupported architecture: {1}")]
    UnsupportedArchitecture(Box<Policy>, String),
    /// This platform tag isn't defined by auditwheel yet
    #[error(
        "{0} compatibility policy is not defined by auditwheel yet, pass `--auditwheel=skip` to proceed anyway"
    )]
    UndefinedPolicy(PlatformTag),
    /// Failed to analyze external shared library dependencies of the wheel
    #[error("Failed to analyze external shared library dependencies of the wheel")]
    DependencyAnalysisError(#[source] lddtree::Error),
}

#[derive(Clone, Debug)]
struct VersionedLibrary {
    /// library name
    name: String,
    /// versions needed
    versions: HashSet<String>,
}

impl VersionedLibrary {
    /// Parse version strings (e.g. "GLIBC_2.17") into a map of name -> set of versions.
    /// e.g. {"GLIBC" -> {"2.17", "2.5"}, "GCC" -> {"3.0"}}
    ///
    fn parsed_versions(&self) -> HashMap<String, HashSet<String>> {
        let mut result: HashMap<String, HashSet<String>> = HashMap::new();
        for v in &self.versions {
            if let Some((name, version)) = v.split_once('_') {
                result
                    .entry(name.to_string())
                    .or_default()
                    .insert(version.to_string());
            }
        }
        result
    }
}

/// Find required dynamic linked libraries with version information
fn find_versioned_libraries(elf: &Elf) -> Vec<VersionedLibrary> {
    let mut symbols = Vec::new();
    if let Some(verneed) = &elf.verneed {
        for need_file in verneed.iter() {
            if let Some(name) = elf.dynstrtab.get_at(need_file.vn_file) {
                // Skip dynamic linker/loader
                if is_dynamic_linker(name) {
                    continue;
                }
                let mut versions = HashSet::new();
                for need_ver in need_file.iter() {
                    if let Some(aux_name) = elf.dynstrtab.get_at(need_ver.vna_name) {
                        versions.insert(aux_name.to_string());
                    }
                }
                symbols.push(VersionedLibrary {
                    name: name.to_string(),
                    versions,
                });
            }
        }
    }
    symbols
}

/// Find incompliant symbols from symbol versions
fn find_incompliant_symbols(elf: &Elf, symbol_versions: &[String]) -> Vec<String> {
    let mut symbols = Vec::new();
    let strtab = &elf.strtab;
    for sym in &elf.syms {
        if sym.st_type() == STT_FUNC {
            let name = strtab.get_at(sym.st_name).unwrap_or("BAD NAME");
            for symbol_version in symbol_versions {
                if name.ends_with(&format!("@{symbol_version}")) {
                    symbols.push(name.to_string());
                }
            }
        }
    }
    // Stripped binaries lack `.symtab`; fall back to `.dynsym` + `.gnu.version` when available.
    if symbols.is_empty()
        && let (Some(versym), Some(verneed)) = (&elf.versym, &elf.verneed)
    {
        let mut ver_index_to_name: HashMap<u16, String> = HashMap::new();
        for need_file in verneed.iter() {
            for need_ver in need_file.iter() {
                if let Some(aux_name) = elf.dynstrtab.get_at(need_ver.vna_name) {
                    ver_index_to_name.insert(need_ver.vna_other, aux_name.to_string());
                }
            }
        }
        for (sym, vs) in elf.dynsyms.iter().zip(versym.iter()) {
            if sym.st_type() == STT_FUNC {
                let ver_idx = vs.version();
                if let Some(ver_name) = ver_index_to_name.get(&ver_idx)
                    && symbol_versions.contains(ver_name)
                    && let Some(name) = elf.dynstrtab.get_at(sym.st_name)
                {
                    symbols.push(format!("{name}@{ver_name}"));
                }
            }
        }
    }
    symbols
}

fn policy_is_satisfied(
    policy: &Policy,
    elf: &Elf,
    arch: &str,
    deps: &[String],
    versioned_libraries: &[VersionedLibrary],
    allow_linking_libpython: bool,
) -> Result<(), AuditWheelError> {
    let arch_versions = &policy.symbol_versions.get(arch).ok_or_else(|| {
        AuditWheelError::UnsupportedArchitecture(Box::new(policy.clone()), arch.to_string())
    })?;
    let mut offending_libs = HashSet::new();
    let mut offending_versioned_syms = HashSet::new();
    let mut offending_blacklist_syms = HashMap::new();
    let undef_symbols: HashSet<String> = elf
        .dynsyms
        .iter()
        .filter_map(|sym| {
            // Do not consider weak symbols as undefined, they are optional at runtime.
            if sym.st_shndx == goblin::elf::section_header::SHN_UNDEF as usize
                && sym.st_bind() != STB_WEAK
            {
                elf.dynstrtab.get_at(sym.st_name).map(ToString::to_string)
            } else {
                None
            }
        })
        .collect();

    for dep in deps {
        if is_dynamic_linker(dep) {
            continue;
        }
        if !policy.lib_whitelist.contains(dep) {
            if allow_linking_libpython && IS_LIBPYTHON.is_match(dep) {
                continue;
            }
            offending_libs.insert(dep.clone());
        }
        if let Some(sym_list) = policy.blacklist.get(dep) {
            let mut intersection: Vec<_> = sym_list.intersection(&undef_symbols).cloned().collect();
            if !intersection.is_empty() {
                intersection.sort();
                offending_blacklist_syms.insert(dep, intersection);
            }
        }
    }
    for library in versioned_libraries {
        if !policy.lib_whitelist.contains(&library.name) {
            if allow_linking_libpython && IS_LIBPYTHON.is_match(&library.name) {
                continue;
            }
            offending_libs.insert(library.name.clone());
            continue;
        }
        for (name, versions_needed) in library.parsed_versions() {
            let Some(versions_allowed) = arch_versions.get(&name) else {
                offending_versioned_syms.insert(format!(
                    "{} offending versions: unknown symbol namespace {name}",
                    library.name,
                ));
                continue;
            };
            if !versions_needed.is_subset(versions_allowed) {
                let offending_versions: Vec<&str> = versions_needed
                    .difference(versions_allowed)
                    .map(|v| v.as_ref())
                    .collect();
                let offending_symbol_versions: Vec<String> = offending_versions
                    .iter()
                    .map(|v| format!("{name}_{v}"))
                    .collect();
                let offending_symbols = find_incompliant_symbols(elf, &offending_symbol_versions);
                let offender = if offending_symbols.is_empty() {
                    format!(
                        "{} offending versions: {}",
                        library.name,
                        offending_symbol_versions.join(", ")
                    )
                } else {
                    format!(
                        "{} offending symbols: {}",
                        library.name,
                        offending_symbols.join(", ")
                    )
                };
                offending_versioned_syms.insert(offender);
            }
        }
    }
    // Check for black-listed symbols
    if !offending_blacklist_syms.is_empty() {
        let offenders = offending_blacklist_syms
            .into_iter()
            .map(|(lib, syms)| format!("{}: {}", lib, syms.join(", ")))
            .collect();
        return Err(AuditWheelError::BlackListedSymbolsError(
            Box::new(policy.clone()),
            offenders,
        ));
    }
    // Check for too-recent versioned symbols
    if !offending_versioned_syms.is_empty() {
        return Err(AuditWheelError::VersionedSymbolTooNewError(
            Box::new(policy.clone()),
            offending_versioned_syms.into_iter().collect(),
        ));
    }
    // Check for libpython and forbidden libraries.
    // Always reject libpython when not allowed, even if other external libraries are also linked.
    let offenders: Vec<String> = offending_libs.into_iter().collect();
    if !allow_linking_libpython
        && let Some(lib) = offenders.iter().find(|lib| IS_LIBPYTHON.is_match(lib))
    {
        return Err(AuditWheelError::LinksLibPythonError(lib.clone()));
    }
    match offenders.as_slice() {
        [] => Ok(()),
        offenders => Err(AuditWheelError::LinksForbiddenLibrariesError(
            Box::new(policy.clone()),
            offenders.to_vec(),
        )),
    }
}

/// Returns the ABI of an ELF file that manylinux and musllinux don't cover,
/// like auditwheel: 32-bit Arm needs EABI version 5 with hard-float.
fn unsupported_elf_abi(elf: &Elf) -> Option<&'static str> {
    const EF_ARM_EABIMASK: u32 = 0xff00_0000;
    const EF_ARM_EABI_VER5: u32 = 0x0500_0000;
    const EF_ARM_ABI_FLOAT_HARD: u32 = 0x400;

    let flags = elf.header.e_flags;
    match elf.header.e_machine {
        EM_ARM if flags & EF_ARM_EABIMASK != EF_ARM_EABI_VER5 => Some("not EABI version 5"),
        EM_ARM if flags & EF_ARM_ABI_FLOAT_HARD == 0 => Some("soft-float"),
        _ => None,
    }
}

fn get_default_platform_policies(target: &Target) -> Vec<Policy> {
    if target.is_musl_libc() {
        let (major, minor) = host_musl_version().unwrap_or((1, 2));
        return MUSLLINUX_POLICIES
            .iter()
            .filter(|policy| {
                policy.name == "linux" || policy.name == format!("musllinux_{major}_{minor}")
            })
            .cloned()
            .collect();
    }
    MANYLINUX_POLICIES.clone()
}

/// An reimplementation of auditwheel, which checks elf files for
/// manylinux/musllinux compliance.
///
/// If `platform_tag`, is None, it returns the the highest matching manylinux/musllinux policy
/// and whether we need to repair with patchelf,, or `linux` if nothing else matches.
/// It will error for bogus cases, e.g. if libpython is linked.
///
/// If a specific manylinux/musllinux version is given, compliance is checked and a warning printed if
/// a higher version would be possible.
///
/// Does nothing for `platform_tag` set to `Off`/`Linux` or non-linux platforms.
fn auditwheel_rs(
    artifact: &BuildArtifact,
    target: &Target,
    platform_tag: Option<PlatformTag>,
    allow_linking_libpython: bool,
) -> Result<(Policy, bool), AuditWheelError> {
    if !target.is_linux() || platform_tag == Some(PlatformTag::Linux) {
        return Ok((Policy::default(), false));
    }
    let path = &artifact.path;
    let mut file = File::open(path).map_err(AuditWheelError::IoError)?;
    let mut buffer = Vec::new();
    file.read_to_end(&mut buffer)
        .map_err(AuditWheelError::IoError)?;
    let elf = Elf::parse(&buffer).map_err(AuditWheelError::GoblinError)?;
    // No policy lists an ABI that manylinux and musllinux don't cover
    let arch = match unsupported_elf_abi(&elf) {
        Some(abi) => format!("{} ({abi})", target.target_arch()),
        None => target.target_arch().to_string(),
    };
    // This returns essentially the same as ldd
    let deps: Vec<String> = elf.libraries.iter().map(ToString::to_string).collect();
    let versioned_libraries = find_versioned_libraries(&elf);

    // Always reject libpython upfront when not allowed so it cannot be masked
    // by unsupported-architecture, blacklisted-symbol, or too-new-symbol
    // downgrades falling through to `Policy::default()`.
    if !allow_linking_libpython
        && let Some(lib) = deps
            .iter()
            .chain(versioned_libraries.iter().map(|l| &l.name))
            .find(|lib| IS_LIBPYTHON.is_match(lib))
    {
        return Err(AuditWheelError::LinksLibPythonError(lib.clone()));
    }

    // Find the highest possible policy, if any
    let platform_policies = match platform_tag {
        Some(PlatformTag::Manylinux { .. }) => MANYLINUX_POLICIES.clone(),
        Some(PlatformTag::Musllinux { major, minor }) => MUSLLINUX_POLICIES
            .clone()
            .into_iter()
            .filter(|policy| {
                policy.name == "linux" || policy.name == format!("musllinux_{major}_{minor}")
            })
            .map(|mut policy| {
                policy.fixup_musl_libc_so_name(target.target_arch());
                policy
            })
            .collect(),
        None => {
            let mut policies = get_default_platform_policies(target);
            for policy in &mut policies {
                policy.fixup_musl_libc_so_name(target.target_arch());
            }
            policies
        }
        Some(PlatformTag::Linux) => unreachable!(),
    };
    let mut highest_policy = None;
    let mut should_repair = false;
    for policy in platform_policies.iter() {
        let result = policy_is_satisfied(
            policy,
            &elf,
            &arch,
            &deps,
            &versioned_libraries,
            allow_linking_libpython,
        );
        match result {
            Ok(_) => {
                highest_policy = Some(policy.clone());
                should_repair = false;
                break;
            }
            Err(AuditWheelError::LinksForbiddenLibrariesError(..)) => {
                highest_policy = Some(policy.clone());
                should_repair = true;
                break;
            }
            Err(AuditWheelError::VersionedSymbolTooNewError(..))
            | Err(AuditWheelError::BlackListedSymbolsError(..))
            // UnsupportedArchitecture happens when trying 2010 with aarch64
            | Err(AuditWheelError::UnsupportedArchitecture(..)) => continue,
            // If there was an error parsing the symbols or libpython was linked,
            // we error no matter what the requested policy was
            Err(err) => return Err(err),
        }
    }

    let policy = if let Some(platform_tag) = platform_tag {
        let mut policy = Policy::from_tag(&platform_tag)
            .ok_or(AuditWheelError::UndefinedPolicy(platform_tag))?;
        policy.fixup_musl_libc_so_name(target.target_arch());

        if let Some(highest_policy) = highest_policy {
            // Don't recommend manylinux1 because rust doesn't support it anymore
            if policy.priority < highest_policy.priority && highest_policy.name != "manylinux_2_5" {
                eprintln!(
                    "📦 Wheel is eligible for a higher priority tag. \
                    You requested {policy} but this wheel is eligible for {highest_policy}",
                );
            }
        }

        match policy_is_satisfied(
            &policy,
            &elf,
            &arch,
            &deps,
            &versioned_libraries,
            allow_linking_libpython,
        ) {
            Ok(_) => {
                should_repair = false;
                Ok(policy)
            }
            Err(AuditWheelError::LinksForbiddenLibrariesError(..)) => {
                should_repair = true;
                Ok(policy)
            }
            Err(err) => Err(err),
        }
    } else if let Some(policy) = highest_policy {
        Ok(policy)
    } else if target.target_arch() == Arch::Armv6L || target.target_arch() == Arch::Armv7L {
        // Old arm versions
        // https://github.com/pypi/warehouse/blob/556e1e3390999381c382873b003a779a1363cb4d/warehouse/forklift/legacy.py#L122-L123
        Ok(Policy::default())
    } else {
        eprintln!(
            "⚠️  Warning: No compatible platform tag found, using the linux tag instead. \
            You won't be able to upload those wheels to PyPI."
        );

        // Fallback to linux
        Ok(Policy::default())
    }?;
    Ok((policy, should_repair))
}

/// Linux/ELF wheel repairer (auditwheel equivalent).
///
/// Bundles external `.so` files and rewrites ELF metadata (SONAME, DT_NEEDED,
/// RPATH) using `patchelf` so that `$ORIGIN`-relative references resolve to
/// the bundled copies in the `.libs/` directory.
///
/// Unlike the macOS repairer, `audit()` performs full
/// manylinux/musllinux compliance checking — the returned [`Policy`]
/// determines which `manylinux_X_Y` / `musllinux_X_Y` platform tag the wheel
/// qualifies for.
pub struct ElfRepairer {
    /// The requested platform tag (e.g., manylinux_2_17), if any.
    pub platform_tag: Option<PlatformTag>,
    /// The build target (architecture + OS).
    pub target: Target,
    /// Path to the project's Cargo.toml (used to extract RUSTFLAGS library paths).
    pub manifest_path: PathBuf,
    /// Whether the artifact is allowed to link libpython (bin bindings only).
    pub allow_linking_libpython: bool,
}

impl WheelRepairer for ElfRepairer {
    fn audit(&self, artifact: &BuildArtifact, mut ld_paths: Vec<PathBuf>) -> Result<AuditResult> {
        // Extend caller-provided paths with RUSTFLAGS library search paths
        if let Some(rustflags_paths) =
            extract_rustflags_library_paths(&self.manifest_path, &self.target)
        {
            ld_paths.extend(rustflags_paths);
        }
        let (policy, external_libs) = get_policy_and_libs(
            artifact,
            self.platform_tag,
            &self.target,
            ld_paths,
            self.allow_linking_libpython,
        )?;
        Ok(AuditResult::with_policy(policy, external_libs))
    }

    fn patch_required(&self, audited: &[AuditedArtifact], kind: &PatchKind<'_>) -> Vec<bool> {
        match kind {
            // Inherit the default rule for `Repair` (only artifacts with
            // non-empty `external_libs`). The Repair arm is duplicated
            // here rather than delegated because Rust traits can't
            // override a single match arm of a default method.
            PatchKind::Repair { .. } => audited
                .iter()
                .map(|aa| !aa.external_libs.is_empty())
                .collect(),
            // Editable installs only patch artifacts that actually carry
            // cargo-target search paths.
            PatchKind::Editable => audited
                .iter()
                .map(|aa| !aa.artifact.linked_paths.is_empty())
                .collect(),
        }
    }

    fn patch(&self, audited: &[AuditedArtifact], kind: &PatchKind<'_>) -> Result<()> {
        match kind {
            PatchKind::Repair {
                grafted,
                libs_dir,
                artifact_dir,
            } => self.patch_repair(audited, grafted, libs_dir, artifact_dir),
            PatchKind::Editable => self.patch_editable(audited),
        }
    }
}

impl ElfRepairer {
    fn patch_repair(
        &self,
        audited: &[AuditedArtifact],
        grafted: &[GraftedLib],
        libs_dir: &Path,
        artifact_dir: &Path,
    ) -> Result<()> {
        patchelf::verify_patchelf()?;

        // Build a lookup from original name → new soname for rewriting references.
        let mut name_map: BTreeMap<&str, &str> = BTreeMap::new();
        for l in grafted {
            name_map.insert(l.original_name.as_str(), l.new_name.as_str());
            for alias in &l.aliases {
                name_map.insert(alias.as_str(), l.new_name.as_str());
            }
        }

        // Set soname and rpath on each grafted library.
        // Always set `$ORIGIN` if the library had an RPATH or depends on another grafted library.
        for lib in grafted {
            patchelf::set_soname(&lib.dest_path, &lib.new_name)?;
            let has_grafted_deps = lib.needed.iter().any(|n| name_map.contains_key(n.as_str()));
            if !lib.rpath.is_empty() || has_grafted_deps {
                patchelf::set_rpath(&lib.dest_path, &"$ORIGIN".to_string())?;
            }
        }

        // Rewrite DT_NEEDED in each artifact to reference new sonames.
        // Only replace entries that the artifact actually depends on to avoid
        // unnecessary patchelf invocations and errors when an old name is
        // absent from a given binary.
        for aa in audited {
            let artifact_deps: HashSet<&str> = aa
                .external_libs
                .iter()
                .map(|lib| lib.name.as_str())
                .collect();
            let replacements: Vec<_> = name_map
                .iter()
                .filter(|(old, _)| artifact_deps.contains(**old))
                .map(|(k, v)| (*k, v.to_string()))
                .collect();
            if !replacements.is_empty() {
                patchelf::replace_needed(&aa.artifact.path, &replacements)?;
            }
        }

        // Update cross-references between grafted libraries
        for lib in grafted {
            let lib_replacements: Vec<_> = lib
                .needed
                .iter()
                .filter_map(|n| {
                    name_map
                        .get(n.as_str())
                        .map(|new| (n.as_str(), new.to_string()))
                })
                .collect();
            if !lib_replacements.is_empty() {
                patchelf::replace_needed(&lib.dest_path, &lib_replacements)?;
            }
        }

        // Set RPATH on artifacts to find the libs directory.
        //
        // Skip artifacts that don't depend on any grafted library: the
        // RPATH would be dead code, and rewriting bytes for them would
        // pollute cargo's incremental cache (#2969). The skip mirrors
        // the corresponding `patch_required` prediction so
        // `copy_back_cargo_outputs` doesn't pay an unnecessary
        // reflink/copy for them either.
        for aa in audited {
            if aa.external_libs.is_empty() {
                continue;
            }
            let old_rpaths = patchelf::get_rpath(&aa.artifact.path)?;
            let rel = relpath(libs_dir, artifact_dir)?;
            let rel_slash = rel
                .to_slash()
                .with_context(|| format!("computed rpath is not valid UTF-8: {}", rel.display()))?;
            let origin_rpath = if rel_slash.is_empty() {
                "$ORIGIN".to_string()
            } else {
                format!("$ORIGIN/{rel_slash}")
            };
            // Prepend `$ORIGIN/...` ahead of any existing relative RPATHs and drop
            // build-host absolute paths so bundled `.libs/` takes precedence.
            let mut new_rpaths = vec![origin_rpath.clone()];
            for r in old_rpaths {
                if !r.starts_with('/') && r != origin_rpath && !new_rpaths.contains(&r) {
                    new_rpaths.push(r);
                }
            }
            let new_rpath = new_rpaths.join(":");
            patchelf::set_rpath(&aa.artifact.path, &new_rpath)?;
        }

        Ok(())
    }

    fn patch_editable(&self, audited: &[AuditedArtifact]) -> Result<()> {
        let mut patchelf_verified = false;
        for aa in audited {
            if aa.artifact.linked_paths.is_empty() {
                continue;
            }
            let old_rpaths = patchelf::get_rpath(&aa.artifact.path)?;
            let mut new_rpaths = old_rpaths.clone();
            for path in &aa.artifact.linked_paths {
                if !new_rpaths.contains(path) {
                    new_rpaths.push(path.to_string());
                }
            }
            if new_rpaths == old_rpaths {
                continue;
            }
            if !patchelf_verified {
                if let Err(err) = patchelf::verify_patchelf() {
                    eprintln!(
                        "⚠️ Warning: Failed to set rpath for {}: {}",
                        aa.artifact.path.display(),
                        err
                    );
                    return Ok(());
                }
                patchelf_verified = true;
            }
            let new_rpath = new_rpaths.join(":");
            if let Err(err) = patchelf::set_rpath(&aa.artifact.path, &new_rpath) {
                eprintln!(
                    "⚠️ Warning: Failed to set rpath for {}: {}",
                    aa.artifact.path.display(),
                    err
                );
            }
        }
        Ok(())
    }
}

/// Find external shared library dependencies (Linux/ELF specific).
///
/// Uses lddtree to resolve dependencies, then filters out the dynamic linker,
/// musl libc, and libraries on the policy whitelist.
fn find_external_libs(
    artifact: impl AsRef<Path>,
    policy: &Policy,
    sysroot: PathBuf,
    ld_paths: Vec<PathBuf>,
) -> Result<Vec<Library>, AuditWheelError> {
    let dep_analyzer = lddtree::DependencyAnalyzer::new(sysroot).library_paths(ld_paths);
    let deps = dep_analyzer
        .analyze(artifact)
        .map_err(AuditWheelError::DependencyAnalysisError)?;
    let mut ext_libs = Vec::new();
    for (_, lib) in deps.libraries {
        let name = &lib.name;
        // Skip dynamic linker/loader, musl libc, and white-listed libs
        if is_dynamic_linker(name)
            || name.starts_with("libc.")
            || policy.lib_whitelist.contains(name)
        {
            continue;
        }
        ext_libs.push(lib);
    }
    Ok(ext_libs)
}

/// For the given compilation result, return the manylinux/musllinux policy and
/// the external libs we need to add to repair it.
fn get_policy_and_libs(
    artifact: &BuildArtifact,
    platform_tag: Option<PlatformTag>,
    target: &Target,
    ld_paths: Vec<PathBuf>,
    allow_linking_libpython: bool,
) -> Result<(Policy, Vec<Library>)> {
    let (policy, should_repair) =
        auditwheel_rs(artifact, target, platform_tag, allow_linking_libpython).with_context(
            || {
                if let Some(platform_tag) = platform_tag {
                    format!("Error ensuring {platform_tag} compliance")
                } else {
                    "Error checking for manylinux/musllinux compliance".to_string()
                }
            },
        )?;
    let external_libs = if should_repair {
        let sysroot = get_sysroot_path(target).unwrap_or_else(|_| PathBuf::from("/"));

        let external_libs = find_external_libs(&artifact.path, &policy, sysroot, ld_paths)
            .with_context(|| {
                if let Some(platform_tag) = platform_tag {
                    format!("Error repairing wheel for {platform_tag} compliance")
                } else {
                    "Error repairing wheel for manylinux/musllinux compliance".to_string()
                }
            })?;
        if allow_linking_libpython {
            external_libs
                .into_iter()
                .filter(|lib| !IS_LIBPYTHON.is_match(&lib.name))
                .collect()
        } else {
            external_libs
        }
    } else {
        Vec::new()
    };

    // Check external libraries for versioned symbol requirements that may
    // require a stricter (less compatible, e.g. newer manylinux) policy than what
    // the main artifact alone would need. See https://github.com/PyO3/maturin/issues/1490
    let policy = if !external_libs.is_empty() {
        let (adjusted, offenders) = check_external_libs_policy(&policy, &external_libs, target)?;
        if platform_tag.is_some() && !offenders.is_empty() {
            let tag_kind = if policy.name.starts_with("musllinux") {
                "musllinux"
            } else {
                "manylinux"
            };
            bail!(
                "External libraries {offenders:?} require newer symbol versions than {policy} allows. \
                 Consider using --compatibility {adjusted} or a newer {tag_kind} tag"
            );
        }
        adjusted
    } else {
        policy
    };

    Ok((policy, external_libs))
}

/// Return the symbol versions required by external libraries that are not
/// allowed by the given policy.
fn unsatisfied_symbol_versions(
    policy: &Policy,
    arch: &str,
    versioned_libraries: &[VersionedLibrary],
) -> Vec<String> {
    // The unconstrained `linux` fallback imposes no symbol-version restrictions.
    if policy.name == "linux" {
        return Vec::new();
    }
    let arch_versions = match policy.symbol_versions.get(arch) {
        Some(v) => v,
        None => return vec!["(unsupported arch)".to_string()],
    };
    let mut unsatisfied = Vec::new();
    for library in versioned_libraries {
        if !policy.lib_whitelist.contains(&library.name) {
            continue;
        }
        for (name, versions_needed) in library.parsed_versions() {
            match arch_versions.get(&name) {
                Some(versions_allowed) => {
                    for v in versions_needed.difference(versions_allowed) {
                        unsatisfied.push(format!("{name}_{v}"));
                    }
                }
                None => {
                    for v in &versions_needed {
                        unsatisfied.push(format!("{name}_{v}"));
                    }
                }
            }
        }
    }
    unsatisfied.sort();
    unsatisfied
}

/// Check if external libraries require a newer glibc than the current policy allows.
/// Returns the adjusted policy and a list of descriptions for libraries that caused
/// a downgrade.
fn check_external_libs_policy(
    policy: &Policy,
    external_libs: &[Library],
    target: &Target,
) -> Result<(Policy, Vec<String>)> {
    let arch = target.target_arch().to_string();
    let mut platform_policies = if policy.name.starts_with("musllinux") {
        MUSLLINUX_POLICIES.clone()
    } else if policy.name.starts_with("manylinux") {
        MANYLINUX_POLICIES.clone()
    } else {
        get_default_platform_policies(target)
    };
    for p in &mut platform_policies {
        p.fixup_musl_libc_so_name(target.target_arch());
    }
    // Policies must be sorted from highest to lowest priority so we find the
    // best (most compatible) match first when iterating.
    debug_assert!(
        platform_policies
            .windows(2)
            .all(|w| w[0].priority >= w[1].priority)
    );

    let mut result = policy.clone();
    let mut offenders = Vec::new();
    for lib in external_libs {
        let lib_path = match lib.realpath.as_ref() {
            Some(path) => path,
            None => continue,
        };
        let buffer = fs_err::read(lib_path)
            .with_context(|| format!("Failed to read external library {}", lib_path.display()))?;
        let elf = match Elf::parse(&buffer) {
            Ok(elf) => elf,
            Err(_) => continue,
        };
        let versioned_libraries = find_versioned_libraries(&elf);
        if versioned_libraries.is_empty() {
            continue;
        }

        // Find the highest policy that this external library satisfies
        let unsatisfied = unsatisfied_symbol_versions(&result, &arch, &versioned_libraries);
        if unsatisfied.is_empty() {
            continue;
        }
        let mut matched = false;
        for candidate in platform_policies.iter() {
            if candidate.priority > result.priority {
                continue;
            }
            if unsatisfied_symbol_versions(candidate, &arch, &versioned_libraries).is_empty() {
                if candidate.priority < result.priority {
                    debug!(
                        "Downgrading tag to {candidate} because external library {} requires {}",
                        lib.name,
                        unsatisfied.join(", "),
                    );
                    offenders.push(format!("{} ({})", lib.name, unsatisfied.join(", ")));
                    result = candidate.clone();
                }
                matched = true;
                break;
            }
        }
        if !matched && result.name != "linux" {
            debug!(
                "Downgrading tag to linux because external library {} requires {}",
                lib.name,
                unsatisfied.join(", "),
            );
            offenders.push(format!("{} ({})", lib.name, unsatisfied.join(", ")));
            result = Policy::default();
        }
    }
    Ok((result, offenders))
}

/// Extract library search paths from RUSTFLAGS configuration.
fn extract_rustflags_library_paths(manifest_path: &Path, target: &Target) -> Option<Vec<PathBuf>> {
    let manifest_dir = manifest_path.parent()?;
    let config = cargo_config2::Config::load_with_cwd(manifest_dir).ok()?;
    let rustflags = config.rustflags(target.target_triple()).ok()??;

    // Encode the rustflags for parsing with the rustflags crate
    let encoded = rustflags.encode().ok()?;

    let mut library_paths = Vec::new();
    for flag in rustflags::from_encoded(encoded.as_ref()) {
        if let rustflags::Flag::LibrarySearchPath { kind: _, path } = flag {
            library_paths.push(path);
        }
    }

    if library_paths.is_empty() {
        None
    } else {
        Some(library_paths)
    }
}

#[cfg(test)]
mod tests {
    use crate::Target;
    use std::collections::{HashMap, HashSet};
    use std::path::{Path, PathBuf};

    #[test]
    fn test_extract_rustflags_library_paths() {
        // Create a temporary directory with a Cargo.toml and .cargo/config.toml
        let temp_dir = tempfile::tempdir().unwrap();
        let manifest_path = temp_dir.path().join("Cargo.toml");
        let cargo_dir = temp_dir.path().join(".cargo");
        let config_path = cargo_dir.join("config.toml");

        // Create the directories
        fs_err::create_dir_all(&cargo_dir).unwrap();

        // Create a minimal Cargo.toml
        fs_err::write(
            &manifest_path,
            r#"
[package]
name = "test-package"
version = "0.1.0"
edition = "2021"
"#,
        )
        .unwrap();

        // Create a config.toml with rustflags containing -L options
        fs_err::write(
            &config_path,
            r#"
[build]
rustflags = ["-L", "dependency=/usr/local/lib", "-L", "/some/other/path", "-C", "opt-level=3"]
"#,
        )
        .unwrap();

        // Test the function
        let target = Target::from_target_triple(None).unwrap();
        let paths = super::extract_rustflags_library_paths(&manifest_path, &target);

        if let Some(paths) = paths {
            assert_eq!(paths.len(), 2);
            assert!(
                paths
                    .iter()
                    .any(|p| p.to_string_lossy() == "/usr/local/lib")
            );
            assert!(
                paths
                    .iter()
                    .any(|p| p.to_string_lossy() == "/some/other/path")
            );
        } else {
            // It's possible that rustflags parsing fails in some environments,
            // so we just verify the function doesn't panic
            println!("No rustflags library paths found, which is acceptable");
        }
    }

    #[test]
    fn test_extract_rustflags_library_paths_no_config() {
        // Test with a directory that has no cargo config
        let temp_dir = tempfile::tempdir().unwrap();
        let manifest_path = temp_dir.path().join("Cargo.toml");

        // Create a minimal Cargo.toml
        fs_err::write(
            &manifest_path,
            r#"
[package]
name = "test-package"
version = "0.1.0"
edition = "2021"
"#,
        )
        .unwrap();

        let target = Target::from_target_triple(None).unwrap();
        let paths = super::extract_rustflags_library_paths(&manifest_path, &target);

        // Should return None when there's no cargo config with rustflags
        assert!(paths.is_none());
    }

    #[test]
    fn undefined_manylinux_policy_returns_error_without_panicking() {
        use crate::PlatformTag;
        use crate::artifact::{BuildArtifact, CargoOutputState};

        let temp_dir = tempfile::tempdir().unwrap();
        let elf_path = temp_dir.path().join("libdemo.so");
        let mut elf_header = [0u8; 64];
        elf_header[0..7].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1]);
        elf_header[16..18].copy_from_slice(&3u16.to_le_bytes());
        elf_header[18..20].copy_from_slice(&62u16.to_le_bytes());
        elf_header[20..24].copy_from_slice(&1u32.to_le_bytes());
        elf_header[52..54].copy_from_slice(&64u16.to_le_bytes());
        fs_err::write(&elf_path, elf_header).unwrap();

        let artifact = BuildArtifact {
            path: elf_path,
            import_lib_path: None,
            debuginfo_path: None,
            linked_paths: Vec::new(),
            thin_artifacts: Vec::new(),
            staging: CargoOutputState::NotStaged,
        };
        let target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        let err = super::get_policy_and_libs(
            &artifact,
            Some(PlatformTag::Manylinux {
                major: 2,
                minor: 99,
            }),
            &target,
            Vec::new(),
            false,
        )
        .unwrap_err();

        assert_eq!(err.to_string(), "Error ensuring manylinux_2_99 compliance");
        assert_eq!(
            err.source().unwrap().to_string(),
            "manylinux_2_99 compatibility policy is not defined by auditwheel yet, pass `--auditwheel=skip` to proceed anyway"
        );
    }

    fn build_synthetic_elf64(
        big_endian: bool,
        machine: u16,
        needed: &[&str],
        verneed: &[(&str, &[&str])],
        oob_verneed_offset: bool,
    ) -> Vec<u8> {
        let put_u16 = |buf: &mut Vec<u8>, v: u16| {
            buf.extend_from_slice(&if big_endian {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            });
        };
        let put_u32 = |buf: &mut Vec<u8>, v: u32| {
            buf.extend_from_slice(&if big_endian {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            });
        };
        let put_u64 = |buf: &mut Vec<u8>, v: u64| {
            buf.extend_from_slice(&if big_endian {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            });
        };

        let mut dynstr = vec![0u8];
        let mut add_str = |s: &str| -> u32 {
            let off = dynstr.len() as u32;
            dynstr.extend_from_slice(s.as_bytes());
            dynstr.push(0);
            off
        };
        let needed_offs: Vec<u32> = needed.iter().map(|s| add_str(s)).collect();
        let verneed_offs: Vec<(u32, Vec<u32>)> = verneed
            .iter()
            .map(|(lib, vers)| {
                let lib_off = if oob_verneed_offset {
                    0x0fff_0000
                } else {
                    add_str(lib)
                };
                let v_offs = vers
                    .iter()
                    .map(|v| {
                        if oob_verneed_offset {
                            0x0fff_0000
                        } else {
                            add_str(v)
                        }
                    })
                    .collect();
                (lib_off, v_offs)
            })
            .collect();
        while dynstr.len() % 8 != 0 {
            dynstr.push(0);
        }

        let ehdr_size = 64u64;
        let phdr_size = 56u64;
        let phdr_count = 2u16; // PT_LOAD + PT_DYNAMIC
        let phoff = ehdr_size;
        let dynstr_off = phoff + phdr_size * u64::from(phdr_count);
        let dynstr_size = dynstr.len() as u64;

        // .dynamic: DT_STRTAB(5), DT_STRSZ(10), DT_NEEDED(1)*N, DT_NULL(0)
        let mut dynamic = Vec::new();
        put_u64(&mut dynamic, 5);
        put_u64(&mut dynamic, dynstr_off);
        put_u64(&mut dynamic, 10);
        put_u64(&mut dynamic, dynstr_size);
        for off in needed_offs {
            put_u64(&mut dynamic, 1);
            put_u64(&mut dynamic, u64::from(off));
        }
        put_u64(&mut dynamic, 0);
        put_u64(&mut dynamic, 0);
        let dynamic_off = dynstr_off + dynstr_size;
        let dynamic_size = dynamic.len() as u64;

        // .gnu.version_r (SHT_GNU_VERNEED = 0x6ffffffe)
        let mut verneed_sec = Vec::new();
        for (i, (lib_off, v_offs)) in verneed_offs.iter().enumerate() {
            let vn_cnt = v_offs.len() as u16;
            let vn_aux = 16u32;
            let vn_next = if i + 1 < verneed_offs.len() {
                16u32 + 16u32 * (v_offs.len() as u32)
            } else {
                0u32
            };
            put_u16(&mut verneed_sec, 1); // vn_version
            put_u16(&mut verneed_sec, vn_cnt);
            put_u32(&mut verneed_sec, *lib_off);
            put_u32(&mut verneed_sec, vn_aux);
            put_u32(&mut verneed_sec, vn_next);
            for (j, v_off) in v_offs.iter().enumerate() {
                let vna_next = if j + 1 < v_offs.len() { 16u32 } else { 0u32 };
                put_u32(&mut verneed_sec, 0); // vna_hash
                put_u16(&mut verneed_sec, 0); // vna_flags
                put_u16(&mut verneed_sec, (j + 2) as u16); // vna_other
                put_u32(&mut verneed_sec, *v_off);
                put_u32(&mut verneed_sec, vna_next);
            }
        }
        let verneed_off = dynamic_off + dynamic_size;
        let verneed_size = verneed_sec.len() as u64;

        let shoff = verneed_off + verneed_size;
        let shnum = if verneed.is_empty() { 3u16 } else { 4u16 };
        let total_size = shoff + 64 * u64::from(shnum);

        let mut buf = Vec::with_capacity(total_size as usize);
        // ELF64 header
        buf.extend_from_slice(&[
            0x7f,
            b'E',
            b'L',
            b'F',
            2,
            if big_endian { 2 } else { 1 },
            1,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ]);
        put_u16(&mut buf, 3); // ET_DYN
        put_u16(&mut buf, machine);
        put_u32(&mut buf, 1); // EV_CURRENT
        put_u64(&mut buf, 0); // e_entry
        put_u64(&mut buf, phoff);
        put_u64(&mut buf, shoff);
        put_u32(&mut buf, 0); // e_flags
        put_u16(&mut buf, 64); // e_ehsize
        put_u16(&mut buf, phdr_size as u16);
        put_u16(&mut buf, phdr_count);
        put_u16(&mut buf, 64); // e_shentsize
        put_u16(&mut buf, shnum);
        put_u16(&mut buf, 0); // e_shstrndx

        // Program headers: PT_LOAD (1) covering entire file at vaddr 0, and PT_DYNAMIC (2)
        for (p_type, p_offset, p_size) in
            [(1u32, 0u64, total_size), (2u32, dynamic_off, dynamic_size)]
        {
            put_u32(&mut buf, p_type);
            put_u32(&mut buf, 5); // PF_R | PF_X
            put_u64(&mut buf, p_offset);
            put_u64(&mut buf, p_offset); // p_vaddr == p_offset
            put_u64(&mut buf, p_offset); // p_paddr
            put_u64(&mut buf, p_size);
            put_u64(&mut buf, p_size);
            put_u64(&mut buf, 0x1000);
        }

        buf.extend_from_slice(&dynstr);
        buf.extend_from_slice(&dynamic);
        buf.extend_from_slice(&verneed_sec);

        // Section headers
        let write_shdr = |buf: &mut Vec<u8>,
                          sh_type: u32,
                          sh_offset: u64,
                          sh_size: u64,
                          sh_link: u32,
                          sh_info: u32,
                          sh_entsize: u64| {
            put_u32(buf, 0); // sh_name
            put_u32(buf, sh_type);
            put_u64(buf, 2); // SHF_ALLOC
            put_u64(buf, sh_offset);
            put_u64(buf, sh_offset);
            put_u64(buf, sh_size);
            put_u32(buf, sh_link);
            put_u32(buf, sh_info);
            put_u64(buf, 8); // sh_addralign
            put_u64(buf, sh_entsize);
        };
        write_shdr(&mut buf, 0, 0, 0, 0, 0, 0); // SHT_NULL
        write_shdr(&mut buf, 3, dynstr_off, dynstr_size, 0, 0, 0); // SHT_STRTAB (.dynstr)
        write_shdr(&mut buf, 6, dynamic_off, dynamic_size, 1, 0, 16); // SHT_DYNAMIC
        if !verneed.is_empty() {
            write_shdr(
                &mut buf,
                0x6fff_fffe,
                verneed_off,
                verneed_size,
                1,
                verneed.len() as u32,
                0,
            );
        }
        buf
    }

    #[test]
    fn test_versioned_library_parsed_versions_and_dynamic_linkers_and_libpython() {
        let vl = super::VersionedLibrary {
            name: "libc.so.6".to_string(),
            versions: HashSet::from([
                "GLIBC_2.17".to_string(),
                "GLIBC_2.2.5".to_string(),
                "GCC_3.0".to_string(),
                "NOUNDERSCORE".to_string(),
            ]),
        };
        let parsed = vl.parsed_versions();
        assert_eq!(
            parsed["GLIBC"],
            HashSet::from(["2.17".to_string(), "2.2.5".to_string()])
        );
        assert_eq!(parsed["GCC"], HashSet::from(["3.0".to_string()]));
        assert!(!parsed.contains_key("NOUNDERSCORE"));

        // Dynamic linkers across architectures (x86_64, ppc64le, ppc64/s390x, musl)
        for linker in [
            "ld-linux-x86-64.so.2",
            "ld64.so.2",
            "ld64.so.1",
            "ld-musl-aarch64.so.1",
            "ld-musl-x86_64.so.1",
        ] {
            assert!(super::is_dynamic_linker(linker), "{linker}");
        }
        for regular in ["libc.so.6", "libfoo.so.1"] {
            assert!(!super::is_dynamic_linker(regular), "{regular}");
        }

        // IS_LIBPYTHON covers Python <=3.7 m/u ABI flags and 3.13+ free-threaded t flag
        for py in [
            "libpython3.7m.so.1.0",
            "libpython3.7mu.so.1.0",
            "libpython3.12.so.1.0",
            "libpython3.13t.so.1.0",
        ] {
            assert!(super::IS_LIBPYTHON.is_match(py), "{py}");
        }
        for non_py in ["libpython3.so", "libfoo.so.1", "my_libpython3.12.so.1.0"] {
            assert!(!super::IS_LIBPYTHON.is_match(non_py), "{non_py}");
        }
    }

    #[test]
    fn test_unsupported_elf_abi() {
        // A bare little-endian ELF32 header
        let elf32 = |machine: u16, flags: u32| {
            let mut buf = vec![0x7f, b'E', b'L', b'F', 1, 1, 1];
            buf.resize(16, 0);
            for half in [3u16, machine] {
                buf.extend_from_slice(&half.to_le_bytes());
            }
            for word in [1u32, 0, 0, 0, flags] {
                buf.extend_from_slice(&word.to_le_bytes());
            }
            for half in [52u16, 32, 0, 40, 0, 0] {
                buf.extend_from_slice(&half.to_le_bytes());
            }
            buf
        };
        for (bytes, expected) in [
            (elf32(40, 0x0500_0400), None),
            (elf32(40, 0x0500_0200), Some("soft-float")),
            (elf32(40, 0x0400_0400), Some("not EABI version 5")),
            (elf32(3, 0), None),
            (build_synthetic_elf64(false, 62, &[], &[], false), None),
        ] {
            let elf = goblin::elf::Elf::parse(&bytes).unwrap();
            assert_eq!(super::unsupported_elf_abi(&elf), expected);
        }
    }

    #[test]
    fn test_policy_is_satisfied_symbol_versions_namespaces_linkers_and_libpython() {
        use crate::PlatformTag;

        let elf_bytes = build_synthetic_elf64(false, 62, &[], &[], false);
        let elf = goblin::elf::Elf::parse(&elf_bytes).unwrap();
        let manylinux_2_17 = super::Policy::from_tag(&PlatformTag::manylinux2014()).unwrap();

        // 1. Dynamic linkers ld64.so.2 (ppc64le) and ld64.so.1 (s390x) are ignored
        super::policy_is_satisfied(
            &manylinux_2_17,
            &elf,
            "ppc64le",
            &["ld64.so.2".to_string(), "libc.so.6".to_string()],
            &[],
            false,
        )
        .unwrap();
        super::policy_is_satisfied(
            &manylinux_2_17,
            &elf,
            "s390x",
            &["ld64.so.1".to_string(), "libc.so.6".to_string()],
            &[],
            false,
        )
        .unwrap();

        // 2. libpython3.7m.so.1.0 is rejected unless allow_linking_libpython=true
        let err = super::policy_is_satisfied(
            &manylinux_2_17,
            &elf,
            "x86_64",
            &["libpython3.7m.so.1.0".to_string()],
            &[],
            false,
        )
        .unwrap_err();
        assert!(
            matches!(err, super::AuditWheelError::LinksLibPythonError(ref n) if n == "libpython3.7m.so.1.0"),
            "unexpected error: {err:?}"
        );
        super::policy_is_satisfied(
            &manylinux_2_17,
            &elf,
            "x86_64",
            &["libpython3.7m.so.1.0".to_string()],
            &[],
            true,
        )
        .unwrap();

        // 3. Stripped ELF with too-new GLIBC version falls back to "offending versions:" (#303, 10a84876)
        let err = super::policy_is_satisfied(
            &manylinux_2_17,
            &elf,
            "x86_64",
            &["libc.so.6".to_string()],
            &[super::VersionedLibrary {
                name: "libc.so.6".to_string(),
                versions: HashSet::from(["GLIBC_2.38".to_string()]),
            }],
            false,
        )
        .unwrap_err();
        match err {
            super::AuditWheelError::VersionedSymbolTooNewError(_, offenders) => {
                assert_eq!(offenders, vec!["libc.so.6 offending versions: GLIBC_2.38"]);
            }
            other => panic!("unexpected error: {other:?}"),
        }

        // 4. Unknown symbol version namespace returns error instead of panicking (#1490, 4b065d32)
        let err = super::policy_is_satisfied(
            &manylinux_2_17,
            &elf,
            "x86_64",
            &["libc.so.6".to_string()],
            &[super::VersionedLibrary {
                name: "libc.so.6".to_string(),
                versions: HashSet::from(["UNKNOWNNS_1.0".to_string()]),
            }],
            false,
        )
        .unwrap_err();
        match err {
            super::AuditWheelError::VersionedSymbolTooNewError(_, offenders) => {
                assert!(
                    offenders
                        .iter()
                        .any(|s| s.contains("unknown symbol namespace UNKNOWNNS")),
                    "unexpected offenders: {offenders:?}"
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn test_find_versioned_libraries_big_endian_s390x_and_oob_offsets() {
        // Big-endian s390x ELF64 (EM_S390 = 22) with libc.so.6 + ld64.so.1
        let be_bytes = build_synthetic_elf64(
            true,
            22,
            &["libc.so.6", "ld64.so.1"],
            &[
                ("libc.so.6", &["GLIBC_2.17"]),
                ("ld64.so.1", &["GLIBC_2.3"]),
            ],
            false,
        );
        let be_elf = goblin::elf::Elf::parse(&be_bytes).unwrap();
        let libs = super::find_versioned_libraries(&be_elf);
        assert_eq!(libs.len(), 1);
        assert_eq!(libs[0].name, "libc.so.6");
        assert_eq!(libs[0].versions, HashSet::from(["GLIBC_2.17".to_string()]));

        // Out-of-bounds dynstrtab offsets must not panic
        let oob_bytes =
            build_synthetic_elf64(true, 22, &[], &[("libc.so.6", &["GLIBC_2.17"])], true);
        let oob_elf = goblin::elf::Elf::parse(&oob_bytes).unwrap();
        let oob_libs = super::find_versioned_libraries(&oob_elf);
        assert!(oob_libs.is_empty());
    }

    #[test]
    fn test_unsatisfied_symbol_versions_and_check_external_libs_policy() {
        use crate::PlatformTag;

        let manylinux_2_17 = super::Policy::from_tag(&PlatformTag::manylinux2014()).unwrap();
        let mut musllinux_1_2 =
            super::Policy::from_tag(&PlatformTag::Musllinux { major: 1, minor: 2 }).unwrap();
        musllinux_1_2.fixup_musl_libc_so_name(crate::target::Arch::X86_64);

        // Unsatisfied versions sorted on manylinux
        let vers = super::unsatisfied_symbol_versions(
            &manylinux_2_17,
            "x86_64",
            &[super::VersionedLibrary {
                name: "libc.so.6".to_string(),
                versions: HashSet::from([
                    "GLIBC_2.34".to_string(),
                    "GLIBC_2.29".to_string(),
                    "GLIBC_2.2.5".to_string(),
                ]),
            }],
        );
        assert_eq!(vers, vec!["GLIBC_2.29", "GLIBC_2.34"]);

        // Non-whitelisted lib on musllinux is ignored (bundled, not host ABI)
        let musl_vers = super::unsatisfied_symbol_versions(
            &musllinux_1_2,
            "x86_64",
            &[super::VersionedLibrary {
                name: "libstdc++.so.6".to_string(),
                versions: HashSet::from(["GLIBCXX_3.4.30".to_string()]),
            }],
        );
        assert!(musl_vers.is_empty());

        // Linux fallback policy and unsupported arch
        assert!(
            super::unsatisfied_symbol_versions(&super::Policy::default(), "x86_64", &[]).is_empty()
        );
        let manylinux_2_12 = super::Policy::from_tag(&PlatformTag::manylinux2010()).unwrap();
        assert_eq!(
            super::unsatisfied_symbol_versions(
                &manylinux_2_12,
                "aarch64",
                &[super::VersionedLibrary {
                    name: "libc.so.6".to_string(),
                    versions: HashSet::from(["GLIBC_2.17".to_string()]),
                }],
            ),
            vec!["(unsupported arch)"]
        );

        let temp_dir = tempfile::tempdir().unwrap();
        let lib_cxx_path = temp_dir.path().join("libfoo_cxx.so");
        fs_err::write(
            &lib_cxx_path,
            build_synthetic_elf64(
                false,
                62,
                &["libstdc++.so.6"],
                &[("libstdc++.so.6", &["GLIBCXX_3.4.30"])],
                false,
            ),
        )
        .unwrap();
        let make_lib = |name: &str, path: PathBuf| lddtree::Library {
            name: name.to_string(),
            path: path.clone(),
            realpath: Some(path),
            needed: Vec::new(),
            rpath: Vec::new(),
        };

        // Musllinux external lib using libstdc++ must NOT downgrade musllinux_1_2
        let mut musl_target =
            Target::from_resolved_target_triple("x86_64-unknown-linux-musl").unwrap();
        musl_target.set_cross_compiling(true);
        let (final_policy, offenders) = super::check_external_libs_policy(
            &musllinux_1_2,
            &[make_lib("libfoo_cxx.so", lib_cxx_path)],
            &musl_target,
        )
        .unwrap();
        assert_eq!(final_policy.name, "musllinux_1_2");
        assert!(offenders.is_empty());

        // Manylinux external lib requiring GLIBC_2.29 downgrades policy and reports offending version
        let lib_glibc_path = temp_dir.path().join("libfoo.so");
        fs_err::write(
            &lib_glibc_path,
            build_synthetic_elf64(
                false,
                62,
                &["libc.so.6"],
                &[("libc.so.6", &["GLIBC_2.29"])],
                false,
            ),
        )
        .unwrap();
        let mut gnu_target =
            Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        gnu_target.set_cross_compiling(true);
        let (downgraded, offenders) = super::check_external_libs_policy(
            &manylinux_2_17,
            &[make_lib("libfoo.so", lib_glibc_path)],
            &gnu_target,
        )
        .unwrap();
        assert_eq!(downgraded.name, "manylinux_2_31");
        assert_eq!(offenders, vec!["libfoo.so (GLIBC_2.29)"]);

        // External lib requiring impossible GLIBC_2.99 falls back to generic linux policy
        let lib_future_path = temp_dir.path().join("libfuture.so");
        fs_err::write(
            &lib_future_path,
            build_synthetic_elf64(
                false,
                62,
                &["libc.so.6"],
                &[("libc.so.6", &["GLIBC_2.99"])],
                false,
            ),
        )
        .unwrap();
        let (fallback, offenders) = super::check_external_libs_policy(
            &manylinux_2_17,
            &[make_lib("libfuture.so", lib_future_path)],
            &gnu_target,
        )
        .unwrap();
        assert_eq!(fallback.name, "linux");
        assert_eq!(offenders, vec!["libfuture.so (GLIBC_2.99)"]);
    }

    #[test]
    fn test_find_external_libs_skips_ld_musl_and_errors_on_invalid_file() {
        let sysroot = tempfile::tempdir().unwrap();
        let lib_dir = sysroot.path().join("lib");
        let usr_lib_dir = sysroot.path().join("usr/lib");
        fs_err::create_dir_all(&lib_dir).unwrap();
        fs_err::create_dir_all(&usr_lib_dir).unwrap();

        let stub_elf = build_synthetic_elf64(false, 62, &[], &[], false);
        fs_err::write(lib_dir.join("ld-musl-x86_64.so.1"), &stub_elf).unwrap();
        fs_err::write(lib_dir.join("libc.musl-x86_64.so.1"), &stub_elf).unwrap();
        fs_err::write(usr_lib_dir.join("libcustom.so.1"), &stub_elf).unwrap();

        let main_elf = sysroot.path().join("ext.so");
        fs_err::write(
            &main_elf,
            build_synthetic_elf64(
                false,
                62,
                &[
                    "ld-musl-x86_64.so.1",
                    "libc.musl-x86_64.so.1",
                    "libcustom.so.1",
                ],
                &[],
                false,
            ),
        )
        .unwrap();

        let mut musllinux_1_2 =
            super::Policy::from_tag(&crate::PlatformTag::Musllinux { major: 1, minor: 2 }).unwrap();
        musllinux_1_2.fixup_musl_libc_so_name(crate::target::Arch::X86_64);

        let libs = super::find_external_libs(
            &main_elf,
            &musllinux_1_2,
            sysroot.path().to_path_buf(),
            vec![usr_lib_dir],
        )
        .unwrap();
        let names: Vec<&str> = libs.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["libcustom.so.1"]);

        // Invalid non-ELF file returns DependencyAnalysisError instead of panicking
        let bad_file = sysroot.path().join("not_an_elf.so");
        fs_err::write(&bad_file, b"not an elf").unwrap();
        let err = super::find_external_libs(
            &bad_file,
            &musllinux_1_2,
            sysroot.path().to_path_buf(),
            Vec::new(),
        )
        .unwrap_err();
        assert!(
            matches!(err, super::AuditWheelError::DependencyAnalysisError(_)),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn test_auditwheel_rs_marks_cross_compiled_wheel_for_repair_and_elf_repairer_patch_required() {
        use crate::PlatformTag;
        use crate::artifact::{BuildArtifact, CargoOutputState};
        use crate::auditwheel::repair::{AuditedArtifact, PatchKind, WheelRepairer};

        let temp_dir = tempfile::tempdir().unwrap();
        let elf_path = temp_dir.path().join("ext.so");
        fs_err::write(
            &elf_path,
            build_synthetic_elf64(false, 62, &["libc.so.6", "libcustom.so.1"], &[], false),
        )
        .unwrap();

        let mut target = Target::from_resolved_target_triple("x86_64-unknown-linux-gnu").unwrap();
        target.set_cross_compiling(true);

        let build_artifact = BuildArtifact {
            path: elf_path.clone(),
            import_lib_path: None,
            debuginfo_path: None,
            linked_paths: Vec::new(),
            thin_artifacts: Vec::new(),
            staging: CargoOutputState::NotStaged,
        };
        let (_, should_repair) =
            super::auditwheel_rs(&build_artifact, &target, None, false).unwrap();
        assert!(should_repair);

        let (policy, should_repair) = super::auditwheel_rs(
            &build_artifact,
            &target,
            Some(PlatformTag::manylinux2014()),
            false,
        )
        .unwrap();
        assert_eq!(policy.name, "manylinux_2_17");
        assert!(should_repair);

        let make_artifact = |with_ext: bool, with_linked: bool| AuditedArtifact {
            artifact: BuildArtifact {
                path: elf_path.clone(),
                import_lib_path: None,
                debuginfo_path: None,
                linked_paths: if with_linked {
                    vec!["/tmp/libs".to_string()]
                } else {
                    Vec::new()
                },
                thin_artifacts: Vec::new(),
                staging: CargoOutputState::NotStaged,
            },
            external_libs: if with_ext {
                vec![lddtree::Library {
                    name: "libcustom.so.1".to_string(),
                    path: temp_dir.path().join("libcustom.so.1"),
                    realpath: None,
                    needed: Vec::new(),
                    rpath: Vec::new(),
                }]
            } else {
                Vec::new()
            },
            arch_requirements: HashMap::new(),
        };

        let repairer = super::ElfRepairer {
            platform_tag: None,
            target,
            manifest_path: temp_dir.path().join("Cargo.toml"),
            allow_linking_libpython: false,
        };
        let repair_batch = [make_artifact(true, false), make_artifact(false, true)];
        let repair_kind = PatchKind::Repair {
            grafted: &[],
            libs_dir: Path::new("pkg.libs"),
            artifact_dir: Path::new("pkg"),
        };
        assert_eq!(
            repairer.patch_required(&repair_batch, &repair_kind),
            vec![true, false]
        );
        assert_eq!(
            repairer.patch_required(&repair_batch, &PatchKind::Editable),
            vec![false, true]
        );
    }
}
