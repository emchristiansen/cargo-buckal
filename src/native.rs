//! Native binaries built from their own Cargo graph (`[native]` in `buckal.toml`).
//!
//! A package declaring `[package.metadata.buck2.native]` (`bin`, `features`,
//! `profile`) is built as Cargo builds `cargo build -p <package> --bin <bin>
//! --target <triple> --features <features> --profile <profile>`: with its own
//! feature unification, which the workspace's does not reach. Dioxus's `server`
//! feature, for one, is enabled only by a fullstack app's `server` feature, so the
//! workspace graph compiles neither the app's server code nor the `server` side of
//! the dioxus crates.
//!
//! It reuses the wasm modules' machinery ([`crate::wasm`]) with the native triple
//! and its `feature_platforms` name: every library of the graph gets a
//! `<lib>-native-<package>` variant (its build script `build-script-native-<package>`),
//! and the package's binary `bin` becomes `<bin>-native-<package>`, compiled with
//! the graph's dependencies, the package's own library as the graph's variant, and
//! the profile's flags (with the link-time ones). It is a plain target-platform
//! rule: there is no `configured_alias`, since the triple is the one the default
//! target platform builds for.
//!
//! The variants are kept among a node's `wasm_variants` under the module key
//! `native.<package>` ([`native_module_key`]); [`native_package`] recognises such a
//! key, and the rule names drop the `native.` prefix.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Context, Result, bail};
use cargo_metadata::{Package, PackageId};

use crate::platform_features::{
    PackageGraphHostLib, WasmBin, WasmVariant, resolve_package_graph_with_host,
};
use crate::wasm::profile_flags;

/// The prefix of a native module's key (a package name holds no `.`).
pub const NATIVE_KEY_PREFIX: &str = "native.";

/// The profile a declaration builds with when it names none.
pub const DEFAULT_PROFILE: &str = "dev";

/// The module key of `package`'s native binary: `native.<package>`.
pub fn native_module_key(package: &str) -> String {
    format!("{NATIVE_KEY_PREFIX}{package}")
}

/// The package of a native module key, or `None` for a wasm module key.
pub fn native_package(key: &str) -> Option<&str> {
    key.strip_prefix(NATIVE_KEY_PREFIX)
}

/// A package's `[package.metadata.buck2.native]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeDeclaration {
    /// The binary target built from the graph.
    pub bin: String,
    /// The graph's exact features.
    pub features: Vec<String>,
    /// The Cargo profile ([`DEFAULT_PROFILE`] when not given).
    pub profile: String,
}

