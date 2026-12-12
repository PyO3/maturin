//! Bridge model detection from cargo metadata.
//!
//! This module inspects the dependency graph and feature flags of a crate
//! to determine which binding model (pyo3, cffi, uniffi, bin) to use,
//! whether abi3 is enabled, and whether `generate-import-lib` is active.

use super::{
    ABI3T_MINIMUM_PYTHON_MINOR, Bindings, BridgeModel, InterpreterAbiInfo, PyO3, PyO3Crate,
    PyO3MetadataRaw, StableAbi, StableAbiKind, StableAbiVersion,
};
use crate::pyproject_toml::{FeatureConditionEnv, FeatureSpec};
use crate::{CargoOptions, PyProjectToml};
use anyhow::{Context, Result, bail};
use cargo_metadata::{CrateType, Metadata, Node, PackageId, TargetKind};
use std::collections::{HashMap, HashSet};
use std::process::Command;

// pyo3-ffi is ordered first because it is newer and more restrictive.
const PYO3_BINDING_CRATES: [PyO3Crate; 2] = [PyO3Crate::PyO3Ffi, PyO3Crate::PyO3];

/// Tries to determine the [`BridgeModel`] for the target crate.
///
/// Inspects cargo metadata to detect pyo3/cffi/uniffi bindings, abi3 support,
/// and extension-module feature usage. If `bridge` is `Some`, the binding type
/// is forced; otherwise it's auto-detected from dependencies and target types.
///
/// Conditional pyo3/pyo3-ffi features from pyproject.toml are excluded from
/// abi3 inference here. Use [`upgrade_bridge_stable_abi`] after interpreter resolution
/// to evaluate them.
#[cfg(any(test, feature = "scaffolding"))]
pub fn find_bridge(
    cargo_metadata: &Metadata,
    bridge: Option<Bindings>,
    cargo_options: &CargoOptions,
) -> Result<BridgeModel> {
    let deps = CrateDependencies::resolve(cargo_metadata, cargo_options)?;
    find_bridge_with_deps(cargo_metadata, bridge, &deps)
}

/// [`find_bridge`] with an already-resolved dependency graph, so callers that
/// also need [`CrateDependencies`] elsewhere resolve it only once.
pub fn find_bridge_with_deps(
    cargo_metadata: &Metadata,
    bridge: Option<Bindings>,
    deps: &CrateDependencies,
) -> Result<BridgeModel> {
    let no_extra_features = HashMap::new();
    let root_package = cargo_metadata
        .root_package()
        .context("Expected cargo to return metadata with root_package")?;
    let targets: Vec<_> = root_package
        .targets
        .iter()
        .filter(|target| {
            target.kind.iter().any(|kind| {
                !matches!(
                    kind,
                    TargetKind::Bench
                        | TargetKind::CustomBuild
                        | TargetKind::Example
                        | TargetKind::ProcMacro
                        | TargetKind::Test
                )
            })
        })
        .flat_map(|target| target.crate_types.iter().cloned())
        .collect();

    let bridge = if let Some(bindings) = bridge {
        match bindings {
            Bindings::Cffi => BridgeModel::Cffi,
            Bindings::UniFfi => BridgeModel::UniFfi,
            Bindings::Bin => {
                let bindings = find_pyo3_bindings(cargo_metadata, deps, None)?;
                BridgeModel::Bin(bindings)
            }
            Bindings::PyO3 => {
                let bindings = find_pyo3_bindings(cargo_metadata, deps, None)?
                    .context("`--bindings pyo3` specified, but neither `pyo3` nor `pyo3-ffi` was found in Cargo dependencies")?;
                BridgeModel::PyO3(bindings)
            }
            Bindings::PyO3Ffi => {
                let bindings = find_pyo3_bindings(cargo_metadata, deps, Some(PyO3Crate::PyO3Ffi))?
                    .context("`--bindings pyo3-ffi` specified, but `pyo3-ffi` was not found in Cargo dependencies")?;
                BridgeModel::PyO3(bindings)
            }
        }
    } else {
        match find_pyo3_bindings(cargo_metadata, deps, None)? {
            Some(bindings) => {
                if !targets.contains(&CrateType::CDyLib) && targets.contains(&CrateType::Bin) {
                    BridgeModel::Bin(Some(bindings))
                } else {
                    BridgeModel::PyO3(bindings)
                }
            }
            None => {
                if deps.contains("uniffi") {
                    BridgeModel::UniFfi
                } else if targets.contains(&CrateType::CDyLib) {
                    BridgeModel::Cffi
                } else if targets.contains(&CrateType::Bin) {
                    BridgeModel::Bin(None)
                } else {
                    bail!(
                        "Couldn't detect the binding type; Please specify them with --bindings/-b"
                    )
                }
            }
        }
    };

    if !bridge.is_pyo3() {
        return Ok(bridge);
    }

    for &lib in PYO3_BINDING_CRATES.iter() {
        if !bridge.is_bin() && bridge.is_pyo3_crate(lib) {
            let lib_name = lib.as_str();
            let pyo3 = bridge.pyo3().expect("should be pyo3 bindings");
            let version = &pyo3.version;
            if should_warn_missing_extension_module(version, &deps.features(lib_name)) {
                // pyo3 0.26+ will use the `PYO3_BUILD_EXTENSION_MODULE` env var instead
                eprintln!(
                    "⚠️  Warning: You're building a library without activating {lib}'s \
                    `extension-module` feature. \
                    See https://pyo3.rs/v{version}/building-and-distribution.html#the-extension-module-feature"
                );
            }

            enum NoInterpreter {}
            impl super::private::Sealed for NoInterpreter {}
            impl InterpreterAbiInfo for NoInterpreter {
                fn major(&self) -> usize {
                    match *self {}
                }
                fn minor(&self) -> usize {
                    match *self {}
                }
                fn implementation_name(&self) -> &str {
                    match *self {}
                }
                fn has_stable_api(&self, _kind: StableAbiKind) -> bool {
                    match *self {}
                }
            }
            return if let Some(stable_abi) =
                has_stable_abi::<NoInterpreter>(deps, &no_extra_features, &[])?
            {
                let bindings = PyO3 {
                    crate_name: lib,
                    version: pyo3.version.clone(),
                    stable_abi: Some(stable_abi),
                    metadata: pyo3.metadata.clone(),
                };
                Ok(BridgeModel::PyO3(bindings))
            } else {
                Ok(bridge)
            };
        }
    }

    Ok(bridge)
}

