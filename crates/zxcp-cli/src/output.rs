// SPDX-License-Identifier: GPL-3.0-or-later

//! Append-only exit-code table and failure codes, plus JSON and plain-text result reporting.

use std::io::Write;

use serde_json::{Value, json};
use zxcp_core::{
    EXIT_BRIDGE_UNAVAILABLE, EXIT_ERROR, EXIT_PARTIAL_DOWNLOAD, EXIT_SUCCESS,
    EXIT_TRUST_CONFIRMATION_REQUIRED, EXIT_USAGE,
};

/// One failure condition. Every command reports failures through this table,
/// so the same condition always yields the same exit code and JSON code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Failure {
    /// General error: store, fetch, database, or ambiguous.
    Error,
    /// Usage error: the invocation itself is invalid.
    Usage,
    /// Partial download with mixed outcomes.
    PartialDownload,
    /// Trust confirmation required for a signing identity.
    TrustConfirmationRequired,
    /// Bridge unavailable or incompatible.
    BridgeUnavailable,
    /// Confirmation required for a removal or another prompt.
    ConfirmationRequired,
}

impl Failure {
    /// Every failure condition in published order.
    #[cfg(test)]
    pub(crate) const ALL: &[Self] = &[
        Self::Error,
        Self::Usage,
        Self::PartialDownload,
        Self::TrustConfirmationRequired,
        Self::BridgeUnavailable,
        Self::ConfirmationRequired,
    ];

    /// Numeric process exit code for this condition.
    #[must_use]
    pub(crate) const fn exit_code(self) -> i32 {
        match self {
            Self::Error => EXIT_ERROR,
            Self::Usage => EXIT_USAGE,
            Self::PartialDownload => EXIT_PARTIAL_DOWNLOAD,
            Self::TrustConfirmationRequired | Self::ConfirmationRequired => {
                EXIT_TRUST_CONFIRMATION_REQUIRED
            }
            Self::BridgeUnavailable => EXIT_BRIDGE_UNAVAILABLE,
        }
    }

    /// JSON `code` string for this condition.
    #[must_use]
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Usage => "usage",
            Self::PartialDownload => "partial_download",
            Self::TrustConfirmationRequired => "trust_confirmation_required",
            Self::BridgeUnavailable => "bridge_unavailable",
            Self::ConfirmationRequired => "confirmation_required",
        }
    }

    /// Human description used in the exit code table and help text.
    #[must_use]
    pub(crate) const fn description(self) -> &'static str {
        match self {
            Self::Error => "general error",
            Self::Usage => "usage error",
            Self::PartialDownload => "partial download (mixed outcome)",
            Self::TrustConfirmationRequired | Self::ConfirmationRequired => "confirmation required",
            Self::BridgeUnavailable => "bridge unavailable or incompatible",
        }
    }

    /// Writes the failure to the result stream in JSON mode or to stderr in
    /// human mode, with empty details, and returns the exit code.
    pub(crate) fn report(
        self,
        stdout: &mut (dyn Write + Send),
        stderr: &mut (dyn Write + Send),
        message: &str,
        json: bool,
    ) -> i32 {
        report_with_details(
            stdout,
            stderr,
            message,
            json,
            self.exit_code(),
            self.code(),
            &json!({}),
        )
    }

    /// Writes this failure to stderr only, for a result that already failed
    /// to reach stdout, and returns the exit code.
    pub(crate) fn report_write_failure(
        self,
        stderr: &mut (dyn Write + Send),
        message: &str,
        json: bool,
    ) -> i32 {
        if json {
            let _ = writeln!(
                stderr,
                "{}",
                json!({
                    "ok": false,
                    "code": self.code(),
                    "message": message,
                    "details": {},
                })
            );
        } else {
            let _ = writeln!(stderr, "{message}");
        }
        self.exit_code()
    }

    /// Writes the failure with structured details to the result stream in
    /// JSON mode or to stderr in human mode, and returns the exit code.
    pub(crate) fn report_with_details(
        self,
        stdout: &mut (dyn Write + Send),
        stderr: &mut (dyn Write + Send),
        message: &str,
        json: bool,
        details: &Value,
    ) -> i32 {
        report_with_details(
            stdout,
            stderr,
            message,
            json,
            self.exit_code(),
            self.code(),
            details,
        )
    }
}

