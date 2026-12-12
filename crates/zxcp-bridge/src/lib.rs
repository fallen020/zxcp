// SPDX-License-Identifier: GPL-3.0-or-later

//! JVM bridge boundary for ZXCP.
//!
//! The CLI never starts a JVM directly. It asks this crate for a transport, then speaks a strict
//! JSON-RPC 2.0 subset over newline-delimited JSON. The transport is injected so integration tests
//! can substitute a fake bridge without a JVM.

#![deny(missing_docs)]

mod client;
mod embed;
mod error;
mod frame;
mod java;
mod jre;
mod process;
mod session;
mod source;

pub use client::{BRIDGE_REQUEST_TIMEOUT, BridgeClient, Handshake, Notification};
pub use embed::embedded_jar;
pub use error::BridgeError;
pub use frame::MAX_FRAME_BYTES;
pub use java::{
    CandidateKind, CommandProbe, JAVA_PROBE_TIMEOUT, JavaCandidate, JavaError, JavaSources,
    MIN_JAVA_MAJOR, PROBE_OUTPUT_MAX_BYTES, VersionProbe, java_major_version, resolve_java,
};
pub use jre::{
    AssetFetcher, AssetQuery, HttpFetcher, JRE_DIR, JreError, MANIFEST_FILE, MAX_IMAGE_BYTES,
    ManagedJre, asset_query, headers_for_cross_origin, host_asset_query, install_jre, list_jre,
    managed_java_path, origin_of, read_manifest, remove_jre,
};
pub use process::{
    BoxedTransport, BridgeTransport, CHILD_SHUTDOWN_TIMEOUT, MAX_STDERR_LINE_BYTES, SpawnTransport,
    TransportFuture, drain_stderr, spawn_bridge, wait_for_reaps,
};
pub use session::BridgeSession;
pub use source::{
    Chapter, FilterDefinition, MangasPage, Page, PageList, PreferenceInfo, PreferenceScreenInfo,
    SearchFilter, Series, SeriesUpdate, SortSelection, SourceInfo,
};
