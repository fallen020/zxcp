// SPDX-License-Identifier: GPL-3.0-or-later

//! Version rules that decide whether a published extension may replace an installed one.

use zxcp_ext::{
    ExtensionRecord,
    store::InstalledExtension,
    update::{can_update, parse_library_version},
};

fn installed(code: i64, library: &str) -> InstalledExtension {
    InstalledExtension {
        package: "dev.example.alpha".to_owned(),
        version_code: code,
        version_name: "1.6.1".to_owned(),
        jar_path: String::new(),
        signer_fingerprint: String::new(),
        extension_lib: library.to_owned(),
        origin_index_url: None,
    }
}

fn candidate(code: i64, library: &str) -> ExtensionRecord {
    ExtensionRecord {
        package: "dev.example.alpha".to_owned(),
        name: "Alpha Comics".to_owned(),
        version_code: code,
        version_name: "1.6.2".to_owned(),
        extension_lib: library.to_owned(),
        jar_url: Some("https://files.test/extension.jar".to_owned()),
    }
}

#[test]
fn a_library_version_is_parsed_as_numeric_major_and_minor() {
    assert_eq!(parse_library_version("1.6").expect("parse 1.6"), (1, 6));
    assert_eq!(parse_library_version("1.14").expect("parse 1.14"), (1, 14));
}

#[test]
fn a_library_version_without_exactly_two_numbers_is_rejected() {
    for value in ["1", "1.6.1", "one.6", "1.x", ""] {
        assert!(
            parse_library_version(value).is_err(),
            "{value} must not parse as a library version"
        );
    }
}

#[test]
fn a_higher_version_code_is_accepted_even_with_a_lower_library_version() {
    assert!(
        can_update(&installed(106_001, "1.6"), &candidate(106_002, "1.4"))
            .expect("comparison succeeds")
    );
}

#[test]
fn an_equal_code_with_a_higher_library_version_is_accepted() {
    assert!(
        can_update(&installed(106_001, "1.4"), &candidate(106_001, "1.6"))
            .expect("comparison succeeds")
    );
}

#[test]
fn a_lower_version_code_is_refused() {
    assert!(
        !can_update(&installed(106_002, "1.4"), &candidate(106_001, "1.6"))
            .expect("comparison succeeds")
    );
}

#[test]
fn an_equal_code_with_a_lower_library_version_is_refused() {
    assert!(
        !can_update(&installed(106_001, "1.6"), &candidate(106_001, "1.4"))
            .expect("comparison succeeds")
    );
}

#[test]
fn an_equal_code_and_library_version_is_refused() {
    assert!(
        !can_update(&installed(106_001, "1.6"), &candidate(106_001, "1.6"))
            .expect("comparison succeeds")
    );
}

#[test]
fn a_malformed_candidate_library_version_is_refused_at_an_equal_code() {
    assert!(can_update(&installed(106_001, "1.6"), &candidate(106_001, "1.x")).is_err());
}

#[test]
fn a_malformed_installed_library_version_is_refused_at_an_equal_code() {
    assert!(can_update(&installed(106_001, ""), &candidate(106_001, "1.6")).is_err());
}
