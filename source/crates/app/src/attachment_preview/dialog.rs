//! The attachment preview dialog (item 7.3.3).
//!
//! One window per preview, kept above whatever window the attachment was
//! clicked in (reading pane, popped-out message, conversation card). It is a
//! real window, not an `adw::Dialog` drawn inside its parent, and it is not
//! modal (GNOME attaches modal dialogs to their parent), so it moves on its
//! own and the main window stays usable behind it. It steps through the message's attachments with ◀ ▶ and shows each
//! one as an image, PDF pages, plain text, or - for anything it can't draw -
//! a status page offering Open and Save.
//!
//! The dialog never talks to an account itself. It asks for bytes through
//! [`PreviewCallbacks::fetch`] and is handed them back with
//! [`AttachmentPreview::deliver`] (or [`AttachmentPreview::fail`]); Open,
//! Open With… and Save go through the other callbacks with the bytes it
//! already holds, so they never fetch again.

/// Copyright (C) <2026>  <Gavin Graham & Contributors>
/// Software released under the GPL3 license
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::{Rc, Weak};

use adw::prelude::*;
use gtk::{gio, glib};
use lookout_core::text::human_size;
use lookout_core::BodyPart;

use super::kind::{preview_kind, PreviewCaps, PreviewKind};
use super::poppler::{open_pdf, PdfEvent, PdfRenderer, Poppler};

/// The most text shown; longer files are cut, and the cut is announced.
pub(crate) const TEXT_PREVIEW_CAP: usize = 1024 * 1024;

/// How many attachments' bytes the dialog keeps, so stepping back and forth
/// doesn't fetch again.
const BYTES_KEPT: usize = 3;

/// Pages within this many viewport heights of the visible area are rendered;
/// pages further away than [`PDF_DROP_DISTANCE`] give their bitmaps back.
const PDF_RENDER_DISTANCE: f64 = 1.0;
const PDF_DROP_DISTANCE: f64 = 3.0;
const PDF_PAGE_SPACING: i32 = 12;
const PDF_MARGIN: i32 = 12;
/// Used before the dialog is laid out (and in tests, which never are).
const PDF_FALLBACK_WIDTH: i32 = 760;
const PDF_FALLBACK_VIEWPORT: f64 = 800.0;

/// A file action on the current attachment: Open, Open With… or Save. Gets
/// the dialog's widget, for finding the window to parent or launch on.
pub(crate) type FileAction = Box<dyn Fn(&gtk::Widget, &BodyPart, Rc<[u8]>)>;

/// Asks for one part's bytes on behalf of a preview.
pub(crate) type FetchPart = Box<dyn Fn(&AttachmentPreview, &BodyPart)>;

/// What the dialog asks of its owner.
pub(crate) struct PreviewCallbacks {
    /// Fetch this part's bytes, then call [`AttachmentPreview::deliver`] or
    /// [`AttachmentPreview::fail`] on the preview passed in. (The first fetch
    /// goes out from inside [`AttachmentPreview::new`], before its caller
    /// holds a handle.)
    pub(crate) fetch: FetchPart,
    pub(crate) open: FileAction,
    pub(crate) open_with: FileAction,
    pub(crate) save: FileAction,
    /// The preview closed; a fetch still in flight for it is no longer
    /// wanted.
    pub(crate) closed: Box<dyn Fn(&AttachmentPreview)>,
}

/// The decoded text to show and whether it was cut at [`TEXT_PREVIEW_CAP`].
/// The cut lands on a character boundary.
pub(crate) fn text_for_preview(part: &BodyPart, bytes: &[u8]) -> (String, bool) {
    let truncated = bytes.len() > TEXT_PREVIEW_CAP;
    let slice = if truncated { &bytes[..TEXT_PREVIEW_CAP] } else { bytes };
    let mut text = lookout_mail::body::decode_text_attachment(part.charset.as_deref(), slice);
    if truncated {
        // A multi-byte character split by the cut decodes as a replacement.
        while text.ends_with('\u{fffd}') {
            text.pop();
        }
    }
    (text, truncated)
}

/// The window's and header's title for an attachment called `name`. It says
/// "Preview" first, so the window reads as a preview (not the file opened in
/// an app) in its header, the taskbar and the window switcher, and the word
/// stays visible when a long name is cut short.
pub(crate) fn preview_title(name: &str) -> String {
    format!("Preview \u{2014} {name}")
}

/// The header subtitle: size and type.
fn subtitle(part: &BodyPart) -> String {
    let content_type = part.content_type.trim();
    let content_type = if content_type.is_empty() { "application/octet-stream" } else { content_type };
    format!("{}  ·  {content_type}", human_size(part.size.into()))
}

/// A handle on one open preview. Cheap to clone; the window stays alive while
/// it is shown, whether or not a handle is kept.
#[derive(Clone)]
pub(crate) struct AttachmentPreview {
    inner: Rc<Inner>,
}

/// A handle that doesn't keep the window alive - what a pending fetch holds.
#[derive(Clone)]
pub(crate) struct WeakAttachmentPreview(Weak<Inner>);

impl WeakAttachmentPreview {
    pub(crate) fn upgrade(&self) -> Option<AttachmentPreview> {
        self.0.upgrade().map(|inner| AttachmentPreview { inner })
    }

    /// Whether both handles are the same preview.
    pub(crate) fn ptr_eq(&self, other: &WeakAttachmentPreview) -> bool {
        Weak::ptr_eq(&self.0, &other.0)
    }
}

