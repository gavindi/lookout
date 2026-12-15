//! Poppler, loaded at runtime, for PDF attachment preview (item 7.3.2).
//!
//! poppler-glib is `dlopen`ed rather than linked, so it stays an optional
//! dependency: an install without it simply doesn't offer PDF preview
//! (OUTLOOK_PARITY §10, degrade softly). Only the handful of entry points a
//! page renderer needs are resolved; a library missing any of them counts as
//! no Poppler at all.
//!
//! Poppler's objects are not thread-safe, so each opened document lives on
//! its own render thread ([`open_pdf`]). The GTK thread sends it page
//! requests and gets back plain pixel buffers ([`RenderedPage`]), turning
//! them into textures itself.

/// Copyright (C) <2026>  <Gavin Graham & Contributors>
/// Software released under the GPL3 license
use std::ffi::{c_char, c_double, c_int, c_void, CStr};
use std::fmt;
use std::ptr::NonNull;
use std::sync::OnceLock;

use gtk::glib::translate::{from_glib_full, ToGlibPtr};
use gtk::prelude::*;
use gtk::{cairo, gdk, glib};

/// The shared-object names tried in order: the soname every current
/// distribution ships, then the unversioned development link.
pub(crate) const LIBRARY_NAMES: &[&str] = &["libpoppler-glib.so.8", "libpoppler-glib.so"];

/// What to `dlopen`, in order: [`LIBRARY_NAMES`] for the loader's search
/// path, then - inside a Snap (`snap` is `$SNAP`) - the staged copy by its
/// absolute path, in case the snap's environment doesn't put its staged
/// libraries on that path.
pub(crate) fn library_candidates(snap: Option<&std::ffi::OsStr>) -> Vec<std::path::PathBuf> {
    let mut candidates: Vec<std::path::PathBuf> = LIBRARY_NAMES.iter().map(std::path::PathBuf::from).collect();
    if let Some(snap) = snap.filter(|s| !s.is_empty()) {
        let triplet = format!("{}-linux-gnu", std::env::consts::ARCH);
        candidates.push(std::path::Path::new(snap).join("usr/lib").join(triplet).join(LIBRARY_NAMES[0]));
    }
    candidates
}

/// The widest page bitmap rendered, whatever width is asked for.
pub(crate) const MAX_RENDER_WIDTH: i32 = 4096;
/// The tallest page bitmap rendered: a very tall page is scaled down to fit,
/// so a hostile page size can't ask for a gigantic allocation.
pub(crate) const MAX_RENDER_HEIGHT: i32 = 8192;

/// `POPPLER_ERROR_ENCRYPTED` in the `poppler-quark` error domain.
const POPPLER_ERROR_ENCRYPTED: c_int = 1;

type NewFromBytesFn = unsafe extern "C" fn(*mut glib::ffi::GBytes, *const c_char, *mut *mut glib::ffi::GError) -> *mut c_void;
type GetNPagesFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type GetPageFn = unsafe extern "C" fn(*mut c_void, c_int) -> *mut c_void;
type PageGetSizeFn = unsafe extern "C" fn(*mut c_void, *mut c_double, *mut c_double);
type PageRenderFn = unsafe extern "C" fn(*mut c_void, *mut cairo::ffi::cairo_t);

/// The loaded poppler-glib entry points.
pub(crate) struct Poppler {
    /// Never unloaded: poppler-glib registers GTypes, which must not outlive
    /// the code behind them.
    _library: &'static libloading::Library,
    new_from_bytes: NewFromBytesFn,
    get_n_pages: GetNPagesFn,
    get_page: GetPageFn,
    page_get_size: PageGetSizeFn,
    page_render: PageRenderFn,
}

