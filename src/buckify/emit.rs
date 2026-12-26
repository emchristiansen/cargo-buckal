use std::{
    borrow::Cow,
    collections::{BTreeMap as Map, BTreeSet as Set},
};

use cargo_metadata::{
    TargetKind,
    camino::{Utf8Path, Utf8PathBuf},
};
use cargo_util_schemas::lockfile::TomlLockfileSourceId;

use crate::{
    buck::{
        BuildscriptRun, CargoManifest, CargoTargetKind, ExportFile, FileGroup, GitFetch, Glob,
        HttpArchive, RustBinary, RustLibrary, RustRule, RustTest, Srcs,
    },
    buckal_error,
    buckify::actions::is_third_party,
    context::BuckalContext,
    platform::{buck_labels, lookup_platforms},
    platform_features::{PlatformAttrs, platform_list_mut, split_features},
    resolve::{BuckalDepKind, BuckalNode, BuckalTarget, NodeKind},
    utils::{UnwrapOrExit, get_buck2_root, get_vendor_path_relative},
};

use super::deps::{
    dep_kind_matches, host_variant_name, set_deps, test_host_variant_name, test_variant_name,
    uses_host_variant,
};

/// Emit `rust_library` rule for the given lib target
pub(super) fn emit_rust_library(
    node: &BuckalNode,
    lib_target: &BuckalTarget,
    manifest_dir: &Utf8PathBuf,
    buckal_name: &str,
    ctx: &BuckalContext,
) -> RustLibrary {
    let vendor = vendor_ref(node);
    let (features, platform) = node_features(node);
    let mut rust_library = RustLibrary {
        name: buckal_name.to_owned(),
        srcs: vendor.srcs.clone(),
        crate_name: lib_target.name.to_owned().replace("-", "_"),
        edition: node.edition.to_string(),
        features,
        platform,
        rustc_flags: vec!["@$(location :manifest[env_flags])".to_owned()],
        visibility: Set::from(["PUBLIC".to_owned()]),
        ..Default::default()
    };

    if lib_target.kind.contains(&TargetKind::ProcMacro) {
        rust_library.proc_macro = Some(true);
    }

    // Set the crate root path
    let (srcs, srcs_filegroup, crate_root) =
        target_sources(node, lib_target, manifest_dir, &vendor, ctx);
    rust_library.srcs = srcs;
    rust_library.srcs_filegroup = srcs_filegroup;
    rust_library.crate_root = crate_root;

    // look up platform compatibility
    if let Some(platforms) = static_platforms(node, ctx) {
        rust_library.compatible_with = buck_labels(&platforms);
    }
    let host = node.platform_features.host_context;
    platform_compatibility(
        node,
        ctx,
        host,
        &mut rust_library.target_compatible_with,
        &mut rust_library.platform,
    );

    // Set dependencies
    set_deps(&mut rust_library, node, CargoTargetKind::Lib, ctx)
        .unwrap_or_exit_ctx(format!("failed to set dependencies for '{}'", buckal_name));

    rust_library
}

/// Emit `rust_binary` rule for the given bin target
pub(super) fn emit_rust_binary(
    node: &BuckalNode,
    bin_target: &BuckalTarget,
    manifest_dir: &Utf8PathBuf,
    buckal_name: &str,
    ctx: &BuckalContext,
) -> RustBinary {
    let vendor = vendor_ref(node);
    let (features, platform) = node_features(node);
    let mut rust_binary = RustBinary {
        name: buckal_name.to_owned(),
        srcs: vendor.srcs.clone(),
        crate_name: bin_target.name.to_owned().replace("-", "_"),
        edition: node.edition.to_string(),
        features,
        platform,
        rustc_flags: vec!["@$(location :manifest[env_flags])".to_owned()],
        visibility: Set::from(["PUBLIC".to_owned()]),
        ..Default::default()
    };

    // Set the crate root path
    let (srcs, srcs_filegroup, crate_root) =
        target_sources(node, bin_target, manifest_dir, &vendor, ctx);
    rust_binary.srcs = srcs;
    rust_binary.srcs_filegroup = srcs_filegroup;
    rust_binary.crate_root = crate_root;

    // Set dependencies
    set_deps(&mut rust_binary, node, CargoTargetKind::Bin, ctx)
        .unwrap_or_exit_ctx(format!("failed to set dependencies for '{}'", buckal_name));

    if let Some(platforms) = static_platforms(node, ctx) {
        rust_binary.compatible_with = buck_labels(&platforms);
    }
    let host = node.platform_features.host_context;
    platform_compatibility(
        node,
        ctx,
        host,
        &mut rust_binary.target_compatible_with,
        &mut rust_binary.platform,
    );

    rust_binary
}