struct Inner {
    window: adw::Window,
    title: adw::WindowTitle,
    actions: gio::SimpleActionGroup,
    stack: gtk::Stack,
    picture: gtk::Picture,
    text_view: gtk::TextView,
    text_note: gtk::Label,
    loading_label: gtk::Label,
    status: adw::StatusPage,
    status_buttons: gtk::Box,
    pdf: PdfView,
    items: Vec<BodyPart>,
    caps: PreviewCaps,
    current: Cell<usize>,
    /// Bumped on every navigation; async work for an older item is dropped.
    generation: Cell<u64>,
    bytes: RefCell<VecDeque<(String, Rc<[u8]>)>>,
    callbacks: PreviewCallbacks,
    /// Keeps the preview alive while it is presented; cleared when it closes.
    keep_alive: RefCell<Option<Rc<Inner>>>,
    /// The window presented over and its `unrealize`/`destroy` handlers: a
    /// parent destroyed under an open preview takes the preview window with
    /// it (`destroy-with-parent`) without a `close-request`, so the preview
    /// releases itself then too. `gtk_window_destroy` unrealizes at once
    /// (hiding doesn't), while `destroy` waits for the last reference, so
    /// both are watched.
    parent_window: RefCell<Option<(glib::WeakRef<gtk::Window>, Vec<glib::SignalHandlerId>)>>,
}

