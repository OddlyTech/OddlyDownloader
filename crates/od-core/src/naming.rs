//! Bounded cross-platform filenames from untrusted HTTP metadata.

use percent_encoding::percent_decode_str;
use url::Url;

pub const MAX_NAME_BYTES: usize = 180;

pub fn sanitize_filename(input: &str) -> String {
    let leaf = input.rsplit(['/', '\\']).next().unwrap_or_default();
    let replaced: String = leaf
        .chars()
        .filter(|c| !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let clean = replaced.trim().trim_end_matches(['.', ' ']);
    let mut name = if clean.is_empty() || clean == "." || clean == ".." {
        "download".to_owned()
    } else {
        clean.to_owned()
    };
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let upper = stem.to_uppercase();
    let reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$")
        || ["COM", "LPT"].iter().any(|prefix| {
            upper.strip_prefix(prefix).is_some_and(|suffix| {
                matches!(
                    suffix,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        });
    if reserved {
        name.insert(0, '_');
    }
    bounded_name(&name, "")
}

fn bounded_name(name: &str, suffix: &str) -> String {
    let (stem, extension) = name
        .rsplit_once('.')
        .filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty() && ext.len() <= 16)
        .map_or((name, String::new()), |(stem, ext)| {
            (stem, format!(".{ext}"))
        });
    let budget = MAX_NAME_BYTES.saturating_sub(extension.len() + suffix.len());
    let mut end = stem.len().min(budget);
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}{extension}", &stem[..end])
}

pub fn numbered_filename(name: &str, number: u32) -> String {
    let safe = sanitize_filename(name);
    if number == 0 {
        safe
    } else {
        bounded_name(&safe, &format!(" ({number})"))
    }
}

pub fn suggested_filename(disposition: Option<&str>, url: &Url, mime: Option<&str>) -> String {
    if let Some(name) = disposition.and_then(disposition_filename) {
        return sanitize_filename(&name);
    }
    let name = url.path_segments().and_then(|mut parts| parts.next_back());
    let decoded = name
        .filter(|name| !name.is_empty())
        .and_then(|name| percent_decode_str(name).decode_utf8().ok());
    let mut name = sanitize_filename(decoded.as_deref().unwrap_or("download"));
    if !name.contains('.')
        && let Some(extension) = mime.and_then(mime_extension)
    {
        name.push('.');
        name.push_str(extension);
    }
    sanitize_filename(&name)
}

pub fn category_for_filename(name: &str) -> i64 {
    match name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "zip" | "7z" | "rar" | "tar" | "gz" | "bz2" | "xz" | "zst" => 1,
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "m4v" => 2,
        "mp3" | "flac" | "wav" | "ogg" | "aac" | "m4a" | "opus" => 3,
        "pdf" | "txt" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "epub" => 4,
        "exe" | "msi" | "dmg" | "pkg" | "deb" | "rpm" | "appimage" => 5,
        _ => 6,
    }
}

fn mime_extension(mime: &str) -> Option<&'static str> {
    match mime.split(';').next()?.trim().to_ascii_lowercase().as_str() {
        "application/pdf" => Some("pdf"),
        "application/zip" => Some("zip"),
        "application/gzip" => Some("gz"),
        "application/x-7z-compressed" => Some("7z"),
        "application/json" => Some("json"),
        "text/plain" => Some("txt"),
        "text/html" => Some("html"),
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "audio/mpeg" => Some("mp3"),
        "audio/flac" => Some("flac"),
        "video/mp4" => Some("mp4"),
        "video/webm" => Some("webm"),
        _ => None,
    }
}

fn disposition_filename(header: &str) -> Option<String> {
    if header.len() > 16 * 1024 || header.contains(['\r', '\n', '\0']) {
        return None;
    }
    let mut parts = Vec::new();
    let (mut quoted, mut escaped, mut start) = (false, false, 0);
    for (offset, c) in header.char_indices() {
        if escaped {
            escaped = false;
        } else if quoted && c == '\\' {
            escaped = true;
        } else if c == '"' {
            quoted = !quoted;
        } else if !quoted && c == ';' {
            parts.push(&header[start..offset]);
            start = offset + 1;
        }
    }
    if quoted || escaped {
        return None;
    }
    parts.push(&header[start..]);
    let (mut plain, mut extended) = (None, None);
    let (mut plain_seen, mut extended_seen) = (false, false);
    for parameter in parts.into_iter().skip(1) {
        let Some((key, value)) = parameter.trim().split_once('=') else {
            continue;
        };
        let key = key.trim();
        if !key.eq_ignore_ascii_case("filename") && !key.eq_ignore_ascii_case("filename*") {
            continue;
        }
        let is_extended = key.ends_with('*');
        let seen = if is_extended {
            &mut extended_seen
        } else {
            &mut plain_seen
        };
        if *seen {
            return None;
        }
        *seen = true;
        let value = value.trim();
        if is_extended {
            extended = extended_filename(value);
        } else {
            plain = plain_filename(value);
        }
    }
    extended.or(plain).filter(|name| !name.is_empty())
}

