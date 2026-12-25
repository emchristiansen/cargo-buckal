use std::{collections::BTreeSet as Set, vec};

use cargo_metadata::TargetKind;
use cargo_metadata::camino::{Utf8Path, Utf8PathBuf};
use cargo_util_schemas::core::{PackageIdSpec, SourceKind};
use itertools::Itertools;

use crate::platform_features::{EdgeRole, platform_list_mut};

use crate::{
    buck::{
        ExportFile, GENERATED_HEADER, Load, PACKAGE_MACRO_MARKER, PARTLY_GENERATED_HEADER,
        PackageMacro, Rule, RustRule,
    },
    buckal_error, buckal_note, buckal_warn,
    context::BuckalContext,
    resolve::{BuckalNode, BuckalTarget, NodeKind, is_lib_like},
    utils::{UnwrapOrExit, get_buck2_root, get_vendor_dir},
};

use super::includes::{
    IncludeGap, UnprovidedInclude, in_nested_package, repository_path, unprovided_includes,
};

use super::deps::{
    host_variant_name, test_host_variant_name, test_variant_name, wasm_variant_name,
};
use super::emit::{
    emit_buildscript_build, emit_buildscript_run, emit_cargo_manifest, emit_filegroup,
    emit_git_fetch, emit_http_archive, emit_rust_binary, emit_rust_library, emit_rust_test,
    emit_test_module, get_vendor_name, get_vendor_target, host_variant_build_target,
    normalize_path_for_buck, patch_with_buildscript, test_host_variant_build_target,
    test_variant_build_target, wasm_variant_build_target,
};

/// Buckifies a third-party dependency into a list of BUCK rules.
///
/// This includes generating rules for the library target, and if a build script is present, also generating rules for the build script and patching the library rule accordingly.
/// Whether `node` is a proc-macro package that no configured platform builds.
/// The prelude wraps a proc-macro library in a `rust_proc_macro_alias` that takes
/// an exec dependency on `_<name>` and does not carry `target_compatible_with`:
/// with `_<name>` incompatible everywhere, no execution platform resolves, and a
/// wildcard build fails analysis ("unspecified_exec") instead of skipping the
/// target. So none of its rules is emitted, and no rule gets an edge to it: only
/// a rule that is itself built nowhere could have one (Fable N20).
pub(super) fn is_proc_macro_built_nowhere(node: &BuckalNode, ctx: &BuckalContext) -> bool {
    is_proc_macro_without_main_rules(node, ctx) && node.platform_features.wasm_variants.is_empty()
}

/// Whether `node` is a proc-macro package that no configured platform builds in
/// the workspace's own resolution: none of its main rules is emitted, as for
/// [`is_proc_macro_built_nowhere`], though a native graph may build it as a
/// variant (`crate::native`), whose rules are emitted.
pub(super) fn is_proc_macro_without_main_rules(node: &BuckalNode, ctx: &BuckalContext) -> bool {
    !ctx.repo_config.feature_platforms.is_empty()
        && node.platform_features.is_empty()
        && !ctx.is_workspace_member(&node.package_id)
        && node
            .targets
            .iter()
            .any(|t| t.kind.contains(&TargetKind::ProcMacro))
}

pub fn buckify_dep_node(node: &BuckalNode, ctx: &BuckalContext) -> Vec<Rule> {
    let mut rules = buckify_dep_node_targets(node, ctx);
    rules.extend(third_party_package_macro(ctx));
    rules
}

/// The rules of a path package of the project that a standalone universe
/// generates into its own tree ([`crate::universe::Universe::path_package_dir`]),
/// from `rules`, the package's first-party rules: its sources are its owner's
/// `standalone-srcs` (each Rust rule's `srcs_filegroup`), so the package's own
/// `vendor` filegroup and `cargo_manifest` go, and its rules read the owner's
/// manifest through `standalone-manifest`. The file is written whole, so it takes
/// the third-party `[package_macro]` call. A build script, which runs in its
/// package directory, is refused.
pub(crate) fn vendored_path_package_rules(
    rules: Vec<Rule>,
    node: &BuckalNode,
    ctx: &BuckalContext,
) -> Vec<Rule> {
    let buck2_root = get_buck2_root().unwrap_or_exit_ctx("failed to get Buck2 root");
    let owner = node
        .manifest_path
        .parent()
        .and_then(|dir| dir.strip_prefix(&buck2_root).ok())
        .map(|dir| normalize_path_for_buck(dir.as_str()))
        .expect("a path package of the project lies below the Buck2 root");
    let manifest = format!("//{owner}:{}[", crate::universe::STANDALONE_MANIFEST);
    let mut vendored = Vec::new();
    for mut rule in rules {
        match &rule {
            Rule::FileGroup(group) if group.name == get_vendor_name() => continue,
            Rule::CargoManifest(_) => continue,
            Rule::BuildscriptRun(_) => {
                buckal_error!(format!(
                    "package `{}` (`{owner}`) has a build script; a standalone universe does not generate a path package with one",
                    node.name
                ));
                std::process::exit(1);
            }
            Rule::PackageMacro(_) => {
                vendored.extend(third_party_package_macro(ctx));
                continue;
            }
            _ => {}
        }
        if let Some(rust_rule) = rule.as_rust_rule_mut() {
            for flag in rust_rule.rustc_flags_mut() {
                *flag = flag.replace(":manifest[", &manifest);
            }
            // The manifest is the owner's, at its path in the owner's
            // repository-shaped sources. `CARGO_MANIFEST_DIR` keeps the plain
            // relative default, which the prelude resolves to the sources'
            // owning package: the owner's directory, as Cargo gives it.
            rust_rule.env_mut().insert(
                "CARGO_MANIFEST_PATH".to_owned(),
                format!(
                    "$(location //{owner}:{})/{}Cargo.toml",
                    crate::universe::STANDALONE_SRCS,
                    // The project's own root package's manifest is at the root
                    // of its sources.
                    if owner.is_empty() {
                        String::new()
                    } else {
                        format!("{owner}/")
                    }
                ),
            );
        }
        vendored.push(rule);
    }
    vendored
}

/// The `[package_macro]` call of a third-party package's BUCK file, when the
/// repository configures one there.
fn third_party_package_macro(ctx: &BuckalContext) -> Option<Rule> {
    let config = &ctx.repo_config.package_macro;
    config
        .third_party_call()
        .map(|kwargs| package_macro_rule(config, kwargs))
}

/// The `[package_macro]` call of `config` with `kwargs`, with its load.
fn package_macro_rule(
    config: &crate::config::PackageMacroConfig,
    kwargs: &std::collections::BTreeMap<String, crate::config::MacroArg>,
) -> Rule {
    Rule::PackageMacro(PackageMacro {
        bzl: config.bzl.clone(),
        function: config.function.clone(),
        kwargs: kwargs.clone(),
        load: true,
    })
}

/// [`buckify_dep_node`]'s rules for the package's targets.
fn buckify_dep_node_targets(node: &BuckalNode, ctx: &BuckalContext) -> Vec<Rule> {
    if is_proc_macro_built_nowhere(node, ctx) {
        return Vec::new();
    }
    // emit buck rules for lib target
    let mut buck_rules: Vec<Rule> = Vec::new();

    let manifest_dir = node.manifest_path.parent().unwrap().to_owned();
    let lib_target = node
        .targets
        .iter()
        .find(|t| t.kind.iter().any(is_lib_like))
        .expect("No library target found");

    // Generate rules to vendor the dependency source code
    let package_id_spec = PackageIdSpec::parse(&node.package_id.repr)
        .unwrap_or_exit_ctx("failed to parse package ID");

    match package_id_spec.kind().unwrap() {
        SourceKind::Registry => {
            let http_archive = emit_http_archive(node);
            buck_rules.push(Rule::HttpArchive(http_archive));
        }
        SourceKind::Path => {
            buckal_error!(
                "Local path ({}) is not supported for third-party packages.",
                package_id_spec.url().unwrap().path()
            );
            buckal_note!(
                "Please consider importing `{}` with registry or git source instead, or if it's a local package, move it to the workspace and it will be treated as a root package.",
                node.name
            );
            std::process::exit(1);
        }
        SourceKind::Git(_) => {
            let git_fetch = emit_git_fetch(node);
            buck_rules.push(Rule::GitFetch(git_fetch));
        }
        _ => {
            buckal_error!("Unsupported source type for package `{}`.", node.name);
            buckal_note!("Only registry and git sources are supported for third-party packages.");
            std::process::exit(1);
        }
    }

    let cargo_manifest = emit_cargo_manifest(node);
    buck_rules.push(Rule::CargoManifest(cargo_manifest));

    // A proc-macro only a native graph builds: its variants alone.
    if is_proc_macro_without_main_rules(node, ctx) {
        buck_rules.extend(wasm_variant_rules(
            node,
            lib_target,
            &node.name,
            &manifest_dir,
            ctx,
        ));
        apply_fixups(&mut buck_rules, node, ctx);
        return buck_rules;
    }

    let rust_library = emit_rust_library(node, lib_target, &manifest_dir, &node.name, ctx);

    buck_rules.push(Rule::RustLibrary(rust_library));

    // Check if the package has a build script
    let custom_build_target = node
        .targets
        .iter()
        .find(|t| t.kind.contains(&TargetKind::CustomBuild));

    if let Some(build_target) = custom_build_target {
        // Patch the rust_library rule to support build scripts
        for rule in &mut buck_rules {
            if let Some(rust_rule) = rule.as_rust_rule_mut() {
                patch_with_buildscript(rust_rule, build_target);
            }
        }

        // create the build script rule
        let buildscript_build = emit_buildscript_build(build_target, node, &manifest_dir, ctx);
        buck_rules.push(Rule::RustBinary(buildscript_build));

        // create the build script run rule
        let buildscript_run = emit_buildscript_run(node, build_target, ctx);
        buck_rules.push(Rule::BuildscriptRun(buildscript_run));
    }

    buck_rules.extend(host_variant_rules(
        node,
        lib_target,
        &node.name,
        &manifest_dir,
        ctx,
    ));
    buck_rules.extend(test_variant_rules(
        node,
        lib_target,
        &node.name,
        &manifest_dir,
        ctx,
    ));
    buck_rules.extend(test_host_variant_rules(
        node,
        lib_target,
        &node.name,
        &manifest_dir,
        ctx,
    ));
    buck_rules.extend(wasm_variant_rules(
        node,
        lib_target,
        &node.name,
        &manifest_dir,
        ctx,
    ));

    apply_fixups(&mut buck_rules, node, ctx);
    if ctx
        .repo_config
        .fixups
        .get(&node.name)
        .is_some_and(|fixup| !fixup.export_files.is_empty())
    {
        buckal_error!(
            "`[fixups.{}] export_files` is only supported for first-party packages",
            node.name
        );
        std::process::exit(1);
    }

    buck_rules
}

/// Buckifies workspace package into a list of BUCK rules, including rules for all targets (bin, lib, test) and handling build scripts if present.
pub fn buckify_root_node(node: &BuckalNode, ctx: &BuckalContext) -> Vec<Rule> {
    buckify_root_node_with_test_env(node, ctx, None)
}

pub(crate) fn buckify_root_node_with_test_env(
    node: &BuckalNode,
    ctx: &BuckalContext,
    declarations: Option<&[TestEnvDeclaration]>,
) -> Vec<Rule> {
    let mut rules = buckify_root_node_targets(node, ctx, declarations);
    if crate::buckify::actions::vendored_path_package_dir(&node.package_id, &ctx.workspace_root)
        .is_none()
    {
        // A universe target compiling another package's crate root: the prelude
        // would resolve a relative `CARGO_MANIFEST_DIR` inside that package's
        // sources, but Cargo gives this package's own directory.
        for rule in &mut rules {
            let has_filegroup = match &rule {
                Rule::RustLibrary(r) => r.srcs_filegroup.is_some(),
                Rule::RustBinary(r) => r.srcs_filegroup.is_some(),
                Rule::RustTest(r) => r.srcs_filegroup.is_some(),
                _ => false,
            };
            if has_filegroup && let Some(rust_rule) = rule.as_rust_rule_mut() {
                rust_rule.env_mut().insert(
                    "CARGO_MANIFEST_DIR".to_owned(),
                    format!("$(location {})", get_vendor_target()),
                );
            }
        }
    }
    rules.extend(standalone_owner_rules(node, ctx));
    rules.extend(first_party_package_macro(ctx));
    rules
}

/// The rules through which standalone universes compile first-party `node`'s
/// sources, when they do ([`BuckalContext::standalone_source_request`]): its
/// sources and its `mapped_srcs` fixup as one repository-shaped `rust_filegroup`
/// (`standalone-srcs`), the package's own layout kept so that `include_*!` and
/// `file!()` resolve as in the checkout, and an `alias` of its `cargo_manifest`
/// (`standalone-manifest`), visible to the requesting universes only.
fn standalone_owner_rules(node: &BuckalNode, ctx: &BuckalContext) -> Vec<Rule> {
    let Some(visibility) = ctx.standalone_source_request(node) else {
        return Vec::new();
    };
    let mapped_srcs = match ctx.repo_config.fixups.get(&node.name) {
        Some(fixup) => fixup_mapped_srcs(node, fixup).unwrap_or_else(|error| {
            buckal_error!(format!("{error:#}"));
            std::process::exit(1);
        }),
        None => Default::default(),
    };
    vec![
        Rule::RustFileGroup(crate::buck::RustFileGroup {
            name: crate::universe::STANDALONE_SRCS.to_owned(),
            srcs: crate::buck::Glob {
                include: std::collections::BTreeSet::from(["**/**".to_owned()]),
                ..Default::default()
            },
            mapped_srcs,
            visibility: visibility.clone(),
        }),
        Rule::Alias(crate::buck::Alias {
            name: crate::universe::STANDALONE_MANIFEST.to_owned(),
            actual: ":manifest".to_owned(),
            visibility: visibility.clone(),
        }),
    ]
}

/// The `[package_macro]` call of a first-party package's BUCK file, when the
/// repository configures one there.
fn first_party_package_macro(ctx: &BuckalContext) -> Option<Rule> {
    let config = &ctx.repo_config.package_macro;
    config
        .first_party_call()
        .map(|kwargs| package_macro_rule(config, kwargs))
}

