// SPDX-License-Identifier: GPL-3.0-or-later

//! Extension update commands.

use std::{
    io::Write,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};
use zxcp_bridge::{BridgeClient, BridgeSession, SpawnTransport};
use zxcp_ext::{
    ExtensionRecord, Store, can_update, install as ext_install, store::InstalledExtension,
};

use crate::{
    commands::install::discard_pending,
    config::DATABASE_FILE,
    output::{Failure, escape_terminal, failure_for_ext_error},
};

struct UpdateTarget {
    installed: InstalledExtension,
    indexed: Result<Option<ExtensionRecord>, String>,
}

struct UpdateOutcome {
    package: String,
    ok: bool,
    version_code: Option<i64>,
    version_name: Option<String>,
    signer_fingerprint: Option<String>,
    message: Option<String>,
    bridge_failure: bool,
    trust_failure: bool,
}

impl UpdateOutcome {
    fn success(installed: &ext_install::InstallOutcome) -> Self {
        Self {
            package: installed.package.clone(),
            ok: true,
            version_code: Some(installed.version_code),
            version_name: Some(installed.version_name.clone()),
            signer_fingerprint: Some(installed.signer_fingerprint.clone()),
            message: None,
            bridge_failure: false,
            trust_failure: false,
        }
    }

    fn failure(package: &str, message: String) -> Self {
        Self {
            package: package.to_owned(),
            ok: false,
            version_code: None,
            version_name: None,
            signer_fingerprint: None,
            message: Some(message),
            bridge_failure: false,
            trust_failure: false,
        }
    }

    fn bridge_failure(package: &str, message: String) -> Self {
        Self {
            bridge_failure: true,
            ..Self::failure(package, message)
        }
    }

    fn trust_failure(package: &str, message: String) -> Self {
        Self {
            trust_failure: true,
            ..Self::failure(package, message)
        }
    }

    fn json(&self) -> Value {
        json!({
            "package": self.package,
            "ok": self.ok,
            "versionCode": self.version_code,
            "versionName": self.version_name,
            "signerFingerprint": self.signer_fingerprint,
            "message": self.message,
        })
    }

    fn human(&self) -> String {
        match &self.message {
            Some(message) => format!("{}: {message}", self.package),
            None => format!(
                "{}: updated to version {} with signer fingerprint {}",
                self.package,
                self.version_name.as_deref().unwrap_or_default(),
                self.signer_fingerprint.as_deref().unwrap_or_default()
            ),
        }
    }
}

fn update_targets(
    database: &Path,
    package: Option<&str>,
    all: bool,
) -> Result<Vec<UpdateTarget>, zxcp_ext::Error> {
    let store = Store::open(database)?;
    let installed = if all {
        store.list_installed()?
    } else {
        let requested = package.unwrap_or_default();
        match store.find_installed(requested)? {
            Some(row) => vec![row],
            None => {
                return Err(zxcp_ext::Error::NotFound {
                    package: requested.to_owned(),
                });
            }
        }
    };
    let mut targets = Vec::new();
    for row in installed {
        // A database error aborts the scan so a damaged store is never
        // reported as per-package outcomes. An ambiguous package in the
        // --all scan is recorded per package instead, so the remaining
        // packages still update; a named package keeps the aborting error.
        let indexed = match store.find_extension(&row.package) {
            Ok(found) => Ok(found.map(|entry| entry.extension)),
            Err(error) if all && matches!(error, zxcp_ext::Error::AmbiguousPackage { .. }) => {
                Err(error.to_string())
            }
            Err(error) => return Err(error),
        };
        targets.push(UpdateTarget {
            installed: row,
            indexed,
        });
    }
    Ok(targets)
}

struct PreparedUpdate {
    installed: InstalledExtension,
    database: PathBuf,
    pending: ext_install::PendingInstall,
}

