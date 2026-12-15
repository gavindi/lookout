//! Which attachments Lookout can preview, and how (item 7.3.1).
//!
//! Pure: the answer depends only on the part's declared type, its filename
//! and what this install can render ([`PreviewCaps`]), so the menu and the
//! default click can ask it for every attachment row without cost.

/// Copyright (C) <2026>  <Gavin Graham & Contributors>
/// Software released under the GPL3 license
use lookout_core::BodyPart;

use crate::window::attachment_filename_extension;

/// The largest attachment offered for preview. Bigger files still Open and
/// Save; holding them in memory to draw them in-app is not worth it.
pub(crate) const MAX_PREVIEW_BYTES: u32 = 50 * 1024 * 1024;

/// How a previewable attachment is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreviewKind {
    /// Decoded by gdk-pixbuf into a picture.
    Image,
    /// Rendered page by page through Poppler.
    Pdf,
    /// Shown as plain text in a monospace view (HTML as its source, never
    /// rendered).
    Text,
    /// Converted to PDF by LibreOffice, then shown as [`PreviewKind::Pdf`].
    Office,
}

/// What this install can render beyond images and text, which need nothing
/// extra.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PreviewCaps {
    /// Poppler loaded at runtime (7.3.2).
    pub(crate) pdf: bool,
    /// LibreOffice usable for conversion (7.3.6). Only counts together with
    /// `pdf`, since the converted file is a PDF.
    pub(crate) office: bool,
}

/// How `part` can be previewed with `caps`, or `None` when it can't: an
/// unknown or unsupported type, a renderer this install lacks, or a part
/// larger than [`MAX_PREVIEW_BYTES`].
///
/// The declared content type decides. The filename's extension is consulted
/// only when the type is a generic placeholder (`application/octet-stream`
/// and friends), so a file whose sender declared a specific type is not
/// second-guessed by its name.
pub(crate) fn preview_kind(part: &BodyPart, caps: PreviewCaps) -> Option<PreviewKind> {
    if part.size > MAX_PREVIEW_BYTES {
        return None;
    }
    let content_type = normalize_content_type(&part.content_type);
    let kind = if is_generic_type(&content_type) {
        attachment_filename_extension(part).and_then(|ext| kind_for_extension(&ext))
    } else {
        kind_for_content_type(&content_type)
    }?;
    let supported = match kind {
        PreviewKind::Image | PreviewKind::Text => true,
        PreviewKind::Pdf => caps.pdf,
        PreviewKind::Office => caps.pdf && caps.office,
    };
    supported.then_some(kind)
}

/// `type/subtype` lowercased and stripped of any parameters and whitespace
/// (IMAP's BODYSTRUCTURE is already lowercased; Graph's types may not be).
fn normalize_content_type(content_type: &str) -> String {
    content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase()
}

/// Types that say nothing about the content, where the filename is the only
/// clue.
fn is_generic_type(content_type: &str) -> bool {
    matches!(
        content_type,
        "" | "application/octet-stream"
            | "binary/octet-stream"
            | "application/binary"
            | "application/unknown"
            | "application/x-download"
            | "application/force-download"
            | "application/download"
    )
}

fn kind_for_content_type(content_type: &str) -> Option<PreviewKind> {
    let kind = match content_type {
        "image/png"
        | "image/jpeg"
        | "image/jpg"
        | "image/pjpeg"
        | "image/gif"
        | "image/webp"
        | "image/bmp"
        | "image/x-bmp"
        | "image/x-ms-bmp"
        | "image/tiff"
        | "image/x-icon"
        | "image/vnd.microsoft.icon"
        | "image/svg+xml" => PreviewKind::Image,
        "application/pdf" | "application/x-pdf" => PreviewKind::Pdf,
        "application/msword"
        | "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        | "application/vnd.ms-excel"
        | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
        | "application/vnd.ms-powerpoint"
        | "application/vnd.openxmlformats-officedocument.presentationml.presentation"
        | "application/vnd.oasis.opendocument.text"
        | "application/vnd.oasis.opendocument.spreadsheet"
        | "application/vnd.oasis.opendocument.presentation"
        | "application/rtf"
        | "text/rtf" => PreviewKind::Office,
        "application/json"
        | "application/xml"
        | "application/yaml"
        | "application/x-yaml"
        | "application/toml"
        | "application/javascript"
        | "application/x-javascript"
        | "application/ecmascript"
        | "application/x-sh"
        | "application/x-shellscript"
        | "application/sql"
        | "application/x-patch"
        | "application/x-diff"
        | "application/x-subrip" => PreviewKind::Text,
        // `text/*` covers plain text, CSV, calendar and vCard data, source
        // code and HTML (shown as its source).
        _ if content_type.starts_with("text/") => PreviewKind::Text,
        // Structured-syntax suffixes (RFC 6839): `application/ld+json`,
        // `application/atom+xml`, ... (`image/svg+xml` matched above).
        _ if content_type.ends_with("+json") || content_type.ends_with("+xml") => PreviewKind::Text,
        _ => return None,
    };
    Some(kind)
}

