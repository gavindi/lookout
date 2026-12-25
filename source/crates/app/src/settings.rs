//! GSettings-backed persistence for the app's scalar preferences.
//!
//! The Phase 5 goal is that every user preference survives restarts. The
//! scalars (layout toggles, sort key/direction, favorites, the Mail-section
//! switches, and the session-memory keys migrated from `last_view.rs` /
//! `background_image.rs`) live in a `gio::Settings` object for the
//! `io.github.gavindi.Lookout` schema. That schema is found either in the
//! `$OUT_DIR` bundle `build.rs` compiles (dev builds - the bundle always
//! matches the freshly-built binary, unlike a system install, which can
//! shadow it with a stale copy) or, for a packaged install (which has no
//! `$OUT_DIR` at runtime), system-installed in
//! `/usr/share/glib-2.0/schemas`.
//!
//! When neither is available - or in tests - [`resolve`] falls back to a
//! process-local in-memory map seeded with the schema's defaults, which is
//! exactly the session-only behaviour the app had before this module existed.
//! Nothing here ever fails hard, matching the best-effort philosophy of the
//! other config modules. The store is created once in `build_window` (GTK is
//! single-threaded, so a plain `Rc` held by `UiState` and the widgets'
//! closures is all the sharing that's needed).

/// Copyright (C) <2026>  <Gavin Graham & Contributors>
/// Software released under the GPL3 license
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gtk::gio;
use gtk::gio::prelude::{SettingsExt, SettingsExtManual};

/// The GSettings schema id - deliberately the application id, so a packaged
/// install and the dev-mode bundle resolve to the same settings.
pub const SCHEMA_ID: &str = "io.github.gavindi.Lookout";