async fn prepare_update(
    target: UpdateTarget,
    database: PathBuf,
    data_dir: PathBuf,
) -> Result<PreparedUpdate, UpdateOutcome> {
    let package = target.installed.package.clone();
    let indexed = match target.indexed {
        Err(message) => return Err(UpdateOutcome::failure(&package, message)),
        Ok(Some(indexed)) => indexed,
        Ok(None) => {
            return Err(UpdateOutcome::failure(
                &package,
                format!("no index entry for package {package}"),
            ));
        }
    };
    match can_update(&target.installed, &indexed) {
        Ok(true) => {}
        Ok(false) => {
            return Err(UpdateOutcome::failure(
                &package,
                format!(
                    "no newer version is available for {package}: installed version code {}, published {}",
                    target.installed.version_code, indexed.version_code
                ),
            ));
        }
        Err(error) => return Err(UpdateOutcome::failure(&package, error.to_string())),
    }

    let prepare_database = database.clone();
    let prepare_dir = data_dir.clone();
    let prepare_package = package.clone();
    let expected = indexed.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        ext_install::prepare_with_expected(
            &prepare_dir,
            &prepare_database,
            &prepare_package,
            &expected,
        )
    })
    .await;
    let pending = match prepared {
        Ok(Ok(ext_install::Preparation::Install(pending))) => pending,
        Ok(Ok(ext_install::Preparation::AlreadyInstalled(_))) => {
            return Err(UpdateOutcome::failure(
                &package,
                format!("no newer version is available for {package}"),
            ));
        }
        Ok(Err(error)) => return Err(UpdateOutcome::failure(&package, error.to_string())),
        Err(error) => return Err(UpdateOutcome::failure(&package, error.to_string())),
    };
    Ok(PreparedUpdate {
        installed: target.installed,
        database,
        pending,
    })
}

async fn finish_update(prepared: PreparedUpdate, client: &BridgeClient) -> UpdateOutcome {
    let package = prepared.installed.package.clone();
    let pending = prepared.pending;
    let digests = match client.verify_jar(&pending.staging_path).await {
        Ok(digests) => digests,
        Err(error) => {
            let message = format!(
                "cannot verify JAR {} for package {package}: {error}",
                pending.staging_path.display()
            );
            discard_pending(pending).await;
            return if error.is_bridge_failure() {
                UpdateOutcome::bridge_failure(&package, message)
            } else {
                UpdateOutcome::failure(&package, message)
            };
        }
    };
    let fingerprint =
        match ext_install::select_signer(&prepared.installed.signer_fingerprint, &digests) {
            Ok(fingerprint) => fingerprint,
            Err(zxcp_ext::Error::FingerprintChanged { pinned, actual }) => {
                discard_pending(pending).await;
                return UpdateOutcome::trust_failure(
                    &package,
                    format!(
                        "update refused for {package}: signer changed from {pinned} to {actual}"
                    ),
                );
            }
            Err(error) => {
                discard_pending(pending).await;
                return UpdateOutcome::failure(
                    &package,
                    format!("update refused for {package}: {error}"),
                );
            }
        };

    let database = prepared.database;
    let expected = prepared.installed;
    let cleanup = pending.clone();
    match tokio::task::spawn_blocking(move || {
        ext_install::finish_with_expected(&database, pending, &fingerprint, &expected)
    })
    .await
    {
        Ok(Ok(installed)) => UpdateOutcome::success(&installed),
        Ok(Err(error)) => {
            if failure_for_ext_error(&error) == Failure::TrustConfirmationRequired {
                UpdateOutcome::trust_failure(&package, error.to_string())
            } else {
                UpdateOutcome::failure(&package, error.to_string())
            }
        }
        Err(error) => {
            discard_pending(cleanup).await;
            UpdateOutcome::failure(&package, error.to_string())
        }
    }
}