fn kind_for_extension(ext: &str) -> Option<PreviewKind> {
    let kind = match ext {
        "png" | "jpg" | "jpeg" | "jpe" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "ico" | "svg" => PreviewKind::Image,
        "pdf" => PreviewKind::Pdf,
        "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp" | "rtf" => PreviewKind::Office,
        "txt" | "text" | "log" | "md" | "markdown" | "csv" | "tsv" | "json" | "xml" | "yaml" | "yml" | "toml" | "ini" | "cfg" | "conf" | "ics" | "vcf" | "patch" | "diff"
        | "htm" | "html" | "css" | "js" | "ts" | "rs" | "py" | "c" | "h" | "cc" | "cpp" | "hpp" | "java" | "kt" | "go" | "rb" | "php" | "pl" | "lua" | "swift" | "sh" | "bash"
        | "sql" | "srt" => PreviewKind::Text,
        _ => return None,
    };
    Some(kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: PreviewCaps = PreviewCaps { pdf: true, office: true };
    const NONE: PreviewCaps = PreviewCaps { pdf: false, office: false };

    fn part(content_type: &str, filename: Option<&str>) -> BodyPart {
        BodyPart {
            part_number: "2".to_string(),
            content_type: content_type.to_string(),
            charset: None,
            transfer_encoding: None,
            filename: filename.map(str::to_string),
            cid: None,
            size: 1024,
            is_attachment: true,
        }
    }

    #[test]
    fn preview_kind_reads_the_declared_type() {
        let cases = [
            ("image/png", Some(PreviewKind::Image)),
            ("image/jpeg", Some(PreviewKind::Image)),
            ("image/svg+xml", Some(PreviewKind::Image)),
            ("application/pdf", Some(PreviewKind::Pdf)),
            ("text/plain", Some(PreviewKind::Text)),
            ("text/csv", Some(PreviewKind::Text)),
            ("text/html", Some(PreviewKind::Text)),
            ("text/calendar", Some(PreviewKind::Text)),
            ("application/json", Some(PreviewKind::Text)),
            ("application/ld+json", Some(PreviewKind::Text)),
            ("application/atom+xml", Some(PreviewKind::Text)),
            ("application/vnd.openxmlformats-officedocument.wordprocessingml.document", Some(PreviewKind::Office)),
            ("application/vnd.ms-excel", Some(PreviewKind::Office)),
            ("application/vnd.oasis.opendocument.presentation", Some(PreviewKind::Office)),
            ("text/rtf", Some(PreviewKind::Office)),
            ("application/zip", None),
            ("video/mp4", None),
            ("audio/mpeg", None),
            ("message/rfc822", None),
            ("image/heic", None),
        ];
        for (content_type, expected) in cases {
            assert_eq!(preview_kind(&part(content_type, Some("file.bin")), ALL), expected, "{content_type}");
        }
    }

    #[test]
    fn preview_kind_normalizes_case_and_parameters() {
        assert_eq!(preview_kind(&part("Image/PNG", None), ALL), Some(PreviewKind::Image));
        assert_eq!(preview_kind(&part("text/plain; charset=utf-8", None), ALL), Some(PreviewKind::Text));
        assert_eq!(preview_kind(&part(" APPLICATION/PDF ", None), ALL), Some(PreviewKind::Pdf));
    }

    #[test]
    fn preview_kind_falls_back_to_the_extension_only_for_generic_types() {
        assert_eq!(preview_kind(&part("application/octet-stream", Some("Report.PDF")), ALL), Some(PreviewKind::Pdf));
        assert_eq!(preview_kind(&part("", Some("photo.jpeg")), ALL), Some(PreviewKind::Image));
        assert_eq!(preview_kind(&part("application/x-download", Some("notes.txt")), ALL), Some(PreviewKind::Text));
        assert_eq!(preview_kind(&part("application/octet-stream", Some("budget.xlsx")), ALL), Some(PreviewKind::Office));
        // No usable name: nothing to go on.
        assert_eq!(preview_kind(&part("application/octet-stream", None), ALL), None);
        assert_eq!(preview_kind(&part("application/octet-stream", Some("setup.exe")), ALL), None);
        // A specific declared type wins over a misleading name.
        assert_eq!(preview_kind(&part("application/zip", Some("invoice.pdf")), ALL), None);
        assert_eq!(preview_kind(&part("image/png", Some("notes.txt")), ALL), Some(PreviewKind::Image));
    }

    #[test]
    fn preview_kind_respects_the_installs_capabilities() {
        // Images and text need nothing extra.
        assert_eq!(preview_kind(&part("image/gif", None), NONE), Some(PreviewKind::Image));
        assert_eq!(preview_kind(&part("text/plain", None), NONE), Some(PreviewKind::Text));
        // PDF needs Poppler.
        assert_eq!(preview_kind(&part("application/pdf", None), NONE), None);
        // Office needs LibreOffice *and* Poppler to show the converted PDF.
        let docx = part("application/vnd.openxmlformats-officedocument.wordprocessingml.document", None);
        assert_eq!(preview_kind(&docx, PreviewCaps { pdf: true, office: false }), None);
        assert_eq!(preview_kind(&docx, PreviewCaps { pdf: false, office: true }), None);
        assert_eq!(preview_kind(&docx, ALL), Some(PreviewKind::Office));
    }

    #[test]
    fn preview_kind_skips_oversized_parts() {
        let mut big = part("image/png", None);
        big.size = MAX_PREVIEW_BYTES;
        assert_eq!(preview_kind(&big, ALL), Some(PreviewKind::Image));
        big.size = MAX_PREVIEW_BYTES + 1;
        assert_eq!(preview_kind(&big, ALL), None);
    }
}
