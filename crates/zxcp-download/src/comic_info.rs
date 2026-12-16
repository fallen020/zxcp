// SPDX-License-Identifier: GPL-3.0-or-later

//! ComicInfo.xml metadata for a downloaded Chapter.

use std::fmt::Write as _;

/// Series fields carried into ComicInfo.xml.
#[derive(Debug, Clone, Copy)]
pub struct ComicSeries<'a> {
    /// Series title written as `Series`.
    pub title: &'a str,
    /// Author written as `Writer`.
    pub author: &'a str,
    /// Artist written as `Artist`.
    pub artist: &'a str,
    /// Description written as `Summary`.
    pub description: &'a str,
    /// Comma-separated genres written as `Genre`.
    pub genre: &'a str,
}

/// Chapter fields carried into ComicInfo.xml.
#[derive(Debug, Clone, Copy)]
pub struct ComicChapter<'a> {
    /// Chapter number written as `Number`.
    pub number: f32,
    /// Chapter name written as `Title`.
    pub name: &'a str,
    /// Scanlation group written as `Scanlator`.
    pub scanlator: &'a str,
}

/// Builds a ComicInfo.xml document with all text values escaped.
#[must_use]
pub fn comic_info_xml(series: &ComicSeries<'_>, chapter: &ComicChapter<'_>) -> String {
    let number = chapter.number.to_string();
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<ComicInfo>\n");
    for (tag, value) in [
        ("Series", series.title),
        ("Number", number.as_str()),
        ("Title", chapter.name),
        ("Summary", series.description),
        ("Writer", series.author),
        ("Artist", series.artist),
        ("Genre", series.genre),
        ("Scanlator", chapter.scanlator),
    ] {
        let _ = writeln!(xml, "  <{tag}>{}</{tag}>", escape(value));
    }
    xml.push_str("</ComicInfo>\n");
    xml
}

fn is_xml_char(character: char) -> bool {
    matches!(
        character,
        '\t' | '\n' | '\r' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}'
    )
}

fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ if is_xml_char(character) => escaped.push(character),
            _ => {}
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::{ComicChapter, ComicSeries, comic_info_xml};

    fn series() -> ComicSeries<'static> {
        ComicSeries {
            title: "A & B",
            author: "Author <A>",
            artist: "Artist \"B\"",
            description: "Line one & line two",
            genre: "Action, Drama",
        }
    }

    fn chapter() -> ComicChapter<'static> {
        ComicChapter {
            number: 12.5,
            name: "Chapter 'Twelve'",
            scanlator: "Scan & Co",
        }
    }

    #[test]
    fn comic_info_xml_escapes_special_characters() {
        let xml = comic_info_xml(&series(), &chapter());
        assert!(xml.contains("A &amp; B"), "{xml}");
        assert!(xml.contains("Author &lt;A&gt;"), "{xml}");
        assert!(xml.contains("Artist &quot;B&quot;"), "{xml}");
        assert!(xml.contains("Chapter &apos;Twelve&apos;"), "{xml}");
        assert!(xml.contains("Scan &amp; Co"), "{xml}");
        assert!(!xml.contains("A & B"), "{xml}");
    }

    #[test]
    fn comic_info_xml_strips_characters_xml_1_0_forbids() {
        let mut dirty = series();
        dirty.title = "A\u{0001}B\u{000b}C\u{000c}D\u{fffe}E\u{ffff}F";
        let xml = comic_info_xml(&dirty, &chapter());
        assert!(xml.contains("<Series>ABCDEF</Series>"), "{xml}");
        assert!(
            !xml.chars().any(|character| {
                !matches!(character, '\t' | '\n' | '\r' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')
            }),
            "{xml:?}"
        );
    }

    #[test]
    fn comic_info_xml_carries_series_and_chapter_metadata() {
        let xml = comic_info_xml(&series(), &chapter());
        assert!(
            xml.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\"?>"),
            "{xml}"
        );
        assert!(xml.contains("<Series>A &amp; B</Series>"), "{xml}");
        assert!(xml.contains("<Number>12.5</Number>"), "{xml}");
        assert!(
            xml.contains("<Title>Chapter &apos;Twelve&apos;</Title>"),
            "{xml}"
        );
        assert!(
            xml.contains("<Summary>Line one &amp; line two</Summary>"),
            "{xml}"
        );
        assert!(xml.contains("<Writer>Author &lt;A&gt;</Writer>"), "{xml}");
        assert!(
            xml.contains("<Artist>Artist &quot;B&quot;</Artist>"),
            "{xml}"
        );
        assert!(xml.contains("<Genre>Action, Drama</Genre>"), "{xml}");
        assert!(
            xml.contains("<Scanlator>Scan &amp; Co</Scanlator>"),
            "{xml}"
        );
    }
}
