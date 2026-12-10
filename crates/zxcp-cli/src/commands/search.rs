// SPDX-License-Identifier: GPL-3.0-or-later

//! Searches installed sources and reports per-source failures beside the results.

use std::{io::Write, path::Path};

use serde_json::json;
use zxcp_bridge::{SearchFilter, SourceInfo, SpawnTransport};
use zxcp_core::{EXIT_BRIDGE_UNAVAILABLE, library_version_supported};
use zxcp_ext::Store;

use crate::{
    bridge::{connect_client, sources_for_installed},
    config::DATABASE_FILE,
    output::{EXIT_USAGE, report_to, report_with_details},
};

/// One series returned by a source search.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SearchResult {
    /// Series title reported by the source.
    title: String,
    /// Series URL that later commands can use.
    url: String,
    /// URL of the series cover image.
    thumbnail_url: String,
    /// Identifier of the source that returned the series.
    source_id: String,
    /// Human-readable name of the source that returned the series.
    source_name: String,
}

/// One source or extension failure kept beside the search results.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SearchError {
    /// Identifier of the failed source, or the extension package when listing failed.
    source_id: String,
    /// Reason reported by the bridge or the source.
    message: String,
}

/// Failure details attached to a search result or error object.
#[derive(Debug, serde::Serialize)]
struct SearchDetails {
    /// Source and extension failures observed during this search.
    errors: Vec<SearchError>,
}

fn parse_filters(arguments: &[String]) -> Result<Vec<SearchFilter>, String> {
    arguments
        .iter()
        .map(|argument| {
            let (name, value) = argument
                .split_once('=')
                .ok_or_else(|| format!("invalid filter {argument}; expected NAME=VALUE"))?;
            if name.is_empty() {
                return Err("filter name must not be empty".to_owned());
            }
            Ok(SearchFilter {
                name: name.to_owned(),
                value: value.to_owned(),
            })
        })
        .collect()
}

/// Arguments supplied to one source search.
pub(crate) struct SearchOptions<'a> {
    /// Text to match in series titles.
    pub(crate) query: &'a str,
    /// Source id or name that limits the search.
    pub(crate) selector: Option<&'a str>,
    /// Filter arguments written as `NAME=VALUE`.
    pub(crate) filter_args: &'a [String],
}

