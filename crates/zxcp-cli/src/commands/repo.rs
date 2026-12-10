// SPDX-License-Identifier: GPL-3.0-or-later

//! Repository registration, index refresh, signing-key confirmation, and removal.

use std::{collections::BTreeMap, fs, io::Write, path::Path, sync::Arc};

use serde_json::{Value, json};
use zxcp_core::EXIT_TRUST_CONFIRMATION_REQUIRED;
use zxcp_ext::{
    ExtensionRecord, ExtensionSummary, LoadedRepository, Store, load_repository, resolve_index_url,
};

use crate::{
    cli::RepoCommand,
    config::DATABASE_FILE,
    confirmation::{
        Confirmation, confirm_prompt, identity_confirmed, is_trust_error, trust_details,
    },
    output::{emit_output_to, report_to, report_with_details},
};

pub(crate) fn run_repo(
    action: RepoCommand,
    json: bool,
    quiet: bool,
    data_dir: &Path,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    if let Err(error) = fs::create_dir_all(data_dir) {
        return report_to(stdout, stderr, &error.to_string(), json, 1, "error");
    }
    let database = data_dir.join(DATABASE_FILE);
    match action {
        RepoCommand::Add { url } => match add_repository(&url, &database) {
            Ok(added) => {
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
                    format!(
                        "added {} ({}) with {} extensions and {} sources",
                        added.repository.name,
                        added.repository.index_url,
                        added.extension_count,
                        added.source_count
                    )
                };
                emit_output_to(&message, None, json, quiet, stdout, stderr)
            }
            Err(error) => report_index_error(&error, json, stdout, stderr),
        },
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
                                repository.name, repository.index_url, repository.signing_key
                            ));
                        }
                        lines.join("\n")
                    };
                    emit_output_to(&message, None, json, quiet, stdout, stderr)
                }
                Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
            }
        }
        _ => report_to(
            stdout,
            stderr,
            "repository operation is not available here",
            json,
            1,
            "error",
        ),
    }
}

struct RepositoryDiff {
    name: String,
    index_url: String,
    added: Vec<String>,
    removed: Vec<String>,
    changed: Vec<String>,
    signing_key_accepted: bool,
}

fn index_diff(
    repository: &zxcp_ext::Repository,
    old: &[ExtensionRecord],
    new: &[ExtensionSummary],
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
        signing_key_accepted,
    }
}

enum RefreshResult {
    Updated(RepositoryDiff),
    KeyChanged {
        loaded: LoadedRepository,
        diff: RepositoryDiff,
    },
}

fn refresh_repository(
    database: &Path,
    repository: &zxcp_ext::Repository,
) -> Result<RefreshResult, zxcp_ext::Error> {
    let mut store = Store::open(database)?;
    let old = store.list_indexed_by_repository(&repository.index_url)?;
    let loaded = load_repository(&repository.index_url, None)?;
    let diff = index_diff(repository, &old, &loaded.extensions, false);
    if loaded.repository.signing_key != repository.signing_key {
        return Ok(RefreshResult::KeyChanged { loaded, diff });
    }
    let sources = loaded.sources();
    let records: Vec<ExtensionRecord> = loaded.extensions.iter().map(Into::into).collect();
    store.replace_repository_if_current(
        &loaded.repository,
        &sources,
        &records,
        &repository.signing_key,
    )?;
    Ok(RefreshResult::Updated(diff))
}

fn accept_repository(
    database: &Path,
    loaded: &LoadedRepository,
    mut diff: RepositoryDiff,
    expected_pin: &str,
) -> Result<RepositoryDiff, zxcp_ext::Error> {
    let mut store = Store::open(database)?;
    let sources = loaded.sources();
    let records: Vec<ExtensionRecord> = loaded.extensions.iter().map(Into::into).collect();
    diff.signing_key_accepted = true;
    store.confirm_key_and_store(
        &loaded.repository,
        &sources,
        &records,
        &loaded.repository.signing_key,
        expected_pin,
    )?;
    Ok(diff)
}

fn repository_diff_json(diff: &RepositoryDiff) -> Value {
    json!({
        "name": diff.name,
        "indexUrl": diff.index_url,
        "added": diff.added,
        "removed": diff.removed,
        "changed": diff.changed,
        "signingKeyAccepted": diff.signing_key_accepted,
    })
}