/// Emit the `rust_binary` that compiles `lib_target`'s crate root in test mode
/// (the caller adds `--test`): a wasm32 test-mode module, with the dependencies
/// of a test (normal and dev) as `node`'s resolution has them.
pub(super) fn emit_test_module(
    node: &BuckalNode,
    lib_target: &BuckalTarget,
    manifest_dir: &Utf8PathBuf,
    buckal_name: &str,
    ctx: &BuckalContext,
) -> RustBinary {
    let vendor = vendor_ref(node);
    let (features, platform) = node_features(node);
    let mut rust_binary = RustBinary {
        name: buckal_name.to_owned(),
        srcs: vendor.srcs.clone(),
        crate_name: lib_target.name.to_owned().replace("-", "_"),
        edition: node.edition.to_string(),
        features,
        platform,
        rustc_flags: vec!["@$(location :manifest[env_flags])".to_owned()],
        visibility: Set::from(["PUBLIC".to_owned()]),
        ..Default::default()
    };
    let (srcs, srcs_filegroup, crate_root) =
        target_sources(node, lib_target, manifest_dir, &vendor, ctx);
    rust_binary.srcs = srcs;
    rust_binary.srcs_filegroup = srcs_filegroup;
    rust_binary.crate_root = crate_root;
    set_deps(&mut rust_binary, node, CargoTargetKind::Test, ctx)
        .unwrap_or_exit_ctx(format!("failed to set dependencies for '{}'", buckal_name));
    platform_compatibility(
        node,
        ctx,
        false,
        &mut rust_binary.target_compatible_with,
        &mut rust_binary.platform,
    );
    rust_binary
}

/// Emit `rust_test` rule for the given bin target
pub(super) fn emit_rust_test(
    node: &BuckalNode,
    test_target: &BuckalTarget,
    manifest_dir: &Utf8PathBuf,
    buckal_name: &str,
    ctx: &BuckalContext,
) -> RustTest {
    let vendor = vendor_ref(node);
    let (features, platform) = node_features(node);
    let mut rust_test = RustTest {
        name: buckal_name.to_owned(),
        srcs: vendor.srcs.clone(),
        crate_name: test_target.name.to_owned().replace("-", "_"),
        edition: node.edition.to_string(),
        features,
        platform,
        rustc_flags: vec!["@$(location :manifest[env_flags])".to_owned()],
        visibility: Set::from(["PUBLIC".to_owned()]),
        ..Default::default()
    };

    // Set the crate root path
    let (srcs, srcs_filegroup, crate_root) =
        target_sources(node, test_target, manifest_dir, &vendor, ctx);
    rust_test.srcs = srcs;
    rust_test.srcs_filegroup = srcs_filegroup;
    rust_test.crate_root = crate_root;

    // Set dependencies
    set_deps(&mut rust_test, node, CargoTargetKind::Test, ctx)
        .unwrap_or_exit_ctx(format!("failed to set dependencies for '{}'", buckal_name));

    // The runtime `CARGO_MANIFEST_DIR` (the package directory that `file!()` paths are
    // relative to) is not emitted here: the Buck2 fork's prelude is the single writer of
    // a test's path-valued runtime environment.
    if matches!(node.kind, NodeKind::FirstParty { .. }) {
        // A Cargo test runs inside the checkout and may read any file of its package
        // at run time: insta snapshots, test data, even its own sources (e.g. a test
        // that lists `src/generated`). Declare the package's files as resources, so
        // they are inputs of the test at their project paths. This does not depend on
        // what exists at generation time, so adding the first snapshot (or data file)
        // needs no regeneration.
        rust_test.resources = Some(Glob {
            include: Set::from([PACKAGE_FILES_GLOB.to_owned()]),
            ..Default::default()
        });
    }

    if let Some(platforms) = static_platforms(node, ctx) {
        rust_test.compatible_with = buck_labels(&platforms);
    }
    let host = node.platform_features.host_context;
    platform_compatibility(
        node,
        ctx,
        host,
        &mut rust_test.target_compatible_with,
        &mut rust_test.platform,
    );

    rust_test
}

/// The operating systems the static package table restricts `node` to, when it
/// is consulted: only without configured platforms. With them, the per-platform
/// resolution decides where a package builds (`target_compatible_with`), and
/// Buck2 refuses a target that has both that and `compatible_with`.
fn static_platforms(
    node: &BuckalNode,
    ctx: &BuckalContext,
) -> Option<std::collections::BTreeSet<crate::platform::Os>> {
    if ctx.repo_config.feature_platforms.is_empty() {
        lookup_platforms(&node.name)
    } else {
        None
    }
}

/// The prelude's constraint that no platform satisfies.
pub(super) const INCOMPATIBLE: &str = "prelude//:none";

