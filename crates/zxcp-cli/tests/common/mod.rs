// SPDX-License-Identifier: GPL-3.0-or-later

pub fn test_dir(child: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("{child}-"))
        .tempdir()
        .expect("create test temp dir")
}
