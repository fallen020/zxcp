// SPDX-License-Identifier: GPL-3.0-or-later

//! Repository registration, index refresh, signing-key confirmation, and removal.

use std::{collections::BTreeMap, fs, io::Write, path::Path, sync::Arc};

use serde_json::{Value, json};
use zxcp_ext::{
    ExtensionRecord, ExtensionSummary, LoadedRepository, SourceRecord, Store,
    finish_loading_repository, load_index, resolve_index_url,
};

use crate::{
    cli::RepoCommand,
    config::DATABASE_FILE,
    confirmation::{Confirmation, confirm_prompt, identity_confirmed, trust_details},
    output::{Failure, emit_output_to, escape_terminal, failure_for_ext_error, report_ext_error},
};

fn fingerprint_changed(pinned: &str, actual: &str) -> zxcp_ext::Error {
    zxcp_ext::Error::FingerprintChanged {
        pinned: pinned.to_owned(),
        actual: actual.to_owned(),
    }
}

pub(crate) fn run_repo(
    action: RepoCommand,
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
    match action {
        RepoCommand::List => {
            match Store::open(&database).and_then(|store| store.list_repositories()) {
                Ok(repositories) => {
                    let message = if json {
                        let rows: Vec<_> = repositories.iter().map(repository_json).collect();
                        json!({
                            "ok": true,
                            "command": "repo list",
                            "repositories": rows,
                        })
                        .to_string()
                    } else {
                        let mut lines = vec!["NAME INDEX URL FINGERPRINT".to_owned()];
                        for repository in &repositories {
                            lines.push(format!(
                                "{} {} {}",
                                escape_terminal(&repository.name),
                                repository.index_url,
                                repository.signing_key
                            ));
                        }
                        lines.join("\n")
                    };
                    emit_output_to(&message, None, json, quiet, stdout, stderr)
                }
                Err(error) => Failure::Error.report(stdout, stderr, &error.to_string(), json),
            }
        }
        _ => Failure::Error.report(
            stdout,
            stderr,
            "repository operation is not available here",
            json,
        ),
    }
}

struct RepositoryDiff {
    name: String,
    index_url: String,
    added: Vec<String>,
    removed: Vec<String>,
    changed: Vec<String>,
    sources_added: Vec<String>,
    sources_removed: Vec<String>,
    sources_changed: Vec<String>,
    signing_key_accepted: bool,
}

fn source_key(source: &SourceRecord) -> String {
    format!("{}/{}", source.package, source.source_id)
}

fn index_diff(
    repository: &zxcp_ext::Repository,
    old: &[ExtensionRecord],
    old_sources: &[SourceRecord],
    new: &[ExtensionSummary],
    new_sources: &[SourceRecord],
    signing_key_accepted: bool,
) -> RepositoryDiff {
    let before: BTreeMap<String, ExtensionRecord> = old
        .iter()
        .cloned()
        .map(|row| (row.package.clone(), row))
        .collect();
    let after: BTreeMap<String, ExtensionRecord> = new
        .iter()
        .map(ExtensionRecord::from)
        .map(|row| (row.package.clone(), row))
        .collect();
    let before_sources: BTreeMap<String, SourceRecord> = old_sources
        .iter()
        .cloned()
        .map(|row| (source_key(&row), row))
        .collect();
    let after_sources: BTreeMap<String, SourceRecord> = new_sources
        .iter()
        .cloned()
        .map(|row| (source_key(&row), row))
        .collect();
    RepositoryDiff {
        name: repository.name.clone(),
        index_url: repository.index_url.clone(),
        added: after
            .keys()
            .filter(|package| !before.contains_key(*package))
            .cloned()
            .collect(),
        removed: before
            .keys()
            .filter(|package| !after.contains_key(*package))
            .cloned()
            .collect(),
        changed: after
            .iter()
            .filter(|(package, row)| before.get(*package).is_some_and(|old| old != *row))
            .map(|(package, _)| package.clone())
            .collect(),
        sources_added: after_sources
            .keys()
            .filter(|key| !before_sources.contains_key(*key))
            .cloned()
            .collect(),
        sources_removed: before_sources
            .keys()
            .filter(|key| !after_sources.contains_key(*key))
            .cloned()
            .collect(),
        sources_changed: after_sources
            .iter()
            .filter(|(key, row)| before_sources.get(*key).is_some_and(|old| old != *row))
            .map(|(key, _)| key.clone())
            .collect(),
        signing_key_accepted,
    }
}