/// Where Cargo builds a compilation of `node` (its resolution), as the rule's
/// `target_compatible_with`. With configured platforms, a package that none of
/// them builds (a dependency only for other targets, e.g. macOS or Windows) is
/// incompatible everywhere. A target compilation is incompatible on each
/// configured platform its resolution lacks (one built for wasm32 only), through
/// the `platform` attribute. A host compilation (`host`) is configured for the
/// execution platform, while its resolution is keyed by the target it serves, so
/// only the first case applies to it, and to a package host compilations use
/// through these rules (no host variant).
fn platform_compatibility(
    node: &BuckalNode,
    ctx: &BuckalContext,
    host: bool,
    target_compatible_with: &mut Set<String>,
    platform: &mut PlatformAttrs,
) {
    let configured = &ctx.repo_config.feature_platforms;
    if configured.is_empty() {
        return;
    }
    let resolution = &node.platform_features;
    if resolution.is_empty() {
        target_compatible_with.insert(INCOMPATIBLE.to_owned());
        return;
    }
    // Host compilations that use these rules are configured for the execution
    // platform, whatever target they serve: marking a platform would make them
    // incompatible there (Fable N6).
    if host || resolution.host_uses_plain_rules {
        return;
    }
    for name in configured.keys() {
        if !resolution.features.contains_key(name) {
            platform_list_mut(platform, name, "target_compatible_with")
                .insert(INCOMPATIBLE.to_owned());
        }
    }
}

/// The files of a package, relative to it (a glob does not enter nested Buck packages).
const PACKAGE_FILES_GLOB: &str = "**/**";

/// The crate name of the build script binary `name`: `-` and the `.` of a wasm
/// variant's module key (`build-script-wasm-<package>.<variant>-build`) become `_`,
/// as rustc accepts only an identifier. Two build scripts of a package may share
/// a crate name (`a-b` and `a_b`): Buck2 needs unique rule names, not crate names.
fn build_script_crate_name(name: &str) -> String {
    name.replace(['-', '.'], "_")
}

/// Emit `buildscript_build` rule for the given build target
pub(super) fn emit_buildscript_build(
    build_target: &BuckalTarget,
    node: &BuckalNode,
    manifest_dir: &Utf8PathBuf,
    ctx: &BuckalContext,
) -> RustBinary {
    let vendor = vendor_ref(node);
    let (features, platform) = node_features(node);
    // create the build script rule
    let mut buildscript_build = RustBinary {
        name: build_target.name.to_owned(),
        srcs: vendor.srcs.clone(),
        crate_name: build_script_crate_name(&build_target.name),
        edition: node.edition.to_string(),
        features,
        platform,
        rustc_flags: vec!["@$(location :manifest[env_flags])".to_owned()],
        ..Default::default()
    };

    // Set the crate root path for the build script
    let (srcs, srcs_filegroup, crate_root) =
        target_sources(node, build_target, manifest_dir, &vendor, ctx);
    buildscript_build.srcs = srcs;
    buildscript_build.srcs_filegroup = srcs_filegroup;
    buildscript_build.crate_root = crate_root;

    // Set dependencies for the build script
    set_deps(
        &mut buildscript_build,
        node,
        CargoTargetKind::CustomBuild,
        ctx,
    )
    .unwrap_or_exit_ctx(format!(
        "failed to set dependencies for '{}'",
        buildscript_build.name
    ));
    // A build script is a host compilation.
    platform_compatibility(
        node,
        ctx,
        true,
        &mut buildscript_build.target_compatible_with,
        &mut buildscript_build.platform,
    );

    buildscript_build
}

/// Emit `buildscript_run` rule for the given build target
pub(super) fn emit_buildscript_run(
    node: &BuckalNode,
    build_target: &BuckalTarget,
    ctx: &BuckalContext,
) -> BuildscriptRun {
    // create the build script run rule
    let build_name = get_build_name(&build_target.name);
    let vendor = vendor_ref(node);
    let (features, platform) = node_features(node);
    let mut buildscript_run = BuildscriptRun {
        name: format!("{}-run", build_name),
        package_name: node.name.to_string(),
        buildscript_rule: format!(":{}", build_target.name),
        env_srcs: Set::from([":manifest[env_dict]".to_owned()]),
        features,
        platform,
        version: node.version.to_string(),
        manifest_dir: vendor.label.clone(),
        visibility: Set::from(["PUBLIC".to_owned()]),
        ..Default::default()
    };

    let host = node.platform_features.host_context;
    platform_compatibility(
        node,
        ctx,
        host,
        &mut buildscript_run.target_compatible_with,
        &mut buildscript_run.platform,
    );
    // The per-platform build script aliases of an incompatible run are as well.
    if buildscript_run
        .target_compatible_with
        .contains(INCOMPATIBLE)
    {
        buildscript_run
            .buildscript_compatible_with
            .insert(INCOMPATIBLE.to_owned());
    }

    // Set environment variables from dependencies that have the `links` manifest key.
    // See https://doc.rust-lang.org/cargo/reference/build-scripts.html#the-links-manifest-key
    for (dep, dep_node) in ctx.resolve.deps_of(&node.package_id) {
        let dep_node = ctx
            .patched_node(dep_node)
            .unwrap_or_exit_ctx("failed to resolve patched dependency");
        if dep_node.links.is_some()
            && dep.dep_kinds.iter().any(|dk: &BuckalDepKind| {
                dep_kind_matches(CargoTargetKind::Lib, dk.kind)
                    && dk
                        .target
                        .as_ref()
                        .map(|platform| node.manifest_inputs.host_matches[&platform.to_string()])
                        .unwrap_or(true)
            })
        {
            // Only normal dependencies with the links manifest key for current arch are considered
            let custom_build_target_dep = dep_node
                .targets
                .iter()
                .find(|t| t.kind.contains(&TargetKind::CustomBuild));
            if let Some(build_target_dep) = custom_build_target_dep {
                let mut build_name_dep = get_build_name(&build_target_dep.name).into_owned();
                if node.platform_features.host_context && uses_host_variant(node, dep_node) {
                    build_name_dep = host_variant_name(&build_name_dep);
                }
                buildscript_run.env_srcs.insert(format!(
                    "//{}:{build_name_dep}-run[metadata]",
                    get_vendor_path_relative(&dep_node.package_id).unwrap_or_exit()
                ));
            } else {
                panic!(
                    "Dependency {} has links key but no build script target",
                    dep_node.name
                );
            }
        }
    }

    buildscript_run
}

