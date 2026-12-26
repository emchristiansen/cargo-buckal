use std::collections::HashMap;

use anyhow::{Result, bail};
use cargo_metadata::{MetadataCommand, PackageId, camino::Utf8PathBuf};
use cargo_util_schemas::{lockfile::TomlLockfile, manifest::TomlManifest};

use crate::{
    buckal_error, buckal_warn,
    cache::BuckalCache,
    config::RepoConfig,
    platform_features::{
        EdgeRole, PLAIN_HOST_USE, host_resolutions_differing_by_platform, resolve_platform_features,
    },
    resolve::{BuckalNode, BuckalResolve, NodeKind},
    utils::{UnwrapOrExit, get_buck2_root, get_cfgs, get_target},
    wasm::{
        WASM_TRIPLE, declared_module_features, declares_tests, package_dir, resolve_modules,
        resolve_tests, test_env_declaration,
    },
    workspace_inputs::{WorkspaceInputs, resolve_workspace_inputs},
};

pub struct BuckalContext {
    /// The Buck2 project root. `None` only in a context built without one (unit
    /// tests), in which generation leaves `platforms/BUCK` alone and refuses
    /// `[package_macro] tables`.
    pub buck2_root: Option<Utf8PathBuf>,
    /// The root package id, if any (None for virtual workspaces)
    pub root: Option<PackageId>,
    pub resolve: BuckalResolve,
    pub workspace_root: Utf8PathBuf,
    /// Whether first-party crates inherit keys from workspace Cargo.toml
    pub workspace_inherit: bool,
    /// Whether to skip merging manual changes in BUCK files
    pub no_merge: bool,
    /// Repository configuration
    pub repo_config: RepoConfig,
    /// The workspace's members, whose binaries and tests `cargo build --workspace`
    /// and `cargo test --workspace` build; `None` takes every first-party package
    /// for one.
    pub workspace_members: Option<std::collections::BTreeSet<PackageId>>,
    /// Host compilations that resolve differently per configured platform, as
    /// `<name> v<version> (<host-only | variant -host | variant -test-host | plain rule used by host compilations>)`,
    /// sorted; `None` without `feature_platforms`. The emission record keeps it,
    /// and a change stops the next generation unless it is accepted.
    pub host_platform_differences: Option<Vec<String>>,
    /// For each entry of `host_platform_differences`, a digest of its resolution
    /// (features and normal and build dependencies, by name and version, per
    /// platform), so that a change in how an entry differs is caught too.
    pub host_platform_difference_digests: Option<std::collections::BTreeMap<String, String>>,
    /// The files outside each first-party package that its build-script runs get
    /// (`[fixups.<pkg>.buildscript.run] inputs`, expanded), by package name.
    pub buildscript_inputs: std::collections::BTreeMap<String, WorkspaceInputs>,
    /// With `[wasm]`: each module's Buck package directory, by package name.
    pub wasm_modules: std::collections::BTreeMap<String, String>,
    /// With `[wasm]`: each first-party package's `[package.metadata.buck2.test-env]`
    /// (`{variable: wasm package}`), where it declares one.
    pub declared_test_env:
        HashMap<PackageId, std::collections::BTreeMap<String, crate::wasm::TestEnvValue>>,
    /// The WASM module keys whose SHA-256 files are requested by test environment declarations.
    pub wasm_sha256_modules: std::collections::BTreeSet<String>,
    /// The root generation's packages whose sources standalone universes compile:
    /// each owner directory (relative to the Buck2 root) to the visibility of the
    /// `standalone-srcs` and `standalone-manifest` it writes there
    /// ([`crate::buckify::tables::standalone_source_requests`]). Empty in a
    /// standalone universe.
    pub standalone_source_requests:
        std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
}