/// Select the stable ABI for a bridge model after interpreter resolution.
///
/// This is the second phase of bridge detection: [`find_bridge`] excludes
/// conditional features and picks a conservative default, then after
/// interpreter resolution this function re-checks plain and conditional
/// stable ABI features and chooses the single stable ABI family this build
/// should attempt.
pub fn upgrade_bridge_stable_abi<I: InterpreterAbiInfo>(
    bridge: BridgeModel,
    deps: &CrateDependencies,
    pyproject: Option<&PyProjectToml>,
    interpreters: &[I],
) -> Result<BridgeModel> {
    // Stable ABI only applies to PyO3 extension modules, not `bin` wheels.
    let BridgeModel::PyO3(ref pyo3) = bridge else {
        return Ok(bridge);
    };

    let extra_pyo3_features = pyo3_features_from_conditional(pyproject, interpreters);
    if let Some(stable_abi) = has_stable_abi(deps, &extra_pyo3_features, interpreters)? {
        let upgraded = PyO3 {
            stable_abi: Some(stable_abi),
            ..pyo3.clone()
        };
        return Ok(BridgeModel::PyO3(upgraded));
    }

    Ok(bridge)
}

/// Check whether `generate-import-lib` feature is enabled in pyo3.
///
/// pyo3 0.16.4+ supports building abi3 wheels without a working Python interpreter
/// for Windows when `generate-import-lib` feature is enabled.
/// pyo3 0.29.0+ uses raw-dylib linking on Windows, so import library generation
/// is no longer needed and this effectively always returns true.
pub fn has_windows_import_lib_support(
    cargo_metadata: &Metadata,
    deps: &CrateDependencies,
) -> Result<bool> {
    // Prefer pyo3 over pyo3-ffi. If pyo3 is present but multi-version, do not
    // fall through to a modern pyo3-ffi and claim support the old pyo3 build
    // script may still lack.
    if deps.contains("pyo3") {
        let Some(pyo3_crate) = deps.get_unambiguous("pyo3") else {
            return Ok(false);
        };
        return Ok(import_lib_support_for(
            cargo_metadata,
            deps,
            "pyo3",
            pyo3_crate,
        ));
    }
    if let Some(pyo3_crate) = deps.get_unambiguous("pyo3-ffi") {
        return Ok(import_lib_support_for(
            cargo_metadata,
            deps,
            "pyo3-ffi",
            pyo3_crate,
        ));
    }
    Ok(false)
}

fn import_lib_support_for(
    cargo_metadata: &Metadata,
    deps: &CrateDependencies,
    lib: &str,
    pyo3_crate: &Node,
) -> bool {
    let pyo3_version = &cargo_metadata[&pyo3_crate.id].version;
    if pyo3_version >= &semver::Version::new(0, 29, 0) {
        return true;
    }
    deps.features(lib)
        .iter()
        .any(|&x| x == "generate-import-lib" || x == "generate-abi3-import-lib")
}