impl AttachmentPreview {
    /// A preview of `items` (the message's attachments, in strip order)
    /// opened on `items[start]`. The first fetch goes out at once.
    pub(crate) fn new(items: Vec<BodyPart>, start: usize, caps: PreviewCaps, callbacks: PreviewCallbacks) -> AttachmentPreview {
        assert!(!items.is_empty(), "a preview needs at least one attachment");
        let start = start.min(items.len() - 1);

        // A window of its own, not modal: GNOME's window manager attaches a
        // modal dialog to its parent, so dragging one moves the main window
        // too. Transient for the main window once presented, so it stays
        // above it, and destroyed with it.
        let window = adw::Window::builder().default_width(900).default_height(700).modal(false).destroy_with_parent(true).build();
        let title = adw::WindowTitle::new("", "");
        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&title));

        let previous = gtk::Button::from_icon_name("go-previous-symbolic");
        previous.set_action_name(Some("preview.previous"));
        previous.set_tooltip_text(Some("Previous attachment (←)"));
        let next = gtk::Button::from_icon_name("go-next-symbolic");
        next.set_action_name(Some("preview.next"));
        next.set_tooltip_text(Some("Next attachment (→)"));
        let nav = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        nav.add_css_class("linked");
        nav.append(&previous);
        nav.append(&next);
        nav.set_visible(items.len() > 1);
        header.pack_start(&nav);

        let more_menu = gio::Menu::new();
        more_menu.append(Some("Open With…"), Some("preview.open-with"));
        let more = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .menu_model(&more_menu)
            .tooltip_text("More actions")
            .build();
        let save = gtk::Button::from_icon_name("document-save-symbolic");
        save.set_action_name(Some("preview.save"));
        save.set_tooltip_text(Some("Save… (Ctrl+S)"));
        let open = gtk::Button::with_label("Open");
        open.set_action_name(Some("preview.open"));
        open.set_tooltip_text(Some("Open in the default app"));
        header.pack_end(&more);
        header.pack_end(&save);
        header.pack_end(&open);

        let stack = gtk::Stack::new();
        stack.set_transition_type(gtk::StackTransitionType::Crossfade);

        let spinner = gtk::Spinner::builder().spinning(true).width_request(32).height_request(32).build();
        // Says what the wait is for when it's more than a download (an
        // Office conversion); empty and hidden otherwise.
        let loading_label = gtk::Label::builder().visible(false).build();
        loading_label.add_css_class("dim-label");
        let loading = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();
        loading.append(&spinner);
        loading.append(&loading_label);
        stack.add_named(&loading, Some("loading"));

        let picture = gtk::Picture::builder().can_shrink(true).content_fit(gtk::ContentFit::ScaleDown).build();
        let image_scroller = gtk::ScrolledWindow::builder().child(&picture).build();
        stack.add_named(&image_scroller, Some("image"));

        let text_view = gtk::TextView::builder()
            .editable(false)
            .cursor_visible(false)
            .monospace(true)
            .wrap_mode(gtk::WrapMode::WordChar)
            .top_margin(12)
            .bottom_margin(12)
            .left_margin(12)
            .right_margin(12)
            .build();
        let text_note = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(12)
            .margin_end(12)
            .visible(false)
            .build();
        text_note.add_css_class("dim-label");
        let text_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        text_box.append(&text_note);
        text_box.append(&gtk::ScrolledWindow::builder().child(&text_view).vexpand(true).build());
        stack.add_named(&text_box, Some("text"));

        let pdf = PdfView::new();
        stack.add_named(&pdf.root, Some("pdf"));

        let status_open = gtk::Button::builder().label("Open").action_name("preview.open").build();
        status_open.add_css_class("pill");
        status_open.add_css_class("suggested-action");
        let status_save = gtk::Button::builder().label("Save…").action_name("preview.save").build();
        status_save.add_css_class("pill");
        let status_buttons = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        status_buttons.set_halign(gtk::Align::Center);
        status_buttons.append(&status_open);
        status_buttons.append(&status_save);
        let status = adw::StatusPage::builder().icon_name("mail-attachment-symbolic").child(&status_buttons).build();
        stack.add_named(&status, Some("status"));

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&stack));
        window.set_content(Some(&toolbar));

        let actions = gio::SimpleActionGroup::new();
        window.insert_action_group("preview", Some(&actions));

        // Escape closes it, as it closed the dialog it replaces.
        let shortcuts = gtk::ShortcutController::new();
        for (trigger, action) in [
            ("Left", "preview.previous"),
            ("Right", "preview.next"),
            ("<Control>s", "preview.save"),
            ("Escape", "window.close"),
        ] {
            shortcuts.add_shortcut(gtk::Shortcut::new(gtk::ShortcutTrigger::parse_string(trigger), Some(gtk::NamedAction::new(action))));
        }
        window.add_controller(shortcuts);

        let inner = Rc::new(Inner {
            window,
            title,
            actions,
            stack,
            picture,
            text_view,
            text_note,
            loading_label,
            status,
            status_buttons,
            pdf,
            items,
            caps,
            current: Cell::new(start),
            generation: Cell::new(0),
            bytes: RefCell::new(VecDeque::new()),
            callbacks,
            keep_alive: RefCell::new(None),
            parent_window: RefCell::new(None),
        });
        Inner::install_actions(&inner);
        PdfView::connect_scrolling(&inner);
        {
            let weak = Rc::downgrade(&inner);
            inner.window.connect_close_request(move |_| {
                if let Some(inner) = weak.upgrade() {
                    Inner::release(&inner);
                }
                glib::Propagation::Proceed
            });
        }
        Inner::show(&inner, start);
        AttachmentPreview { inner }
    }

    /// Presents the preview window above `parent`'s window and keeps it
    /// alive until it closes.
    pub(crate) fn present(&self, parent: &impl IsA<gtk::Widget>) {
        *self.inner.keep_alive.borrow_mut() = Some(self.inner.clone());
        if let Some(window) = parent.as_ref().root().and_downcast::<gtk::Window>() {
            self.inner.window.set_transient_for(Some(&window));
            let release = {
                let weak = Rc::downgrade(&self.inner);
                move |_: &gtk::Window| {
                    if let Some(inner) = weak.upgrade() {
                        Inner::release(&inner);
                    }
                }
            };
            let handlers = vec![window.connect_unrealize(release.clone()), window.connect_destroy(release)];
            if let Some((old, handlers)) = self.inner.parent_window.replace(Some((window.downgrade(), handlers))) {
                if let Some(old) = old.upgrade() {
                    handlers.into_iter().for_each(|h| old.disconnect(h));
                }
            }
        }
        self.inner.window.present();
    }

    pub(crate) fn downgrade(&self) -> WeakAttachmentPreview {
        WeakAttachmentPreview(Rc::downgrade(&self.inner))
    }

    #[cfg(test)]
    pub(crate) fn window(&self) -> &adw::Window {
        &self.inner.window
    }

    /// The attachment on screen.
    pub(crate) fn current_part(&self) -> &BodyPart {
        &self.inner.items[self.inner.current.get()]
    }

    /// The bytes for `part_number` arrived. Ignored unless it is the
    /// attachment on screen (an answer for one the user stepped past).
    pub(crate) fn deliver(&self, part_number: &str, bytes: Vec<u8>) {
        let inner = &self.inner;
        if self.current_part().part_number != part_number {
            return;
        }
        let bytes: Rc<[u8]> = bytes.into();
        {
            let mut kept = inner.bytes.borrow_mut();
            kept.retain(|(number, _)| number != part_number);
            kept.push_back((part_number.to_string(), bytes.clone()));
            while kept.len() > BYTES_KEPT {
                kept.pop_front();
            }
        }
        Inner::render(inner, bytes);
    }

    /// Fetching `part_number` failed with `message`. Ignored unless it is
    /// the attachment on screen.
    pub(crate) fn fail(&self, part_number: &str, message: &str) {
        if self.current_part().part_number != part_number {
            return;
        }
        self.inner.show_status("Couldn't load the attachment", message, false);
    }

    /// The content page on show: `loading`, `image`, `text`, `pdf` or
    /// `status`.
    #[cfg(test)]
    pub(crate) fn visible_page(&self) -> Option<glib::GString> {
        self.inner.stack.visible_child_name()
    }

    /// The text page's contents.
    #[cfg(test)]
    pub(crate) fn shown_text(&self) -> String {
        let buffer = self.inner.text_view.buffer();
        buffer.text(&buffer.start_iter(), &buffer.end_iter(), false).to_string()
    }

    /// The status page's title.
    #[cfg(test)]
    pub(crate) fn status_title(&self) -> glib::GString {
        self.inner.status.title()
    }
}

/// What one of the dialog's actions does.
type ActionRun = Box<dyn Fn(&Rc<Inner>)>;

impl Inner {
    /// The preview is done - closed, or its window destroyed: drop the
    /// document and pictures, tell the owner, and let go of the self
    /// reference that kept it alive while shown. Runs once per presentation.
    fn release(inner: &Rc<Inner>) {
        if inner.keep_alive.borrow().is_none() {
            return;
        }
        inner.generation.set(inner.generation.get() + 1);
        inner.pdf.clear();
        inner.picture.set_paintable(None::<&gtk::gdk::Paintable>);
        if let Some((window, handlers)) = inner.parent_window.take() {
            if let Some(window) = window.upgrade() {
                handlers.into_iter().for_each(|h| window.disconnect(h));
            }
        }
        (inner.callbacks.closed)(&AttachmentPreview { inner: inner.clone() });
        inner.keep_alive.borrow_mut().take();
    }