/// The root generation's [`BuckalContext::standalone_source_requests`], refusing a
/// request for a directory that is no first-party package of the root workspace
/// (nothing could expose its sources). Empty in a standalone universe.
fn standalone_source_requests(
    resolve: &BuckalResolve,
    buck2_root: &Utf8PathBuf,
) -> Result<std::collections::BTreeMap<String, std::collections::BTreeSet<String>>, String> {
    if *crate::universe::selected() != crate::universe::Universe::Root {
        return Ok(Default::default());
    }
    let layout = crate::buckify::tables::CellLayout::of_project(buck2_root)?;
    let requests = crate::buckify::tables::standalone_source_requests(buck2_root, &layout)?;
    let packages: std::collections::BTreeSet<String> = resolve
        .nodes()
        .filter(|node| matches!(node.kind, crate::resolve::NodeKind::FirstParty { .. }))
        .filter_map(|node| {
            let dir = node.manifest_path.parent()?.strip_prefix(buck2_root).ok()?;
            Some(dir.as_str().to_owned())
        })
        .collect();
    if let Some((owner, visibility)) = requests
        .iter()
        .find(|(owner, _)| !packages.contains(*owner))
    {
        let universes: Vec<&str> = visibility
            .iter()
            .filter(|pattern| !pattern.starts_with(&format!("//{}/", crate::RUST_ROOT)))
            .map(|pattern| pattern.trim_start_matches("//").trim_end_matches("/..."))
            .collect();
        return Err(format!(
            "the standalone universe{} `{}` compile{} sources of `{owner}`, which is no package of the Buck2 project's own workspace, so the root generation cannot expose them. Generating the universe again does not change this: add `{owner}` to the members of the root workspace, or remove the universe's dependency on it and generate the universe again",
            if universes.len() == 1 { "" } else { "s" },
            universes.join("`, `"),
            if universes.len() == 1 { "s" } else { "" },
        ));
    }
    Ok(requests)
}

impl BuckalContext {
    pub fn new(manifest_path: Option<String>) -> Self {
        let mut context = Self::resolve(manifest_path);
        context.bind_workspace_files();
        context
    }

