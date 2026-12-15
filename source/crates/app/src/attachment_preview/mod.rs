//! In-app attachment preview (item 7.3 / M-32, X-03): images, PDF, text and,
//! through a LibreOffice conversion, Office documents.

/// Copyright (C) <2026>  <Gavin Graham & Contributors>
/// Software released under the GPL3 license
pub(crate) mod dialog;
pub(crate) mod kind;
pub(crate) mod office;
pub(crate) mod poppler;

use kind::PreviewCaps;

/// What this install can preview beyond images and text: PDF once Poppler
/// loads, and Office documents when LibreOffice is usable (7.3.6) and the
/// "Preview Office documents" setting is on.
pub(crate) fn preview_caps() -> PreviewCaps {
    PreviewCaps {
        pdf: poppler::Poppler::get().is_some(),
        office: office::office_program().is_some() && crate::settings::preview_office_attachments(),
    }
}
