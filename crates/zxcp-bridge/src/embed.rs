// SPDX-License-Identifier: GPL-3.0-or-later

//! Access to the bridge JAR compiled into this binary.

/// The embedded bridge JAR, or `None` when this build has no JAR.
///
/// The `zxcp_embedded_bridge` cfg is set by `build.rs` only when a JAR file was found.
#[must_use]
pub fn embedded_jar() -> Option<&'static [u8]> {
    #[cfg(zxcp_embedded_bridge)]
    {
        Some(include_bytes!(concat!(env!("OUT_DIR"), "/bridge.jar")))
    }
    #[cfg(not(zxcp_embedded_bridge))]
    {
        None
    }
}