enum RefreshResult {
    Updated(RepositoryDiff),
    KeyChanged { index: zxcp_ext::index::Index },
}

fn refresh_repository(
    database: &Path,
    repository: &zxcp_ext::Repository,
) -> Result<RefreshResult, zxcp_ext::Error> {
    let mut store = Store::open(database)?;
    // The pinned key is checked from the index alone, before the separately
    // published extension list is fetched. The fetch runs outside any lock;
    // the rows this refresh replaces are captured inside the apply
    // transaction below, so the diff is computed against them after commit.
    let index = load_index(&repository.index_url)?;
    if index.signing_key != repository.signing_key {
        return Ok(RefreshResult::KeyChanged { index });
    }
    let loaded = finish_loading_repository(&repository.index_url, index)?;
    let sources = loaded.sources();
    let records: Vec<ExtensionRecord> = loaded.extensions.iter().map(Into::into).collect();
    // Compare-and-set on the pin read for this refresh: a repository removed
    // or re-pinned during the fetch is not recreated or overwritten.
    let replaced = store.replace_repository_if_current_capturing_replaced(
        &loaded.repository,
        &sources,
        &records,
        &repository.signing_key,
    )?;
    let diff = index_diff(
        repository,
        &replaced.extensions,
        &replaced.sources,
        &loaded.extensions,
        &sources,
        false,
    );
    Ok(RefreshResult::Updated(diff))
}

fn finish_key_change(
    database: &Path,
    repository: &zxcp_ext::Repository,
    index: zxcp_ext::index::Index,
    expected_pin: &str,
) -> Result<RepositoryDiff, zxcp_ext::Error> {
    let loaded = finish_loading_repository(&repository.index_url, index)?;
    accept_repository(database, repository, &loaded, expected_pin)
}

fn accept_repository(
    database: &Path,
    repository: &zxcp_ext::Repository,
    loaded: &LoadedRepository,
    expected_pin: &str,
) -> Result<RepositoryDiff, zxcp_ext::Error> {
    let mut store = Store::open(database)?;
    let sources = loaded.sources();
    let records: Vec<ExtensionRecord> = loaded.extensions.iter().map(Into::into).collect();
    let replaced = store.confirm_key_and_store_capturing_replaced(
        &loaded.repository,
        &sources,
        &records,
        &loaded.repository.signing_key,
        expected_pin,
    )?;
    Ok(index_diff(
        repository,
        &replaced.extensions,
        &replaced.sources,
        &loaded.extensions,
        &sources,
        true,
    ))
}

fn repository_diff_json(diff: &RepositoryDiff) -> Value {
    json!({
        "name": diff.name,
        "indexUrl": diff.index_url,
        "added": diff.added,
        "removed": diff.removed,
        "changed": diff.changed,
        "sourcesAdded": diff.sources_added,
        "sourcesRemoved": diff.sources_removed,
        "sourcesChanged": diff.sources_changed,
        "signingKeyAccepted": diff.signing_key_accepted,
    })
}

fn repository_diff_human(diff: &RepositoryDiff) -> String {
    format!(
        "{}: added {} removed {} changed {} sources added {} removed {} changed {}",
        escape_terminal(&diff.name),
        diff.added.len(),
        diff.removed.len(),
        diff.changed.len(),
        diff.sources_added.len(),
        diff.sources_removed.len(),
        diff.sources_changed.len()
    )
}

