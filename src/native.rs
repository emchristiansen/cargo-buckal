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
//! The graph's host-context libraries (build dependencies, proc-macros and what
//! they use) get the same variants: the triple is the host's, so one variant per
//! library serves both contexts, with the union of the two contexts' features
//! and dependencies (features are additive), and every dependency of a variant
//! rule, a host-context one too, is the dependency's variant. A proc-macro only
//! such a graph uses, which no other build compiles, then has its variant and no
//! other rules.
//!
//! The variants are kept among a node's `wasm_variants` under the module key
//! `native:<package>` ([`native_module_key`]); [`native_package`] recognises such a
//! key, and the rule names drop the `native:` prefix.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Context, Result, bail};
use cargo_metadata::{Package, PackageId};

use crate::platform_features::{
    PackageGraphHostLib, WasmBin, WasmVariant, resolve_package_graph_with_host,
};
use crate::wasm::profile_flags;

/// The prefix of a native module's key. No wasm module key can start with it: a
/// wasm key is a package name, or `<package>.<variant>`, and neither a package
/// name nor a variant name holds a `:`.
pub const NATIVE_KEY_PREFIX: &str = "native:";

/// The profile a declaration builds with when it names none.
pub const DEFAULT_PROFILE: &str = "dev";

/// The module key of `package`'s native binary: `native:<package>`.
pub fn native_module_key(package: &str) -> String {
    format!("{NATIVE_KEY_PREFIX}{package}")
}

/// The package of a native module key, or `None` for a wasm module key.
pub fn native_package(key: &str) -> Option<&str> {
    key.strip_prefix(NATIVE_KEY_PREFIX)
}

/// The triple host compilations are built for: `[platforms] execution`'s
/// `feature_platforms` triple, or else rustc's host.
pub fn host_triple(config: &crate::config::RepoConfig) -> Result<String> {
    if let Some(execution) = &config.platforms.execution {
        return config
            .feature_platforms
            .get(execution)
            .cloned()
            .with_context(|| {
                format!("`[platforms] execution` names `{execution}`, which `feature_platforms` does not")
            });
    }
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    let output = std::process::Command::new(&rustc)
        .arg("-vV")
        .output()
        .with_context(|| format!("failed to run `{rustc} -vV`"))?;
    let text = String::from_utf8(output.stdout)?;
    text.lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(str::to_owned)
        .with_context(|| format!("`{rustc} -vV` names no host"))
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
) -> Result<HashMap<PackageId, BTreeMap<String, WasmVariant>>> {
    let mut variants: HashMap<PackageId, BTreeMap<String, WasmVariant>> = HashMap::new();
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
        for (pkg, lib) in host_libs {
            merge_host_lib(&mut variants, pkg, &key, lib, platform)?;
        }
    }
    Ok(variants)
}