fn plain_filename(value: &str) -> Option<String> {
    if let Some(quoted) = value.strip_prefix('"') {
        let quoted = quoted.strip_suffix('"')?;
        let mut result = String::new();
        let mut characters = quoted.chars();
        while let Some(c) = characters.next() {
            result.push(if c == '\\' { characters.next()? } else { c });
        }
        Some(result)
    } else if !value.is_empty()
        && !value
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | ';' | '\\' | '='))
    {
        Some(value.to_owned())
    } else {
        None
    }
}

fn extended_filename(value: &str) -> Option<String> {
    let mut parts = value.splitn(3, '\'');
    let charset = parts.next()?;
    let _language = parts.next()?;
    let encoded = parts.next()?;
    let bytes = encoded.as_bytes();
    for index in 0..bytes.len() {
        if bytes[index] == b'%'
            && (index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit())
        {
            return None;
        }
    }
    let decoded: Vec<u8> = percent_decode_str(encoded).collect();
    if charset.eq_ignore_ascii_case("utf-8") {
        String::from_utf8(decoded).ok()
    } else if charset.eq_ignore_ascii_case("iso-8859-1") {
        Some(decoded.into_iter().map(char::from).collect())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_names_win_and_support_quoted_semicolons() {
        let url = Url::parse("https://example.test/fallback.bin?secret=x").unwrap();
        assert_eq!(
            suggested_filename(
                Some("attachment; filename=\"plain.txt\"; filename*=UTF-8''%E4%B8%AD%E6%96%87.zip"),
                &url,
                None
            ),
            "中文.zip"
        );
        assert_eq!(
            suggested_filename(Some("attachment; filename=\"a;b.pdf\""), &url, None),
            "a;b.pdf"
        );
        assert_eq!(
            suggested_filename(Some("attachment; filename=plain.txt"), &url, None),
            "plain.txt"
        );
        assert_eq!(
            suggested_filename(
                Some("attachment; filename*=ISO-8859-1''caf%E9.txt"),
                &url,
                None
            ),
            "café.txt"
        );
    }

    #[test]
    fn malformed_or_ambiguous_headers_fall_back_without_query_strings() {
        let url = Url::parse("https://example.test/%E4%B8%AD%E6%96%87?secret=x").unwrap();
        for header in [
            "attachment; filename=\"a\"; filename=\"b\"",
            "attachment; filename*=UTF-8''bad%GG",
            "attachment; filename=\"unterminated",
            "attachment; filename=\"a\r\nb\"",
        ] {
            assert_eq!(
                suggested_filename(Some(header), &url, Some("application/zip")),
                "中文.zip"
            );
        }
    }

    #[test]
    fn names_cannot_escape_the_directory_or_use_windows_devices() {
        for input in ["../../CON.txt", "C:\\folder\\NUL", "LPT1.txt", "COM¹.log"] {
            let name = sanitize_filename(input);
            assert!(name.starts_with('_'));
            assert!(!name.contains(['/', '\\', ':']));
        }
        assert_eq!(sanitize_filename(".."), "download");
        assert_eq!(sanitize_filename("file.txt:stream"), "file.txt_stream");
        assert_eq!(sanitize_filename("a\u{202e}txt.exe"), "atxt.exe");
    }

    #[test]
    fn bounded_unicode_numbering_preserves_extension() {
        let name = format!("{}.zip", "中".repeat(200));
        for index in 0..100 {
            let numbered = numbered_filename(&name, index);
            assert!(numbered.len() <= MAX_NAME_BYTES);
            assert!(numbered.ends_with(".zip"));
            if index > 0 {
                assert!(numbered.contains(&format!(" ({index})")));
            }
        }
    }
}
