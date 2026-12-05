// SPDX-License-Identifier: GPL-3.0-or-later

//! Append-only exit-code table and failure codes, plus JSON and plain-text result reporting.

use std::io::Write;

use serde_json::{Value, json};
use zxcp_core::{
    EXIT_BRIDGE_UNAVAILABLE, EXIT_ERROR, EXIT_PARTIAL_DOWNLOAD, EXIT_SUCCESS,
    EXIT_TRUST_CONFIRMATION_REQUIRED,
};

/// Exit codes published for scripting, in numeric order. Append-only.
pub const EXIT_CODE_TABLE: &[(i32, &str)] = &[
    (EXIT_SUCCESS, "success"),
    (EXIT_ERROR, "general error"),
    (EXIT_USAGE, "usage error"),
    (EXIT_PARTIAL_DOWNLOAD, "partial download"),
    (EXIT_TRUST_CONFIRMATION_REQUIRED, "confirmation required"),
    (
        EXIT_BRIDGE_UNAVAILABLE,
        "bridge unavailable or incompatible",
    ),
];

/// JSON failure code strings published for scripting. Append-only.
pub const FAILURE_CODES: &[&str] = &[
    "error",
    "usage",
    "partial_download",
    "trust_confirmation_required",
    "bridge_unavailable",
];

pub(crate) const EXIT_USAGE: i32 = 2;

pub(crate) fn report(
    message: &str,
    json: bool,
    quiet: bool,
    exit_code: i32,
    error_code: &str,
) -> i32 {
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    if quiet && !json {
        return exit_code;
    }
    report_to(
        &mut stdout,
        &mut stderr,
        message,
        json,
        exit_code,
        error_code,
    )
}

pub(crate) fn report_to(
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    message: &str,
    json: bool,
    exit_code: i32,
    error_code: &str,
) -> i32 {
    report_with_details(
        stdout,
        stderr,
        message,
        json,
        exit_code,
        error_code,
        &json!({}),
    )
}

pub(crate) fn report_with_details(
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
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
        let _ = writeln!(
            stdout,
            "{}",
            json!({
                "ok": false,
                "code": error_code,
                "message": message,
                "details": details,
            })
        );
    } else {
        let _ = writeln!(stderr, "{message}");
    }
    exit_code
}

pub(crate) fn emit_output(message: &str, human: Option<&str>, json: bool, quiet: bool) -> i32 {
    if quiet && !json {
        return 0;
    }
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    if json
        && !quiet
        && let Some(text) = human
    {
        let _ = writeln!(stderr, "{text}");
    }
    match writeln!(stdout, "{message}") {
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

    #[test]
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