/// Records one repository failure with its index URL. A trust failure
/// outranks a general failure already recorded, so the reported condition
/// does not depend on repository order. A replaced failure is kept as a
/// human line.
fn record_update_failure(
    failure: &mut Option<(String, Failure, Value)>,
    failed: &mut Vec<Value>,
    human: &mut Vec<String>,
    repository: &zxcp_ext::Repository,
    condition: Failure,
    message: String,
    details: Value,
) {
    fn rank(condition: &Failure) -> u8 {
        u8::from(*condition == Failure::TrustConfirmationRequired)
    }
    let line = format!(
        "{} ({}): {message}",
        escape_terminal(&repository.name),
        repository.index_url
    );
    failed.push(json!({
        "name": repository.name,
        "indexUrl": repository.index_url,
        "message": message,
    }));
    match failure {
        None => *failure = Some((line, condition, details)),
        Some((old_message, existing, _)) if rank(&condition) > rank(existing) => {
            human.push(std::mem::take(old_message));
            *failure = Some((line, condition, details));
        }
        Some(_) => human.push(line),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "repository refresh, key confirmation, and result reporting form one update"
)]
pub(crate) async fn run_repo_update(
    json: bool,
    yes: bool,
    data_dir: &Path,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
    confirmation: &Arc<Confirmation>,
) -> i32 {
    if let Err(error) = tokio::fs::create_dir_all(data_dir).await {
        return Failure::Error.report(stdout, stderr, &error.to_string(), json);
    }
    let database = data_dir.join(DATABASE_FILE);
    let fetch_database = database.clone();
    let repositories = match tokio::task::spawn_blocking(move || {
        let store = Store::open(&fetch_database)?;
        store.list_repositories()
    })
    .await
    {
        Ok(Ok(repositories)) => repositories,
        Ok(Err(error)) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
        Err(error) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
    };

    let mut results = Vec::new();
    let mut human = Vec::new();
    let mut failed = Vec::new();
    let mut failure: Option<(String, Failure, Value)> = None;

    for repository in repositories {
        let refresh_database = database.clone();
        let refreshed_repository = repository.clone();
        let refreshed = tokio::task::spawn_blocking(move || {
            refresh_repository(&refresh_database, &refreshed_repository)
        })
        .await;
        match refreshed {
            Ok(Ok(RefreshResult::Updated(diff))) => {
                human.push(repository_diff_human(&diff));
                results.push(repository_diff_json(&diff));
            }
            Ok(Ok(RefreshResult::KeyChanged { index })) => {
                let error = fingerprint_changed(&repository.signing_key, &index.signing_key);
                let details = trust_details(&error);
                let accepted = identity_confirmed(&error, yes, stderr, confirmation).await;
                if accepted {
                    let accept_database = database.clone();
                    let expected_pin = repository.signing_key.clone();
                    let accept_repository_row = repository.clone();
                    match tokio::task::spawn_blocking(move || {
                        finish_key_change(
                            &accept_database,
                            &accept_repository_row,
                            index,
                            &expected_pin,
                        )
                    })
                    .await
                    {
                        Ok(Ok(diff)) => {
                            human.push(repository_diff_human(&diff));
                            results.push(repository_diff_json(&diff));
                        }
                        Ok(Err(error)) => {
                            let condition = failure_for_ext_error(&error);
                            let details = if condition == Failure::TrustConfirmationRequired {
                                trust_details(&error)
                            } else {
                                json!({})
                            };
                            record_update_failure(
                                &mut failure,
                                &mut failed,
                                &mut human,
                                &repository,
                                condition,
                                error.to_string(),
                                details,
                            );
                        }
                        Err(error) => {
                            record_update_failure(
                                &mut failure,
                                &mut failed,
                                &mut human,
                                &repository,
                                Failure::Error,
                                error.to_string(),
                                json!({}),
                            );
                        }
                    }
                } else {
                    record_update_failure(
                        &mut failure,
                        &mut failed,
                        &mut human,
                        &repository,
                        Failure::TrustConfirmationRequired,
                        error.to_string(),
                        details,
                    );
                }
            }
            Ok(Err(error)) => {
                let condition = failure_for_ext_error(&error);
                let mut details = if condition == Failure::TrustConfirmationRequired {
                    trust_details(&error)
                } else {
                    json!({})
                };
                if condition == Failure::TrustConfirmationRequired
                    && let Value::Object(map) = &mut details
                {
                    map.entry("pinnedFingerprint".to_owned())
                        .or_insert_with(|| json!(repository.signing_key));
                }
                record_update_failure(
                    &mut failure,
                    &mut failed,
                    &mut human,
                    &repository,
                    condition,
                    error.to_string(),
                    details,
                );
            }
            Err(error) => {
                record_update_failure(
                    &mut failure,
                    &mut failed,
                    &mut human,
                    &repository,
                    Failure::Error,
                    error.to_string(),
                    json!({}),
                );
            }
        }
    }

    if let Some((message, condition, mut details)) = failure {
        if let Value::Object(map) = &mut details {
            map.entry("repositories".to_owned())
                .or_insert_with(|| json!(results));
            map.insert("failedRepositories".to_owned(), json!(failed));
        }
        for line in &human {
            let _ = writeln!(stderr, "{line}");
        }
        return condition.report_with_details(stdout, stderr, &message, json, &details);
    }

    let data = json!({
        "ok": true,
        "command": "repo update",
        "repositories": results,
    });
    let written = if json {
        for line in &human {
            let _ = writeln!(stderr, "{line}");
        }
        writeln!(stdout, "{data}")
    } else {
        let mut result = Ok(());
        for line in &human {
            result = writeln!(stdout, "{line}");
            if result.is_err() {
                break;
            }
        }
        result
    };
    match written {
        Ok(()) => 0,
        Err(error) => Failure::Error.report_write_failure(stderr, &error.to_string(), json),
    }
}