pub const ANIMATE_TRANSITIONS: &str = "animate-transitions";
pub const START_AT_LOGIN: &str = "start-at-login";
pub const CLOSE_TO_BACKGROUND: &str = "close-to-background";
/// Config → Appearance → "Background wallpaper": whether the window shows a
/// wallpaper (bundled artwork or a user-picked image) behind the app
/// content at all. Off disables the image picker, dimming slider and
/// restore-default row below it too - none of them mean anything without a
/// wallpaper to apply to.
pub const BACKGROUND_WALLPAPER_ENABLED: &str = "background-wallpaper-enabled";
pub const WINDOW_BACKGROUND_PATH: &str = "window-background-path";
pub const BACKGROUND_BRIGHTNESS: &str = "background-brightness";
pub const THEME_ID: &str = "theme-id";
/// Whether the one-time move off an unchosen `flat-dark` has run (see
/// `theme::migrate_saved_theme`).
pub const THEME_SYSTEM_MIGRATED: &str = "theme-system-migrated";
pub const ACCENT_COLOR: &str = "accent-color";
/// How the command ribbon lays its actions out: one of the two
/// `ribbon::RibbonMode` codes ("simplified" default, "classic").
pub const RIBBON_STYLE: &str = "ribbon-style";
/// Whether the command ribbon is collapsed to its tab strip (Ctrl+F1).
pub const RIBBON_COLLAPSED: &str = "ribbon-collapsed";
/// Which icon pack is in force: one of the two `icon_style::IconStyle` codes
/// ("gnome" default, "fluent"). The View ribbon's Icons menu and Config →
/// Appearance's "Icon style" row both write it.
pub const ICON_STYLE: &str = "icon-style";
pub const LAYOUT_FOLDER_PANE: &str = "layout-folder-pane";
pub const LAYOUT_READING_PANE: &str = "layout-reading-pane";
/// Where the reading pane sits: one of [`READING_PANE_POSITIONS`] ("right"
/// default, "bottom"). Visibility stays the separate [`LAYOUT_READING_PANE`]
/// boolean, so "off" is that boolean being false, never a value here.
pub const LAYOUT_READING_PANE_POSITION: &str = "layout-reading-pane-position";
pub const LAYOUT_CALENDAR_OVERVIEW: &str = "layout-calendar-overview";
/// How many lines of body preview each message-list row shows, 0-3 (see
/// [`preview_lines`]); 1 is the default, matching Outlook.
pub const LAYOUT_PREVIEW_LINES: &str = "layout-message-preview-lines";
/// Density (row spacing) in the folder and message list panes (UX-83): one
/// of [`SPACINGS`] ("medium" default, Outlook's Full/Medium/Compact shown via
/// [`SPACING_LABELS`]). Drives the `spacing-*` CSS class on both panes via
/// [`spacing_class`].
pub const LAYOUT_SPACING: &str = "layout-vertical-spacing";
pub const PANE_FOLDER_WIDTH_PCT: &str = "pane-folder-width-percent";
pub const PANE_MESSAGE_LIST_WIDTH_PCT: &str = "pane-message-list-width-percent";
/// The message list pane's height, as a percentage of the window height, when
/// the reading pane is at the bottom (the pane is vertical then). Never set
/// (-1) means the pane is left at its built-in default.
pub const PANE_MESSAGE_LIST_HEIGHT_PCT: &str = "pane-message-list-height-percent";
pub const PANE_CALENDAR_SIDEBAR_WIDTH_PCT: &str = "pane-calendar-sidebar-width-percent";
pub const PANE_CONTACTS_SIDEBAR_WIDTH_PCT: &str = "pane-contacts-sidebar-width-percent";
/// The People screen's details pane (UX-65) width, as a percentage of the
/// window width; the inner divider of the three-pane People layout.
pub const PANE_CONTACTS_DETAILS_WIDTH_PCT: &str = "pane-contacts-details-width-percent";
pub const PANE_CONFIG_SIDEBAR_WIDTH_PCT: &str = "pane-config-sidebar-width-percent";
pub const PANE_MAIL_OVERVIEW_WIDTH_PCT: &str = "pane-mail-overview-width-percent";
/// Main window's last non-maximized width/height in pixels, and whether it
/// was maximized. Restored once at window construction; width/height are
/// only saved while un-maximized, since a maximized size isn't the size to
/// restore to.
pub const WINDOW_WIDTH: &str = "window-width";
pub const WINDOW_HEIGHT: &str = "window-height";
pub const WINDOW_MAXIMIZED: &str = "window-maximized";
pub const SORT_KEY: &str = "sort-key";
pub const SORT_DESCENDING: &str = "sort-descending";
pub const MAIL_FAVORITES: &str = "mail-favorites";
/// Set the first time a favourite is moved up or down (the folder pane's
/// "⋯" menu): from then on the Favorites section follows `mail-favorites`'
/// stored order instead of sorting alphabetically.
pub const MAIL_FAVORITES_CUSTOM_ORDER: &str = "mail-favorites-custom-order";
/// AccountIds (GOA object paths) of accounts the user disabled in Config →
/// Accounts; everything else is enabled by default.
pub const ACCOUNTS_DISABLED: &str = "accounts-disabled";
pub const MAIL_THREADED: &str = "mail-threaded";
/// Order of the stacked messages when the reading pane shows a whole
/// conversation (item 1.7): one of [`CONVERSATION_ORDERS`], "newest-top"
/// (Outlook's default) or "newest-bottom". See [`conversation_order`].
pub const MAIL_CONVERSATION_ORDER: &str = "mail-conversation-order";
/// Whether the reading pane's conversation view also shows the user's own
/// replies from Sent Items (Outlook's "Show messages from other folders").
pub const MAIL_CONVERSATION_INCLUDE_SENT: &str = "mail-conversation-include-sent";
/// The independent filters narrowing the message list (see
/// `message_list::FilterSet`): any subset of unread, flagged, has-attachments,
/// high-importance, categorised, to-me. Empty shows every message.
pub const MAIL_FILTERS: &str = "mail-filters";
/// The single-line message list's column order (OUTLOOK_PARITY.md M-07 /
/// UX-27): a `strv` of `message_columns::MessageColumn` ids. Empty means
/// Outlook's default set.
pub const MAIL_LIST_COLUMNS: &str = "mail-list-columns";
/// How the message list lays its rows out (M-07 / UX-27): `auto` picks the
/// single-line columnar layout when the reading pane is bottom/off or the list
/// is wide enough; `three-line` and `single-line` force one.
pub const MAIL_LIST_STYLE: &str = "mail-list-style";
/// Config → Mail → search scope: which folders a title-bar search sweeps, one
/// of `lookout_mail::SearchScope`'s strings (folder / subfolders / account /
/// all). Defaults to "all", the pre-scope behaviour of searching every
/// account's cache.
pub const MAIL_SEARCH_SCOPE: &str = "mail-search-scope";
/// Calendar event search scope (CAL-22): `all` searches every connected
/// calendar, `checked` only the calendars currently ticked in the sidebar.
pub const CALENDAR_SEARCH_SCOPE: &str = "calendar-search-scope";
/// Config → Mail → "Internal domains": addresses outside this list are tagged
/// external in the reading pane (S-06). Empty disables the tag.
pub const MAIL_INTERNAL_DOMAINS: &str = "mail-internal-domains";
/// Config → Mail → "Report phishing address": where Report phishing forwards a
/// message as an attachment before moving it to Junk (S-09). Empty hides the
/// action.
pub const MAIL_REPORT_PHISHING_ADDRESS: &str = "mail-report-phishing-address";
pub const MAIL_LOAD_REMOTE_IMAGES: &str = "mail-load-remote-images";
pub const MAIL_USE_SERVER_FOLDER_NAMES: &str = "mail-use-server-folder-names";
/// Config → Mail → "Focused Inbox": whether non-Microsoft accounts sort the
/// Inbox into Focused/Other with the local classifier (M-03 / item 2.12).
pub const MAIL_FOCUSED_INBOX_LOCAL: &str = "mail-focused-inbox-local";
pub const MAIL_SEND_READ_RECEIPTS: &str = "mail-send-read-receipts";
/// Config → Mail → "Request a delivery receipt for all messages I send"
/// (RFC 3461, M-27 / C-07): seeds the composer's delivery-receipt switch for
/// new messages, replies and forwards. The per-message switch overrides it,
/// and a reopened draft keeps its own saved choice.
pub const MAIL_REQUEST_DELIVERY_RECEIPT: &str = "mail-request-delivery-receipt";
pub const MAIL_RICH_TEXT_DEFAULT: &str = "mail-rich-text-default";
/// Config → Mail → "Check spelling as you type": whether the composer's
/// WebKit view spellchecks as the user types.
pub const MAIL_SPELL_CHECK: &str = "mail-spell-check";
/// Config → Mail → "Spelling languages": WebKit language tags (`en_US`) to
/// spellcheck in; empty means the system locale's language.
pub const MAIL_SPELL_CHECK_LANGUAGES: &str = "mail-spell-check-languages";
/// Config → Appearance → "Dark message theme": whether newly-opened HTML
/// messages start with the reading pane's "Switch message theme" override
/// already on - background stripped, colours inverted - instead of in their
/// original light form. A default for new messages only; the per-email
/// toggle in the header still overrides the current message either way.
pub const MAIL_MESSAGE_THEME_DARK: &str = "mail-message-theme-dark";
/// Config → Mail → "Show sender images": whether message-list rows and the
/// reading-pane header show a sender avatar (contact photo when available,
/// else coloured initials).
pub const MAIL_SHOW_SENDER_IMAGES: &str = "mail-show-sender-images";
/// Config → Mail → "Mark as read": when opening a message marks it `\Seen`.
/// One of [`MARK_AS_READ_MODES`]; "on-selection-change" is the default,
/// matching Outlook's reading pane.
pub const MARK_AS_READ_MODE: &str = "mark-as-read-mode";
/// Config → Mail → "Mark as read" → "After": seconds a message stays on
/// screen before it is marked read when [`MARK_AS_READ_MODE`] is
/// "after-delay".
pub const MARK_AS_READ_DELAY: &str = "mark-as-read-delay";
/// Config → Mail → "Undo send": seconds a sent message waits in the outbox
/// before it goes out, while the "Sending" toast offers Undo (item 1.13).
/// One of [`UNDO_SEND_DELAYS`]; 0 sends at once with no Undo.
pub const MAIL_UNDO_SEND_SECONDS: &str = "mail-undo-send-seconds";
/// Config → Mail → "Warn if a message looks like it is missing an attachment":
/// whether sending a message whose subject or body mentions an attachment, but
/// which has none, prompts first (item 1.19 / C-16).
pub const MAIL_WARN_NO_ATTACHMENT: &str = "mail-warn-no-attachment";
/// Config → Mail → "Preview Office documents": whether attachment preview
/// converts Office files to PDF with LibreOffice (item 7.3.6). Mirrored in
/// memory; see [`preview_office_attachments`].
pub const MAIL_PREVIEW_OFFICE_ATTACHMENTS: &str = "mail-preview-office-attachments";
/// Config → Mail → "Rules": master switch for the rules engine (item 2.5 /
/// M-14). Off pauses every client- and server-side rule without deleting it.
pub const MAIL_RULES_ENABLED: &str = "mail-rules-enabled";
pub const CALENDAR_ALERTS_ENABLED: &str = "calendar-alerts-enabled";
/// Calendar → "Week starts on": first day of the week, as 0=Sunday .. 6=Saturday.
pub const CALENDAR_WEEK_START: &str = "calendar-week-start";
/// Calendar → "Working days" (Work week view columns), day numbers 0..6.
pub const CALENDAR_WORK_DAYS: &str = "calendar-work-days";
/// Calendar → "Working hours start" (local hour, 0-23).
pub const CALENDAR_WORK_START: &str = "calendar-work-start";
/// Calendar → "Working hours end" (local hour, exclusive, 1-24).
pub const CALENDAR_WORK_END: &str = "calendar-work-end";
/// Calendar → "Primary time zone" (IANA name; empty = system local).
pub const CALENDAR_PRIMARY_TZ: &str = "calendar-primary-tz";
/// Calendar → "Second time zone" (IANA name; empty = none).
pub const CALENDAR_SECONDARY_TZ: &str = "calendar-secondary-tz";
/// Calendar → "Default reminder" (minutes before a new event; -1 = none).
pub const CALENDAR_DEFAULT_REMINDER: &str = "calendar-default-reminder";
/// Calendar → "Show Lookout events in the GNOME clock and calendar":
/// mirrors Lookout's events into a read-only EDS calendar (EDS_TODO.md E2.4).
pub const EDS_MIRROR_CALENDAR: &str = "eds-mirror-calendar";
/// Calendar → "Include event notes": copies descriptions into the EDS mirror
/// too (EDS_TODO.md E2.4); off by default for privacy.
pub const EDS_MIRROR_DETAILS: &str = "eds-mirror-details";
/// People → "File contacts as": how a contact with no per-contact `file_as`
/// is listed and sorted (P-07). One of [`lookout_core::FileAs`]'s strings.
pub const CONTACTS_FILE_AS: &str = "contacts-file-as";
/// People → "Include desktop address books" (EDS_TODO.md E1.4): directory
/// lookups also search the desktop's EDS address books.
pub const EDS_ADDRESS_BOOKS: &str = "eds-address-books";
/// Tasks → "Sort by": how tasks are ordered within their group (T-09). One of
/// [`TASK_SORT_KEYS`].
pub const TASKS_SORT_KEY: &str = "tasks-sort-key";
/// Tasks → "Group by": how tasks are sectioned (T-09). One of
/// [`TASK_GROUP_BYS`].
pub const TASKS_GROUP_BY: &str = "tasks-group-by";
/// Tasks → "Show completed": whether completed tasks appear in the list.
pub const TASKS_SHOW_COMPLETED: &str = "tasks-show-completed";
pub const MAIL_NOTIFICATIONS_ENABLED: &str = "mail-notifications-enabled";
/// Config → Assistant → "API URL": the base URL of the OpenAI-compatible
/// API the assistant talks to. The API token itself is kept in the GNOME
/// keyring (`assistant.rs`), never in GSettings.
pub const ASSISTANT_API_URL: &str = "assistant-api-url";
/// Config → Assistant → "Agent": the model id chosen from the API's
/// `/models` list, for the assistant to talk to.
pub const ASSISTANT_AGENT: &str = "assistant-agent";
/// Config → Mail → "Dock badge": whether the app icon's Ubuntu-dock badge
/// (the Unity LauncherEntry count) shows the summed Inbox unread count.
pub const DOCK_BADGE_ENABLED: &str = "dock-badge-enabled";
/// Config → General → "Tray icon": whether the app shows a StatusNotifierItem
/// (AppIndicator) icon in the notification area with the unread count.
pub const TRAY_ICON_ENABLED: &str = "tray-icon-enabled";
pub const SHORTCUTS: &str = "shortcuts";
/// The app-wide **Work Offline** switch (M-40): while on, every module's
/// network actor is paused - Mail, Calendar (CalDAV and Graph), webcal,
/// People (CardDAV and Graph) and Tasks (CalDAV, Google and Graph To Do) -
/// so cached data stays readable but nothing is fetched or written. Persisted
/// across restarts, like Outlook's own switch.
pub const WORK_OFFLINE: &str = "work-offline";
pub const LAST_VIEW_UNIFIED: &str = "last-view-unified";
/// The folder pane's last view was the synthetic cross-account Outbox (M-40).
pub const LAST_VIEW_OUTBOX: &str = "last-view-outbox";
pub const LAST_VIEW_MAILBOX: &str = "last-view-mailbox";
/// Config → Advanced → "Aggressive prefetch": whether the background body
/// prefetch runs eagerly (larger batches, larger per-folder warm-up,
/// periodic full-pass re-scans) instead of one cooperative pass per session.
pub const PREFETCH_AGGRESSIVE: &str = "prefetch-aggressive";
/// Config → Advanced → "Aggressive prefetch" → "Re-scan check interval":
/// once a pass is done, how often a quiet aggressive session wakes to see
/// whether the periodic re-scan is due.
pub const PREFETCH_BATCH_INTERVAL_SECONDS: &str = "prefetch-batch-interval-seconds";
/// Config → Advanced → "Aggressive prefetch" → "Messages per folder": how
/// many of a folder's newest messages the prefetch warms up.
pub const PREFETCH_FOLDER_LIMIT: &str = "prefetch-folder-limit";
/// Config → Advanced → "Aggressive prefetch" → "Bodies per batch": message
/// bodies each prefetch round trip downloads.
pub const PREFETCH_BATCH_SIZE: &str = "prefetch-batch-size";
/// Config → Advanced → "Aggressive prefetch" → "Re-scan every": minutes
/// between full prefetch re-scans of every folder.
pub const PREFETCH_REFRESH_INTERVAL_MINUTES: &str = "prefetch-refresh-interval-minutes";
/// The title bar's privacy toggle: how much text is blurred throughout the
/// UI, as one of `crate::privacy::BlurMode`'s stored strings ("off",
/// "sensitive", "all"). Intended for taking screenshots for demos and
/// marketing (see `crate::privacy`).
pub const PRIVACY_BLUR_MODE: &str = "privacy-blur-mode";

