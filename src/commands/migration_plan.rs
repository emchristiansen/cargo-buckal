//! Portable Cargo resolution for package-sized BUCK generation actions.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;

use anyhow::{Context, Result, ensure};
use cargo_metadata::{
    PackageId,
    camino::{Utf8Component, Utf8Path, Utf8PathBuf},
};
use clap::Parser;
use daggy::Walker;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    buckify::{TestEnvDeclaration, package_output_path, test_env_declarations},
    cache::{BuckalCache, BuckalChange, PackageIdExt, PackageTablesRecord},
    config::{BuildscriptRunEntry, PackageFixup, RepoConfig},
    context::BuckalContext,
    resolve::{BuckalDep, BuckalNode, BuckalResolve, NodeKind, map_package_ids},
    universe::{self, Universe},
    utils::{UnwrapOrExit, ensure_prerequisites, get_buck2_root},
    wasm::TestEnvValue,
    workspace_inputs::WorkspaceInputs,
};

#[derive(Debug, Parser)]
pub struct ResolveMigrationArgs {
    /// Write the portable Cargo resolution, resolved lock and workspace scope here.
    #[arg(long)]
    pub output: Utf8PathBuf,
    #[arg(long)]
    pub manifest_path: Option<String>,
}

#[derive(Debug, Parser)]
pub struct PrepareMigrationArgs {
    /// Portable context.json from resolve-migration.
    #[arg(long)]
    pub resolved: Utf8PathBuf,
    /// Write the package plans and roster here.
    #[arg(long)]
    pub output: Utf8PathBuf,
}

#[derive(Debug, Parser)]
pub struct EmitPackageArgs {
    /// The package's resolved facts from prepare-migration.
    #[arg(long)]
    pub plan: Utf8PathBuf,
    /// Write the generated BUCK file here.
    #[arg(long)]
    pub output: Utf8PathBuf,
}

#[derive(Debug, Parser)]
pub struct FinishMigrationArgs {
    /// The workspace facts from prepare-migration.
    #[arg(long)]
    pub plan: Utf8PathBuf,
    /// The emitted BUCK files at their paths in packages.json.
    #[arg(long)]
    pub packages: Utf8PathBuf,
    /// Confine generated outputs to this disposable project.
    #[arg(long)]
    pub output_root: Utf8PathBuf,
}

#[derive(Clone, Deserialize, Serialize)]
struct PackageOutput {
    plan: Utf8PathBuf,
    output: Utf8PathBuf,
    package: Option<Utf8PathBuf>,
    markers: BTreeSet<Utf8PathBuf>,
}

/// The resolved first-party Cargo paths of this universe.
/// Only a partitionable scope can select inputs outside the resolution action.
#[derive(Serialize)]
struct WorkspaceScope {
    package_roots: Vec<String>,
    target_paths: Vec<String>,
    partitionable: bool,
}

impl WorkspaceScope {
    fn of(ctx: &BuckalContext, universe: &Universe) -> Result<Self> {
        let project = ctx
            .buck2_root
            .as_ref()
            .context("generation has no project root")?;
        let real_project = project.canonicalize_utf8().ok();
        let config = &ctx.repo_config;
        let standalone = matches!(universe, Universe::Standalone { .. });
        let mut partitionable = standalone
            && config.package_macro.tables.is_none()
            && !config.fixups.values().any(|fixup| {
                !fixup.mapped_srcs.is_empty()
                    || !fixup.export_files.is_empty()
                    || !fixup.buildscript.build.extra_srcs.is_empty()
                    || matches!(&fixup.buildscript.run, Some(BuildscriptRunEntry::Table(run)) if !run.inputs.is_empty())
            });
        let mut roots = BTreeSet::new();
        let mut targets = BTreeSet::new();
        let mut record = |set: &mut BTreeSet<String>, path: Option<&Utf8Path>| {
            if let Some(path) = path.filter(|path| !path.as_str().is_empty()) {
                set.insert(path.as_str().to_owned());
            } else {
                partitionable = false;
            }
        };
        let relative = |path| scope_path(path, project, real_project.as_deref());
        if standalone {
            record(&mut roots, relative(&ctx.workspace_root).as_deref());
        }
        let mut outside_package = false;
        for node in ctx.resolve.nodes() {
            match &node.kind {
                NodeKind::FirstParty { .. } => {
                    let manifest = relative(&node.manifest_path);
                    record(&mut roots, manifest.as_deref().and_then(Utf8Path::parent));
                    for target in &node.targets {
                        record(&mut targets, relative(&target.src_path).as_deref());
                    }
                }
                NodeKind::ThirdParty => outside_package |= node.source.is_none(),
            }
        }
        Ok(Self {
            package_roots: roots.into_iter().collect(),
            target_paths: targets.into_iter().collect(),
            partitionable: partitionable
                && !outside_package
                && ctx.workspace_root == project.join(universe.config_dir()),
        })
    }
}