fn has_stable_abi<I: InterpreterAbiInfo>(
    deps: &CrateDependencies,
    extra_features: &HashMap<&str, Vec<String>>,
    interpreters: &[I],
) -> Result<Option<StableAbi>> {
    let abi3t = has_stable_abi_from_kind(deps, extra_features, StableAbiKind::Abi3t)?;
    let abi3 = has_stable_abi_from_kind(deps, extra_features, StableAbiKind::Abi3)?;

    let selected = [abi3t, abi3].into_iter().flatten().find(|stable_abi| {
        interpreters.iter().any(|interpreter| {
            interpreter.has_stable_api(stable_abi.kind)
                && stable_abi
                    .version
                    .min_version()
                    .is_none_or(|(major, minor)| {
                        (interpreter.major(), interpreter.minor())
                            >= (usize::from(major), usize::from(minor))
                    })
        })
    });

    // If no resolved interpreter can use either stable ABI, keep abi3 as the
    // conservative project marker when available; the build will fall back to
    // version-specific wheels for the non-matching interpreters.
    Ok(selected.or(abi3).or(abi3t))
}

/// pyo3 supports building stable abi wheels if the unstable-api feature is not selected
fn has_stable_abi_from_kind(
    deps: &CrateDependencies,
    extra_features: &HashMap<&str, Vec<String>>,
    abi_kind: StableAbiKind,
) -> Result<Option<StableAbi>> {
    let abi_str = format!("{abi_kind}");
    let search_str = format!("{abi_kind}-py");

    let mut stable_abi_selected = false;
    let mut min_stable_abi_version: Option<(u8, u8)> = None;

    // Collect across all present PyO3 binding crates (`pyo3-ffi` and `pyo3`) so that
    // plain `abi3` on `pyo3-ffi` cannot shadow a versioned conditional `pyo3/abi3-py3XX`.
    for &lib in PYO3_BINDING_CRATES.iter() {
        let lib = lib.as_str();
        if !deps.contains(lib) {
            continue;
        }
        let extra = extra_features.get(lib);
        let all_features: Vec<&str> = deps
            .features(lib)
            .into_iter()
            .chain(extra.into_iter().flatten().map(String::as_str))
            .collect();

        if all_features.contains(&abi_str.as_str()) {
            stable_abi_selected = true;
        }

        for &feat in &all_features {
            if let Some(ver_suffix) = feat.strip_prefix(search_str.as_str()) {
                let mut chars = ver_suffix.chars();
                let Some(major_ch) = chars.next() else {
                    bail!("Bogus {lib} cargo feature `{feat}`");
                };
                let minor_str = chars.as_str();
                if minor_str.is_empty() {
                    bail!("Bogus {lib} cargo feature `{feat}`");
                }
                let major = major_ch
                    .to_digit(10)
                    .map(|d| d as u8)
                    .with_context(|| format!("Bogus {lib} cargo feature `{feat}`"))?;
                let minor = minor_str
                    .parse::<u8>()
                    .with_context(|| format!("Bogus {lib} cargo feature `{feat}`"))?;
                min_stable_abi_version = Some(match min_stable_abi_version {
                    Some(prev) => prev.min((major, minor)),
                    None => (major, minor),
                });
            }
        }
    }

    match min_stable_abi_version {
        Some((major, minor)) => {
            let (major, minor) = if abi_kind == StableAbiKind::Abi3t {
                (major, minor).max((3, ABI3T_MINIMUM_PYTHON_MINOR))
            } else {
                (major, minor)
            };
            Ok(Some(StableAbi {
                kind: abi_kind,
                version: StableAbiVersion::Version(major, minor),
            }))
        }
        None if stable_abi_selected => Ok(Some(StableAbi {
            kind: abi_kind,
            version: StableAbiVersion::CurrentPython,
        })),
        None => Ok(None),
    }
}

