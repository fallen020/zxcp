// SPDX-License-Identifier: GPL-3.0-or-later

//! V2 index parsing against hand-built protobuf fixtures, with no network access.

use std::io::Write;

use flate2::write::GzEncoder;
use zxcp_ext::Error;
use zxcp_ext::index::{MAX_INDEX_BYTES, decode_extension_list, decode_index, extension_language};

const FINGERPRINT: &str = "9add655a78e96c4ec7a53ef89dccb557cb5d767489fac5e785d671a5a75d4da2";
const INLINE: &[u8] = include_bytes!("fixtures/index-inline.pb.gz");
const LIST_URL: &[u8] = include_bytes!("fixtures/index-list-url.pb.gz");
const LIST: &[u8] = include_bytes!("fixtures/extension-list.pb.gz");
const BOTH: &[u8] = include_bytes!("fixtures/index-both-sources.pb.gz");
const EMPTY_KEY: &[u8] = include_bytes!("fixtures/index-empty-signing-key.pb.gz");
const BAD_KEY: &[u8] = include_bytes!("fixtures/index-bad-signing-key.pb.gz");
const NO_KEY: &[u8] = include_bytes!("fixtures/index-no-signing-key.pb.gz");
const NOT_GZIP: &[u8] = include_bytes!("fixtures/index-not-gzip.bin");
const TRUNCATED: &[u8] = include_bytes!("fixtures/index-truncated.gz");

#[test]
fn parses_index_name_and_signing_key() {
    let index = decode_index(INLINE).expect("parse inline index fixture");

    assert_eq!(index.name, "Comic Repository");
    assert_eq!(index.signing_key, FINGERPRINT);
}

#[test]
fn parses_badge_label_and_contact_website() {
    let index = decode_index(INLINE).expect("parse inline index fixture");
    let contact = index.contact.expect("fixture has a contact message");

    assert_eq!(index.badge_label, "verified");
    assert_eq!(contact.website, "https://repo.example.test");
}

#[test]
fn parses_inline_extension_list_from_field_101() {
    let index = decode_index(INLINE).expect("parse inline index fixture");
    let extensions = index.extension_list.expect("fixture uses field 101");

    assert_eq!(extensions.extensions[0].package_name, "dev.example.alpha");
}

#[test]
fn exposes_extension_list_url_from_field_102() {
    let index = decode_index(LIST_URL).expect("parse list-url index fixture");

    assert_eq!(
        index.extension_list_url.as_deref(),
        Some("http://127.0.0.1:1/extensionList.pb")
    );
}

#[test]
fn preserves_jar_url_and_large_int64_source_ids() {
    let index = decode_index(INLINE).expect("parse inline index fixture");
    let extension = &index.extension_list.expect("field 101").extensions[0];

    assert_eq!(
        extension
            .resources
            .as_ref()
            .expect("resources")
            .jar_url
            .as_deref(),
        Some("https://cdn.example.test/alpha.jar")
    );
    assert_eq!(extension.sources[0].id, 6_806_364_484_827_870_351);
    assert_eq!(extension.sources[1].id, 1_234_567_890_123_456_789);
}

#[test]
fn preserves_per_source_languages_and_marks_mixed_as_all() {
    let index = decode_index(INLINE).expect("parse inline index fixture");
    let extensions = &index.extension_list.expect("field 101").extensions;

    assert_eq!(extensions[0].sources[0].language, "en");
    assert_eq!(extensions[0].sources[1].language, "es");
    assert_eq!(extension_language(&extensions[0]), "all");
    assert_eq!(extension_language(&extensions[1]), "fr");
}

#[test]
fn decodes_a_second_gzip_extension_list() {
    let list = decode_extension_list(LIST).expect("parse extension list fixture");

    assert_eq!(list.extensions[0].package_name, "dev.example.beta");
}

#[test]
fn rejects_index_bytes_that_are_not_gzip_or_protobuf() {
    let error = decode_index(NOT_GZIP).expect_err("JSON is not a protobuf index");

    assert!(matches!(error, Error::InvalidIndex { .. }));
}

#[test]
fn rejects_truncated_gzip_stream() {
    let error = decode_index(TRUNCATED).expect_err("truncated gzip must fail");

    assert!(matches!(error, Error::InvalidGzip { .. }));
}

#[test]
fn rejects_an_index_that_sets_both_extension_fields() {
    let error = decode_index(BOTH).expect_err("oneof fields cannot both be set");

    assert!(matches!(error, Error::BothExtensionSources));
}

#[test]
fn rejects_a_protobuf_index_larger_than_the_read_cap() {
    let oversized = vec![0u8; usize::try_from(MAX_INDEX_BYTES).expect("64-bit test target") + 1];

    let error = decode_index(&oversized).expect_err("oversized input must fail");

    assert!(matches!(error, Error::InvalidIndex { .. }));
    assert!(error.to_string().contains("exceeds"));
}

#[test]
fn rejects_an_index_whose_gzip_output_exceeds_the_read_cap() {
    let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder
        .write_all(&vec![
            0u8;
            usize::try_from(MAX_INDEX_BYTES)
                .expect("64-bit test target")
                + 1
        ])
        .expect("compress oversized bytes");
    let zipped = encoder.finish().expect("finish gzip stream");

    let error = decode_index(&zipped).expect_err("oversized decompressed data must fail");

    assert!(matches!(error, Error::InvalidGzip { .. }));
    assert!(error.to_string().contains("exceeds"));
}

#[test]
fn rejects_an_empty_signing_fingerprint() {
    let error = decode_index(EMPTY_KEY).expect_err("empty fingerprint is invalid");

    assert!(matches!(error, Error::InvalidIndex { .. }));
}

#[test]
fn rejects_a_non_hex_signing_fingerprint() {
    let error = decode_index(BAD_KEY).expect_err("short non-hex fingerprint is invalid");

    assert!(matches!(error, Error::InvalidIndex { .. }));
}

#[test]
fn requires_confirmation_when_the_index_has_no_signing_fingerprint() {
    let error = decode_index(NO_KEY).expect_err("sentinel needs confirmation");

    assert!(matches!(error, Error::TrustConfirmationRequired { .. }));
}