    fn install_actions(inner: &Rc<Inner>) {
        let add = |name: &str, run: ActionRun| {
            let action = gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(inner);
            action.connect_activate(move |_, _| {
                if let Some(inner) = weak.upgrade() {
                    run(&inner);
                }
            });
            inner.actions.add_action(&action);
        };
        add(
            "previous",
            Box::new(|inner| {
                let current = inner.current.get();
                if current > 0 {
                    Inner::show(inner, current - 1);
                }
            }),
        );
        add(
            "next",
            Box::new(|inner| {
                let current = inner.current.get();
                if current + 1 < inner.items.len() {
                    Inner::show(inner, current + 1);
                }
            }),
        );
        add(
            "open",
            Box::new(|inner| inner.with_bytes(|inner, part, bytes| (inner.callbacks.open)(inner.window.upcast_ref(), part, bytes))),
        );
        add(
            "open-with",
            Box::new(|inner| inner.with_bytes(|inner, part, bytes| (inner.callbacks.open_with)(inner.window.upcast_ref(), part, bytes))),
        );
        add(
            "save",
            Box::new(|inner| inner.with_bytes(|inner, part, bytes| (inner.callbacks.save)(inner.window.upcast_ref(), part, bytes))),
        );
    }

    fn set_enabled(&self, name: &str, enabled: bool) {
        if let Some(action) = self.actions.lookup_action(name).and_downcast::<gio::SimpleAction>() {
            action.set_enabled(enabled);
        }
    }

    fn current_part(&self) -> &BodyPart {
        &self.items[self.current.get()]
    }

    fn kept_bytes(&self, part_number: &str) -> Option<Rc<[u8]>> {
        self.bytes.borrow().iter().find(|(number, _)| number == part_number).map(|(_, bytes)| bytes.clone())
    }

    /// Runs `f` with the current attachment and its bytes, when they have
    /// arrived.
    fn with_bytes(&self, f: impl FnOnce(&Inner, &BodyPart, Rc<[u8]>)) {
        let part = self.current_part();
        if let Some(bytes) = self.kept_bytes(&part.part_number) {
            f(self, part, bytes);
        }
    }

    /// Switches to `items[index]`: header, navigation, then its bytes - kept
    /// ones at once, otherwise a fetch behind the spinner.
    fn show(inner: &Rc<Inner>, index: usize) {
        inner.current.set(index);
        inner.generation.set(inner.generation.get() + 1);
        inner.pdf.clear();
        inner.picture.set_paintable(None::<&gtk::gdk::Paintable>);
        inner.text_view.buffer().set_text("");
        inner.loading_label.set_visible(false);

        let part = inner.current_part().clone();
        let name = crate::window::attachment_display_name(&part);
        let title = preview_title(&name);
        inner.title.set_title(&title);
        inner.title.set_subtitle(&subtitle(&part));
        inner.window.set_title(Some(&title));
        inner.set_enabled("previous", index > 0);
        inner.set_enabled("next", index + 1 < inner.items.len());

        match inner.kept_bytes(&part.part_number) {
            Some(bytes) => Inner::render(inner, bytes),
            None => {
                for name in ["open", "open-with", "save"] {
                    inner.set_enabled(name, false);
                }
                inner.stack.set_visible_child_name("loading");
                (inner.callbacks.fetch)(&AttachmentPreview { inner: inner.clone() }, &part);
            }
        }
    }

    /// Shows the current attachment's `bytes` the way its kind calls for.
    fn render(inner: &Rc<Inner>, bytes: Rc<[u8]>) {
        for name in ["open", "open-with", "save"] {
            inner.set_enabled(name, true);
        }
        let part = inner.current_part().clone();
        match preview_kind(&part, inner.caps) {
            Some(PreviewKind::Image) => Inner::render_image(inner, bytes),
            Some(PreviewKind::Text) => {
                let (text, truncated) = text_for_preview(&part, &bytes);
                inner.text_view.buffer().set_text(&text);
                inner.text_note.set_visible(truncated);
                if truncated {
                    inner.text_note.set_label(&format!(
                        "Showing the first {} of {}. Open or save the file to see all of it.",
                        human_size(TEXT_PREVIEW_CAP as u64),
                        human_size(bytes.len() as u64)
                    ));
                }
                inner.stack.set_visible_child_name("text");
            }
            Some(PreviewKind::Pdf) => match Poppler::get() {
                Some(poppler) => PdfView::load(inner, poppler, &bytes),
                None => inner.show_unsupported(),
            },
            Some(PreviewKind::Office) => match (super::office::office_program(), Poppler::get()) {
                (Some(program), Some(poppler)) => Inner::render_office(inner, program, poppler, bytes),
                _ => inner.show_unsupported(),
            },
            None => inner.show_unsupported(),
        }
    }

    /// Converts an Office document with LibreOffice (7.3.6), then shows it
    /// on the PDF page.
    fn render_office(inner: &Rc<Inner>, program: &'static std::path::Path, poppler: &'static Poppler, bytes: Rc<[u8]>) {
        inner.loading_label.set_label("Converting with LibreOffice…");
        inner.loading_label.set_visible(true);
        inner.stack.set_visible_child_name("loading");
        let generation = inner.generation.get();
        let weak = Rc::downgrade(inner);
        let part = inner.current_part().clone();
        glib::spawn_future_local(async move {
            let converted = super::office::Converter::for_program(program).convert_to_pdf(&part, &bytes).await;
            let Some(inner) = weak.upgrade() else { return };
            if inner.generation.get() != generation {
                return;
            }
            match converted {
                Ok(pdf) => PdfView::load(&inner, poppler, &pdf),
                Err(message) => {
                    inner.loading_label.set_visible(false);
                    inner.show_status("This document can't be shown", &message, true);
                }
            }
        });
    }