/// Tries to determine the bindings type from dependency.
///
/// Version and package metadata are taken from a single unambiguous dependency
/// node. Multiple remaining versions of `pyo3`/`pyo3-ffi` are an error: a
/// [`PyO3`] value can only represent one package identity.
fn find_pyo3_bindings(
    cargo_metadata: &Metadata,
    deps: &CrateDependencies,
    requested_crate: Option<PyO3Crate>,
) -> anyhow::Result<Option<PyO3>> {
    let check_pyo3 = matches!(requested_crate, None | Some(PyO3Crate::PyO3));
    let check_pyo3_ffi = matches!(requested_crate, None | Some(PyO3Crate::PyO3Ffi));

    if check_pyo3 && deps.contains("pyo3") {
        let node = deps
            .get_unambiguous("pyo3")
            .with_context(|| ambiguous_bindings_crate_msg("pyo3"))?;
        let package = &cargo_metadata[&node.id];
        let pyo3_metadata = if deps.contains("pyo3-ffi") {
            let pyo3_ffi = deps
                .get_unambiguous("pyo3-ffi")
                .with_context(|| ambiguous_bindings_crate_msg("pyo3-ffi"))?;
            cargo_metadata[&pyo3_ffi.id].metadata.clone()
        } else {
            // Old versions of pyo3 does not depend on pyo3-ffi,
            // thus does not have the metadata
            serde_json::Value::Null
        };
        let metadata = match serde_json::from_value::<Option<PyO3MetadataRaw>>(pyo3_metadata) {
            Ok(Some(metadata)) => Some(metadata.try_into()?),
            Ok(None) => None,
            Err(err) => {
                tracing::debug!("Failed to parse pyo3-ffi metadata: {err}");
                None
            }
        };
        Ok(Some(PyO3 {
            crate_name: PyO3Crate::PyO3,
            version: package.version.clone(),
            stable_abi: None,
            metadata,
        }))
    } else if check_pyo3_ffi && deps.contains("pyo3-ffi") {
        let node = deps
            .get_unambiguous("pyo3-ffi")
            .with_context(|| ambiguous_bindings_crate_msg("pyo3-ffi"))?;
        let package = &cargo_metadata[&node.id];
        let metadata =
            match serde_json::from_value::<Option<PyO3MetadataRaw>>(package.metadata.clone()) {
                Ok(Some(metadata)) => Some(metadata.try_into()?),
                Ok(None) => None,
                Err(err) => {
                    tracing::debug!("Failed to parse pyo3-ffi metadata: {err}");
                    None
                }
            };
        Ok(Some(PyO3 {
            crate_name: PyO3Crate::PyO3Ffi,
            version: package.version.clone(),
            stable_abi: None,
            metadata,
        }))
    } else {
        Ok(None)
    }
}

fn ambiguous_bindings_crate_msg(name: &str) -> String {
    format!(
        "multiple versions of `{name}` remain in the dependency graph after feature resolution; \
         maturin cannot determine a single bindings version. Ensure the package depends on only \
         one version of `{name}`"
    )
}

/// Return all (transitive) dependency nodes of the *current* crate, keyed by
/// package name. A name maps to several nodes when multiple versions (or
/// source-distinct packages at the same version) are reachable.
///
/// This is different from `metadata.resolve`, which also includes packages
/// that are used in the same workspace, but on which the current crate does not depend.
fn current_crate_dependencies(cargo_metadata: &Metadata) -> Result<HashMap<&str, Vec<&Node>>> {
    let resolve = cargo_metadata
        .resolve
        .as_ref()
        .context("Expected to get a dependency graph from cargo")?;
    let root = resolve
        .root
        .as_ref()
        .context("expected to get a root package")?;
    let nodes: HashMap<&PackageId, &Node> =
        resolve.nodes.iter().map(|node| (&node.id, node)).collect();

    // Walk the dependency tree to get all (in)direct children.
    let mut dep_ids = HashSet::with_capacity(nodes.len());
    let mut todo = Vec::from([root]);
    while let Some(id) = todo.pop() {
        for dep in nodes[id].deps.iter() {
            if dep_ids.contains(&dep.pkg) {
                continue;
            }
            dep_ids.insert(&dep.pkg);
            todo.push(&dep.pkg);
        }
    }

    let mut deps: HashMap<&str, Vec<&Node>> = HashMap::with_capacity(dep_ids.len());
    for (&id, node) in &nodes {
        if !dep_ids.contains(&id) {
            continue;
        }
        let name = cargo_metadata[id].name.as_ref();
        deps.entry(name).or_default().push(node);
    }
    Ok(deps)
}

/// Names of the crates whose presence in the dependency graph drives bindings
/// auto-detection.
const BINDINGS_CRATES: [&str; 3] = ["pyo3", "pyo3-ffi", "uniffi"];

/// The (transitive) dependencies of the current crate, with features resolved
/// for the current crate only.
///
/// `cargo metadata` unifies features across all workspace members
/// (rust-lang/cargo#7754), while `cargo build -p <root>` resolves features for
/// the selected package only. In a multi-member workspace this makes the
/// unified resolve graph over-report: an optional pyo3 dependency that only a
/// sibling member enables shows up in the root package's graph (#3256), and a
/// pyo3 feature like `abi3` that only a sibling enables shows up on the pyo3
/// node (#876), even though a scoped build never enables either.
///
/// When that discrepancy is possible (multi-member workspace with a bindings
/// crate in the unified graph), the resolver verifies against `cargo tree`,
/// which resolves features the same way a scoped build does: bindings crates
/// that aren't really in the graph are dropped, and [`Self::features`] prefers
/// the scoped feature resolution over the unified one.
///
/// Multi-version ambiguity is represented directly: each name maps to every
/// matching resolve node, so callers never need a parallel "is this name
/// ambiguous?" set.
pub struct CrateDependencies<'a> {
    /// Package name -> all root-reachable resolve nodes with that name.
    nodes: HashMap<&'a str, Vec<&'a Node>>,
    /// (Bindings crate name, version) -> features resolved for the current
    /// crate only via `cargo tree`. Empty when verification didn't run.
    scoped_features: HashMap<(String, semver::Version), Vec<String>>,
    cargo_metadata: &'a Metadata,
}

