// SPDX-License-Identifier: GPL-3.0-or-later

//! Extension install, removal, and browsing commands.

use std::{fs, io::Write, path::Path, sync::Arc};

use serde_json::{Value, json};
use zxcp_bridge::{FilterDefinition, PreferenceInfo, SourceInfo, SpawnTransport};
use zxcp_ext::{BrowseExtension, Store, index::NO_SIGNING_KEY, install as ext_install};

use crate::{
    bridge::{connect_client, sources_for_installed, verify_artifact_with},
    cli::ExtCommand,
    config::DATABASE_FILE,
    confirmation::{Confirmation, confirm_prompt, identity_confirmed},
    output::{
        Failure, escape_terminal, failure_for_bridge_error, failure_for_ext_error, report_ext_error,
    },
};

pub(crate) async fn run_ext_info(
    package: &str,
    json: bool,
    factory: SpawnTransport,
    data_dir: &Path,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    if package.trim().is_empty() {
        return Failure::Usage.report(stdout, stderr, "package must not be empty", json);
    }
    let database = data_dir.join(DATABASE_FILE);
    let requested = package.to_owned();
    // rusqlite reads run on a blocking worker so a locked database cannot stall the runtime.
    let found = tokio::task::spawn_blocking(move || {
        let store = Store::open(&database)?;
        store.find_installed(&requested)
    })
    .await;
    let installed = match found {
        Ok(Ok(Some(row))) => row,
        Ok(Ok(None)) => {
            return Failure::Error.report(
                stdout,
                stderr,
                &format!("extension is not installed: {package}"),
                json,
            );
        }
        Ok(Err(error)) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
        Err(error) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
    };
    let declared = (!installed.extension_lib.is_empty()).then(|| installed.extension_lib.clone());
    let mut client = match connect_client(factory, declared.as_deref(), None).await {
        Ok(client) => client,
        Err(error) => {
            return Failure::BridgeUnavailable.report(stdout, stderr, &error.to_string(), json);
        }
    };
    let sources = match sources_for_installed(&client, &installed).await {
        Ok(sources) => sources,
        Err(error) => {
            let message = format!(
                "cannot list sources for {package} ({}): {error}",
                installed.jar_path
            );
            let failure = failure_for_bridge_error(&error);
            client.close().await;
            return failure.report(stdout, stderr, &message, json);
        }
    };
    let code = emit_sources(package, &sources, json, stdout, stderr);
    client.close().await;
    code
}

/// Which source detail a command asks the bridge for.
pub(crate) enum SourceDetailQuery {
    /// Filter definitions.
    Filters,
    /// Recorded preference screen.
    Preferences,
}

/// Options for one source detail request.
pub(crate) struct SourceDetailOptions<'a> {
    /// Source id or name selector.
    pub(crate) selector: Option<&'a str>,
    /// Which detail to read.
    pub(crate) query: SourceDetailQuery,
}

/// Shows filter definitions or a preference screen for one source of an installed extension.
pub(crate) async fn run_ext_source_detail(
    package: &str,
    options: SourceDetailOptions<'_>,
    json: bool,
    factory: SpawnTransport,
    data_dir: &Path,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    let SourceDetailOptions { selector, query } = options;
    if package.trim().is_empty() {
        return Failure::Usage.report(stdout, stderr, "package must not be empty", json);
    }
    let database = data_dir.join(DATABASE_FILE);
    let store = match Store::open(&database) {
        Ok(store) => store,
        Err(error) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
    };
    let installed = match store.find_installed(package) {
        Ok(Some(row)) => row,
        Ok(None) => {
            return Failure::Error.report(
                stdout,
                stderr,
                &format!("extension is not installed: {package}"),
                json,
            );
        }
        Err(error) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
    };
    let declared = (!installed.extension_lib.is_empty()).then(|| installed.extension_lib.clone());
    let mut client = match connect_client(factory, declared.as_deref(), None).await {
        Ok(client) => client,
        Err(error) => {
            return Failure::BridgeUnavailable.report(stdout, stderr, &error.to_string(), json);
        }
    };
    let sources = match sources_for_installed(&client, &installed).await {
        Ok(sources) => sources,
        Err(error) => {
            let message = format!(
                "cannot list sources for {package} ({}): {error}",
                installed.jar_path
            );
            let failure = failure_for_bridge_error(&error);
            client.close().await;
            return failure.report(stdout, stderr, &message, json);
        }
    };
    let source = match select_source(&sources, selector) {
        Ok(source) => source.clone(),
        Err((message, failure)) => {
            client.close().await;
            return failure.report(stdout, stderr, &message, json);
        }
    };
    let jar_path = Path::new(&installed.jar_path);
    let code = match query {
        SourceDetailQuery::Filters => match client.get_filter_list(jar_path, &source.id).await {
            Ok(definitions) => emit_filters(package, &source, &definitions, json, stdout, stderr),
            Err(error) => report_detail_error(
                &format!(
                    "cannot read filters for {} ({}): {error}",
                    source.name, source.id
                ),
                &error,
                json,
                stdout,
                stderr,
            ),
        },
        SourceDetailQuery::Preferences => {
            match client.get_preference_screen(jar_path, &source.id).await {
                Ok(screen) => emit_preferences(package, &source, &screen, json, stdout, stderr),
                Err(error) => report_detail_error(
                    &format!(
                        "cannot read preferences for {} ({}): {error}",
                        source.name, source.id
                    ),
                    &error,
                    json,
                    stdout,
                    stderr,
                ),
            }
        }
    };
    client.close().await;
    code
}