/// [`buckify_root_node`]'s rules for the package's targets.
fn buckify_root_node_targets(
    node: &BuckalNode,
    ctx: &BuckalContext,
    declarations: Option<&[TestEnvDeclaration]>,
) -> Vec<Rule> {
    if is_proc_macro_built_nowhere(node, ctx) {
        return Vec::new();
    }
    // Cargo builds a binary only where its `required-features` are on; one that
    // neither the production nor the test resolution enables is not built at all.
    let production = node.platform_features.exec_resolution();
    let tests = node.platform_features.test_resolution();
    // Cargo builds the binaries and tests of workspace members only: of a path
    // dependency outside the workspace, only the library. An `emit_bins` fixup
    // asks for such a package's binaries as well.
    let member = ctx.is_workspace_member(&node.package_id);
    let emit_bins_fixup = ctx
        .repo_config
        .fixups
        .get(&node.name)
        .is_some_and(|fixup| fixup.emit_bins);
    let emit_bins = member || emit_bins_fixup;
    let bin_targets: Vec<_> = node
        .targets
        .iter()
        .filter(|t| emit_bins && t.kind.contains(&TargetKind::Bin))
        .filter(|t| {
            let per_platform = !ctx.repo_config.feature_platforms.is_empty();
            features_enable(&production, &t.required_features, per_platform)
                || features_enable(&tests, &t.required_features, per_platform)
        })
        .collect();

    let lib_targets: Vec<_> = node
        .targets
        .iter()
        .filter(|t| t.kind.iter().any(is_lib_like))
        .collect();

    // Like binaries, Cargo builds an integration test only where the tests'
    // resolution enables its `required-features`.
    let test_targets: Vec<_> = node
        .targets
        .iter()
        .filter(|t| member && t.kind.contains(&TargetKind::Test))
        .filter(|t| {
            let per_platform = !ctx.repo_config.feature_platforms.is_empty();
            features_enable(&tests, &t.required_features, per_platform)
        })
        .collect();

    let mut buck_rules: Vec<Rule> = Vec::new();

    let manifest_dir = node.manifest_path.parent().unwrap().to_owned();

    report_unprovided_includes(node, ctx);

    // Binaries and tests are compiled in their own context, which differs from the
    // library's when the library is host-only (a proc-macro with an integration test).
    let exec_node = BuckalNode {
        platform_features: node.platform_features.exec_resolution(),
        ..node.clone()
    };
    // Tests are compiled as Cargo compiles them for `cargo test`: with a separate
    // test resolution, in the test context.
    let test_node = BuckalNode {
        platform_features: node.platform_features.test_resolution(),
        ..node.clone()
    };
    // The library's inline unit tests are compiled in the library's own context: on
    // the host for a host-only library (a proc-macro), apart from its integration
    // tests on the target.
    let unit_test_node = BuckalNode {
        platform_features: node.platform_features.unit_test_resolution(),
        ..node.clone()
    };
    let has_test_variant = node.platform_features.test_variant.is_some();
    // Rules compiled in the test context: they use the package's own test variant.
    let mut test_context_rules: Set<String> = Set::new();

    // Pre-compute the library Buck target name for wiring binary → library deps.
    // In Cargo, every binary in a package implicitly depends on the package's library.
    // The name depends on every binary of the manifest, emitted or not: dependents'
    // labels (`deps::dep_label`) are named from the manifest alone.
    let lib_rule_name = |lib_target: &BuckalTarget| -> String {
        if node
            .targets
            .iter()
            .any(|b| b.kind.contains(&TargetKind::Bin) && b.name == lib_target.name)
        {
            format!("{}-lib", lib_target.name)
        } else {
            lib_target.name.to_owned()
        }
    };
    let lib_buck_name: Option<String> = lib_targets.first().map(|t| lib_rule_name(t));
    // The library as the package's binaries and tests link it: only a Rust library
    // (not a cdylib or staticlib alone) can be linked, and Cargo gives them no edge
    // to any other.
    let linked_lib_name: Option<String> = lib_targets
        .first()
        .filter(|t| {
            t.kind.iter().any(|k| {
                matches!(
                    k,
                    TargetKind::Lib | TargetKind::RLib | TargetKind::DyLib | TargetKind::ProcMacro
                )
            })
        })
        .and(lib_buck_name.clone());
    // The package's own library as its test-context rules (tests, test-only
    // binaries) use it: the test host variant of a host-only library (a
    // proc-macro, which the tests' compilations load on the host), else the test
    // variant, else the library.
    let test_context_lib = |lib_name: &str| -> String {
        let resolution = &node.platform_features;
        if resolution.host_context && resolution.test_host_variant.is_some() {
            test_host_variant_name(lib_name)
        } else if has_test_variant {
            test_variant_name(lib_name)
        } else {
            lib_name.to_owned()
        }
    };

    // emit filegroup rule for vendor
    let filegroup = emit_filegroup();
    buck_rules.push(Rule::FileGroup(filegroup));

    let cargo_manifest = emit_cargo_manifest(node);
    buck_rules.push(Rule::CargoManifest(cargo_manifest));

    // Cargo builds a binary that only the tests' resolution enables (or of a
    // package only the tests build) as its unit tests, and as an executable only
    // for its package's integration tests (for `CARGO_BIN_EXE_<name>`): without
    // one, there is no binary to emit.
    // An `emit_bins` fixup emits the executable anyway, for a package whose own
    // unit tests run its test-only binary (as a dev shell builds it for them).
    let integration_tests = !ctx.repo_config.ignore_tests && !test_targets.is_empty();
    let emitted_bins: Vec<&BuckalTarget> = bin_targets
        .iter()
        .copied()
        .filter(|t| {
            integration_tests
                || emit_bins_fixup
                || !node.platform_features.test_context && has_required_features(&exec_node, t)
        })
        .collect();

    // emit buck rules for bin targets
    for bin_target in &emitted_bins {
        let buckal_name = bin_target.name.to_owned();

        // A binary whose `required-features` only the tests' resolution enables is
        // built for the tests.
        let for_tests = !has_required_features(&exec_node, bin_target)
            && has_required_features(&test_node, bin_target);
        let bin_node = if for_tests { &test_node } else { &exec_node };
        let mut rust_binary =
            emit_rust_binary(bin_node, bin_target, &manifest_dir, &buckal_name, ctx);

        // Cargo allows `main.rs` to use items from `lib.rs` via the crate's own name by default.
        // The binary must always depend on the sibling library, even when names differ
        // (e.g., binary "my-crate" vs library "my_crate").
        if let Some(lib_name) = &linked_lib_name {
            let lib = if for_tests {
                test_context_lib(lib_name)
            } else {
                lib_name.clone()
            };
            rust_binary.deps_mut().insert(format!(":{lib}"));
        }
        if for_tests {
            test_context_rules.insert(buckal_name.clone());
        }

        buck_rules.push(Rule::RustBinary(rust_binary));
    }

    // emit buck rules for lib targets
    for lib_target in &lib_targets {
        let buckal_name = lib_rule_name(lib_target);

        let rust_library = emit_rust_library(node, lib_target, &manifest_dir, &buckal_name, ctx);

        buck_rules.push(Rule::RustLibrary(rust_library));

        if member && !ctx.repo_config.ignore_tests && lib_target.test {
            // If the library target has inline tests, emit a rust_test rule for it
            let mut rust_test =
                emit_rust_test(&unit_test_node, lib_target, &manifest_dir, "unittest", ctx);
            // rustc puts `proc_macro` in the extern prelude only of a crate compiled
            // as a proc-macro; Cargo passes it to a proc-macro's test harness as well.
            if lib_target.kind.contains(&TargetKind::ProcMacro) {
                rust_test.rustc_flags.push("--extern=proc_macro".to_owned());
            }
            // A dev-dependency of the package on itself: Cargo links the library,
            // as the tests build it, into these unit tests under its crate name.
            if let Some(on) = unit_test_node
                .platform_features
                .platforms_with_dep(&node.package_id, EdgeRole::Dev)
                .filter(|on| !on.is_empty())
            {
                let lib = format!(":{}", test_context_lib(&buckal_name));
                if on == unit_test_node.platform_features.platforms() {
                    rust_test.deps_mut().insert(lib);
                } else {
                    for platform in on {
                        platform_list_mut(&mut rust_test.platform, platform, "deps")
                            .insert(lib.clone());
                    }
                }
            }
            test_context_rules.insert("unittest".to_owned());

            // `unit_test_variants`: the same unit tests under further names, each
            // its own process with its own per-test fixups.
            let variants = ctx
                .repo_config
                .fixups
                .get(&node.name)
                .map(|fixup| fixup.unit_test_variants.clone())
                .unwrap_or_default();
            for variant in variants {
                let mut variant_test = rust_test.clone();
                variant_test.name = unit_test_variant_name(&variant);
                test_context_rules.insert(variant_test.name.clone());
                buck_rules.push(Rule::RustTest(variant_test));
            }

            buck_rules.push(Rule::RustTest(rust_test));
        }
    }

    // Emit buck rules for integration tests.
    // NOTE: Dev deps are emitted only on these rust_test targets (via
    // dep_kind_matches). This scoping means dev-dependency cycles could
    // theoretically produce acyclic Buck2 graphs. The current policy is to
    // reject them at DAG construction time — see resolve.rs from_metadata()
    // Pass 2. Update that code if relaxing the restriction.
    if !ctx.repo_config.ignore_tests {
        for test_target in &test_targets {
            let buckal_name = test_target.name.to_owned();

            let mut rust_test =
                emit_rust_test(&test_node, test_target, &manifest_dir, &buckal_name, ctx);
            test_context_rules.insert(buckal_name.clone());

            // Cargo gives integration tests `CARGO_BIN_EXE_<name>` for every binary of the
            // package, named after the binary (hyphens kept). The Buck2 fork's prelude is
            // the single writer of that environment (compile time and run time); this
            // only names the binaries.
            for bin_target in &emitted_bins {
                rust_test
                    .cargo_bin_exes
                    .insert(bin_target.name.clone(), format!(":{}", bin_target.name));
            }

            // Integration tests may use the package's library under its crate name
            // (as the tests need it).
            if let Some(lib_name) = &linked_lib_name {
                let lib = test_context_lib(lib_name);
                rust_test.deps_mut().insert(format!(":{lib}"));
            }

            buck_rules.push(Rule::RustTest(rust_test));
        }
    }

    // Cargo also runs the unit tests of each binary target whose `test` is on (the
    // default) and whose `required-features` the tests' resolution enables: a test
    // harness over the binary's crate root, compiled in the test context (like the
    // library's), with the dev-dependencies and the package's library. Cargo gives
    // it `CARGO_BIN_NAME` but no `CARGO_BIN_EXE_*` (only integration tests and
    // benches get those). Like the library's unit tests, only a workspace member's:
    // the binaries an `emit_bins` fixup adds to a path package outside the workspace
    // are executables only, as Cargo tests no such package.
    if member && !ctx.repo_config.ignore_tests {
        let per_platform = !ctx.repo_config.feature_platforms.is_empty();
        for bin_target in bin_targets
            .iter()
            .filter(|b| b.test && features_enable(&tests, &b.required_features, per_platform))
        {
            let buckal_name = bin_unittest_name(&bin_target.name);
            if buck_rules
                .iter()
                .any(|rule| rule.name() == Some(buckal_name.as_str()))
            {
                buckal_error!(
                    "`{}`: the unit tests of binary `{}` would be the rule `{buckal_name}`, which the package already has",
                    node.name,
                    bin_target.name
                );
                std::process::exit(1);
            }
            let mut rust_test =
                emit_rust_test(&test_node, bin_target, &manifest_dir, &buckal_name, ctx);
            // Cargo sets `CARGO_BIN_NAME` for every compilation of a binary target,
            // its unit tests included; the rule's name is not the binary's.
            rust_test
                .env
                .insert("CARGO_BIN_NAME".to_owned(), bin_target.name.clone());
            if let Some(lib_name) = &linked_lib_name {
                let lib = test_context_lib(lib_name);
                rust_test.deps_mut().insert(format!(":{lib}"));
            }
            test_context_rules.insert(buckal_name);
            buck_rules.push(Rule::RustTest(rust_test));
        }
    }

    // Check if the package has a build script
    let custom_build_target = node
        .targets
        .iter()
        .find(|t| t.kind.contains(&TargetKind::CustomBuild));

    if let Some(build_target) = custom_build_target {
        // Patch the rust_library and rust_binary rules to support build scripts; rules
        // in the test context use the test variant's, whose features are the tests'.
        let test_build = test_variant_build_target(build_target);
        // A host-only library's unit tests are a host compilation of the tests: they
        // use the test host variant's build script where there is one.
        let unit_test_build = (node.platform_features.host_context
            && node.platform_features.test_host_variant.is_some())
        .then(|| test_host_variant_build_target(build_target));
        for rule in &mut buck_rules {
            let for_tests = has_test_variant
                && rule
                    .name()
                    .is_some_and(|name| test_context_rules.contains(name));
            let unit_test_host = unit_test_build
                .as_ref()
                .filter(|_| rule.name().is_some_and(is_unit_test_rule));
            if let Some(rust_rule) = rule.as_rust_rule_mut() {
                if let Some(build) = unit_test_host {
                    patch_with_buildscript(rust_rule, build);
                } else if for_tests {
                    patch_with_buildscript(rust_rule, &test_build);
                } else {
                    patch_with_buildscript(rust_rule, build_target);
                }
            }
        }

        // create the build script rule
        let buildscript_build = emit_buildscript_build(build_target, node, &manifest_dir, ctx);
        buck_rules.push(Rule::RustBinary(buildscript_build));

        // create the build script run rule
        let buildscript_run = emit_buildscript_run(node, build_target, ctx);
        buck_rules.push(Rule::BuildscriptRun(buildscript_run));
    }

    if let (Some(lib_target), Some(lib_name)) = (lib_targets.first(), &lib_buck_name) {
        buck_rules.extend(host_variant_rules(
            node,
            lib_target,
            lib_name,
            &manifest_dir,
            ctx,
        ));
        buck_rules.extend(test_variant_rules(
            node,
            lib_target,
            lib_name,
            &manifest_dir,
            ctx,
        ));
        buck_rules.extend(test_host_variant_rules(
            node,
            lib_target,
            lib_name,
            &manifest_dir,
            ctx,
        ));
        buck_rules.extend(wasm_variant_rules(
            node,
            lib_target,
            lib_name,
            &manifest_dir,
            ctx,
        ));
        buck_rules.extend(wasm_test_rules(
            node,
            lib_target,
            lib_name,
            &manifest_dir,
            ctx,
        ));
    }

    apply_fixups(&mut buck_rules, node, ctx);
    if let Err(error) = apply_declared_test_env(&mut buck_rules, node, ctx, declarations) {
        buckal_error!("{:#}", error);
        std::process::exit(1);
    }
    match fixup_export_files(node, &buck_rules, ctx) {
        Ok(exports) => buck_rules.extend(exports.into_iter().map(Rule::ExportFile)),
        Err(error) => {
            buckal_error!("{:#}", error);
            std::process::exit(1);
        }
    }
    if ctx.repo_config.workspace_manifests {
        export_manifest_to_workspace_root(node, &mut buck_rules, ctx);
    }

    buck_rules
}

/// The name under which a first-party package exports its `Cargo.toml` for the
/// workspace-root `workspace_manifests` filegroup.
pub(super) const MANIFEST_EXPORT: &str = "Cargo.toml";

/// The visibility pattern of the workspace-root package.
pub(super) fn workspace_root_package(ctx: &BuckalContext) -> String {
    let root = get_buck2_root().unwrap_or_exit_ctx("failed to get Buck2 root");
    let package = ctx
        .workspace_root
        .strip_prefix(&root)
        .unwrap_or_exit_ctx("the workspace root is outside the Buck2 project");
    format!("//{package}:")
}

/// Export `node`'s `Cargo.toml` to the workspace-root package (for
/// `workspace_manifests`), unless the package is the root package itself, widening
/// an `export_files` export of it if there is one.
fn export_manifest_to_workspace_root(
    node: &BuckalNode,
    rules: &mut Vec<Rule>,
    ctx: &BuckalContext,
) {
    if node.manifest_path.parent() == Some(ctx.workspace_root.as_path()) {
        return;
    }
    let root_package = workspace_root_package(ctx);
    let existing = rules.iter_mut().find_map(|rule| match rule {
        Rule::ExportFile(export) if export.name == MANIFEST_EXPORT => Some(export),
        _ => None,
    });
    match existing {
        Some(export) => {
            if !export.visibility.contains("PUBLIC") {
                export.visibility.insert(root_package);
            }
        }
        None => rules.push(Rule::ExportFile(ExportFile {
            name: MANIFEST_EXPORT.to_owned(),
            src: "Cargo.toml".to_owned(),
            mode: Some("reference".to_owned()),
            labels: Default::default(),
            visibility: Set::from([root_package]),
        })),
    }
}