/// Patch the given `rust_library` or `rust_binary` rule to support build scripts
pub(super) fn patch_with_buildscript(rust_rule: &mut dyn RustRule, build_target: &BuckalTarget) {
    let build_name = get_build_name(&build_target.name);
    rust_rule.env_mut().insert(
        "OUT_DIR".to_owned(),
        format!("$(location :{build_name}-run[out_dir])").to_owned(),
    );
    // The build script's flags go first, as they always have been emitted.
    let flag = format!("@$(location :{build_name}-run[rustc_flags])");
    let flags = rust_rule.rustc_flags_mut();
    if !flags.contains(&flag) {
        flags.insert(0, flag);
    }
}

/// Emit `http_archive` rule for the given package
pub(super) fn emit_http_archive(node: &BuckalNode) -> HttpArchive {
    let url = format!(
        "https://static.crates.io/crates/{}/{}-{}.crate",
        node.name, node.name, node.version
    );
    let buckal_name = format!("{}-{}", node.name, node.version);
    let checksum = node
        .checksum
        .as_ref()
        .expect("missing checksum for registry package");

    HttpArchive {
        name: get_vendor_name().to_string(),
        urls: Set::from([url]),
        sha256: checksum.to_string(),
        _type: "tar.gz".to_owned(),
        strip_prefix: buckal_name,
        out: None,
    }
}

/// Emit `filegroup` rule for the given package
pub(super) fn emit_filegroup() -> FileGroup {
    FileGroup {
        name: get_vendor_name().to_string(),
        srcs: Glob {
            include: Set::from(["**/**".to_owned()]),
            ..Default::default()
        },
        out: None,
    }
}

/// Emit `git_fetch` rule for the given package
pub(super) fn emit_git_fetch(node: &BuckalNode) -> GitFetch {
    let source_repr = node.source.as_ref().expect("failed to get package source");
    let source_id = TomlLockfileSourceId::new(source_repr.to_owned()).unwrap_or_exit();

    let mut git_repo = source_id.url().to_owned();
    git_repo.set_fragment(None);
    git_repo.set_query(None);

    let mut sub_targets = Set::new();
    if let Some(layout) = node.manifest_inputs.git.clone() {
        sub_targets.extend(layout.subdir);
        sub_targets.extend(layout.workspace_manifest);
    }

    GitFetch {
        name: get_vendor_name().to_string(),
        repo: git_repo.to_string(),
        rev: source_id.url().fragment().unwrap().to_string(),
        sub_targets,
    }
}

/// Capture the filesystem facts emission needs while Cargo's checkout is available.
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
pub(crate) struct ManifestInputs {
    git: Option<GitLayout>,
    pub(crate) workspace_package: Option<String>,
    /// Results for the package's conditional build-script metadata edges.
    /// Emission never needs to invoke the resolver's rustc.
    pub(crate) host_matches: Map<String, bool>,
    /// OS fallback for edges without a per-platform Cargo resolution.
    pub(crate) target_matches: Map<String, Set<crate::platform::Os>>,
}

impl ManifestInputs {
    pub(crate) fn read(node: &BuckalNode, root: &toml::Table) -> anyhow::Result<Self> {
        let mut inputs = Self::default();
        if node
            .source
            .as_deref()
            .is_some_and(|s| s.starts_with("git+"))
        {
            inputs.git = git_checkout_layout(manifest_dir_of(node));
        } else if !is_third_party(node)
            && let Some(workspace) = root.get("workspace").and_then(|w| w.get("package"))
        {
            let member = std::fs::read_to_string(&node.manifest_path)?.parse::<toml::Table>()?;
            let package = member
                .get("package")
                .ok_or_else(|| anyhow::anyhow!("missing package table"))?;
            inputs.workspace_package = inherited_package(package, workspace)?;
        }
        Ok(inputs)
    }
}

