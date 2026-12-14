// SPDX-License-Identifier: GPL-3.0-or-later

//! Terminal confirmation callbacks and signing-trust prompts with fingerprint details.

use std::{
    fmt::Write as _,
    io::{IsTerminal, Write},
    sync::Arc,
};

use serde_json::{Value, json};

/// Callback that answers a confirmation prompt on a blocking worker.
pub type Confirmation = Box<dyn Fn(&str) -> bool + Send + Sync>;

/// Returns a callback that reads the answer from a terminal, or declines without one.
pub fn terminal_confirmation() -> Confirmation {
    Box::new(|_prompt| {
        if !std::io::stdin().is_terminal() {
            return false;
        }
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return false;
        }
        matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    })
}

/// Returns a callback that never confirms, for runs without a terminal.
pub fn no_confirmation() -> Confirmation {
    Box::new(|_| false)
}

pub(crate) async fn identity_confirmed(
    error: &zxcp_ext::Error,
    yes: bool,
    stderr: &mut (dyn Write + Send),
    confirmation: &Arc<Confirmation>,
) -> bool {
    confirm_prompt(&trust_prompt(error), yes, stderr, confirmation).await
}

pub(crate) async fn confirm_prompt(
    prompt: &str,
    yes: bool,
    stderr: &mut (dyn Write + Send),
    confirmation: &Arc<Confirmation>,
) -> bool {
    if yes {
        return true;
    }
    let prompt = prompt.to_owned();
    if writeln!(stderr, "{prompt}").is_err() || stderr.flush().is_err() {
        return false;
    }
    let callback = Arc::clone(confirmation);
    tokio::task::spawn_blocking(move || callback(&prompt))
        .await
        .unwrap_or(false)
}

fn trust_prompt(error: &zxcp_ext::Error) -> String {
    let mut prompt = error.to_string();
    if let Some(fingerprint) = candidate_fingerprint(error) {
        let _ = write!(prompt, "\nsigner SHA-256 fingerprint: {fingerprint}");
    }
    prompt.push_str("\nconfirm the new signing identity? [y/N]");
    prompt
}

fn candidate_fingerprint(error: &zxcp_ext::Error) -> Option<&str> {
    match error {
        zxcp_ext::Error::FingerprintChanged { actual, .. } => Some(actual),
        zxcp_ext::Error::TrustConfirmationRequired {
            candidate: Some(fingerprint),
            ..
        } => Some(fingerprint),
        _ => None,
    }
}

pub(crate) fn trust_details(error: &zxcp_ext::Error) -> Value {
    let mut details = serde_json::Map::new();
    if let zxcp_ext::Error::FingerprintChanged { pinned, .. } = error {
        details.insert("pinnedFingerprint".to_owned(), json!(pinned));
    }
    if let Some(fingerprint) = candidate_fingerprint(error) {
        details.insert("candidateFingerprint".to_owned(), json!(fingerprint));
    } else if matches!(
        error,
        zxcp_ext::Error::TrustConfirmationRequired {
            candidate: None,
            ..
        }
    ) {
        details.insert(
            "candidateFingerprint".to_owned(),
            json!(zxcp_ext::index::NO_SIGNING_KEY),
        );
    }
    Value::Object(details)
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use super::{Confirmation, confirm_prompt};

    struct FailingWriter {
        fail_write: bool,
        fail_flush: bool,
    }

    impl io::Write for FailingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.fail_write {
                Err(io::Error::other("prompt write failed"))
            } else {
                Ok(bytes.len())
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail_flush {
                Err(io::Error::other("prompt flush failed"))
            } else {
                Ok(())
            }
        }
    }

    fn counting_confirmation(called: Arc<AtomicUsize>) -> Arc<Confirmation> {
        Arc::new(Box::new(move |_| {
            called.fetch_add(1, Ordering::SeqCst);
            true
        }))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prompt_write_failure_returns_false_without_reading_input() {
        let called = Arc::new(AtomicUsize::new(0));
        let confirmation = counting_confirmation(Arc::clone(&called));
        let mut stderr = FailingWriter {
            fail_write: true,
            fail_flush: false,
        };

        let accepted = confirm_prompt("continue? [y/N]", false, &mut stderr, &confirmation).await;

        assert!(!accepted, "prompt write failure must not confirm");
        assert_eq!(
            called.load(Ordering::SeqCst),
            0,
            "confirmation reader must not be invoked after a prompt write failure"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prompt_flush_failure_returns_false_without_reading_input() {
        let called = Arc::new(AtomicUsize::new(0));
        let confirmation = counting_confirmation(Arc::clone(&called));
        let mut stderr = FailingWriter {
            fail_write: false,
            fail_flush: true,
        };

        let accepted = confirm_prompt("continue? [y/N]", false, &mut stderr, &confirmation).await;

        assert!(!accepted, "prompt flush failure must not confirm");
        assert_eq!(
            called.load(Ordering::SeqCst),
            0,
            "confirmation reader must not be invoked after a prompt flush failure"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn successful_prompt_still_reads_input() {
        let called = Arc::new(AtomicUsize::new(0));
        let confirmation = counting_confirmation(Arc::clone(&called));
        let mut stderr = Vec::new();

        let accepted = confirm_prompt("continue? [y/N]", false, &mut stderr, &confirmation).await;

        assert!(accepted);
        assert_eq!(called.load(Ordering::SeqCst), 1);
        assert!(
            String::from_utf8_lossy(&stderr).contains("continue? [y/N]"),
            "stderr: {}",
            String::from_utf8_lossy(&stderr)
        );
    }
}
