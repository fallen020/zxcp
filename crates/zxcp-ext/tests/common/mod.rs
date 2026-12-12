// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs;

pub fn test_dir(child: &str) -> tempfile::TempDir {
    let root = std::env::temp_dir().join("zxcp");
    fs::create_dir_all(&root).expect("create test temp root");
    tempfile::Builder::new()
        .prefix(&format!("{child}-"))
        .tempdir_in(&root)
        .expect("create test temp dir")
}
