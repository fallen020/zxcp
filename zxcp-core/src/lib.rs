// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared vocabulary for ZXCP.
//!
//! This crate owns the values both sides of the CLI-to-bridge boundary agree on, including the
//! ZXCP Protocol Version and the set of Extension Library Versions this build understands.

#![deny(missing_docs)]

/// The version of the wire protocol spoken between the CLI and the bridge process.
pub const PROTOCOL_VERSION: u32 = 1;

/// The Extension Library Versions this build of ZXCP can load.
pub const SUPPORTED_EXTENSION_LIB_VERSIONS: &[u32] = &[1, 2, 3, 4, 5, 6];

/// Exit code returned when a fingerprint change needs explicit confirmation.
pub const EXIT_TRUST_CONFIRMATION_REQUIRED: i32 = 4;

/// Exit code returned when the bridge is missing, incompatible, or unrecoverable.
pub const EXIT_BRIDGE_UNAVAILABLE: i32 = 5;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_versions_include_the_current_1_6_api() {
        assert!(SUPPORTED_EXTENSION_LIB_VERSIONS.contains(&6));
    }

    #[test]
    fn protocol_version_is_nonzero() {
        assert_ne!(PROTOCOL_VERSION, 0);
    }

    #[test]
    fn trust_confirmation_exit_code_is_four() {
        assert_eq!(EXIT_TRUST_CONFIRMATION_REQUIRED, 4);
    }
}