    fn render_image(inner: &Rc<Inner>, bytes: Rc<[u8]>) {
        inner.stack.set_visible_child_name("loading");
        let generation = inner.generation.get();
        let weak = Rc::downgrade(inner);
        let max = crate::background_image::display_target();
        let owned = bytes.to_vec();
        glib::spawn_future_local(async move {
            let decoded = gio::spawn_blocking(move || crate::background_image::decode_image_to_fit(&owned, max)).await;
            let Some(inner) = weak.upgrade() else { return };
            if inner.generation.get() != generation {
                return;
            }
            match decoded {
                Ok(Ok(image)) => {
                    inner.picture.set_paintable(Some(&image.into_texture()));
                    inner.stack.set_visible_child_name("image");
                }
                Ok(Err(e)) => inner.show_status("This image can't be shown", &e.to_string(), true),
                Err(_) => inner.show_status("This image can't be shown", "", true),
            }
        });
    }

    fn show_unsupported(&self) {
        self.show_status("No preview available", "Open the file in another app, or save it.", true);
    }

    /// The status page, with Open and Save when there are bytes to act on.
    fn show_status(&self, title: &str, description: &str, with_actions: bool) {
        self.status.set_title(title);
        self.status.set_description((!description.is_empty()).then_some(description));
        self.status_buttons.set_visible(with_actions);
        self.stack.set_visible_child_name("status");
    }
}

/// The PDF page: a column of page pictures, rendered near the viewport and
/// released far from it, with a "Page x of N" indicator.
struct PdfView {
    root: gtk::Overlay,
    scroller: gtk::ScrolledWindow,
    pages: gtk::Box,
    page_label: gtk::Label,
    state: RefCell<PdfState>,
}

#[derive(Default)]
struct PdfState {
    renderer: Option<PdfRenderer>,
    /// Page sizes in points.
    sizes: Vec<(f64, f64)>,
    pictures: Vec<gtk::Picture>,
    /// The on-screen page width the pictures are sized for.
    width: i32,
    /// Per page: the bitmap width last asked for, and the one on screen.
    requested: Vec<Option<i32>>,
    shown: Vec<Option<i32>>,
}