/// Only values consumed by manifest_parse. Cargo also inherits compilation
/// settings such as edition, which are already explicit on the Rust rules.
fn inherited_package(
    member: &toml::Value,
    workspace: &toml::Value,
) -> anyhow::Result<Option<String>> {
    let mut package = Map::new();
    for key in [
        "authors",
        "description",
        "homepage",
        "license",
        "license-file",
        "readme",
        "repository",
        "rust-version",
        "version",
    ] {
        if member
            .get(key)
            .and_then(|v| v.get("workspace"))
            .and_then(toml::Value::as_bool)
            == Some(true)
        {
            let value = workspace
                .get(key)
                .ok_or_else(|| anyhow::anyhow!("missing workspace.package.{key}"))?;
            package.insert(key, value);
        }
    }
    if package.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "[workspace.package]\n{}",
        toml::to_string(&package)?
    )))
}

/// Emit the package's inherited values directly. A git workspace is a
/// subtarget of the pinned checkout, independent of the project workspace.
pub(super) fn emit_cargo_manifest(node: &BuckalNode) -> CargoManifest {
    let vendor = vendor_ref(node);
    CargoManifest {
        name: "manifest".to_owned(),
        vendor: vendor.label,
        workspace: vendor.workspace_manifest,
        workspace_package: node.manifest_inputs.workspace_package.clone(),
    }
}

/// Emit `export_file` rule for the workspace Cargo.toml.
///
/// Explicit build-script workspace inputs still use the original file.
pub(super) fn emit_export_file() -> ExportFile {
    ExportFile {
        name: "workspace".to_owned(),
        src: "Cargo.toml".to_string(),
        mode: Some("reference".to_owned()),
        labels: Default::default(),
        visibility: Set::from(["PUBLIC".to_owned()]),
    }
}

/// The build script target of a package's host variant: `build-script-build` becomes
/// `build-script-host-build`, so its rules are `build-script-host-build` and
/// `build-script-host-run`.
pub(super) fn host_variant_build_target(build_target: &BuckalTarget) -> BuckalTarget {
    BuckalTarget {
        name: format!(
            "{}-build",
            host_variant_name(&get_build_name(&build_target.name))
        ),
        ..build_target.clone()
    }
}

/// The build script target of a package's test variant: `build-script-build`
/// becomes `build-script-test-build`, so its rules are `build-script-test-build` and
/// `build-script-test-run`.
pub(super) fn test_variant_build_target(build_target: &BuckalTarget) -> BuckalTarget {
    BuckalTarget {
        name: format!(
            "{}-build",
            test_variant_name(&get_build_name(&build_target.name))
        ),
        ..build_target.clone()
    }
}

/// The build script target of a package's variant in `module`'s wasm graph:
/// `build-script-build` becomes `build-script-wasm-<module>-build`, or
/// `build-script-native-<package>-build` in a native module's graph
/// (`native:<package>`, [`crate::native`]).
pub(super) fn wasm_variant_build_target(build_target: &BuckalTarget, module: &str) -> BuckalTarget {
    let build_name = get_build_name(&build_target.name);
    BuckalTarget {
        name: match crate::native::native_package(module) {
            Some(package) => format!("{build_name}-native-{package}-build"),
            None => format!("{build_name}-wasm-{module}-build"),
        },
        ..build_target.clone()
    }
}

/// The build script target of a package's test host variant: `build-script-build`
/// becomes `build-script-test-host-build`, so its rules are
/// `build-script-test-host-build` and `build-script-test-host-run`.
pub(super) fn test_host_variant_build_target(build_target: &BuckalTarget) -> BuckalTarget {
    BuckalTarget {
        name: format!(
            "{}-build",
            test_host_variant_name(&get_build_name(&build_target.name))
        ),
        ..build_target.clone()
    }
}

fn get_build_name(s: &str) -> Cow<'_, str> {
    if let Some(stripped) = s.strip_suffix("-build") {
        Cow::Owned(stripped.to_string())
    } else {
        Cow::Borrowed(s)
    }
}

/// Get the name of the vendor target
pub(super) fn get_vendor_name() -> Cow<'static, str> {
    Cow::Borrowed("vendor")
}

/// Get the label of the vendor target
pub(super) fn get_vendor_target() -> String {
    format!(":{}", get_vendor_name())
}

/// The features to emit for `node`: the features shared by every platform, and the
/// per-platform remainder for the prelude's `platform` attribute. Without per-platform
/// data (no `feature_platforms` configured) this is the merged feature set and no
/// `platform` attribute, exactly as before.
pub(super) fn node_features(node: &BuckalNode) -> (Set<String>, PlatformAttrs) {
    if node.platform_features.is_empty() {
        (node.features.iter().cloned().collect(), Map::new())
    } else {
        split_features(&node.platform_features.features)
    }
}