impl<'a> CrateDependencies<'a> {
    pub fn resolve(cargo_metadata: &'a Metadata, cargo_options: &CargoOptions) -> Result<Self> {
        let mut nodes = current_crate_dependencies(cargo_metadata)?;
        let mut scoped_features = HashMap::new();
        if cargo_metadata.workspace_members.len() > 1
            && BINDINGS_CRATES.iter().any(|name| nodes.contains_key(name))
        {
            match scoped_dependency_features(cargo_metadata, cargo_options) {
                Ok(scoped) => {
                    for name in BINDINGS_CRATES {
                        let mut scoped_versions =
                            scoped.keys().filter_map(|(scoped_name, version)| {
                                (scoped_name == name).then_some(version)
                            });
                        match (scoped_versions.next(), scoped_versions.next()) {
                            (None, _) => {
                                // Not actually in the root package's graph.
                                nodes.remove(name);
                            }
                            (Some(version), None) => {
                                // A single scoped version is authoritative only
                                // when exactly one already-retained package id
                                // matches (same name+version from two sources
                                // stays multi-node / ambiguous).
                                if let Some(node) = unique_node_by_version(
                                    cargo_metadata,
                                    nodes.get(name).map(Vec::as_slice).unwrap_or(&[]),
                                    version,
                                ) {
                                    nodes.insert(name, vec![node]);
                                }
                                // else: leave the multi-node entry as-is.
                            }
                            (Some(_), Some(_)) => {
                                // Still several versions after scoping: keep
                                // every metadata node so ambiguity stays visible.
                            }
                        }
                    }
                    scoped_features = scoped;
                }
                Err(err) => {
                    eprintln!(
                        "⚠️  Warning: Failed to verify the dependency graph with `cargo tree`, \
                         bindings detection may mistake feature-gated dependencies of other \
                         workspace members as enabled: {err:#}"
                    );
                }
            }
        }
        Ok(Self {
            nodes,
            scoped_features,
            cargo_metadata,
        })
    }

    fn contains(&self, name: &str) -> bool {
        self.nodes.get(name).is_some_and(|nodes| !nodes.is_empty())
    }

    /// The single resolve node for `name`, or `None` when absent or when
    /// several packages share that name.
    fn get_unambiguous(&self, name: &str) -> Option<&'a Node> {
        match self.nodes.get(name).map(Vec::as_slice)? {
            [node] => Some(*node),
            _ => None,
        }
    }

    /// Features of `name` as resolved for the current crate: the scoped
    /// `cargo tree` resolution when verification ran, the workspace-unified
    /// `cargo metadata` resolution otherwise.
    ///
    /// With several packages of `name`, only features common to every scoped
    /// version are returned (and none if verification didn't run), so abi3 /
    /// extension-module / import-lib checks never trust an arbitrary winner.
    fn features(&self, name: &str) -> Vec<&str> {
        match self.nodes.get(name).map(Vec::as_slice) {
            Some([node]) => {
                if let Some(features) = self.scoped_for(name, node) {
                    features.iter().map(String::as_str).collect()
                } else {
                    node.features.iter().map(AsRef::as_ref).collect()
                }
            }
            Some(nodes) if nodes.len() > 1 => self.common_scoped_features(name),
            _ => Vec::new(),
        }
    }

    /// Intersection of scoped feature sets across every version of `name`.
    fn common_scoped_features(&self, name: &str) -> Vec<&str> {
        let mut versions = self
            .scoped_features
            .iter()
            .filter(|((scoped_name, _), _)| scoped_name == name)
            .map(|(_, features)| features);
        let Some(first) = versions.next() else {
            return Vec::new();
        };
        let mut common: Vec<&str> = first.iter().map(String::as_str).collect();
        for features in versions {
            common.retain(|feature| features.iter().any(|existing| existing == feature));
        }
        common
    }

    /// Scoped features of a specific resolve node, keyed by its package
    /// version so features of another version are never trusted.
    fn scoped_for(&self, name: &str, node: &Node) -> Option<&Vec<String>> {
        let version = &self.cargo_metadata[&node.id].version;
        self.scoped_features
            .get(&(name.to_string(), version.clone()))
    }
}

