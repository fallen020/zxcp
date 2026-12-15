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

/// Parses a manifest version such as `1.6` into its numeric major and minor parts.
///
/// Returns `None` unless the version has exactly two numeric components.
#[must_use]
pub fn parse_library_version(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.split('.');
    let (Some(major), Some(minor), None) = (parts.next(), parts.next(), parts.next()) else {
        return None;
    };
    let (Ok(major), Ok(minor)) = (major.parse::<u32>(), minor.parse::<u32>()) else {
        return None;
    };
    Some((major, minor))
}

/// Reports whether a manifest version such as `1.6` is supported by this build.
#[must_use]
pub fn library_version_supported(version: &str) -> bool {
    matches!(parse_library_version(version), Some((1, minor)) if SUPPORTED_EXTENSION_LIB_VERSIONS.contains(&minor))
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

// The `zxcp` executable additionally returns 130 (128 + SIGINT) when the
// user interrupts it with Ctrl+C. That code is outside the command-completion
// table above, is defined where the interrupt is handled, and never carries
// a structured result report.

/// Flush a file's contents to storage.
///
/// The file is opened read+write first: flushing a read-only handle is
/// denied on Windows, and most callers sync a file they just wrote. When
/// read access is denied (a write-only file) the open falls back to
/// write-only; when write access is also denied (a read-only file, for
/// example a copy destination that inherited its source's permissions)
/// it falls back to a read-only handle, which flushes fine on Unix. On
/// Windows that last form still fails to flush, as it did before, so a
/// read-only target cannot be synced there.
pub fn sync_file(path: &std::path::Path) -> std::io::Result<()> {
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    {
        Ok(file) => file.sync_all(),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            match std::fs::OpenOptions::new().write(true).open(path) {
                Ok(file) => file.sync_all(),
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    std::fs::File::open(path).and_then(|file| file.sync_all())
                }
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

/// Flush the directory holding a file to storage, so a rename or create
/// of that file survives a crash.
///
/// Windows has no directory flush, so this is a no-op there.
pub fn sync_parent_dir(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let _ = path;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        if let Some(parent) = parent_dir_to_sync(path) {
            std::fs::File::open(parent).and_then(|dir| dir.sync_all())?;
        }
        Ok(())
    }
}

#[cfg(not(windows))]
fn parent_dir_to_sync(path: &std::path::Path) -> Option<&std::path::Path> {
    // A bare filename has an empty parent, which means the current
    // directory rather than no directory to sync.
    path.parent().map(|parent| {
        if parent.as_os_str().is_empty() {
            std::path::Path::new(".")
        } else {
            parent
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_versions_are_checked_against_the_shared_set() {
        assert!(!library_version_supported("1.4"));
        assert!(library_version_supported("1.6"));
        assert!(!library_version_supported("1.5"));
        assert!(!library_version_supported("2.0"));
    }

    #[test]
    fn success_and_error_exit_codes_are_zero_and_one() {
        assert_eq!(EXIT_SUCCESS, 0);
        assert_eq!(EXIT_ERROR, 1);
        assert_eq!(EXIT_USAGE, 2);
        assert_eq!(EXIT_PARTIAL_DOWNLOAD, 3);
        assert_eq!(EXIT_TRUST_CONFIRMATION_REQUIRED, 4);
        assert_eq!(EXIT_BRIDGE_UNAVAILABLE, 5);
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

    #[cfg(unix)]
    #[test]
    fn sync_file_opens_with_write_access() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("zxcp-core-sync-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create sync test directory");
        let file = dir.join("marker.txt");
        std::fs::write(&file, b"intent").expect("write file");
        // A read-only open cannot flush a write-only file, and on Windows
        // flushing any read-only handle is denied, so sync must open with
        // write access (falling back to write-only when read is denied).
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o200))
            .expect("make file write-only");

        let result = sync_file(&file);

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))
            .expect("restore permissions");
        result.expect("sync write-only file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn sync_file_syncs_a_read_only_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("zxcp-core-sync-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create sync test directory");
        let file = dir.join("marker.txt");
        std::fs::write(&file, b"intent").expect("write file");
        // A copy destination can inherit read-only permissions from its
        // source; both writable opens are then denied, and sync must fall
        // back to a read-only handle (which flushes fine on Unix).
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444))
            .expect("make file read-only");

        let result = sync_file(&file);

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))
            .expect("restore permissions");
        result.expect("sync read-only file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(windows))]
    #[test]
    fn parent_dir_to_sync_resolves_a_bare_filename_to_the_current_directory() {
        assert_eq!(
            parent_dir_to_sync(std::path::Path::new("archive.cbz")),
            Some(std::path::Path::new("."))
        );
        assert_eq!(
            parent_dir_to_sync(std::path::Path::new("dir/archive.cbz")),
            Some(std::path::Path::new("dir"))
        );
        assert_eq!(
            parent_dir_to_sync(std::path::Path::new("/archive.cbz")),
            Some(std::path::Path::new("/"))
        );
        assert_eq!(parent_dir_to_sync(std::path::Path::new("/")), None);
    }
}