/// One stored value, mirroring the GSettings key types the app uses: booleans,
/// strings, doubles (pane-width percentages), integers (prefetch counts),
/// and string arrays (favorites).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Bool(bool),
    String(String),
    Double(f64),
    Int(i32),
    Strv(Vec<String>),
}

/// Typed access over the app's preferences, on top of one of two backends:
/// real `gio::Settings` (persisted by the GSettings backend, usually dconf)
/// or the in-memory fallback (session-only). Not thread-shared by design -
/// everything that touches it runs on the UI thread, like the rest of
/// `window.rs`'s `Rc<RefCell<_>>` state.
pub enum SettingsStore {
    Gio(Rc<gio::Settings>),
    Memory(RefCell<HashMap<&'static str, Value>>),
}

/// Resolves the backend: real GSettings when the schema is available,
/// session-only memory otherwise. In tests it's always memory, so tests are
/// deterministic and never touch dconf.
pub fn resolve() -> SettingsStore {
    if cfg!(test) {
        return SettingsStore::Memory(RefCell::new(defaults()));
    }
    if let Some(settings) = create_gio_settings() {
        SettingsStore::Gio(Rc::new(settings))
    } else {
        tracing::warn!("no GSettings schema for {SCHEMA_ID}; preferences are session-only");
        SettingsStore::Memory(RefCell::new(defaults()))
    }
}

/// Finds the schema for this build, preferring the `OUT_DIR` bundle
/// `build.rs` compiled. The bundle exists on dev machines - where the
/// freshly-built binary and its schema always match - while a
/// system-installed schema is often stale (the leftover of an earlier
/// packaged install), and a stale schema makes `gio::Settings` abort on
/// any key the running binary reads but the old schema lacks. A packaged
/// install has no `OUT_DIR` at runtime, so the lookup then falls through
/// to the system-installed schema in `/usr/share/glib-2.0/schemas`.
/// `gio::Settings::new` aborts on a missing schema, so it's only ever
/// called after a successful lookup here.
fn create_gio_settings() -> Option<gio::Settings> {
    let out_dir = std::path::PathBuf::from(env!("OUT_DIR"));
    if let Ok(source) = gio::SettingsSchemaSource::from_directory(&out_dir, None, false) {
        if let Some(schema) = source.lookup(SCHEMA_ID, true) {
            return Some(gio::Settings::new_full(&schema, None::<&gio::SettingsBackend>, None));
        }
    }
    if let Some(source) = gio::SettingsSchemaSource::default() {
        if source.lookup(SCHEMA_ID, true).is_some() {
            return Some(gio::Settings::new(SCHEMA_ID));
        }
    }
    None
}

/// The "Use server folder names" preference, mirrored in memory so the folder
/// rows and menus painted immediately after a toggle already use the new
/// names - a second `gio::Settings` instance would only see the write on the
/// backend's next change notification. Loaded from the settings store at
/// startup and updated by the Config switch (UX-03).
static USE_SERVER_FOLDER_NAMES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the folder pane should show the server's own folder names instead
/// of Outlook's spelling for well-known roles (UX-03).
pub fn use_server_folder_names() -> bool {
    USE_SERVER_FOLDER_NAMES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Sets the in-memory mirror of the "Use server folder names" preference
/// (UX-03); the caller persists it to GSettings separately.
pub fn set_use_server_folder_names(value: bool) {
    USE_SERVER_FOLDER_NAMES.store(value, std::sync::atomic::Ordering::Relaxed);
}

/// The "Preview Office documents" preference (item 7.3.6), mirrored in memory
/// so attachment rows can ask whether an Office file is previewable without
/// a settings store. Loaded at startup and updated by the Config switch.
static PREVIEW_OFFICE_ATTACHMENTS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Whether Office attachments may be converted with LibreOffice for preview.
pub fn preview_office_attachments() -> bool {
    PREVIEW_OFFICE_ATTACHMENTS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Sets the in-memory mirror of the "Preview Office documents" preference;
/// the caller persists it to GSettings separately.
pub fn set_preview_office_attachments(value: bool) {
    PREVIEW_OFFICE_ATTACHMENTS.store(value, std::sync::atomic::Ordering::Relaxed);
}

/// The name to show for an already-loaded mailbox, honouring the "Use server
/// folder names" preference (UX-03).
pub fn folder_display_name(mailbox: &lookout_core::Mailbox) -> String {
    folder_display_name_of(&mailbox.name, mailbox.role)
}

/// [`folder_display_name`] for a mailbox that isn't loaded (a restored folder
/// selection whose account hasn't listed its folders yet).
pub fn folder_display_name_of(name: &str, role: lookout_core::MailboxRole) -> String {
    lookout_core::display_name_for(name, role, use_server_folder_names())
}

/// The in-memory backend's initial state, mirroring the schema's defaults so
/// the session-only path behaves identically to a fresh GSettings store.
fn defaults() -> HashMap<&'static str, Value> {
    let mut map = HashMap::new();
    map.insert(ANIMATE_TRANSITIONS, Value::Bool(true));
    map.insert(START_AT_LOGIN, Value::Bool(false));
    map.insert(CLOSE_TO_BACKGROUND, Value::Bool(true));
    map.insert(BACKGROUND_WALLPAPER_ENABLED, Value::Bool(true));
    map.insert(WINDOW_BACKGROUND_PATH, Value::String(String::new()));
    map.insert(BACKGROUND_BRIGHTNESS, Value::Double(0.75));
    map.insert(THEME_ID, Value::String(crate::theme::DEFAULT_THEME.into()));
    map.insert(THEME_SYSTEM_MIGRATED, Value::Bool(false));
    map.insert(ACCENT_COLOR, Value::String(String::new()));
    map.insert(LAYOUT_FOLDER_PANE, Value::Bool(true));
    map.insert(LAYOUT_READING_PANE, Value::Bool(true));
    map.insert(LAYOUT_READING_PANE_POSITION, Value::String("right".into()));
    map.insert(LAYOUT_CALENDAR_OVERVIEW, Value::Bool(true));
    map.insert(LAYOUT_SPACING, Value::String("medium".into()));
    map.insert(LAYOUT_PREVIEW_LINES, Value::Int(1));
    map.insert(PANE_FOLDER_WIDTH_PCT, Value::Double(-1.0));
    map.insert(PANE_MESSAGE_LIST_WIDTH_PCT, Value::Double(-1.0));
    map.insert(PANE_MESSAGE_LIST_HEIGHT_PCT, Value::Double(-1.0));
    map.insert(PANE_CALENDAR_SIDEBAR_WIDTH_PCT, Value::Double(-1.0));
    map.insert(PANE_CONTACTS_SIDEBAR_WIDTH_PCT, Value::Double(-1.0));
    map.insert(PANE_CONTACTS_DETAILS_WIDTH_PCT, Value::Double(-1.0));
    map.insert(PANE_CONFIG_SIDEBAR_WIDTH_PCT, Value::Double(-1.0));
    map.insert(PANE_MAIL_OVERVIEW_WIDTH_PCT, Value::Double(-1.0));
    map.insert(WINDOW_WIDTH, Value::Int(1600));
    map.insert(WINDOW_HEIGHT, Value::Int(900));
    map.insert(WINDOW_MAXIMIZED, Value::Bool(false));
    map.insert(SORT_KEY, Value::String("date".into()));
    map.insert(SORT_DESCENDING, Value::Bool(true));
    map.insert(MAIL_FAVORITES, Value::Strv(Vec::new()));
    map.insert(MAIL_FAVORITES_CUSTOM_ORDER, Value::Bool(false));
    map.insert(ACCOUNTS_DISABLED, Value::Strv(Vec::new()));
    map.insert(MAIL_THREADED, Value::Bool(true));
    map.insert(MAIL_CONVERSATION_ORDER, Value::String("newest-top".into()));
    map.insert(MAIL_CONVERSATION_INCLUDE_SENT, Value::Bool(true));
    map.insert(MAIL_FILTERS, Value::Strv(Vec::new()));
    map.insert(MAIL_LIST_COLUMNS, Value::Strv(Vec::new()));
    map.insert(MAIL_LIST_STYLE, Value::String("auto".into()));
    map.insert(MAIL_SEARCH_SCOPE, Value::String("all".into()));
    map.insert(CALENDAR_SEARCH_SCOPE, Value::String("all".into()));
    map.insert(MAIL_INTERNAL_DOMAINS, Value::Strv(Vec::new()));
    map.insert(MAIL_REPORT_PHISHING_ADDRESS, Value::String(String::new()));
    map.insert(MAIL_LOAD_REMOTE_IMAGES, Value::Bool(false));
    map.insert(MAIL_USE_SERVER_FOLDER_NAMES, Value::Bool(false));
    map.insert(MAIL_FOCUSED_INBOX_LOCAL, Value::Bool(false));
    map.insert(MAIL_SEND_READ_RECEIPTS, Value::Bool(false));
    map.insert(MAIL_REQUEST_DELIVERY_RECEIPT, Value::Bool(false));
    map.insert(MAIL_RICH_TEXT_DEFAULT, Value::Bool(true));
    map.insert(MAIL_SPELL_CHECK, Value::Bool(true));
    map.insert(MAIL_SPELL_CHECK_LANGUAGES, Value::Strv(Vec::new()));
    map.insert(MAIL_MESSAGE_THEME_DARK, Value::Bool(false));
    map.insert(MAIL_SHOW_SENDER_IMAGES, Value::Bool(true));
    map.insert(MARK_AS_READ_MODE, Value::String("on-selection-change".into()));
    map.insert(MARK_AS_READ_DELAY, Value::Int(5));
    map.insert(MAIL_UNDO_SEND_SECONDS, Value::Int(5));
    map.insert(MAIL_WARN_NO_ATTACHMENT, Value::Bool(true));
    map.insert(MAIL_PREVIEW_OFFICE_ATTACHMENTS, Value::Bool(true));
    map.insert(MAIL_RULES_ENABLED, Value::Bool(true));
    map.insert(CALENDAR_ALERTS_ENABLED, Value::Bool(true));
    map.insert(CALENDAR_WEEK_START, Value::Int(0));
    map.insert(CALENDAR_WORK_DAYS, Value::Strv(vec!["1".into(), "2".into(), "3".into(), "4".into(), "5".into()]));
    map.insert(CALENDAR_WORK_START, Value::Int(8));
    map.insert(CALENDAR_WORK_END, Value::Int(18));
    map.insert(CALENDAR_PRIMARY_TZ, Value::String(String::new()));
    map.insert(CALENDAR_SECONDARY_TZ, Value::String(String::new()));
    map.insert(CALENDAR_DEFAULT_REMINDER, Value::Int(-1));
    map.insert(EDS_MIRROR_CALENDAR, Value::Bool(false));
    map.insert(EDS_MIRROR_DETAILS, Value::Bool(false));
    map.insert(CONTACTS_FILE_AS, Value::String("last-first".into()));
    map.insert(EDS_ADDRESS_BOOKS, Value::Bool(true));
    map.insert(TASKS_SORT_KEY, Value::String("due".into()));
    map.insert(TASKS_GROUP_BY, Value::String("due".into()));
    map.insert(TASKS_SHOW_COMPLETED, Value::Bool(true));
    map.insert(MAIL_NOTIFICATIONS_ENABLED, Value::Bool(true));
    map.insert(ASSISTANT_API_URL, Value::String(String::new()));
    map.insert(ASSISTANT_AGENT, Value::String(String::new()));
    map.insert(DOCK_BADGE_ENABLED, Value::Bool(true));
    map.insert(TRAY_ICON_ENABLED, Value::Bool(false));
    map.insert(SHORTCUTS, Value::Strv(Vec::new()));
    map.insert(WORK_OFFLINE, Value::Bool(false));
    map.insert(LAST_VIEW_UNIFIED, Value::Bool(false));
    map.insert(LAST_VIEW_OUTBOX, Value::Bool(false));
    map.insert(LAST_VIEW_MAILBOX, Value::String(String::new()));
    map.insert(PREFETCH_AGGRESSIVE, Value::Bool(false));
    map.insert(PREFETCH_BATCH_INTERVAL_SECONDS, Value::Int(30));
    map.insert(PREFETCH_FOLDER_LIMIT, Value::Int(200));
    map.insert(PREFETCH_BATCH_SIZE, Value::Int(1));
    map.insert(PREFETCH_REFRESH_INTERVAL_MINUTES, Value::Int(60));
    map.insert(PRIVACY_BLUR_MODE, Value::String("off".into()));
    map.insert(RIBBON_STYLE, Value::String("simplified".into()));
    map.insert(RIBBON_COLLAPSED, Value::Bool(false));
    map.insert(ICON_STYLE, Value::String("gnome".into()));
    map
}

impl SettingsStore {
    pub fn get_bool(&self, key: &'static str) -> bool {
        match self {
            SettingsStore::Gio(settings) => settings.boolean(key),
            SettingsStore::Memory(map) => match map.borrow().get(key) {
                Some(Value::Bool(value)) => *value,
                _ => false,
            },
        }
    }

    pub fn set_bool(&self, key: &'static str, value: bool) {
        match self {
            SettingsStore::Gio(settings) => {
                if let Err(e) = settings.set_boolean(key, value) {
                    tracing::warn!(key, "could not write setting: {e}");
                }
            }
            SettingsStore::Memory(map) => {
                map.borrow_mut().insert(key, Value::Bool(value));
            }
        }
    }

    pub fn get_string(&self, key: &'static str) -> String {
        match self {
            SettingsStore::Gio(settings) => settings.string(key).to_string(),
            SettingsStore::Memory(map) => match map.borrow().get(key) {
                Some(Value::String(value)) => value.clone(),
                _ => String::new(),
            },
        }
    }

    pub fn set_string(&self, key: &'static str, value: &str) {
        match self {
            SettingsStore::Gio(settings) => {
                if let Err(e) = settings.set_string(key, value) {
                    tracing::warn!(key, "could not write setting: {e}");
                }
            }
            SettingsStore::Memory(map) => {
                map.borrow_mut().insert(key, Value::String(value.into()));
            }
        }
    }

    pub fn get_double(&self, key: &'static str) -> f64 {
        match self {
            SettingsStore::Gio(settings) => settings.double(key),
            SettingsStore::Memory(map) => match map.borrow().get(key) {
                Some(Value::Double(value)) => *value,
                _ => -1.0,
            },
        }
    }

    pub fn set_double(&self, key: &'static str, value: f64) {
        match self {
            SettingsStore::Gio(settings) => {
                if let Err(e) = settings.set_double(key, value) {
                    tracing::warn!(key, "could not write setting: {e}");
                }
            }
            SettingsStore::Memory(map) => {
                map.borrow_mut().insert(key, Value::Double(value));
            }
        }
    }

    pub fn get_int(&self, key: &'static str) -> i32 {
        match self {
            SettingsStore::Gio(settings) => settings.int(key),
            SettingsStore::Memory(map) => match map.borrow().get(key) {
                Some(Value::Int(value)) => *value,
                _ => 0,
            },
        }
    }

    pub fn set_int(&self, key: &'static str, value: i32) {
        match self {
            SettingsStore::Gio(settings) => {
                if let Err(e) = settings.set_int(key, value) {
                    tracing::warn!(key, "could not write setting: {e}");
                }
            }
            SettingsStore::Memory(map) => {
                map.borrow_mut().insert(key, Value::Int(value));
            }
        }
    }

    pub fn get_strv(&self, key: &'static str) -> Vec<String> {
        match self {
            SettingsStore::Gio(settings) => settings.strv(key).iter().map(|s| s.to_string()).collect(),
            SettingsStore::Memory(map) => match map.borrow().get(key) {
                Some(Value::Strv(values)) => values.clone(),
                _ => Vec::new(),
            },
        }
    }

    pub fn set_strv(&self, key: &'static str, values: Vec<String>) {
        match self {
            SettingsStore::Gio(settings) => {
                if let Err(e) = settings.set_strv(key, values) {
                    tracing::warn!(key, "could not write setting: {e}");
                }
            }
            SettingsStore::Memory(map) => {
                map.borrow_mut().insert(key, Value::Strv(values));
            }
        }
    }

    /// Assembles the session's background-prefetch policy from the Advanced
    /// settings. When aggressive prefetch is off, the policy is `Default` -
    /// the app's original cooperative one-pass behavior - so the
    /// frequency/limit values (greyed out in the UI while off) only ever
    /// shape an enabled aggressive pass.
    pub fn prefetch_policy(&self) -> lookout_mail::session::PrefetchPolicy {
        if !self.get_bool(PREFETCH_AGGRESSIVE) {
            return lookout_mail::session::PrefetchPolicy::default();
        }
        lookout_mail::session::PrefetchPolicy {
            aggressive: true,
            batch_interval: std::time::Duration::from_secs(self.get_int(PREFETCH_BATCH_INTERVAL_SECONDS).max(1) as u64),
            folder_limit: self.get_int(PREFETCH_FOLDER_LIMIT).max(1) as u32,
            batch_size: self.get_int(PREFETCH_BATCH_SIZE).max(1) as usize,
            refresh_interval: std::time::Duration::from_secs((self.get_int(PREFETCH_REFRESH_INTERVAL_MINUTES).max(1) as u64) * 60),
        }
    }

    /// Assembles the Calendar section's preferences from GSettings (item 0.6).
    /// Every value is validated here, so a hand-edited or stale dconf entry
    /// can't produce an empty Work week or an inverted business-hours band -
    /// the defaults stand in for anything out of range.
    pub fn calendar_preferences(&self) -> CalendarPreferences {
        let week_start = weekday_from_sun_index(i64::from(self.get_int(CALENDAR_WEEK_START))).unwrap_or(chrono::Weekday::Sun);

        let mut work_days: Vec<chrono::Weekday> = self
            .get_strv(CALENDAR_WORK_DAYS)
            .iter()
            .filter_map(|entry| entry.parse::<i64>().ok().and_then(weekday_from_sun_index))
            .collect();
        let mut seen = Vec::new();
        work_days.retain(|day| {
            if seen.contains(day) {
                false
            } else {
                seen.push(*day);
                true
            }
        });
        if work_days.is_empty() {
            work_days = CalendarPreferences::default().work_days;
        }

        let start = self.get_int(CALENDAR_WORK_START).clamp(0, 23) as u32;
        let end = self.get_int(CALENDAR_WORK_END).clamp(1, 24) as u32;
        let (work_start, work_end) = if end > start { (start, end) } else { (8, 18) };

        // A blank or unknown name (a stale or hand-edited dconf value) reads
        // as unset: the system zone / no second zone.
        let time_zone = |key: &'static str| parse_time_zone(&self.get_string(key));
        let default_reminder_minutes = match self.get_int(CALENDAR_DEFAULT_REMINDER) {
            minutes if minutes >= 0 => Some(i64::from(minutes)),
            _ => None,
        };

        CalendarPreferences {
            week_start,
            work_days,
            work_start,
            work_end,
            primary_tz: time_zone(CALENDAR_PRIMARY_TZ),
            secondary_tz: time_zone(CALENDAR_SECONDARY_TZ),
            default_reminder_minutes,
        }
    }
}

/// The Calendar section's validated preferences (item 0.6). `calendar_view`
/// reads these when it builds the calendar panel; the second/primary time zones
/// and the default reminder are consumed by items 3.1/3.2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarPreferences {
    /// First day of the week for the grids and mini-calendar.
    pub week_start: chrono::Weekday,
    /// Days shown in the Work week view, in week order (never empty).
    pub work_days: Vec<chrono::Weekday>,
    /// Local hour the business-hours band starts (0-23).
    pub work_start: u32,
    /// Local hour the business-hours band ends, exclusive (1-24).
    pub work_end: u32,
    /// The zone the calendar is shown in, if set; `None` = the system zone
    /// (item 3.1).
    pub primary_tz: Option<chrono_tz::Tz>,
    /// An optional second time zone, shown as an extra hour gutter in the
    /// Day/Week grids (item 3.1 / CAL-10).
    pub secondary_tz: Option<chrono_tz::Tz>,
    /// Default reminder lead time for a new event, in minutes; `None` = none.
    pub default_reminder_minutes: Option<i64>,
}

impl Default for CalendarPreferences {
    fn default() -> Self {
        CalendarPreferences {
            week_start: chrono::Weekday::Sun,
            work_days: vec![chrono::Weekday::Mon, chrono::Weekday::Tue, chrono::Weekday::Wed, chrono::Weekday::Thu, chrono::Weekday::Fri],
            work_start: 8,
            work_end: 18,
            primary_tz: None,
            secondary_tz: None,
            default_reminder_minutes: None,
        }
    }
}

/// A stored IANA zone name, or `None` when it's blank or unknown.
pub fn parse_time_zone(value: &str) -> Option<chrono_tz::Tz> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.parse().ok()).flatten()
}

