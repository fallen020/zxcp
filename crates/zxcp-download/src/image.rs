// SPDX-License-Identifier: GPL-3.0-or-later

//! Image type detection from the first bytes of a Page file.

/// Detects an image extension from magic bytes only, ignoring URLs and MIME types.
///
/// Unknown or truncated input is reported as `jpg`, matching the reader's fallback. No image is
/// decoded; only the leading bytes of the file are inspected.
#[must_use]
pub fn sniff_image_extension(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        return "png";
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return "jpg";
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return "gif";
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "webp";
    }
    if bytes.starts_with(b"BM") {
        return "bmp";
    }
    if bytes.starts_with(&[0xff, 0x0a]) {
        return "jxl";
    }
    if bytes.starts_with(&[
        0, 0, 0, 0x0c, b'j', b'P', b' ', b' ', 0x0d, 0x0a, 0x87, 0x0a,
    ]) {
        return "jp2";
    }
    if let Some(brand) = ftyp_brand(bytes) {
        return match brand {
            b"avif" | b"avis" => "avif",
            b"heic" | b"heix" | b"hevc" | b"hevx" | b"heim" | b"heis" | b"hevm" | b"hevs" => "heic",
            b"jxl " => "jxl",
            b"jp2 " | b"jpx " | b"jpm " | b"mj2 " => "jp2",
            b"mif1" | b"msf1" => "heif",
            _ => "jpg",
        };
    }
    "jpg"
}

fn ftyp_brand(bytes: &[u8]) -> Option<&[u8; 4]> {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return None;
    }
    bytes[8..12].try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::sniff_image_extension;

    #[test]
    fn sniffs_png_from_its_signature() {
        let bytes = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0];
        assert_eq!(sniff_image_extension(&bytes), "png");
    }

    #[test]
    fn sniffs_jpeg_from_its_signature() {
        assert_eq!(sniff_image_extension(&[0xff, 0xd8, 0xff, 0xe0]), "jpg");
    }

    #[test]
    fn sniffs_gif_from_its_signature() {
        assert_eq!(sniff_image_extension(b"GIF89a\x00\x00"), "gif");
    }

    #[test]
    fn sniffs_webp_from_the_riff_container() {
        let bytes = b"RIFF\x20\x00\x00\x00WEBPVP8 ";
        assert_eq!(sniff_image_extension(bytes), "webp");
    }

    #[test]
    fn sniffs_bmp_from_its_signature() {
        assert_eq!(sniff_image_extension(b"BM\x00\x00"), "bmp");
    }

    #[test]
    fn sniffs_avif_and_heif_from_ftyp_brands() {
        let avif = b"\x00\x00\x00\x18ftypavif\x00\x00\x00\x00avifmif1";
        let heic = b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00heicmif1";
        assert_eq!(sniff_image_extension(avif), "avif");
        assert_eq!(sniff_image_extension(heic), "heic");
    }

    #[test]
    fn sniffs_jxl_from_its_signature_and_container() {
        assert_eq!(sniff_image_extension(&[0xff, 0x0a, 0, 0]), "jxl");
        let container = b"\x00\x00\x00\x0cftypjxl \x00\x00\x00\x00";
        assert_eq!(sniff_image_extension(container), "jxl");
    }

    #[test]
    fn sniffs_jp2_from_its_signature() {
        let bytes = b"\x00\x00\x00\x0cjP  \r\n\x87\n";
        assert_eq!(sniff_image_extension(bytes), "jp2");
        let container = b"\x00\x00\x00\x14ftypjpx \x00\x00\x00\x00jp2 ";
        assert_eq!(sniff_image_extension(container), "jp2");
    }

    #[test]
    fn defaults_unknown_bytes_to_jpeg() {
        assert_eq!(sniff_image_extension(b"not an image"), "jpg");
        assert_eq!(sniff_image_extension(&[]), "jpg");
    }
}