impl PdfView {
    fn new() -> PdfView {
        let pages = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(PDF_PAGE_SPACING)
            .margin_top(PDF_MARGIN)
            .margin_bottom(PDF_MARGIN)
            .halign(gtk::Align::Center)
            .build();
        let scroller = gtk::ScrolledWindow::builder().child(&pages).hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).build();
        let page_label = gtk::Label::builder().halign(gtk::Align::Center).valign(gtk::Align::End).margin_bottom(12).build();
        page_label.add_css_class("osd");
        page_label.add_css_class("toolbar");
        let root = gtk::Overlay::new();
        root.set_child(Some(&scroller));
        root.add_overlay(&page_label);
        PdfView {
            root,
            scroller,
            pages,
            page_label,
            state: RefCell::new(PdfState::default()),
        }
    }

    /// Re-checks which pages to render as the user scrolls or resizes.
    fn connect_scrolling(inner: &Rc<Inner>) {
        let vadjustment = inner.pdf.scroller.vadjustment();
        for signal in ["value-changed", "changed"] {
            let weak = Rc::downgrade(inner);
            vadjustment.connect_local(signal, false, move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.pdf.relayout();
                    inner.pdf.refresh();
                }
                None
            });
        }
    }

    /// Drops the document: its render thread ends with the handle.
    fn clear(&self) {
        let pictures = std::mem::take(&mut *self.state.borrow_mut()).pictures;
        for picture in pictures {
            self.pages.remove(&picture);
        }
        self.page_label.set_label("");
    }

    fn load(inner: &Rc<Inner>, poppler: &'static Poppler, bytes: &[u8]) {
        inner.pdf.clear();
        inner.stack.set_visible_child_name("loading");
        let (renderer, events) = open_pdf(poppler, glib::Bytes::from(bytes));
        inner.pdf.state.borrow_mut().renderer = Some(renderer);
        let generation = inner.generation.get();
        let weak = Rc::downgrade(inner);
        glib::spawn_future_local(async move {
            let mut opened = false;
            while let Ok(event) = events.recv().await {
                let Some(inner) = weak.upgrade() else { return };
                if inner.generation.get() != generation {
                    return;
                }
                match event {
                    PdfEvent::Opened { page_sizes } => {
                        opened = true;
                        inner.loading_label.set_visible(false);
                        inner.pdf.set_pages(page_sizes);
                        inner.stack.set_visible_child_name("pdf");
                        inner.pdf.refresh();
                    }
                    PdfEvent::Failed(error) => {
                        inner.show_status(&error.to_string(), "Open the file in another app, or save it.", true);
                        return;
                    }
                    PdfEvent::Page(page) => inner.pdf.show_page(page),
                }
            }
            // The thread ended without a word: it couldn't start.
            if let Some(inner) = weak.upgrade() {
                if !opened && inner.generation.get() == generation {
                    inner.show_status("This PDF can't be shown", "", true);
                }
            }
        });
    }

    fn set_pages(&self, sizes: Vec<(f64, f64)>) {
        let pictures: Vec<gtk::Picture> = sizes
            .iter()
            .map(|_| {
                let picture = gtk::Picture::builder().can_shrink(true).content_fit(gtk::ContentFit::Fill).build();
                picture.add_css_class("card");
                self.pages.append(&picture);
                picture
            })
            .collect();
        {
            let mut state = self.state.borrow_mut();
            state.requested = vec![None; sizes.len()];
            state.shown = vec![None; sizes.len()];
            state.sizes = sizes;
            state.pictures = pictures;
            state.width = 0;
        }
        self.relayout();
    }

    /// Sizes every page to the viewport's width (fit width).
    fn relayout(&self) {
        let allocated = self.scroller.width();
        let width = if allocated > 0 {
            (allocated - 2 * PDF_MARGIN).clamp(200, 1400)
        } else {
            PDF_FALLBACK_WIDTH
        };
        let mut state = self.state.borrow_mut();
        if state.width == width || state.pictures.is_empty() {
            return;
        }
        state.width = width;
        for (picture, (page_width, page_height)) in state.pictures.iter().zip(&state.sizes) {
            let height = if *page_width > 0.0 {
                (f64::from(width) * page_height / page_width).round() as i32
            } else {
                width
            };
            picture.set_size_request(width, height.max(1));
        }
    }

    /// Asks for the pages near the viewport, releases far ones, and updates
    /// the page indicator.
    fn refresh(&self) {
        let vadjustment = self.scroller.vadjustment();
        let viewport = if vadjustment.page_size() > 0.0 {
            vadjustment.page_size()
        } else {
            PDF_FALLBACK_VIEWPORT
        };
        let top = vadjustment.value();
        let mut state = self.state.borrow_mut();
        let Some(renderer) = state.renderer.clone() else { return };
        let bitmap_width = state.width * self.scroller.scale_factor().max(1);
        let page_count = state.pictures.len();
        let mut y = f64::from(PDF_MARGIN);
        let mut current = 0;
        for index in 0..page_count {
            let (_, height) = state.pictures[index].size_request();
            let (start, end) = (y, y + f64::from(height));
            y = end + f64::from(PDF_PAGE_SPACING);
            if start <= top + viewport / 2.0 {
                current = index;
            }
            let near = end >= top - PDF_RENDER_DISTANCE * viewport && start <= top + (1.0 + PDF_RENDER_DISTANCE) * viewport;
            let far = end < top - PDF_DROP_DISTANCE * viewport || start > top + (1.0 + PDF_DROP_DISTANCE) * viewport;
            if near {
                if state.requested[index] != Some(bitmap_width) {
                    state.requested[index] = Some(bitmap_width);
                    renderer.request(index, bitmap_width);
                }
            } else if far && (state.shown[index].is_some() || state.requested[index].is_some()) {
                state.pictures[index].set_paintable(None::<&gtk::gdk::Paintable>);
                state.shown[index] = None;
                state.requested[index] = None;
            }
        }
        if page_count > 0 {
            self.page_label.set_label(&format!("Page {} of {page_count}", current + 1));
        }
    }

    /// A rendered page arrived: shown if it is still the one wanted.
    fn show_page(&self, page: super::poppler::RenderedPage) {
        let mut state = self.state.borrow_mut();
        let index = page.index;
        if state.requested.get(index).copied().flatten() != Some(page.requested_width) {
            return;
        }
        state.shown[index] = Some(page.requested_width);
        let picture = state.pictures[index].clone();
        drop(state);
        picture.set_paintable(Some(&page.into_texture()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(number: &str, content_type: &str, filename: &str) -> BodyPart {
        BodyPart {
            part_number: number.to_string(),
            content_type: content_type.to_string(),
            charset: None,
            transfer_encoding: None,
            filename: Some(filename.to_string()),
            cid: None,
            size: 2048,
            is_attachment: true,
        }
    }

    /// What the callbacks saw.
    #[derive(Default)]
    struct Calls {
        fetched: Vec<String>,
        saved: Vec<(String, Vec<u8>)>,
        opened: Vec<String>,
        closed: usize,
    }

    fn callbacks(calls: &Rc<RefCell<Calls>>) -> PreviewCallbacks {
        let fetch = calls.clone();
        let open = calls.clone();
        let save = calls.clone();
        let closed = calls.clone();
        PreviewCallbacks {
            fetch: Box::new(move |_, part| fetch.borrow_mut().fetched.push(part.part_number.clone())),
            open: Box::new(move |_, part, _| open.borrow_mut().opened.push(part.part_number.clone())),
            open_with: Box::new(|_, _, _| {}),
            save: Box::new(move |_, part, bytes| save.borrow_mut().saved.push((part.part_number.clone(), bytes.to_vec()))),
            closed: Box::new(move |_| closed.borrow_mut().closed += 1),
        }
    }

    fn activate(preview: &AttachmentPreview, name: &str) {
        preview.inner.actions.activate_action(name, None);
    }

    fn enabled(preview: &AttachmentPreview, name: &str) -> bool {
        preview.inner.actions.is_action_enabled(name)
    }

    /// Runs the main context until `done` or a few seconds pass.
    fn wait_for(done: impl Fn() -> bool) -> bool {
        let context = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !done() {
            if std::time::Instant::now() > deadline {
                return false;
            }
            context.iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        true
    }

    #[test]
    fn text_for_preview_caps_and_announces_the_cut() {
        let p = part("2", "text/plain", "notes.txt");
        assert_eq!(text_for_preview(&p, b"short"), ("short".to_string(), false));
        // `é` straddling the cap: the half character is dropped, not shown
        // as a replacement.
        let mut long = vec![b'a'; TEXT_PREVIEW_CAP - 1];
        long.extend_from_slice("é and more".as_bytes());
        let (text, truncated) = text_for_preview(&p, &long);
        assert!(truncated);
        assert_eq!(text.len(), TEXT_PREVIEW_CAP - 1);
        assert!(!text.ends_with('\u{fffd}'));
    }

    #[test]
    fn preview_fetches_then_shows_text() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let calls = Rc::new(RefCell::new(Calls::default()));
        let preview = AttachmentPreview::new(vec![part("2", "text/plain", "notes.txt")], 0, PreviewCaps::default(), callbacks(&calls));
        assert_eq!(calls.borrow().fetched, vec!["2".to_string()]);
        assert_eq!(preview.visible_page().as_deref(), Some("loading"));
        assert!(!enabled(&preview, "save"), "nothing to save before the bytes arrive");
        preview.deliver("2", b"hello, preview".to_vec());
        assert_eq!(preview.visible_page().as_deref(), Some("text"));
        let buffer = preview.inner.text_view.buffer();
        assert_eq!(buffer.text(&buffer.start_iter(), &buffer.end_iter(), false), "hello, preview");
        assert!(!preview.inner.text_note.get_visible());
        // Save uses the bytes the dialog already has.
        activate(&preview, "save");
        assert_eq!(calls.borrow().saved, vec![("2".to_string(), b"hello, preview".to_vec())]);
        assert_eq!(calls.borrow().fetched.len(), 1);
    }

    #[test]
    fn preview_decodes_an_image() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let pixbuf = gtk::gdk_pixbuf::Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, false, 8, 64, 32).expect("pixbuf");
        pixbuf.fill(0xe01b24ff);
        let png = pixbuf.save_to_bufferv("png", &[]).expect("png");
        let calls = Rc::new(RefCell::new(Calls::default()));
        let preview = AttachmentPreview::new(vec![part("3", "image/png", "photo.png")], 0, PreviewCaps::default(), callbacks(&calls));
        preview.deliver("3", png);
        assert!(wait_for(|| preview.visible_page().as_deref() == Some("image")), "the image page appears");
        let paintable = preview.inner.picture.paintable().expect("a texture");
        assert_eq!((paintable.intrinsic_width(), paintable.intrinsic_height()), (64, 32));
    }

    #[test]
    fn preview_offers_open_and_save_for_what_it_cannot_draw() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let calls = Rc::new(RefCell::new(Calls::default()));
        let preview = AttachmentPreview::new(vec![part("4", "application/zip", "bundle.zip")], 0, PreviewCaps::default(), callbacks(&calls));
        preview.deliver("4", b"PK\x03\x04".to_vec());
        assert_eq!(preview.visible_page().as_deref(), Some("status"));
        assert!(preview.inner.status_buttons.get_visible());
        activate(&preview, "open");
        assert_eq!(calls.borrow().opened, vec!["4".to_string()]);
        // A broken image lands on the same page.
        let preview = AttachmentPreview::new(vec![part("5", "image/png", "broken.png")], 0, PreviewCaps::default(), callbacks(&calls));
        preview.deliver("5", b"not a png".to_vec());
        assert!(wait_for(|| preview.visible_page().as_deref() == Some("status")));
        // A failed fetch has nothing to act on.
        let preview = AttachmentPreview::new(vec![part("6", "text/plain", "gone.txt")], 0, PreviewCaps::default(), callbacks(&calls));
        preview.fail("6", "The server said no");
        assert_eq!(preview.visible_page().as_deref(), Some("status"));
        assert!(!preview.inner.status_buttons.get_visible());
        assert!(!enabled(&preview, "open"));
    }

    #[test]
    fn preview_steps_between_attachments_and_keeps_their_bytes() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let calls = Rc::new(RefCell::new(Calls::default()));
        let items = vec![part("2", "text/plain", "a.txt"), part("3", "text/plain", "b.txt")];
        let preview = AttachmentPreview::new(items, 0, PreviewCaps::default(), callbacks(&calls));
        assert!(!enabled(&preview, "previous"));
        assert!(enabled(&preview, "next"));
        preview.deliver("2", b"first".to_vec());
        activate(&preview, "next");
        assert_eq!(preview.current_part().part_number, "3");
        assert_eq!(calls.borrow().fetched, vec!["2".to_string(), "3".to_string()]);
        assert!(enabled(&preview, "previous"));
        assert!(!enabled(&preview, "next"));
        // A late answer for the attachment stepped past is ignored.
        preview.deliver("2", b"stale".to_vec());
        assert_eq!(preview.visible_page().as_deref(), Some("loading"));
        preview.deliver("3", b"second".to_vec());
        assert_eq!(preview.visible_page().as_deref(), Some("text"));
        // Back to the first: shown from the kept bytes, no new fetch.
        activate(&preview, "previous");
        assert_eq!(calls.borrow().fetched.len(), 2);
        let buffer = preview.inner.text_view.buffer();
        assert_eq!(buffer.text(&buffer.start_iter(), &buffer.end_iter(), false), "first");
        assert_eq!(preview.inner.title.title(), "Preview \u{2014} a.txt", "the header says it's a preview");
        assert_eq!(preview.window().title().as_deref(), Some("Preview \u{2014} a.txt"), "so does the window title");
    }

    #[test]
    fn preview_renders_pdf_pages() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        if Poppler::get().is_none() {
            eprintln!("skipped: poppler-glib is not installed");
            return;
        }
        let pdf = include_bytes!("../../../../test-fixtures/attachments/one-page.pdf");
        let calls = Rc::new(RefCell::new(Calls::default()));
        let caps = PreviewCaps { pdf: true, office: false };
        let preview = AttachmentPreview::new(vec![part("2", "application/pdf", "doc.pdf")], 0, caps, callbacks(&calls));
        preview.deliver("2", pdf.to_vec());
        assert!(wait_for(|| preview.visible_page().as_deref() == Some("pdf")), "the PDF page appears");
        let picture = preview.inner.pdf.state.borrow().pictures[0].clone();
        assert!(wait_for(|| picture.paintable().is_some()), "the first page renders");
        // 200 x 100 pt laid out at the fallback width, keeping its shape.
        assert_eq!(picture.size_request(), (PDF_FALLBACK_WIDTH, PDF_FALLBACK_WIDTH / 2));
        assert_eq!(preview.inner.pdf.page_label.label(), "Page 1 of 1");
        // An encrypted PDF says so.
        let encrypted = include_bytes!("../../../../test-fixtures/attachments/encrypted.pdf");
        let preview = AttachmentPreview::new(vec![part("3", "application/pdf", "locked.pdf")], 0, caps, callbacks(&calls));
        preview.deliver("3", encrypted.to_vec());
        assert!(wait_for(|| preview.visible_page().as_deref() == Some("status")));
        assert_eq!(preview.inner.status.title(), "This PDF is password-protected");
    }

    /// A window destroyed under an open preview releases it, even though the
    /// preview window, destroyed with its parent, never gets a
    /// `close-request`.
    #[test]
    fn destroying_the_window_releases_the_preview() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        use crate::gtk_test::weak;
        let calls = Rc::new(RefCell::new(Calls::default()));
        let window = adw::Window::new();
        window.present();
        let preview = AttachmentPreview::new(vec![part("2", "text/plain", "a.txt")], 0, PreviewCaps::default(), callbacks(&calls));
        preview.present(&window);
        let watched = [("window", weak(&preview.inner.window)), ("text view", weak(&preview.inner.text_view))];
        let weak_preview = preview.downgrade();
        drop(preview);
        window.destroy();
        assert!(weak_preview.upgrade().is_none(), "the preview lets go with its window");
        assert_eq!(calls.borrow().closed, 1, "the owner forgets its fetch");
        // The preview was never closed, so it goes with its parent.
        drop(window);
        crate::gtk_test::assert_freed(&watched);
    }

    #[test]
    fn closed_preview_window_is_freed() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        use crate::gtk_test::weak;
        let calls = Rc::new(RefCell::new(Calls::default()));
        let window = adw::Window::new();
        let preview = AttachmentPreview::new(vec![part("2", "text/plain", "a.txt")], 0, PreviewCaps::default(), callbacks(&calls));
        preview.deliver("2", b"text".to_vec());
        preview.present(&window);
        let watched = [
            ("window", weak(&preview.inner.window)),
            ("text view", weak(&preview.inner.text_view)),
            ("picture", weak(&preview.inner.picture)),
        ];
        // Presented, it outlives the caller's handle...
        let weak_preview = preview.downgrade();
        drop(preview);
        assert!(weak_preview.upgrade().is_some(), "an open preview stays alive");
        // ...until it closes.
        weak_preview.upgrade().unwrap().window().close();
        assert_eq!(calls.borrow().closed, 1);
        assert!(weak_preview.upgrade().is_none(), "a closed preview lets go");
        window.destroy();
        crate::gtk_test::assert_freed(&watched);
    }

    /// The preview is a window of its own: a separate toplevel above the
    /// window it was opened from, and not modal, so moving it doesn't move
    /// the main window (an `adw::Dialog` is drawn inside its parent, and
    /// GNOME attaches modal dialogs to theirs). Escape's `window.close`
    /// closes and frees it.
    #[test]
    fn preview_is_a_movable_window_of_its_own() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        use crate::gtk_test::weak;
        let calls = Rc::new(RefCell::new(Calls::default()));
        let parent = adw::Window::new();
        parent.present();
        let preview = AttachmentPreview::new(vec![part("2", "text/plain", "a.txt")], 0, PreviewCaps::default(), callbacks(&calls));
        preview.deliver("2", b"text".to_vec());
        preview.present(&parent);
        let window = preview.window().clone();
        assert!(gtk::Window::list_toplevels().contains(window.upcast_ref::<gtk::Widget>()), "a toplevel of its own");
        assert_ne!(window.upcast_ref::<gtk::Window>(), parent.upcast_ref::<gtk::Window>());
        assert_eq!(
            window.transient_for().as_ref(),
            Some(parent.upcast_ref::<gtk::Window>()),
            "kept above the window it opened from"
        );
        assert!(!window.is_modal(), "a modal window would move with its parent");
        let watched = [("window", weak(&window)), ("text view", weak(&preview.inner.text_view))];
        let weak_preview = preview.downgrade();
        drop(preview);

        window.activate_action("window.close", None).expect("Escape's action");
        assert_eq!(calls.borrow().closed, 1, "closing releases the preview");
        assert!(weak_preview.upgrade().is_none());
        drop(window);
        crate::gtk_test::assert_freed(&watched);
        parent.destroy();
    }
}
