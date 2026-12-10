// SPDX-License-Identifier: GPL-3.0-or-later

//! Errors produced by the bridge boundary.

use std::time::Duration;

/// A failure to start, negotiate with, or talk to the JVM bridge.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BridgeError {
    /// No bridge JAR was compiled into this binary.
    #[error("bridge JAR is not embedded; build with a bridge JAR or set ZXCP_BRIDGE_JAR")]
    JarNotEmbedded,

    /// No Java executable met the version requirement.
    #[error("java: {0}")]
    Java(String),

    /// The bridge process could not be started.
    #[error("bridge is unavailable: {0}")]
    Unavailable(String),

    /// The protocol version or Extension Library Versions did not match.
    #[error("bridge handshake failed: {0}")]
    Handshake(String),

    /// A frame or JSON-RPC message violated the protocol.
    #[error("bridge protocol error: {0}")]
    Protocol(String),

    /// The bridge rejected a request with a JSON-RPC error response.
    #[error("bridge rejected request with error {code}: {message}")]
    Rejected {
        /// The JSON-RPC error code.
        code: i64,
        /// The message from the bridge.
        message: String,
    },

    /// The client's pending request state could not be locked.
    #[error("bridge client state is unavailable: {0}")]
    State(String),

    /// The bridge closed its side of the connection.
    #[error("bridge disconnected")]
    Disconnected,

    /// The bridge acknowledged cancellation of a request.
    #[error("request {id} was cancelled")]
    Cancelled {
        /// The id of the cancelled request.
        id: u64,
    },

    /// An operation did not answer within its timeout.
    #[error("bridge operation {operation} timed out after {timeout:?}")]
    Timeout {
        /// Plain operation label, such as "page list".
        operation: String,
        /// The timeout that elapsed.
        timeout: Duration,
    },
}

impl BridgeError {
    /// Whether a fresh bridge process may be tried once more.
    #[must_use]
    pub fn is_restartable(&self) -> bool {
        matches!(
            self,
            Self::Protocol(_) | Self::Disconnected | Self::Timeout { .. }
        )
    }

    /// Whether the bridge process or protocol itself failed, rather than one
    /// source or request being rejected. Commands map this class to the
    /// bridge-unavailable exit code; a rejection stays a per-request error.
    #[must_use]
    pub fn is_bridge_failure(&self) -> bool {
        matches!(
            self,
            Self::JarNotEmbedded
                | Self::Java(_)
                | Self::Unavailable(_)
                | Self::Handshake(_)
                | Self::Protocol(_)
                | Self::State(_)
                | Self::Disconnected
                | Self::Timeout { .. }
        )
    }
}