fn scope_path(
    path: &Utf8Path,
    project: &Utf8Path,
    real_project: Option<&Utf8Path>,
) -> Option<Utf8PathBuf> {
    let relative = crate::buckify::normalize(path.strip_prefix(project).ok()?);
    if relative.as_str().contains('\\')
        || !relative
            .components()
            .all(|part| matches!(part, Utf8Component::Normal(_)))
    {
        return None;
    }
    // Cargo leaves `..` in explicit target paths; aliases must not turn their
    // lexical normalization into another file or a path outside the project.
    let real = path.canonicalize_utf8().ok()?;
    (real == real_project?.join(&relative)).then_some(relative)
}

#[derive(Deserialize, Serialize)]
struct PackagePlan {
    context: PlannedContext,
    declarations: Vec<TestEnvDeclaration>,
    package: PackageId,
    fixup_flags: Option<Vec<String>>,
    fixup: Option<PackageFixup>,
}

#[derive(Deserialize, Serialize)]
struct FinishPlan {
    context: PlannedContext,
    packages: Vec<PackageOutput>,
    previous_tables: Option<PackageTablesRecord>,
}

#[derive(Deserialize, Serialize)]
struct PlannedContext {
    universe: Universe,
    workspace: Utf8PathBuf,
    root: Option<PackageId>,
    nodes: Vec<PlannedNode>,
    workspace_inherit: bool,
    config: RepoConfig,
    members: Option<BTreeSet<PackageId>>,
    host_differences: Option<Vec<String>>,
    host_digests: Option<BTreeMap<String, String>>,
    buildscript_inputs: BTreeMap<String, WorkspaceInputs>,
    wasm_modules: BTreeMap<String, String>,
    test_env: BTreeMap<PackageId, BTreeMap<String, TestEnvValue>>,
    wasm_sha256_modules: BTreeSet<String>,
    standalone_source_requests: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Deserialize, Serialize)]
struct PlannedNode {
    node: BuckalNode,
    resolution: serde_json::Value,
    edges: Vec<(PackageId, BuckalDep)>,
    test_edges: Vec<(PackageId, BuckalDep)>,
}

fn package_markers(
    node: &BuckalNode,
    project: &Utf8Path,
    package: Option<&Utf8Path>,
) -> Result<BTreeSet<Utf8PathBuf>> {
    let mut markers = BTreeSet::from([Utf8PathBuf::from(".buckconfig")]);
    let Some(package) = package else {
        return Ok(markers);
    };
    let source = project.join(package);
    // Preserve nested package boundaries without bringing their sources in.
    let mut directories = walkdir::WalkDir::new(&source).min_depth(1).into_iter();
    while let Some(entry) = directories.next() {
        let entry = entry?;
        if !entry.file_type().is_dir() {
            continue;
        }
        let directory = Utf8PathBuf::from_path_buf(entry.into_path())
            .map_err(|path| anyhow::anyhow!("non-UTF8 package directory {}", path.display()))?;
        let marker = directory.join("BUCK");
        if marker.exists() {
            markers.insert(marker.strip_prefix(project)?.to_owned());
            directories.skip_current_dir();
        }
    }
    // The include diagnostic chooses the nearest enclosing Buck or Cargo package.
    // Standalone source roots can likewise name a target owned by another package.
    let external_targets = node
        .targets
        .iter()
        .filter_map(|target| target.src_path.strip_prefix(project).ok())
        .map(crate::buckify::normalize);
    let include_targets = crate::buckify::unprovided_includes(&source)
        .into_iter()
        .filter_map(|include| crate::buckify::repository_path(package, &include.resolved).ok());
    for target in external_targets.chain(include_targets) {
        for ancestor in target.ancestors().skip(1) {
            for name in ["BUCK", "Cargo.toml"] {
                let marker = ancestor.join(name);
                if project.join(&marker).is_file() {
                    markers.insert(marker);
                }
            }
        }
    }
    Ok(markers)
}

