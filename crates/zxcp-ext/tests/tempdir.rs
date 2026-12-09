// SPDX-License-Identifier: GPL-3.0-or-later

mod common;

#[test]
fn test_dir_is_namespaced_and_removed_on_drop() {
    let root = std::env::temp_dir().join("zxcp");
    let path;
    {
        let dir = common::test_dir("helper");
        path = dir.path().to_path_buf();
        assert_eq!(path.parent(), Some(root.as_path()));
        assert!(path.is_dir());
    }
    assert!(!path.exists());
}