/// Maps bridge failures to `BridgeUnavailable` and other bridge errors to
/// `Error`.
pub(crate) fn failure_for_bridge_error(error: &zxcp_bridge::BridgeError) -> Failure {
    if error.is_bridge_failure() {
        Failure::BridgeUnavailable
    } else {
        Failure::Error
    }
}

/// Maps a store or repository error through the shared trust classification.
/// Only fingerprint changes and trust-confirmation requirements map to trust.
pub(crate) fn failure_for_ext_error(error: &zxcp_ext::Error) -> Failure {
    match error {
        zxcp_ext::Error::FingerprintChanged { .. }
        | zxcp_ext::Error::TrustConfirmationRequired { .. } => Failure::TrustConfirmationRequired,
        _ => Failure::Error,
    }
}

/// Reports a store or repository error. Trust failures carry structured
/// trust details, with `pinned` inserted when the caller read a pin before
/// the failing fetch.
pub(crate) fn report_ext_error(
    error: &zxcp_ext::Error,
    pinned: Option<&str>,
    json: bool,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    let failure = failure_for_ext_error(error);
    if failure == Failure::TrustConfirmationRequired {
        let mut details = crate::confirmation::trust_details(error);
        if let (Some(pin), Value::Object(map)) = (pinned, &mut details) {
            map.entry("pinnedFingerprint".to_owned())
                .or_insert_with(|| json!(pin));
        }
        failure.report_with_details(stdout, stderr, &error.to_string(), json, &details)
    } else {
        failure.report(stdout, stderr, &error.to_string(), json)
    }
}

/// Escapes terminal control characters for human output.
pub(crate) fn escape_terminal(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            character if character.is_control() => {
                escaped.push_str(&format!("\\u{{{:04x}}}", character as u32));
            }
            character => escaped.push(character),
        }
    }
    escaped
}

/// Exit codes published for scripting, in numeric order. Append-only.
pub const EXIT_CODE_TABLE: &[(i32, &str)] = &[
    (EXIT_SUCCESS, "success"),
    (Failure::Error.exit_code(), Failure::Error.description()),
    (Failure::Usage.exit_code(), Failure::Usage.description()),
    (
        Failure::PartialDownload.exit_code(),
        Failure::PartialDownload.description(),
    ),
    (
        Failure::TrustConfirmationRequired.exit_code(),
        Failure::TrustConfirmationRequired.description(),
    ),
    (
        Failure::BridgeUnavailable.exit_code(),
        Failure::BridgeUnavailable.description(),
    ),
];

/// JSON failure code strings published for scripting. Append-only.
pub const FAILURE_CODES: &[&str] = &[
    Failure::Error.code(),
    Failure::Usage.code(),
    Failure::PartialDownload.code(),
    Failure::TrustConfirmationRequired.code(),
    Failure::BridgeUnavailable.code(),
    Failure::ConfirmationRequired.code(),
];

/// Writes a success message to the caller's streams. Quiet suppresses the
/// human-mode success message; errors never pass through here.
pub(crate) fn emit_output_to(
    message: &str,
    human: Option<&str>,
    json: bool,
    quiet: bool,
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
) -> i32 {
    if quiet && !json {
        return 0;
    }
    if json
        && !quiet
        && let Some(text) = human
    {
        let _ = writeln!(stderr, "{text}");
    }
    match writeln!(stdout, "{message}") {
        Ok(()) => 0,
        // The result stream already failed, so the failure goes to stderr
        // only. Writing a second result to the same stream is not useful.
        Err(error) => Failure::Error.report_write_failure(stderr, &error.to_string(), json),
    }
}

