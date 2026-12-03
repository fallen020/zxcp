// SPDX-License-Identifier: GPL-3.0-or-later

//! Windows-safe output path segments and deterministic file names.

use std::path::{Path, PathBuf};

use crate::Error;

const RESERVED_BASES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Removes Windows-invalid characters from one path segment.
///
/// Trailing dots and spaces are trimmed. Reserved device names, including numbered COM and LPT
/// names, are rejected rather than rewritten.
///
/// # Errors
///
/// Returns [`Error::EmptySegment`] when nothing usable remains and [`Error::ReservedSegment`]
/// for a Windows reserved name.
pub fn sanitize_segment(input: &str) -> Result<String, Error> {
    let cleaned: String = input
        .chars()
        .filter(|character| {
            !matches!(
                character,
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
            ) && !character.is_control()
        })
        .collect();
    let trimmed = cleaned.trim_end_matches(['.', ' ']);
    let base = trimmed.split_once('.').map_or(trimmed, |(base, _)| base);
    let base = base.trim_end();
    if is_reserved(base) {
        return Err(Error::ReservedSegment(base.to_owned()));
    }
    if trimmed.is_empty() {
        return Err(Error::EmptySegment);
    }
    Ok(trimmed.to_owned())
}

fn is_reserved(base: &str) -> bool {
    let upper = base.to_ascii_uppercase();
    RESERVED_BASES.contains(&upper.as_str())
}

/// Builds a deterministic Chapter archive name with a zero-padded integer part.
///
/// A zero or absent fraction is omitted, so `12.0` becomes `Chapter 012.cbz` while `12.5`
/// becomes `Chapter 012.5.cbz`. The padding `width` is the minimum digit count of the integer
/// part.
///
/// # Errors
///
/// Returns [`Error::InvalidChapterNumber`] when the number has no digits.
pub fn chapter_file_name(number: f32, width: usize) -> Result<String, Error> {
    let text = number.to_string();
    let (sign, digits) = text
        .strip_prefix('-')
        .map_or(("", text.as_str()), |rest| ("-", rest));
    let (integer, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    if integer.is_empty() {
        return Err(Error::InvalidChapterNumber(number));
    }
    let padded = format!("{sign}{integer:0>width$}");
    let suffix = if fraction.is_empty() || fraction.chars().all(|digit| digit == '0') {
        String::new()
    } else {
        format!(".{fraction}")
    };
    Ok(format!("Chapter {padded}{suffix}.cbz"))
}

/// Returns `path` unchanged when it is free, otherwise the first free `-2`, `-3`, ... variant.
///
/// The suffix is inserted before the extension, so a second `Chapter 012.cbz` becomes
/// `Chapter 012-2.cbz`. The function only inspects the filesystem; callers own creation.
#[must_use]
pub fn unique_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let extension = path.extension().and_then(|value| value.to_str());
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    for number in 2..u32::MAX {
        let name = match extension {
            Some(extension) => format!("{stem}-{number}.{extension}"),
            None => format!("{stem}-{number}"),
        };
        let candidate = parent.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::{chapter_file_name, sanitize_segment, unique_path};

    #[test]
    fn sanitize_segment_removes_invalid_characters_and_controls() {
        assert_eq!(
            sanitize_segment("a<b>c:d\"e/f\\g|h?i*j\u{1f}k").expect("sanitized"),
            "abcdefghijk"
        );
    }

    #[test]
    fn sanitize_segment_trims_trailing_dots_and_spaces() {
        assert_eq!(sanitize_segment("Title. ").expect("sanitized"), "Title");
        assert_eq!(sanitize_segment("Title...").expect("sanitized"), "Title");
    }

    #[test]
    fn sanitize_segment_rejects_every_reserved_device_name() {
        let mut names: Vec<String> = ["CON", "PRN", "AUX", "NUL"]
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        names.extend((1..=9).map(|number| format!("COM{number}")));
        names.extend((1..=9).map(|number| format!("LPT{number}")));
        for name in names {
            assert!(sanitize_segment(&name).is_err(), "{name} must be rejected");
            let lowered = name.to_ascii_lowercase();
            assert!(
                sanitize_segment(&format!("{lowered}.txt")).is_err(),
                "{lowered}.txt must be rejected"
            );
        }
    }

    #[test]
    fn sanitize_segment_accepts_non_reserved_names_with_reserved_prefixes() {
        assert_eq!(sanitize_segment("CONSOLE").expect("sanitized"), "CONSOLE");
        assert_eq!(sanitize_segment("COM0").expect("sanitized"), "COM0");
    }

    #[test]
    fn sanitize_segment_rejects_an_empty_result() {
        assert!(sanitize_segment("").is_err());
        assert!(sanitize_segment("...").is_err());
        assert!(sanitize_segment("?*:").is_err());
    }

    #[test]
    fn chapter_file_name_pads_the_integer_part_and_keeps_the_fraction() {
        assert_eq!(
            chapter_file_name(12.5, 3).expect("name"),
            "Chapter 012.5.cbz"
        );
    }

    #[test]
    fn chapter_file_name_drops_a_zero_fraction() {
        assert_eq!(chapter_file_name(12.0, 3).expect("name"), "Chapter 012.cbz");
    }

    #[test]
    fn chapter_file_name_uses_the_requested_width() {
        assert_eq!(
            chapter_file_name(7.25, 5).expect("name"),
            "Chapter 00007.25.cbz"
        );
    }

    #[test]
    fn unique_path_adds_an_increasing_suffix_before_the_extension() {
        let root = tempfile::tempdir().expect("temporary directory");
        let base = root.path().join("Chapter 012.cbz");
        assert_eq!(unique_path(&base), base);
        std::fs::write(&base, b"first").expect("create first archive");
        let second = unique_path(&base);
        assert_eq!(second, root.path().join("Chapter 012-2.cbz"));
        std::fs::write(&second, b"second").expect("create second archive");
        assert_eq!(unique_path(&base), root.path().join("Chapter 012-3.cbz"));
    }
}