pub(crate) async fn run_ext_update(
    package: Option<&str>,
    all: bool,
    json: bool,
    factory: SpawnTransport,
    data_dir: &Path,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    if all && package.is_some() {
        return Failure::Usage.report(
            stdout,
            stderr,
            "choose either a package or --all, not both",
            json,
        );
    }
    if !all && package.is_none() {
        return Failure::Usage.report(stdout, stderr, "ext update needs a package or --all", json);
    }
    if package.is_some_and(|value| value.trim().is_empty()) {
        return Failure::Usage.report(stdout, stderr, "package must not be empty", json);
    }
    if let Err(error) = tokio::fs::create_dir_all(data_dir).await {
        return Failure::Error.report(stdout, stderr, &error.to_string(), json);
    }
    let database = data_dir.join(DATABASE_FILE);
    let targets_database = database.clone();
    let targets_package = package.map(str::to_owned);
    let targets = match tokio::task::spawn_blocking(move || {
        update_targets(&targets_database, targets_package.as_deref(), all)
    })
    .await
    {
        Ok(Ok(targets)) => targets,
        Ok(Err(error)) => {
            let message = error.to_string();
            let message = if json {
                message
            } else {
                escape_terminal(&message)
            };
            return failure_for_ext_error(&error).report(stdout, stderr, &message, json);
        }
        Err(error) => return Failure::Error.report(stdout, stderr, &error.to_string(), json),
    };

    let mut outcomes: Vec<Option<UpdateOutcome>> = Vec::new();
    let mut ready: Vec<(usize, PreparedUpdate)> = Vec::new();
    for target in targets {
        let slot = outcomes.len();
        outcomes.push(None);
        match prepare_update(target, database.clone(), data_dir.to_path_buf()).await {
            Ok(prepared) => ready.push((slot, prepared)),
            Err(outcome) => outcomes[slot] = Some(outcome),
        }
    }
    if !ready.is_empty() {
        let mut session = BridgeSession::new(factory);
        let (mut client, _handshake) = match session.connect().await {
            Ok(connected) => connected,
            Err(error) => {
                for (_, prepared) in ready {
                    discard_pending(prepared.pending).await;
                }
                // Outcomes recorded before the connection attempt (for
                // example an ambiguous package) must survive the bridge
                // failure. Prepared packages have no outcome yet, so none
                // is invented for them.
                let recorded: Vec<UpdateOutcome> = outcomes.into_iter().flatten().collect();
                if recorded.is_empty() {
                    return Failure::BridgeUnavailable.report(
                        stdout,
                        stderr,
                        &error.to_string(),
                        json,
                    );
                }
                let rows: Vec<Value> = recorded.iter().map(UpdateOutcome::json).collect();
                for outcome in &recorded {
                    let _ = writeln!(stderr, "{}", escape_terminal(&outcome.human()));
                }
                return Failure::BridgeUnavailable.report_with_details(
                    stdout,
                    stderr,
                    &error.to_string(),
                    json,
                    &json!({ "results": rows }),
                );
            }
        };
        for (slot, prepared) in ready {
            outcomes[slot] = Some(finish_update(prepared, &client).await);
        }
        client.close().await;
    }
    let outcomes: Vec<UpdateOutcome> = outcomes.into_iter().flatten().collect();
    let all_succeeded = outcomes.iter().all(|outcome| outcome.ok);
    let rows: Vec<Value> = outcomes.iter().map(UpdateOutcome::json).collect();
    let human: Vec<String> = outcomes
        .iter()
        .map(|outcome| escape_terminal(&outcome.human()))
        .collect();
    let bridge_failed = outcomes.iter().any(|outcome| outcome.bridge_failure);
    let trust_failed = outcomes.iter().any(|outcome| outcome.trust_failure);
    let failure = if bridge_failed {
        Failure::BridgeUnavailable
    } else if trust_failed {
        Failure::TrustConfirmationRequired
    } else {
        Failure::Error
    };
    if json && !all_succeeded {
        for line in &human {
            let _ = writeln!(stderr, "{line}");
        }
        let failed = outcomes.iter().filter(|outcome| !outcome.ok).count();
        return failure.report_with_details(
            stdout,
            stderr,
            &format!("{failed} extension update(s) failed"),
            json,
            &json!({ "results": rows }),
        );
    }
    let data = json!({
        "ok": all_succeeded,
        "command": "ext update",
        "results": rows,
    });
    let written = if json {
        for line in &human {
            let _ = writeln!(stderr, "{line}");
        }
        writeln!(stdout, "{data}")
    } else if bridge_failed {
        let mut result = Ok(());
        for line in &human {
            result = writeln!(stderr, "{line}");
            if result.is_err() {
                break;
            }
        }
        result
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
        Ok(()) => {
            if all_succeeded {
                0
            } else {
                failure.exit_code()
            }
        }
        Err(error) => Failure::Error.report_write_failure(stderr, &error.to_string(), json),
    }
}