/// The `export_file` rules of `[fixups.<package>] export_files` for a first-party
/// package, refusing a path that is not an existing file of the package itself or
/// whose rule name another rule of the package already has.
fn fixup_export_files(
    node: &BuckalNode,
    rules: &[Rule],
    ctx: &BuckalContext,
) -> anyhow::Result<Vec<ExportFile>> {
    use cargo_metadata::camino::{Utf8Component, Utf8Path};

    let Some(fixup) = ctx.repo_config.fixups.get(&node.name) else {
        return Ok(Vec::new());
    };
    let package_dir = node.manifest_path.parent().expect("manifest has a parent");
    let mut taken: Set<&str> = rules.iter().filter_map(Rule::name).collect();
    if ctx.workspace_inherit && node.manifest_path == ctx.workspace_root.join("Cargo.toml") {
        // The workspace manifest's own `export_file`, added to this package's BUCK.
        taken.insert("workspace");
    }
    let package = &node.name;
    fixup
        .export_files
        .iter()
        .map(|entry| {
            let path = entry.path();
            let relative = Utf8Path::new(path);
            let plain = !path.is_empty()
                && relative
                    .components()
                    .all(|c| matches!(c, Utf8Component::Normal(_)));
            if !plain {
                anyhow::bail!(
                    "`[fixups.{package}] export_files`: `{path}` is not a relative path inside the package (no `.`, `..` or leading `/`)"
                );
            }
            let file = package_dir.join(relative);
            if !file.is_file() {
                anyhow::bail!(
                    "`[fixups.{package}] export_files`: `{path}` is not an existing file of the package (`{file}`)"
                );
            }
            if let Some(nested) = relative
                .ancestors()
                .skip(1)
                .filter(|dir| !dir.as_str().is_empty())
                .find(|dir| package_dir.join(dir).join("BUCK").exists())
            {
                anyhow::bail!(
                    "`[fixups.{package}] export_files`: `{path}` is inside the nested Buck package `{nested}`"
                );
            }
            if !taken.insert(path) {
                anyhow::bail!(
                    "`[fixups.{package}] export_files`: `{path}` is listed twice or is already the name of a rule in the package's BUCK file"
                );
            }
            Ok(ExportFile {
                name: path.to_owned(),
                src: path.to_owned(),
                mode: Some("reference".to_owned()),
                labels: Set::from([crate::buck::EXPORT_FILES_LABEL.to_owned()]),
                visibility: entry.visibility(),
            })
        })
        .collect()
}

/// The rules of `node`'s host variant, if it has one: its library `<lib_name>-host`
/// and, with a build script, `build-script-host-build`/`build-script-host-run`,
/// compiled with Cargo's host-context resolution. Host-context rules of other
/// packages (build scripts, proc-macros and what they use) depend on it instead of
/// the target-context library.
fn host_variant_rules(
    node: &BuckalNode,
    lib_target: &BuckalTarget,
    lib_name: &str,
    manifest_dir: &Utf8PathBuf,
    ctx: &BuckalContext,
) -> Vec<Rule> {
    let Some(resolution) = node.platform_features.host_variant_resolution() else {
        return Vec::new();
    };
    let host_node = BuckalNode {
        platform_features: resolution,
        ..node.clone()
    };
    let mut rules = vec![Rule::RustLibrary(emit_rust_library(
        &host_node,
        lib_target,
        manifest_dir,
        &host_variant_name(lib_name),
        ctx,
    ))];
    let custom_build_target = node
        .targets
        .iter()
        .find(|t| t.kind.contains(&TargetKind::CustomBuild));
    if let Some(build_target) = custom_build_target {
        let host_build = host_variant_build_target(build_target);
        for rule in &mut rules {
            if let Some(rust_rule) = rule.as_rust_rule_mut() {
                patch_with_buildscript(rust_rule, &host_build);
            }
        }
        rules.push(Rule::RustBinary(emit_buildscript_build(
            &host_build,
            &host_node,
            manifest_dir,
            ctx,
        )));
        rules.push(Rule::BuildscriptRun(emit_buildscript_run(
            &host_node,
            &host_build,
            ctx,
        )));
    }
    rules
}

/// Whether `target`'s `required-features` are on in `node`'s resolution (on some
/// platform; always without per-platform resolution).
fn has_required_features(node: &BuckalNode, target: &BuckalTarget) -> bool {
    features_enable(&node.platform_features, &target.required_features, false)
}

/// The `rust_test` rule of a binary target's unit tests: `<bin>-unittest`.
pub(super) fn bin_unittest_name(bin: &str) -> String {
    format!("{bin}-unittest")
}

/// Whether `required` features are all on in `resolution` (on some platform).
/// Without per-platform data they are taken to be, unless `per_platform`
/// resolution is configured: then Cargo builds nothing of the package.
fn features_enable(
    resolution: &crate::platform_features::PlatformResolution,
    required: &[String],
    per_platform: bool,
) -> bool {
    required.is_empty()
        || resolution.features.is_empty() && !per_platform
        || resolution
            .features
            .values()
            .any(|on| required.iter().all(|f| on.contains(f)))
}

/// The rules of `node`'s test variant, if it has one: its library `<lib_name>-test`
/// and, with a build script, `build-script-test-build`/`build-script-test-run`,
/// compiled with the tests' resolution. Test-context rules of the package and of
/// other packages depend on it instead of the library.
fn test_variant_rules(
    node: &BuckalNode,
    lib_target: &BuckalTarget,
    lib_name: &str,
    manifest_dir: &Utf8PathBuf,
    ctx: &BuckalContext,
) -> Vec<Rule> {
    let Some(resolution) = node.platform_features.test_variant_resolution() else {
        return Vec::new();
    };
    variant_rules(
        node,
        resolution,
        lib_target,
        &test_variant_name(lib_name),
        &test_variant_build_target,
        manifest_dir,
        ctx,
    )
}

/// The rules of `node`'s test host variant, if it has one: its library
/// `<lib_name>-test-host` and, with a build script,
/// `build-script-test-host-build`/`build-script-test-host-run`, compiled with the
/// tests' host-context resolution. The tests' build scripts and proc-macros (and
/// what those use) depend on it.
fn test_host_variant_rules(
    node: &BuckalNode,
    lib_target: &BuckalTarget,
    lib_name: &str,
    manifest_dir: &Utf8PathBuf,
    ctx: &BuckalContext,
) -> Vec<Rule> {
    let Some(resolution) = node.platform_features.test_host_variant_resolution() else {
        return Vec::new();
    };
    variant_rules(
        node,
        resolution,
        lib_target,
        &test_host_variant_name(lib_name),
        &test_host_variant_build_target,
        manifest_dir,
        ctx,
    )
}

/// The rules of `node`'s wasm variant, if a `[wasm]` module's own graph compiles
/// it: `<lib_name>-wasm` (and its build script rules) with that graph's
/// resolution and the module's profile flags, for the wasm32 platform only. The
/// module itself also gets `configured_alias(name = "lib-wasm-wasm32")`, configured
/// for `[wasm] platform`, whose `[cdylib]` is the module.
fn wasm_variant_rules(
    node: &BuckalNode,
    lib_target: &BuckalTarget,
    lib_name: &str,
    manifest_dir: &Utf8PathBuf,
    ctx: &BuckalContext,
) -> Vec<Rule> {
    use crate::platform_features::{Edges, PlatformResolution};
    let mut rules = Vec::new();
    for (module, wasm) in &node.platform_features.wasm_variants {
        let on = |set: &Set<String>| {
            std::collections::BTreeMap::from([(wasm.platform.clone(), set.clone())])
        };
        let resolution = PlatformResolution {
            features: on(&wasm.features),
            deps: Edges {
                normal: on(&wasm.normal),
                build: if wasm.build.is_empty() {
                    Default::default()
                } else {
                    on(&wasm.build)
                },
                dev: Default::default(),
            },
            host_variant_deps: node.platform_features.host_variant_deps.clone(),
            wasm_rules: Some(module.clone()),
            ..Default::default()
        };
        let name = wasm_variant_name(lib_name, module);
        let bin_node = BuckalNode {
            platform_features: resolution.clone(),
            ..node.clone()
        };
        let mut variant = variant_rules(
            node,
            resolution,
            lib_target,
            &name,
            &|target| wasm_variant_build_target(target, module),
            manifest_dir,
            ctx,
        );
        if let Some(Rule::RustLibrary(library)) = variant.first_mut() {
            library.rustc_flags.extend(wasm.rustc_flags.iter().cloned());
        }
        if crate::native::native_package(module).is_some() {
            // A native module (`[native]`): the package's binary `bin` compiled with
            // this graph's dependencies, its own library as this variant, its build
            // script's variant, and the profile's flags with the link-time ones. The
            // default target platform builds it; it needs no alias.
            if wasm.root
                && let Some(bin) = &wasm.bin
                && let Some(bin_target) = node
                    .targets
                    .iter()
                    .find(|t| t.name == bin.name && t.kind.contains(&TargetKind::Bin))
            {
                let binary_name = wasm_variant_name(&bin.name, module);
                let mut binary =
                    emit_rust_binary(&bin_node, bin_target, manifest_dir, &binary_name, ctx);
                if let Some(build_target) = node
                    .targets
                    .iter()
                    .find(|t| t.kind.contains(&TargetKind::CustomBuild))
                {
                    patch_with_buildscript(
                        &mut binary,
                        &wasm_variant_build_target(build_target, module),
                    );
                }
                binary.rustc_flags.extend(bin.rustc_flags.iter().cloned());
                binary.deps_mut().insert(format!(":{name}"));
                variant.push(Rule::RustBinary(binary));
            }
        } else if wasm.root
            && let Some(platform) = &ctx.repo_config.wasm.platform
            && let Some(bin) = &wasm.bin
        {
            // The module is the package's binary `bin`, compiled for wasm32 with
            // this graph's dependencies, its own library as this variant, and the
            // profile's flags with the link-time ones.
            if let Some(bin_target) = node
                .targets
                .iter()
                .find(|t| t.name == bin.name && t.kind.contains(&TargetKind::Bin))
            {
                let binary_name = wasm_variant_name(&bin.name, module);
                let mut binary =
                    emit_rust_binary(&bin_node, bin_target, manifest_dir, &binary_name, ctx);
                binary.rustc_flags.extend(bin.rustc_flags.iter().cloned());
                binary.deps_mut().insert(format!(":{name}"));
                variant.push(Rule::RustBinary(binary));
                variant.push(Rule::ConfiguredAlias(crate::buck::ConfiguredAlias {
                    name: crate::wasm::bin_module_alias(module),
                    actual: format!(":{binary_name}"),
                    platform: platform.clone(),
                    visibility: Set::from(["PUBLIC".to_owned()]),
                }));
            }
        } else if wasm.root
            && let Some(platform) = &ctx.repo_config.wasm.platform
        {
            let alias = crate::wasm::module_alias(module);
            variant.push(Rule::ConfiguredAlias(crate::buck::ConfiguredAlias {
                name: alias.clone(),
                actual: format!(":{name}"),
                platform: platform.clone(),
                visibility: Set::from(["PUBLIC".to_owned()]),
            }));
            // The module's SHA-256 witness, where a test-env declaration names it or
            // `[wasm] witnessed` lists it.
            let witnessed = ctx.repo_config.wasm.witnessed.contains(module)
                || ctx.wasm_sha256_modules.contains(module);
            if witnessed {
                variant.push(Rule::WasmSha256(crate::buck::WasmSha256 {
                    name: format!("{alias}{}", crate::wasm::SHA256_SUFFIX),
                    src: format!(":{alias}[cdylib]"),
                    visibility: Set::from(["PUBLIC".to_owned()]),
                }));
            }
        }
        rules.extend(variant);
    }
    rules
}

/// The rules of `node`'s `wasm-test` graphs (`[wasm] test_packages`), for each: the
/// test-mode module `wasm-test-module[.<variant>]`, a `rust_binary` compiling the
/// library's crate root with `--test` and the test unit's features, profile flags
/// and dependencies (each library as that graph's `-wasm-<key>` variant, the
/// package's own where Cargo links it in), for wasm32 only; its `configured_alias`
/// `wasm-test-module-wasm32[.<variant>]` for `[wasm] platform`; and the browser test
/// `wasm_browser_test(name = "unittest-browser[.<variant>]")` running it. A
/// `rust_binary`, not a `rust_test`: nothing can run the module natively.
fn wasm_test_rules(
    node: &BuckalNode,
    lib_target: &BuckalTarget,
    lib_name: &str,
    manifest_dir: &Utf8PathBuf,
    ctx: &BuckalContext,
) -> Vec<Rule> {
    use crate::platform_features::{Edges, PlatformResolution};
    use crate::wasm::{
        BROWSER_TEST, INTEGRATION_BROWSER_TEST, TEST_MODULE, TEST_MODULE_ALIAS,
        integration_rule_name, integration_test_key, test_key, test_rule_name,
    };
    let mut rules = Vec::new();
    let Some(platform) = &ctx.repo_config.wasm.platform else {
        return rules;
    };
    let default_key = test_key(&node.name, None);
    for (key, test) in &node.platform_features.wasm_tests {
        // An integration-test target's graph is keyed within its `wasm-test` graph's.
        let graph_key = match &test.integration {
            None => key.as_str(),
            Some(target) => key
                .strip_suffix(integration_test_key("", target).as_str())
                .unwrap_or(key),
        };
        let variant = if graph_key == default_key {
            None
        } else {
            graph_key.strip_prefix(&format!("{default_key}__"))
        };
        // The target whose sources the module compiles: the library, or the
        // integration-test target.
        let source_target = match &test.integration {
            None => lib_target,
            Some(name) => {
                let Some(target) = node
                    .targets
                    .iter()
                    .find(|t| t.name == *name && t.kind.contains(&TargetKind::Test))
                else {
                    buckal_error!(format!(
                        "`{}`: the `wasm-test` integration test `{name}` is no integration-test target",
                        node.name
                    ));
                    std::process::exit(1);
                };
                target
            }
        };
        // The graph whose library variants the module's dependencies use.
        let variants_key = test.variants_key.as_deref().unwrap_or(key.as_str());
        let rule_name = |base: &str| match &test.integration {
            None => test_rule_name(base, variant),
            Some(name) => integration_rule_name(name, base, variant),
        };
        let on = |set: &Set<String>| {
            std::collections::BTreeMap::from([(test.platform.clone(), set.clone())])
        };
        let mut deps = test.deps.clone();
        // Cargo links the package's own library (as the graph builds it) into its
        // unit tests where a dev-dependency cycle needs it.
        let self_linked = deps.remove(&node.package_id.repr);
        let resolution = PlatformResolution {
            features: on(&test.features),
            deps: Edges {
                dev: on(&deps),
                ..Default::default()
            },
            host_variant_deps: node.platform_features.host_variant_deps.clone(),
            wasm_rules: Some(variants_key.to_owned()),
            ..Default::default()
        };
        let test_node = BuckalNode {
            platform_features: resolution,
            ..node.clone()
        };
        let module = rule_name(TEST_MODULE);
        let mut binary = emit_test_module(&test_node, source_target, manifest_dir, &module, ctx);
        binary.rustc_flags.extend(test.rustc_flags.iter().cloned());
        binary.rustc_flags.push("--test".to_owned());
        if self_linked {
            binary
                .deps
                .insert(format!(":{}", wasm_variant_name(lib_name, variants_key)));
        }
        let alias = rule_name(TEST_MODULE_ALIAS);
        rules.push(Rule::RustBinary(binary));
        rules.push(Rule::ConfiguredAlias(crate::buck::ConfiguredAlias {
            name: alias.clone(),
            actual: format!(":{module}"),
            platform: platform.clone(),
            visibility: Set::from(["PUBLIC".to_owned()]),
        }));
        rules.push(Rule::WasmBrowserTest(crate::buck::WasmBrowserTest {
            name: match &test.integration {
                None => test_rule_name(BROWSER_TEST, variant),
                Some(name) => integration_rule_name(name, INTEGRATION_BROWSER_TEST, variant),
            },
            wasm: format!(":{alias}"),
            tests: test.tests.clone(),
            labels: test.labels.clone(),
        }));
    }
    rules
}