/// The `srcs`, `srcs_filegroup` and `crate_root` of `target`'s rule: the
/// package's own sources ([`VendorRef`]), or, for a target a standalone universe
/// compiles from another package's directory ([`standalone_sources`]), that
/// package's `standalone-srcs` filegroup with the crate root at its repository
/// path.
fn target_sources(
    node: &BuckalNode,
    target: &BuckalTarget,
    manifest_dir: &Utf8Path,
    vendor: &VendorRef,
    ctx: &BuckalContext,
) -> (Srcs, Option<String>, String) {
    if let Some(sources) = standalone_sources(node, &target.src_path, manifest_dir, ctx) {
        return (Srcs::default(), Some(sources.filegroup), sources.crate_root);
    }
    let relative = target.src_path.strip_prefix(manifest_dir).unwrap_or_else(|_| {
        buckal_error!(format!(
            "the source `{}` of target `{}` of package `{}` lies outside the package directory `{manifest_dir}`; only a standalone universe compiles a target from another package's directory",
            target.src_path, target.name, node.name
        ));
        std::process::exit(1);
    });
    (
        vendor.srcs.clone(),
        None,
        vendor.crate_path(&normalize_path_for_buck(relative.as_str())),
    )
}

/// The sources of a target a standalone universe compiles from a package
/// directory of the project's own workspace (see [`crate::universe`]).
pub(crate) struct StandaloneSources {
    /// The owning package's directory, relative to the Buck2 root.
    pub owner: String,
    /// `//<owner>:standalone-srcs`, the owner's `rust_filegroup`.
    pub filegroup: String,
    /// The target's source root, relative to the Buck2 root: its path inside the
    /// filegroup's repository-shaped tree.
    pub crate_root: String,
}

/// Where a standalone universe finds the sources of the target of first-party
/// `node` whose source root is `src_path`: `None` when they are the package's own
/// (it is the universe's, and the source lies in its directory). Otherwise the
/// owner is the package of the project's own workspace whose directory holds
/// them: for a path package of the project outside the universe
/// ([`crate::universe::Universe::path_package_dir`]), its own directory; for a
/// target whose source lies outside its package's directory (a crate root named
/// by `path = "../.."`), the nearest directory above the source with a
/// `Cargo.toml`. The root universe compiles every first-party package in place.
pub(crate) fn standalone_sources(
    node: &BuckalNode,
    src_path: &Utf8Path,
    manifest_dir: &Utf8Path,
    ctx: &BuckalContext,
) -> Option<StandaloneSources> {
    use crate::cache::PackageIdExt;

    let universe = crate::universe::selected();
    if *universe == crate::universe::Universe::Root
        || !matches!(node.kind, NodeKind::FirstParty { .. })
    {
        return None;
    }
    // Cargo joins a crate root named by `path = "../.."` without resolving it.
    let src_path = &lexically_normal(src_path);
    let canonical = node.package_id.canonicalize(&ctx.workspace_root);
    let path_package = universe.path_package_dir(&canonical.repr).is_some();
    if !path_package && src_path.starts_with(manifest_dir) {
        return None;
    }
    let buck2_root = get_buck2_root().unwrap_or_exit_ctx("failed to get Buck2 root");
    let owner = if path_package {
        Some(manifest_dir.to_owned())
    } else {
        src_path
            .ancestors()
            .skip(1)
            .take_while(|dir| dir.starts_with(&buck2_root) && *dir != buck2_root)
            .find(|dir| dir.join("Cargo.toml").is_file())
            .map(Utf8Path::to_owned)
    };
    let universe_dir = buck2_root.join(universe.config_dir());
    let owner = match owner {
        Some(owner) if !owner.starts_with(&universe_dir) => owner,
        _ => {
            buckal_error!(format!(
                "`{}` of package `{}` lies in no package of the Buck2 project's own workspace outside the standalone workspace `{}`, so no package can expose it to the universe",
                src_path,
                node.name,
                universe.config_dir()
            ));
            std::process::exit(1);
        }
    };
    let relative = |path: &Utf8Path| {
        normalize_path_for_buck(
            path.strip_prefix(&buck2_root)
                .expect("below the Buck2 root")
                .as_str(),
        )
    };
    let owner = relative(&owner);
    Some(StandaloneSources {
        filegroup: format!("//{owner}:{}", crate::universe::STANDALONE_SRCS),
        crate_root: relative(src_path),
        owner,
    })
}

/// The packages of the project's own workspace (their directories, relative to the
/// Buck2 root) whose sources the selected standalone universe compiles: what its
/// record keeps, so that the root generation writes their `standalone-srcs` and
/// `standalone-manifest` (empty for the root universe).
pub(crate) fn standalone_source_owners(ctx: &BuckalContext) -> Set<String> {
    ctx.resolve
        .nodes()
        .filter(|node| matches!(node.kind, NodeKind::FirstParty { .. }))
        .flat_map(|node| {
            let manifest_dir = manifest_dir_of(node);
            node.targets
                .iter()
                .filter_map(move |target| {
                    standalone_sources(node, &target.src_path, manifest_dir, ctx)
                })
                .map(|sources| sources.owner)
        })
        .collect()
}