/// Add a host-context library of `key`'s graph to its variants: into the target
/// variant's features and dependencies where the graph also builds it for the
/// target, or as a variant of its own, with its host unit's profile flags.
fn merge_host_lib(
    variants: &mut HashMap<PackageId, BTreeMap<String, WasmVariant>>,
    pkg: PackageId,
    key: &str,
    lib: PackageGraphHostLib,
    platform: &str,
) -> Result<()> {
    let by_module = variants.entry(pkg.clone()).or_default();
    if let Some(variant) = by_module.get_mut(key) {
        variant.features.extend(lib.features);
        variant.normal.extend(lib.normal);
        variant.build.extend(lib.build);
        return Ok(());
    }
    let profile = lib
        .profile
        .with_context(|| format!("`[native] packages`: `{key}`: Cargo's unit graph gives the host unit of `{pkg}` no profile"))?;
    let (rustc_flags, _) = profile_flags(&profile)
        .with_context(|| format!("`[native] packages`: `{key}`: `{pkg}`"))?;
    by_module.insert(
        key.to_owned(),
        WasmVariant {
            platform: platform.to_owned(),
            features: lib.features,
            normal: lib.normal,
            build: lib.build,
            rustc_flags,
            root: false,
            bin: None,
        },
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, HashMap};

    use cargo_metadata::PackageId;

    use super::{declared_native_features, merge_host_lib, native_module_key, native_package};
    use crate::platform_features::{PackageGraphHostLib, UnitProfile, WasmVariant};

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn id(name: &str) -> PackageId {
        PackageId {
            repr: format!("registry+https://github.com/rust-lang/crates.io-index#{name}@1.0.0"),
        }
    }

    /// Cargo's build-override profile for host units in a release build.
    fn host_profile() -> UnitProfile {
        serde_json::from_value(serde_json::json!({
            "opt_level": "0", "lto": "false", "codegen_units": 256, "debuginfo": 0,
            "debug_assertions": false, "overflow_checks": false, "incremental": false,
            "panic": "unwind", "strip": {"resolved": "None"}
        }))
        .unwrap()
    }

    #[test]
    fn test_a_host_library_joins_its_target_variant_or_gets_its_own() {
        let mut variants: HashMap<PackageId, BTreeMap<String, WasmVariant>> = HashMap::new();
        // `syn` is in the graph's target context with `full`.
        variants.entry(id("syn")).or_default().insert(
            "native:app".to_owned(),
            WasmVariant {
                platform: "linux-x86_64".to_owned(),
                features: set(&["full"]),
                normal: set(&["proc-macro2"]),
                rustc_flags: vec!["-Copt-level=3".to_owned()],
                ..Default::default()
            },
        );
        // The host context also builds `syn`, with `extra-traits`: one variant,
        // the union of both, keeping the target's flags.
        merge_host_lib(
            &mut variants,
            id("syn"),
            "native:app",
            PackageGraphHostLib {
                features: set(&["extra-traits"]),
                normal: set(&["quote"]),
                build: BTreeSet::new(),
                profile: Some(host_profile()),
            },
            "linux-x86_64",
        )
        .unwrap();
        let syn = &variants[&id("syn")]["native:app"];
        assert_eq!(syn.features, set(&["extra-traits", "full"]));
        assert_eq!(syn.normal, set(&["proc-macro2", "quote"]));
        assert_eq!(syn.rustc_flags, ["-Copt-level=3"]);

        // A proc-macro only the host context builds gets a variant of its own, with
        // its host unit's profile flags.
        merge_host_lib(
            &mut variants,
            id("pm"),
            "native:app",
            PackageGraphHostLib {
                features: set(&["default"]),
                normal: set(&["syn"]),
                build: BTreeSet::new(),
                profile: Some(host_profile()),
            },
            "linux-x86_64",
        )
        .unwrap();
        let pm = &variants[&id("pm")]["native:app"];
        assert_eq!(pm.features, set(&["default"]));
        assert_eq!(pm.normal, set(&["syn"]));
        assert!(!pm.root && pm.bin.is_none());
        assert!(
            pm.rustc_flags.contains(&"-Copt-level=0".to_owned()),
            "{:?}",
            pm.rustc_flags
        );
    }

    #[test]
    fn test_declared_native_features_reach_cargo_metadata() {
        // `app` declares `server`, which alone enables its optional `extra`: the
        // features `cargo metadata` resolves with are `app/server`, and with them the
        // resolve has the edge `app -> extra`, which it otherwise lacks.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |path: &str, content: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        };
        write(
            "Cargo.toml",
            "[workspace]\nresolver = \"2\"\nmembers = [\"app\", \"extra\"]\n",
        );
        write(
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [features]\nserver = [\"dep:extra\"]\n\
             [dependencies]\nextra = { path = \"../extra\", optional = true }\n\
             [package.metadata.buck2.native]\nbin = \"app-server\"\nfeatures = [\"server\"]\n",
        );
        write("app/src/lib.rs", "");
        write("app/src/bin/app-server.rs", "fn main() {}\n");
        write(
            "extra/Cargo.toml",
            "[package]\nname = \"extra\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write("extra/src/lib.rs", "");
        let metadata = |features: &[String]| {
            let mut command = cargo_metadata::MetadataCommand::new();
            command
                .manifest_path(root.join("Cargo.toml"))
                .other_options(vec!["--offline".to_owned()]);
            if !features.is_empty() {
                command.features(cargo_metadata::CargoOpt::SomeFeatures(features.to_vec()));
            }
            command.exec().expect("cargo metadata")
        };
        let plain = metadata(&[]);
        let features = declared_native_features(
            &["app".to_owned()],
            &plain.packages,
            &plain.workspace_members,
        )
        .unwrap();
        assert_eq!(features, ["app/server"]);
        let app_deps = |metadata: &cargo_metadata::Metadata| {
            let resolve = metadata.resolve.as_ref().unwrap();
            let app = plain
                .packages
                .iter()
                .find(|p| p.name.as_str() == "app")
                .unwrap()
                .id
                .clone();
            resolve
                .nodes
                .iter()
                .find(|n| n.id == app)
                .unwrap()
                .deps
                .iter()
                .map(|d| d.name.clone())
                .collect::<Vec<_>>()
        };
        assert!(app_deps(&plain).is_empty());
        assert_eq!(app_deps(&metadata(&features)), ["extra"]);
    }

    #[test]
    fn test_native_module_keys_round_trip_and_stay_apart_from_wasm_keys() {
        assert_eq!(native_module_key("ccc_web_dx"), "native:ccc_web_dx");
        assert_eq!(native_package("native:ccc_web_dx"), Some("ccc_web_dx"));
        // A wasm package literally named `native` with a variant is a wasm key.
        assert_eq!(native_package("native.voice"), None);
        // A wasm module key is a package name, or `<package>.<variant>`.
        assert_eq!(native_package("ccc_web_dx"), None);
        assert_eq!(native_package("observatory_site.voice"), None);
    }
}