fn select_source<'a>(
    sources: &'a [SourceInfo],
    selector: Option<&str>,
) -> Result<&'a SourceInfo, (String, Failure)> {
    let matches: Vec<&SourceInfo> = match selector {
        Some(value) => {
            let by_id: Vec<&SourceInfo> =
                sources.iter().filter(|source| source.id == value).collect();
            if by_id.is_empty() {
                let folded = value.to_lowercase();
                sources
                    .iter()
                    .filter(|source| source.name.to_lowercase() == folded)
                    .collect()
            } else {
                by_id
            }
        }
        None => sources.iter().collect(),
    };
    match matches.as_slice() {
        [only] => Ok(only),
        [] => Err((
            match selector {
                Some(value) => format!("no source matches {value}"),
                None => "extension publishes no sources".to_owned(),
            },
            Failure::Usage,
        )),
        many => {
            let candidates: Vec<_> = many
                .iter()
                .map(|source| format!("{} ({})", source.name, source.id))
                .collect();
            Err((
                format!(
                    "source is ambiguous; pass --source with one of: {}",
                    candidates.join(", ")
                ),
                Failure::Error,
            ))
        }
    }
}

fn report_detail_error(
    message: &str,
    error: &zxcp_bridge::BridgeError,
    json: bool,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    failure_for_bridge_error(error).report(stdout, stderr, message, json)
}

fn source_json(source: &SourceInfo) -> Value {
    json!({
        "id": source.id,
        "name": source.name,
        "language": source.language,
    })
}

fn emit_filters(
    package: &str,
    source: &SourceInfo,
    definitions: &[FilterDefinition],
    json: bool,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    let data = json!({
        "ok": true,
        "command": "ext filters",
        "package": package,
        "source": source_json(source),
        "filters": definitions,
    });
    let mut lines = Vec::new();
    filter_lines(definitions, "", &mut lines);
    if lines.is_empty() {
        lines.push("no filters".to_owned());
    }
    let human = lines.join("\n");
    write_detail(&data, &human, json, stdout, stderr)
}

fn escaped_join(values: &[String], separator: &str) -> String {
    values
        .iter()
        .map(|value| escape_terminal(value))
        .collect::<Vec<_>>()
        .join(separator)
}