/// `path` with its `.` components dropped and each `..` applied to the component
/// before it, without consulting the file system.
fn lexically_normal(path: &Utf8Path) -> Utf8PathBuf {
    use cargo_metadata::camino::Utf8Component;

    let mut normal = Utf8PathBuf::new();
    for component in path.components() {
        match component {
            Utf8Component::CurDir => {}
            Utf8Component::ParentDir => {
                normal.pop();
            }
            other => normal.push(other.as_str()),
        }
    }
    normal
}

/// Where a package's sources are found relative to its BUCK file.
#[derive(Debug, PartialEq)]
pub(super) struct VendorRef {
    /// Label of the package directory: `:vendor`, or `:vendor[<subdir>]` for a crate that lives
    /// in a subdirectory of a fetched git repository.
    pub label: String,
    /// The `srcs` of the package's Rust rules.
    pub srcs: Srcs,
    /// Path of the package directory inside the rule's sources, used as the `crate_root`
    /// prefix; empty when the sources are the package's own files at their own paths.
    pub root: String,
    /// Label of the enclosing workspace manifest a git crate inherits keys from, if any.
    pub workspace_manifest: Option<String>,
}

impl VendorRef {
    /// `path` (relative to the package directory) as a path inside the rule's sources.
    pub fn crate_path(&self, path: &str) -> String {
        if self.root.is_empty() {
            path.to_owned()
        } else {
            format!("{}/{}", self.root, path)
        }
    }
}

/// The vendored location of `node`'s package directory.
///
/// A first-party package compiles its own files (`srcs = glob(["**/**"])`,
/// `crate_root = "src/lib.rs"`). The prelude places them at their repository paths
/// (`<package>/<path>`) in the crate's sources directory, next to `mapped_srcs` at
/// their repository-path destinations, and remaps that directory away, so `file!()`
/// is the path relative to the repository checkout (`<package>/src/...`), as Cargo
/// gives it for a member of a workspace at the repository root. Includes that climb
/// out of the package (`../`) then resolve to the mapped files. Tools that locate
/// files from `file!()` at run time, such as insta snapshots, find them where they
/// are checked in. The
/// `vendor` filegroup remains the input of `cargo_manifest` and `buildscript_run`.
///
/// A registry archive is the `vendor` target itself. A git
/// dependency may live in a subdirectory of its repository (e.g. `crates/foo` of a
/// multi-crate workspace); its `vendor` git_fetch then exposes that subdirectory and the
/// enclosing workspace manifest as sub-targets, and every rule refers to those.
pub(super) fn vendor_ref(node: &BuckalNode) -> VendorRef {
    if matches!(node.kind, NodeKind::FirstParty { .. }) {
        return VendorRef {
            label: get_vendor_target(),
            srcs: Srcs::Glob(Glob {
                include: Set::from(["**/**".to_owned()]),
                ..Default::default()
            }),
            root: String::new(),
            workspace_manifest: None,
        };
    }
    vendor_ref_for_layout(node.manifest_inputs.git.clone())
}

fn vendor_ref_for_layout(layout: Option<GitLayout>) -> VendorRef {
    let name = get_vendor_name();
    let layout = layout.unwrap_or_default();
    let workspace_manifest = layout
        .workspace_manifest
        .map(|path| format!(":{name}[{path}]"));
    match layout.subdir {
        Some(subdir) => VendorRef {
            label: format!(":{name}[{subdir}]"),
            srcs: Srcs::Labels(Set::from([format!(":{name}[{subdir}]")])),
            root: format!("{name}/{subdir}"),
            workspace_manifest,
        },
        None => VendorRef {
            label: get_vendor_target(),
            srcs: Srcs::Labels(Set::from([get_vendor_target()])),
            root: name.to_string(),
            workspace_manifest,
        },
    }
}

fn manifest_dir_of(node: &BuckalNode) -> &Utf8Path {
    node.manifest_path
        .parent()
        .expect("manifest path has a parent directory")
}

/// Position of a git dependency inside its Cargo checkout.
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize, serde::Serialize)]
pub(super) struct GitLayout {
    /// Package directory relative to the repository root; `None` at the root.
    pub subdir: Option<String>,
    /// Workspace manifest (relative to the repository root) that encloses the package and
    /// that it may inherit `workspace = true` keys from; `None` if there is none or the
    /// package is its own workspace root.
    pub workspace_manifest: Option<String>,
}

/// Locate `manifest_dir` inside the Cargo git checkout that contains it.
///
/// Cargo marks the root of every git checkout with `.cargo-ok` (and keeps the `.git`
/// directory there). Returns `None` when no checkout root is found above `manifest_dir`.
pub(super) fn git_checkout_layout(manifest_dir: &Utf8Path) -> Option<GitLayout> {
    let checkout_root = manifest_dir
        .ancestors()
        .find(|dir| dir.join(".cargo-ok").exists() || dir.join(".git").exists())?;
    let relative = |dir: &Utf8Path| -> String {
        normalize_path_for_buck(
            dir.strip_prefix(checkout_root)
                .expect("ancestor of the manifest directory")
                .as_str(),
        )
    };

    let subdir = Some(relative(manifest_dir)).filter(|path| !path.is_empty());

    let workspace_manifest = if is_workspace_root(&manifest_dir.join("Cargo.toml")) {
        None
    } else {
        manifest_dir
            .ancestors()
            .skip(1)
            .take_while(|dir| dir.starts_with(checkout_root))
            .map(|dir| dir.join("Cargo.toml"))
            .find(|manifest| is_workspace_root(manifest))
            .map(|manifest| relative(&manifest))
    };

    Some(GitLayout {
        subdir,
        workspace_manifest,
    })
}