impl Poppler {
    /// The process-wide Poppler, loaded on first use, or `None` when this
    /// install has no usable poppler-glib.
    pub(crate) fn get() -> Option<&'static Poppler> {
        static POPPLER: OnceLock<Option<Poppler>> = OnceLock::new();
        POPPLER.get_or_init(|| Self::load_from(&library_candidates(std::env::var_os("SNAP").as_deref()))).as_ref()
    }

    /// Loads the first of `names` that opens and has every entry point.
    pub(crate) fn load_from<P: AsRef<std::ffi::OsStr>>(names: &[P]) -> Option<Poppler> {
        names.iter().find_map(|name| {
            let name = name.as_ref();
            // SAFETY: loading poppler-glib runs only its (and its
            // dependencies') ordinary initialisers; it has no unusual load-time
            // side effects.
            let library = match unsafe { libloading::Library::new(name) } {
                Ok(library) => library,
                Err(e) => {
                    tracing::debug!("PDF preview: {} not loaded: {e}", name.to_string_lossy());
                    return None;
                }
            };
            let library: &'static libloading::Library = Box::leak(Box::new(library));
            // SAFETY: the signatures match poppler-glib's public C API
            // (poppler-document.h / poppler-page.h, `new_from_bytes` since
            // 0.82), and the library is never unloaded.
            match unsafe { Self::resolve(library) } {
                Ok(poppler) => {
                    tracing::debug!("PDF preview: using {}", name.to_string_lossy());
                    Some(poppler)
                }
                Err(e) => {
                    tracing::warn!("PDF preview: {} lacks an entry point: {e}", name.to_string_lossy());
                    None
                }
            }
        })
    }

    unsafe fn resolve(library: &'static libloading::Library) -> Result<Poppler, libloading::Error> {
        Ok(Poppler {
            new_from_bytes: *library.get::<NewFromBytesFn>(b"poppler_document_new_from_bytes\0")?,
            get_n_pages: *library.get::<GetNPagesFn>(b"poppler_document_get_n_pages\0")?,
            get_page: *library.get::<GetPageFn>(b"poppler_document_get_page\0")?,
            page_get_size: *library.get::<PageGetSizeFn>(b"poppler_page_get_size\0")?,
            page_render: *library.get::<PageRenderFn>(b"poppler_page_render\0")?,
            _library: library,
        })
    }
}

/// Why a PDF couldn't be shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PdfError {
    /// Password-protected: Lookout doesn't ask for PDF passwords, so the
    /// file can only be opened in another application.
    Encrypted,
    /// Not a PDF Poppler can read (damaged, truncated or another format),
    /// with Poppler's own message.
    Invalid(String),
    /// A readable document with no pages.
    NoPages,
}

impl fmt::Display for PdfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PdfError::Encrypted => f.write_str("This PDF is password-protected"),
            PdfError::Invalid(message) if message.is_empty() => f.write_str("This PDF can't be read"),
            PdfError::Invalid(message) => write!(f, "This PDF can't be read: {message}"),
            PdfError::NoPages => f.write_str("This PDF has no pages"),
        }
    }
}

/// An open `PopplerDocument`. Holds a raw pointer, so it is neither `Send`
/// nor `Sync` and stays on the render thread that opened it.
struct PdfDocument {
    poppler: &'static Poppler,
    raw: NonNull<c_void>,
}

impl PdfDocument {
    fn open(poppler: &'static Poppler, bytes: &glib::Bytes) -> Result<PdfDocument, PdfError> {
        let gbytes: *const glib::ffi::GBytes = bytes.to_glib_none().0;
        let mut error: *mut glib::ffi::GError = std::ptr::null_mut();
        // SAFETY: `gbytes` is a live GBytes (Poppler takes its own reference
        // for the document's lifetime), the password is NULL, and `error` is
        // a valid out-pointer.
        let raw = unsafe { (poppler.new_from_bytes)(gbytes as *mut _, std::ptr::null(), &mut error) };
        match NonNull::new(raw) {
            Some(raw) => {
                if !error.is_null() {
                    // SAFETY: a set error we own and don't otherwise use.
                    unsafe { glib::ffi::g_error_free(error) };
                }
                Ok(PdfDocument { poppler, raw })
            }
            None if error.is_null() => Err(PdfError::Invalid(String::new())),
            None => {
                // SAFETY: Poppler set `error`; read its domain and code, then
                // take ownership of it.
                let (domain, code) = unsafe { ((*error).domain, (*error).code) };
                let domain = unsafe { CStr::from_ptr(glib::ffi::g_quark_to_string(domain)) };
                let error: glib::Error = unsafe { from_glib_full(error) };
                if domain == c"poppler-quark" && code == POPPLER_ERROR_ENCRYPTED {
                    Err(PdfError::Encrypted)
                } else {
                    Err(PdfError::Invalid(error.message().to_string()))
                }
            }
        }
    }

    fn n_pages(&self) -> usize {
        // SAFETY: `raw` is a live PopplerDocument.
        usize::try_from(unsafe { (self.poppler.get_n_pages)(self.raw.as_ptr()) }).unwrap_or(0)
    }

    fn page(&self, index: usize) -> Option<PdfPage> {
        let index = c_int::try_from(index).ok()?;
        // SAFETY: `raw` is a live PopplerDocument; an out-of-range index
        // returns NULL. The page comes back with a reference we own.
        let raw = NonNull::new(unsafe { (self.poppler.get_page)(self.raw.as_ptr(), index) })?;
        Some(PdfPage { poppler: self.poppler, raw })
    }
}