/// The `Weekday` for the stored `0=Sunday .. 6=Saturday` scheme, or `None` for
/// an out-of-range value.
pub fn weekday_from_sun_index(index: i64) -> Option<chrono::Weekday> {
    Some(match index {
        0 => chrono::Weekday::Sun,
        1 => chrono::Weekday::Mon,
        2 => chrono::Weekday::Tue,
        3 => chrono::Weekday::Wed,
        4 => chrono::Weekday::Thu,
        5 => chrono::Weekday::Fri,
        6 => chrono::Weekday::Sat,
        _ => return None,
    })
}

/// The stored `0=Sunday .. 6=Saturday` number for a `Weekday`.
pub fn weekday_sun_index(day: chrono::Weekday) -> i64 {
    day.num_days_from_sunday() as i64
}

/// The `layout-vertical-spacing` setting's stored values, in UI (Config →
/// Appearance → "Density" ComboRow, and View ▸ Layout ▸ Density) order.
/// Outlook's Full / Medium / Compact order is roomiest first, so this runs
/// "loose", "medium", "tight"; "medium" is the default (and what an unset
/// GSettings value resolves to). The stored identifiers deliberately keep
/// their original tight/medium/loose spelling so an existing setting keeps
/// working after the UI was renamed to Outlook's terms (UX-83).
pub const SPACINGS: [&str; 3] = ["loose", "medium", "tight"];