/// `[package.metadata.buck2.native]` of `package`, if declared.
pub fn native_declaration(package: &Package) -> Result<Option<NativeDeclaration>> {
    let Some(native) = package.metadata.get("buck2").and_then(|b| b.get("native")) else {
        return Ok(None);
    };
    let where_ = format!("`{}`: `[package.metadata.buck2.native]`", package.name);
    let table = native
        .as_object()
        .with_context(|| format!("{where_} is not a table"))?;
    if let Some(key) = table
        .keys()
        .find(|k| !["bin", "features", "profile"].contains(&k.as_str()))
    {
        bail!("{where_}: unknown key `{key}` (it has `bin`, `features` and `profile`)");
    }
    let bin = table
        .get("bin")
        .with_context(|| format!("{where_}: `bin` is required (the binary target it builds)"))?
        .as_str()
        .with_context(|| format!("{where_} `bin` is not a string"))?
        .to_owned();
    if !package
        .targets
        .iter()
        .any(|t| t.name == bin && t.kind.contains(&cargo_metadata::TargetKind::Bin))
    {
        bail!("{where_} `bin` names `{bin}`, which is no binary target of the package");
    }
    let features = match table.get("features") {
        None => Vec::new(),
        Some(list) => list
            .as_array()
            .and_then(|items| {
                items
                    .iter()
                    .map(|f| f.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
            })
            .with_context(|| format!("{where_} `features` is not a list of strings"))?,
    };
    let profile = match table.get("profile") {
        None => DEFAULT_PROFILE.to_owned(),
        Some(profile) => profile
            .as_str()
            .with_context(|| format!("{where_} `profile` is not a string"))?
            .to_owned(),
    };
    Ok(Some(NativeDeclaration {
        bin,
        features,
        profile,
    }))
}

/// The features the packages in `modules` declare, as `<package>/<feature>`: what
/// `cargo metadata` needs for the workspace's resolve to contain every edge and
/// package of their own graphs (a dependency only their features enable, such as
/// axum's `axum-macros` under its `macros`, is otherwise no edge of the resolve,
/// and its variants would not depend on it). A package that is no member, or
/// declares nothing, is left to [`resolve_native_modules`] to refuse.
pub fn declared_native_features(
    modules: &[String],
    packages: &[Package],
    members: &[PackageId],
) -> Result<Vec<String>> {
    let mut features = Vec::new();
    for module in modules {
        let Some(package) = packages
            .iter()
            .find(|p| p.name.as_str() == module && members.contains(&p.id))
        else {
            continue;
        };
        if let Some(declaration) = native_declaration(package)? {
            features.extend(
                declaration
                    .features
                    .iter()
                    .map(|feature| format!("{module}/{feature}")),
            );
        }
    }
    Ok(features)
}

/// What [`resolve_native_modules`] resolves: the variants, and the host-context
/// libraries of every graph (proc-macros and what they use), merged by package.
#[derive(Debug, Default)]
pub struct NativeModules {
    /// The `<lib>-native-<package>` variants, by package and module key.
    pub variants: HashMap<PackageId, BTreeMap<String, WasmVariant>>,
    /// The graphs' host-context libraries. A proc-macro that only such a graph
    /// uses is built nowhere else, so it takes this resolution on the execution
    /// platform; without it, it gets no rules and its users no edge to it.
    pub host: HashMap<PackageId, PackageGraphHostLib>,
}

/// The `<lib>-native-<package>` variants of every package in `modules` (package
/// names), by package and module key ([`native_module_key`]): each package's own
/// graph for `triple`, whose `feature_platforms` name is `platform`.
pub fn resolve_native_modules(
    modules: &[String],
    triple: &str,
    platform: &str,
    manifest_path: Option<&str>,
    packages: &HashMap<PackageId, Package>,
    members: &BTreeMap<String, PackageId>,
) -> Result<NativeModules> {
    let mut variants: HashMap<PackageId, BTreeMap<String, WasmVariant>> = HashMap::new();
    let mut host: HashMap<PackageId, PackageGraphHostLib> = HashMap::new();
    let mut seen = BTreeSet::new();
    for module in modules {
        if !seen.insert(module) {
            bail!("`[native] packages`: `{module}` is listed twice");
        }
        let Some(id) = members.get(module) else {
            bail!("`[native] packages`: `{module}` is no member of the workspace");
        };
        let Some(declaration) = native_declaration(&packages[id])? else {
            bail!("`[native] packages`: `{module}` declares no `[package.metadata.buck2.native]`");
        };
        let key = native_module_key(module);
        let (graph, host_libs) = resolve_package_graph_with_host(
            manifest_path,
            packages,
            module,
            &declaration.features,
            &declaration.profile,
            triple,
        )?;
        for (pkg, lib) in host_libs {
            let merged = host.entry(pkg).or_insert_with(|| PackageGraphHostLib {
                features: Default::default(),
                normal: Default::default(),
                build: Default::default(),
            });
            merged.features.extend(lib.features);
            merged.normal.extend(lib.normal);
            merged.build.extend(lib.build);
        }
        if !graph.contains_key(id) {
            bail!(
                "`[native] packages`: `{module}`'s own graph does not compile its library for {triple}"
            );
        }
        for (pkg, lib) in graph {
            let root = &pkg == id;
            let (rustc_flags, root_flags) = profile_flags(&lib.profile)
                .with_context(|| format!("`[native] packages`: `{key}`: `{pkg}`"))?;
            let bin = root.then(|| WasmBin {
                name: declaration.bin.clone(),
                rustc_flags: rustc_flags.iter().cloned().chain(root_flags).collect(),
            });
            variants.entry(pkg).or_default().insert(
                key.clone(),
                WasmVariant {
                    platform: platform.to_owned(),
                    features: lib.features,
                    normal: lib.normal,
                    build: lib.build,
                    rustc_flags,
                    root,
                    bin,
                },
            );
        }
    }
    Ok(NativeModules { variants, host })
}

#[cfg(test)]
mod tests {
    use super::{native_module_key, native_package};

    #[test]
    fn test_native_module_keys_round_trip_and_stay_apart_from_wasm_keys() {
        assert_eq!(native_module_key("ccc_web_dx"), "native.ccc_web_dx");
        assert_eq!(native_package("native.ccc_web_dx"), Some("ccc_web_dx"));
        // A wasm module key is a package name, or `<package>.<variant>`.
        assert_eq!(native_package("ccc_web_dx"), None);
        assert_eq!(native_package("observatory_site.voice"), None);
    }
}
