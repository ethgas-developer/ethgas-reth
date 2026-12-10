//! Build-time version information and the version metrics gauge.

use metrics::gauge;
use reth_node_core::version::{
    RethCliVersionConsts, try_init_version_metadata, unknown_version_metadata,
};

/// Encapsulates versioning utilities for `ETHGas` binaries.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Version;

impl Version {
    /// Initializes Reth's global version metadata using the binary's package info and `build`, the
    /// data that the binary's build script stamps.
    ///
    /// The commit, the build time, the target, the features and the profile are the binary's. The
    /// package version, the P2P version string and the extra data name reth's version, then the
    /// binary's.
    ///
    /// ### Panics
    ///
    /// Panics if unable to initialize version metadata.
    pub fn init_reth(version: &'static str, pkg_name: &'static str, build: RethCliVersionConsts) {
        // reth's own version strings. Its build data is `unknown` here and is not used.
        let reth = unknown_version_metadata();
        let client_version = format!("ethgas/v{version}");

        try_init_version_metadata(RethCliVersionConsts {
            name_client: pkg_name.to_string().into(),
            cargo_pkg_version: format!("{}/{}", reth.cargo_pkg_version, version).into(),
            p2p_client_version: format!("{}/{}", reth.p2p_client_version, client_version).into(),
            extra_data: format!("{}/{}", reth.extra_data, client_version).into(),
            ..build
        })
        .expect("Unable to init version metadata");
    }

    /// Exposes version information over Prometheus as `ethgas_info{version="..."}`.
    pub fn register_metrics(version: &'static str) {
        let labels: [(&str, &str); 1] = [("version", version)];
        let gauge = gauge!("ethgas_info", &labels);
        gauge.set(1);
    }
}

/// Initializes Reth's global version metadata.
///
/// Use this in execution layer binaries (`ethgas-node`) that need
/// Reth's global version metadata initialized for P2P identification and logging.
///
/// This macro must be called from the binary crate to capture the correct package metadata. The
/// binary's build script must call `reth_node_version_build::emit_version_metadata()`.
#[macro_export]
macro_rules! init_reth {
    () => {
        $crate::Version::init_reth(
            env!("CARGO_PKG_VERSION"),
            env!("CARGO_PKG_NAME"),
            $crate::reth_version_metadata!(),
        )
    };
}

/// Registers version information as Prometheus metrics (`ethgas_info{version="..."}`).
#[macro_export]
macro_rules! register_version_metrics {
    () => {
        $crate::Version::register_metrics(env!("CARGO_PKG_VERSION"))
    };
}