/// The Outlook label for each [`SPACINGS`] value, paired by index: "loose" is
/// Full (the roomiest), "tight" is Compact (the tightest), matching Outlook's
/// View ▸ Density menu (UX-83).
pub const SPACING_LABELS: [&str; 3] = ["Full", "Medium", "Compact"];

/// The CSS class each spacing value drives on the folder/message-list panes.
/// Unknown values fall back to the default's class ("spacing-medium").
pub fn spacing_class(name: &str) -> &'static str {
    match name {
        "tight" => "spacing-tight",
        "loose" => "spacing-loose",
        _ => "spacing-medium",
    }
}

/// Index of a stored spacing value (for the config `ComboRow` and the View
/// ribbon's menu); unknown values fall back to the default ("medium")'s index.
pub fn spacing_index(name: &str) -> u32 {
    let default = SPACINGS.iter().position(|s| *s == "medium").unwrap_or(1);
    SPACINGS.iter().position(|s| *s == name).unwrap_or(default) as u32
}

/// The spacing value at a [`SPACINGS`] index (from the config `ComboRow` or the
/// View ribbon's menu); out-of-range indexes fall back to the default.
pub fn spacing_at(index: u32) -> &'static str {
    SPACINGS.get(index as usize).copied().unwrap_or("medium")
}

/// The Outlook label ("Full", "Medium" or "Compact") for a stored spacing
/// value; unknown values fall back to the default's label, exactly as
/// [`spacing_index`] and [`spacing_class`] fall back to medium.
pub fn spacing_label(name: &str) -> &'static str {
    SPACING_LABELS[spacing_index(name) as usize]
}

/// Where the reading pane sits, resolved from the
/// `layout-reading-pane-position` setting. There are only two positions:
/// visibility is the separate boolean, so "off" never reaches here.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReadingPanePosition {
    Right,
    Bottom,
}

/// Resolves a stored position value; anything unknown falls back to "right".
pub fn reading_pane_position(name: &str) -> ReadingPanePosition {
    match name {
        "bottom" => ReadingPanePosition::Bottom,
        _ => ReadingPanePosition::Right,
    }
}

/// The stored `mail-conversation-order` values, in UI order.
pub const CONVERSATION_ORDERS: [&str; 2] = ["newest-top", "newest-bottom"];

/// The labels matching [`CONVERSATION_ORDERS`] by index (Outlook's wording).
pub const CONVERSATION_ORDER_LABELS: [&str; 2] = ["Newest message on top", "Newest message on bottom"];

/// Order of the reading pane's stacked conversation, resolved from the
/// `mail-conversation-order` setting.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ConversationOrder {
    #[default]
    NewestOnTop,
    NewestOnBottom,
}

/// Resolves a stored order value; anything unknown falls back to newest on
/// top, Outlook's default.
pub fn conversation_order(name: &str) -> ConversationOrder {
    match name {
        "newest-bottom" => ConversationOrder::NewestOnBottom,
        _ => ConversationOrder::NewestOnTop,
    }
}

/// Index of a stored order value (for the config `ComboRow`); unknown values
/// fall back to newest on top.
pub fn conversation_order_index(name: &str) -> u32 {
    CONVERSATION_ORDERS.iter().position(|value| *value == name).unwrap_or(0) as u32
}

/// The order value at a [`CONVERSATION_ORDERS`] index; out-of-range indexes
/// fall back to newest on top.
pub fn conversation_order_at(index: u32) -> &'static str {
    CONVERSATION_ORDERS.get(index as usize).copied().unwrap_or(CONVERSATION_ORDERS[0])
}

/// The stored `contacts-file-as` values (P-07), in UI (Config → People
/// `ComboRow`) order. "last-first" is Outlook's default.
pub const CONTACT_FILE_AS: [&str; 3] = ["last-first", "first-last", "company"];

/// The labels matching [`CONTACT_FILE_AS`] by index.
pub const CONTACT_FILE_AS_LABELS: [&str; 3] = ["Last, First", "First Last", "Company"];

/// The `FileAs` preference a stored value names; anything unknown falls back
/// to `LastFirst`, Outlook's default.
pub fn contact_file_as(name: &str) -> lookout_core::FileAs {
    lookout_core::FileAs::from_setting(name)
}

/// Index of a stored `contacts-file-as` value (for the config `ComboRow`);
/// unknown values fall back to the default's index.
pub fn contact_file_as_index(name: &str) -> u32 {
    CONTACT_FILE_AS.iter().position(|value| *value == name).unwrap_or(0) as u32
}

/// The `contacts-file-as` value at an index; out-of-range indexes fall back to
/// the default.
pub fn contact_file_as_at(index: u32) -> &'static str {
    CONTACT_FILE_AS.get(index as usize).copied().unwrap_or(CONTACT_FILE_AS[0])
}

/// The stored `tasks-sort-key` values (T-09), in UI order.
pub const TASK_SORT_KEYS: [&str; 4] = ["due", "importance", "title", "created"];

/// The labels matching [`TASK_SORT_KEYS`] by index.
pub const TASK_SORT_KEY_LABELS: [&str; 4] = ["Due date", "Importance", "Title", "Creation date"];

/// The stored `tasks-group-by` values (T-09), in UI order. "due" is the
/// default due-date bucket grouping.
pub const TASK_GROUP_BYS: [&str; 4] = ["due", "list", "category", "none"];

/// The labels matching [`TASK_GROUP_BYS`] by index.
pub const TASK_GROUP_BY_LABELS: [&str; 4] = ["Due date", "List", "Category", "None"];

/// Upper bound on the configurable message-preview line count.
pub const MAX_PREVIEW_LINES: i32 = 3;

