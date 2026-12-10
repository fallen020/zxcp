// SPDX-License-Identifier: GPL-3.0-or-later

//! Series detail lookup, source selection, and manga output formatting.

use std::{io::Write, path::Path};

use serde_json::json;
use zxcp_bridge::{SourceInfo, SpawnTransport};
use zxcp_core::{EXIT_BRIDGE_UNAVAILABLE, library_version_supported};
use zxcp_ext::Store;

use crate::{
    bridge::{connect_client, sources_for_installed},
    config::DATABASE_FILE,
    output::report_to,
};

pub(crate) async fn run_manga(
    url: &str,
    selector: Option<&str>,
    json: bool,
    factory: SpawnTransport,
    data_dir: &Path,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    let database = data_dir.join(DATABASE_FILE);
    let store = match Store::open(&database) {
        Ok(store) => store,
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    let installed = match store.list_installed() {
        Ok(rows) => rows,
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    let declared: Vec<String> = installed
        .iter()
        .map(|row| row.extension_lib.clone())
        .collect();
    if let Some(version) = declared
        .iter()
        .find(|version| !library_version_supported(version))
    {
        return report_to(
            stdout,
            stderr,
            &format!("extension library version {version} is not supported"),
            json,
            1,
            "error",
        );
    }
    let mut client = match connect_client(factory, declared.first().map(String::as_str), None).await
    {
        Ok(client) => client,
        Err(error) => {
            return report_to(
                stdout,
                stderr,
                &error.to_string(),
                json,
                EXIT_BRIDGE_UNAVAILABLE,
                "bridge_unavailable",
            );
        }
    };
    let mut matches: Vec<(String, SourceInfo)> = Vec::new();
    for record in &installed {
        let sources = match sources_for_installed(&client, record).await {
            Ok(sources) => sources,
            Err(error) if error.is_bridge_failure() => {
                let message = format!("cannot list sources for {}: {error}", record.package);
                client.close().await;
                return report_to(
                    stdout,
                    stderr,
                    &message,
                    json,
                    EXIT_BRIDGE_UNAVAILABLE,
                    "bridge_unavailable",
                );
            }
            Err(error) => {
                let _ = writeln!(
                    stderr,
                    "warning: cannot list sources for {}: {error}",
                    record.package
                );
                let _ = stderr.flush();
                continue;
            }
        };
        for source in sources {
            let matches_selector = match selector {
                Some(value) => source.id == value || source.name.eq_ignore_ascii_case(value),
                None => true,
            };
            if matches_selector {
                matches.push((record.jar_path.clone(), source));
            }
        }
    }
    if matches.len() > 1 {
        let candidates: Vec<_> = matches
            .iter()
            .map(|(_, source)| format!("{} ({})", source.name, source.id))
            .collect();
        client.close().await;
        return report_to(
            stdout,
            stderr,
            &format!(
                "source is ambiguous; pass --source with one of: {}",
                candidates.join(", ")
            ),
            json,
            1,
            "error",
        );
    }
    let Some((jar_path, source)) = matches.into_iter().next() else {
        let message = match selector {
            Some(value) => format!("no source matches {value}"),
            None => "no source is available; install an extension first".to_owned(),
        };
        client.close().await;
        return report_to(stdout, stderr, &message, json, 1, "error");
    };
    let update = match client
        .get_manga_update(Path::new(&jar_path), &source.id, url)
        .await
    {
        Ok(update) => update,
        Err(error) => {
            let message = format!(
                "cannot load series details from {} ({}): {error}",
                source.name, source.id
            );
            let (code, error_code) = if error.is_bridge_failure() {
                (EXIT_BRIDGE_UNAVAILABLE, "bridge_unavailable")
            } else {
                (1, "error")
            };
            client.close().await;
            return report_to(stdout, stderr, &message, json, code, error_code);
        }
    };
    let code = emit_manga(&update, source.name.as_str(), json, stdout, stderr);
    client.close().await;
    code
}

fn emit_manga(
    update: &zxcp_bridge::SeriesUpdate,
    source_name: &str,
    json: bool,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    let series = &update.manga;
    let chapters: Vec<_> = update
        .chapters
        .iter()
        .map(|chapter| {
            json!({
                "url": chapter.url,
                "name": chapter.name,
                "number": chapter.chapter_number,
                "scanlator": chapter.scanlator,
                "dateUpload": chapter.date_upload,
            })
        })
        .collect();
    let data = json!({
        "ok": true,
        "command": "manga",
        "source": source_name,
        "title": series.title,
        "author": series.author,
        "artist": series.artist,
        "status": status_label(series.status),
        "description": series.description,
        "genres": split_genres(&series.genre),
        "coverUrl": series.thumbnail_url,
        "chapters": chapters,
    });
    let mut lines = vec![
        format!("TITLE={}", series.title),
        format!("AUTHOR={}", series.author),
        format!("ARTIST={}", series.artist),
        format!("STATUS={}", status_label(series.status)),
        format!("DESCRIPTION={}", series.description),
        format!("GENRES={}", series.genre),
        format!("COVER={}", series.thumbnail_url),
    ];
    for chapter in &update.chapters {
        lines.push(format!(
            "CHAPTER {} {} date={}",
            chapter.chapter_number, chapter.name, chapter.date_upload
        ));
    }
    let human = lines.join("\n");
    let written = if json {
        let _ = writeln!(stderr, "{human}");
        writeln!(stdout, "{data}")
    } else {
        writeln!(stdout, "{human}")
    };
    match written {
        Ok(()) => 0,
        Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    }
}

fn status_label(status: i32) -> &'static str {
    match status {
        1 => "ongoing",
        2 => "completed",
        3 => "licensed",
        4 => "publishing finished",
        5 => "cancelled",
        6 => "on hiatus",
        _ => "unknown",
    }
}

fn split_genres(genre: &str) -> Vec<String> {
    genre
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}
