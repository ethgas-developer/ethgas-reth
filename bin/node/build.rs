//! Stamps this binary's build data (commit, build time, target, features and profile) for the
//! version data that reth reports.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    reth_node_version_build::emit_version_metadata()
}
