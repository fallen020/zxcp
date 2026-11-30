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
mod process;
mod session;

pub use client::{BridgeClient, Handshake, Notification};
pub use embed::embedded_jar;
pub use error::BridgeError;
pub use frame::MAX_FRAME_BYTES;
pub use process::{
    BoxedTransport, BridgeTransport, SpawnTransport, TransportFuture, drain_stderr, spawn_bridge,
};
pub use session::BridgeSession;