    pub(crate) fn resolve(manifest_path: Option<String>) -> Self {
        let repo_config = RepoConfig::load();
        let metadata = |features: &[String]| {
            let mut metadata_command = MetadataCommand::new();
            if let Some(manifest) = manifest_path.as_deref() {
                metadata_command.manifest_path(manifest);
            }
            if !features.is_empty() {
                metadata_command
                    .features(cargo_metadata::CargoOpt::SomeFeatures(features.to_vec()));
            }
            metadata_command.exec().unwrap_or_exit_ctx(
                "`cargo metadata` failed (with the configured `test_features` and the wasm modules' features, if any)",
            )
        };
        // Packages that only the tests' features enable are part of the resolve.
        let mut cargo_metadata = metadata(&repo_config.test_features);
        // So are the edges and packages only a wasm module's or a native binary's
        // declared features enable: its own graph has them, and its variants depend
        // on them.
        if !repo_config.wasm.is_empty() || !repo_config.native.is_empty() {
            let mut module_features = declared_module_features(
                &repo_config.wasm.packages,
                &repo_config.wasm.test_packages,
                &cargo_metadata.packages,
                &cargo_metadata.workspace_members,
            )
            .unwrap_or_else(|error| {
                buckal_error!(format!("{error:#}"));
                std::process::exit(1);
            });
            module_features.extend(
                crate::native::declared_native_features(
                    &repo_config.native.packages,
                    &cargo_metadata.packages,
                    &cargo_metadata.workspace_members,
                )
                .unwrap_or_else(|error| {
                    buckal_error!(format!("{error:#}"));
                    std::process::exit(1);
                }),
            );
            if !module_features.is_empty() {
                let mut features = repo_config.test_features.clone();
                features.extend(module_features);
                cargo_metadata = metadata(&features);
            }
        }
        let root = cargo_metadata.root_package().map(|p| p.id.clone());
        let packages_map = cargo_metadata
            .packages
            .clone()
            .into_iter()
            .map(|p| (p.id.to_owned(), p))
            .collect::<HashMap<_, _>>();
        let resolve_meta = cargo_metadata
            .resolve
            .ok_or("`cargo metadata` returned no dependency resolve")
            .unwrap_or_exit();
        let nodes_map = resolve_meta
            .nodes
            .into_iter()
            .map(|n| (n.id.to_owned(), n))
            .collect::<HashMap<_, _>>();
        let lock_path = cargo_metadata.workspace_root.join("Cargo.lock");
        let lock_content =
            std::fs::read_to_string(&lock_path).unwrap_or_exit_ctx("failed to read Cargo.lock");
        let lock_file: TomlLockfile =
            toml::from_str(&lock_content).unwrap_or_exit_ctx("failed to parse Cargo.lock");
        let checksums_map = lock_file
            .package
            .unwrap_or_default()
            .into_iter()
            .filter_map(|p| {
                p.checksum
                    .map(|checksum| (format!("{}-{}", p.name, p.version), checksum))
            })
            .collect::<HashMap<_, _>>();
        let workspace_toml = cargo_metadata.workspace_root.join("Cargo.toml");
        let workspace_content = std::fs::read_to_string(&workspace_toml)
            .unwrap_or_exit_ctx("failed to read workspace Cargo.toml");
        let workspace_manifest: TomlManifest = toml::from_str(&workspace_content)
            .unwrap_or_exit_ctx("failed to parse workspace Cargo.toml");
        let workspace_inherit = workspace_manifest.workspace.is_some()
            && workspace_manifest
                .workspace
                .as_ref()
                .unwrap()
                .package
                .is_some();

        let buck2_root = get_buck2_root().unwrap_or_exit_ctx("failed to get Buck2 project root");
        let mut resolve = BuckalResolve::from_metadata(
            &nodes_map,
            &packages_map,
            &checksums_map,
            buck2_root.as_std_path(),
            repo_config.skip_dev_dependency_cycles,
        )
        .unwrap_or_exit_ctx("failed to resolve dependency graph");

        let root_manifest = workspace_content
            .parse::<toml::Table>()
            .unwrap_or_exit_ctx("failed to read workspace package values");
        let host = get_target();
        let cfgs = get_cfgs();
        for &idx in resolve.index_map.values() {
            let node = &resolve.dag[idx];
            let mut inputs = crate::buckify::ManifestInputs::read(node, &root_manifest)
                .unwrap_or_exit_ctx(format!("manifest inputs for {}", node.manifest_path));
            let has_build_script = node.targets.iter().any(|target| {
                target
                    .kind
                    .contains(&cargo_metadata::TargetKind::CustomBuild)
            });
            for (dep, _) in resolve.deps_of(&node.package_id) {
                for platform in dep.dep_kinds.iter().filter_map(|kind| kind.target.as_ref()) {
                    inputs
                        .target_matches
                        .entry(platform.to_string())
                        .or_insert_with(|| crate::platform::oses_from_platform(platform));
                    if has_build_script {
                        inputs
                            .host_matches
                            .insert(platform.to_string(), platform.matches(&host, &cfgs));
                    }
                }
            }
            resolve.dag[idx].manifest_inputs = inputs;
        }

        let mut host_platform_differences = None;
        let mut host_platform_difference_digests = None;
        if !repo_config.feature_platforms.is_empty() {
            let per_platform = resolve_platform_features(
                manifest_path.as_deref(),
                &repo_config.feature_platforms,
                &packages_map,
                &repo_config.test_features,
            )
            .unwrap_or_exit_ctx("failed to resolve per-platform features");
            let execution = repo_config.platforms.execution.as_deref();
            if let Some(execution) = execution
                && !repo_config.feature_platforms.contains_key(execution)
            {
                buckal_error!(format!(
                    "`[platforms] execution = \"{execution}\"` names no platform of `feature_platforms` ({})",
                    repo_config
                        .feature_platforms
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
                std::process::exit(1);
            }
            let differing = host_resolutions_differing_by_platform(&per_platform, execution);
            let entries: Vec<(String, String)> = differing
                .iter()
                .map(|(id, suffix)| {
                    let name = packages_map
                        .get(id)
                        .map(|p| format!("{} v{}", p.name, p.version))
                        .unwrap_or_else(|| id.repr.clone());
                    let entry = match *suffix {
                        "" => format!("{name} (host-only)"),
                        PLAIN_HOST_USE => format!("{name} (plain rule used by host compilations)"),
                        _ => format!("{name} (variant {suffix})"),
                    };
                    let resolution = &per_platform[id];
                    let (features, deps) = match *suffix {
                        "-host" => resolution
                            .host_variant
                            .as_ref()
                            .map(|h| (&h.features, &h.deps)),
                        "-test-host" => resolution
                            .test_host_variant
                            .as_ref()
                            .map(|h| (&h.features, &h.deps)),
                        _ => Some((&resolution.features, &resolution.deps)),
                    }
                    .expect("a differing host compilation has a resolution");
                    let named = |dep: &String| {
                        packages_map
                            .get(&PackageId { repr: dep.clone() })
                            .map(|p| format!("{}@{}", p.name, p.version))
                            .unwrap_or_else(|| dep.clone())
                    };
                    let shape: std::collections::BTreeMap<&String, _> = features
                        .iter()
                        .map(|(platform, on)| {
                            let edges = |role: EdgeRole| -> std::collections::BTreeSet<String> {
                                deps.role(role)
                                    .get(platform)
                                    .map(|d| d.iter().map(named).collect())
                                    .unwrap_or_default()
                            };
                            (
                                platform,
                                (on, edges(EdgeRole::Normal), edges(EdgeRole::Build)),
                            )
                        })
                        .collect();
                    let mut hashed = serde_json::to_vec(&shape).expect("a resolution serializes");
                    // A plain-rule entry is compared with what its host compilations
                    // need, per platform: those are part of what it records (N11).
                    // Other kinds hash their resolution alone, as before.
                    if *suffix == PLAIN_HOST_USE {
                        let needs: Vec<std::collections::BTreeMap<&String, _>> = resolution
                            .plain_host_needs
                            .iter()
                            .map(|need| {
                                need.features
                                    .iter()
                                    .map(|(platform, on)| {
                                        let edges =
                                            |role: EdgeRole| -> std::collections::BTreeSet<String> {
                                                need.deps
                                                    .role(role)
                                                    .get(platform)
                                                    .map(|d| d.iter().map(named).collect())
                                                    .unwrap_or_default()
                                            };
                                        (
                                            platform,
                                            (on, edges(EdgeRole::Normal), edges(EdgeRole::Build)),
                                        )
                                    })
                                    .collect()
                            })
                            .collect();
                        hashed.extend(b"plain_host_needs");
                        hashed.extend(serde_json::to_vec(&needs).expect("host needs serialize"));
                    }
                    let digest = blake3::hash(&hashed);
                    (entry, digest.to_hex().to_string())
                })
                .collect();
            let mut names: Vec<String> = entries.iter().map(|(name, _)| name.clone()).collect();
            names.sort();
            host_platform_difference_digests = Some(entries.into_iter().collect());
            if !names.is_empty() {
                buckal_warn!(format!(
                    "{} host compilation(s) resolve differently per configured platform: {}. Buck configures host compilations in the execution platform, so their `platform` attribute selects the execution platform's resolution for every target; the other platforms' host features and dependencies are not built as Cargo plans them",
                    names.len(),
                    names.join(", ")
                ));
            }
            host_platform_differences = Some(names);
            for (pkg_id, features) in per_platform {
                if let Some(&idx) = resolve.index_map.get(&pkg_id) {
                    resolve.dag[idx].platform_features = features;
                }
            }
        }

        let workspace_members = Some(cargo_metadata.workspace_members.iter().cloned().collect());

        // Without `[wasm]`, nothing builds a `wasm-test` declaration: refuse it rather
        // than ignore it (with `[wasm]`, `resolve_tests` refuses an unlisted one).
        if repo_config.wasm.is_empty()
            && let Some(id) = cargo_metadata
                .workspace_members
                .iter()
                .find(|id| declares_tests(&packages_map[id]))
        {
            buckal_error!(format!(
                "`{}` declares `[package.metadata.buck2.wasm-test]`, but `[wasm] test_packages` does not list it",
                packages_map[id].name
            ));
            std::process::exit(1);
        }

        let mut wasm_modules = std::collections::BTreeMap::new();
        let mut declared_test_env = HashMap::new();
        if !repo_config.wasm.is_empty() {
            let wasm = &repo_config.wasm;
            let triple = wasm.triple();
            let Some(platform) = repo_config
                .feature_platforms
                .iter()
                .find_map(|(name, configured)| (configured == triple).then_some(name.clone()))
            else {
                buckal_error!(format!(
                    "`[wasm]` needs a `feature_platforms` entry for {triple}"
                ));
                std::process::exit(1);
            };
            if triple != WASM_TRIPLE && !wasm.test_packages.is_empty() {
                buckal_error!(format!(
                    "`[wasm] test_packages` run in a browser as wasm-bindgen modules, which need `triple = \"{WASM_TRIPLE}\"`, not `{triple}`"
                ));
                std::process::exit(1);
            }
            if wasm.platform.is_none() {
                buckal_error!(
                    "`[wasm] platform` is required: the wasm32 target platform the modules are configured for"
                );
                std::process::exit(1);
            }
            // Modules are workspace members, looked up by name among them only: a
            // path package outside the workspace may share a member's name.
            let members: std::collections::BTreeMap<String, PackageId> = cargo_metadata
                .workspace_members
                .iter()
                .map(|id| (packages_map[id].name.to_string(), id.clone()))
                .collect();
            let first_party: Vec<PackageId> = resolve
                .nodes()
                .filter(|n| matches!(n.kind, NodeKind::FirstParty { .. }))
                .map(|n| n.package_id.clone())
                .collect();
            let variants = resolve_modules(
                &wasm.packages,
                triple,
                &platform,
                manifest_path.as_deref(),
                &packages_map,
                &members,
            )
            .unwrap_or_else(|error| {
                buckal_error!(format!("{error:#}"));
                std::process::exit(1);
            });
            let module_keys: std::collections::BTreeSet<&String> = variants
                .values()
                .flat_map(|by_module| by_module.keys())
                .collect();
            if let Some(unknown) = wasm.witnessed.iter().find(|key| !module_keys.contains(key)) {
                buckal_error!(format!(
                    "`[wasm] witnessed`: `{unknown}` is no module of `[wasm] packages`"
                ));
                std::process::exit(1);
            }
            for (id, by_module) in variants {
                let Some(&idx) = resolve.index_map.get(&id) else {
                    let modules = by_module.keys().cloned().collect::<Vec<_>>().join("`, `");
                    buckal_error!(format!(
                        "`[wasm] packages`: `{modules}`'s own graph compiles `{id}`, which the workspace's resolve does not contain"
                    ));
                    std::process::exit(1);
                };
                resolve.dag[idx].platform_features.wasm_variants = by_module;
            }
            let tests = resolve_tests(
                &wasm.test_packages,
                &platform,
                manifest_path.as_deref(),
                &packages_map,
                &members,
            )
            .unwrap_or_else(|error| {
                buckal_error!(format!("{error:#}"));
                std::process::exit(1);
            });
            for (id, by_key) in tests.variants {
                let Some(&idx) = resolve.index_map.get(&id) else {
                    let keys = by_key.keys().cloned().collect::<Vec<_>>().join("`, `");
                    buckal_error!(format!(
                        "`[wasm] test_packages`: `{keys}`'s own graph compiles `{id}`, which the workspace's resolve does not contain"
                    ));
                    std::process::exit(1);
                };
                let variants = &mut resolve.dag[idx].platform_features.wasm_variants;
                for (key, variant) in by_key {
                    // A module key spelled like a test graph key (a package named so).
                    if variants.insert(key.clone(), variant).is_some() {
                        buckal_error!(format!(
                            "`[wasm] test_packages`: the test graph `{key}` has the key of a `[wasm] packages` module; rename that package"
                        ));
                        std::process::exit(1);
                    }
                }
            }
            for (id, by_key) in tests.tests {
                let idx = resolve.index_map[&id];
                resolve.dag[idx].platform_features.wasm_tests = by_key;
            }
            for module in &wasm.packages {
                let package = &packages_map[&members[module]];
                let dir = package_dir(&package.manifest_path, &buck2_root).unwrap_or_default();
                // resolve_modules has read every declaration.
                let declaration = crate::wasm::module_declaration(package)
                    .ok()
                    .flatten()
                    .expect("a module's declaration was read");
                // A binary module (`bin`) has no `[cdylib]` output for a test's
                // `run_env` to name, so a test-env declaration of one is refused
                // as a module `[wasm] packages` does not build.
                if declaration.bin.is_none() {
                    for (key, _, _) in declaration.modules(module) {
                        wasm_modules.insert(key, dir.clone());
                    }
                }
            }
            for id in &first_party {
                let declared = test_env_declaration(&packages_map[id]).unwrap_or_else(|error| {
                    buckal_error!(format!("{error:#}"));
                    std::process::exit(1);
                });
                if !declared.is_empty() {
                    declared_test_env.insert(id.clone(), declared);
                }
            }
        }

        if !repo_config.native.is_empty() {
            let native = &repo_config.native;
            let Some(triple) = native.triple.as_deref() else {
                buckal_error!(
                    "`[native] triple` is required: the target triple its binaries are built for"
                );
                std::process::exit(1);
            };
            let Some(platform) = repo_config
                .feature_platforms
                .iter()
                .find_map(|(name, configured)| (configured == triple).then_some(name.clone()))
            else {
                buckal_error!(format!(
                    "`[native]` needs a `feature_platforms` entry for {triple}"
                ));
                std::process::exit(1);
            };
            // A native graph's host-context libraries join its variants, which holds
            // only when the graph's triple is the host's (crate::native).
            let host = crate::native::host_triple(&repo_config).unwrap_or_else(|error| {
                buckal_error!(format!("{error:#}"));
                std::process::exit(1);
            });
            if host != triple {
                buckal_error!(format!(
                    "`[native] triple` is {triple}, but the host builds {host}: a native graph's host libraries share its variants, so the triple must be the host's"
                ));
                std::process::exit(1);
            }
            let members: std::collections::BTreeMap<String, PackageId> = cargo_metadata
                .workspace_members
                .iter()
                .map(|id| (packages_map[id].name.to_string(), id.clone()))
                .collect();
            let variants = crate::native::resolve_native_modules(
                &native.packages,
                triple,
                &platform,
                manifest_path.as_deref(),
                &packages_map,
                &members,
            )
            .unwrap_or_else(|error| {
                buckal_error!(format!("{error:#}"));
                std::process::exit(1);
            });
            for (id, by_module) in variants {
                let Some(&idx) = resolve.index_map.get(&id) else {
                    let modules = by_module.keys().cloned().collect::<Vec<_>>().join("`, `");
                    buckal_error!(format!(
                        "`[native] packages`: `{modules}`'s own graph compiles `{id}`, which the workspace's resolve does not contain"
                    ));
                    std::process::exit(1);
                };
                let variants = &mut resolve.dag[idx].platform_features.wasm_variants;
                for (key, variant) in by_module {
                    // No wasm key starts with `native:` (crate::native::NATIVE_KEY_PREFIX).
                    variants.insert(key, variant);
                }
            }
        }

        let wasm_sha256_modules = declared_test_env
            .values()
            .flat_map(|declared| declared.values())
            .filter(|value| value.sha256)
            .map(|value| value.module.clone())
            .collect();

        Self {
            standalone_source_requests: Default::default(),
            buck2_root: Some(buck2_root),
            root,
            resolve,
            workspace_members,
            host_platform_differences,
            host_platform_difference_digests,
            buildscript_inputs: Default::default(),
            wasm_modules,
            declared_test_env,
            wasm_sha256_modules,
            workspace_root: cargo_metadata.workspace_root.clone(),
            workspace_inherit,
            no_merge: false,
            repo_config,
        }
    }

    pub(crate) fn bind_workspace_files(&mut self) {
        let buck2_root = self
            .buck2_root
            .as_ref()
            .expect("resolution has a Buck2 project");
        let inputs = resolve_workspace_inputs(
            &mut self.repo_config,
            &self.resolve,
            &self.workspace_root,
            buck2_root,
            self.workspace_inherit,
        )
        .unwrap_or_else(|error| {
            buckal_error!(format!("{error:#}"));
            std::process::exit(1);
        });
        for note in &inputs.notes {
            buckal_warn!(note.clone());
        }
        self.buildscript_inputs = inputs.by_package;
        self.standalone_source_requests = standalone_source_requests(&self.resolve, buck2_root)
            .unwrap_or_else(|error| {
                buckal_error!(error);
                std::process::exit(1);
            });
    }

    /// The cache recording this generation: the packages' fingerprints, the
    /// fixups it applies and the host compilations that differ per platform.
    pub fn new_cache(&self) -> BuckalCache {
        BuckalCache::from_resolve_with_config(
            &self.resolve,
            &self.workspace_root,
            &self.repo_config,
            &self.declared_test_env_key(),
        )
        .with_host_platform_differences(
            self.host_platform_differences.clone(),
            self.host_platform_difference_digests.clone(),
        )
        .with_source_owners(crate::buckify::standalone_source_owners(self))
        .with_salts(
            self.resolve.nodes().filter_map(|node| {
                let visibility = self.standalone_source_request(node)?;
                Some((
                    &node.package_id,
                    serde_json::to_vec(visibility).expect("a set of strings serializes"),
                ))
            }),
            &self.workspace_root,
        )
    }

    /// The visibility of the `standalone-srcs` and `standalone-manifest` the root
    /// generation writes in first-party `node`'s BUCK file, if standalone
    /// universes compile its sources.
    pub fn standalone_source_request(
        &self,
        node: &BuckalNode,
    ) -> Option<&std::collections::BTreeSet<String>> {
        if !matches!(node.kind, crate::resolve::NodeKind::FirstParty { .. }) {
            return None;
        }
        let buck2_root = self.buck2_root.as_ref()?;
        let dir = node.manifest_path.parent()?.strip_prefix(buck2_root).ok()?;
        self.standalone_source_requests.get(dir.as_str())
    }

    /// The declared test environments, by package name, serialized (empty when
    /// none is declared): a declaration reaches the tests of every package whose
    /// dependency closure contains its package, so a change to one regenerates
    /// every first-party package (Fable N15).
    fn declared_test_env_key(&self) -> Vec<u8> {
        if self.declared_test_env.is_empty() {
            return Vec::new();
        }
        let by_name: std::collections::BTreeMap<
            &str,
            &std::collections::BTreeMap<String, crate::wasm::TestEnvValue>,
        > = self
            .declared_test_env
            .iter()
            .map(|(id, declared)| {
                (
                    self.resolve.dag[self.resolve.index_map[id]].name.as_str(),
                    declared,
                )
            })
            .collect();
        serde_json::to_vec(&by_name).expect("declared test environments serialize")
    }

    /// Stop, writing nothing, when the host compilations that resolve differently
    /// per platform are not those the last generation recorded (R17 is deferred:
    /// Buck builds each of them in the execution platform's resolution only), unless
    /// `accept`. A record without the list, or no record, accepts any.
    pub fn check_host_platform_differences(&self, accept: bool) {
        let Some(current) = &self.host_platform_differences else {
            return;
        };
        let Ok(recorded) = BuckalCache::load() else {
            return;
        };
        let Some(previous) = recorded.host_platform_differences() else {
            return;
        };
        // Entries on both lists whose resolution changed (when both record it).
        let changed: Vec<&String> = match (
            recorded.host_platform_difference_digests(),
            &self.host_platform_difference_digests,
        ) {
            (Some(before), Some(now)) => current
                .iter()
                .filter(|name| previous.contains(name))
                .filter(|name| before.get(*name) != now.get(*name))
                .collect(),
            _ => Vec::new(),
        };
        if previous == current.as_slice() && changed.is_empty() || accept {
            return;
        }
        let mut lines: Vec<String> = previous
            .iter()
            .filter(|name| !current.contains(name))
            .map(|name| format!("  - {name}"))
            .collect();
        lines.extend(
            current
                .iter()
                .filter(|name| !previous.contains(name))
                .map(|name| format!("  + {name}")),
        );
        lines.extend(
            changed
                .iter()
                .map(|name| format!("  ~ {name} (its resolution changed)")),
        );
        buckal_error!(format!(
            "the host compilations that resolve differently per configured platform changed since the recorded generation (Buck builds each in the execution platform's resolution only):\n{}\nReview them, then run `cargo buckal migrate --accept-host-differences` to accept and record the new list.",
            lines.join("\n")
        ));
        std::process::exit(1);
    }

    /// Whether `id` is a member of the workspace (with no member list, any package).
    pub fn is_workspace_member(&self, id: &PackageId) -> bool {
        self.workspace_members
            .as_ref()
            .is_none_or(|members| members.contains(id))
    }

    pub fn patched_node<'a>(&'a self, node: &'a BuckalNode) -> Result<&'a BuckalNode> {
        if !matches!(node.kind, NodeKind::ThirdParty) {
            return Ok(node);
        }

        let Some(version_patch) = self.repo_config.patch.version.get(&node.name) else {
            return Ok(node);
        };

        if version_patch.from != node.version {
            return Ok(node);
        }

        let candidates: Vec<&BuckalNode> = self
            .resolve
            .nodes()
            .filter(|candidate| {
                matches!(candidate.kind, NodeKind::ThirdParty)
                    && candidate.name == node.name
                    && candidate.version == version_patch.to
                    && candidate.source == node.source
            })
            .collect();

        match candidates.as_slice() {
            [patched] => Ok(*patched),
            [] => bail!(
                "version patch for '{}' points to missing dependency version '{}'",
                node.name,
                version_patch.to
            ),
            _ => bail!(
                "version patch for '{}' is ambiguous for version '{}'",
                node.name,
                version_patch.to
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{RepoPatchConfig, VersionPatch};
    use crate::resolve::{BuckalDep, BuckalNode, BuckalResolve, NodeKind};
    use cargo_metadata::Edition;
    use daggy::Dag;

    fn make_node_with_source(name: &str, version: &str, source: Option<&str>) -> BuckalNode {
        BuckalNode {
            package_id: PackageId {
                repr: format!(
                    "{}#{}@{}",
                    source.unwrap_or("path+file:///local"),
                    name,
                    version
                ),
            },
            name: name.to_string(),
            version: version.to_string(),
            features: vec![],
            platform_features: Default::default(),
            kind: NodeKind::ThirdParty,
            edition: Edition::E2021,
            manifest_path: Utf8PathBuf::from(format!("/tmp/{}/Cargo.toml", name)),
            targets: vec![],
            source: source.map(String::from),
            links: None,
            manifest_inputs: Default::default(),
            checksum: None,
        }
    }

    fn make_context(resolve: BuckalResolve, patch: RepoPatchConfig) -> BuckalContext {
        BuckalContext {
            buck2_root: None,
            workspace_members: None,
            host_platform_differences: None,
            host_platform_difference_digests: None,
            buildscript_inputs: Default::default(),
            wasm_modules: Default::default(),
            declared_test_env: Default::default(),
            wasm_sha256_modules: Default::default(),
            standalone_source_requests: Default::default(),
            root: None,
            resolve,
            workspace_root: Utf8PathBuf::from("/tmp"),
            workspace_inherit: false,
            no_merge: false,
            repo_config: RepoConfig {
                patch,
                ..RepoConfig::default()
            },
        }
    }

    /// When the same crate name/version exists from two different sources (e.g.
    /// crates.io and git), `patched_node` must select the candidate that matches
    /// the original node's source, not bail with "ambiguous".
    #[test]
    fn test_patched_node_disambiguates_by_source() {
        let registry = "registry+https://github.com/rust-lang/crates.io-index";
        let git = "git+https://github.com/example/foo.git";

        let from_registry = make_node_with_source("foo", "1.0.0", Some(registry));
        let to_registry = make_node_with_source("foo", "2.0.0", Some(registry));
        let to_git = make_node_with_source("foo", "2.0.0", Some(git));

        let mut dag = Dag::<BuckalNode, BuckalDep, u32>::new();
        let mut index_map = HashMap::new();

        let idx_from = dag.add_node(from_registry.clone());
        let idx_to_reg = dag.add_node(to_registry.clone());
        let idx_to_git = dag.add_node(to_git.clone());

        index_map.insert(from_registry.package_id.clone(), idx_from);
        index_map.insert(to_registry.package_id.clone(), idx_to_reg);
        index_map.insert(to_git.package_id.clone(), idx_to_git);

        let resolve = BuckalResolve {
            dag,
            index_map,
            test_only_edges: Default::default(),
        };

        let patch = RepoPatchConfig {
            version: [(
                "foo".to_string(),
                VersionPatch {
                    from: "1.0.0".to_string(),
                    to: "2.0.0".to_string(),
                },
            )]
            .into_iter()
            .collect(),
        };

        let ctx = make_context(resolve, patch);
        let result = ctx.patched_node(&from_registry).unwrap();

        // Must select the registry candidate, not the git one
        assert_eq!(result.source.as_deref(), Some(registry));
        assert_eq!(result.version, "2.0.0");
    }

    /// When the target version does not exist for the same source,
    /// `patched_node` should return an error even if another source has it.
    #[test]
    fn test_patched_node_missing_when_wrong_source() {
        let registry = "registry+https://github.com/rust-lang/crates.io-index";
        let git = "git+https://github.com/example/foo.git";

        let from_registry = make_node_with_source("foo", "1.0.0", Some(registry));
        // Only the git source has version 2.0.0
        let to_git = make_node_with_source("foo", "2.0.0", Some(git));

        let mut dag = Dag::<BuckalNode, BuckalDep, u32>::new();
        let mut index_map = HashMap::new();

        let idx_from = dag.add_node(from_registry.clone());
        let idx_to_git = dag.add_node(to_git.clone());

        index_map.insert(from_registry.package_id.clone(), idx_from);
        index_map.insert(to_git.package_id.clone(), idx_to_git);

        let resolve = BuckalResolve {
            dag,
            index_map,
            test_only_edges: Default::default(),
        };

        let patch = RepoPatchConfig {
            version: [(
                "foo".to_string(),
                VersionPatch {
                    from: "1.0.0".to_string(),
                    to: "2.0.0".to_string(),
                },
            )]
            .into_iter()
            .collect(),
        };

        let ctx = make_context(resolve, patch);
        let result = ctx.patched_node(&from_registry);

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("missing dependency version")
        );
    }
}