pub(crate) fn report_with_details(
    stdout: &mut (dyn Write + Send),
    stderr: &mut (dyn Write + Send),
    message: &str,
    json: bool,
    exit_code: i32,
    error_code: &str,
    details: &Value,
) -> i32 {
    debug_assert!(
        FAILURE_CODES.contains(&error_code),
        "unpublished failure code: {error_code}"
    );
    if json {
        let object = json!({
            "ok": false,
            "code": error_code,
            "message": message,
            "details": details,
        });
        // A failed stdout receives no second result. The same object goes
        // to stderr so the failure stays visible when stdout is closed.
        // Buffered stdout can accept a write yet fail flush, so check both.
        if writeln!(stdout, "{object}")
            .and_then(|()| stdout.flush())
            .is_err()
        {
            let _ = writeln!(stderr, "{object}");
            let _ = stderr.flush();
        }
    } else {
        let _ = writeln!(stderr, "{message}");
    }
    exit_code
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn every_published_failure_code_renders_as_a_conforming_object() {
        for code in super::FAILURE_CODES {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let exit = super::report_with_details(
                &mut stdout,
                &mut stderr,
                "a failure",
                true,
                1,
                code,
                &json!({}),
            );
            let value: serde_json::Value =
                serde_json::from_slice(&stdout).expect("stdout is one JSON object");
            assert_eq!(exit, 1);
            assert_eq!(value["ok"], false);
            assert_eq!(value["code"], *code);
            assert_eq!(value["message"], "a failure");
            assert_eq!(value["details"], json!({}));
        }
    }

    struct FailFirstWriter {
        attempts: usize,
        written: Vec<u8>,
    }

    impl std::io::Write for FailFirstWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.attempts += 1;
            if self.attempts == 1 {
                return Err(std::io::Error::other("stdout is closed"));
            }
            self.written.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_stdout_failure_does_not_write_a_second_json_result_to_stdout() {
        let mut stdout = FailFirstWriter {
            attempts: 0,
            written: Vec::new(),
        };
        let mut stderr = Vec::new();

        let exit =
            super::emit_output_to("{\"ok\":true}", None, true, false, &mut stdout, &mut stderr);

        assert_eq!(exit, 1);
        assert_eq!(stdout.attempts, 1, "a second result was written to stdout");
        assert!(
            stdout.written.is_empty(),
            "stdout received a second result after failing"
        );
        assert!(
            String::from_utf8_lossy(&stderr).contains("stdout is closed"),
            "stderr: {}",
            String::from_utf8_lossy(&stderr)
        );
    }

    #[test]
    fn quiet_json_stdout_failure_keeps_the_stderr_fallback() {
        let mut stdout = FailFirstWriter {
            attempts: 0,
            written: Vec::new(),
        };
        let mut stderr = Vec::new();

        let exit = super::emit_output_to(
            "{\"ok\":true}",
            Some("human echo"),
            true,
            true,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(exit, 1);
        assert_eq!(stdout.attempts, 1, "a second result was written to stdout");
        let errors = String::from_utf8_lossy(&stderr);
        assert!(
            errors.contains("stdout is closed"),
            "stderr fallback was swallowed; stderr: {errors}"
        );
        assert!(
            !errors.contains("human echo"),
            "quiet mode leaked the human echo; stderr: {errors}"
        );
    }

    #[test]
    fn quiet_json_success_emits_no_stderr_echo() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let exit = super::emit_output_to(
            "{\"ok\":true}",
            Some("human echo"),
            true,
            true,
            &mut stdout,
            &mut stderr,
        );

        assert_eq!(exit, 0);
        assert_eq!(String::from_utf8_lossy(&stdout), "{\"ok\":true}\n");
        assert!(
            stderr.is_empty(),
            "stderr: {}",
            String::from_utf8_lossy(&stderr)
        );
    }

    #[test]
    fn failure_table_matches_the_published_exit_and_failure_codes() {
        for failure in super::Failure::ALL {
            assert!(
                super::EXIT_CODE_TABLE.contains(&(failure.exit_code(), failure.description())),
                "exit table omits {failure:?}"
            );
            assert!(
                super::FAILURE_CODES.contains(&failure.code()),
                "failure codes omit {failure:?}"
            );
        }
        assert_eq!(super::FAILURE_CODES.len(), super::Failure::ALL.len());
    }

    #[test]
    fn terminal_control_characters_are_escaped() {
        assert_eq!(
            super::escape_terminal("a\u{1b}[31mb\n"),
            "a\\u{001b}[31mb\\n"
        );
        assert_eq!(super::escape_terminal("plain"), "plain");
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "unpublished failure code")]
    fn an_unpublished_failure_code_is_rejected() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        super::report_with_details(
            &mut stdout,
            &mut stderr,
            "a failure",
            true,
            1,
            "not_published",
            &json!({}),
        );
    }
}
