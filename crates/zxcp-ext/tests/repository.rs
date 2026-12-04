// SPDX-License-Identifier: GPL-3.0-or-later

//! Index URL resolution observed through the public API.

use zxcp_ext::resolve_index_url;

#[test]
fn a_bare_pb_file_name_is_used_unchanged() {
    assert_eq!(
        resolve_index_url("https://example.test/.pb").expect("resolve"),
        "https://example.test/.pb"
    );
    assert_eq!(
        resolve_index_url("https://example.test/.pb?ref=main").expect("resolve"),
        "https://example.test/.pb?ref=main"
    );
}
