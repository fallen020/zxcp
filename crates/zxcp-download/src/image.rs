// SPDX-License-Identifier: GPL-3.0-or-later

//! Image type detection from the first bytes of a Page file.

/// Detects an image extension from magic bytes only, ignoring URLs and MIME types.
///
/// Returns `None` for unknown or truncated input. No image is decoded; only
/// the leading bytes are inspected.
pub(crate) fn recognized_image_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("png");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("jpg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    if bytes.starts_with(b"BM") {
        return Some("bmp");
    }
    if bytes.starts_with(b"II*\x00") || bytes.starts_with(b"MM\x00*") {
        return Some("tif");
    }
    if bytes.starts_with(&[0xff, 0x0a]) {
        return Some("jxl");
    }
    if bytes.starts_with(&[
        0, 0, 0, 0x0c, b'J', b'X', b'L', b' ', 0x0d, 0x0a, 0x87, 0x0a,
    ]) {
        return Some("jxl");
    }
    if bytes.starts_with(&[
        0, 0, 0, 0x0c, b'j', b'P', b' ', b' ', 0x0d, 0x0a, 0x87, 0x0a,
    ]) {
        return Some("jp2");
    }
    match ftyp_brand(bytes)? {
        b"avif" | b"avis" => Some("avif"),
        b"heic" | b"heix" | b"hevc" | b"hevx" | b"heim" | b"heis" | b"hevm" | b"hevs" => {
            Some("heic")
        }
        b"jxl " => Some("jxl"),
        b"jp2 " | b"jpx " | b"jpm " | b"mj2 " => Some("jp2"),
        b"mif1" | b"msf1" => Some("heif"),
        _ => None,
    }
}

fn ftyp_brand(bytes: &[u8]) -> Option<&[u8; 4]> {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return None;
    }
    bytes[8..12].try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::recognized_image_extension;

    #[test]
    fn sniffs_png_from_its_signature() {
        let bytes = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0];
        assert_eq!(recognized_image_extension(&bytes), Some("png"));
    }

    #[test]
    fn sniffs_jpeg_from_its_signature() {
        assert_eq!(
            recognized_image_extension(&[0xff, 0xd8, 0xff, 0xe0]),
            Some("jpg")
        );
    }

    #[test]
    fn sniffs_gif_from_its_signature() {
        assert_eq!(recognized_image_extension(b"GIF89a\x00\x00"), Some("gif"));
    }

    #[test]
    fn sniffs_webp_from_the_riff_container() {
        let bytes = b"RIFF\x20\x00\x00\x00WEBPVP8 ";
        assert_eq!(recognized_image_extension(bytes), Some("webp"));
    }

    #[test]
    fn sniffs_tiff_from_its_signatures() {
        assert_eq!(
            recognized_image_extension(b"II*\x00\x00\x00\x00\x00"),
            Some("tif")
        );
        assert_eq!(
            recognized_image_extension(b"MM\x00*\x00\x00\x00\x00"),
            Some("tif")
        );
    }

    #[test]
    fn sniffs_bmp_from_its_signature() {
        assert_eq!(recognized_image_extension(b"BM\x00\x00"), Some("bmp"));
    }

    #[test]
    fn sniffs_avif_and_heif_from_ftyp_brands() {
        let avif = b"\x00\x00\x00\x18ftypavif\x00\x00\x00\x00avifmif1";
        let heic = b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00heicmif1";
        assert_eq!(recognized_image_extension(avif), Some("avif"));
        assert_eq!(recognized_image_extension(heic), Some("heic"));
    }

    #[test]
    fn sniffs_jxl_from_its_signature_and_container() {
        assert_eq!(recognized_image_extension(&[0xff, 0x0a, 0, 0]), Some("jxl"));
        let container = b"\x00\x00\x00\x0cftypjxl \x00\x00\x00\x00";
        assert_eq!(recognized_image_extension(container), Some("jxl"));
    }

    #[test]
    fn sniffs_jp2_from_its_signature() {
        let bytes = b"\x00\x00\x00\x0cjP  \r\n\x87\n";
        assert_eq!(recognized_image_extension(bytes), Some("jp2"));
        let container = b"\x00\x00\x00\x14ftypjpx \x00\x00\x00\x00jp2 ";
        assert_eq!(recognized_image_extension(container), Some("jp2"));
    }

    #[test]
    fn sniffs_jxl_from_its_bmff_container_signature_box() {
        let container =
            b"\x00\x00\x00\x0cJXL \x0d\x0a\x87\x0a\x00\x00\x00\x14ftypjxl \x00\x00\x00\x00jxl ";
        assert_eq!(recognized_image_extension(container), Some("jxl"));
    }

    #[test]
    fn rejects_truncated_jxl_container_signature() {
        assert_eq!(recognized_image_extension(b"\x00\x00\x00\x0cJXL "), None);
        assert_eq!(
            recognized_image_extension(b"\x00\x00\x00\x0cJXL \x0d\x0a\x87"),
            None
        );
        assert_eq!(
            recognized_image_extension(b"\x00\x00\x00\x0cJXL \x00\x00\x00\x14"),
            None
        );
        assert_eq!(recognized_image_extension(b"\x00\x00\x00\x0cJXL"), None);
        assert_eq!(recognized_image_extension(b"\x00\x00\x00"), None);
        assert_eq!(recognized_image_extension(&[]), None);
    }

    #[test]
    fn rejects_unknown_and_empty_bytes() {
        assert_eq!(recognized_image_extension(b"not an image"), None);
        assert_eq!(recognized_image_extension(&[]), None);
    }
}