fn write_json(path: &Utf8Path, value: &impl Serialize) -> Result<()> {
    fs::write(path, serde_json::to_vec(value)?).with_context(|| format!("write {path}"))
}

fn read_json<T: DeserializeOwned>(path: &Utf8Path) -> Result<T> {
    let bytes = fs::read(path).with_context(|| format!("read {path}"))?;
    serde_json::from_slice(&bytes).with_context(|| format!("decode {path}"))
}

fn relative_to(path: &Utf8Path, root: &Utf8Path) -> Utf8PathBuf {
    path.strip_prefix(root).unwrap_or(path).to_owned()
}

fn in_project(path: &Utf8Path, root: &Utf8Path) -> Utf8PathBuf {
    if path.is_absolute() {
        path.to_owned()
    } else {
        root.join(path)
    }
}

/// Package rules read their direct dependency labels and Windows import libraries.
/// Inherited test variables are carried separately, so they require no transitive graph here.
fn scoped_nodes(ctx: &BuckalContext, package: &BuckalNode) -> BTreeSet<PackageId> {
    let mut needed = BTreeSet::from([package.package_id.clone()]);
    let mut pending: Vec<_> = ctx
        .resolve
        .deps_of(&package.package_id)
        .into_iter()
        .map(|(_, node)| node)
        .collect();
    while let Some(node) = pending.pop() {
        if !needed.insert(node.package_id.clone()) {
            continue;
        }
        // A dependency's version patch may target an otherwise unrelated node.
        if let Some(patch) = ctx.repo_config.patch.version.get(&node.name) {
            pending.extend(ctx.resolve.nodes().filter(|candidate| {
                candidate.name == node.name
                    && candidate.version == patch.to
                    && candidate.source == node.source
            }));
        }
    }
    if matches!(package.kind, NodeKind::FirstParty { .. }) {
        needed.extend(
            ctx.resolve
                .nodes()
                .filter(|node| {
                    matches!(
                        node.name.as_str(),
                        "windows_x86_64_gnu"
                            | "winapi-x86_64-pc-windows-gnu"
                            | "windows_x86_64_msvc"
                    )
                })
                .map(|node| node.package_id.clone()),
        );
    }
    needed
}

