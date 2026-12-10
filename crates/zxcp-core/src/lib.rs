// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared vocabulary for ZXCP.
//!
//! This crate owns the values both sides of the CLI-to-bridge boundary agree on, including the
//! ZXCP Protocol Version and the set of Extension Library Versions this build understands. It
//! also owns the file durability helpers shared by extension installation and download
//! publication, so a crash-safety fix lands in one place.

#![deny(missing_docs)]

/// The version of the wire protocol spoken between the CLI and the bridge process.
pub const PROTOCOL_VERSION: u32 = 1;

/// Minor numbers of the supported `1.x` Extension Library Versions.
///
/// The wire code and the manifest minor agree, so this set is shared by trust checks, browse
/// output, installation, and the handshake with the JVM host.
pub const SUPPORTED_EXTENSION_LIB_VERSIONS: &[u32] = &[6];

/// Reports whether a manifest version such as `1.6` is supported by this build.
#[must_use]
pub fn library_version_supported(version: &str) -> bool {
    let mut parts = version.split('.');
    let (Some(major), Some(minor), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let (Ok(major), Ok(minor)) = (major.parse::<u32>(), minor.parse::<u32>()) else {
        return false;
    };
    major == 1 && SUPPORTED_EXTENSION_LIB_VERSIONS.contains(&minor)
}

/// Exit code returned when a command completes successfully.
pub const EXIT_SUCCESS: i32 = 0;

/// Exit code returned when a command fails without a more specific code.
pub const EXIT_ERROR: i32 = 1;

/// Exit code returned when the invocation itself is invalid.
pub const EXIT_USAGE: i32 = 2;

/// Exit code returned when at least one Chapter succeeded and at least one failed.
pub const EXIT_PARTIAL_DOWNLOAD: i32 = 3;

/// Exit code returned when a fingerprint change needs explicit confirmation.
pub const EXIT_TRUST_CONFIRMATION_REQUIRED: i32 = 4;

/// Exit code returned when the bridge is missing, incompatible, or unrecoverable.
pub const EXIT_BRIDGE_UNAVAILABLE: i32 = 5;

/// Flush a file's contents to storage.
///
/// # Errors
///
/// Returns the OS error when the file cannot be opened or flushed.
pub fn sync_file(path: &std::path::Path) -> std::io::Result<()> {
    std::fs::File::open(path).and_then(|file| file.sync_all())
}

/// Flush the directory holding a file to storage, so a rename or create
/// of that file survives a crash.
///
/// Windows has no directory flush, so this is a no-op there.
///
/// # Errors
///
/// Returns the OS error when the directory cannot be opened or flushed.
pub fn sync_parent_dir(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let _ = path;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::File::open(parent).and_then(|dir| dir.sync_all())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_versions_include_the_current_1_6_api() {
        assert!(SUPPORTED_EXTENSION_LIB_VERSIONS.contains(&6));
    }

    #[test]
    fn library_versions_are_checked_against_the_shared_set() {
        assert!(!library_version_supported("1.4"));
        assert!(library_version_supported("1.6"));
        assert!(!library_version_supported("1.5"));
        assert!(!library_version_supported("2.0"));
    }

    #[test]
    fn protocol_version_is_nonzero() {
        assert_ne!(PROTOCOL_VERSION, 0);
    }

    #[test]
    fn success_and_error_exit_codes_are_zero_and_one() {
        assert_eq!(EXIT_SUCCESS, 0);
        assert_eq!(EXIT_ERROR, 1);
        assert_eq!(EXIT_USAGE, 2);
    }

    #[test]
    fn partial_download_exit_code_is_three() {
        assert_eq!(EXIT_PARTIAL_DOWNLOAD, 3);
    }

    #[test]
    fn trust_confirmation_exit_code_is_four() {
        assert_eq!(EXIT_TRUST_CONFIRMATION_REQUIRED, 4);
    }

    #[test]
    fn sync_helpers_flush_files_and_report_missing_paths() {
        let dir = std::env::temp_dir().join(format!("zxcp-core-sync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create sync test directory");
        let file = dir.join("marker.txt");
        std::fs::write(&file, b"intent").expect("write file");

        sync_file(&file).expect("sync existing file");
        sync_parent_dir(&file).expect("sync parent directory");
        assert!(sync_file(&dir.join("missing.txt")).is_err());
        #[cfg(unix)]
        assert!(sync_parent_dir(&dir.join("missing-dir").join("file.txt")).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