#[derive(serde::Deserialize, serde::Serialize)]
pub(crate) struct TestEnvDeclaration {
    reader: String,
    variables: std::collections::BTreeMap<String, crate::wasm::TestEnvValue>,
}

/// Collect a package's own declarations, those of direct normal and dev dependencies,
/// and those reachable from the direct dependencies by normal edges.
pub(crate) fn test_env_declarations(
    node: &BuckalNode,
    ctx: &BuckalContext,
) -> Vec<TestEnvDeclaration> {
    if ctx.declared_test_env.is_empty() {
        return Vec::new();
    }
    let mut reached = std::collections::BTreeSet::from([node.package_id.clone()]);
    let mut pending: Vec<&cargo_metadata::PackageId> = Vec::new();
    for (dep, dep_node) in ctx.resolve.deps_of(&node.package_id) {
        if dep.dep_kinds.iter().any(|k| {
            matches!(
                k.kind,
                cargo_metadata::DependencyKind::Normal
                    | cargo_metadata::DependencyKind::Development
            )
        }) && reached.insert(dep_node.package_id.clone())
        {
            pending.push(&dep_node.package_id);
        }
    }
    // Dev edges kept for the tests only (closing a package cycle).
    if let Some(&idx) = ctx.resolve.index_map.get(&node.package_id) {
        for (dep_idx, _) in ctx.resolve.test_only_edges.get(&idx).into_iter().flatten() {
            let dep_node = &ctx.resolve.dag[*dep_idx];
            if reached.insert(dep_node.package_id.clone()) {
                pending.push(&dep_node.package_id);
            }
        }
    }
    while let Some(id) = pending.pop() {
        for (dep, dep_node) in ctx.resolve.deps_of(id) {
            if dep
                .dep_kinds
                .iter()
                .any(|k| matches!(k.kind, cargo_metadata::DependencyKind::Normal))
                && reached.insert(dep_node.package_id.clone())
            {
                pending.push(&dep_node.package_id);
            }
        }
    }
    reached
        .into_iter()
        .filter_map(|id| {
            let variables = ctx.declared_test_env.get(&id)?.clone();
            let reader = ctx
                .resolve
                .get(&id)
                .map_or(id.repr, |node| node.name.clone());
            Some(TestEnvDeclaration { reader, variables })
        })
        .collect()
}

/// Give every Rust test the WASM variables its dependencies declare.
/// Conflicting declarations, missing WASM modules, and existing bindings are errors.
fn apply_declared_test_env(
    rules: &mut [Rule],
    node: &BuckalNode,
    ctx: &BuckalContext,
    declarations: Option<&[TestEnvDeclaration]>,
) -> anyhow::Result<()> {
    if !rules.iter().any(|r| matches!(r, Rule::RustTest(_))) {
        return Ok(());
    }
    let collected;
    let declarations = match declarations {
        Some(declarations) => declarations,
        None => {
            collected = test_env_declarations(node, ctx);
            &collected
        }
    };
    let tested = &node.name;
    let mut values: std::collections::BTreeMap<String, (String, String)> = Default::default();
    for TestEnvDeclaration { reader, variables } in declarations {
        for (variable, declared_value) in variables {
            let where_ = format!("`{tested}`: `{variable}`, declared by `{reader}`");
            let module = &declared_value.module;
            let Some(dir) = ctx.wasm_modules.get(module) else {
                let named = match module.split_once('.') {
                    None => format!("`{module}`"),
                    Some((package, variant)) => format!("`{package}` variant `{variant}`"),
                };
                anyhow::bail!("{where_}, names {named}, which `[wasm] packages` does not build");
            };
            let alias = crate::wasm::module_alias(module);
            let value = if declared_value.sha256 {
                format!("$(location //{dir}:{alias}{})", crate::wasm::SHA256_SUFFIX)
            } else {
                format!("$(location //{dir}:{alias}[cdylib])")
            };
            match values.get(variable) {
                Some((other, by)) if *other != value => {
                    anyhow::bail!("{where_} and by `{by}` with different modules")
                }
                Some(_) => {}
                None => {
                    values.insert(variable.clone(), (value, reader.clone()));
                }
            }
        }
    }
    for rule in rules {
        let Rule::RustTest(test) = rule else {
            continue;
        };
        for (variable, (value, reader)) in &values {
            if test.run_env.contains_key(variable) {
                anyhow::bail!(
                    "`{tested}` test `{}`: `{variable}`, declared by `{reader}`, is already in its `run_env`",
                    test.name
                );
            }
            test.run_env.insert(variable.clone(), value.clone());
        }
    }
    Ok(())
}

/// A variant `name` of `node`'s library compiled with `resolution`, with its own
/// build script rules (`build_target_of` the package's) if it has a build script.
fn variant_rules(
    node: &BuckalNode,
    resolution: crate::platform_features::PlatformResolution,
    lib_target: &BuckalTarget,
    name: &str,
    build_target_of: &dyn Fn(&BuckalTarget) -> BuckalTarget,
    manifest_dir: &Utf8PathBuf,
    ctx: &BuckalContext,
) -> Vec<Rule> {
    let variant_node = BuckalNode {
        platform_features: resolution,
        ..node.clone()
    };
    let mut rules = vec![Rule::RustLibrary(emit_rust_library(
        &variant_node,
        lib_target,
        manifest_dir,
        name,
        ctx,
    ))];
    let custom_build_target = node
        .targets
        .iter()
        .find(|t| t.kind.contains(&TargetKind::CustomBuild));
    if let Some(build_target) = custom_build_target {
        let variant_build = build_target_of(build_target);
        for rule in &mut rules {
            if let Some(rust_rule) = rule.as_rust_rule_mut() {
                patch_with_buildscript(rust_rule, &variant_build);
            }
        }
        rules.push(Rule::RustBinary(emit_buildscript_build(
            &variant_build,
            &variant_node,
            manifest_dir,
            ctx,
        )));
        rules.push(Rule::BuildscriptRun(emit_buildscript_run(
            &variant_node,
            &variant_build,
            ctx,
        )));
    }
    rules
}

/// Add the repository's `[fixups.<package>]` configuration to the package's rules.
fn apply_fixups(rules: &mut [Rule], node: &BuckalNode, ctx: &BuckalContext) {
    let Some(fixup) = ctx.repo_config.fixups.get(&node.name) else {
        return;
    };
    let mapped = fixup_mapped_srcs(node, fixup).unwrap_or_else(|error| {
        buckal_error!("{:#}", error);
        std::process::exit(1);
    });
    // A per-test fixup that names no test would silently not apply (with tests
    // generated at all).
    let tests: Set<&str> = rules
        .iter()
        .filter_map(|rule| match rule {
            Rule::RustTest(r) => Some(r.name.as_str()),
            _ => None,
        })
        .collect();
    if let Some(unknown) = fixup
        .tests
        .keys()
        .find(|name| !ctx.repo_config.ignore_tests && !tests.contains(name.as_str()))
    {
        buckal_error!(
            "`[fixups.{}.tests.{unknown}]` names no test of the package (its tests: {})",
            node.name,
            tests.iter().join(", ")
        );
        std::process::exit(1);
    }
    for (test, t) in &fixup.tests {
        for key in &t.unset_run_env {
            let why = if !fixup.test_run_env.contains_key(key) {
                "the package's `test_run_env` does not set it"
            } else if t.run_env.contains_key(key) {
                "this test's `run_env` sets it"
            } else {
                continue;
            };
            buckal_error!(
                "`[fixups.{}.tests.{test}] unset_run_env`: `{key}`: {why}",
                node.name
            );
            std::process::exit(1);
        }
        for label in &t.unset_labels {
            let why = if !fixup.test_labels.contains(label) {
                "the package's `test_labels` does not have it"
            } else if t.labels.contains(label) {
                "this test's `labels` adds it"
            } else {
                continue;
            };
            buckal_error!(
                "`[fixups.{}.tests.{test}] unset_labels`: `{label}`: {why}",
                node.name
            );
            std::process::exit(1);
        }
    }
    if let Err(error) = check_lifted_args(&node.name, fixup) {
        buckal_error!("{:#}", error);
        std::process::exit(1);
    }
    if !ctx.repo_config.ignore_tests
        && let Err(error) = check_unit_test_variants(&node.name, fixup, rules)
    {
        buckal_error!("{:#}", error);
        std::process::exit(1);
    }
    if let Err(error) = check_buildscript_fixup(&node.name, &fixup.buildscript) {
        buckal_error!("{:#}", error);
        std::process::exit(1);
    }
    let run = match &fixup.buildscript.run {
        Some(crate::config::BuildscriptRunEntry::Table(run)) => run.clone(),
        _ => Default::default(),
    };
    let build_scripts = build_script_names(rules);
    let workspace_inputs = ctx.buildscript_inputs.get(&node.name);
    if workspace_inputs.is_some() && build_scripts.is_empty() {
        buckal_error!(
            "`[fixups.{}.buildscript.run] inputs`: the package has no build script",
            node.name
        );
        std::process::exit(1);
    }
    for rule in rules {
        let sets = fixup_set_contributions(fixup, rule, &build_scripts);
        let (env, rustc_flags, mapped_srcs) = match rule {
            Rule::RustLibrary(r) => {
                r.deps.extend(sets.deps);
                r.target_compatible_with.extend(sets.target_compatible_with);
                (&mut r.env, &mut r.rustc_flags, &mut r.mapped_srcs)
            }
            Rule::RustBinary(r) => {
                r.deps.extend(sets.deps);
                r.target_compatible_with.extend(sets.target_compatible_with);
                (&mut r.env, &mut r.rustc_flags, &mut r.mapped_srcs)
            }
            Rule::RustTest(r) => {
                let unset_labels = fixup.tests.get(&r.name).map(|test| &test.unset_labels);
                r.extra_resources
                    .extend(fixup.test_resources.iter().cloned());
                r.source_resource_sets
                    .extend(fixup.test_source_resource_sets.iter().cloned());
                r.run_env.extend(fixup.test_run_env.clone());
                if let Some(remote_execution) = &fixup.test_remote_execution {
                    r.remote_execution = Some(remote_execution.clone());
                }
                if let Some(runtime_tools) = &fixup.test_runtime_tools {
                    r.runtime_tools = Some(runtime_tools.clone());
                }
                r.labels.extend(
                    fixup
                        .test_labels
                        .iter()
                        .filter(|label| unset_labels.is_none_or(|unset| !unset.contains(*label)))
                        .cloned(),
                );
                r.target_compatible_with.extend(sets.target_compatible_with);
                r.args.extend(fixup.test_args.iter().cloned());
                if !fixup.test_compatible_with.is_empty() {
                    r.target_compatible_with
                        .any_of
                        .push(fixup.test_compatible_with.clone());
                }
                r.args.lifted.extend(fixup.test_lifted_args.iter().cloned());
                if let Some(caching) = fixup.test_supports_execution_caching {
                    r.supports_test_execution_caching = Some(caching);
                }
                if let Some(test) = fixup.tests.get(&r.name) {
                    if let Some(remote_execution) = &test.remote_execution {
                        r.remote_execution = Some(remote_execution.clone());
                    }
                    if let Some(caching) = test.supports_test_execution_caching {
                        r.supports_test_execution_caching = Some(caching);
                    }
                    r.run_env.extend(test.run_env.clone());
                    for key in &test.unset_run_env {
                        r.run_env.remove(key);
                    }
                    if let Some(runtime_tools) = &test.runtime_tools {
                        r.runtime_tools =
                            (!runtime_tools.is_empty()).then(|| runtime_tools.clone());
                    }
                    r.labels.extend(test.labels.iter().cloned());
                    r.extra_resources.extend(test.resources.iter().cloned());
                    r.args.extend(test.args.iter().cloned());
                    if !test.compatible_with.is_empty() {
                        r.target_compatible_with
                            .any_of
                            .push(test.compatible_with.clone());
                    }
                    r.args.lifted.extend(test.lifted_args.iter().cloned());
                }
                (&mut r.env, &mut r.rustc_flags, &mut r.mapped_srcs)
            }
            Rule::BuildscriptRun(r) => {
                r.env.extend(sets.env);
                r.target_compatible_with.extend(sets.target_compatible_with);
                r.rustc_link_lib |= run.rustc_link_lib;
                r.rustc_link_search |= run.rustc_link_search;
                if let Some(inputs) = workspace_inputs {
                    r.package_path = Some(inputs.package_path.clone());
                    r.workspace_inputs = inputs.inputs.clone();
                }
                continue;
            }
            _ => continue,
        };
        env.extend(sets.env);
        rustc_flags.extend(fixup.rustc_flags.iter().cloned());
        mapped_srcs.extend(mapped.clone());
    }
}

/// The rule of the library's unit tests named `variant` in `unit_test_variants`.
pub(crate) fn unit_test_variant_name(variant: &str) -> String {
    format!("unittest.{variant}")
}

/// Whether `name` is the library's unit-test rule or one of its
/// `unit_test_variants`.
pub(crate) fn is_unit_test_rule(name: &str) -> bool {
    name == "unittest" || name.starts_with("unittest.")
}