fn is_workspace_root(manifest: &Utf8Path) -> bool {
    std::fs::read_to_string(manifest)
        .ok()
        .and_then(|content| content.parse::<toml::Table>().ok())
        .is_some_and(|table| table.contains_key("workspace"))
}

/// Normalize a path for Buck by converting backslashes to forward slashes.
/// This normalization is critical on Windows, where paths use backslashes,
/// as Buck2 requires forward slashes in all generated BUCK files regardless of the host platform.
pub(super) fn normalize_path_for_buck(path: &str) -> String {
    path.replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_projection_preserves_types_and_local_overrides() {
        let workspace = toml::from_str::<toml::Value>(
            r#"authors = ["a", "b"]
readme = false
version = "2.0.0"
edition = "2024""#,
        )
        .unwrap();
        let member = toml::from_str::<toml::Value>(
            r#"version = "1.0.0"
edition.workspace = true
authors.workspace = true
readme.workspace = true"#,
        )
        .unwrap();
        let text = inherited_package(&member, &workspace).unwrap().unwrap();
        let parsed = text.parse::<toml::Table>().unwrap();
        let values = &parsed["workspace"]["package"];
        assert_eq!(values["authors"], workspace["authors"]);
        assert_eq!(values["readme"].as_bool(), Some(false));
        assert!(values.get("version").is_none());
        assert!(values.get("edition").is_none());
        assert!(inherited_package(&workspace, &workspace).unwrap().is_none());
    }

    fn write(path: &Utf8Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    /// A Cargo git checkout: `.cargo-ok` marker, workspace manifest at the root,
    /// member crate in `crates/foo`.
    fn checkout() -> (tempfile::TempDir, Utf8PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        write(&root.join(".cargo-ok"), "");
        write(
            &root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n[workspace.package]\nversion = \"1.2.3\"\n",
        );
        write(
            &root.join("crates/foo/Cargo.toml"),
            "[package]\nname = \"foo\"\nversion.workspace = true\n",
        );
        (dir, root)
    }

    #[test]
    fn test_git_layout_crate_in_subdirectory() {
        let (_dir, root) = checkout();
        let layout = git_checkout_layout(&root.join("crates/foo")).unwrap();
        assert_eq!(
            layout,
            GitLayout {
                subdir: Some("crates/foo".to_owned()),
                workspace_manifest: Some("Cargo.toml".to_owned()),
            }
        );
    }

    #[test]
    fn test_git_layout_crate_at_repository_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        write(&root.join(".cargo-ok"), "");
        write(&root.join("Cargo.toml"), "[package]\nname = \"bar\"\n");
        assert_eq!(git_checkout_layout(&root), Some(GitLayout::default()));
    }

    #[test]
    fn test_git_layout_crate_that_is_its_own_workspace() {
        let (_dir, root) = checkout();
        write(
            &root.join("crates/solo/Cargo.toml"),
            "[package]\nname = \"solo\"\n[workspace]\n",
        );
        let layout = git_checkout_layout(&root.join("crates/solo")).unwrap();
        assert_eq!(layout.subdir.as_deref(), Some("crates/solo"));
        assert_eq!(layout.workspace_manifest, None);
    }

    #[test]
    fn test_git_layout_without_checkout_marker() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        write(
            &root.join("crates/foo/Cargo.toml"),
            "[package]\nname = \"foo\"\n",
        );
        assert_eq!(git_checkout_layout(&root.join("crates/foo")), None);
    }

    #[test]
    fn test_vendor_ref_for_subdirectory_crate() {
        let vendor = vendor_ref_for_layout(Some(GitLayout {
            subdir: Some("crates/foo".to_owned()),
            workspace_manifest: Some("Cargo.toml".to_owned()),
        }));
        assert_eq!(
            vendor,
            VendorRef {
                label: ":vendor[crates/foo]".to_owned(),
                srcs: Srcs::Labels(Set::from([":vendor[crates/foo]".to_owned()])),
                root: "vendor/crates/foo".to_owned(),
                workspace_manifest: Some(":vendor[Cargo.toml]".to_owned()),
            }
        );
    }

    #[test]
    fn test_vendor_ref_default() {
        assert_eq!(
            vendor_ref_for_layout(None),
            VendorRef {
                label: ":vendor".to_owned(),
                srcs: Srcs::Labels(Set::from([":vendor".to_owned()])),
                root: "vendor".to_owned(),
                workspace_manifest: None,
            }
        );
    }
}