impl PlannedContext {
    fn of(ctx: &BuckalContext, package: Option<&BuckalNode>) -> Result<Self> {
        let project = ctx
            .buck2_root
            .as_ref()
            .context("generation has no project root")?;
        let normalize = |id: &PackageId| id.canonicalize(&ctx.workspace_root);
        let scope = package.map(|package| scoped_nodes(ctx, package));
        let in_scope = |id: &PackageId| scope.as_ref().is_none_or(|scope| scope.contains(id));
        let selected: Vec<_> = match &scope {
            Some(ids) => ids
                .iter()
                .map(|id| ctx.resolve.get(id).expect("a selected node is resolved"))
                .collect(),
            None => ctx.resolve.nodes().collect(),
        };
        let mut nodes = Vec::with_capacity(selected.len());
        for original in selected {
            let idx = ctx.resolve.index_map[&original.package_id];
            let mut node = original.clone();
            node.package_id = normalize(&node.package_id);
            if package.is_some_and(|owner| owner.package_id != original.package_id) {
                // A dependency only supplies labels, never its own manifest action.
                node.manifest_inputs = Default::default();
            }
            if package.is_some() && node.source.is_some() {
                // Cargo's registry and Git checkout locations include the entire
                // offline home. Emission needs only paths within this package.
                let directory = original
                    .manifest_path
                    .parent()
                    .context("package directory")?;
                let vendor = crate::utils::get_vendor_path_relative(&original.package_id)?;
                node.manifest_path = Utf8Path::new(&vendor).join("Cargo.toml");
                for target in &mut node.targets {
                    target.src_path =
                        Utf8Path::new(&vendor).join(target.src_path.strip_prefix(directory)?);
                }
            } else {
                node.manifest_path = relative_to(&node.manifest_path, project);
                for target in &mut node.targets {
                    target.src_path = relative_to(&target.src_path, project);
                }
            }
            let mut resolution = serde_json::to_value(std::mem::take(&mut node.platform_features))?;
            map_package_ids(&mut resolution, &normalize);
            let needs_edges =
                package.is_none_or(|package| original.package_id == package.package_id);
            let edges = ctx
                .resolve
                .dag
                .children(idx)
                .iter(&ctx.resolve.dag)
                .filter(|_| needs_edges)
                .filter_map(|(edge, child)| {
                    let id = &ctx.resolve.dag[child].package_id;
                    in_scope(id).then(|| (normalize(id), ctx.resolve.dag[edge].clone()))
                })
                .collect();
            let test_edges = ctx
                .resolve
                .test_only_edges
                .get(&idx)
                .into_iter()
                .flatten()
                .filter(|_| needs_edges)
                .filter_map(|(child, edge)| {
                    let id = &ctx.resolve.dag[*child].package_id;
                    in_scope(id).then(|| (normalize(id), edge.clone()))
                })
                .collect();
            nodes.push(PlannedNode {
                node,
                resolution,
                edges,
                test_edges,
            });
        }
        nodes.sort_by(|a, b| a.node.package_id.cmp(&b.node.package_id));

        let mut config = ctx.repo_config.clone();
        let mut buildscript_inputs = ctx.buildscript_inputs.clone();
        if let Some(package) = package {
            config.fixups.retain(|name, _| name == &package.name);
            buildscript_inputs.retain(|name, _| name == &package.name);
        }
        Ok(Self {
            universe: universe::selected().clone(),
            workspace: relative_to(&ctx.workspace_root, project),
            root: ctx.root.as_ref().filter(|id| in_scope(id)).map(normalize),
            nodes,
            workspace_inherit: ctx.workspace_inherit,
            config,
            members: ctx.workspace_members.as_ref().map(|members| {
                members
                    .iter()
                    .filter(|id| in_scope(id))
                    .map(normalize)
                    .collect()
            }),
            host_differences: package
                .is_none()
                .then(|| ctx.host_platform_differences.clone())
                .flatten(),
            host_digests: package
                .is_none()
                .then(|| ctx.host_platform_difference_digests.clone())
                .flatten(),
            buildscript_inputs,
            wasm_modules: ctx.wasm_modules.clone(),
            test_env: ctx
                .declared_test_env
                .iter()
                .filter(|_| package.is_none())
                .map(|(id, values)| (normalize(id), values.clone()))
                .collect(),
            wasm_sha256_modules: ctx
                .wasm_sha256_modules
                .iter()
                .filter(|module| {
                    package.is_none_or(|package| {
                        package
                            .platform_features
                            .wasm_variants
                            .get(*module)
                            .is_some_and(|variant| variant.root)
                    })
                })
                .cloned()
                .collect(),
            standalone_source_requests: ctx.standalone_source_requests.clone(),
        })
    }

