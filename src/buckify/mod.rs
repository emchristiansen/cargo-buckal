mod actions;
pub mod cross;
mod deps;
mod emit;
mod includes;
mod rules;
pub mod tables;
mod windows;

pub(crate) use actions::package_output_path;
pub(crate) use emit::{ManifestInputs, standalone_source_owners};
pub(crate) use includes::{normalize, repository_path, unprovided_includes};
pub(crate) use rules::{TestEnvDeclaration, test_env_declarations, validate_prepared_mapped_srcs};
pub use rules::{
    buckify_dep_node, buckify_root_node, gen_buck_content, gen_buck_content_preserving,
    vendor_package,
};
