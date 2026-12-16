// SPDX-License-Identifier: GPL-3.0-or-later

//! Windows-safe output path segments and deterministic file names.

use std::path::{Path, PathBuf};

use zxcp_core::{sync_file, sync_parent_dir};

use crate::Error;

const MAX_SEGMENT_BYTES: usize = 255;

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
    let capped = cap_segment_bytes(&cleaned, MAX_SEGMENT_BYTES);
    let trimmed = capped.trim_end_matches(['.', ' ']);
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

fn cap_segment_bytes(input: &str, max: usize) -> String {
    let mut capped = String::with_capacity(input.len().min(max));
    let mut bytes = 0usize;
    for character in input.chars() {
        let next = bytes + character.len_utf8();
        if next > max {
            break;
        }
        capped.push(character);
        bytes = next;
    }
    capped
}

fn truncate_stem(stem: &str, budget: usize) -> String {
    if let Some(shortened) = shorten_chapter_padding(stem, budget) {
        return shortened;
    }
    cap_segment_bytes(stem, budget)
        .trim_end_matches(['.', ' '])
        .to_owned()
}

/// Fits a Chapter stem to `budget` by dropping leading zero padding from the
/// integer part, so a collision suffix never consumes the chapter number
/// itself. Returns `None` for non-Chapter stems and when there is no
/// removable padding; any remainder still over the budget falls back to
/// ordinary byte capping.
fn shorten_chapter_padding(stem: &str, budget: usize) -> Option<String> {
    if stem.len() <= budget {
        return None;
    }
    let rest = stem.strip_prefix("Chapter ")?;
    let (sign, digits) = rest
        .strip_prefix('-')
        .map_or(("", rest), |rest| ("-", rest));
    let (integer, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    if integer.is_empty() || !integer.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let zeros = integer.bytes().take_while(|byte| *byte == b'0').count();
    // Keep at least one digit when the integer part is all zeros.
    let removable = if integer.len() > zeros {
        zeros
    } else {
        zeros.saturating_sub(1)
    };
    let remove = (stem.len() - budget).min(removable);
    if remove == 0 {
        return None;
    }
    let fraction = if fraction.is_empty() {
        String::new()
    } else {
        format!(".{fraction}")
    };
    let shortened = format!("Chapter {sign}{}{fraction}", &integer[remove..]);
    Some(
        cap_segment_bytes(&shortened, budget)
            .trim_end_matches(['.', ' '])
            .to_owned(),
    )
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
    if !number.is_finite() {
        return Err(Error::InvalidChapterNumber(number));
    }
    let number = if number == 0.0 { 0.0 } else { number };
    let text = number.to_string();
    let (sign, digits) = text
        .strip_prefix('-')
        .map_or(("", text.as_str()), |rest| ("-", rest));
    let (integer, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    if integer.is_empty() || !integer.chars().all(|digit| digit.is_ascii_digit()) {
        return Err(Error::InvalidChapterNumber(number));
    }
    let suffix = if fraction.is_empty() || fraction.chars().all(|digit| digit == '0') {
        String::new()
    } else {
        format!(".{fraction}")
    };
    let build = |width: usize, suffix: &str| {
        let padded = format!("{sign}{integer:0>width$}");
        format!("Chapter {padded}{suffix}.cbz")
    };
    // Clamp the requested padding so formatting never panics, drop padding
    // when still too long, and shorten the fraction last, so the returned
    // segment never exceeds 255 bytes.
    let widest_width = MAX_SEGMENT_BYTES
        .saturating_sub("Chapter ".len() + sign.len() + suffix.len() + ".cbz".len());
    let name = build(width.min(widest_width), &suffix);
    if name.len() <= MAX_SEGMENT_BYTES {
        return Ok(name);
    }
    let minimal = build(integer.len(), &suffix);
    if minimal.len() <= MAX_SEGMENT_BYTES {
        return Ok(minimal);
    }
    let prefix = format!("Chapter {sign}{integer}");
    let fraction_budget = MAX_SEGMENT_BYTES.saturating_sub(prefix.len() + 1 + ".cbz".len());
    let shortened: String = fraction.chars().take(fraction_budget).collect();
    Ok(build(
        integer.len(),
        &if shortened.is_empty() {
            String::new()
        } else {
            format!(".{shortened}")
        },
    ))
}

fn candidate_path(path: &Path, number: u32) -> PathBuf {
    if number <= 1 {
        return path.to_path_buf();
    }
    let extension = path.extension().and_then(|value| value.to_str());
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    let suffix = format!("-{number}");
    let extension_part = extension.map_or_else(String::new, |ext| format!(".{ext}"));
    let budget = MAX_SEGMENT_BYTES.saturating_sub(suffix.len() + extension_part.len());
    let name = format!(
        "{}{}{}",
        truncate_stem(stem, budget),
        suffix,
        extension_part
    );
    path.parent().unwrap_or_else(|| Path::new("")).join(name)
}

/// Counter for unique staging names used by the copy fallback.
static COPY_STAGE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
thread_local! {
    static STAGE_COPY_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_stage_copy_count() {
    STAGE_COPY_COUNT.with(|count| count.set(0));
}

#[cfg(test)]
fn stage_copy_count() -> u64 {
    STAGE_COPY_COUNT.with(std::cell::Cell::get)
}

fn remove_quiet(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Publishes `source` at `desired` (or its next `-2`, `-3`, ... variant) by copying.
///
/// The copy is staged once under a unique temporary name in the destination
/// directory and synced there first, so a final name never appears with
/// partial contents, and reused across taken candidates instead of being
/// re-copied per candidate. The staged copy then claims the final name by hard
/// link; when the filesystem has no hard links, an empty create-new
/// placeholder reserves the name and the rename over it swaps the
/// complete staged copy in atomically. That last resort leaves a brief
/// empty-placeholder window and, if the process dies inside it, an empty
/// claimed file instead of a partial one; the no-replace guarantee still
/// holds because the placeholder is create-new. Staging files are removed
/// on every error path on a best-effort basis; a removal failure can
/// leave a `.publish-tmp-` file behind, never a partial final name.
///
/// # Errors
///
/// Returns a message when no name can be claimed or the copy fails.
fn publish_via_copy(source: &Path, desired: &Path) -> Result<PathBuf, String> {
    let parent = desired.parent().unwrap_or_else(|| Path::new(""));
    let stage = stage_copy(source, parent).map_err(|error| {
        format!(
            "cannot publish {}: copy fallback failed ({error})",
            desired.display()
        )
    })?;
    for number in 1..=10_000u32 {
        let candidate = candidate_path(desired, number);
        match claim_staged_copy(&stage, &candidate) {
            Ok(ClaimOutcome::Claimed) => return Ok(candidate),
            Ok(ClaimOutcome::Taken) => {}
            Err(error) => {
                remove_quiet(&stage);
                return Err(format!(
                    "cannot publish {}: copy fallback failed ({error})",
                    candidate.display()
                ));
            }
        }
    }
    remove_quiet(&stage);
    Err(format!(
        "cannot publish {}: the base name and 9999 suffixed names (-2 to -10000) are all taken",
        desired.display()
    ))
}

enum ClaimOutcome {
    Claimed,
    Taken,
}

/// Claims `candidate` for an already staged copy.
///
/// The stage is kept on `Taken` so the caller can reuse it for the next
/// candidate; it is removed or consumed on a claim, and the caller removes
/// it on error.
fn claim_staged_copy(stage: &Path, candidate: &Path) -> Result<ClaimOutcome, std::io::Error> {
    match std::fs::hard_link(stage, candidate) {
        Ok(()) => {
            remove_quiet(stage);
            sync_claimed(candidate)?;
            Ok(ClaimOutcome::Claimed)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(ClaimOutcome::Taken),
        Err(_) => {
            // No hard links on this filesystem: reserve the final name with
            // an empty create-new placeholder, then rename the complete
            // staged copy over our own placeholder.
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(candidate)
            {
                Ok(placeholder) => {
                    drop(placeholder);
                    match std::fs::rename(stage, candidate) {
                        Ok(()) => {
                            sync_claimed(candidate)?;
                            Ok(ClaimOutcome::Claimed)
                        }
                        Err(error) => {
                            remove_quiet(candidate);
                            Err(error)
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    Ok(ClaimOutcome::Taken)
                }
                Err(error) => Err(error),
            }
        }
    }
}

/// Copies `source` to a fresh unique staging file in `parent` and syncs it.
fn stage_copy(source: &Path, parent: &Path) -> std::io::Result<PathBuf> {
    #[cfg(test)]
    STAGE_COPY_COUNT.with(|count| count.set(count.get() + 1));
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let sequence = COPY_STAGE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stage = parent.join(format!(
        ".publish-tmp-{}-{nanos}-{sequence}",
        std::process::id()
    ));
    let mut reader = std::fs::File::open(source)?;
    let mut writer = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&stage)?;
    let copied = std::io::copy(&mut reader, &mut writer).and_then(|_| writer.sync_all());
    drop(writer);
    match copied {
        Ok(_) => Ok(stage),
        Err(error) => {
            remove_quiet(&stage);
            Err(error)
        }
    }
}

/// Syncs the directory of a just-claimed file, removing the claim on failure.
fn sync_claimed(candidate: &Path) -> Result<(), std::io::Error> {
    sync_parent_dir(candidate).map_err(|error| {
        remove_quiet(candidate);
        std::io::Error::new(error.kind(), error.to_string())
    })
}

/// Claims `desired` (or its next `-2`, `-3`, ... variant) for `source` by hard link.
///
/// Creating the link is the atomic reservation: when another process or
/// thread claims a name first, linking returns `AlreadyExists` and the next
/// name is tried, so an existing file is never replaced and no exists-check
/// window remains. On filesystems without hard links (or across devices)
/// the copy fallback in [`publish_via_copy`] provides the same
/// no-replace and complete-or-absent guarantees. The source file is
/// synced before claiming and the destination directory after a
/// successful claim, so a claimed file survives a crash.
///
/// # Errors
///
/// Returns a message when no name can be claimed or the link cannot be created.
pub(crate) fn publish_no_replace(source: &Path, desired: &Path) -> Result<PathBuf, String> {
    sync_file(source).map_err(|error| {
        format!(
            "cannot publish {}: cannot sync {}: {error}",
            desired.display(),
            source.display()
        )
    })?;
    for number in 1..=10_000u32 {
        let candidate = candidate_path(desired, number);
        match std::fs::hard_link(source, &candidate) {
            Ok(()) => {
                sync_parent_dir(&candidate).map_err(|error| {
                    remove_quiet(&candidate);
                    format!(
                        "cannot publish {}: cannot sync its directory: {error}",
                        candidate.display()
                    )
                })?;
                return Ok(candidate);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(link_error) => {
                return publish_via_copy(source, desired).map_err(|fallback_error| {
                    format!(
                        "cannot publish {}: hard link failed ({link_error}); {fallback_error}",
                        candidate.display()
                    )
                });
            }
        }
    }
    Err(format!(
        "cannot publish {}: the base name and 9999 suffixed names (-2 to -10000) are all taken",
        desired.display()
    ))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{chapter_file_name, sanitize_segment};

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
    fn sanitize_segment_caps_the_result_at_255_bytes() {
        let long_ascii = "a".repeat(300);
        let capped = sanitize_segment(&long_ascii).expect("sanitized");
        assert_eq!(capped.len(), 255);
        let capped_cjk = sanitize_segment(&"漢".repeat(100)).expect("sanitized");
        assert_eq!(capped_cjk.len(), 255);
        let boundary = format!("{}漢{}", "a".repeat(254), "b".repeat(10));
        let capped_boundary = sanitize_segment(&boundary).expect("sanitized");
        assert_eq!(capped_boundary.len(), 254);
        let dotted = format!("{}.{}", "a".repeat(254), "b".repeat(10));
        let capped_dotted = sanitize_segment(&dotted).expect("sanitized");
        assert_eq!(capped_dotted.len(), 254);
        assert!(capped_dotted.ends_with('a'));
    }

    #[test]
    fn chapter_file_name_rejects_non_finite_numbers() {
        assert!(chapter_file_name(f32::NAN, 3).is_err());
        assert!(chapter_file_name(f32::INFINITY, 3).is_err());
        assert!(chapter_file_name(f32::NEG_INFINITY, 3).is_err());
    }

    #[test]
    fn chapter_file_name_normalizes_negative_zero() {
        assert_eq!(
            chapter_file_name(-0.0, 3).expect("name"),
            chapter_file_name(0.0, 3).expect("name")
        );
        assert_eq!(chapter_file_name(-0.0, 3).expect("name"), "Chapter 000.cbz");
    }

    #[test]
    fn chapter_file_name_does_not_panic_at_an_oversized_width() {
        let name = chapter_file_name(12.5, 70_000).expect("name");
        assert!(name.len() <= 255, "name too long: {name}");
        assert!(name.ends_with(".cbz"), "{name}");
    }

    #[test]
    fn chapter_file_name_honours_a_width_that_fits_the_limit() {
        let name = chapter_file_name(1.0, 201).expect("name");
        assert_eq!(name, format!("Chapter {}1.cbz", "0".repeat(200)));
        assert_eq!(name.len(), 213);
    }

    #[test]
    fn chapter_file_name_honours_the_widest_width_that_fits_the_limit() {
        // "Chapter " (8 bytes) + 243 digits + ".cbz" (4 bytes) = 255 bytes.
        let name = chapter_file_name(1.0, 243).expect("name");
        assert_eq!(name, format!("Chapter {}1.cbz", "0".repeat(242)));
        assert_eq!(name.len(), 255);
        // A fraction suffix and a sign each take one byte of the budget.
        assert_eq!(
            chapter_file_name(12.5, 241).expect("name"),
            format!("Chapter {}12.5.cbz", "0".repeat(239))
        );
        assert_eq!(
            chapter_file_name(-1.0, 242).expect("name"),
            format!("Chapter -{}1.cbz", "0".repeat(241))
        );
    }

    #[test]
    fn chapter_file_name_clamps_a_width_over_the_limit_to_what_fits() {
        let name = chapter_file_name(1.0, 244).expect("name");
        assert_eq!(name, format!("Chapter {}1.cbz", "0".repeat(242)));
        assert_eq!(name.len(), 255);
    }

    #[test]
    fn a_collision_suffix_preserves_a_maximum_width_chapter_number() {
        let cases: [(f32, usize, String); 3] = [
            (1.0, 243, format!("Chapter {}1-2.cbz", "0".repeat(240))),
            (12.5, 241, format!("Chapter {}12.5-2.cbz", "0".repeat(237))),
            (-1.0, 242, format!("Chapter -{}1-2.cbz", "0".repeat(239))),
        ];
        for (index, (number, width, expected)) in cases.into_iter().enumerate() {
            let root = tempfile::tempdir().expect("temporary directory");
            let source = root.path().join("assembled.cbz");
            std::fs::write(&source, b"archive bytes").expect("write assembled archive");
            let desired_name =
                chapter_file_name(number, width).expect("maximum-width chapter name");
            assert_eq!(desired_name.len(), 255, "case {index} is not widest");
            let desired = root.path().join(&desired_name);
            std::fs::write(&desired, b"keep me").expect("write existing destination");

            let claimed =
                super::publish_no_replace(&source, &desired).expect("claim the suffixed name");

            assert_eq!(
                claimed.file_name().expect("claimed name").to_string_lossy(),
                expected,
                "case {index} lost its chapter number"
            );
            assert_eq!(claimed.file_name().expect("claimed name").len(), 255);
            assert_eq!(
                std::fs::read(&desired).expect("read existing destination"),
                b"keep me"
            );
        }
    }

    #[test]
    fn publish_via_copy_never_replaces_an_existing_destination() {
        let root = tempfile::tempdir().expect("temporary directory");
        let source = root.path().join("assembled.cbz");
        std::fs::write(&source, b"archive bytes").expect("write assembled archive");
        let desired = root.path().join("Chapter 012.cbz");
        std::fs::write(&desired, b"keep me").expect("write existing destination");

        let claimed = super::publish_via_copy(&source, &desired).expect("claim the next name");

        assert_ne!(claimed, desired);
        assert_eq!(
            std::fs::read(&desired).expect("read existing destination"),
            b"keep me"
        );
        assert_eq!(
            std::fs::read(&claimed).expect("read claimed archive"),
            b"archive bytes"
        );
    }

    #[test]
    fn publish_via_copy_reuses_one_staged_copy_across_occupied_candidates() {
        let root = tempfile::tempdir().expect("temporary directory");
        let source = root.path().join("staged-cover.jpg");
        let staged_bytes = b"staged cover bytes";
        std::fs::write(&source, staged_bytes).expect("write staged cover");
        let desired = root.path().join("cover.jpg");
        let second = root.path().join("cover-2.jpg");
        std::fs::write(&desired, b"keep first").expect("write occupied base candidate");
        std::fs::write(&second, b"keep second").expect("write occupied second candidate");

        super::reset_stage_copy_count();
        let claimed = super::publish_via_copy(&source, &desired).expect("claim the third name");

        assert_eq!(claimed, root.path().join("cover-3.jpg"));
        assert_eq!(
            std::fs::read(&claimed).expect("read claimed cover"),
            staged_bytes
        );
        assert_eq!(
            std::fs::read(&desired).expect("read occupied base candidate"),
            b"keep first"
        );
        assert_eq!(
            std::fs::read(&second).expect("read occupied second candidate"),
            b"keep second"
        );
        assert_eq!(
            super::stage_copy_count(),
            1,
            "staged cover must be copied once, not once per occupied candidate"
        );
        let leftovers: Vec<_> = std::fs::read_dir(root.path())
            .expect("read test dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".publish-tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "staging leftovers: {leftovers:?}");
    }

    #[test]
    fn publish_via_copy_concurrent_claimants_get_distinct_complete_files() {
        use std::{
            path::PathBuf,
            sync::{Arc, Barrier, Mutex as StdMutex},
        };

        let root = tempfile::tempdir().expect("temporary directory");
        let desired = root.path().join("Chapter 012.cbz");
        let barrier = Arc::new(Barrier::new(16));
        let claimed: Arc<StdMutex<Vec<PathBuf>>> = Arc::new(StdMutex::new(Vec::new()));
        let mut handles = Vec::new();
        for index in 0..16u32 {
            let source = root.path().join(format!("assembled-{index}.cbz"));
            std::fs::write(&source, format!("archive bytes {index}"))
                .expect("write assembled archive");
            let barrier = Arc::clone(&barrier);
            let claimed = Arc::clone(&claimed);
            let desired = desired.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                let path =
                    super::publish_via_copy(&source, &desired).expect("claim a name by copy");
                claimed.lock().expect("lock").push(path);
            }));
        }
        for handle in handles {
            handle.join().expect("publisher thread");
        }
        let claimed = claimed.lock().expect("lock");
        let unique: std::collections::HashSet<_> = claimed.iter().collect();
        assert_eq!(unique.len(), 16, "claims collided: {claimed:?}");
        assert!(
            unique.contains(&&desired),
            "base name unclaimed: {claimed:?}"
        );
        // No claimed file may be partial: every final name holds one whole source.
        let mut contents: Vec<Vec<u8>> = claimed
            .iter()
            .map(|path| std::fs::read(path).expect("read claimed archive"))
            .collect();
        contents.sort();
        let mut expected: Vec<Vec<u8>> = (0..16u32)
            .map(|index| format!("archive bytes {index}").into_bytes())
            .collect();
        expected.sort();
        assert_eq!(contents, expected);
        // No staging leftovers beside the claims.
        let leftovers: Vec<_> = std::fs::read_dir(root.path())
            .expect("read test dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".publish-tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "staging leftovers: {leftovers:?}");
    }

    #[cfg(unix)]
    #[test]
    fn publish_no_replace_crosses_devices_through_the_copy_fallback() {
        use std::os::unix::fs::MetadataExt;

        let source_root = tempfile::tempdir().expect("temporary directory");
        let source_dev = std::fs::metadata(source_root.path())
            .expect("source metadata")
            .dev();
        let shm = PathBuf::from("/dev/shm");
        if !shm.is_dir() || std::fs::metadata(&shm).expect("shm metadata").dev() == source_dev {
            return;
        }
        let dest_root =
            tempfile::tempdir_in(&shm).expect("destination directory on the other device");
        let source = source_root.path().join("assembled.cbz");
        std::fs::write(&source, b"cross device bytes").expect("write assembled archive");
        let desired = dest_root.path().join("Chapter 012.cbz");

        let claimed = super::publish_no_replace(&source, &desired).expect("publish across devices");

        assert_eq!(claimed, desired);
        assert_eq!(
            std::fs::read(&claimed).expect("read claimed archive"),
            b"cross device bytes"
        );
    }

    #[test]
    fn publish_no_replace_claims_distinct_names_with_matching_contents() {
        use std::{
            path::PathBuf,
            sync::{Arc, Barrier, Mutex as StdMutex},
        };

        let root = tempfile::tempdir().expect("temporary directory");
        let desired = root.path().join("Chapter 012.cbz");
        let barrier = Arc::new(Barrier::new(16));
        let claimed: Arc<StdMutex<Vec<PathBuf>>> = Arc::new(StdMutex::new(Vec::new()));
        let mut handles = Vec::new();
        for index in 0..16u32 {
            let source = root.path().join(format!("assembled-{index}.cbz"));
            std::fs::write(&source, format!("archive bytes {index}"))
                .expect("write assembled archive");
            let barrier = Arc::clone(&barrier);
            let claimed = Arc::clone(&claimed);
            let desired = desired.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                let path = super::publish_no_replace(&source, &desired).expect("claim a name");
                claimed.lock().expect("lock").push(path);
            }));
        }
        for handle in handles {
            handle.join().expect("publisher thread");
        }
        let claimed = claimed.lock().expect("lock");
        let unique: std::collections::HashSet<_> = claimed.iter().collect();
        assert_eq!(unique.len(), 16, "claims collided: {claimed:?}");
        assert!(
            unique.contains(&&desired),
            "base name unclaimed: {claimed:?}"
        );
        let mut contents: Vec<Vec<u8>> = claimed
            .iter()
            .map(|path| std::fs::read(path).expect("read claimed archive"))
            .collect();
        contents.sort();
        let expected: Vec<Vec<u8>> = (0..16u32)
            .map(|index| format!("archive bytes {index}").into_bytes())
            .collect();
        let mut expected_sorted = expected;
        expected_sorted.sort();
        assert_eq!(contents, expected_sorted);
    }
}
