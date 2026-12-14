// SPDX-License-Identifier: GPL-3.0-or-later

//! Searches installed sources and reports per-source failures beside the results.

use std::{collections::HashSet, io::Write, path::Path, sync::Arc};

use serde_json::json;
use zxcp_bridge::{SearchFilter, SpawnTransport};
use zxcp_core::library_version_supported;
use zxcp_ext::Store;

use crate::{
    bridge::{
        SelectedSource, close_arc_client, connect_client, fan_out_bounded, select_sources,
        source_candidate_label, sources_for_installed_all,
    },
    config::DATABASE_FILE,
    output::{Failure, escape_terminal},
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
    /// Package providing the source.
    package: String,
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
                ascending: None,
            })
        })
        .collect()
}

/// Arguments supplied to one source search.
pub(crate) struct SearchOptions<'a> {
    /// Text to match in series titles.
    pub(crate) query: &'a str,
    /// Source id or name that limits the search, or `PACKAGE:SOURCE_ID`.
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
    if selector.is_some_and(|value| value.trim().is_empty()) {
        return Failure::Usage.report(stdout, stderr, "--source must not be empty", json);
    }
    let filters = match parse_filters(filter_args) {
        Ok(filters) => filters,
        Err(message) => return Failure::Usage.report(stdout, stderr, &message, json),
    };
    let database = data_dir.join(DATABASE_FILE);
    // A colon prefix naming an installed package lists sources only for that
    // package; any other prefix stays part of a whole source name.
    let named_package = selector
        .and_then(|value| value.split_once(':'))
        .map(|(package, _)| package.to_owned());
    let prepared = tokio::task::spawn_blocking(move || {
        let store = Store::open(&database)?;
        let mut installed = store.list_installed()?;
        let named_package =
            named_package.filter(|package| installed.iter().any(|row| &row.package == package));
        if let Some(package) = &named_package {
            installed.retain(|row| row.package == *package);
        }
        let declared: Vec<String> = installed
            .iter()
            .filter(|row| !row.extension_lib.is_empty())
            .map(|row| row.extension_lib.clone())
            .collect();
        Ok::<_, zxcp_ext::Error>((installed, declared))
    })
    .await;
    let (installed, declared) = match prepared {
        Ok(Ok(rows)) => rows,
        Ok(Err(error)) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
        Err(error) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
    };
    if installed.is_empty() {
        if let Some(value) = selector {
            return Failure::Usage.report(
                stdout,
                stderr,
                &format!(
                    "no source matches {value}; pass --source PACKAGE:SOURCE_ID to name one package"
                ),
                json,
            );
        }
        let message = "no source is available; install an extension first";
        return Failure::Error.report(stdout, stderr, message, json);
    }
    let client = match connect_client(
        factory,
        declared
            .iter()
            .find(|v| library_version_supported(v))
            .map(String::as_str),
        None,
    )
    .await
    {
        Ok(client) => Arc::new(client),
        Err(error) => {
            return Failure::BridgeUnavailable.report(stdout, stderr, &error.to_string(), json);
        }
    };
    let mut errors: Vec<SearchError> = Vec::new();
    let mut candidates: Vec<SelectedSource> = Vec::new();
    let listings = sources_for_installed_all(Arc::clone(&client), &installed).await;
    for (record, listing) in installed.iter().zip(listings) {
        let sources = match listing {
            Ok(sources) => sources,
            Err(error) => {
                let message = format!("cannot list sources for {}: {error}", record.package);
                errors.push(SearchError {
                    source_id: record.package.clone(),
                    message: message.clone(),
                });
                if error.is_bridge_failure() {
                    let details = json!({ "errors": &errors });
                    close_arc_client(client).await;
                    return Failure::BridgeUnavailable
                        .report_with_details(stdout, stderr, &message, json, &details);
                }
                let _ = writeln!(stderr, "warning: {message}");
                let _ = stderr.flush();
                continue;
            }
        };
        for source in sources {
            candidates.push(SelectedSource {
                package: record.package.clone(),
                jar_path: record.jar_path.clone(),
                source,
            });
        }
    }
    let matches = select_sources(candidates, selector);
    if matches.is_empty() {
        if !errors.is_empty() {
            let message = format!("cannot search: {}", errors[0].message);
            let details = json!({ "errors": &errors });
            close_arc_client(client).await;
            return Failure::Error.report_with_details(stdout, stderr, &message, json, &details);
        }
        let (message, failure) = match selector {
            Some(value) => (
                format!(
                    "no source matches {value}; pass --source PACKAGE:SOURCE_ID to name one package"
                ),
                Failure::Usage,
            ),
            None => (
                "no source is available; install an extension first".to_owned(),
                Failure::Error,
            ),
        };
        close_arc_client(client).await;
        return failure.report(stdout, stderr, &message, json);
    }
    if selector.is_some() && matches.len() > 1 {
        let candidates: Vec<_> = matches.iter().map(source_candidate_label).collect();
        let message = format!(
            "source is ambiguous; pass --source with one of: {}",
            candidates.join(", ")
        );
        close_arc_client(client).await;
        return Failure::Error.report(stdout, stderr, &message, json);
    }
    let mut results: Vec<SearchResult> = Vec::new();
    let mut seen_results = HashSet::new();
    let mut succeeded = 0usize;
    let futures = matches
        .iter()
        .map(|candidate| {
            let client = Arc::clone(&client);
            let jar_path = candidate.jar_path.clone();
            let source_id = candidate.source.id.clone();
            let query = query.to_owned();
            let filters = filters.clone();
            async move {
                client
                    .get_search_manga(Path::new(&jar_path), &source_id, 1, &query, &filters)
                    .await
            }
        })
        .collect();
    let outcomes = fan_out_bounded(futures).await;
    for (candidate, outcome) in matches.iter().zip(outcomes) {
        let source = &candidate.source;
        match outcome {
            Ok(page) => {
                succeeded += 1;
                for manga in page.mangas {
                    // Two packages can provide one source id returning the
                    // same series. Keep one entry for that source and series.
                    if !seen_results.insert((source.id.clone(), manga.url.clone())) {
                        continue;
                    }
                    results.push(SearchResult {
                        title: manga.title,
                        url: manga.url,
                        thumbnail_url: manga.thumbnail_url,
                        source_id: source.id.clone(),
                        source_name: source.name.clone(),
                        package: candidate.package.clone(),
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
                close_arc_client(client).await;
                return Failure::BridgeUnavailable
                    .report_with_details(stdout, stderr, &message, json, &details);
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
        close_arc_client(client).await;
        return Failure::Error.report_with_details(
            stdout,
            stderr,
            "no source returned results",
            json,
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
    close_arc_client(client).await;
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
            "TITLE={} URL={} COVER={} SOURCE={} PACKAGE={}",
            escape_terminal(&result.title),
            escape_terminal(&result.url),
            escape_terminal(&result.thumbnail_url),
            escape_terminal(&result.source_name),
            escape_terminal(&result.package)
        ));
    }
    if lines.is_empty() {
        lines.push("no series found".to_owned());
    }
    for error in &details.errors {
        lines.push(format!(
            "warning: source {} failed: {}",
            escape_terminal(&error.source_id),
            escape_terminal(&error.message)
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
        Err(error) => Failure::Error.report_write_failure(stderr, &error.to_string(), json),
    }
}