fn filter_lines(definitions: &[FilterDefinition], indent: &str, lines: &mut Vec<String>) {
    for definition in definitions {
        match definition {
            FilterDefinition::Header { name } => {
                lines.push(format!("{indent}HEADER name={}", escape_terminal(name)));
            }
            FilterDefinition::Separator { name } => {
                lines.push(format!("{indent}SEPARATOR name={}", escape_terminal(name)));
            }
            FilterDefinition::Text { name, value } => {
                lines.push(format!(
                    "{indent}TEXT name={} default={}",
                    escape_terminal(name),
                    escape_terminal(value)
                ));
            }
            FilterDefinition::Select {
                name,
                values,
                value,
            } => {
                lines.push(format!(
                    "{indent}SELECT name={} values={} default={value}",
                    escape_terminal(name),
                    escaped_join(values, "|"),
                ));
            }
            FilterDefinition::CheckBox { name, value } => {
                lines.push(format!(
                    "{indent}CHECKBOX name={} default={value}",
                    escape_terminal(name)
                ));
            }
            FilterDefinition::TriState { name, value } => {
                lines.push(format!(
                    "{indent}TRISTATE name={} default={value}",
                    escape_terminal(name)
                ));
            }
            FilterDefinition::Sort {
                name,
                values,
                value,
            } => {
                lines.push(format!(
                    "{indent}SORT name={} values={} default={} ascending={}",
                    escape_terminal(name),
                    escaped_join(values, "|"),
                    value.index,
                    value.ascending
                ));
            }
            FilterDefinition::Group { name, filters } => {
                lines.push(format!("{indent}GROUP name={}", escape_terminal(name)));
                filter_lines(filters, &format!("{indent}  "), lines);
            }
            FilterDefinition::Unsupported { name } => {
                lines.push(format!(
                    "{indent}UNSUPPORTED name={}",
                    escape_terminal(name)
                ));
            }
        }
    }
}

fn emit_preferences(
    package: &str,
    source: &SourceInfo,
    screen: &zxcp_bridge::PreferenceScreenInfo,
    json: bool,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    let data = json!({
        "ok": true,
        "command": "ext preferences",
        "package": package,
        "source": source_json(source),
        "configured": screen.configured,
        "preferences": screen.preferences,
    });
    let human = if screen.preferences.is_empty() {
        "no preferences".to_owned()
    } else {
        screen
            .preferences
            .iter()
            .map(preference_line)
            .collect::<Vec<_>>()
            .join("\n")
    };
    write_detail(&data, &human, json, stdout, stderr)
}

fn preference_line(preference: &PreferenceInfo) -> String {
    let mut parts = vec![format!("kind={}", escape_terminal(&preference.kind))];
    if let Some(key) = &preference.key {
        parts.push(format!("key={}", escape_terminal(key)));
    }
    if let Some(title) = &preference.title {
        parts.push(format!("title={}", escape_terminal(title)));
    }
    if let Some(summary) = &preference.summary {
        parts.push(format!("summary={}", escape_terminal(summary)));
    }
    parts.push(format!("enabled={}", preference.enabled));
    parts.push(format!("visible={}", preference.visible));
    if let Some(checked) = preference.checked {
        parts.push(format!("checked={checked}"));
    }
    if let Some(text) = &preference.text {
        parts.push(format!("text={}", escape_terminal(text)));
    }
    if let Some(value) = &preference.value {
        parts.push(format!("value={}", escape_terminal(&value.to_string())));
    }
    if let Some(values) = &preference.values {
        parts.push(format!("values={}", escaped_join(values, ",")));
    }
    if let Some(entries) = &preference.entries {
        parts.push(format!("entries={}", escaped_join(entries, "|")));
    }
    if let Some(entry_values) = &preference.entry_values {
        parts.push(format!("entryValues={}", escaped_join(entry_values, "|")));
    }
    format!("PREFERENCE {}", parts.join(" "))
}

