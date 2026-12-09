// SPDX-License-Identifier: GPL-3.0-or-later

//! Extension install, removal, and browsing commands.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde_json::{Value, json};
use zxcp_bridge::{BridgeError, SourceInfo, SpawnTransport};
use zxcp_core::{EXIT_BRIDGE_UNAVAILABLE, EXIT_TRUST_CONFIRMATION_REQUIRED};
use zxcp_ext::{BrowseExtension, Store, install as ext_install};

use crate::{
    bridge::{connect_client, sources_for_installed, verify_artifact_with},
    cli::ExtCommand,
    config::DATABASE_FILE,
    confirmation::{
        Confirmation, confirm_prompt, identity_confirmed, is_trust_error, trust_details,
    },
    output::{report, report_to, report_with_details},
};

pub(crate) async fn run_ext_info(
    package: &str,
    json: bool,
    factory: SpawnTransport,
    data_dir: &Path,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let database = data_dir.join(DATABASE_FILE);
    let store = match Store::open(&database) {
        Ok(store) => store,
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    let installed = match store.find_installed(package) {
        Ok(Some(row)) => row,
        Ok(None) => {
            return report_to(
                stdout,
                stderr,
                &format!("extension is not installed: {package}"),
                json,
                1,
                "error",
            );
        }
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    let declared = store
        .find_extension(package)
        .ok()
        .flatten()
        .map(|indexed| indexed.extension.extension_lib);
    let client = match connect_client(factory, declared.as_deref(), None).await {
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
    let sources = match sources_for_installed(&client, &installed).await {
        Ok(sources) => sources,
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
    emit_sources(package, &sources, json, stdout, stderr)
}

fn emit_sources(
    package: &str,
    sources: &[SourceInfo],
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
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
                source.id, source.name, source.language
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
        Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    }
}

pub(crate) fn run_ext(action: &ExtCommand, json: bool, quiet: bool, data_dir: &Path) -> i32 {
    if let Err(error) = fs::create_dir_all(data_dir) {
        return report(&error.to_string(), json, quiet, 1, "error");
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
                ExtCommand::Update { .. } => ("ext update", None),
                ExtCommand::Remove { .. } => ("ext remove", None),
            };
            let data = browse_json(command, query, &rows);
            let human = browse_human(&rows);
            emit_browse(&data, &human, json, quiet)
        }
        Err(error) => report(&error.to_string(), json, quiet, 1, "error"),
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
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    confirmation: &Arc<Confirmation>,
) -> i32 {
    let json = options.json;
    let yes = options.yes;
    if let Err(error) = tokio::fs::create_dir_all(data_dir).await {
        return report_to(stdout, stderr, &error.to_string(), json, 1, "error");
    }
    let database = data_dir.join(DATABASE_FILE);
    let prepare_dir = data_dir.to_path_buf();
    let prepare_database = database.clone();
    let prepare_package = package.to_owned();
    let prepared = tokio::task::spawn_blocking(move || {
        ext_install::prepare(&prepare_dir, &prepare_database, &prepare_package)
    })
    .await;
    let pending = match prepared {
        Ok(Ok(ext_install::Preparation::Install(pending))) => pending,
        Ok(Ok(ext_install::Preparation::AlreadyInstalled(row))) => {
            return emit_install(&ext_install::outcome(&row, true), json, stdout, stderr);
        }
        Ok(Err(error)) => return report_install_error(&error, json, stdout, stderr),
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };

    let verification = verify_artifact_with(factory, &pending.staging_path).await;
    let digests = match verification {
        Ok(digests) => digests,
        Err(error) => {
            discard_pending(pending).await;
            return match error {
                BridgeError::Rejected { message, .. } => {
                    report_to(stdout, stderr, &message, json, 1, "error")
                }
                other => report_to(
                    stdout,
                    stderr,
                    &other.to_string(),
                    json,
                    EXIT_BRIDGE_UNAVAILABLE,
                    "bridge_unavailable",
                ),
            };
        }
    };

    let fingerprint = match ext_install::select_signer(&pending.repository.signing_key, &digests) {
        Ok(fingerprint) => fingerprint,
        Err(error) if is_trust_error(&error) => {
            let proposed = match &error {
                zxcp_ext::Error::FingerprintChanged { actual, .. } => actual.clone(),
                _ => digests.first().cloned().unwrap_or_default(),
            };
            if identity_confirmed(&error, yes, stderr, confirmation).await {
                proposed
            } else {
                discard_pending(pending).await;
                return report_install_error(&error, json, stdout, stderr);
            }
        }
        Err(error) => {
            discard_pending(pending).await;
            return report_install_error(&error, json, stdout, stderr);
        }
    };

    let cleanup = pending.clone();
    let outcome =
        tokio::task::spawn_blocking(move || ext_install::finish(&database, pending, &fingerprint))
            .await;
    match outcome {
        Ok(Ok(installed)) => emit_install(&installed, json, stdout, stderr),
        Ok(Err(error)) => report_install_error(&error, json, stdout, stderr),
        Err(error) => {
            discard_pending(cleanup).await;
            report_to(stdout, stderr, &error.to_string(), json, 1, "error")
        }
    }
}

fn jar_under_data_dir(data_dir: &Path, jar_path: &str) -> Option<PathBuf> {
    let root = fs::canonicalize(data_dir).ok()?;
    let path = Path::new(jar_path);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let resolved = fs::canonicalize(path).ok()?;
    resolved.starts_with(&root).then_some(resolved)
}

pub(crate) async fn run_ext_remove(
    package: &str,
    json: bool,
    yes: bool,
    data_dir: &Path,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    confirmation: &Arc<Confirmation>,
) -> i32 {
    if let Err(error) = tokio::fs::create_dir_all(data_dir).await {
        return report_to(stdout, stderr, &error.to_string(), json, 1, "error");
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
        Ok(Err(error)) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    };
    let prompt = format!("remove installed extension {package}? [y/N]");
    if !confirm_prompt(&prompt, yes, stderr, confirmation).await {
        return report_with_details(
            stdout,
            stderr,
            "removal needs confirmation",
            json,
            1,
            "error",
            &json!({ "package": package }),
        );
    }
    let remove_database = database.clone();
    let remove_dir = data_dir.to_path_buf();
    let requested = package.to_owned();
    let removed = tokio::task::spawn_blocking(move || {
        let store = Store::open(&remove_database)?;
        let current = store.find_installed(&requested)?;
        let Some(current) = current else {
            return Err(zxcp_ext::Error::NotFound {
                package: requested.clone(),
            });
        };
        if current.version_code != installed.version_code || current.jar_path != installed.jar_path
        {
            return Err(zxcp_ext::Error::InstallIo {
                detail: "installed extension changed during confirmation".to_owned(),
            });
        }
        let jar = jar_under_data_dir(&remove_dir, &installed.jar_path).ok_or_else(|| {
            zxcp_ext::Error::InstallIo {
                detail: "JAR path is outside the data directory".to_owned(),
            }
        })?;
        store.remove_installed(&requested)?;
        if jar.exists() {
            fs::remove_file(&jar).map_err(|error| zxcp_ext::Error::InstallIo {
                detail: error.to_string(),
            })?;
        }
        Ok::<_, zxcp_ext::Error>(installed)
    })
    .await;
    let installed = match removed {
        Ok(Ok(installed)) => installed,
        Ok(Err(error)) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
        Err(error) => return report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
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
        Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    }
}

pub(crate) async fn discard_pending(pending: ext_install::PendingInstall) {
    let _ = tokio::task::spawn_blocking(move || ext_install::discard(&pending)).await;
}

fn emit_install(
    outcome: &ext_install::InstallOutcome,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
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
        Err(error) => report_to(stdout, stderr, &error.to_string(), json, 1, "error"),
    }
}

fn report_install_error(
    error: &zxcp_ext::Error,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    if is_trust_error(error) {
        report_with_details(
            stdout,
            stderr,
            &error.to_string(),
            json,
            EXIT_TRUST_CONFIRMATION_REQUIRED,
            "trust_confirmation_required",
            &trust_details(error),
        )
    } else {
        report_to(stdout, stderr, &error.to_string(), json, 1, "error")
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
            .map(|source| source.name.as_str())
            .collect();
        let installed = if row.installed { "yes" } else { "no" };
        lines.push(format!(
            "NAME={} PACKAGE={} CODE={} VERSION={} LANGUAGE={} BADGE={} INSTALLED={} SOURCES={}",
            row.name,
            row.package,
            row.version_code,
            row.version_name,
            row.language,
            row.badge,
            installed,
            sources.join(", ")
        ));
        if let Some(reason) = &row.unsupported_reason {
            lines.push(format!("warning: {}: {reason}", row.package));
        }
    }
    lines.join("\n")
}

fn emit_browse(data: &Value, human: &str, json: bool, quiet: bool) -> i32 {
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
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
        Err(error) => report_to(
            &mut stdout,
            &mut stderr,
            &error.to_string(),
            json,
            1,
            "error",
        ),
    }
}