    fn restore(self, project: Utf8PathBuf) -> Result<BuckalContext> {
        universe::select_prepared(self.universe, &project)?;
        let workspace_root = in_project(&self.workspace, &project);
        let resolve_id = |id: &PackageId| id.resolve(&workspace_root);
        let mut dag = daggy::Dag::new();
        let mut index_map = HashMap::new();
        let mut edges = Vec::new();
        for mut planned in self.nodes {
            planned.node.package_id = resolve_id(&planned.node.package_id);
            planned.node.manifest_path = in_project(&planned.node.manifest_path, &project);
            for target in &mut planned.node.targets {
                target.src_path = in_project(&target.src_path, &project);
            }
            map_package_ids(&mut planned.resolution, &resolve_id);
            planned.node.platform_features = serde_json::from_value(planned.resolution)?;
            let id = planned.node.package_id.clone();
            let idx = dag.add_node(planned.node);
            ensure!(
                index_map.insert(id.clone(), idx).is_none(),
                "duplicate planned package {id}"
            );
            edges.push((idx, planned.edges, planned.test_edges));
        }
        let mut test_only_edges = HashMap::new();
        for (parent, regular, tests) in edges {
            let child = |id: PackageId| {
                index_map
                    .get(&resolve_id(&id))
                    .copied()
                    .with_context(|| format!("package {id} is missing from the resolved plan"))
            };
            // The graph enumerates children in reverse insertion order.
            for (id, edge) in regular.into_iter().rev() {
                dag.add_edge(parent, child(id)?, edge)
                    .map_err(|_| anyhow::anyhow!("cyclic migration plan"))?;
            }
            if !tests.is_empty() {
                let tests = tests
                    .into_iter()
                    .map(|(id, edge)| Ok((child(id)?, edge)))
                    .collect::<Result<_>>()?;
                test_only_edges.insert(parent, tests);
            }
        }
        let root = self.root.as_ref().map(resolve_id);
        let workspace_members = self
            .members
            .map(|members| members.iter().map(resolve_id).collect());
        let declared_test_env = self
            .test_env
            .into_iter()
            .map(|(id, values)| (resolve_id(&id), values))
            .collect();
        Ok(BuckalContext {
            buck2_root: Some(project),
            root,
            resolve: BuckalResolve {
                dag,
                index_map,
                test_only_edges,
            },
            workspace_root,
            workspace_inherit: self.workspace_inherit,
            no_merge: true,
            repo_config: self.config,
            workspace_members,
            host_platform_differences: self.host_differences,
            host_platform_difference_digests: self.host_digests,
            buildscript_inputs: self.buildscript_inputs,
            wasm_modules: self.wasm_modules,
            declared_test_env,
            wasm_sha256_modules: self.wasm_sha256_modules,
            standalone_source_requests: self.standalone_source_requests,
        })
    }
}

pub fn resolve(args: &ResolveMigrationArgs) {
    resolve_plan(args).unwrap_or_exit();
}

fn resolve_plan(args: &ResolveMigrationArgs) -> Result<()> {
    ensure_prerequisites()?;
    universe::select(args.manifest_path.as_deref())?;
    let context = BuckalContext::resolve(args.manifest_path.clone());
    let scope = WorkspaceScope::of(&context, universe::selected())?;
    fs::create_dir(&args.output)?;
    write_json(
        &args.output.join("context.json"),
        &PlannedContext::of(&context, None)?,
    )?;
    fs::copy(
        context.workspace_root.join("Cargo.lock"),
        args.output.join("Cargo.lock"),
    )?;
    write_json(&args.output.join("workspace-scope.json"), &scope)?;
    Ok(())
}

pub fn prepare(args: &PrepareMigrationArgs) {
    prepare_plan(args).unwrap_or_exit();
}

fn prepare_plan(args: &PrepareMigrationArgs) -> Result<()> {
    let resolved: PlannedContext = read_json(&args.resolved)?;
    let mut context = resolved.restore(get_buck2_root()?)?;
    context.bind_workspace_files();
    context.check_host_platform_differences(false);
    let project = context
        .buck2_root
        .as_ref()
        .context("generation has no project root")?;
    let previous = BuckalCache::load().ok();
    let previous_flags = previous
        .as_ref()
        .and_then(BuckalCache::previous_fixup_record);
    let previous_fixups = previous
        .as_ref()
        .and_then(BuckalCache::previous_fixups_record);

    // The isolated action has package boundary markers, but not the files behind them.
    // Validate destinations against the same full projection as ordinary migration.
    for node in context.resolve.nodes() {
        crate::buckify::validate_prepared_mapped_srcs(node, &context)?;
    }

    let mut outputs = BTreeMap::new();
    fs::create_dir(&args.output)?;
    fs::create_dir(args.output.join("packages"))?;
    for node in context.resolve.nodes() {
        let path = package_output_path(&context, node);
        let output = path.strip_prefix(project)?.to_owned();
        let id = node.package_id.canonicalize(&context.workspace_root);
        let key = blake3::hash(id.repr.as_bytes()).to_hex();
        let plan = Utf8PathBuf::from(format!("packages/{key}.json"));
        let package = node
            .manifest_path
            .parent()
            .and_then(|path| path.strip_prefix(project).ok())
            .map(Utf8Path::to_owned);
        let markers = package_markers(node, project, package.as_deref())?;
        let record = PackageOutput {
            plan: plan.clone(),
            output: output.clone(),
            package,
            markers,
        };
        ensure!(
            outputs.insert(output.clone(), record).is_none(),
            "multiple packages emit {output}"
        );
        write_json(
            &args.output.join(plan),
            &PackagePlan {
                context: PlannedContext::of(&context, Some(node))?,
                declarations: match node.kind {
                    NodeKind::FirstParty { .. } => test_env_declarations(node, &context),
                    NodeKind::ThirdParty => Vec::new(),
                },
                package: id,
                fixup_flags: previous_flags
                    .as_ref()
                    .map(|flags| flags.get(&node.name).cloned().unwrap_or_default()),
                fixup: previous_fixups
                    .as_ref()
                    .map(|fixups| fixups.get(&node.name).cloned().unwrap_or_default()),
            },
        )?;
    }
    let packages = outputs.into_values().collect::<Vec<_>>();
    write_json(&args.output.join("packages.json"), &packages)?;
    write_json(
        &args.output.join("finish.json"),
        &FinishPlan {
            context: PlannedContext::of(&context, None)?,
            packages,
            previous_tables: previous
                .as_ref()
                .and_then(BuckalCache::previous_package_tables_record),
        },
    )?;
    Ok(())
}