fn write_detail(
    data: &Value,
    human: &str,
    json: bool,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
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

fn emit_sources(
    package: &str,
    sources: &[SourceInfo],
    json: bool,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    let rows: Vec<_> = sources
        .iter()
        .map(|source| {
            json!({
                "id": source.id,
                "name": source.name,
                "language": source.language,
            })
        })
        .collect();
    let data = json!({
        "ok": true,
        "command": "ext info",
        "package": package,
        "sources": rows,
    });
    let lines: Vec<_> = sources
        .iter()
        .map(|source| {
            format!(
                "ID={} NAME={} LANGUAGE={}",
                escape_terminal(&source.id),
                escape_terminal(&source.name),
                escape_terminal(&source.language)
            )
        })
        .collect();
    let human = if lines.is_empty() {
        "no sources found".to_owned()
    } else {
        lines.join("\n")
    };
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

pub(crate) fn run_ext(
    action: &ExtCommand,
    json: bool,
    quiet: bool,
    data_dir: &Path,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    if let Err(error) = fs::create_dir_all(data_dir) {
        return Failure::Error.report(stdout, stderr, &error.to_string(), json);
    }
    let database = data_dir.join(DATABASE_FILE);
    let outcome = Store::open(&database).and_then(|store| match action {
        ExtCommand::List => store.list_browse_extensions(None),
        ExtCommand::Search { query } => store.list_browse_extensions(Some(query)),
        _ => Err(zxcp_ext::Error::InvalidIndex {
            detail: "operation is not available here".to_owned(),
        }),
    });
    match outcome {
        Ok(rows) => {
            let (command, query) = match action {
                ExtCommand::List => ("ext list", None),
                ExtCommand::Search { query } => ("ext search", Some(query.as_str())),
                ExtCommand::Install { .. } => ("ext install", None),
                ExtCommand::Info { .. } => ("ext info", None),
                ExtCommand::Filters { .. } => ("ext filters", None),
                ExtCommand::Preferences { .. } => ("ext preferences", None),
                ExtCommand::Update { .. } => ("ext update", None),
                ExtCommand::Remove { .. } => ("ext remove", None),
            };
            let data = browse_json(command, query, &rows);
            let human = browse_human(&rows);
            emit_browse(&data, &human, json, quiet, stdout, stderr)
        }
        Err(error) => Failure::Error.report(stdout, stderr, &error.to_string(), json),
    }
}

pub(crate) struct InstallOptions {
    pub(crate) json: bool,
    pub(crate) yes: bool,
}

pub(crate) async fn run_install(
    package: &str,
    options: InstallOptions,
    factory: SpawnTransport,
    data_dir: &Path,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
    confirmation: &Arc<Confirmation>,
) -> i32 {
    let json = options.json;
    let yes = options.yes;
    if package.trim().is_empty() {
        return Failure::Usage.report(stdout, stderr, "package must not be empty", json);
    }
    if let Err(error) = tokio::fs::create_dir_all(data_dir).await {
        return Failure::Error.report(stdout, stderr, &error.to_string(), json);
    }
    let database = data_dir.join(DATABASE_FILE);
    let prepare_dir = data_dir.to_path_buf();
    let prepare_database = database.clone();
    let prepare_package = package.to_owned();
    let prepared = tokio::task::spawn_blocking(move || {
        ext_install::prepare(&prepare_dir, &prepare_database, &prepare_package)
    })
    .await;
    let mut pending = match prepared {
        Ok(Ok(ext_install::Preparation::Install(pending))) => pending,
        Ok(Ok(ext_install::Preparation::AlreadyInstalled(row))) => {
            return emit_install(&ext_install::outcome(&row, true), json, stdout, stderr);
        }
        Ok(Err(error)) => return report_ext_error(&error, None, json, stdout, stderr),
        Err(error) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
    };

    let verification = verify_artifact_with(factory, &pending.staging_path).await;
    let digests = match verification {
        Ok(digests) => digests,
        Err(error) => {
            let message = format!(
                "cannot verify JAR {} for package {package}: {error}",
                pending.staging_path.display()
            );
            discard_pending(pending).await;
            let failure = failure_for_bridge_error(&error);
            return failure.report(stdout, stderr, &message, json);
        }
    };

    let fingerprint = match ext_install::select_signer(&pending.repository.signing_key, &digests) {
        Ok(fingerprint) => fingerprint,
        Err(error) if failure_for_ext_error(&error) == Failure::TrustConfirmationRequired => {
            let proposed = match &error {
                zxcp_ext::Error::FingerprintChanged { actual, .. } => actual.clone(),
                _ => digests.first().cloned().unwrap_or_default(),
            };
            if pending.repository.signing_key != NO_SIGNING_KEY {
                discard_pending(pending).await;
                return report_ext_error(&error, None, json, stdout, stderr);
            }
            if !identity_confirmed(&error, yes, stderr, confirmation).await {
                discard_pending(pending).await;
                return report_ext_error(&error, None, json, stdout, stderr);
            }
            let pin_database = database.clone();
            let pin_url = pending.repository.index_url.clone();
            let pin_fingerprint = proposed.clone();
            let created = tokio::task::spawn_blocking(move || {
                let store = Store::open(&pin_database)?;
                store.confirm_signing_key_if_expected(&pin_url, NO_SIGNING_KEY, &pin_fingerprint)
            })
            .await;
            match created {
                Ok(Ok(())) => {
                    pending.repository.signing_key = proposed.clone();
                    proposed
                }
                Ok(Err(pin_error)) => {
                    let already_created = matches!(
                        &pin_error,
                        zxcp_ext::Error::FingerprintChanged { actual, .. } if *actual == proposed
                    );
                    if already_created {
                        pending.repository.signing_key = proposed.clone();
                        proposed
                    } else {
                        discard_pending(pending).await;
                        return report_ext_error(&pin_error, None, json, stdout, stderr);
                    }
                }
                Err(join_error) => {
                    discard_pending(pending).await;
                    return Failure::Error.report(stdout, stderr, &join_error.to_string(), json);
                }
            }
        }
        Err(error) => {
            discard_pending(pending).await;
            return report_ext_error(&error, None, json, stdout, stderr);
        }
    };

    let cleanup = pending.clone();
    let outcome =
        tokio::task::spawn_blocking(move || ext_install::finish(&database, pending, &fingerprint))
            .await;
    match outcome {
        Ok(Ok(installed)) => emit_install(&installed, json, stdout, stderr),
        Ok(Err(error)) => report_ext_error(&error, None, json, stdout, stderr),
        Err(error) => {
            discard_pending(cleanup).await;
            Failure::Error.report(stdout, stderr, &error.to_string(), json)
        }
    }
}

pub(crate) async fn run_ext_remove(
    package: &str,
    json: bool,
    yes: bool,
    data_dir: &Path,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
    confirmation: &Arc<Confirmation>,
) -> i32 {
    if package.trim().is_empty() {
        return Failure::Usage.report(stdout, stderr, "package must not be empty", json);
    }
    if let Err(error) = tokio::fs::create_dir_all(data_dir).await {
        return Failure::Error.report(stdout, stderr, &error.to_string(), json);
    }
    let database = data_dir.join(DATABASE_FILE);
    let remove_database = database.clone();
    let requested = package.to_owned();
    let installed = match tokio::task::spawn_blocking(move || {
        let store = Store::open(&remove_database)?;
        store
            .find_installed(&requested)?
            .ok_or_else(|| zxcp_ext::Error::NotFound {
                package: requested.clone(),
            })
    })
    .await
    {
        Ok(Ok(installed)) => installed,
        Ok(Err(error)) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
        Err(error) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
    };
    let prompt = format!("remove installed extension {package}? [y/N]");
    if !confirm_prompt(&prompt, yes, stderr, confirmation).await {
        return Failure::ConfirmationRequired.report_with_details(
            stdout,
            stderr,
            "removal needs confirmation; pass --yes or answer y at the prompt to confirm",
            json,
            &json!({ "package": package }),
        );
    }
    let remove_database = database.clone();
    let remove_dir = data_dir.to_path_buf();
    let removed = tokio::task::spawn_blocking(move || {
        ext_install::remove(&remove_dir, &remove_database, &installed)
    })
    .await;
    let installed = match removed {
        Ok(Ok(installed)) => installed,
        Ok(Err(error)) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
        Err(error) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
    };
    let data = json!({
        "ok": true,
        "command": "ext remove",
        "package": installed.package,
    });
    let human = format!("removed extension {}", installed.package);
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

pub(crate) async fn discard_pending(pending: ext_install::PendingInstall) {
    let _ = tokio::task::spawn_blocking(move || ext_install::discard(&pending)).await;
}

fn emit_install(
    outcome: &ext_install::InstallOutcome,
    json: bool,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    let data = json!({
        "ok": true,
        "command": "ext install",
        "package": outcome.package,
        "versionCode": outcome.version_code,
        "versionName": outcome.version_name,
        "jarPath": outcome.jar_path,
        "signerFingerprint": outcome.signer_fingerprint,
        "alreadyInstalled": outcome.already_installed,
    });
    let state = if outcome.already_installed {
        "already installed"
    } else {
        "installed"
    };
    let human = format!(
        "{state} {} {} with signer fingerprint {}",
        outcome.package, outcome.version_name, outcome.signer_fingerprint
    );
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

fn browse_json(command: &str, query: Option<&str>, rows: &[BrowseExtension]) -> Value {
    let extensions: Vec<_> = rows
        .iter()
        .map(|row| {
            let sources: Vec<_> = row
                .sources
                .iter()
                .map(|source| {
                    json!({
                        "id": source.source_id.to_string(),
                        "name": source.name,
                        "language": source.language,
                    })
                })
                .collect();
            json!({
                "repository": row.repository,
                "package": row.package,
                "name": row.name,
                "versionCode": row.version_code,
                "versionName": row.version_name,
                "language": row.language,
                "badge": row.badge,
                "sources": sources,
                "installed": row.installed,
                "supported": row.supported,
                "unsupportedReason": row.unsupported_reason,
            })
        })
        .collect();
    json!({
        "ok": true,
        "command": command,
        "query": query,
        "count": rows.len(),
        "extensions": extensions,
    })
}

fn browse_human(rows: &[BrowseExtension]) -> String {
    if rows.is_empty() {
        return "no extensions found".to_owned();
    }
    let mut lines = vec![format!("{} extensions found", rows.len())];
    for row in rows {
        let sources: Vec<_> = row
            .sources
            .iter()
            .map(|source| escape_terminal(&source.name))
            .collect();
        let installed = if row.installed { "yes" } else { "no" };
        lines.push(format!(
            "NAME={} PACKAGE={} CODE={} VERSION={} LANGUAGE={} BADGE={} INSTALLED={} SOURCES={}",
            escape_terminal(&row.name),
            escape_terminal(&row.package),
            row.version_code,
            escape_terminal(&row.version_name),
            escape_terminal(&row.language),
            escape_terminal(&row.badge),
            installed,
            sources.join(", ")
        ));
        if let Some(reason) = &row.unsupported_reason {
            lines.push(format!(
                "warning: {}: {}",
                escape_terminal(&row.package),
                escape_terminal(reason)
            ));
        }
    }
    lines.join("\n")
}

fn emit_browse(
    data: &Value,
    human: &str,
    json: bool,
    quiet: bool,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    let written = if json {
        if !quiet {
            let _ = writeln!(stderr, "{human}");
        }
        writeln!(stdout, "{data}")
    } else if quiet {
        Ok(())
    } else {
        writeln!(stdout, "{human}")
    };
    match written {
        Ok(()) => 0,
        Err(error) => Failure::Error.report_write_failure(stderr, &error.to_string(), json),
    }
}

#[cfg(test)]
mod tests {
    use zxcp_bridge::SourceInfo;

    use super::select_source;
    use crate::output::Failure;

    fn source(id: &str, name: &str) -> SourceInfo {
        SourceInfo {
            id: id.to_owned(),
            name: name.to_owned(),
            language: "en".to_owned(),
        }
    }

    #[test]
    fn an_exact_source_id_wins_over_another_sources_name() {
        let sources = vec![source("42", "Other"), source("7", "42")];
        let selected = select_source(&sources, Some("42")).expect("exact id selects one source");
        assert_eq!(selected.id, "42");
        assert_eq!(selected.name, "Other");
    }

    #[test]
    fn an_accented_uppercase_selector_matches_the_folded_source_name() {
        let sources = vec![source("42", "Other"), source("7", "münchen")];
        let selected =
            select_source(&sources, Some("MÜNCHEN")).expect("folded name selects one source");
        assert_eq!(selected.id, "7");
    }

    #[test]
    fn a_name_only_selector_still_matches_by_name() {
        let sources = vec![source("42", "Other"), source("7", "Answer")];
        let selected = select_source(&sources, Some("answer")).expect("name selects one source");
        assert_eq!(selected.id, "7");
    }

    #[test]
    fn a_source_matching_by_both_id_and_name_selects_once() {
        let sources = vec![source("42", "42"), source("7", "Other")];
        let selected = select_source(&sources, Some("42")).expect("one source matches");
        assert_eq!(selected.id, "42");
    }

    #[test]
    fn an_unmatched_selector_keeps_the_no_match_error() {
        let sources = vec![source("42", "Other")];
        let error = select_source(&sources, Some("missing")).expect_err("no source matches");
        assert_eq!(
            error,
            ("no source matches missing".to_owned(), Failure::Usage)
        );
    }
}
