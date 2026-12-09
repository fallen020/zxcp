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
        },
        SearchFilter {
            name: "Ongoing".to_owned(),
            value: "true".to_owned(),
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
        .get_page_list(Path::new("/tmp/extension.jar"), "123", "/chapter/1")
        .await
        .expect("pages are returned without headers");
    assert_eq!(pages.len(), 1);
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