/// Clamps a stored `layout-message-preview-lines` value to the supported
/// 0-3 range, so a hand-edited dconf value can never ask for more lines than
/// the config offers.
pub fn preview_lines(value: i32) -> i32 {
    value.clamp(0, MAX_PREVIEW_LINES)
}

/// Splits the "Internal domains" entry into the `mail-internal-domains`
/// string list (item 6.2 / S-06). Domains may be separated by commas,
/// semicolons or whitespace; each is trimmed, stripped of a leading `@`,
/// lowercased, and de-duplicated, preserving order. Empty tokens are dropped.
pub fn parse_domain_list(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for token in text.split([';', ' ', '\t', '\n', ',']) {
        let token = token.trim().trim_start_matches('@').to_ascii_lowercase();
        if !token.is_empty() && !out.contains(&token) {
            out.push(token);
        }
    }
    out
}

/// Renders a domain list back into the entry's comma-separated text.
pub fn format_domain_list(domains: &[String]) -> String {
    domains.join(", ")
}

/// Config → Mail → "Mark as read": the stored `mark-as-read-mode` values, in
/// UI (a `ComboRow`) order. "on-selection-change" is the default (and what an
/// unset GSettings value resolves to), matching Outlook.
pub const MARK_AS_READ_MODES: [&str; 4] = ["on-selection-change", "when-opened", "after-delay", "never"];

/// The `ComboRow` labels matching [`MARK_AS_READ_MODES`] by index.
pub const MARK_AS_READ_LABELS: [&str; 4] = ["When selection changes", "When opened", "After a delay", "Never"];

/// Upper bound on the configurable mark-as-read delay.
pub const MAX_MARK_AS_READ_DELAY: i32 = 60;

/// Resolved mark-as-read behaviour, derived from the stored
/// [`MARK_AS_READ_MODE`] string. The app marks an opened message read by
/// sending a `\Seen` store; this decides *when* (see the selection handler in
/// `window.rs`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MarkAsReadMode {
    /// Read once the selection moves off the message (the default).
    OnSelectionChange,
    /// Read as soon as the reading pane shows it.
    WhenOpened,
    /// Read after [`MARK_AS_READ_DELAY`] seconds on screen.
    AfterDelay,
    /// Never mark automatically.
    Never,
}

/// Resolves a stored mode string; anything unknown falls back to the default
/// ("on-selection-change").
pub fn mark_as_read_mode(name: &str) -> MarkAsReadMode {
    match name {
        "when-opened" => MarkAsReadMode::WhenOpened,
        "after-delay" => MarkAsReadMode::AfterDelay,
        "never" => MarkAsReadMode::Never,
        _ => MarkAsReadMode::OnSelectionChange,
    }
}

/// Index of a stored mark-as-read value (for the config `ComboRow`); unknown
/// values fall back to the default ("on-selection-change")'s index.
pub fn mark_as_read_index(name: &str) -> u32 {
    MARK_AS_READ_MODES.iter().position(|value| *value == name).unwrap_or(0) as u32
}

/// The mark-as-read value at a [`MARK_AS_READ_MODES`] index (from the config
/// `ComboRow`); out-of-range indexes fall back to the default.
pub fn mark_as_read_at(index: u32) -> &'static str {
    MARK_AS_READ_MODES.get(index as usize).copied().unwrap_or(MARK_AS_READ_MODES[0])
}

/// Clamps a stored [`MARK_AS_READ_DELAY`] value to the supported 1-60 range,
/// so a hand-edited dconf value can never ask for a longer delay than the
/// config offers.
pub fn mark_as_read_delay(value: i32) -> i32 {
    value.clamp(1, MAX_MARK_AS_READ_DELAY)
}

/// Config → Mail → "Undo send": the offered delays in seconds, in `ComboRow`
/// order. 5 seconds is the default, as in the new Outlook and Gmail.
pub const UNDO_SEND_DELAYS: [i32; 3] = [0, 5, 10];

/// The `ComboRow` labels matching [`UNDO_SEND_DELAYS`] by index.
pub const UNDO_SEND_LABELS: [&str; 3] = ["Off", "5 seconds", "10 seconds"];

/// Index of a stored undo-send delay (for the config `ComboRow`); a value
/// that isn't one of [`UNDO_SEND_DELAYS`] shows as the default (5 seconds).
pub fn undo_send_index(seconds: i32) -> u32 {
    UNDO_SEND_DELAYS.iter().position(|value| *value == seconds).unwrap_or(1) as u32
}

/// The undo-send delay at a [`UNDO_SEND_DELAYS`] index; out-of-range indexes
/// fall back to the default.
pub fn undo_send_at(index: u32) -> i32 {
    UNDO_SEND_DELAYS.get(index as usize).copied().unwrap_or(UNDO_SEND_DELAYS[1])
}

/// Clamps a stored undo-send delay to the schema's 0-10 second range, so a
/// hand-edited dconf value can't hold a send back for longer.
pub fn undo_send_delay(seconds: i32) -> i32 {
    seconds.clamp(0, 10)
}

/// Config → Calendar → "Week starts on" labels, indexed 0=Sunday .. 6=Saturday
/// (the stored `calendar-week-start` scheme).
pub const WEEK_START_LABELS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];

/// Config → Calendar → "Working days" presets: a label and the
/// `calendar-work-days` value it stores (day numbers 0=Sunday .. 6=Saturday).
pub const WORK_DAY_PRESETS: &[(&str, &[&str])] = &[
    ("Monday to Friday", &["1", "2", "3", "4", "5"]),
    ("Sunday to Thursday", &["0", "1", "2", "3", "4"]),
    ("Monday to Saturday", &["1", "2", "3", "4", "5", "6"]),
    ("Every day", &["0", "1", "2", "3", "4", "5", "6"]),
    ("Weekends", &["0", "6"]),
];

/// The preset index whose day set equals `days`, or the default (Monday to
/// Friday)'s index when none matches.
pub fn work_day_preset_index(days: &[String]) -> u32 {
    WORK_DAY_PRESETS
        .iter()
        .position(|(_, preset)| preset.len() == days.len() && preset.iter().all(|day| days.iter().any(|value| value == day)))
        .unwrap_or(0) as u32
}

/// The stored day list for a [`WORK_DAY_PRESETS`] index; out-of-range indexes
/// fall back to the default preset.
pub fn work_day_preset_at(index: u32) -> Vec<String> {
    WORK_DAY_PRESETS
        .get(index as usize)
        .map(|(_, days)| days.iter().map(|day| day.to_string()).collect())
        .unwrap_or_else(|| WORK_DAY_PRESETS[0].1.iter().map(|day| day.to_string()).collect())
}

/// The reminder lead times offered everywhere a reminder is picked: the
/// event editor's dropdown and Config → Calendar → "Default reminder"
/// (one list, so every default maps onto an editor choice). `None` = no
/// reminder.
pub const REMINDER_CHOICES: &[(&str, Option<i64>)] = &[
    ("No reminder", None),
    ("At time of event", Some(0)),
    ("5 minutes before", Some(5)),
    ("10 minutes before", Some(10)),
    ("15 minutes before", Some(15)),
    ("30 minutes before", Some(30)),
    ("1 hour before", Some(60)),
    ("1 day before", Some(1440)),
];

/// The [`REMINDER_CHOICES`] index for a stored `calendar-default-reminder`
/// value (minutes, `-1` = none), or the "No reminder" index.
pub fn default_reminder_index(minutes: i32) -> u32 {
    let wanted = (minutes >= 0).then_some(i64::from(minutes));
    REMINDER_CHOICES.iter().position(|(_, preset)| *preset == wanted).unwrap_or(0) as u32
}