/// Among `candidates`, return the unique node whose package version equals
/// `version`. `None` when zero or several match.
fn unique_node_by_version<'a>(
    cargo_metadata: &Metadata,
    candidates: &[&'a Node],
    version: &semver::Version,
) -> Option<&'a Node> {
    let mut matches = candidates
        .iter()
        .copied()
        .filter(|node| &cargo_metadata[&node.id].version == version);
    match (matches.next(), matches.next()) {
        (Some(node), None) => Some(node),
        _ => None,
    }
}

/// Collect the bindings crates in the root package's dependency graph and
/// their active features as resolved by `cargo tree`, i.e. with features
/// resolved for the root package only instead of unified across the workspace.
fn scoped_dependency_features(
    cargo_metadata: &Metadata,
    cargo_options: &CargoOptions,
) -> Result<HashMap<(String, semver::Version), Vec<String>>> {
    let root_package = cargo_metadata
        .root_package()
        .context("Expected cargo to return metadata with root_package")?;
    let mut cmd = Command::new("cargo");
    cmd.arg("tree")
        .arg("--manifest-path")
        .arg(root_package.manifest_path.as_std_path())
        .args([
            "--edges",
            "normal,build,dev",
            "--prefix",
            "none",
            "--format",
            "{p}|{f}",
            "--color",
            "never",
        ]);
    cmd.args(cargo_options.cargo_tree_args());
    let output = cmd
        .output()
        .context("Failed to run `cargo tree`. Do you have cargo in your PATH?")?;
    if !output.status.success() {
        bail!(
            "`cargo tree` exited with {}:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );
    }
    // With multiple `--target` flags (universal2) cargo tree prints one graph
    // per target, so union the features per package across all of them, like
    // `cargo metadata` does with multiple `--filter-platform` flags.
    parse_cargo_tree_output(&String::from_utf8_lossy(&output.stdout))
}

fn should_warn_missing_extension_module(version: &semver::Version, features: &[&str]) -> bool {
    !features.contains(&"extension-module") && (version.major, version.minor) < (0, 26)
}

fn parse_cargo_tree_output(
    stdout: &str,
) -> Result<HashMap<(String, semver::Version), Vec<String>>> {
    let mut scoped: HashMap<(String, semver::Version), Vec<String>> = HashMap::new();
    for line in stdout.lines() {
        // A line looks like `pyo3 v0.29.0|abi3,default,macros` (path/git
        // dependencies append their source in parentheses), with ` (*)`
        // appended to de-duplicated repeats of a subtree.
        let line = line.trim_end().trim_end_matches(" (*)");
        let Some((package, features)) = line.split_once('|') else {
            continue;
        };
        let mut package_parts = package.split_whitespace();
        let Some(name) = package_parts.next() else {
            continue;
        };
        if !BINDINGS_CRATES.contains(&name) {
            continue;
        }
        // Key by version so that two versions of the same crate don't get
        // their feature sets unioned into one. A bindings crate line whose
        // version doesn't parse means the `{p}` format changed; erroring makes
        // the caller fall back to the unified resolution instead of treating
        // the crate as absent.
        let version = package_parts
            .next()
            .and_then(|v| v.strip_prefix('v'))
            .and_then(|v| semver::Version::parse(v).ok())
            .with_context(|| format!("unexpected `cargo tree` output line: {line}"))?;
        let entry = scoped.entry((name.to_string(), version)).or_default();
        for feature in features.split(',').filter(|feature| !feature.is_empty()) {
            if !entry.iter().any(|existing| existing == feature) {
                entry.push(feature.to_string());
            }
        }
    }
    Ok(scoped)
}

/// Extract pyo3/pyo3-ffi feature names from conditional features in pyproject.toml.
///
/// For a conditional feature like `pyo3/abi3-py311`, this extracts `abi3-py311`
/// for the corresponding binding crate.
fn pyo3_features_from_conditional<I: InterpreterAbiInfo>(
    pyproject: Option<&PyProjectToml>,
    interpreters: &[I],
) -> HashMap<&'static str, Vec<String>> {
    let mut extra: HashMap<&'static str, Vec<String>> = HashMap::new();
    let features = match pyproject
        .and_then(|p| p.maturin())
        .and_then(|m| m.features.clone())
    {
        Some(f) => f,
        None => return extra,
    };
    let (_plain, conditional) = FeatureSpec::split(features);
    let crate_names: &[&str] = &["pyo3", "pyo3-ffi"];

    // Collect the union of conditional features across all interpreters.
    // A feature is included if ANY interpreter satisfies its condition.
    // This is safe because build_stable_abi_wheels splits interpreters
    // into abi3-capable vs version-specific groups based on min_version,
    // so interpreters that don't qualify get version-specific wheels.
    let mut seen = HashSet::new();
    for interp in interpreters {
        let env = FeatureConditionEnv {
            major: interp.major(),
            minor: interp.minor(),
            implementation_name: interp.implementation_name(),
        };
        for feature in FeatureSpec::resolve_conditional(&conditional, &env) {
            if seen.insert(feature.clone()) {
                for &crate_name in crate_names {
                    let prefix = format!("{crate_name}/");
                    if let Some(feat_name) = feature.strip_prefix(&prefix) {
                        extra
                            .entry(crate_name)
                            .or_default()
                            .push(feat_name.to_string());
                    }
                }
            }
        }
    }
    extra
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_metadata(
        root_targets: serde_json::Value,
        extra_packages: Vec<(&str, &str, Vec<&str>)>,
    ) -> Metadata {
        let root_id = "path+file:///demo#my-ext@0.1.0";
        let mut packages = vec![serde_json::json!({
            "name": "my-ext",
            "version": "0.1.0",
            "id": root_id,
            "dependencies": [],
            "targets": root_targets,
            "features": {},
            "manifest_path": "/demo/Cargo.toml",
        })];
        let mut dep_ids = Vec::new();
        let mut root_deps = Vec::new();
        let mut nodes = Vec::new();
        for (idx, (name, ver, feats)) in extra_packages.iter().enumerate() {
            let id = format!("registry+https://example.com#{name}@{ver}#{idx}");
            dep_ids.push(id.clone());
            root_deps.push(serde_json::json!({
                "name": name.replace('-', "_"),
                "pkg": id,
                "dep_kinds": [{ "kind": null, "target": null }],
            }));
            packages.push(serde_json::json!({
                "name": name,
                "version": ver,
                "id": id,
                "dependencies": [],
                "targets": [{
                    "kind": ["lib"],
                    "crate_types": ["lib"],
                    "name": name,
                    "src_path": "/src/lib.rs",
                    "edition": "2021",
                    "doc": false,
                    "doctest": false,
                    "test": false,
                }],
                "features": {},
                "manifest_path": format!("/deps/{name}-{ver}/Cargo.toml"),
            }));
            nodes.push(serde_json::json!({
                "id": id,
                "dependencies": [],
                "deps": [],
                "features": feats,
            }));
        }
        nodes.insert(
            0,
            serde_json::json!({
                "id": root_id,
                "dependencies": dep_ids,
                "deps": root_deps,
                "features": [],
            }),
        );
        serde_json::from_value(serde_json::json!({
            "packages": packages,
            "workspace_members": [root_id],
            "workspace_default_members": [root_id],
            "resolve": {
                "nodes": nodes,
                "root": root_id,
            },
            "target_directory": "/demo/target",
            "version": 1,
            "workspace_root": "/demo",
            "metadata": null,
        }))
        .unwrap()
    }

    fn cdylib_targets() -> serde_json::Value {
        serde_json::json!([{
            "kind": ["cdylib"],
            "crate_types": ["cdylib"],
            "name": "my_ext",
            "src_path": "/demo/src/lib.rs",
            "edition": "2021",
            "doc": false,
            "doctest": false,
            "test": false,
        }])
    }

    #[test]
    fn multi_version_pyo3_guards_and_cargo_tree_parsing() {
        let meta = synthetic_metadata(
            cdylib_targets(),
            vec![
                ("pyo3", "0.25.0", vec!["macros"]),
                (
                    "pyo3",
                    "0.29.0",
                    vec!["abi3", "generate-import-lib", "macros"],
                ),
                ("pyo3-ffi", "0.29.0", vec!["abi3"]),
            ],
        );
        let scoped = parse_cargo_tree_output(
            "pyo3 v0.25.0|macros\npyo3 v0.29.0|abi3,macros (*)\npyo3-ffi v0.29.0|abi3\n",
        )
        .unwrap();
        assert_eq!(scoped.len(), 3);
        assert_eq!(
            scoped[&("pyo3".to_string(), semver::Version::new(0, 25, 0))],
            vec!["macros"]
        );
        assert_eq!(
            scoped[&("pyo3".to_string(), semver::Version::new(0, 29, 0))],
            vec!["abi3", "macros"]
        );
        assert!(parse_cargo_tree_output("pyo3 not-a-version|macros\n").is_err());

        let deps = CrateDependencies {
            nodes: current_crate_dependencies(&meta).unwrap(),
            scoped_features: scoped,
            cargo_metadata: &meta,
        };
        // Common scoped features across both pyo3 versions must NOT leak abi3 (#3266)
        assert_eq!(deps.features("pyo3"), vec!["macros"]);
        // Ambiguous pyo3 versions must NOT claim import-lib support or fall through to pyo3-ffi
        assert!(!has_windows_import_lib_support(&meta, &deps).unwrap());
        // Ambiguous pyo3 versions must error cleanly in find_bridge_with_deps
        let err = find_bridge_with_deps(&meta, None, &deps).unwrap_err();
        assert!(
            err.to_string().contains("multiple versions of `pyo3`"),
            "{err}"
        );
    }

    #[test]
    fn windows_import_lib_support_and_old_pyo3_without_pyo3_ffi() {
        // pyo3 >= 0.29.0 supports raw-dylib without generate-import-lib (#3145)
        for (pkg, ver, feats, expected) in [
            ("pyo3", "0.28.9", vec![], false),
            ("pyo3", "0.28.9", vec!["generate-import-lib"], true),
            ("pyo3", "0.28.9", vec!["generate-abi3-import-lib"], true),
            ("pyo3", "0.29.0", vec![], true),
            ("pyo3-ffi", "0.29.0", vec![], true),
        ] {
            let meta = synthetic_metadata(cdylib_targets(), vec![(pkg, ver, feats)]);
            let deps = CrateDependencies {
                nodes: current_crate_dependencies(&meta).unwrap(),
                scoped_features: HashMap::new(),
                cargo_metadata: &meta,
            };
            assert_eq!(
                has_windows_import_lib_support(&meta, &deps).unwrap(),
                expected,
                "{pkg} {ver}"
            );
        }

        // Old pyo3 (0.14.5) without pyo3-ffi dependency must not panic (#2640)
        let old_meta = synthetic_metadata(cdylib_targets(), vec![("pyo3", "0.14.5", vec![])]);
        let old_deps = CrateDependencies {
            nodes: current_crate_dependencies(&old_meta).unwrap(),
            scoped_features: HashMap::new(),
            cargo_metadata: &old_meta,
        };
        let bridge = find_bridge_with_deps(&old_meta, None, &old_deps).unwrap();
        match bridge {
            BridgeModel::PyO3(pyo3) => {
                assert_eq!(pyo3.crate_name, PyO3Crate::PyO3);
                assert_eq!(pyo3.version, semver::Version::new(0, 14, 5));
                assert!(pyo3.metadata.is_none());
            }
            other => panic!("expected PyO3, got {other:?}"),
        }

        // extension-module warning threshold (#2789)
        assert!(should_warn_missing_extension_module(
            &semver::Version::new(0, 25, 1),
            &[]
        ));
        assert!(!should_warn_missing_extension_module(
            &semver::Version::new(0, 25, 1),
            &["extension-module"]
        ));
        assert!(!should_warn_missing_extension_module(
            &semver::Version::new(0, 26, 0),
            &[]
        ));
        assert!(!should_warn_missing_extension_module(
            &semver::Version::new(0, 29, 0),
            &[]
        ));
    }

    #[test]
    fn find_bridge_ignores_custom_build_example_and_test_bin_targets() {
        // Crate with pyo3 + lib + build.rs/example/test targets must NOT be misdetected as Bin (#1149)
        let targets = serde_json::json!([
            {
                "kind": ["lib"],
                "crate_types": ["rlib"],
                "name": "my_ext",
                "src_path": "/demo/src/lib.rs",
                "edition": "2021",
                "doc": false,
                "doctest": false,
                "test": false,
            },
            {
                "kind": ["custom-build"],
                "crate_types": ["bin"],
                "name": "build-script-build",
                "src_path": "/demo/build.rs",
                "edition": "2021",
                "doc": false,
                "doctest": false,
                "test": false,
            },
            {
                "kind": ["example"],
                "crate_types": ["bin"],
                "name": "ex1",
                "src_path": "/demo/examples/ex1.rs",
                "edition": "2021",
                "doc": false,
                "doctest": false,
                "test": false,
            },
            {
                "kind": ["test"],
                "crate_types": ["bin"],
                "name": "t1",
                "src_path": "/demo/tests/t1.rs",
                "edition": "2021",
                "doc": false,
                "doctest": false,
                "test": false,
            }
        ]);
        let meta = synthetic_metadata(targets, vec![("pyo3", "0.28.0", vec![])]);
        let deps = CrateDependencies {
            nodes: current_crate_dependencies(&meta).unwrap(),
            scoped_features: HashMap::new(),
            cargo_metadata: &meta,
        };
        let bridge = find_bridge_with_deps(&meta, None, &deps).unwrap();
        assert!(matches!(bridge, BridgeModel::PyO3(_)), "got {bridge:?}");
    }
}
