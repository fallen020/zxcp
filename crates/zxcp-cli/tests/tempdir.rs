// SPDX-License-Identifier: GPL-3.0-or-later

mod common;

#[test]
fn test_dir_calls_create_distinct_dirs_under_the_system_temp_root() {
    let first = common::test_dir("helper");
    let second = common::test_dir("helper");

    assert_ne!(first.path(), second.path());
    for dir in [&first, &second] {
        assert_eq!(dir.path().parent(), Some(std::env::temp_dir().as_path()));
        assert!(dir.path().is_dir());
    }
}