/// Refuse a `unit_test_variants` name that is empty or holds anything but ASCII
/// letters, digits and `_`, and any variant of a package without unit tests.
fn check_unit_test_variants(
    package: &str,
    fixup: &crate::config::PackageFixup,
    rules: &[Rule],
) -> anyhow::Result<()> {
    if fixup.unit_test_variants.is_empty() {
        return Ok(());
    }
    if let Some(bad) = fixup
        .unit_test_variants
        .iter()
        .find(|v| v.is_empty() || !v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
    {
        anyhow::bail!(
            "`[fixups.{package}] unit_test_variants`: `{bad}` is not a name of ASCII letters, digits and `_`"
        );
    }
    if !rules
        .iter()
        .any(|rule| matches!(rule, Rule::RustTest(r) if r.name == "unittest"))
    {
        anyhow::bail!(
            "`[fixups.{package}] unit_test_variants`: the package has no unit tests to vary"
        );
    }
    Ok(())
}

/// The names of the build-script binaries among `rules` (those a
/// `buildscript_run` runs).
pub(crate) fn build_script_names(rules: &[Rule]) -> Set<String> {
    rules
        .iter()
        .filter_map(|rule| match rule {
            Rule::BuildscriptRun(r) => r.buildscript_rule.strip_prefix(':').map(str::to_owned),
            _ => None,
        })
        .collect()
}

/// What `fixup` adds to `rule`'s set-valued attributes that `--merge` keeps
/// (`deps`, `target_compatible_with`, `env`): the library's `extra_deps`, the
/// build script binary's `buildscript.build.extra_deps`, the tests' package-wide
/// and per-test `target_compatible_with`, `env` on the Rust rules and
/// `buildscript_env` on the build script run. `build_scripts` are the names of the
/// package's build-script binaries.
pub(crate) fn fixup_set_contributions(
    fixup: &crate::config::PackageFixup,
    rule: &Rule,
    build_scripts: &Set<String>,
) -> crate::buck::FixupSets {
    let mut sets = crate::buck::FixupSets::default();
    match rule {
        Rule::RustLibrary(_) => {
            sets.deps.extend(fixup.extra_deps.iter().cloned());
            sets.target_compatible_with
                .extend(fixup.target_compatible_with.iter().cloned());
            sets.env.extend(fixup.env.clone());
        }
        Rule::RustBinary(r) => {
            if build_scripts.contains(&r.name) {
                sets.deps
                    .extend(fixup.buildscript.build.extra_deps.iter().cloned());
            }
            sets.target_compatible_with
                .extend(fixup.target_compatible_with.iter().cloned());
            sets.env.extend(fixup.env.clone());
        }
        Rule::RustTest(r) => {
            sets.target_compatible_with
                .extend(fixup.test_target_compatible_with.iter().cloned());
            if let Some(test) = fixup.tests.get(&r.name) {
                sets.target_compatible_with
                    .extend(test.target_compatible_with.iter().cloned());
            }
            sets.env.extend(fixup.env.clone());
        }
        Rule::BuildscriptRun(_) => {
            sets.target_compatible_with
                .extend(fixup.target_compatible_with.iter().cloned());
            sets.env.extend(fixup.buildscript_env.clone());
        }
        _ => {}
    }
    sets
}

/// Refuse a lifted-arguments entry without arguments or without a lifting
/// constraint, which would apply always or never.
fn check_lifted_args(package: &str, fixup: &crate::config::PackageFixup) -> anyhow::Result<()> {
    let entries = fixup
        .test_lifted_args
        .iter()
        .map(|lifted| (format!("`[fixups.{package}] test_lifted_args`"), lifted))
        .chain(fixup.tests.iter().flat_map(|(test, t)| {
            t.lifted_args.iter().map(move |lifted| {
                (
                    format!("`[fixups.{package}.tests.{test}] lifted_args`"),
                    lifted,
                )
            })
        }));
    for (key, lifted) in entries {
        if lifted.args.is_empty() {
            anyhow::bail!("{key}: an entry has no `args`");
        }
        if lifted.lifted_by.is_empty() {
            anyhow::bail!(
                "{key}: an entry has no `lifted_by` (use `args` for arguments that always apply)"
            );
        }
    }
    Ok(())
}

/// Refuse what generation cannot honour in `[fixups.<package>.buildscript]`: not
/// running the build script, and an `extra_srcs` pattern outside the package.
fn check_buildscript_fixup(
    package: &str,
    buildscript: &crate::config::BuildscriptFixup,
) -> anyhow::Result<()> {
    if buildscript.run == Some(crate::config::BuildscriptRunEntry::Run(false)) {
        anyhow::bail!(
            "`[fixups.{package}] buildscript.run = false`: generation always runs a package's build script"
        );
    }
    for pattern in &buildscript.build.extra_srcs {
        let path = Utf8Path::new(pattern);
        let inside = !pattern.is_empty()
            && path
                .components()
                .all(|c| matches!(c, cargo_metadata::camino::Utf8Component::Normal(_)));
        if !inside {
            anyhow::bail!(
                "`[fixups.{package}.buildscript.build] extra_srcs`: `{pattern}` is not a relative pattern inside the package"
            );
        }
    }
    Ok(())
}

/// Report compile-time includes of a first-party package that its sources do not
/// provide and that no `mapped_srcs` fixup declares, suggesting the entries that
/// would declare them.
fn report_unprovided_includes(node: &BuckalNode, ctx: &BuckalContext) {
    let package_dir = node.manifest_path.parent().unwrap();
    let includes = unprovided_includes(package_dir);
    if includes.is_empty() {
        return;
    }
    let (_, package) = package_location(node).unwrap_or_exit();
    let root = get_buck2_root().unwrap_or_exit_ctx("failed to get Buck2 root");
    // A refused fixup is reported when the fixups are applied.
    let declared: Set<String> = ctx
        .repo_config
        .fixups
        .get(&node.name)
        .and_then(|fixup| fixup_mapped_srcs(node, fixup).ok())
        .map(|mapped| mapped.into_values().collect())
        .unwrap_or_default();
    let mut suggestions = Vec::new();
    let mut unreachable = Vec::new();
    for include in &includes {
        match repository_path(&package, &include.resolved) {
            Ok(path) if declared.contains(path.as_str()) => {}
            Ok(path) => suggestions.push((include, path)),
            Err(_) => unreachable.push(include),
        }
    }
    let at = |include: &UnprovidedInclude| format!("`{}` in {}", include.written, include.from);
    if !suggestions.is_empty() {
        let nested = suggestions
            .iter()
            .filter(|(include, _)| include.kind == IncludeGap::NestedPackage)
            .count();
        let examples = suggestions
            .iter()
            .take(3)
            .map(|(include, path)| {
                format!(
                    "{} as `\"{}\" = \"{}\"`",
                    at(include),
                    export_label_hint(&root, path),
                    include.resolved
                )
            })
            .join(", ");
        buckal_warn!(
            "Package `{}` includes {} file(s) that its sources do not contain ({} from nested Buck packages, {} from outside its directory). Declare each with `mapped_srcs` under `[fixups.{}]` in buckal.toml, as a label exporting the file (e.g. through `export_files` of its package) mapped to the path as included, e.g. {}.",
            node.name,
            suggestions.len(),
            nested,
            suggestions.len() - nested,
            node.name,
            examples
        );
    }
    if !unreachable.is_empty() {
        buckal_warn!(
            "Package `{}` includes {} file(s) from outside the repository (e.g. {}), which no build input can provide.",
            node.name,
            unreachable.len(),
            unreachable
                .iter()
                .take(3)
                .map(|include| at(include))
                .join(", ")
        );
    }
}

/// A label that would export the file at repository path `path`: its name relative
/// to the nearest enclosing Buck package, a directory with a BUCK file or a Cargo
/// package (whose BUCK file generation writes).
fn export_label_hint(root: &Utf8Path, path: &Utf8Path) -> String {
    let owner = path
        .ancestors()
        .skip(1)
        .find(|dir| {
            let dir = root.join(dir);
            dir.join("BUCK").exists() || dir.join("Cargo.toml").exists()
        })
        .unwrap_or(Utf8Path::new(""));
    let name = path.strip_prefix(owner).expect("ancestor of the path");
    format!("//{owner}:{name}")
}

/// The package's directory and its repository path: the first-party package
/// directory, or the vendor directory holding a third-party package's BUCK file.
fn package_location(node: &BuckalNode) -> anyhow::Result<(Utf8PathBuf, Utf8PathBuf)> {
    let root = get_buck2_root()?;
    let dir = if matches!(node.kind, NodeKind::FirstParty { .. }) {
        node.manifest_path
            .parent()
            .expect("manifest has a parent")
            .to_owned()
    } else {
        get_vendor_dir(&node.package_id)?
    };
    let package = dir
        .strip_prefix(&root)
        .map_err(|_| {
            anyhow::anyhow!(
                "package `{}` at `{dir}` is outside the repository `{root}`",
                node.name
            )
        })?
        .to_owned();
    Ok((dir, package))
}

/// Validate mappings against the complete project before a prepared package is staged in isolation.
/// A package that emits neither target rules nor a standalone source group has no mappings to validate.
pub(crate) fn validate_prepared_mapped_srcs(
    node: &BuckalNode,
    ctx: &BuckalContext,
) -> anyhow::Result<()> {
    if let Some(fixup) = ctx.repo_config.fixups.get(&node.name)
        && (!is_proc_macro_built_nowhere(node, ctx)
            || ctx.standalone_source_request(node).is_some())
    {
        fixup_mapped_srcs(node, fixup)?;
    }
    Ok(())
}

/// The package's `[fixups] mapped_srcs` with destinations as repository paths,
/// refusing a destination that is absolute, leaves the repository, is the package
/// directory or above it, repeats, or clashes with the package's own sources or another
/// destination (the same path, or one a directory prefix of the other).
fn fixup_mapped_srcs(
    node: &BuckalNode,
    fixup: &crate::config::PackageFixup,
) -> anyhow::Result<std::collections::BTreeMap<String, String>> {
    if fixup.mapped_srcs.is_empty() {
        return Ok(Default::default());
    }
    let (package_dir, package) = package_location(node)?;
    repository_mapped_srcs(&node.name, &fixup.mapped_srcs, &package_dir, &package)
}

/// `mapped_srcs` written relative to the package at `package_dir` (repository path
/// `package`), with repository-path destinations; see [`fixup_mapped_srcs`].
fn repository_mapped_srcs(
    name: &str,
    written_srcs: &std::collections::BTreeMap<String, String>,
    package_dir: &Utf8Path,
    package: &Utf8Path,
) -> anyhow::Result<std::collections::BTreeMap<String, String>> {
    let mut mapped = std::collections::BTreeMap::new();
    let mut destinations: std::collections::BTreeMap<Utf8PathBuf, &str> = Default::default();
    for (label, written) in written_srcs {
        let refuse = |why: String| {
            anyhow::anyhow!("`[fixups.{name}] mapped_srcs`: `{label}` = `{written}`: {why}")
        };
        let destination = repository_path(package, written).map_err(refuse)?;
        // The package's sources sit below its directory: a destination above it
        // would have to be both a file and a directory of them.
        if destination != package && package.starts_with(&destination) {
            return Err(refuse(format!(
                "`{destination}` is a directory above the package `{package}`, whose sources are below it"
            )));
        }
        if let Ok(own) = destination.strip_prefix(package) {
            if own.as_str().is_empty() {
                return Err(refuse(
                    "the destination is the package directory".to_owned(),
                ));
            }
            // The package glob provides every file outside nested Buck packages:
            // the destination may be neither such a file, nor a directory holding
            // them, nor below such a file.
            let on_disk = package_dir.join(own);
            let globbed = !in_nested_package(package_dir, own)
                && !(on_disk.is_dir() && on_disk.join("BUCK").exists());
            if globbed && on_disk.is_file() {
                return Err(refuse(format!(
                    "`{destination}` is a file of the package's own sources"
                )));
            }
            if globbed && on_disk.is_dir() {
                return Err(refuse(format!(
                    "`{destination}` is a directory of the package's own sources"
                )));
            }
            if let Some(file) = own
                .ancestors()
                .skip(1)
                .filter(|dir| !dir.as_str().is_empty())
                .find(|dir| package_dir.join(dir).is_file())
            {
                return Err(refuse(format!(
                    "`{destination}` is below `{package}/{file}`, a file of the package's own sources"
                )));
            }
        }
        if let Some(other) = destinations.insert(destination.clone(), label) {
            return Err(refuse(format!(
                "`{destination}` is also the destination of `{other}`"
            )));
        }
        mapped.insert(label.clone(), destination.to_string());
    }
    // A destination that is a directory prefix of another would need to be both a
    // file and a directory.
    for (destination, label) in &destinations {
        if let Some((prefix, prefix_label)) = destination
            .ancestors()
            .skip(1)
            .find_map(|dir| destinations.get_key_value(dir))
        {
            anyhow::bail!(
                "`[fixups.{name}] mapped_srcs`: `{label}` = `{}`: `{destination}` is below `{prefix}`, the destination of `{prefix_label}`",
                written_srcs[*label]
            );
        }
    }
    Ok(mapped)
}

/// Vendors the package sources to `third-party` and returns the path.
pub fn vendor_package(node: &BuckalNode) -> Utf8PathBuf {
    let vendor_dir =
        get_vendor_dir(&node.package_id).unwrap_or_exit_ctx("failed to get vendor directory");
    if !vendor_dir.exists() {
        crate::generated_output::check_write(&vendor_dir).unwrap_or_exit();
        std::fs::create_dir_all(&vendor_dir).expect("Failed to create target directory");
    }

    vendor_dir
}

/// Generate the content of the BUCK file based on the given rules, including conditional load statements for used rule types.
pub fn gen_buck_content(rules: &[Rule]) -> String {
    render_buck_content(rules, &[], &[], GENERATED_HEADER)
}

/// [`gen_buck_content`], keeping hand-written `loads` (after the generated ones) and
/// `statements` (after the generated rules) of the file it replaces, verbatim.
pub fn gen_buck_content_preserving(
    rules: &[Rule],
    preserved_loads: &[String],
    preserved_statements: &[String],
) -> String {
    render_buck_content(
        rules,
        preserved_loads,
        preserved_statements,
        PARTLY_GENERATED_HEADER,
    )
}

fn render_buck_content(
    rules: &[Rule],
    preserved_loads: &[String],
    preserved_statements: &[String],
    header: &str,
) -> String {
    // Analyze which rule types are present to build conditional load statements
    let mut has_cargo_manifest = false;
    let mut has_rust_library = false;
    let mut has_rust_binary = false;
    let mut has_rust_test = false;
    let mut has_buildscript_run = false;
    let mut has_wasm_sha256 = false;
    let mut has_wasm_browser_test = false;
    let mut has_rust_filegroup = false;

    for rule in rules {
        match rule {
            Rule::WasmSha256(_) => has_wasm_sha256 = true,
            Rule::WasmBrowserTest(_) => has_wasm_browser_test = true,
            Rule::RustFileGroup(_) => has_rust_filegroup = true,
            Rule::CargoManifest(_) => has_cargo_manifest = true,
            Rule::RustLibrary(_) => has_rust_library = true,
            Rule::RustBinary(_) => has_rust_binary = true,
            Rule::RustTest(_) => has_rust_test = true,
            Rule::BuildscriptRun(_) => has_buildscript_run = true,
            _ => {}
        }
    }

    // Build load statements based on which rule types are present
    let mut loads: Vec<Rule> = vec![];

    if has_cargo_manifest {
        loads.push(Rule::Load(Load {
            bzl: "@buckal//:cargo_manifest.bzl".to_owned(),
            items: Set::from(["cargo_manifest".to_owned()]),
        }));
    }

    // Build wrapper.bzl load items based on which rust rules are present
    let mut wrapper_items: Set<String> = Set::new();

    if has_rust_library {
        wrapper_items.insert("rust_library".to_owned());
    }
    if has_rust_binary {
        wrapper_items.insert("rust_binary".to_owned());
    }
    if has_rust_test {
        wrapper_items.insert("rust_test".to_owned());
    }
    if has_buildscript_run {
        wrapper_items.insert("buildscript_run".to_owned());
    }

    if !wrapper_items.is_empty() {
        loads.push(Rule::Load(Load {
            bzl: "@buckal//:wrapper.bzl".to_owned(),
            items: wrapper_items,
        }));
    }

    if has_wasm_sha256 {
        loads.push(Rule::Load(Load {
            bzl: "@buckal//:wasm_digest.bzl".to_owned(),
            items: Set::from(["wasm_sha256".to_owned()]),
        }));
    }

    if has_rust_filegroup {
        loads.push(Rule::Load(Load {
            bzl: crate::universe::RUST_FILEGROUP_BZL.to_owned(),
            items: Set::from(["rust_filegroup".to_owned()]),
        }));
    }

    if has_wasm_browser_test {
        loads.push(Rule::Load(Load {
            bzl: crate::wasm::BROWSER_TEST_BZL.to_owned(),
            items: Set::from(["wasm_browser_test".to_owned()]),
        }));
    }

    let mut content = rules
        .iter()
        .map(|rule| {
            let text = serde_starlark::to_string(rule).unwrap();
            match rule {
                Rule::PackageMacro(_) => format!("{PACKAGE_MACRO_MARKER}\n{text}"),
                _ => text,
            }
        })
        .join("\n");

    // The `[package_macro]` load, after the generated loads, marked as generated.
    let macro_loads: Vec<String> = rules
        .iter()
        .filter_map(|rule| match rule {
            Rule::PackageMacro(m) if m.load => Some(format!(
                "{PACKAGE_MACRO_MARKER}\n{}",
                serde_starlark::to_string(&Rule::Load(Load {
                    bzl: m.bzl.clone(),
                    items: Set::from([m.function.clone()]),
                }))
                .unwrap()
            )),
            _ => None,
        })
        .collect();

    for statement in preserved_statements {
        content.push('\n');
        content.push_str(statement);
        content.push('\n');
    }

    if !loads.is_empty() || !macro_loads.is_empty() || !preserved_loads.is_empty() {
        let mut loads_string = loads
            .iter()
            .map(serde_starlark::to_string)
            .map(|r| r.unwrap())
            .join("");
        for load in macro_loads {
            loads_string.push_str(&load);
        }
        for load in preserved_loads {
            loads_string.push_str(load);
            loads_string.push('\n');
        }
        content.insert(0, '\n');
        content.insert_str(0, &loads_string);
    }

    content.insert_str(0, "\n\n");
    content.insert_str(0, header);

    content
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RepoConfig;
    use crate::resolve::{BuckalNode, BuckalResolve, BuckalTarget, NodeKind};
    use cargo_metadata::{Edition, PackageId, camino::Utf8PathBuf};
    use daggy::Dag;
    use std::collections::HashMap;

    fn mock_target(name: &str, kind: TargetKind) -> BuckalTarget {
        BuckalTarget {
            name: name.to_string(),
            kind: vec![kind],
            src_path: Utf8PathBuf::from("/nonexistent-buckal-test-package/dummy.rs"),
            doctest: true,
            required_features: Vec::new(),
            test: true,
        }
    }

    fn mock_node(name: &str, targets: Vec<BuckalTarget>) -> BuckalNode {
        BuckalNode {
            package_id: PackageId {
                repr: format!("{} 0.1.0 (registry+...)", name),
            },
            name: name.to_string(),
            version: "0.1.0".to_string(),
            features: vec![],
            platform_features: Default::default(),
            kind: NodeKind::FirstParty {
                relative_path: "".to_string(),
            },
            edition: Edition::E2021,
            manifest_path: Utf8PathBuf::from("/nonexistent-buckal-test-package/Cargo.toml"),
            targets,
            source: None,
            links: None,
            manifest_inputs: Default::default(),
            checksum: None,
        }
    }

    fn empty_resolve() -> BuckalResolve {
        BuckalResolve {
            test_only_edges: Default::default(),
            dag: Dag::new(),
            index_map: HashMap::new(),
        }
    }

    #[test]
    fn test_buckify_root_node_name_collision() {
        let lib = mock_target("foo", TargetKind::Lib);
        let bin = mock_target("foo", TargetKind::Bin);

        let node = mock_node("foo", vec![lib, bin]);

        let ctx = BuckalContext {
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
            resolve: empty_resolve(),
            repo_config: RepoConfig {
                ignore_tests: false,
                ..RepoConfig::default()
            },
            workspace_root: Utf8PathBuf::from("/tmp"),
            workspace_inherit: false,
            no_merge: false,
        };

        let rules = buckify_root_node(&node, &ctx);

        let lib_rule = rules.iter().find_map(|r| {
            if let Rule::RustLibrary(l) = r {
                Some(l)
            } else {
                None
            }
        });

        assert!(lib_rule.is_some());
        assert_eq!(lib_rule.unwrap().name, "foo-lib");
    }

    #[test]
    fn test_buckify_root_node_test_deps_lib_alias() {
        let lib = mock_target("foo", TargetKind::Lib);
        let bin = mock_target("foo", TargetKind::Bin);
        let test = mock_target("integration_test", TargetKind::Test);

        let node = mock_node("foo", vec![lib, bin, test]);

        let ctx = BuckalContext {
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
            resolve: empty_resolve(),
            repo_config: RepoConfig {
                ignore_tests: false,
                ..RepoConfig::default()
            },
            workspace_root: Utf8PathBuf::from("/tmp"),
            workspace_inherit: false,
            no_merge: false,
        };

        let rules = buckify_root_node(&node, &ctx);

        let test_rule = rules.iter().find_map(|r| {
            if let Rule::RustTest(t) = r {
                if t.name == "integration_test" {
                    Some(t)
                } else {
                    None
                }
            } else {
                None
            }
        });

        assert!(test_rule.is_some());
        let test_rule = test_rule.unwrap();
        assert!(test_rule.deps.contains(":foo-lib"));
    }

    fn test_ctx() -> BuckalContext {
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
            resolve: empty_resolve(),
            repo_config: RepoConfig {
                ignore_tests: false,
                ..RepoConfig::default()
            },
            workspace_root: Utf8PathBuf::from("/tmp"),
            workspace_inherit: false,
            no_merge: false,
        }
    }

    fn find_test<'a>(rules: &'a [Rule], name: &str) -> &'a crate::buck::RustTest {
        rules
            .iter()
            .find_map(|r| match r {
                Rule::RustTest(t) if t.name == name => Some(t),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no rust_test named {name}"))
    }

    #[test]
    fn test_integration_test_names_binaries_and_gets_no_path_env() {
        // Package `my-tool` whose binaries are not named after the package
        // (as in a package `observatory_db_feedback_cli` with binary `observatory-feedback`).
        let lib = mock_target("my_tool", TargetKind::Lib);
        let bin_a = mock_target("my-cli", TargetKind::Bin);
        let bin_b = mock_target("helper", TargetKind::Bin);
        let test = mock_target("cli", TargetKind::Test);

        let node = mock_node("my-tool", vec![lib, bin_a, bin_b, test]);
        let rules = buckify_root_node(&node, &test_ctx());

        let test_rule = find_test(&rules, "cli");
        assert!(test_rule.deps.contains(":my_tool"));
        // The binaries are named for the prelude, which writes CARGO_BIN_EXE_*.
        assert_eq!(
            test_rule.cargo_bin_exes,
            [
                ("helper".to_owned(), ":helper".to_owned()),
                ("my-cli".to_owned(), ":my-cli".to_owned()),
            ]
            .into()
        );
        assert!(
            !test_rule
                .env
                .keys()
                .any(|k| k.starts_with("CARGO_BIN_EXE_"))
        );
        assert!(test_rule.run_env.is_empty());
        let content = gen_buck_content(&rules);
        assert!(
            content.contains("    cargo_bin_exes = {\n        \"helper\": \":helper\",\n        \"my-cli\": \":my-cli\",\n    },\n"),
            "{content}"
        );

        // Cargo sets CARGO_BIN_EXE_* for integration tests (and benches) only.
        let unit = find_test(&rules, "unittest");
        assert!(unit.cargo_bin_exes.is_empty());
        assert!(!unit.env.keys().any(|k| k.starts_with("CARGO_BIN_EXE_")));
    }

    #[test]
    fn test_buckify_git_dep_in_repository_subdirectory() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let write = |rel: &str, content: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        };
        write(".cargo-ok", "");
        write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
        write(
            "crates/rig-core/Cargo.toml",
            "[package]\nname = \"rig-core\"\n",
        );
        write("crates/rig-core/src/lib.rs", "");
        write("crates/rig-core/build.rs", "fn main() {}");

        let rev = "6871da91c889479c679951aad12d5f367152b01a";
        let manifest_dir = root.join("crates/rig-core");
        let target = |name: &str, kind: TargetKind, file: &str| BuckalTarget {
            name: name.to_owned(),
            kind: vec![kind],
            src_path: manifest_dir.join(file),
            doctest: true,
            required_features: Vec::new(),
            test: true,
        };
        let mut node = BuckalNode {
            package_id: PackageId {
                repr: format!(
                    "git+https://github.com/emchristiansen/rig?rev={rev}#rig-core@0.42.0"
                ),
            },
            name: "rig-core".to_owned(),
            version: "0.42.0".to_owned(),
            features: vec![],
            platform_features: Default::default(),
            kind: NodeKind::ThirdParty,
            edition: Edition::E2021,
            manifest_path: manifest_dir.join("Cargo.toml"),
            targets: vec![
                target("rig_core", TargetKind::Lib, "src/lib.rs"),
                target("build-script-build", TargetKind::CustomBuild, "build.rs"),
            ],
            source: Some(format!(
                "git+https://github.com/emchristiansen/rig?rev={rev}#{rev}"
            )),
            links: None,
            manifest_inputs: Default::default(),
            checksum: None,
        };

        node.manifest_inputs =
            crate::buckify::ManifestInputs::read(&node, &toml::Table::new()).unwrap();
        // Emission runs after resolution, without access to Cargo's Git checkout.
        dir.close().unwrap();
        let rules = buckify_dep_node(&node, &test_ctx());

        let git_fetch = rules
            .iter()
            .find_map(|r| match r {
                Rule::GitFetch(g) => Some(g),
                _ => None,
            })
            .expect("git_fetch");
        assert_eq!(git_fetch.name, "vendor");
        assert_eq!(git_fetch.repo, "https://github.com/emchristiansen/rig");
        assert_eq!(git_fetch.rev, rev);
        assert_eq!(
            git_fetch.sub_targets,
            Set::from(["Cargo.toml".to_owned(), "crates/rig-core".to_owned()])
        );

        for rule in &rules {
            match rule {
                Rule::CargoManifest(m) => {
                    assert_eq!(m.vendor, ":vendor[crates/rig-core]");
                    assert_eq!(m.workspace.as_deref(), Some(":vendor[Cargo.toml]"));
                }
                Rule::RustLibrary(l) => {
                    assert_eq!(
                        l.srcs,
                        Set::from([":vendor[crates/rig-core]".to_owned()]).into()
                    );
                    assert_eq!(l.crate_root, "vendor/crates/rig-core/src/lib.rs");
                }
                Rule::RustBinary(b) => {
                    assert_eq!(
                        b.srcs,
                        Set::from([":vendor[crates/rig-core]".to_owned()]).into()
                    );
                    assert_eq!(b.crate_root, "vendor/crates/rig-core/build.rs");
                }
                Rule::BuildscriptRun(r) => {
                    assert_eq!(r.manifest_dir, ":vendor[crates/rig-core]");
                }
                _ => {}
            }
        }
    }

    #[test]
    fn test_fixups_reach_buildscript_run_and_crate_rules() {
        let manifest_dir = Utf8PathBuf::from("/registry/openssl-sys-0.9.117");
        let target = |name: &str, kind: TargetKind, file: &str| BuckalTarget {
            name: name.to_owned(),
            kind: vec![kind],
            src_path: manifest_dir.join(file),
            doctest: true,
            required_features: Vec::new(),
            test: true,
        };
        let node = BuckalNode {
            package_id: PackageId {
                repr: "registry+https://github.com/rust-lang/crates.io-index#openssl-sys@0.9.117"
                    .to_owned(),
            },
            name: "openssl-sys".to_owned(),
            version: "0.9.117".to_owned(),
            features: vec![],
            platform_features: Default::default(),
            kind: NodeKind::ThirdParty,
            edition: Edition::E2021,
            manifest_path: manifest_dir.join("Cargo.toml"),
            targets: vec![
                target("openssl_sys", TargetKind::Lib, "src/lib.rs"),
                target(
                    "build-script-main",
                    TargetKind::CustomBuild,
                    "build/main.rs",
                ),
            ],
            source: Some("registry+https://github.com/rust-lang/crates.io-index".to_owned()),
            links: Some("openssl".to_owned()),
            manifest_inputs: Default::default(),
            checksum: Some("0".repeat(64)),
        };

        let mut ctx = test_ctx();
        ctx.repo_config.fixups.insert(
            "openssl-sys".to_owned(),
            crate::config::PackageFixup {
                buildscript_env: [
                    ("OPENSSL_NO_VENDOR".to_owned(), "1".to_owned()),
                    ("OPENSSL_LIB_DIR".to_owned(), "/opt/openssl/lib".to_owned()),
                ]
                .into(),
                env: Default::default(),
                rustc_flags: vec!["-Lnative=/opt/openssl/lib".to_owned()],
                mapped_srcs: Default::default(),
                test_resources: Default::default(),
                test_source_resource_sets: Default::default(),
                test_remote_execution: None,
                test_run_env: Default::default(),
                test_runtime_tools: None,
                export_files: Default::default(),
                test_labels: Default::default(),
                test_target_compatible_with: Default::default(),
                test_compatible_with: Default::default(),
                test_lifted_args: Default::default(),
                test_supports_execution_caching: None,
                test_args: Default::default(),
                tests: Default::default(),
                unit_test_variants: Default::default(),
                target_compatible_with: Default::default(),
                extra_deps: Default::default(),
                buildscript: Default::default(),
                emit_bins: false,
            },
        );

        let rules = buckify_dep_node(&node, &ctx);

        let run = rules
            .iter()
            .find_map(|r| match r {
                Rule::BuildscriptRun(r) => Some(r),
                _ => None,
            })
            .expect("buildscript_run");
        assert_eq!(
            run.env.get("OPENSSL_NO_VENDOR").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            run.env.get("OPENSSL_LIB_DIR").map(String::as_str),
            Some("/opt/openssl/lib")
        );

        let lib = rules
            .iter()
            .find_map(|r| match r {
                Rule::RustLibrary(l) => Some(l),
                _ => None,
            })
            .expect("rust_library");
        assert!(
            lib.rustc_flags
                .contains(&"-Lnative=/opt/openssl/lib".to_owned())
        );
        // The generated flags are kept.
        assert!(
            lib.rustc_flags
                .contains(&"@$(location :manifest[env_flags])".to_owned())
        );

        // Other packages are untouched.
        let mut other = node.clone();
        other.name = "libc".to_owned();
        let other_rules = buckify_dep_node(&other, &ctx);
        for rule in &other_rules {
            if let Rule::BuildscriptRun(r) = rule {
                assert!(r.env.is_empty());
            }
        }
    }

    #[test]
    fn test_fixup_rustc_flags_keep_order_and_repeats() {
        let lib = mock_target("sdk", TargetKind::Lib);
        let build = mock_target("build-script-build", TargetKind::CustomBuild);
        let node = mock_node("sdk", vec![lib, build]);
        let flags: Vec<String> = ["-C", "opt-level=2", "-C", "debuginfo=1"]
            .map(str::to_owned)
            .into();
        let mut ctx = test_ctx();
        ctx.repo_config.fixups.insert(
            "sdk".to_owned(),
            crate::config::PackageFixup {
                rustc_flags: flags.clone(),
                ..Default::default()
            },
        );

        let rules = buckify_root_node(&node, &ctx);
        let lib = rules
            .iter()
            .find_map(|r| match r {
                Rule::RustLibrary(l) => Some(l),
                _ => None,
            })
            .expect("rust_library");
        let mut expected = vec![
            "@$(location :build-script-run[rustc_flags])".to_owned(),
            "@$(location :manifest[env_flags])".to_owned(),
        ];
        expected.extend(flags.iter().cloned());
        assert_eq!(lib.rustc_flags, expected);

        // Serialized in that order, with both `-C`.
        let content = gen_buck_content(&rules);
        assert!(
            content.contains(
                "        \"-C\",\n        \"opt-level=2\",\n        \"-C\",\n        \"debuginfo=1\",\n"
            ),
            "{content}"
        );

        // Read back from the BUCK file in the same order, and a merge with the existing
        // file neither drops nor duplicates arguments.
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8PathBuf::from_path_buf(dir.path().join("BUCK")).unwrap();
        std::fs::write(&path, &content).unwrap();
        let existing = crate::buck::parse_buck_file(&path).unwrap();
        let parsed = existing
            .values()
            .find_map(|r| match r {
                Rule::RustLibrary(l) if l.name == "sdk" => Some(l),
                _ => None,
            })
            .expect("parsed rust_library");
        assert_eq!(parsed.rustc_flags, expected);
        let mut regenerated = rules.clone();
        crate::buck::patch_buck_rules(
            &existing,
            &mut regenerated,
            &Set::from(["rustc_flags".to_owned()]),
            crate::buck::FixupFlags::default(),
            None,
        );
        assert_eq!(gen_buck_content(&regenerated), content);
    }

    #[test]
    fn test_fixup_test_source_resource_sets_reach_tests_only() {
        let (_dir, node) = first_party_package("api/rs_gen", &["src/lib.rs", "tests/wire.rs"]);
        let mut ctx = test_ctx();
        let label = "//buck2/cargo_workspace:reference".to_owned();
        ctx.repo_config.fixups.insert(
            node.name.clone(),
            crate::config::PackageFixup {
                test_source_resource_sets: vec![label.clone()],
                ..Default::default()
            },
        );
        let rules = buckify_root_node(&node, &ctx);
        for test in ["unittest", "wire"] {
            let t = find_test(&rules, test);
            assert_eq!(t.source_resource_sets, Set::from([label.clone()]));
            assert!(t.extra_resources.is_empty());
        }
        let content = gen_buck_content(&rules);
        assert!(
            content
                .contains("    source_resource_sets = [\"//buck2/cargo_workspace:reference\"],\n"),
            "{content}"
        );
        assert_eq!(
            content.matches("source_resource_sets").count(),
            2,
            "{content}"
        );
        assert!(!content.contains("extra_resources"), "{content}");
    }

    #[test]
    fn test_unit_test_variant_is_the_unit_test_under_its_own_fixups() {
        let (_dir, node) = first_party_package("conta/wire", &["src/lib.rs", "tests/wire.rs"]);
        let mut ctx = test_ctx();
        let operand = "//buck2/structural_operand:structural_operand".to_owned();
        ctx.repo_config.fixups.insert(
            node.name.clone(),
            crate::config::PackageFixup {
                unit_test_variants: Set::from(["live".to_owned()]),
                tests: [
                    (
                        "unittest".to_owned(),
                        crate::config::TestFixup {
                            args: vec!["--declared-skip".to_owned(), "a::b".to_owned()],
                            ..Default::default()
                        },
                    ),
                    (
                        "unittest.live".to_owned(),
                        crate::config::TestFixup {
                            args: vec!["--declared-only-substring".to_owned(), "a::".to_owned()],
                            run_env: [("OPERAND".to_owned(), "$(location //x:y)".to_owned())]
                                .into(),
                            resources: Set::from([operand.clone()]),
                            ..Default::default()
                        },
                    ),
                ]
                .into(),
                ..Default::default()
            },
        );
        let rules = buckify_root_node(&node, &ctx);
        let unit = find_test(&rules, "unittest");
        let live = find_test(&rules, "unittest.live");
        // The same compilation.
        assert_eq!(live.crate_root, unit.crate_root);
        assert_eq!(live.crate_name, unit.crate_name);
        assert_eq!(live.srcs, unit.srcs);
        assert_eq!(live.deps, unit.deps);
        assert_eq!(live.rustc_flags, unit.rustc_flags);
        assert_eq!(live.features, unit.features);
        // Each with its own fixups only.
        assert_eq!(unit.args.plain, vec!["--declared-skip", "a::b"]);
        assert_eq!(live.args.plain, vec!["--declared-only-substring", "a::"]);
        assert!(unit.run_env.is_empty());
        assert_eq!(
            live.run_env.get("OPERAND").map(String::as_str),
            Some("$(location //x:y)")
        );
        assert!(unit.extra_resources.is_empty());
        assert_eq!(live.extra_resources, Set::from([operand]));
        // The integration test is untouched.
        assert!(find_test(&rules, "wire").extra_resources.is_empty());
    }

    #[test]
    fn test_unit_test_variant_names_are_refused_unless_plain() {
        let (_dir, node) = first_party_package("conta/wire", &["src/lib.rs"]);
        let mut fixup = crate::config::PackageFixup::default();
        let rules = buckify_root_node(&node, &test_ctx());
        for bad in ["", "a.b", "a-b", "a b"] {
            fixup.unit_test_variants = Set::from([bad.to_owned()]);
            let error = check_unit_test_variants("wire", &fixup, &rules).unwrap_err();
            assert!(error.to_string().contains("is not a name"), "{error}");
        }
        fixup.unit_test_variants = Set::from(["ok_1".to_owned()]);
        assert!(check_unit_test_variants("wire", &fixup, &rules).is_ok());
        let without_unit_tests: Vec<Rule> = rules
            .into_iter()
            .filter(|rule| !matches!(rule, Rule::RustTest(_)))
            .collect();
        let error = check_unit_test_variants("wire", &fixup, &without_unit_tests).unwrap_err();
        assert!(error.to_string().contains("no unit tests"), "{error}");
    }

    #[test]
    fn test_fixup_test_resources_reach_tests_only() {
        let (_dir, node) = first_party_package("conta/wire", &["src/lib.rs", "tests/wire.rs"]);
        let mut ctx = test_ctx();
        let label = "//conta/wire/src/generated:files".to_owned();
        ctx.repo_config.fixups.insert(
            node.name.clone(),
            crate::config::PackageFixup {
                test_resources: vec![label.clone()],
                ..Default::default()
            },
        );
        let rules = buckify_root_node(&node, &ctx);
        for test in ["unittest", "wire"] {
            let t = find_test(&rules, test);
            assert_eq!(t.extra_resources, Set::from([label.clone()]));
            // The package's own files stay declared.
            assert!(t.resources.is_some());
        }
        let content = gen_buck_content(&rules);
        assert!(
            content.contains("    extra_resources = [\"//conta/wire/src/generated:files\"],\n"),
            "{content}"
        );
        assert_eq!(content.matches("extra_resources").count(), 2, "{content}");
    }

    #[test]
    fn test_fixup_test_execution_reaches_every_test_and_nothing_else() {
        let (_dir, mut node) = first_party_package("pkg", &["src/lib.rs", "tests/wire.rs"]);
        node.targets.push(BuckalTarget {
            name: "tool".to_owned(),
            kind: vec![TargetKind::Bin],
            src_path: node.manifest_path.parent().unwrap().join("src/main.rs"),
            doctest: false,
            required_features: Vec::new(),
            test: false,
        });
        let mut ctx = test_ctx();
        let plain = gen_buck_content(&buckify_root_node(&node, &ctx));
        assert!(!plain.contains("remote_execution"), "{plain}");
        assert!(!plain.contains("run_env"), "{plain}");

        ctx.repo_config.fixups.insert(
            node.name.clone(),
            crate::config::PackageFixup {
                test_remote_execution: Some("fixture_fs_profile".to_owned()),
                test_run_env: [("FIXTURE_ROOT".to_owned(), "/srv/fixtures".to_owned())].into(),
                ..Default::default()
            },
        );
        let rules = buckify_root_node(&node, &ctx);
        for test in ["unittest", "wire"] {
            let t = find_test(&rules, test);
            assert_eq!(t.remote_execution.as_deref(), Some("fixture_fs_profile"));
            assert_eq!(
                t.run_env,
                [("FIXTURE_ROOT".to_owned(), "/srv/fixtures".to_owned())].into()
            );
            // Compile-time env is untouched: run_env is for running only.
            assert!(!t.env.contains_key("FIXTURE_ROOT"));
        }
        let content = gen_buck_content(&rules);
        assert!(
            content.contains("    remote_execution = \"fixture_fs_profile\",\n"),
            "{content}"
        );
        assert!(
            content.contains(
                "    run_env = {\n        \"FIXTURE_ROOT\": \"/srv/fixtures\",\n    },\n"
            ),
            "{content}"
        );
        // Only the two tests carry them; the library and the binary do not.
        assert_eq!(content.matches("remote_execution").count(), 2, "{content}");
        assert_eq!(content.matches("run_env").count(), 2, "{content}");
        // Everything else is as without the fixup.
        let stripped = content
            .replace("    remote_execution = \"fixture_fs_profile\",\n", "")
            .replace(
                "    run_env = {\n        \"FIXTURE_ROOT\": \"/srv/fixtures\",\n    },\n",
                "",
            );
        assert_eq!(stripped, plain);
    }

    #[test]
    fn test_per_platform_features_emit_platform_attribute() {
        let lib = mock_target("sdk", TargetKind::Lib);
        let mut node = mock_node("sdk", vec![lib]);
        // What `cargo metadata` reports: the union, including the wasm-only feature.
        node.features = vec!["browser".to_owned(), "default".to_owned()];
        node.platform_features = crate::platform_features::PlatformResolution {
            features: [
                ("linux-x86_64".to_owned(), Set::from(["default".to_owned()])),
                (
                    "wasm32".to_owned(),
                    Set::from(["browser".to_owned(), "default".to_owned()]),
                ),
            ]
            .into(),
            ..Default::default()
        };

        let rules = buckify_root_node(&node, &test_ctx());
        let lib_rule = rules
            .iter()
            .find_map(|r| match r {
                Rule::RustLibrary(l) => Some(l),
                _ => None,
            })
            .expect("rust_library");
        assert_eq!(lib_rule.features, Set::from(["default".to_owned()]));
        assert_eq!(
            lib_rule.platform["wasm32"]["features"].as_list(),
            Some(&Set::from(["browser".to_owned()]))
        );
        assert!(!lib_rule.platform.contains_key("linux-x86_64"));

        let unit = find_test(&rules, "unittest");
        assert_eq!(unit.features, Set::from(["default".to_owned()]));

        let content = gen_buck_content(&rules);
        assert!(
            content.contains("    platform = {\n        \"wasm32\": {\n            \"features\": [\"browser\"],\n        },\n    },\n"),
            "{content}"
        );
    }

    #[test]
    fn test_without_per_platform_features_output_is_unchanged() {
        let lib = mock_target("sdk", TargetKind::Lib);
        let mut node = mock_node("sdk", vec![lib]);
        node.features = vec!["browser".to_owned(), "default".to_owned()];

        let rules = buckify_root_node(&node, &test_ctx());
        let content = gen_buck_content(&rules);
        assert!(!content.contains("platform = "), "{content}");
        assert!(content.contains("\"browser\""), "{content}");
    }

    fn first_party_package(relative_path: &str, files: &[&str]) -> (tempfile::TempDir, BuckalNode) {
        let dir = tempfile::tempdir().unwrap();
        let pkg = Utf8PathBuf::from_path_buf(dir.path().join(relative_path)).unwrap();
        for file in files {
            let path = pkg.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        let target = |name: &str, kind: TargetKind, file: &str| BuckalTarget {
            name: name.to_owned(),
            kind: vec![kind],
            src_path: pkg.join(file),
            doctest: true,
            required_features: Vec::new(),
            test: true,
        };
        let mut node = mock_node(
            "conta-wire",
            vec![
                target("conta_wire", TargetKind::Lib, "src/lib.rs"),
                target("wire", TargetKind::Test, "tests/wire.rs"),
            ],
        );
        node.kind = NodeKind::FirstParty {
            relative_path: relative_path.to_owned(),
        };
        node.manifest_path = pkg.join("Cargo.toml");
        (dir, node)
    }

    #[test]
    fn test_first_party_sources_compile_at_their_checkout_paths() {
        let (_dir, node) = first_party_package(
            "conta/wire",
            &[
                "src/lib.rs",
                "tests/wire.rs",
                "testdata/snapshots/a__b.snap",
            ],
        );
        let rules = buckify_root_node(&node, &test_ctx());
        let content = gen_buck_content(&rules);

        let lib = rules
            .iter()
            .find_map(|r| match r {
                Rule::RustLibrary(l) => Some(l),
                _ => None,
            })
            .expect("rust_library");
        // file!() becomes `conta/wire/src/lib.rs`: the prelude places the sources at
        // their repository paths and remaps the sources directory away.
        assert_eq!(lib.crate_root, "src/lib.rs");
        assert!(
            content.contains("    srcs = glob([\"**/**\"]),\n"),
            "{content}"
        );
        assert!(!content.contains("crate_root = \"vendor/"), "{content}");

        // cargo_manifest still reads the vendor filegroup.
        assert!(content.contains("    vendor = \":vendor\",\n"), "{content}");

        for test in ["unittest", "wire"] {
            let t = find_test(&rules, test);
            // The runtime CARGO_MANIFEST_DIR is the prelude's to write.
            assert!(t.run_env.is_empty());
            assert_eq!(
                t.resources.as_ref().map(|g| g.include.clone()),
                Some(Set::from(["**/**".to_owned()]))
            );
        }
        assert_eq!(find_test(&rules, "wire").crate_root, "tests/wire.rs");
        assert!(
            content.contains("    resources = glob([\"**/**\"]),\n"),
            "{content}"
        );
        assert!(!content.contains("run_env"), "{content}");
    }

    #[test]
    fn test_test_resources_do_not_depend_on_existing_files() {
        // No snapshot or data file yet: the tests still declare the package's files,
        // so the first snapshot (or a source file a test reads, e.g. `src/generated`)
        // is an input without regenerating the BUCK file.
        let (_dir, node) =
            first_party_package("conta/inspect/render", &["src/lib.rs", "tests/wire.rs"]);
        let rules = buckify_root_node(&node, &test_ctx());
        let before = gen_buck_content(&rules);
        for test in ["unittest", "wire"] {
            assert_eq!(
                find_test(&rules, test)
                    .resources
                    .as_ref()
                    .map(|g| g.include.clone()),
                Some(Set::from(["**/**".to_owned()]))
            );
        }
        let pkg = node.manifest_path.parent().unwrap().to_owned();
        std::fs::create_dir_all(pkg.join("src/snapshots")).unwrap();
        std::fs::write(pkg.join("src/snapshots/x.snap"), "").unwrap();
        assert_eq!(
            gen_buck_content(&buckify_root_node(&node, &test_ctx())),
            before
        );
    }

    #[test]
    fn test_includes_declared_through_repository_mapped_srcs() {
        // As text/glyph_vocab: `src/internal.rs` includes `../vocab/bpe-52.toml`, and
        // `vocab/` is its own Buck package that exports the file; `src/types.rs`
        // includes a file of another package through `../`.
        let (_dir, node) = first_party_package(
            "text/glyph_vocab",
            &[
                "src/lib.rs",
                "tests/wire.rs",
                "vocab/BUCK",
                "vocab/bpe-52.toml",
            ],
        );
        let pkg = node.manifest_path.parent().unwrap().to_owned();
        std::fs::write(
            pkg.join("src/internal.rs"),
            "pub const A: &str = include_str!(\"../vocab/bpe-52.toml\");",
        )
        .unwrap();
        std::fs::write(
            pkg.join("src/types.rs"),
            "include!(\"../../../callosum/client/src/types/e.rs\");",
        )
        .unwrap();
        assert_eq!(
            super::super::includes::unprovided_includes(&pkg)
                .into_iter()
                .map(|i| (i.resolved, i.kind))
                .collect::<Vec<_>>(),
            vec![
                ("vocab/bpe-52.toml".to_owned(), IncludeGap::NestedPackage),
                (
                    "../../callosum/client/src/types/e.rs".to_owned(),
                    IncludeGap::OutsidePackage
                ),
            ]
        );

        let package = Utf8Path::new("text/glyph_vocab");
        let written = |entries: &[(&str, &str)]| -> std::collections::BTreeMap<String, String> {
            entries
                .iter()
                .map(|(label, path)| (label.to_string(), path.to_string()))
                .collect()
        };
        let declared = written(&[
            (
                "//text/glyph_vocab/vocab:compiler_input/bpe-52.toml",
                "vocab/bpe-52.toml",
            ),
            (
                "//callosum/client:src/types/e.rs",
                "../../callosum/client/src/types/e.rs",
            ),
        ]);
        assert_eq!(
            repository_mapped_srcs("text_glyph_vocab", &declared, &pkg, package).unwrap(),
            written(&[
                (
                    "//text/glyph_vocab/vocab:compiler_input/bpe-52.toml",
                    "text/glyph_vocab/vocab/bpe-52.toml",
                ),
                (
                    "//callosum/client:src/types/e.rs",
                    "callosum/client/src/types/e.rs",
                ),
            ])
        );

        for (refused, why) in [
            (written(&[("//x:a", "/abs/a.rs")]), "is not a relative path"),
            (
                written(&[("//x:a", "../../../a.rs")]),
                "leaves the repository",
            ),
            (written(&[("//x:a", ".")]), "is the package directory"),
            (
                written(&[("//x:a", "..")]),
                "`text` is a directory above the package `text/glyph_vocab`",
            ),
            (written(&[("//x:a", "src/lib.rs")]), "own sources"),
            (
                written(&[("//x:a", "src")]),
                "is a directory of the package's own sources",
            ),
            (
                written(&[("//x:a", "src/lib.rs/x.rs")]),
                "a file of the package's own sources",
            ),
            (
                written(&[("//x:a", "../x/a.rs"), ("//x:b", "../x/./a.rs")]),
                "is also the destination of `//x:a`",
            ),
            (
                written(&[("//x:a", "../x/a"), ("//x:b", "../x/a/b.rs")]),
                "`text/x/a/b.rs` is below `text/x/a`, the destination of `//x:a`",
            ),
        ] {
            let error = repository_mapped_srcs("text_glyph_vocab", &refused, &pkg, package)
                .unwrap_err()
                .to_string();
            assert!(
                error.starts_with("`[fixups.text_glyph_vocab] mapped_srcs`: `//x:")
                    && error.contains(why),
                "{error}"
            );
        }
    }

    #[test]
    fn test_host_variant_emits_host_rules() {
        let lib = mock_target("json", TargetKind::Lib);
        let build = mock_target("build-script-build", TargetKind::CustomBuild);
        let mut node = mock_node("json", vec![lib, build]);
        let linux = |features: &[&str]| {
            std::collections::BTreeMap::from([(
                "linux-x86_64".to_owned(),
                features.iter().map(|f| f.to_string()).collect::<Set<_>>(),
            )])
        };
        node.platform_features = crate::platform_features::PlatformResolution {
            features: linux(&["std"]),
            deps: crate::platform_features::Edges {
                normal: linux(&[]),
                ..Default::default()
            },
            host_variant: Some(crate::platform_features::HostVariant {
                features: linux(&["preserve_order", "std"]),
                deps: crate::platform_features::Edges {
                    normal: linux(&[]),
                    ..Default::default()
                },
            }),
            ..Default::default()
        };

        let rules = buckify_root_node(&node, &test_ctx());
        let library = |name: &str| {
            rules
                .iter()
                .find_map(|r| match r {
                    Rule::RustLibrary(l) if l.name == name => Some(l),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("rust_library {name}"))
        };
        assert_eq!(library("json").features, Set::from(["std".to_owned()]));
        assert_eq!(
            library("json").env["OUT_DIR"],
            "$(location :build-script-run[out_dir])"
        );
        let host = library("json-host");
        assert_eq!(
            host.features,
            Set::from(["preserve_order".to_owned(), "std".to_owned()])
        );
        assert_eq!(
            host.env["OUT_DIR"],
            "$(location :build-script-host-run[out_dir])"
        );
        assert!(
            host.rustc_flags
                .contains(&"@$(location :build-script-host-run[rustc_flags])".to_owned())
        );
        assert!(
            !host
                .rustc_flags
                .contains(&"@$(location :build-script-run[rustc_flags])".to_owned())
        );

        let run = rules
            .iter()
            .find_map(|r| match r {
                Rule::BuildscriptRun(b) if b.name == "build-script-host-run" => Some(b),
                _ => None,
            })
            .expect("host build script run");
        assert_eq!(run.buildscript_rule, ":build-script-host-build");
        assert_eq!(
            run.features,
            Set::from(["preserve_order".to_owned(), "std".to_owned()])
        );
        assert!(
            rules
                .iter()
                .any(|r| matches!(r, Rule::RustBinary(b) if b.name == "build-script-host-build"))
        );

        // Without a host variant nothing extra is emitted.
        node.platform_features.host_variant = None;
        let rules = buckify_root_node(&node, &test_ctx());
        assert!(!gen_buck_content(&rules).contains("-host"));
    }

    /// A registry package with a library target only.
    fn registry_dep_node() -> BuckalNode {
        let manifest_dir = Utf8PathBuf::from("/registry/dep-1.0.0");
        BuckalNode {
            package_id: PackageId {
                repr: "registry+https://github.com/rust-lang/crates.io-index#dep@1.0.0".to_owned(),
            },
            name: "dep".to_owned(),
            version: "1.0.0".to_owned(),
            features: vec![],
            platform_features: Default::default(),
            kind: NodeKind::ThirdParty,
            edition: Edition::E2021,
            manifest_path: manifest_dir.join("Cargo.toml"),
            targets: vec![BuckalTarget {
                name: "dep".to_owned(),
                kind: vec![TargetKind::Lib],
                src_path: manifest_dir.join("src/lib.rs"),
                doctest: true,
                required_features: Vec::new(),
                test: true,
            }],
            source: Some("registry+https://github.com/rust-lang/crates.io-index".to_owned()),
            links: None,
            manifest_inputs: Default::default(),
            checksum: Some("0".repeat(64)),
        }
    }

    fn package_macro_ctx(kwargs: &[(&str, crate::config::MacroArg)]) -> BuckalContext {
        let mut ctx = test_ctx();
        ctx.repo_config.package_macro = crate::config::PackageMacroConfig {
            bzl: "//buck2:source_tree_inputs.bzl".to_owned(),
            function: "declare_source_tree_inputs".to_owned(),
            first_party: true,
            first_party_kwargs: kwargs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
            ..Default::default()
        };
        ctx
    }

    #[test]
    fn test_package_macro_is_called_once_in_a_first_party_package() {
        let (_dir, node) = first_party_package("sealed_source", &["src/lib.rs", "tests/wire.rs"]);
        let content = gen_buck_content(&buckify_root_node(&node, &package_macro_ctx(&[])));
        assert!(
            content.contains(&format!(
                "{PACKAGE_MACRO_MARKER}\nload(\"//buck2:source_tree_inputs.bzl\", \"declare_source_tree_inputs\")\n"
            )),
            "{content}"
        );
        assert!(
            content.contains(&format!(
                "{PACKAGE_MACRO_MARKER}\ndeclare_source_tree_inputs()\n"
            )),
            "{content}"
        );
        assert_eq!(content.matches("declare_source_tree_inputs()").count(), 1);
        // After the generated loads, and after the generated rules.
        let load = content.find("load(\"//buck2:").unwrap();
        assert!(content.find("load(\"@buckal//:wrapper.bzl\"").unwrap() < load);
        assert!(
            content.rfind("rust_test(").unwrap()
                < content.find("declare_source_tree_inputs()").unwrap()
        );
    }

    #[test]
    fn test_package_macro_call_carries_its_keyword_arguments() {
        use crate::config::MacroArg;
        let (_dir, node) = first_party_package("pkg", &["src/lib.rs", "tests/wire.rs"]);
        let ctx = package_macro_ctx(&[
            ("whole_repository_only", MacroArg::Bool(true)),
            ("cell_path", MacroArg::Str("tool\"chains".to_owned())),
            ("depth", MacroArg::Int(2)),
        ]);
        let rules = buckify_root_node(&node, &ctx);
        let call = rules
            .iter()
            .find_map(|r| match r {
                Rule::PackageMacro(m) => Some(m),
                _ => None,
            })
            .expect("package macro");
        assert_eq!(call.function, "declare_source_tree_inputs");
        assert_eq!(call.bzl, "//buck2:source_tree_inputs.bzl");
        assert!(call.load);
        let content = gen_buck_content(&rules);
        let start = content
            .find(&format!(
                "{PACKAGE_MACRO_MARKER}\ndeclare_source_tree_inputs("
            ))
            .unwrap();
        let text = &content[start..];
        let text = &text[..text.find("\n)\n").unwrap() + 3];
        assert_eq!(
            text,
            format!(
                "{PACKAGE_MACRO_MARKER}\ndeclare_source_tree_inputs(\n    cell_path = \"tool\\\"chains\",\n    depth = 2,\n    whole_repository_only = True,\n)\n"
            ),
            "{content}"
        );
    }

    #[test]
    fn test_no_package_macro_call_unless_configured() {
        let (_dir, node) = first_party_package("pkg", &["src/lib.rs", "tests/wire.rs"]);
        let plain = gen_buck_content(&buckify_root_node(&node, &test_ctx()));
        assert!(!plain.contains(PACKAGE_MACRO_MARKER), "{plain}");
        assert!(!plain.contains("declare_source_tree_inputs"), "{plain}");

        // Configured, but not for first-party packages.
        let mut ctx = package_macro_ctx(&[]);
        ctx.repo_config.package_macro.first_party = false;
        assert_eq!(gen_buck_content(&buckify_root_node(&node, &ctx)), plain);
    }

    #[test]
    fn test_package_macro_is_not_called_in_third_party_packages_unless_configured() {
        let plain = buckify_dep_node(&registry_dep_node(), &test_ctx());
        // The first-party call does not reach third-party packages.
        let rules = buckify_dep_node(&registry_dep_node(), &package_macro_ctx(&[]));
        assert!(rules.iter().any(|r| matches!(r, Rule::RustLibrary(_))));
        assert!(!rules.iter().any(|r| matches!(r, Rule::PackageMacro(_))));
        assert_eq!(gen_buck_content(&rules), gen_buck_content(&plain));
    }

    #[test]
    fn test_package_macro_is_called_in_third_party_packages_with_their_arguments() {
        use crate::config::MacroArg;
        let mut ctx = package_macro_ctx(&[("first_only", MacroArg::Bool(true))]);
        ctx.repo_config.package_macro.third_party = true;
        ctx.repo_config
            .package_macro
            .third_party_kwargs
            .insert("whole_repository_only".to_owned(), MacroArg::Bool(true));
        let content = gen_buck_content(&buckify_dep_node(&registry_dep_node(), &ctx));
        assert!(content.starts_with(GENERATED_HEADER), "{content}");
        assert_eq!(
            content
                .matches(&format!(
                    "{PACKAGE_MACRO_MARKER}\nload(\"//buck2:source_tree_inputs.bzl\", \"declare_source_tree_inputs\")\n"
                ))
                .count(),
            1,
            "{content}"
        );
        // A call with arguments is written one argument per line.
        assert!(
            content.contains(&format!(
                "{PACKAGE_MACRO_MARKER}\ndeclare_source_tree_inputs(\n    whole_repository_only = True,\n)\n"
            )),
            "{content}"
        );
        assert!(!content.contains("first_only"), "{content}");
        assert_eq!(content.matches("declare_source_tree_inputs(").count(), 1);
    }

    #[test]
    fn test_package_macro_is_called_in_a_third_party_package_with_no_rules() {
        // A proc-macro package no configured platform builds gets no rules, but
        // its BUCK file is still written, so it still calls the macro.
        let mut node = registry_dep_node();
        node.targets[0].kind = vec![TargetKind::ProcMacro];
        let mut ctx = package_macro_ctx(&[]);
        ctx.repo_config.feature_platforms.insert(
            "linux-x86_64".to_owned(),
            "x86_64-unknown-linux-gnu".to_owned(),
        );
        ctx.repo_config.package_macro.third_party = true;
        // Not a workspace member (with no member list, every package is one).
        ctx.workspace_members = Some(Default::default());
        assert!(is_proc_macro_built_nowhere(&node, &ctx));
        let rules = buckify_dep_node(&node, &ctx);
        assert_eq!(rules.len(), 1);
        assert!(matches!(&rules[0], Rule::PackageMacro(_)));
    }

    /// A node with `wasm_variants` entry `key` for the graph root `foo`, whose
    /// module is its binary `foo-app`, and the variant's rules.
    fn root_module_rules(key: &str, wasm_platform: Option<&str>) -> Vec<Rule> {
        use crate::platform_features::{WasmBin, WasmVariant};
        let lib = mock_target("foo", TargetKind::Lib);
        let bin = mock_target("foo-app", TargetKind::Bin);
        let mut node = mock_node("foo", vec![lib.clone(), bin]);
        node.platform_features.wasm_variants.insert(
            key.to_owned(),
            WasmVariant {
                platform: "linux-x86_64".to_owned(),
                root: true,
                bin: Some(WasmBin {
                    name: "foo-app".to_owned(),
                    rustc_flags: vec!["-Clto=thin".to_owned()],
                }),
                ..Default::default()
            },
        );
        let mut ctx = test_ctx();
        ctx.repo_config.wasm.platform = wasm_platform.map(str::to_owned);
        wasm_variant_rules(
            &node,
            &lib,
            "foo",
            &Utf8PathBuf::from("/nonexistent-buckal-test-package"),
            &ctx,
        )
    }

    #[test]
    fn test_a_native_module_is_its_binary_with_the_graph_library_and_no_alias() {
        let rules = root_module_rules("native:foo", None);
        let names: Vec<&str> = rules
            .iter()
            .map(|rule| match rule {
                Rule::RustLibrary(r) => r.name.as_str(),
                Rule::RustBinary(r) => r.name.as_str(),
                Rule::ConfiguredAlias(r) => r.name.as_str(),
                _ => "other",
            })
            .collect();
        assert_eq!(names, ["foo-native-foo", "foo-app-native-foo"]);
        let Some(Rule::RustBinary(binary)) = rules.get(1) else {
            panic!("the module is a rust_binary: {names:?}");
        };
        assert!(binary.deps.contains(":foo-native-foo"));
        assert!(binary.rustc_flags.contains(&"-Clto=thin".to_owned()));
    }

    #[test]
    fn test_a_wasm_binary_module_keeps_its_wasm_names_and_alias() {
        let rules = root_module_rules("foo", Some("root//platforms:wasm32"));
        let alias = rules.iter().find_map(|rule| match rule {
            Rule::ConfiguredAlias(a) => Some(a),
            _ => None,
        });
        let alias = alias.expect("a wasm binary module gets its alias");
        assert_eq!(alias.name, "bin-wasm-wasm32");
        assert_eq!(alias.actual, ":foo-app-wasm-foo");
        assert!(
            rules
                .iter()
                .any(|rule| matches!(rule, Rule::RustLibrary(r) if r.name == "foo-wasm-foo"))
        );
    }

    #[test]
    fn test_a_proc_macro_only_a_native_graph_builds_gets_its_variant_alone() {
        use crate::platform_features::WasmVariant;
        // A proc-macro no configured platform builds in the workspace resolution,
        // which a native graph builds: only its variant is emitted, and none of
        // its main rules (whose exec dependency no platform would resolve).
        let mut node = registry_dep_node();
        node.targets[0].kind = vec![TargetKind::ProcMacro];
        node.platform_features.wasm_variants.insert(
            "native:app".to_owned(),
            WasmVariant {
                platform: "linux-x86_64".to_owned(),
                ..Default::default()
            },
        );
        let mut ctx = test_ctx();
        ctx.repo_config.feature_platforms.insert(
            "linux-x86_64".to_owned(),
            "x86_64-unknown-linux-gnu".to_owned(),
        );
        ctx.workspace_members = Some(Default::default());
        assert!(!is_proc_macro_built_nowhere(&node, &ctx));
        let rules = buckify_dep_node(&node, &ctx);
        let libraries: Vec<&str> = rules
            .iter()
            .filter_map(|rule| match rule {
                Rule::RustLibrary(r) => Some(r.name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(libraries, ["dep-native-app"]);
    }
}