enum RemoveInspection {
    Target {
        repository: zxcp_ext::Repository,
        installed_count: usize,
    },
    Ambiguous {
        name: String,
        candidates: Vec<String>,
    },
}

#[expect(
    clippy::too_many_arguments,
    reason = "name and URL selectors travel with the stream and confirmation arguments"
)]
pub(crate) async fn run_repo_remove(
    name: Option<&str>,
    url: Option<&str>,
    json: bool,
    yes: bool,
    data_dir: &Path,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
    confirmation: &Arc<Confirmation>,
) -> i32 {
    if name.is_some_and(|value| value.trim().is_empty())
        || url.is_some_and(|value| value.trim().is_empty())
    {
        return Failure::Usage.report(
            stdout,
            stderr,
            "repository name and --url must not be empty",
            json,
        );
    }
    if name.is_none() && url.is_none() {
        return Failure::Usage.report(
            stdout,
            stderr,
            "repo remove needs a repository name or --url INDEX_URL",
            json,
        );
    }
    if let Err(error) = tokio::fs::create_dir_all(data_dir).await {
        return Failure::Error.report(stdout, stderr, &error.to_string(), json);
    }
    let database = data_dir.join(DATABASE_FILE);
    let inspect_database = database.clone();
    let inspected_name = name.map(str::to_owned);
    let inspected_url = url.map(str::to_owned);
    let inspection = match tokio::task::spawn_blocking(move || {
        let store = Store::open(&inspect_database)?;
        if let Some(raw_url) = &inspected_url {
            let mut candidates = vec![raw_url.clone()];
            if let Ok(resolved) = resolve_index_url(raw_url)
                && resolved != *raw_url
            {
                candidates.push(resolved);
            }
            let mut found = None;
            for candidate in &candidates {
                if let Some(repository) = store.find_repository(candidate)? {
                    found = Some(repository);
                    break;
                }
            }
            let Some(repository) = found else {
                return Err(zxcp_ext::Error::RepositoryNotFound {
                    url: candidates.last().cloned().unwrap_or_default(),
                });
            };
            let count = store.installed_count_for_index_url(&repository.index_url)?;
            return Ok::<_, zxcp_ext::Error>(RemoveInspection::Target {
                repository,
                installed_count: count,
            });
        }
        let name = inspected_name.unwrap_or_default();
        let matches = store.repositories_by_name(&name)?;
        match matches.len() {
            0 => Err(zxcp_ext::Error::RepositoryNotFound { url: name }),
            1 => {
                let Some(repository) = matches.into_iter().next() else {
                    return Err(zxcp_ext::Error::RepositoryNotFound { url: name });
                };
                let count = store.installed_count_for_index_url(&repository.index_url)?;
                Ok(RemoveInspection::Target {
                    repository,
                    installed_count: count,
                })
            }
            _ => Ok(RemoveInspection::Ambiguous {
                candidates: matches
                    .iter()
                    .map(|repository| repository.index_url.clone())
                    .collect(),
                name,
            }),
        }
    })
    .await
    {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
        Err(error) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
    };
    let (target, installed_count) = match inspection {
        RemoveInspection::Target {
            repository,
            installed_count,
        } => (repository, installed_count),
        RemoveInspection::Ambiguous { name, candidates } => {
            return Failure::Error.report_with_details(
                stdout,
                stderr,
                &format!(
                    "multiple repositories are named {}; pass --url INDEX_URL with one of: {}",
                    escape_terminal(&name),
                    candidates.join(", ")
                ),
                json,
                &json!({ "candidates": candidates }),
            );
        }
    };
    if let Some(requested) = name
        && requested != target.name
    {
        return Failure::Usage.report(
            stdout,
            stderr,
            &format!(
                "repository at {} is named {}, not {requested}",
                target.index_url,
                escape_terminal(&target.name)
            ),
            json,
        );
    }
    if !yes {
        // Prompt with the inspected count, then re-read it before deleting and
        // prompt again while the count grows past what was shown. An install can
        // still commit between the last re-read and the delete transaction, so
        // the prompt can lag by that install; the reported count always comes
        // from inside the delete transaction.
        let mut count = installed_count;
        let mut shown_count = 0;
        loop {
            if count > shown_count {
                let prompt = format!(
                    "repository {} ({}) has {count} installed extension(s); remove it? [y/N]",
                    escape_terminal(&target.name),
                    target.index_url
                );
                let accepted = confirm_prompt(&prompt, yes, stderr, confirmation).await;
                if !accepted {
                    return Failure::ConfirmationRequired.report_with_details(
                        stdout,
                        stderr,
                        "removal needs confirmation because installed extensions came from this repository; pass --yes or answer y at the prompt to confirm",
                        json,
                        &json!({
                            "installedExtensions": count,
                            "indexUrl": target.index_url,
                        }),
                    );
                }
                shown_count = count;
            }
            let fresh_database = database.clone();
            let fresh_url = target.index_url.clone();
            let fresh = match tokio::task::spawn_blocking(move || {
                let store = Store::open(&fresh_database)?;
                store.installed_count_for_index_url(&fresh_url)
            })
            .await
            {
                Ok(Ok(fresh)) => fresh,
                Ok(Err(error)) => {
                    return Failure::Error.report(stdout, stderr, &error.to_string(), json);
                }
                Err(error) => {
                    return Failure::Error.report(stdout, stderr, &error.to_string(), json);
                }
            };
            if fresh <= shown_count {
                break;
            }
            count = fresh;
        }
    }
    let remove_database = database.clone();
    let inspected = target.clone();
    let installed_count = match tokio::task::spawn_blocking(move || {
        let store = Store::open(&remove_database)?;
        store.remove_repository_if_unchanged(&inspected)
    })
    .await
    {
        Ok(Ok(kept)) => kept,
        Ok(Err(error)) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
        Err(error) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
    };
    let data = json!({
        "ok": true,
        "command": "repo remove",
        "name": target.name,
        "indexUrl": target.index_url,
        "keptInstalledExtensions": installed_count,
        "removedInstalledExtensions": 0,
    });
    let human = format!(
        "removed repository {} ({}) with {installed_count} installed extension(s) unchanged",
        escape_terminal(&target.name),
        target.index_url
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

pub(crate) async fn run_repo_add(
    url: &str,
    json: bool,
    yes: bool,
    data_dir: &Path,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
    confirmation: &Arc<Confirmation>,
) -> i32 {
    if url.trim().is_empty() {
        return Failure::Usage.report(stdout, stderr, "repository URL must not be empty", json);
    }
    if let Err(error) = tokio::fs::create_dir_all(data_dir).await {
        return Failure::Error.report(stdout, stderr, &error.to_string(), json);
    }
    let database = data_dir.join(DATABASE_FILE);
    let index_url = match resolve_index_url(url) {
        Ok(resolved) => resolved,
        Err(error) => return report_ext_error(&error, None, json, stdout, stderr),
    };
    let fetch_database = database.clone();
    let fetch_url = index_url.clone();
    let fetched = match tokio::task::spawn_blocking(move || {
        let store = Store::open(&fetch_database)?;
        let pinned = store
            .find_repository(&fetch_url)?
            .map(|repo| repo.signing_key);
        // Keep the pin read before the fetch so a removed-key failure can
        // still report which fingerprint was pinned.
        let index = load_index(&fetch_url);
        Ok::<_, zxcp_ext::Error>((pinned, index))
    })
    .await
    {
        Ok(Ok(fetched)) => fetched,
        Ok(Err(error)) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
        Err(error) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
    };
    let (pinned, index) = match fetched {
        (pinned, Ok(index)) => (pinned, index),
        (pinned, Err(error)) => {
            return report_ext_error(&error, pinned.as_deref(), json, stdout, stderr);
        }
    };
    let changed = pinned.as_ref().is_some_and(|pin| pin != &index.signing_key);
    let confirm_pin = if changed {
        let pin = pinned.unwrap_or_default();
        let error = fingerprint_changed(&pin, &index.signing_key);
        if !identity_confirmed(&error, yes, stderr, confirmation).await {
            return Failure::TrustConfirmationRequired.report_with_details(
                stdout,
                stderr,
                &error.to_string(),
                json,
                &trust_details(&error),
            );
        }
        Some(pin)
    } else {
        None
    };
    let store_database = database.clone();
    let store_url = index_url.clone();
    let added = match tokio::task::spawn_blocking(move || {
        let loaded = finish_loading_repository(&store_url, index)?;
        let sources = loaded.sources();
        let extension_count = loaded.extensions.len();
        let extensions: Vec<ExtensionRecord> = loaded.extensions.iter().map(Into::into).collect();
        let mut store = Store::open(&store_database)?;
        if let Some(pin) = &confirm_pin {
            store.confirm_key_and_store_capturing_replaced(
                &loaded.repository,
                &sources,
                &extensions,
                &loaded.repository.signing_key,
                pin,
            )?;
        } else {
            store.add_repository_with_extensions(&loaded.repository, &sources, &extensions)?;
        }
        Ok::<_, zxcp_ext::Error>(AddedRepository {
            repository: loaded.repository,
            extension_count,
            source_count: sources.len(),
        })
    })
    .await
    {
        Ok(Ok(added)) => added,
        Ok(Err(error)) => return report_ext_error(&error, None, json, stdout, stderr),
        Err(error) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
    };
    let human = format!(
        "added {} ({}) with {} extensions and {} sources; fingerprint {}",
        escape_terminal(&added.repository.name),
        added.repository.index_url,
        added.extension_count,
        added.source_count,
        added.repository.signing_key
    );
    let message = if json {
        json!({
            "ok": true,
            "command": "repo add",
            "repository": repository_json(&added.repository),
            "extensionCount": added.extension_count,
            "sourceCount": added.source_count,
        })
        .to_string()
    } else {
        human.clone()
    };
    emit_output_to(&message, Some(&human), json, false, stdout, stderr)
}

struct AddedRepository {
    repository: zxcp_ext::Repository,
    extension_count: usize,
    source_count: usize,
}

fn repository_json(repository: &zxcp_ext::Repository) -> Value {
    json!({
        "name": repository.name,
        "indexUrl": repository.index_url,
        "fingerprint": repository.signing_key,
    })
}