#[expect(
    clippy::too_many_lines,
    reason = "source selection and isolated searches form one command"
)]
pub(crate) async fn run_search(
    options: SearchOptions<'_>,
    json: bool,
    factory: SpawnTransport,
    data_dir: &Path,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    let SearchOptions {
        query,
        selector,
        filter_args,
    } = options;
    let filters = match parse_filters(filter_args) {
        Ok(filters) => filters,
        Err(message) => return report_to(stdout, stderr, &message, json, EXIT_USAGE, "usage"),
    };
    let database = data_dir.join(DATABASE_FILE);
    let prepared = tokio::task::spawn_blocking(move || {
        let store = Store::open(&database)?;
        let installed = store.list_installed()?;
        let declared: Vec<String> = installed
            .iter()
            .map(|row| row.extension_lib.clone())
            .collect();
        Ok::<_, zxcp_ext::Error>((installed, declared))
    })
    .await;
    let (installed, declared) = match prepared {
        Ok(Ok(rows)) => rows,
        Ok(Err(error)) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    if installed.is_empty() {
        let message = "no source is available; install an extension first";
        return report_to(stdout, stderr, message, json, 1, "error");
    }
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
    let mut errors: Vec<SearchError> = Vec::new();
    let mut matches: Vec<(String, SourceInfo)> = Vec::new();
    for record in &installed {
        let sources = match sources_for_installed(&client, record).await {
            Ok(sources) => sources,
            Err(error) => {
                let message = format!("cannot list sources for {}: {error}", record.package);
                errors.push(SearchError {
                    source_id: record.package.clone(),
                    message: message.clone(),
                });
                if error.is_bridge_failure() {
                    let details = json!({ "errors": &errors });
                    client.close().await;
                    return report_with_details(
                        stdout,
                        stderr,
                        &message,
                        json,
                        EXIT_BRIDGE_UNAVAILABLE,
                        "bridge_unavailable",
                        &details,
                    );
                }
                let _ = writeln!(stderr, "warning: {message}");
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
    if matches.is_empty() {
        if !errors.is_empty() {
            let message = format!("cannot search: {}", errors[0].message);
            let details = json!({ "errors": &errors });
            client.close().await;
            return report_with_details(stdout, stderr, &message, json, 1, "error", &details);
        }
        let message = match selector {
            Some(value) => format!("no source matches {value}"),
            None => "no source is available; install an extension first".to_owned(),
        };
        let (code, error_code) = match selector {
            Some(_) => (EXIT_USAGE, "usage"),
            None => (1, "error"),
        };
        client.close().await;
        return report_to(stdout, stderr, &message, json, code, error_code);
    }
    if selector.is_some() && matches.len() > 1 {
        let candidates: Vec<_> = matches
            .iter()
            .map(|(_, source)| format!("{} ({})", source.name, source.id))
            .collect();
        let message = format!(
            "source is ambiguous; pass --source with one of: {}",
            candidates.join(", ")
        );
        client.close().await;
        return report_to(stdout, stderr, &message, json, 1, "error");
    }
    let mut results: Vec<SearchResult> = Vec::new();
    let mut succeeded = 0usize;
    for (jar_path, source) in &matches {
        match client
            .get_search_manga(Path::new(jar_path), &source.id, 1, query, &filters)
            .await
        {
            Ok(page) => {
                succeeded += 1;
                for manga in page.mangas {
                    results.push(SearchResult {
                        title: manga.title,
                        url: manga.url,
                        thumbnail_url: manga.thumbnail_url,
                        source_id: source.id.clone(),
                        source_name: source.name.clone(),
                    });
                }
            }
            Err(error) if error.is_bridge_failure() => {
                let _ = writeln!(stderr, "warning: bridge failed while searching: {error}");
                let _ = stderr.flush();
                let message = format!("cannot search {} ({}): {error}", source.name, source.id);
                errors.push(SearchError {
                    source_id: source.id.clone(),
                    message: message.clone(),
                });
                let details = json!({ "errors": &errors });
                client.close().await;
                return report_with_details(
                    stdout,
                    stderr,
                    &message,
                    json,
                    EXIT_BRIDGE_UNAVAILABLE,
                    "bridge_unavailable",
                    &details,
                );
            }
            Err(error) => {
                let _ = writeln!(stderr, "warning: source {} failed: {error}", source.id);
                let _ = stderr.flush();
                errors.push(SearchError {
                    source_id: source.id.clone(),
                    message: error.to_string(),
                });
            }
        }
    }
    if succeeded == 0 {
        let details = json!({ "errors": &errors });
        client.close().await;
        return report_with_details(
            stdout,
            stderr,
            "no source returned results",
            json,
            1,
            "error",
            &details,
        );
    }
    let code = emit_search(
        query,
        &results,
        &SearchDetails { errors },
        json,
        stdout,
        stderr,
    );
    client.close().await;
    code
}

fn emit_search(
    query: &str,
    results: &[SearchResult],
    details: &SearchDetails,
    json: bool,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    let data = json!({
        "ok": true,
        "command": "search",
        "query": query,
        "count": results.len(),
        "results": results,
        "details": details,
    });
    let mut lines = Vec::new();
    for result in results {
        lines.push(format!(
            "TITLE={} URL={} COVER={} SOURCE={}",
            result.title, result.url, result.thumbnail_url, result.source_name
        ));
    }
    if lines.is_empty() {
        lines.push("no series found".to_owned());
    }
    for error in &details.errors {
        lines.push(format!(
            "warning: source {} failed: {}",
            error.source_id, error.message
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