fn repository_diff_human(diff: &RepositoryDiff) -> String {
    format!(
        "{}: added {} removed {} changed {}",
        diff.name,
        diff.added.len(),
        diff.removed.len(),
        diff.changed.len()
    )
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
        return report_to(stdout, stderr, &error.to_string(), json, 1, "error");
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
        Ok(Err(error)) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };

    let mut results = Vec::new();
    let mut human = Vec::new();
    let mut failure: Option<(String, &'static str, Value, i32)> = None;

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
            Ok(Ok(RefreshResult::KeyChanged { loaded, diff })) => {
                let error = zxcp_ext::Error::FingerprintChanged {
                    pinned: repository.signing_key.clone(),
                    actual: loaded.repository.signing_key.clone(),
                };
                let details = trust_details(&error);
                let accepted = identity_confirmed(&error, yes, stderr, confirmation).await;
                if accepted {
                    let accept_database = database.clone();
                    let expected_pin = repository.signing_key.clone();
                    match tokio::task::spawn_blocking(move || {
                        accept_repository(&accept_database, &loaded, diff, &expected_pin)
                    })
                    .await
                    {
                        Ok(Ok(diff)) => {
                            human.push(repository_diff_human(&diff));
                            results.push(repository_diff_json(&diff));
                        }
                        Ok(Err(error)) => {
                            human.push(format!("{}: {error}", repository.name));
                            if failure.is_none() {
                                failure = Some((error.to_string(), "error", json!({}), 1));
                            }
                        }
                        Err(error) => {
                            human.push(format!("{}: {error}", repository.name));
                            if failure.is_none() {
                                failure = Some((error.to_string(), "error", json!({}), 1));
                            }
                        }
                    }
                } else {
                    let mut details = details;
                    if let Value::Object(map) = &mut details {
                        map.insert("repositories".to_owned(), json!(results));
                    }
                    failure = Some((
                        error.to_string(),
                        "trust_confirmation_required",
                        details,
                        EXIT_TRUST_CONFIRMATION_REQUIRED,
                    ));
                    human.push(format!("{}: confirmation required", repository.name));
                    break;
                }
            }
            Ok(Err(error)) => {
                human.push(format!("{}: {error}", repository.name));
                if failure.is_none() {
                    failure = Some((error.to_string(), "error", json!({}), 1));
                }
            }
            Err(error) => {
                human.push(format!("{}: {error}", repository.name));
                if failure.is_none() {
                    failure = Some((error.to_string(), "error", json!({}), 1));
                }
            }
        }
    }

    if let Some((message, code, mut details, exit_code)) = failure {
        if let Value::Object(map) = &mut details {
            map.entry("repositories".to_owned())
                .or_insert_with(|| json!(results));
        }
        for line in &human {
            let _ = writeln!(stderr, "{line}");
        }
        return report_with_details(stdout, stderr, &message, json, exit_code, code, &details);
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
        Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    }
}

pub(crate) async fn run_repo_remove(
    name: &str,
    json: bool,
    yes: bool,
    data_dir: &Path,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
    confirmation: &Arc<Confirmation>,
) -> i32 {
    if let Err(error) = tokio::fs::create_dir_all(data_dir).await {
        return report_to(stdout, stderr, &error.to_string(), json, 1, "error");
    }
    let database = data_dir.join(DATABASE_FILE);
    let inspect_database = database.clone();
    let inspected_name = name.to_owned();
    let inspection = match tokio::task::spawn_blocking(move || {
        let store = Store::open(&inspect_database)?;
        let matches = store.repositories_by_name(&inspected_name)?;
        let count = store.installed_count_for_repository(&inspected_name)?;
        Ok::<_, zxcp_ext::Error>((matches, count))
    })
    .await
    {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    let (matches, installed_count) = inspection;
    if matches.is_empty() {
        let error = zxcp_ext::Error::RepositoryNotFound {
            url: name.to_owned(),
        };
        return report_to(stdout, stderr, &error.to_string(), json, 1, "error");
    }
    if matches.len() > 1 {
        let error = zxcp_ext::Error::AmbiguousRepositoryName {
            name: name.to_owned(),
        };
        return report_to(stdout, stderr, &error.to_string(), json, 1, "error");
    }
    if installed_count > 0 && !yes {
        let prompt = format!(
            "repository {name} has {installed_count} installed extension(s); remove it? [y/N]"
        );
        let accepted = confirm_prompt(&prompt, yes, stderr, confirmation).await;
        if !accepted {
            return report_with_details(
                stdout,
                stderr,
                "removal needs confirmation because installed extensions came from this repository",
                json,
                1,
                "error",
                &json!({ "installedExtensions": installed_count }),
            );
        }
    }
    let remove_database = database.clone();
    let removed_name = name.to_owned();
    match tokio::task::spawn_blocking(move || {
        let store = Store::open(&remove_database)?;
        store.remove_repository(&removed_name)
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    }
    let data = json!({
        "ok": true,
        "command": "repo remove",
        "name": name,
        "removedInstalledExtensions": installed_count,
    });
    let human = format!(
        "removed repository {name} with {installed_count} installed extension(s) unchanged"
    );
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

fn add_repository(url: &str, database: &Path) -> Result<AddedRepository, zxcp_ext::Error> {
    let index_url = resolve_index_url(url)?;
    let mut store = Store::open(database)?;
    let pinned = store
        .find_repository(&index_url)?
        .map(|repo| repo.signing_key);
    let loaded = load_repository(&index_url, pinned.as_deref())?;
    let sources = loaded.sources();
    let source_count = sources.len();
    let extension_count = loaded.extensions.len();
    let extensions: Vec<ExtensionRecord> = loaded.extensions.iter().map(Into::into).collect();
    store.add_repository_with_extensions(&loaded.repository, &sources, &extensions)?;
    Ok(AddedRepository {
        repository: loaded.repository,
        extension_count,
        source_count,
    })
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

fn report_index_error(
    error: &zxcp_ext::Error,
    json: bool,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    if is_trust_error(error) {
        report_to(
            stdout,
            stderr,
            &error.to_string(),
            json,
            EXIT_TRUST_CONFIRMATION_REQUIRED,
            "trust_confirmation_required",
        )
    } else {
        report_to(stdout, stderr, &error.to_string(), json, 1, "error")
    }
}