impl Drop for PdfDocument {
    fn drop(&mut self) {
        // SAFETY: we own one reference to the document.
        unsafe { glib::gobject_ffi::g_object_unref(self.raw.as_ptr().cast()) };
    }
}

/// One `PopplerPage`, owned. Same thread rules as [`PdfDocument`].
struct PdfPage {
    poppler: &'static Poppler,
    raw: NonNull<c_void>,
}

impl PdfPage {
    /// The page size in points.
    fn size(&self) -> (f64, f64) {
        let (mut width, mut height) = (0.0, 0.0);
        // SAFETY: `raw` is a live PopplerPage; both out-pointers are valid.
        unsafe { (self.poppler.page_get_size)(self.raw.as_ptr(), &mut width, &mut height) };
        (width, height)
    }

    /// Renders the page onto white, `width_px` wide (bounded by
    /// [`render_scale`]).
    fn render(&self, index: usize, width_px: i32) -> Option<RenderedPage> {
        let (page_width, page_height) = self.size();
        let (scale, width, height) = render_scale(page_width, page_height, width_px)?;
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, width, height).ok()?;
        {
            let cr = cairo::Context::new(&surface).ok()?;
            cr.set_source_rgb(1.0, 1.0, 1.0);
            cr.paint().ok()?;
            cr.scale(scale, scale);
            // SAFETY: `raw` is a live PopplerPage and `cr` a live cairo
            // context for the duration of the call.
            unsafe { (self.poppler.page_render)(self.raw.as_ptr(), cr.to_raw_none()) };
        }
        surface.flush();
        let stride = usize::try_from(surface.stride()).ok()?;
        let data = surface.take_data().ok()?.to_vec();
        Some(RenderedPage {
            index,
            requested_width: width_px,
            width,
            height,
            stride,
            data,
        })
    }
}

impl Drop for PdfPage {
    fn drop(&mut self) {
        // SAFETY: we own one reference to the page.
        unsafe { glib::gobject_ffi::g_object_unref(self.raw.as_ptr().cast()) };
    }
}

/// The scale and bitmap size for rendering a `page_width` x `page_height`
/// point page `width_px` wide: the width is clamped to
/// 1..=[`MAX_RENDER_WIDTH`], then the scale shrinks further if the height
/// would pass [`MAX_RENDER_HEIGHT`]. `None` for a degenerate page size.
pub(crate) fn render_scale(page_width: f64, page_height: f64, width_px: i32) -> Option<(f64, i32, i32)> {
    if !(page_width.is_finite() && page_height.is_finite() && page_width > 0.0 && page_height > 0.0) {
        return None;
    }
    let target = f64::from(width_px.clamp(1, MAX_RENDER_WIDTH));
    let scale = (target / page_width).min(f64::from(MAX_RENDER_HEIGHT) / page_height);
    let width = ((page_width * scale).round() as i32).clamp(1, MAX_RENDER_WIDTH);
    let height = ((page_height * scale).round() as i32).clamp(1, MAX_RENDER_HEIGHT);
    Some((scale, width, height))
}

/// One rendered page: premultiplied ARGB32 in native byte order (cairo's
/// `ARgb32`), fully opaque.
#[derive(Debug, Clone)]
pub(crate) struct RenderedPage {
    /// Zero-based page index.
    pub(crate) index: usize,
    /// The width the request asked for, so a reply to an older zoom level
    /// can be told apart.
    pub(crate) requested_width: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
    pub(crate) stride: usize,
    pub(crate) data: Vec<u8>,
}

impl RenderedPage {
    /// The page as a texture (GTK thread).
    pub(crate) fn into_texture(self) -> gdk::Texture {
        #[cfg(target_endian = "little")]
        let format = gdk::MemoryFormat::B8g8r8a8Premultiplied;
        #[cfg(target_endian = "big")]
        let format = gdk::MemoryFormat::A8r8g8b8Premultiplied;
        gdk::MemoryTexture::new(self.width, self.height, format, &glib::Bytes::from_owned(self.data), self.stride).upcast()
    }
}