/// The stored minutes for a [`REMINDER_CHOICES`] index (`-1` = none); out-of-
/// range indexes fall back to "No reminder".
pub fn default_reminder_at(index: u32) -> i32 {
    REMINDER_CHOICES.get(index as usize).and_then(|(_, minutes)| *minutes).map_or(-1, |minutes| minutes as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bool_round_trip() {
        let store = resolve();
        store.set_bool(ANIMATE_TRANSITIONS, false);
        assert!(!store.get_bool(ANIMATE_TRANSITIONS));
        store.set_bool(ANIMATE_TRANSITIONS, true);
        assert!(store.get_bool(ANIMATE_TRANSITIONS));
    }

    #[test]
    fn request_delivery_receipt_defaults_off_and_round_trips() {
        let store = resolve();
        assert!(!store.get_bool(MAIL_REQUEST_DELIVERY_RECEIPT), "Outlook's account-wide delivery-receipt default starts off");
        store.set_bool(MAIL_REQUEST_DELIVERY_RECEIPT, true);
        assert!(store.get_bool(MAIL_REQUEST_DELIVERY_RECEIPT));
        store.set_bool(MAIL_REQUEST_DELIVERY_RECEIPT, false);
        assert!(!store.get_bool(MAIL_REQUEST_DELIVERY_RECEIPT));
    }

    #[test]
    fn work_offline_defaults_off_and_round_trips() {
        let store = resolve();
        assert!(!store.get_bool(WORK_OFFLINE), "a fresh install starts online");
        store.set_bool(WORK_OFFLINE, true);
        assert!(store.get_bool(WORK_OFFLINE));
        store.set_bool(WORK_OFFLINE, false);
        assert!(!store.get_bool(WORK_OFFLINE));
    }

    #[test]
    fn focused_inbox_local_defaults_off_and_round_trips() {
        let store = resolve();
        assert!(!store.get_bool(MAIL_FOCUSED_INBOX_LOCAL));
        store.set_bool(MAIL_FOCUSED_INBOX_LOCAL, true);
        assert!(store.get_bool(MAIL_FOCUSED_INBOX_LOCAL));
        store.set_bool(MAIL_FOCUSED_INBOX_LOCAL, false);
        assert!(!store.get_bool(MAIL_FOCUSED_INBOX_LOCAL));
    }

    #[test]
    fn string_round_trip() {
        let store = resolve();
        store.set_string(SORT_KEY, "sender");
        assert_eq!(store.get_string(SORT_KEY), "sender");
        store.set_string(SORT_KEY, "subject");
        assert_eq!(store.get_string(SORT_KEY), "subject");
    }

    #[test]
    fn domain_list_parses_separators_case_and_duplicates() {
        assert_eq!(
            parse_domain_list("Example.com, @example.org; example.com\ncorp.test"),
            vec!["example.com", "example.org", "corp.test"]
        );
        assert!(parse_domain_list("   ").is_empty());
        assert_eq!(format_domain_list(&parse_domain_list("a.com,b.com")), "a.com, b.com");
    }

    #[test]
    fn internal_domains_and_phishing_address_default_to_empty() {
        let store = resolve();
        assert!(store.get_strv(MAIL_INTERNAL_DOMAINS).is_empty());
        assert_eq!(store.get_string(MAIL_REPORT_PHISHING_ADDRESS), "");
    }

    #[test]
    fn strv_round_trip() {
        let store = resolve();
        store.set_strv(MAIL_FAVORITES, vec!["a:Inbox".into(), "b:Projects".into()]);
        assert_eq!(store.get_strv(MAIL_FAVORITES), vec!["a:Inbox", "b:Projects"]);
        store.set_strv(MAIL_FAVORITES, Vec::new());
        assert!(store.get_strv(MAIL_FAVORITES).is_empty());
        assert!(!store.get_bool(MAIL_FAVORITES_CUSTOM_ORDER));
    }

    #[test]
    fn double_round_trip() {
        let store = resolve();
        assert_eq!(store.get_double(PANE_FOLDER_WIDTH_PCT), -1.0);
        store.set_double(PANE_FOLDER_WIDTH_PCT, 13.75);
        assert_eq!(store.get_double(PANE_FOLDER_WIDTH_PCT), 13.75);
        store.set_double(PANE_MESSAGE_LIST_WIDTH_PCT, 30.0);
        assert_eq!(store.get_double(PANE_MESSAGE_LIST_WIDTH_PCT), 30.0);
        store.set_double(BACKGROUND_BRIGHTNESS, 0.4);
        assert_eq!(store.get_double(BACKGROUND_BRIGHTNESS), 0.4);
    }

    #[test]
    fn every_pane_width_key_has_the_same_never_set_default() {
        // All seven must be declared in `defaults()`, not left to the getter's
        // catch-all: the memory backend is meant to mirror the schema exactly,
        // and a key missing here is indistinguishable from one that is present
        // until someone changes that catch-all.
        let store = resolve();
        for key in [
            PANE_FOLDER_WIDTH_PCT,
            PANE_MESSAGE_LIST_WIDTH_PCT,
            PANE_CALENDAR_SIDEBAR_WIDTH_PCT,
            PANE_CONTACTS_SIDEBAR_WIDTH_PCT,
            PANE_CONTACTS_DETAILS_WIDTH_PCT,
            PANE_CONFIG_SIDEBAR_WIDTH_PCT,
            PANE_MAIL_OVERVIEW_WIDTH_PCT,
        ] {
            assert_eq!(store.get_double(key), -1.0, "{key} should default to the never-set sentinel");
            store.set_double(key, 21.5);
            assert_eq!(store.get_double(key), 21.5, "{key} should round-trip");
        }
    }

    #[test]
    fn int_round_trip() {
        let store = resolve();
        assert_eq!(store.get_int(PREFETCH_BATCH_INTERVAL_SECONDS), 30);
        store.set_int(PREFETCH_BATCH_INTERVAL_SECONDS, 15);
        assert_eq!(store.get_int(PREFETCH_BATCH_INTERVAL_SECONDS), 15);
        store.set_int(PREFETCH_FOLDER_LIMIT, 1000);
        assert_eq!(store.get_int(PREFETCH_FOLDER_LIMIT), 1000);
        store.set_int(PREFETCH_BATCH_SIZE, 10);
        assert_eq!(store.get_int(PREFETCH_BATCH_SIZE), 10);
        store.set_int(PREFETCH_REFRESH_INTERVAL_MINUTES, 120);
        assert_eq!(store.get_int(PREFETCH_REFRESH_INTERVAL_MINUTES), 120);
    }

    #[test]
    fn window_geometry_round_trip() {
        let store = resolve();
        assert_eq!(store.get_int(WINDOW_WIDTH), 1600);
        assert_eq!(store.get_int(WINDOW_HEIGHT), 900);
        assert!(!store.get_bool(WINDOW_MAXIMIZED));
        store.set_int(WINDOW_WIDTH, 1200);
        store.set_int(WINDOW_HEIGHT, 800);
        store.set_bool(WINDOW_MAXIMIZED, true);
        assert_eq!(store.get_int(WINDOW_WIDTH), 1200);
        assert_eq!(store.get_int(WINDOW_HEIGHT), 800);
        assert!(store.get_bool(WINDOW_MAXIMIZED));
    }

    #[test]
    fn prefetch_policy_assembly() {
        let store = resolve();
        let off = store.prefetch_policy();
        assert!(!off.aggressive);
        assert_eq!(off.folder_limit, 200);
        assert_eq!(off.batch_size, 1);
        store.set_bool(PREFETCH_AGGRESSIVE, true);
        let on = store.prefetch_policy();
        assert!(on.aggressive);
        assert_eq!(on.batch_interval, std::time::Duration::from_secs(30));
        assert_eq!(on.folder_limit, 200);
        assert_eq!(on.batch_size, 1);
        assert_eq!(on.refresh_interval, std::time::Duration::from_secs(60 * 60));
        store.set_int(PREFETCH_BATCH_INTERVAL_SECONDS, 10);
        store.set_int(PREFETCH_FOLDER_LIMIT, 500);
        store.set_int(PREFETCH_BATCH_SIZE, 20);
        store.set_int(PREFETCH_REFRESH_INTERVAL_MINUTES, 45);
        let tuned = store.prefetch_policy();
        assert_eq!(tuned.batch_interval, std::time::Duration::from_secs(10));
        assert_eq!(tuned.folder_limit, 500);
        assert_eq!(tuned.batch_size, 20);
        assert_eq!(tuned.refresh_interval, std::time::Duration::from_secs(45 * 60));
        store.set_bool(PREFETCH_AGGRESSIVE, false);
        assert!(!store.prefetch_policy().aggressive);
    }

    #[test]
    fn privacy_blur_mode_defaults_off_and_round_trips() {
        let store = resolve();
        assert_eq!(store.get_string(PRIVACY_BLUR_MODE), "off", "privacy blur is off by default");
        store.set_string(PRIVACY_BLUR_MODE, "sensitive");
        assert_eq!(store.get_string(PRIVACY_BLUR_MODE), "sensitive");
        store.set_string(PRIVACY_BLUR_MODE, "all");
        assert_eq!(store.get_string(PRIVACY_BLUR_MODE), "all");
    }

    #[test]
    fn spacing_helpers_map_values_to_css_classes_and_indexes() {
        assert_eq!(spacing_index("loose"), 0);
        assert_eq!(spacing_index("medium"), 1);
        assert_eq!(spacing_index("tight"), 2);
        assert_eq!(spacing_index("no-such-spacing"), 1, "unknown values land on the default");
        assert_eq!(spacing_at(0), "loose");
        assert_eq!(spacing_at(1), "medium");
        assert_eq!(spacing_at(2), "tight");
        assert_eq!(spacing_at(99), "medium", "out-of-range indexes land on the default");
        assert_eq!(spacing_class("tight"), "spacing-tight");
        assert_eq!(spacing_class("medium"), "spacing-medium");
        assert_eq!(spacing_class("loose"), "spacing-loose");
        assert_eq!(spacing_class("no-such-spacing"), "spacing-medium");
    }

    #[test]
    fn spacing_labels_follow_outlooks_full_medium_compact_order() {
        // UX-83: Outlook's names for the same stored values, roomiest first.
        assert_eq!(spacing_label("loose"), "Full");
        assert_eq!(spacing_label("medium"), "Medium");
        assert_eq!(spacing_label("tight"), "Compact");
        assert_eq!(spacing_label("no-such-spacing"), "Medium", "unknown values land on the default");
        for (index, value) in SPACINGS.iter().enumerate() {
            assert_eq!(spacing_at(index as u32), *value, "values and labels stay index-paired");
            assert_eq!(SPACING_LABELS[index], spacing_label(value));
        }
    }

    #[test]
    fn reading_pane_position_helpers_resolve_known_and_unknown_values() {
        assert_eq!(reading_pane_position("right"), ReadingPanePosition::Right);
        assert_eq!(reading_pane_position("bottom"), ReadingPanePosition::Bottom);
        assert_eq!(reading_pane_position("no-such-position"), ReadingPanePosition::Right, "unknown values land on the default");
        assert_eq!(reading_pane_position(""), ReadingPanePosition::Right);
    }

    #[test]
    fn conversation_order_helpers_resolve_known_and_unknown_values() {
        assert_eq!(conversation_order("newest-top"), ConversationOrder::NewestOnTop);
        assert_eq!(conversation_order("newest-bottom"), ConversationOrder::NewestOnBottom);
        assert_eq!(conversation_order("sideways"), ConversationOrder::NewestOnTop, "unknown values land on Outlook's default");
        assert_eq!(conversation_order_index("newest-bottom"), 1);
        assert_eq!(conversation_order_index("sideways"), 0);
        assert_eq!(conversation_order_at(1), "newest-bottom");
        assert_eq!(conversation_order_at(9), "newest-top");
        assert_eq!(CONVERSATION_ORDERS.len(), CONVERSATION_ORDER_LABELS.len());
        let store = resolve();
        assert_eq!(conversation_order(&store.get_string(MAIL_CONVERSATION_ORDER)), ConversationOrder::NewestOnTop);
        assert!(store.get_bool(MAIL_CONVERSATION_INCLUDE_SENT));
    }

    #[test]
    fn preview_lines_clamps_to_the_supported_zero_to_three_range() {
        assert_eq!(preview_lines(-5), 0);
        assert_eq!(preview_lines(0), 0);
        assert_eq!(preview_lines(1), 1);
        assert_eq!(preview_lines(3), 3);
        assert_eq!(preview_lines(9), MAX_PREVIEW_LINES);
    }

    #[test]
    fn mark_as_read_helpers_map_values_and_clamp_the_delay() {
        assert_eq!(mark_as_read_mode("on-selection-change"), MarkAsReadMode::OnSelectionChange);
        assert_eq!(mark_as_read_mode("when-opened"), MarkAsReadMode::WhenOpened);
        assert_eq!(mark_as_read_mode("after-delay"), MarkAsReadMode::AfterDelay);
        assert_eq!(mark_as_read_mode("never"), MarkAsReadMode::Never);
        assert_eq!(mark_as_read_mode("bogus"), MarkAsReadMode::OnSelectionChange, "unknown values land on the default");
        assert_eq!(mark_as_read_index("on-selection-change"), 0);
        assert_eq!(mark_as_read_index("never"), 3);
        assert_eq!(mark_as_read_index("bogus"), 0);
        assert_eq!(mark_as_read_at(0), "on-selection-change");
        assert_eq!(mark_as_read_at(3), "never");
        assert_eq!(mark_as_read_at(99), "on-selection-change");
        assert_eq!(mark_as_read_delay(0), 1);
        assert_eq!(mark_as_read_delay(5), 5);
        assert_eq!(mark_as_read_delay(999), MAX_MARK_AS_READ_DELAY);
    }

    #[test]
    fn undo_send_helpers_map_delays_and_clamp() {
        assert_eq!(undo_send_index(0), 0);
        assert_eq!(undo_send_index(5), 1);
        assert_eq!(undo_send_index(10), 2);
        assert_eq!(undo_send_index(7), 1, "an unoffered value shows as the default");
        assert_eq!(undo_send_at(0), 0);
        assert_eq!(undo_send_at(2), 10);
        assert_eq!(undo_send_at(99), 5);
        assert_eq!(undo_send_delay(-3), 0);
        assert_eq!(undo_send_delay(30), 10);
    }

    #[test]
    fn untouched_keys_report_the_schema_defaults() {
        let store = resolve();
        assert!(!store.get_bool(MAIL_LOAD_REMOTE_IMAGES));
        assert!(store.get_bool(ANIMATE_TRANSITIONS));
        assert!(store.get_bool(CALENDAR_ALERTS_ENABLED));
        assert!(store.get_bool(BACKGROUND_WALLPAPER_ENABLED));
        assert_eq!(store.get_string(LAST_VIEW_MAILBOX), "");
        assert!(!store.get_bool(LAST_VIEW_OUTBOX));
        assert_eq!(store.get_string(SORT_KEY), "date");
        assert_eq!(store.get_string(ASSISTANT_API_URL), "");
        assert_eq!(store.get_string(ASSISTANT_AGENT), "");
        assert_eq!(store.get_double(BACKGROUND_BRIGHTNESS), 0.75);
        assert_eq!(store.get_string(THEME_ID), "system");
        assert_eq!(store.get_string(ACCENT_COLOR), "");
        assert_eq!(store.get_string(LAYOUT_SPACING), "medium");
        assert_eq!(store.get_string(MARK_AS_READ_MODE), "on-selection-change");
        assert_eq!(store.get_int(MARK_AS_READ_DELAY), 5);
        assert_eq!(store.get_int(PREFETCH_BATCH_INTERVAL_SECONDS), 30);
        assert_eq!(store.get_int(PREFETCH_FOLDER_LIMIT), 200);
        assert_eq!(store.get_int(PREFETCH_BATCH_SIZE), 1);
        assert_eq!(store.get_int(PREFETCH_REFRESH_INTERVAL_MINUTES), 60);
        assert!(!store.get_bool(PREFETCH_AGGRESSIVE));
        assert!(store.get_strv(MAIL_FAVORITES).is_empty());
        assert!(!store.get_bool(MAIL_FAVORITES_CUSTOM_ORDER));
        assert!(store.get_strv(ACCOUNTS_DISABLED).is_empty());
        assert!(store.get_strv(SHORTCUTS).is_empty());
        assert_eq!(store.get_int(CALENDAR_WEEK_START), 0);
        assert_eq!(store.get_strv(CALENDAR_WORK_DAYS), vec!["1", "2", "3", "4", "5"]);
        assert_eq!(store.get_int(CALENDAR_WORK_START), 8);
        assert_eq!(store.get_int(CALENDAR_WORK_END), 18);
        assert_eq!(store.get_string(CALENDAR_PRIMARY_TZ), "");
        assert_eq!(store.get_int(CALENDAR_DEFAULT_REMINDER), -1);
        assert!(!store.get_bool(EDS_MIRROR_CALENDAR));
        assert!(!store.get_bool(EDS_MIRROR_DETAILS));
        assert!(store.get_bool(EDS_ADDRESS_BOOKS));
    }

    #[test]
    fn calendar_preferences_assembly_validates_and_defaults() {
        use chrono::Weekday;
        let store = resolve();
        assert_eq!(store.calendar_preferences(), CalendarPreferences::default(), "a fresh store reads the schema defaults");

        store.set_int(CALENDAR_WEEK_START, 1);
        store.set_strv(CALENDAR_WORK_DAYS, vec!["1".into(), "2".into(), "2".into(), "6".into()]);
        store.set_int(CALENDAR_WORK_START, 9);
        store.set_int(CALENDAR_WORK_END, 17);
        store.set_string(CALENDAR_PRIMARY_TZ, "Europe/Berlin");
        store.set_string(CALENDAR_SECONDARY_TZ, "  ");
        store.set_int(CALENDAR_DEFAULT_REMINDER, 15);
        let prefs = store.calendar_preferences();
        assert_eq!(prefs.week_start, Weekday::Mon);
        assert_eq!(prefs.work_days, vec![Weekday::Mon, Weekday::Tue, Weekday::Sat], "dedup keeps the first occurrence");
        assert_eq!((prefs.work_start, prefs.work_end), (9, 17));
        assert_eq!(prefs.primary_tz, Some(chrono_tz::Europe::Berlin));
        assert_eq!(prefs.secondary_tz, None, "whitespace-only reads as unset");
        store.set_string(CALENDAR_SECONDARY_TZ, "Mars/Olympus_Mons");
        assert_eq!(store.calendar_preferences().secondary_tz, None, "an unknown zone reads as unset");
        store.set_string(CALENDAR_SECONDARY_TZ, " Asia/Kolkata ");
        assert_eq!(store.calendar_preferences().secondary_tz, Some(chrono_tz::Asia::Kolkata));
        assert_eq!(prefs.default_reminder_minutes, Some(15));

        // Out-of-range or inverted values fall back rather than producing a
        // broken grid.
        store.set_int(CALENDAR_WEEK_START, 99);
        store.set_strv(CALENDAR_WORK_DAYS, vec!["9".into(), "x".into()]);
        store.set_int(CALENDAR_WORK_START, 20);
        store.set_int(CALENDAR_WORK_END, 5);
        store.set_int(CALENDAR_DEFAULT_REMINDER, -1);
        let fallback = store.calendar_preferences();
        assert_eq!(fallback.week_start, Weekday::Sun);
        assert_eq!(fallback.work_days, CalendarPreferences::default().work_days);
        assert_eq!((fallback.work_start, fallback.work_end), (8, 18));
        assert_eq!(fallback.default_reminder_minutes, None);
    }

    #[test]
    fn calendar_preset_helpers_round_trip() {
        assert_eq!(work_day_preset_at(0), vec!["1", "2", "3", "4", "5"]);
        assert_eq!(work_day_preset_index(&work_day_preset_at(3)), 3, "every day");
        assert_eq!(work_day_preset_index(&["9".to_string()]), 0, "an unknown set falls back to the default preset");
        assert_eq!(work_day_preset_at(99), work_day_preset_at(0));

        assert_eq!(default_reminder_at(0), -1);
        assert_eq!(default_reminder_at(6), 60);
        assert_eq!(default_reminder_index(15), 4);
        assert_eq!(default_reminder_index(1234), 0, "an unknown value falls back to No reminder");
        assert_eq!(default_reminder_at(99), -1);
    }
}