pub fn emit(args: &EmitPackageArgs) {
    emit_package(args).unwrap_or_exit();
}

fn emit_package(args: &EmitPackageArgs) -> Result<()> {
    let PackagePlan {
        context,
        declarations,
        package,
        fixup_flags,
        fixup,
    } = read_json(&args.plan)?;
    let context = context.restore(get_buck2_root()?)?;
    let package = package.resolve(&context.workspace_root);
    let node = context
        .resolve
        .get(&package)
        .with_context(|| format!("no package {package} in its plan"))?;
    let change = BuckalChange {
        previous_fixup_rustc_flags: fixup_flags
            .map(|flags| BTreeMap::from([(node.name.clone(), flags)])),
        previous_fixups: fixup.map(|fixup| BTreeMap::from([(node.name.clone(), fixup)])),
        ..Default::default()
    };
    let (_, content, _) = change.emit_package(&context, node, Some(&declarations));
    fs::write(&args.output, content).with_context(|| format!("write {}", args.output))
}

pub fn finish(args: &FinishMigrationArgs) {
    finish_plan(args).unwrap_or_exit();
}

fn finish_plan(args: &FinishMigrationArgs) -> Result<()> {
    let project = get_buck2_root()?;
    crate::generated_output::confine(args.output_root.as_std_path())?;
    let FinishPlan {
        context,
        packages,
        previous_tables,
    } = read_json(&args.plan)?;
    let context = context.restore(project.clone())?;
    let cache = context.new_cache();
    let mut writes = Vec::new();
    let mut seen = BTreeSet::new();
    for package in packages {
        let path = &package.output;
        ensure!(
            path.components()
                .all(|part| matches!(part, Utf8Component::Normal(_)))
                && path.file_name() == Some("BUCK")
                && seen.insert(path.clone()),
            "invalid package output path {path}",
        );
        let file = args.packages.join(path);
        let content =
            fs::read_to_string(&file).with_context(|| format!("read emitted file {file}"))?;
        writes.push((project.join(path), content));
    }
    let expected = context
        .resolve
        .nodes()
        .map(|node| {
            package_output_path(&context, node)
                .strip_prefix(&project)
                .map(Utf8Path::to_owned)
        })
        .collect::<Result<BTreeSet<_>, _>>()?;
    ensure!(
        seen == expected,
        "emitted package paths differ from the resolved plan"
    );
    let workspace_emitted = context.workspace_inherit
        && context
            .resolve
            .nodes()
            .any(|node| node.manifest_path == context.workspace_root.join("Cargo.toml"));
    let change = BuckalChange {
        previous_package_tables: previous_tables,
        ..Default::default()
    };
    let tables = change.finish(&context, writes, Vec::new(), workspace_emitted);
    cache.with_package_tables(tables).save();
    Ok(())
}