/// What a render thread reports.
#[derive(Debug)]
pub(crate) enum PdfEvent {
    /// The document opened; one `(width, height)` in points per page.
    Opened { page_sizes: Vec<(f64, f64)> },
    /// The document couldn't be opened. The thread has ended.
    Failed(PdfError),
    /// A requested page.
    Page(RenderedPage),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RenderRequest {
    index: usize,
    width_px: i32,
}

/// The GTK thread's handle on one document's render thread. The thread ends
/// once every handle is dropped or the event receiver is.
#[derive(Clone)]
pub(crate) struct PdfRenderer {
    requests: async_channel::Sender<RenderRequest>,
}

impl PdfRenderer {
    /// Asks for page `index` rendered `width_px` wide; the answer arrives as
    /// [`PdfEvent::Page`]. Requests that pile up while a page renders are
    /// merged, newest first, so scrolling past pages doesn't queue them all.
    pub(crate) fn request(&self, index: usize, width_px: i32) {
        let _ = self.requests.try_send(RenderRequest { index, width_px });
    }
}

/// Opens `bytes` as a PDF on a new render thread. The first event is
/// [`PdfEvent::Opened`] or [`PdfEvent::Failed`]; a receiver that closes
/// with neither means the thread couldn't start.
pub(crate) fn open_pdf(poppler: &'static Poppler, bytes: glib::Bytes) -> (PdfRenderer, async_channel::Receiver<PdfEvent>) {
    let (request_tx, request_rx) = async_channel::unbounded();
    let (event_tx, event_rx) = async_channel::unbounded();
    let spawned = std::thread::Builder::new()
        .name("lookout-pdf".to_string())
        .spawn(move || render_loop(poppler, bytes, request_rx, event_tx));
    if let Err(e) = spawned {
        tracing::warn!("PDF preview: couldn't start the render thread: {e}");
    }
    (PdfRenderer { requests: request_tx }, event_rx)
}

fn render_loop(poppler: &'static Poppler, bytes: glib::Bytes, requests: async_channel::Receiver<RenderRequest>, events: async_channel::Sender<PdfEvent>) {
    let document = match PdfDocument::open(poppler, &bytes) {
        Ok(document) => document,
        Err(e) => {
            let _ = events.send_blocking(PdfEvent::Failed(e));
            return;
        }
    };
    let page_sizes: Vec<(f64, f64)> = (0..document.n_pages()).map(|i| document.page(i).map(|p| p.size()).unwrap_or((0.0, 0.0))).collect();
    if page_sizes.is_empty() {
        let _ = events.send_blocking(PdfEvent::Failed(PdfError::NoPages));
        return;
    }
    let page_count = page_sizes.len();
    if events.send_blocking(PdfEvent::Opened { page_sizes }).is_err() {
        return;
    }
    while let Ok(first) = requests.recv_blocking() {
        let mut pending = vec![first];
        while let Ok(more) = requests.try_recv() {
            pending.push(more);
        }
        for request in newest_first_unique(pending) {
            if request.index >= page_count {
                continue;
            }
            let Some(rendered) = document.page(request.index).and_then(|page| page.render(request.index, request.width_px)) else {
                continue;
            };
            if events.send_blocking(PdfEvent::Page(rendered)).is_err() {
                return;
            }
        }
    }
}

/// `pending` (oldest first) reduced to one request per page, newest first:
/// the latest requests describe what is on screen now.
fn newest_first_unique(pending: Vec<RenderRequest>) -> Vec<RenderRequest> {
    let mut seen = std::collections::HashSet::new();
    pending.into_iter().rev().filter(|request| seen.insert(request.index)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE_PAGE: &[u8] = include_bytes!("../../../../test-fixtures/attachments/one-page.pdf");
    const ENCRYPTED: &[u8] = include_bytes!("../../../../test-fixtures/attachments/encrypted.pdf");
    const NOT_A_PDF: &[u8] = include_bytes!("../../../../test-fixtures/attachments/not-a-pdf.pdf");

    /// The installed Poppler, or `None` (and a note) so the test passes
    /// vacuously on a machine without it.
    fn poppler_or_skip() -> Option<&'static Poppler> {
        let poppler = Poppler::get();
        if poppler.is_none() {
            eprintln!("skipped: poppler-glib is not installed");
        }
        poppler
    }

    fn first_event(bytes: &[u8]) -> Option<(PdfRenderer, async_channel::Receiver<PdfEvent>, PdfEvent)> {
        let poppler = poppler_or_skip()?;
        let (renderer, events) = open_pdf(poppler, glib::Bytes::from(bytes));
        let event = events.recv_blocking().expect("the render thread reports");
        Some((renderer, events, event))
    }

    #[test]
    fn snap_adds_the_staged_library_last() {
        let names = |paths: Vec<std::path::PathBuf>| paths.into_iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert_eq!(names(library_candidates(None)), ["libpoppler-glib.so.8", "libpoppler-glib.so"]);
        assert_eq!(names(library_candidates(Some(std::ffi::OsStr::new("")))), ["libpoppler-glib.so.8", "libpoppler-glib.so"]);
        let in_snap = names(library_candidates(Some(std::ffi::OsStr::new("/snap/lookout/42"))));
        assert_eq!(in_snap.len(), 3);
        assert_eq!(in_snap[2], format!("/snap/lookout/42/usr/lib/{}-linux-gnu/libpoppler-glib.so.8", std::env::consts::ARCH));
    }

    #[test]
    fn poppler_missing_library_is_none() {
        assert!(Poppler::load_from(&["libpoppler-glib-not-installed.so.0"]).is_none());
    }

    #[test]
    fn render_scale_fits_width_and_caps_size() {
        // A4 at 2x its point width.
        assert_eq!(render_scale(595.0, 842.0, 1190), Some((2.0, 1190, 1684)));
        // The width is clamped to the maximum.
        let (_, width, _) = render_scale(100.0, 100.0, 100_000).unwrap();
        assert_eq!(width, MAX_RENDER_WIDTH);
        // A very tall page shrinks so the height stays bounded.
        let (_, width, height) = render_scale(100.0, 100_000.0, 1000).unwrap();
        assert_eq!(height, MAX_RENDER_HEIGHT);
        assert!(width < 1000);
        // A zero or negative width still yields a 1 px wide bitmap.
        assert_eq!(render_scale(200.0, 100.0, 0).map(|(_, w, h)| (w, h)), Some((1, 1)));
        // Degenerate page sizes are refused.
        assert_eq!(render_scale(0.0, 100.0, 500), None);
        assert_eq!(render_scale(100.0, f64::NAN, 500), None);
        assert_eq!(render_scale(-1.0, 100.0, 500), None);
    }

    #[test]
    fn newest_request_per_page_comes_first() {
        let r = |index, width_px| RenderRequest { index, width_px };
        let pending = vec![r(0, 400), r(1, 400), r(0, 800), r(2, 800)];
        assert_eq!(newest_first_unique(pending), vec![r(2, 800), r(0, 800), r(1, 400)]);
    }

    #[test]
    fn pdf_fixture_renders_first_page() {
        let Some((renderer, events, opened)) = first_event(ONE_PAGE) else { return };
        match opened {
            PdfEvent::Opened { page_sizes } => assert_eq!(page_sizes, vec![(200.0, 100.0)]),
            other => panic!("expected Opened, got {other:?}"),
        }
        renderer.request(0, 400);
        let page = match events.recv_blocking().expect("a rendered page") {
            PdfEvent::Page(page) => page,
            other => panic!("expected Page, got {other:?}"),
        };
        assert_eq!((page.index, page.requested_width, page.width, page.height), (0, 400, 400, 200));
        // Native-endian ARGB32: on little-endian the bytes are B, G, R, A.
        let pixel = |x: usize, y: usize| page.data[y * page.stride + x * 4..][..4].to_vec();
        // Inside the 20..80 pt square, drawn black at 2x.
        assert_eq!(pixel(100, 100), vec![0, 0, 0, 255]);
        // Outside it: the white background.
        assert_eq!(pixel(5, 5), vec![255, 255, 255, 255]);
        assert_eq!(pixel(399, 199), vec![255, 255, 255, 255]);
        // Out-of-range pages are ignored rather than answered.
        renderer.request(7, 400);
        renderer.request(0, 200);
        match events.recv_blocking().expect("the in-range page") {
            PdfEvent::Page(page) => assert_eq!((page.index, page.width), (0, 200)),
            other => panic!("expected Page, got {other:?}"),
        }
    }

    #[test]
    fn encrypted_pdf_reports_encrypted() {
        let Some((_, events, event)) = first_event(ENCRYPTED) else { return };
        assert!(matches!(event, PdfEvent::Failed(PdfError::Encrypted)), "{event:?}");
        // The thread has ended: the channel closes.
        assert!(events.recv_blocking().is_err());
    }

    #[test]
    fn unreadable_bytes_report_invalid() {
        let Some((_, _, event)) = first_event(NOT_A_PDF) else { return };
        assert!(matches!(event, PdfEvent::Failed(PdfError::Invalid(_))), "{event:?}");
    }

    #[test]
    fn dropping_the_handles_ends_the_render_thread() {
        let Some((renderer, events, _opened)) = first_event(ONE_PAGE) else { return };
        drop(renderer);
        // With no request sender left, the thread leaves its loop and drops
        // the event sender.
        assert!(events.recv_blocking().is_err());
    }
}
