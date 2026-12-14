// SPDX-License-Identifier: GPL-3.0-or-later

//! Source RPC calls observed through the client against a fake bridge.

#[path = "common/respond.rs"]
mod respond;

use std::{path::Path, sync::Arc};

use respond::{Reply, responding_factory, responding_with};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use zxcp_bridge::{BridgeError, BridgeSession, SearchFilter};

async fn client_for(
    responses: Vec<(&'static str, Reply)>,
) -> (zxcp_bridge::BridgeClient, mpsc::UnboundedReceiver<Value>) {
    let (requests, received) = mpsc::unbounded_channel();
    let mut session = BridgeSession::new(responding_factory(responses, Some(requests)));
    let (client, _handshake) = session.connect().await.expect("handshake succeeds");
    (client, received)
}

#[tokio::test]
async fn requests_use_the_jsonrpc_2_version() {
    let (client, mut received) = client_for(vec![(
        "source.list",
        Reply::Result(json!({
            "sources": [],
        })),
    )])
    .await;

    let _ = client
        .list_sources(Path::new("/tmp/extension.jar"))
        .await
        .expect("sources are returned");
    let request = received.recv().await.expect("initialize was sent");
    assert_eq!(request["jsonrpc"], json!("2.0"));
    let request = received.recv().await.expect("source.list was sent");
    assert_eq!(request["jsonrpc"], json!("2.0"));
}

#[tokio::test]
async fn list_sources_returns_ids_names_and_languages() {
    let (client, mut received) = client_for(vec![(
        "source.list",
        Reply::Result(json!({
            "sources": [
                {"id": "123", "name": "Alpha", "language": "en"},
                {"id": "456", "name": "Beta", "language": "fr"},
            ],
        })),
    )])
    .await;

    let sources = client
        .list_sources(Path::new("/tmp/extension.jar"))
        .await
        .expect("sources are returned");

    assert_eq!(sources[0].name, "Alpha");
    assert_eq!(sources[1].language, "fr");
    let initialize = received.recv().await.expect("initialize was sent");
    assert_eq!(initialize["method"], "initialize");
    let request = received.recv().await.expect("source.list was sent");
    assert_eq!(request["method"], "source.list");
    assert_eq!(request["params"]["jarPath"], "/tmp/extension.jar");
}

#[tokio::test]
async fn manga_update_returns_series_and_chapters() {
    let (client, _received) = client_for(vec![(
        "getMangaUpdate",
        Reply::Result(json!({
            "manga": {
                "url": "https://fixture.test/series",
                "title": "Fixture Series",
                "thumbnailUrl": "https://fixture.test/cover.jpg",
                "artist": "Artist",
                "author": "Author",
                "status": 1,
                "description": "A local series.",
                "genre": "Action, Drama",
            },
            "chapters": [{
                "url": "https://fixture.test/1",
                "name": "Chapter 1",
                "chapterNumber": 1.5,
                "scanlator": "Fixture",
                "dateUpload": 1_700_000_000_000_i64,
            }],
        })),
    )])
    .await;

    let update = client
        .get_manga_update(
            Path::new("/tmp/extension.jar"),
            "123",
            "https://fixture.test/series",
        )
        .await
        .expect("details are returned");

    assert_eq!(update.manga.title, "Fixture Series");
    assert_eq!(update.manga.thumbnail_url, "https://fixture.test/cover.jpg");
    assert_eq!(update.chapters[0].chapter_number, 1.5);
    assert_eq!(update.chapters[0].date_upload, 1_700_000_000_000);
}

#[tokio::test]
async fn unsupported_latest_updates_are_reported_as_an_error() {
    let (client, _received) = client_for(vec![(
        "getLatestUpdates",
        Reply::Error {
            code: -32000,
            message: "source does not support latest updates".to_owned(),
        },
    )])
    .await;

    let error = client
        .get_latest_updates(Path::new("/tmp/extension.jar"), "456", 1)
        .await
        .expect_err("unsupported latest updates are rejected");

    assert!(matches!(
        error,
        BridgeError::Rejected { message, .. } if message.contains("does not support latest updates")
    ));
}

#[tokio::test]
async fn get_popular_manga_returns_the_first_page() {
    let (client, mut received) = client_for(vec![(
        "getPopularManga",
        Reply::Result(json!({
            "mangas": [{
                "url": "https://fixture.test/series",
                "title": "Fixture Series",
                "thumbnailUrl": "https://fixture.test/cover.jpg",
                "artist": "Artist",
                "author": "Author",
                "status": 1,
                "description": "A popular series.",
                "genre": "Action",
            }],
            "hasNextPage": true,
        })),
    )])
    .await;

    let page = client
        .get_popular_manga(Path::new("/tmp/extension.jar"), "456", 2)
        .await
        .expect("popular manga are returned");

    assert_eq!(page.mangas[0].title, "Fixture Series");
    assert!(page.has_next_page);
    let _initialize = received.recv().await.expect("initialize was sent");
    let request = received.recv().await.expect("getPopularManga was sent");
    assert_eq!(request["method"], "getPopularManga");
    assert_eq!(request["params"]["jarPath"], "/tmp/extension.jar");
    assert_eq!(request["params"]["sourceId"], "456");
    assert_eq!(request["params"]["page"], 2);
}

#[tokio::test]
async fn search_sends_filter_name_value_pairs() {
    let (client, mut received) = client_for(vec![(
        "getSearchManga",
        Reply::Result(json!({
            "mangas": [{
                "url": "https://fixture.test/series",
                "title": "Fixture Series",
                "thumbnailUrl": "https://fixture.test/cover.jpg",
                "artist": "Artist",
                "author": "Author",
                "status": 1,
                "description": "A local series.",
                "genre": "Action",
            }],
            "hasNextPage": false,
        })),
    )])
    .await;
    let filters = vec![
        SearchFilter {
            name: "Genre".to_owned(),
            value: "1".to_owned(),
            ascending: None,
        },
        SearchFilter {
            name: "Ongoing".to_owned(),
            value: "true".to_owned(),
            ascending: None,
        },
    ];

    let page = client
        .get_search_manga(
            Path::new("/tmp/extension.jar"),
            "123",
            1,
            "fixture",
            &filters,
        )
        .await
        .expect("search results are returned");

    assert_eq!(page.mangas[0].title, "Fixture Series");
    let _initialize = received.recv().await.expect("initialize was sent");
    let request = received.recv().await.expect("getSearchManga was sent");
    assert_eq!(request["method"], "getSearchManga");
    assert_eq!(request["params"]["query"], "fixture");
    assert_eq!(
        request["params"]["filters"],
        json!([
            {"name": "Genre", "value": "1"},
            {"name": "Ongoing", "value": "true"},
        ])
    );
}

#[tokio::test]
async fn filter_list_returns_typed_definitions() {
    let (client, mut received) = client_for(vec![(
        "getFilterList",
        Reply::Result(json!({
            "filters": [
                {"name": "Author", "kind": "text", "value": "Smith"},
                {"name": "Order", "kind": "sort", "values": ["Latest", "Oldest"], "value": {"index": 1, "ascending": false}},
                {"name": "More", "kind": "group", "filters": [{"name": "Tag", "kind": "text", "value": ""}]},
                {"name": "Heading", "kind": "header"}
            ]
        })),
    )])
    .await;

    let filters = client
        .get_filter_list(Path::new("/tmp/extension.jar"), "123")
        .await
        .expect("filter definitions are returned");

    assert_eq!(filters.len(), 4);
    match &filters[1] {
        zxcp_bridge::FilterDefinition::Sort {
            name,
            values,
            value,
        } => {
            assert_eq!(name, "Order");
            assert_eq!(values, &vec!["Latest".to_owned(), "Oldest".to_owned()]);
            assert_eq!(value.index, 1);
            assert!(!value.ascending);
        }
        other => panic!("expected sort definition, got {other:?}"),
    }
    let _initialize = received.recv().await.expect("initialize was sent");
    let request = received.recv().await.expect("getFilterList was sent");
    assert_eq!(request["method"], "getFilterList");
    assert_eq!(request["params"]["sourceId"], "123");
}

#[tokio::test]
async fn search_sends_sort_direction_when_supplied() {
    let (client, mut received) = client_for(vec![(
        "getSearchManga",
        Reply::Result(json!({"mangas": [], "hasNextPage": false})),
    )])
    .await;
    let filters = vec![SearchFilter {
        name: "Order".to_owned(),
        value: "1".to_owned(),
        ascending: Some(false),
    }];

    let _page = client
        .get_search_manga(Path::new("/tmp/extension.jar"), "123", 1, "q", &filters)
        .await
        .expect("search results are returned");

    let _initialize = received.recv().await.expect("initialize was sent");
    let request = received.recv().await.expect("getSearchManga was sent");
    assert_eq!(
        request["params"]["filters"],
        json!([{"name": "Order", "value": "1", "ascending": false}])
    );
}

#[tokio::test]
async fn image_url_asks_the_extension_for_one_page() {
    let (client, mut received) = client_for(vec![(
        "getImageUrl",
        Reply::Result(json!({"imageUrl": "https://img.test/resolved.webp"})),
    )])
    .await;
    let page = zxcp_bridge::Page {
        index: 2,
        url: "https://img.test/viewer/2".to_owned(),
        image_url: None,
        headers: std::collections::BTreeMap::new(),
    };

    let url = client
        .get_image_url(Path::new("/tmp/extension.jar"), "123", &page)
        .await
        .expect("image url is returned");

    assert_eq!(url, "https://img.test/resolved.webp");
    let _initialize = received.recv().await.expect("initialize was sent");
    let request = received.recv().await.expect("getImageUrl was sent");
    assert_eq!(request["params"]["url"], "https://img.test/viewer/2");
    assert_eq!(request["params"]["index"], 2);
}

#[tokio::test]
async fn preference_screen_and_values_round_trip() {
    let (client, mut received) = client_for(vec![
        (
            "getPreferenceScreen",
            Reply::Result(json!({
                "configured": true,
                "preferences": [
                    {"kind": "switch", "key": "probe_enabled", "title": "Probe enabled", "summary": null, "enabled": true, "visible": true, "defaultValue": false, "checked": true, "summaryOn": null, "summaryOff": null},
                    {"kind": "editText", "key": "probe_domain", "title": null, "summary": null, "enabled": true, "visible": true, "defaultValue": null, "text": "example.test"}
                ]
            })),
        ),
        (
            "setPreference",
            Reply::Result(json!({"key": "probe_enabled"})),
        ),
        (
            "getPreferences",
            Reply::Result(json!({"values": {"probe_enabled": true, "probe_mode": "full", "tags": ["a", "b"]}})),
        ),
    ])
    .await;

    let screen = client
        .get_preference_screen(Path::new("/tmp/extension.jar"), "123")
        .await
        .expect("preference screen is returned");
    assert!(screen.configured);
    assert_eq!(screen.preferences[0].key.as_deref(), Some("probe_enabled"));
    assert_eq!(screen.preferences[0].checked, Some(true));
    assert_eq!(screen.preferences[1].text.as_deref(), Some("example.test"));

    client
        .set_preference(
            Path::new("/tmp/extension.jar"),
            "123",
            "probe_enabled",
            &serde_json::Value::Bool(true),
        )
        .await
        .expect("preference is stored");

    let values = client
        .get_preferences(Path::new("/tmp/extension.jar"), "123")
        .await
        .expect("preference values are returned");
    assert_eq!(values["probe_enabled"], serde_json::Value::Bool(true));
    assert_eq!(values["probe_mode"], serde_json::json!("full"));

    let _initialize = received.recv().await.expect("initialize was sent");
    let request = received.recv().await.expect("getPreferenceScreen was sent");
    assert_eq!(request["method"], "getPreferenceScreen");
    let request = received.recv().await.expect("setPreference was sent");
    assert_eq!(request["method"], "setPreference");
    assert_eq!(request["params"]["jarPath"], "/tmp/extension.jar");
    assert_eq!(request["params"]["sourceId"], "123");
    assert_eq!(request["params"]["key"], "probe_enabled");
    assert_eq!(request["params"]["value"], json!(true));
    let request = received.recv().await.expect("getPreferences was sent");
    assert_eq!(request["method"], "getPreferences");
    assert_eq!(request["params"]["jarPath"], "/tmp/extension.jar");
    assert_eq!(request["params"]["sourceId"], "123");
}

#[tokio::test]
async fn verify_jar_sends_the_jar_path_param_and_reads_fixed_digests() {
    let (requests, mut received) = mpsc::unbounded_channel();
    let factory = responding_with(
        Arc::new(|method, _message| {
            if method == "verifyJar" {
                return Some(Reply::Result(json!({"signerDigests": ["abcdef"]})));
            }
            None
        }),
        Some(requests),
    );
    let mut session = BridgeSession::new(factory);
    let (client, _handshake) = session.connect().await.expect("handshake succeeds");

    let digests = client
        .verify_jar(Path::new("/tmp/extension.jar"))
        .await
        .expect("digests are returned");

    assert_eq!(digests, vec!["abcdef"]);
    let initialize = received.recv().await.expect("initialize was sent");
    assert_eq!(initialize["method"], "initialize");
    let request = received.recv().await.expect("verifyJar was sent");
    assert_eq!(request["method"], "verifyJar");
    assert_eq!(request["params"]["jarPath"], "/tmp/extension.jar");
}

#[tokio::test]
async fn page_list_with_headers_returns_pages_and_flattened_headers() {
    let (client, _received) = client_for(vec![(
        "getPageList",
        Reply::Result(json!({
            "pages": [{
                "index": 0,
                "url": "https://img.test/0.webp",
                "imageUrl": null,
            }],
            "headers": {
                "Referer": ["https://site.test/"],
                "User-Agent": ["test-agent"],
            },
        })),
    )])
    .await;

    let list = client
        .get_page_list_with_headers(Path::new("/tmp/extension.jar"), "123", "/chapter/1")
        .await
        .expect("page list is returned");

    assert_eq!(list.pages.len(), 1);
    assert_eq!(list.pages[0].url, "https://img.test/0.webp");
    assert_eq!(
        list.header_pairs(),
        vec![
            ("Referer".to_owned(), "https://site.test/".to_owned()),
            ("User-Agent".to_owned(), "test-agent".to_owned()),
        ]
    );

    let pages = client
        .get_page_list_with_headers(Path::new("/tmp/extension.jar"), "123", "/chapter/1")
        .await
        .expect("pages are returned without headers");
    assert_eq!(pages.pages.len(), 1);
}

#[tokio::test]
async fn page_list_bare_array_has_no_headers() {
    let (client, _received) = client_for(vec![(
        "getPageList",
        Reply::Result(json!([{
            "index": 0,
            "url": "https://img.test/0.webp",
            "imageUrl": "https://img.test/0-full.webp",
        }])),
    )])
    .await;

    let list = client
        .get_page_list_with_headers(Path::new("/tmp/extension.jar"), "123", "/chapter/1")
        .await
        .expect("page list is returned");

    assert_eq!(list.pages.len(), 1);
    assert_eq!(
        list.pages[0].image_url.as_deref(),
        Some("https://img.test/0-full.webp")
    );
    assert_eq!(list.header_pairs(), Vec::<(String, String)>::new());
}
