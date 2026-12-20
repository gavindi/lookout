//! The composer's To/Cc/Bcc fields: each recipient is a discrete removable
//! chip rather than a run of comma-separated text, with completions offered
//! from the account's address book as you type.
//!
//! Built from stock widgets held in a plain struct rather than a `glib`
//! subclass, matching `MessageListModel` (see the note in `message_list.rs`):
//! the app crate has no GObject subclassing anywhere, and this needs none.
//! Chips are recreated from the canonical address list on every change, the
//! same repopulate-from-truth approach the message list uses.
//!
//! A contact list picked from the address book lands as a single chip showing
//! the list's name, with a `+` toggle that expands it to its member chips
//! (P-05); sending always expands a list to its members.
//!
//! A second "plain" mode (`new_plain`) drops the chips entirely in favour of
//! a single line of comma-separated text, still backed by the same
//! autocomplete popover. It predates the composer's move to chip mode (UX-42)
//! and is retained only for compatibility; contact lists expand to their
//! members inline when picked in this mode.

/// Copyright (C) <2026>  <Gavin Graham & Contributors>
/// Software released under the GPL3 license
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;
use lookout_core::{ContactList, EmailAddress};
use lookout_graph::DirectoryPerson;

/// How many completions the popover offers at once. Enough to be useful,
/// short enough that the list never covers the body editor below it.
const MAX_SUGGESTIONS: usize = 8;

/// One entry the autocomplete/address-book picker can offer: a single address,
/// a contact list (P-05) that expands to its members when inserted, or a
/// directory/GAL person (item 4.7) that isn't a stored contact - kept as its
/// own variant so the picker and People search can render it as a read-only
/// row (4.7.7/4.7.8), while accepting one still commits it as a normal chip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Suggestion {
    Address(EmailAddress),
    List(ContactList),
    Directory(DirectoryPerson),
}

/// The address a directory person contributes when committed, or `None` when
/// the directory entry carries no usable (non-blank) address. The display name
/// rides along so the chip reads `Name <address>`, the same as a contact.
pub(crate) fn directory_person_address(person: &DirectoryPerson) -> Option<EmailAddress> {
    let address = person.address.trim();
    if address.is_empty() {
        return None;
    }
    Some(EmailAddress {
        name: person.name.clone().filter(|name| !name.trim().is_empty()),
        address: address.to_string(),
    })
}

/// A committed recipient. A [`Chip::List`] carries the list's name and its
/// members as address tokens, plus whether the member chips are currently
/// shown; `addresses()`/`text_value()` always expand it to the members.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Chip {
    Address(String),
    List { name: String, members: Vec<String>, expanded: bool },
}

/// Splits a recipient field's text into individual address tokens.
///
/// Commas separate recipients, but not every comma is a separator: RFC 5322
/// display names are routinely `"Lovelace, Ada" <ada@example.com>`, and
/// splitting those naively produces two broken recipients. Commas inside
/// double quotes and inside angle brackets are therefore treated as part of
/// the token. Empty tokens are dropped, so trailing separators and repeated
/// commas are harmless.
pub fn parse_address_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut in_angles = false;

    for ch in text.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            '<' if !in_quotes => {
                in_angles = true;
                current.push(ch);
            }
            '>' if !in_quotes => {
                in_angles = false;
                current.push(ch);
            }
            ',' | ';' if !in_quotes && !in_angles => {
                let token = current.trim();
                if !token.is_empty() {
                    tokens.push(token.to_string());
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    let token = current.trim();
    if !token.is_empty() {
        tokens.push(token.to_string());
    }
    tokens
}

/// The byte index right after the last top-level comma/semicolon in `text`
/// (0 if there is none) - i.e. where the address currently being typed
/// starts. Shares `parse_address_tokens`'s quote/angle-bracket awareness so a
/// display name like `"Lovelace, Ada" <ada@example.com>` isn't split
/// mid-name. Used by plain-mode fields, which have no separate "committed
/// vs. pending" text to consult.
fn current_segment_start(text: &str) -> usize {
    let mut in_quotes = false;
    let mut in_angles = false;
    let mut start = 0;
    for (i, ch) in text.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '<' if !in_quotes => in_angles = true,
            '>' if !in_quotes => in_angles = false,
            ',' | ';' if !in_quotes && !in_angles => start = i + ch.len_utf8(),
            _ => {}
        }
    }
    start
}

/// The bare addr-spec inside a token: `Ada <ada@example.com>` yields
/// `ada@example.com`, a bare address yields itself. Used for both validation
/// and what actually goes into the message's recipient list.
pub fn address_of(token: &str) -> &str {
    match (token.rfind('<'), token.rfind('>')) {
        (Some(open), Some(close)) if close > open + 1 => token[open + 1..close].trim(),
        _ => token.trim(),
    }
}

/// Whether a token carries something usable as an address. Deliberately
/// shallow (exactly one `@`, a non-empty local part, a dotted domain),
/// because this only drives a visual warning on the chip, never a refusal
/// to accept what was typed. The server is the real authority on whether an
/// address exists, and over-strict client validation that rejects a valid
/// but unusual address is worse than a chip that looks fine and bounces.
pub fn is_plausible_address(token: &str) -> bool {
    let address = address_of(token);
    let mut parts = address.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !local.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.') && !domain.contains(' ')
}

/// Produces completions for a partially typed recipient, delivered to the
/// given callback rather than returned directly: the window's mail-history
/// half of the lookup is an off-thread cache read (see `spawn_cache_read`),
/// so results don't arrive on the same call stack. Supplied by the window,
/// which owns the per-account cache handle the addresses come from - this
/// module never touches storage itself.
///
/// Deliberately multi-shot: the callback may be handed results more than once
/// for one prefix. The directory half of the lookup (item 4.7.6) is a network
/// round trip, so stored contacts are delivered at once and the merged
/// stored-plus-directory result follows when the directory answers; later
/// deliveries replace earlier ones, and the keystroke generation guard in
/// `refresh_suggestions` drops anything from a prefix the user has typed past.
pub type SuggestionSource = Rc<dyn Fn(&str, Rc<dyn Fn(Vec<Suggestion>)>)>;

/// A recipient field. Cheap to clone; clones share the same chips and entry.
#[derive(Clone)]
pub struct RecipientEntry {
    root: gtk::Box,
    /// Where suffix widgets land - the To row's Cc/Bcc reveal buttons (and,
    /// in plain mode, the To button) via `add_header_suffix`. In chip mode
    /// this is the title row above the chips; in plain mode there is no
    /// separate title row, so it's `root` itself.
    header: gtk::Box,
    /// Wraps chips onto further lines as they accumulate, with the text entry
    /// as the final child so typing always continues after the last chip.
    /// `None` in plain mode, which has no chips to wrap.
    flow: Option<gtk::FlowBox>,
    entry: gtk::Text,
    /// Chip mode: whether pills are rendered, with `tokens` as the
    /// canonical committed list. Plain mode: a single line of raw text -
    /// `entry`'s text is the only state, `tokens` stays empty and unused.
    plain: bool,
    /// The canonical contents, in the order the user entered them. The chip
    /// widgets are rebuilt from this, never read back out of. `Chip::List`
    /// members are stored as address tokens and expanded on send. Unused in
    /// plain mode.
    tokens: Rc<RefCell<Vec<Chip>>>,
    popover: gtk::Popover,
    suggestion_list: gtk::ListBox,
    suggestions: Rc<RefCell<Vec<Suggestion>>>,
    source: Rc<RefCell<Option<SuggestionSource>>>,
    /// Bumped on every `refresh_suggestions` call; a `source` reply is
    /// applied only if it's still the most recent request when it lands, so
    /// a keystroke that arrives while an earlier lookup is still in flight
    /// can't have its results overwritten by that stale reply afterward.
    suggestion_generation: Rc<Cell<u64>>,
    /// Fired whenever the recipient set may have changed - a chip committed
    /// or removed, or the entry text edited. The event editor uses it to keep
    /// its footer action label ("Save" / "Send") in step with whether the
    /// event has attendees, and its Scheduling Assistant to refresh. Every
    /// registered callback runs; a single slot let the second registration
    /// silently replace the first.
    changed: Rc<RefCell<Vec<AddressesChangedCallback>>>,
    /// Optional per-chip person hook (Phase 4.2 / UX-67): called with each
    /// chip's name label and address so the caller can attach the profile-card
    /// trigger. Unset by default (chip mode is otherwise inert).
    person_card: Rc<RefCell<Option<PersonCardHook>>>,
}

/// A [`RecipientEntry`] that doesn't keep its widgets alive: what the field's
/// own handlers capture. They sit on the field's widgets (the entry, the
/// completion list, each chip's buttons), so a full clone in them was a
/// reference cycle that kept every closed composer's To/Cc/Bcc fields alive
/// (MEMORY_OPTIMISATION1.md finding 6). The widget-free state is shared
/// strongly, so the field behaves the same while it exists.
#[derive(Clone)]
struct WeakRecipientEntry {
    root: glib::WeakRef<gtk::Box>,
    header: glib::WeakRef<gtk::Box>,
    flow: Option<glib::WeakRef<gtk::FlowBox>>,
    entry: glib::WeakRef<gtk::Text>,
    plain: bool,
    tokens: Rc<RefCell<Vec<Chip>>>,
    popover: glib::WeakRef<gtk::Popover>,
    suggestion_list: glib::WeakRef<gtk::ListBox>,
    suggestions: Rc<RefCell<Vec<Suggestion>>>,
    source: Rc<RefCell<Option<SuggestionSource>>>,
    suggestion_generation: Rc<Cell<u64>>,
    changed: Rc<RefCell<Vec<AddressesChangedCallback>>>,
    person_card: Rc<RefCell<Option<PersonCardHook>>>,
}

impl WeakRecipientEntry {
    /// The field again, while its widgets are alive.
    fn upgrade(&self) -> Option<RecipientEntry> {
        let flow = match &self.flow {
            Some(flow) => Some(flow.upgrade()?),
            None => None,
        };
        Some(RecipientEntry {
            root: self.root.upgrade()?,
            header: self.header.upgrade()?,
            flow,
            entry: self.entry.upgrade()?,
            plain: self.plain,
            tokens: self.tokens.clone(),
            popover: self.popover.upgrade()?,
            suggestion_list: self.suggestion_list.upgrade()?,
            suggestions: self.suggestions.clone(),
            source: self.source.clone(),
            suggestion_generation: self.suggestion_generation.clone(),
            changed: self.changed.clone(),
            person_card: self.person_card.clone(),
        })
    }
}

/// How a field is laid out (see the constructors).
enum Layout<'a> {
    /// `new_plain`: one line of comma-separated text after an optional caption.
    #[cfg_attr(not(test), allow(dead_code))]
    Plain(&'a str),
    /// `new`: a header row (an optional title, then any suffixes) above the
    /// chips.
    Stacked(&'a str),
    /// `new_inline`: one line - the leading widget, the chips, the suffixes.
    Inline(&'a gtk::Widget),
}

/// Callback slot for [`RecipientEntry::set_person_card_hook`]: the chip's
/// name label and the address behind it.
pub type PersonCardHook = Rc<dyn Fn(&gtk::Label, &EmailAddress)>;

/// Callback slot for [`RecipientEntry::connect_addresses_changed`] - named so
/// the field's type reads as a sentence rather than four nested generics.
type AddressesChangedCallback = Rc<dyn Fn()>;

impl RecipientEntry {
    /// A chip-mode field: each recipient is a removable pill. Used by the
    /// calendar event editor's attendees field.
    pub fn new(title: &str) -> Self {
        Self::build(Layout::Stacked(title))
    }

    /// A chip-mode field on one line, the composer's To/Cc/Bcc layout:
    /// `leading` (the field's address-book button, which also labels it)
    /// first, then the chips and the text entry over an underline, then the
    /// suffix box `add_header_suffix` fills (the To line's Cc/Bcc links).
    pub fn new_inline(leading: &impl IsA<gtk::Widget>) -> Self {
        Self::build(Layout::Inline(leading.as_ref()))
    }

    /// A plain-line field: recipients are raw comma-separated text, no
    /// chips. An empty `title` omits the caption label. Kept for test
    /// coverage of the plain path; the composer and event editor both use
    /// chip mode now (UX-42).
    #[cfg(test)]
    pub fn new_plain(title: &str) -> Self {
        Self::build(Layout::Plain(title))
    }

    fn build(layout: Layout<'_>) -> Self {
        let entry = gtk::Text::builder().hexpand(true).width_request(120).build();
        let plain = matches!(layout, Layout::Plain(_));

        let (root, header, flow) = if let Layout::Inline(leading) = layout {
            let flow = gtk::FlowBox::builder()
                .selection_mode(gtk::SelectionMode::None)
                .row_spacing(4)
                .column_spacing(4)
                .min_children_per_line(1)
                .max_children_per_line(64)
                .homogeneous(false)
                .hexpand(true)
                .valign(gtk::Align::Center)
                .build();
            flow.append(&entry);
            // A click anywhere along the line - between chips, or past the
            // last one - puts the cursor in the entry, so the whole underline
            // reads as the place to type. Weak: the gesture sits on the flow,
            // which the entry's parent chain keeps alive.
            let click = gtk::GestureClick::new();
            {
                let entry = entry.downgrade();
                click.connect_released(move |_, _, _, _| {
                    if let Some(entry) = entry.upgrade() {
                        entry.grab_focus();
                    }
                });
            }
            flow.add_controller(click);
            let header = gtk::Box::builder().orientation(gtk::Orientation::Horizontal).spacing(2).valign(gtk::Align::Start).build();
            let root = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(8)
                .css_classes(["recipient-field-inline"])
                .build();
            leading.set_valign(gtk::Align::Start);
            root.append(leading);
            root.append(&flow);
            root.append(&header);
            (root, header, Some(flow))
        } else if let Layout::Plain(title) = layout {
            let root = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(6)
                .css_classes(["recipient-field"])
                .build();
            if title.is_empty() {
                entry.set_placeholder_text(Some("Recipients"));
            } else {
                let caption = gtk::Label::builder().label(title).css_classes(["caption", "dim-label"]).valign(gtk::Align::Center).build();
                crate::privacy::mark_ui(&caption);
                root.append(&caption);
            }
            root.append(&entry);
            let header = root.clone();
            (root, header, None)
        } else {
            let Layout::Stacked(title) = layout else {
                unreachable!("plain and inline are handled above")
            };
            let header = gtk::Box::builder().orientation(gtk::Orientation::Horizontal).spacing(6).build();
            // An empty title is omitted: the compose To row labels itself via
            // the To button placed in this header with `add_header_suffix`.
            if !title.is_empty() {
                let title_label = gtk::Label::builder().label(title).xalign(0.0).hexpand(true).css_classes(["caption", "dim-label"]).build();
                crate::privacy::mark_ui(&title_label);
                header.append(&title_label);
            }

            let flow = gtk::FlowBox::builder()
                .selection_mode(gtk::SelectionMode::None)
                .row_spacing(4)
                .column_spacing(4)
                .min_children_per_line(1)
                .max_children_per_line(64)
                .homogeneous(false)
                .build();
            flow.append(&entry);

            let root = gtk::Box::builder()
                .orientation(gtk::Orientation::Vertical)
                .spacing(2)
                .css_classes(["recipient-field"])
                .build();
            root.append(&header);
            root.append(&flow);
            (root, header, Some(flow))
        };

        let suggestion_list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::Single).build();
        let scroller = gtk::ScrolledWindow::builder()
            .child(&suggestion_list)
            .propagate_natural_height(true)
            .propagate_natural_width(true)
            .max_content_height(220)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        let popover = gtk::Popover::builder()
            .child(&scroller)
            .position(gtk::PositionType::Bottom)
            // Autohide would take the keyboard focus off the entry the moment
            // the popover appeared, so the next keystroke would go nowhere.
            // Visibility is managed by hand instead.
            .autohide(false)
            .has_arrow(false)
            .build();
        popover.set_parent(&entry);
        // GTK only unparents a widget's own children when it is disposed, so
        // the popover (a child we added) is detached here, or it outlives the
        // field with the parent's reference never released.
        {
            let popover = popover.downgrade();
            entry.connect_destroy(move |_| {
                if let Some(popover) = popover.upgrade() {
                    popover.unparent();
                }
            });
        }

        let this = RecipientEntry {
            root,
            header,
            flow,
            entry,
            plain,
            tokens: Rc::new(RefCell::new(Vec::new())),
            popover,
            suggestion_list,
            suggestions: Rc::new(RefCell::new(Vec::new())),
            source: Rc::new(RefCell::new(None)),
            suggestion_generation: Rc::new(Cell::new(0)),
            changed: Rc::new(RefCell::new(Vec::new())),
            person_card: Rc::new(RefCell::new(None)),
        };
        this.connect_handlers();
        this
    }

    /// The widget to pack into the composer.
    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// Installs a per-chip person hook (Phase 4.2 / UX-67): every chip built
    /// from now on calls `hook` with its name label and address, so the caller
    /// can attach the profile-card trigger. Set before any chips exist (the
    /// field is created blank and prefilled afterwards) so every chip gets it.
    pub fn set_person_card_hook(&self, hook: PersonCardHook) {
        *self.person_card.borrow_mut() = Some(hook);
    }

    /// Moves keyboard focus into the field's text entry - for a Cc/Bcc line
    /// the composer has just revealed, so typing can start at once.
    pub fn grab_entry_focus(&self) {
        self.entry.grab_focus();
    }

    /// Appends a widget after the entry, right-aligned by the entry's
    /// `hexpand`. The composer uses this for the To row's To/Cc/Bcc buttons.
    pub fn add_header_suffix(&self, widget: &impl IsA<gtk::Widget>) {
        self.header.append(widget);
    }

    /// Replaces the field's contents from a comma-separated string - how
    /// `ComposePrefill` carries Reply/Reply-All/Forward recipients.
    pub fn set_from_text(&self, text: &str) {
        if self.plain {
            self.entry.set_text(text);
            return;
        }
        *self.tokens.borrow_mut() = parse_address_tokens(text).into_iter().map(Chip::Address).collect();
        self.rebuild_chips();
        self.notify_changed();
    }

    /// Every recipient, including anything still being typed but not yet
    /// committed to a chip - a Send click must not silently drop a
    /// half-entered address just because the user didn't press Enter. Contact
    /// list chips expand to their members.
    pub fn addresses(&self) -> Vec<String> {
        if self.plain {
            return parse_address_tokens(&self.entry.text());
        }
        let mut out: Vec<String> = Vec::new();
        for chip in self.tokens.borrow().iter() {
            match chip {
                Chip::Address(token) => out.push(token.clone()),
                Chip::List { members, .. } => out.extend(members.iter().cloned()),
            }
        }
        let pending = self.entry.text().trim().to_string();
        if !pending.is_empty() {
            out.extend(parse_address_tokens(&pending));
        }
        out
    }

    /// The field as one comma-separated string, for the draft snapshot's
    /// change detection.
    pub fn text_value(&self) -> String {
        self.addresses().join(", ")
    }

    pub fn set_suggestion_source(&self, source: SuggestionSource) {
        *self.source.borrow_mut() = Some(source);
    }

    /// Registers the callback fired whenever the recipient set may have
    /// changed: a keystroke in the entry, a token committed to a chip, a chip
    /// removed, or the contents replaced programmatically. Callbacks add up:
    /// each one registered runs, until [`clear_addresses_changed`](Self::clear_addresses_changed).
    pub fn connect_addresses_changed<F: Fn() + 'static>(&self, f: F) {
        self.changed.borrow_mut().push(Rc::new(f));
    }

    /// Drops every callback registered with
    /// [`connect_addresses_changed`](Self::connect_addresses_changed) - for a
    /// form closing down, whose callbacks capture its own widgets (often this
    /// very field, which stores them: an `Rc` cycle nothing else breaks).
    pub fn clear_addresses_changed(&self) {
        self.changed.borrow_mut().clear();
    }

    fn notify_changed(&self) {
        // Cloned out first: a callback may read the field, or register or
        // clear callbacks, while they run.
        let changed = self.changed.borrow().clone();
        for changed in changed {
            changed();
        }
    }

    /// Commits whatever is typed, then reports the tokens. Called by Send so
    /// the field ends up visually consistent with what was actually sent.
    /// A no-op in plain mode - the entry's text is already canonical, there's
    /// no separate chip step to finalize.
    pub fn commit_pending(&self) {
        if !self.plain {
            self.commit_entry_text();
        }
    }

    /// Appends addresses not already present (case-insensitive on the bare
    /// address) to the field - used by the compose window's To button after
    /// picking contacts from the address book.
    pub fn append_addresses(&self, addrs: &[EmailAddress]) {
        if addrs.is_empty() {
            return;
        }
        if self.plain {
            let existing: Vec<String> = self.addresses().iter().map(|t| address_of(t).to_lowercase()).collect();
            let mut text = self.entry.text().trim_end().trim_end_matches(',').trim_end().to_string();
            for addr in addrs {
                if existing.contains(&addr.address.to_lowercase()) {
                    continue;
                }
                if !text.is_empty() {
                    text.push_str(", ");
                }
                text.push_str(&token_for(addr));
            }
            self.entry.set_text(&text);
            self.entry.set_position(-1);
            self.popover.popdown();
            return;
        }
        let existing: Vec<String> = self.addresses().iter().map(|t| address_of(t).to_lowercase()).collect();
        {
            let mut tokens = self.tokens.borrow_mut();
            for addr in addrs {
                if existing.contains(&addr.address.to_lowercase()) {
                    continue;
                }
                tokens.push(Chip::Address(token_for(addr)));
            }
        }
        self.rebuild_chips();
        self.notify_changed();
    }

    /// Appends whatever the address-book picker returned - addresses as chips,
    /// contact lists as a single list chip (or, in plain mode, as their
    /// expanded member addresses). Deduplicates addresses case-insensitively.
    pub fn append_suggestions(&self, suggestions: &[Suggestion]) {
        if suggestions.is_empty() {
            return;
        }
        let addresses: Vec<EmailAddress> = suggestions
            .iter()
            .filter_map(|suggestion| match suggestion {
                Suggestion::Address(address) => Some(address.clone()),
                Suggestion::Directory(person) => directory_person_address(person),
                Suggestion::List(_) => None,
            })
            .collect();
        self.append_addresses(&addresses);

        let lists: Vec<&ContactList> = suggestions
            .iter()
            .filter_map(|suggestion| match suggestion {
                Suggestion::List(list) => Some(list),
                Suggestion::Address(_) | Suggestion::Directory(_) => None,
            })
            .collect();
        if lists.is_empty() {
            return;
        }
        if self.plain {
            let members: Vec<EmailAddress> = lists.iter().flat_map(|list| list.members.iter().cloned()).collect();
            self.append_addresses(&members);
            return;
        }
        {
            let mut tokens = self.tokens.borrow_mut();
            for list in lists {
                tokens.push(Chip::List {
                    name: list.name.clone(),
                    members: list.members.iter().map(token_for).collect(),
                    expanded: false,
                });
            }
        }
        self.rebuild_chips();
        self.notify_changed();
    }

    /// A handle for the field's own handlers (see [`WeakRecipientEntry`]).
    fn downgrade(&self) -> WeakRecipientEntry {
        WeakRecipientEntry {
            root: self.root.downgrade(),
            header: self.header.downgrade(),
            flow: self.flow.as_ref().map(|flow| flow.downgrade()),
            entry: self.entry.downgrade(),
            plain: self.plain,
            tokens: self.tokens.clone(),
            popover: self.popover.downgrade(),
            suggestion_list: self.suggestion_list.downgrade(),
            suggestions: self.suggestions.clone(),
            source: self.source.clone(),
            suggestion_generation: self.suggestion_generation.clone(),
            changed: self.changed.clone(),
            person_card: self.person_card.clone(),
        }
    }

    fn connect_handlers(&self) {
        // Enter commits either the highlighted completion or the typed text.
        // Chip mode turns it into a chip; plain mode normalizes the trailing
        // text into "address, " so every address added - typed and
        // confirmed, or picked from the popover - ends up comma-separated
        // from whatever comes next.
        {
            let this = self.downgrade();
            self.entry.connect_activate(move |_| {
                let Some(this) = this.upgrade() else { return };
                if this.take_selected_suggestion() {
                    return;
                }
                if this.plain {
                    this.finish_plain_segment();
                } else {
                    this.commit_entry_text();
                }
            });
        }

        // Chip mode: typing a separator commits the token before it, so
        // pasting "a@x.com, b@y.com" lands as two chips without any
        // keypress. Plain mode: suggestions are always keyed to just the
        // segment currently being typed (the text after the last top-level
        // comma/semicolon), since there's no separate pending-text buffer to
        // consult.
        {
            let this = self.downgrade();
            self.entry.connect_changed(move |entry| {
                let Some(this) = this.upgrade() else { return };
                this.notify_changed();
                let text = entry.text().to_string();
                if this.plain {
                    let start = current_segment_start(&text);
                    let segment = text[start..].trim_start().to_string();
                    this.refresh_suggestions(&segment);
                    return;
                }
                if text.contains(',') || text.contains(';') {
                    this.commit_entry_text();
                    return;
                }
                this.refresh_suggestions(&text);
            });
        }

        {
            let this = self.downgrade();
            let keys = gtk::EventControllerKey::new();
            keys.connect_key_pressed(move |_, key, _, _| {
                let Some(this) = this.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                match key {
                    gtk::gdk::Key::BackSpace if !this.plain && this.entry.text().is_empty() => {
                        this.tokens.borrow_mut().pop();
                        this.rebuild_chips();
                        this.notify_changed();
                        glib::Propagation::Stop
                    }
                    // Tab would otherwise move focus with a token half-entered
                    // (chip mode) or a completion left un-accepted (plain mode).
                    gtk::gdk::Key::Tab if !this.plain && !this.entry.text().trim().is_empty() => {
                        this.commit_entry_text();
                        glib::Propagation::Stop
                    }
                    gtk::gdk::Key::Tab if this.plain && this.popover.is_visible() => {
                        this.take_selected_suggestion();
                        glib::Propagation::Stop
                    }
                    // Tabbing away from a manually typed (not suggestion-picked)
                    // address still comma-separates it, same as Enter - but lets
                    // focus actually move on, unlike Enter.
                    gtk::gdk::Key::Tab if this.plain && !this.entry.text().trim().is_empty() => {
                        this.finish_plain_segment();
                        glib::Propagation::Proceed
                    }
                    gtk::gdk::Key::Down => {
                        this.move_suggestion_selection(1);
                        glib::Propagation::Stop
                    }
                    gtk::gdk::Key::Up => {
                        this.move_suggestion_selection(-1);
                        glib::Propagation::Stop
                    }
                    gtk::gdk::Key::Escape if this.popover.is_visible() => {
                        this.popover.popdown();
                        glib::Propagation::Stop
                    }
                    _ => glib::Propagation::Proceed,
                }
            });
            self.entry.add_controller(keys);
        }

        // Clicking a completion is equivalent to highlighting it and pressing
        // Enter.
        {
            let this = self.downgrade();
            self.suggestion_list.connect_row_activated(move |_, row| {
                if let Some(this) = this.upgrade() {
                    this.accept_suggestion(row.index());
                }
            });
        }

        // A field that loses focus mid-token keeps the text (it still counts
        // via `addresses()`), but the completion list must not linger over
        // whatever the user moved on to.
        {
            let popover = self.popover.clone();
            let focus = gtk::EventControllerFocus::new();
            focus.connect_leave(move |_| popover.popdown());
            self.entry.add_controller(focus);
        }
    }

    /// Turns the entry's current text into chips. Chip mode only.
    fn commit_entry_text(&self) {
        let text = self.entry.text().to_string();
        let tokens = parse_address_tokens(&text);
        if tokens.is_empty() {
            // Nothing usable (empty, or just separators) - clear the leftovers
            // so a stray comma doesn't sit in the field forever.
            if !text.trim().is_empty() {
                self.entry.set_text("");
            }
            return;
        }
        self.tokens.borrow_mut().extend(tokens.into_iter().map(Chip::Address));
        self.entry.set_text("");
        self.popover.popdown();
        self.rebuild_chips();
        self.notify_changed();
    }

    /// Plain mode's counterpart to `commit_entry_text`: normalizes the
    /// entry's trailing text into `"...address, "` so an address the user
    /// typed and confirmed (Enter/Tab), not just one picked from the
    /// popover or the address-book picker, still ends up comma-separated
    /// from whatever comes next. A no-op on empty/whitespace-only text.
    fn finish_plain_segment(&self) {
        let trimmed = self.entry.text().trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        let mut text = trimmed.trim_end_matches(',').trim_end().to_string();
        text.push_str(", ");
        self.entry.set_text(&text);
        self.entry.set_position(-1);
        self.popover.popdown();
    }

    /// Rebuilds every chip from `tokens`. Wholesale rather than incremental:
    /// the list is a handful of items, and rebuilding keeps the widgets and
    /// the canonical list impossible to desynchronise. Chip mode only.
    fn rebuild_chips(&self) {
        let Some(flow) = &self.flow else { return };
        // Drop every child but the one wrapping the text entry - it's the
        // only `gtk::Text` in the flow, which is what identifies it.
        let mut child = flow.first_child();
        while let Some(widget) = child {
            let next = widget.next_sibling();
            let holds_entry = widget.downcast_ref::<gtk::FlowBoxChild>().and_then(|c| c.child()).is_some_and(|c| c.is::<gtk::Text>());
            if !holds_entry {
                flow.remove(&widget);
            }
            child = next;
        }
        // Everything except the entry is gone; re-insert chips ahead of it.
        // An expanded list contributes its member chips right after its own
        // list chip.
        let chips = self.tokens.borrow().clone();
        let mut position = 0i32;
        for (index, chip) in chips.iter().enumerate() {
            match chip {
                Chip::Address(token) => {
                    let widget = self.build_address_chip(index, token);
                    flow.insert(&widget, position);
                    position += 1;
                }
                Chip::List { name, members, expanded } => {
                    let widget = self.build_list_chip(index, name, members, *expanded);
                    flow.insert(&widget, position);
                    position += 1;
                    if *expanded {
                        for (member_index, member) in members.iter().enumerate() {
                            let widget = self.build_list_member_chip(index, member_index, member);
                            flow.insert(&widget, position);
                            position += 1;
                        }
                    }
                }
            }
        }
    }

    fn build_address_chip(&self, index: usize, token: &str) -> gtk::Box {
        let label = gtk::Label::builder()
            .label(chip_label(token))
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .max_width_chars(28)
            .build();
        // Recipient name/address: blurred by privacy mode.
        crate::privacy::mark(&label);
        let remove = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .css_classes(["flat", "circular", "recipient-chip-remove"])
            .tooltip_text("Remove recipient")
            .build();
        {
            let this = self.downgrade();
            remove.connect_clicked(move |_| {
                let Some(this) = this.upgrade() else { return };
                // Read the index at click time from the position the chip was
                // built at: a rebuild recreates every chip, so a handler can
                // never outlive its own row.
                let mut tokens = this.tokens.borrow_mut();
                if index < tokens.len() {
                    tokens.remove(index);
                }
                drop(tokens);
                this.rebuild_chips();
                this.notify_changed();
            });
        }

        let chip = gtk::Box::builder().orientation(gtk::Orientation::Horizontal).spacing(2).build();
        chip.add_css_class("recipient-chip");
        if !is_plausible_address(token) {
            // Flagged, not rejected - see `is_plausible_address`.
            chip.add_css_class("recipient-chip-invalid");
            chip.set_tooltip_text(Some("This doesn't look like an email address"));
        } else {
            chip.set_tooltip_text(Some(address_of(token)));
        }
        chip.append(&label);
        chip.append(&remove);
        // The profile-card trigger (Phase 4.2 / UX-67), when a caller installed
        // one: hovering or clicking the chip's name opens the person's card.
        let person_card = self.person_card.borrow().clone();
        if let Some(hook) = person_card {
            if is_plausible_address(token) {
                hook(
                    &label,
                    &EmailAddress {
                        name: None,
                        address: address_of(token).to_string(),
                    },
                );
            }
        }
        chip
    }

    /// The chip for a contact list: the list's name and member count, a `+`/`−`
    /// toggle that expands the member chips, and a remove button that drops the
    /// whole list.
    fn build_list_chip(&self, index: usize, name: &str, members: &[String], expanded: bool) -> gtk::Box {
        let label = gtk::Label::builder()
            .label(format!("{name} ({})", members.len()))
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .max_width_chars(32)
            .build();
        // A contact list's name: blurred by privacy mode.
        crate::privacy::mark(&label);
        let toggle = gtk::Button::builder()
            .icon_name(if expanded { "pan-down-symbolic" } else { "pan-end-symbolic" })
            .css_classes(["flat", "circular", "recipient-chip-toggle"])
            .tooltip_text(if expanded { "Collapse contact list" } else { "Expand contact list" })
            .build();
        {
            let this = self.downgrade();
            toggle.connect_clicked(move |_| {
                let Some(this) = this.upgrade() else { return };
                let mut tokens = this.tokens.borrow_mut();
                if let Some(Chip::List { expanded, .. }) = tokens.get_mut(index) {
                    *expanded = !*expanded;
                }
                drop(tokens);
                this.rebuild_chips();
            });
        }
        let remove = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .css_classes(["flat", "circular", "recipient-chip-remove"])
            .tooltip_text("Remove contact list")
            .build();
        {
            let this = self.downgrade();
            remove.connect_clicked(move |_| {
                let Some(this) = this.upgrade() else { return };
                let mut tokens = this.tokens.borrow_mut();
                if index < tokens.len() {
                    tokens.remove(index);
                }
                drop(tokens);
                this.rebuild_chips();
                this.notify_changed();
            });
        }

        let chip = gtk::Box::builder().orientation(gtk::Orientation::Horizontal).spacing(2).build();
        chip.add_css_class("recipient-chip");
        chip.add_css_class("recipient-chip-list");
        chip.set_tooltip_text(Some(name));
        chip.append(&label);
        chip.append(&toggle);
        chip.append(&remove);
        chip
    }

    /// A member chip shown under an expanded contact list. Removing it drops
    /// that member from the list (not the list itself).
    fn build_list_member_chip(&self, list_index: usize, member_index: usize, token: &str) -> gtk::Box {
        let label = gtk::Label::builder()
            .label(chip_label(token))
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .max_width_chars(28)
            .build();
        // A contact-list member's name/address: blurred by privacy mode.
        crate::privacy::mark(&label);
        let remove = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .css_classes(["flat", "circular", "recipient-chip-remove"])
            .tooltip_text("Remove from list")
            .build();
        {
            let this = self.downgrade();
            remove.connect_clicked(move |_| {
                let Some(this) = this.upgrade() else { return };
                let mut tokens = this.tokens.borrow_mut();
                if let Some(Chip::List { members, .. }) = tokens.get_mut(list_index) {
                    if member_index < members.len() {
                        members.remove(member_index);
                    }
                }
                drop(tokens);
                this.rebuild_chips();
                this.notify_changed();
            });
        }

        let chip = gtk::Box::builder().orientation(gtk::Orientation::Horizontal).spacing(2).build();
        chip.add_css_class("recipient-chip");
        chip.add_css_class("recipient-chip-member");
        chip.set_tooltip_text(Some(address_of(token)));
        chip.append(&label);
        chip.append(&remove);
        chip
    }

    /// Dispatches a suggestion lookup for `prefix` and, once it answers,
    /// applies the result - unless a later keystroke has since dispatched a
    /// newer one, per `suggestion_generation`.
    fn refresh_suggestions(&self, prefix: &str) {
        let prefix = prefix.trim().to_string();
        let generation = self.suggestion_generation.get() + 1;
        self.suggestion_generation.set(generation);

        let source = self.source.borrow().clone();
        let Some(source) = source else {
            self.apply_suggestions(generation, Vec::new());
            return;
        };
        // An empty field offering the whole address book would pop a list
        // over the composer the instant it opened.
        if prefix.is_empty() {
            self.apply_suggestions(generation, Vec::new());
            return;
        }
        let this = self.downgrade();
        // Multi-shot: a `source` may deliver the stored-contact half at once
        // and the merged stored-plus-directory result afterwards. Both carry
        // the same generation, so the later delivery simply rebuilds the list.
        // Weak, so a slow lookup can't keep a closed field alive.
        source(
            &prefix,
            Rc::new(move |matches| {
                if let Some(this) = this.upgrade() {
                    this.apply_suggestions(generation, matches);
                }
            }),
        );
    }

    /// The "apply results to the popover" half of a suggestion lookup,
    /// separated from `refresh_suggestions` so it can run either immediately
    /// (empty prefix, no source) or later, once an async `source` reply
    /// lands.
    fn apply_suggestions(&self, generation: u64, matches: Vec<Suggestion>) {
        // A keystroke since this lookup started has already dispatched (and
        // possibly already applied) a newer one - this reply is stale.
        if self.suggestion_generation.get() != generation {
            return;
        }

        // Anything already entered is not a useful suggestion. `addresses()`
        // covers both modes: chip mode's committed tokens plus any pending
        // text, and plain mode's whole entry. Lists carry no address of their
        // own, so they are never filtered out here.
        let existing: Vec<String> = self.addresses().iter().map(|t| address_of(t).to_lowercase()).collect();
        let matches: Vec<Suggestion> = matches
            .into_iter()
            .filter(|m| match m {
                Suggestion::Address(address) => !existing.contains(&address.address.to_lowercase()),
                Suggestion::Directory(person) => directory_person_address(person).is_some_and(|address| !existing.contains(&address.address.to_lowercase())),
                Suggestion::List(_) => true,
            })
            .take(MAX_SUGGESTIONS)
            .collect();

        while let Some(row) = self.suggestion_list.first_child() {
            self.suggestion_list.remove(&row);
        }
        if matches.is_empty() {
            self.popover.popdown();
            *self.suggestions.borrow_mut() = Vec::new();
            return;
        }
        for candidate in &matches {
            let row = gtk::Label::builder()
                .label(suggestion_label(candidate))
                .xalign(0.0)
                .margin_top(4)
                .margin_bottom(4)
                .margin_start(8)
                .margin_end(8)
                .build();
            // Autocomplete suggestions name people/addresses: blurred by
            // privacy mode.
            crate::privacy::mark(&row);
            self.suggestion_list.append(&row);
        }
        *self.suggestions.borrow_mut() = matches;
        self.suggestion_list.unselect_all();
        self.popover.popup();
    }

    fn move_suggestion_selection(&self, delta: i32) {
        if !self.popover.is_visible() {
            return;
        }
        let count = self.suggestions.borrow().len() as i32;
        if count == 0 {
            return;
        }
        let current = self.suggestion_list.selected_row().map(|r| r.index()).unwrap_or(-1);
        let next = (current + delta).rem_euclid(count);
        if let Some(row) = self.suggestion_list.row_at_index(next) {
            self.suggestion_list.select_row(Some(&row));
        }
    }

    /// Commits the highlighted completion, if there is one. Returns whether
    /// it did, so Enter can fall through to committing the typed text.
    fn take_selected_suggestion(&self) -> bool {
        if !self.popover.is_visible() {
            return false;
        }
        let Some(index) = self.suggestion_list.selected_row().map(|r| r.index()) else {
            return false;
        };
        self.accept_suggestion(index)
    }

    fn accept_suggestion(&self, index: i32) -> bool {
        let Some(candidate) = self.suggestions.borrow().get(index.max(0) as usize).cloned() else {
            return false;
        };
        match candidate {
            Suggestion::Address(address) => self.commit_address(&address),
            Suggestion::Directory(person) => {
                if let Some(address) = directory_person_address(&person) {
                    self.commit_address(&address);
                }
            }
            Suggestion::List(list) => {
                let members: Vec<String> = list.members.iter().map(token_for).collect();
                if self.plain {
                    self.replace_current_segment(&members.join(", "));
                } else {
                    self.tokens.borrow_mut().push(Chip::List {
                        name: list.name,
                        members,
                        expanded: false,
                    });
                    self.entry.set_text("");
                    self.rebuild_chips();
                }
            }
        }
        self.popover.popdown();
        true
    }

    /// Commits one address as a chip (or, in plain mode, as the current
    /// segment). Shared by the `Address` and `Directory` suggestions, which
    /// both resolve to a single address once accepted.
    fn commit_address(&self, address: &EmailAddress) {
        if self.plain {
            self.replace_current_segment(&token_for(address));
        } else {
            self.tokens.borrow_mut().push(Chip::Address(token_for(address)));
            self.entry.set_text("");
            self.rebuild_chips();
        }
    }

    /// Plain mode only: swaps the segment currently being typed (the text
    /// after the last top-level comma/semicolon) for the accepted
    /// completion, and parks the caret at the end so typing continues into a
    /// fresh segment.
    fn replace_current_segment(&self, token: &str) {
        let text = self.entry.text().to_string();
        let start = current_segment_start(&text);
        let mut new_text = text[..start].to_string();
        // `start` lands right after the separator itself (see
        // `current_segment_start`), before any space that followed it in the
        // replaced segment - so a preceding recipient needs its own space
        // reinstated here, or the result reads "a@x.com,b@y.com".
        if !new_text.is_empty() && !new_text.ends_with(' ') {
            new_text.push(' ');
        }
        new_text.push_str(token);
        new_text.push_str(", ");
        self.entry.set_text(&new_text);
        self.entry.set_position(-1);
    }
}

/// What a chip shows: the display name when there is one, since a column of
/// full `Name <address>` tokens is unreadable at chip width.
fn chip_label(token: &str) -> &str {
    let address = address_of(token);
    if address == token.trim() {
        return address;
    }
    let name = token[..token.rfind('<').unwrap_or(token.len())].trim().trim_matches('"').trim();
    if name.is_empty() {
        address
    } else {
        name
    }
}

fn suggestion_label(candidate: &Suggestion) -> String {
    match candidate {
        Suggestion::Address(address) => token_for(address),
        Suggestion::Directory(person) => directory_person_address(person)
            .map(|address| token_for(&address))
            .unwrap_or_else(|| person.name.clone().unwrap_or_default()),
        Suggestion::List(list) => format!("{} ({})", list.name, list.members.len()),
    }
}

fn token_for(candidate: &EmailAddress) -> String {
    match &candidate.name {
        Some(name) if !name.trim().is_empty() => format!("{name} <{}>", candidate.address),
        _ => candidate.address.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_on_separators_outside_quotes_and_angles() {
        assert_eq!(parse_address_tokens("a@x.com, b@y.com"), vec!["a@x.com", "b@y.com"]);
        // A display name containing a comma is one recipient, not two - the
        // "Surname, Given" form is what makes naive splitting wrong.
        assert_eq!(
            parse_address_tokens("\"Lovelace, Ada\" <ada@x.com>, bob@y.com"),
            vec!["\"Lovelace, Ada\" <ada@x.com>", "bob@y.com"]
        );
        assert_eq!(parse_address_tokens("a@x.com;b@y.com"), vec!["a@x.com", "b@y.com"]);
        // Empty tokens are dropped, so trailing and doubled separators are
        // harmless rather than producing blank chips.
        assert_eq!(parse_address_tokens("a@x.com,,  , b@y.com,"), vec!["a@x.com", "b@y.com"]);
        assert!(parse_address_tokens("   ").is_empty());
    }

    #[test]
    fn extracts_the_addr_spec_from_a_token() {
        assert_eq!(address_of("ada@example.com"), "ada@example.com");
        assert_eq!(address_of("Ada Lovelace <ada@example.com>"), "ada@example.com");
        assert_eq!(address_of("  spaced@example.com  "), "spaced@example.com");
        // Malformed brackets fall back to the whole token rather than
        // producing an empty address.
        assert_eq!(address_of("<>"), "<>");
    }

    #[test]
    fn flags_implausible_addresses_only() {
        assert!(is_plausible_address("ada@example.com"));
        assert!(is_plausible_address("Ada Lovelace <ada@example.co.uk>"));
        assert!(!is_plausible_address("ada"));
        assert!(!is_plausible_address("ada@localhost"));
        assert!(!is_plausible_address("a@b@example.com"));
        assert!(!is_plausible_address("@example.com"));
        assert!(!is_plausible_address("ada@example.com extra@example.com"));
    }

    #[test]
    fn chip_shows_the_name_when_there_is_one() {
        assert_eq!(chip_label("Ada Lovelace <ada@example.com>"), "Ada Lovelace");
        assert_eq!(chip_label("ada@example.com"), "ada@example.com");
        assert_eq!(chip_label("<ada@example.com>"), "ada@example.com");
    }

    #[test]
    fn current_segment_start_finds_the_last_top_level_separator() {
        // Asserted as the trimmed trailing segment rather than a raw byte
        // offset - what `connect_changed` actually consumes - since the
        // offset itself lands right after the separator, ahead of any
        // following space.
        let segment = |text: &str| text[current_segment_start(text)..].trim_start().to_string();
        assert_eq!(segment("ada@x.com"), "ada@x.com");
        assert_eq!(segment("ada@x.com, bob@y.com"), "bob@y.com");
        assert_eq!(segment("ada@x.com;bob@y.com"), "bob@y.com");
        // A comma inside a display name isn't a separator.
        assert_eq!(segment("\"Lovelace, Ada\" <ada@x.com>, bob"), "bob");
        assert_eq!(current_segment_start(""), 0);
    }

    #[test]
    fn plain_mode_addresses_reads_straight_from_the_entry_text() {
        // Builds real GTK widgets - skipped on a thread that doesn't own GTK
        // (see `gtk_test::gtk_ready`).
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let field = RecipientEntry::new_plain("");
        field.set_from_text("ada@x.com, bob@y.com");
        assert_eq!(field.addresses(), vec!["ada@x.com", "bob@y.com"]);
        assert_eq!(field.text_value(), "ada@x.com, bob@y.com");
    }

    #[test]
    fn finish_plain_segment_normalizes_trailing_text_into_a_comma_separator() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let field = RecipientEntry::new_plain("");
        field.set_from_text("alice@x.com");
        field.finish_plain_segment();
        assert_eq!(field.entry.text(), "alice@x.com, ");
        // Idempotent - pressing Enter again with nothing new typed doesn't
        // pile up separators.
        field.finish_plain_segment();
        assert_eq!(field.entry.text(), "alice@x.com, ");
    }

    #[test]
    fn replace_current_segment_keeps_a_space_after_the_prior_comma() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let field = RecipientEntry::new_plain("");
        field.set_from_text("alice@x.com,");
        field.replace_current_segment("bob@y.com");
        assert_eq!(field.entry.text(), "alice@x.com, bob@y.com, ");
    }

    #[test]
    fn append_addresses_skips_duplicates_in_plain_mode() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let field = RecipientEntry::new_plain("");
        field.set_from_text("ada@x.com");
        field.append_addresses(&[EmailAddress::new("ada@x.com"), EmailAddress::new("bob@y.com")]);
        assert_eq!(field.addresses(), vec!["ada@x.com", "bob@y.com"]);
    }

    fn sample_list() -> ContactList {
        ContactList {
            name: "Bridge Crew".to_string(),
            members: vec![EmailAddress::new("kirk@x.com"), EmailAddress::new("spock@x.com")],
        }
    }

    #[test]
    fn inline_field_puts_leading_widget_first_and_suffixes_last() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let leading = gtk::Button::with_label("Cc");
        let field = RecipientEntry::new_inline(&leading);
        let suffix = gtk::Button::with_label("Bcc");
        field.add_header_suffix(&suffix);
        let root = field.widget();
        assert_eq!(root.orientation(), gtk::Orientation::Horizontal, "one line");
        assert!(root.has_css_class("recipient-field-inline"));
        assert_eq!(root.first_child().as_ref(), Some(leading.upcast_ref::<gtk::Widget>()));
        let flow = root.first_child().and_then(|w| w.next_sibling()).expect("the chips follow the leading widget");
        assert!(flow.is::<gtk::FlowBox>());
        let trailing = root.last_child().and_then(|w| w.downcast::<gtk::Box>().ok()).expect("a trailing suffix box");
        assert_eq!(trailing.first_child().as_ref(), Some(suffix.upcast_ref::<gtk::Widget>()));
    }

    #[test]
    fn inline_field_round_trips_addresses() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let field = RecipientEntry::new_inline(&gtk::Button::with_label("To"));
        field.set_from_text("Ada <ada@x.com>, bob@x.com");
        assert_eq!(field.addresses(), vec!["ada@x.com", "bob@x.com"]);
        field.grab_entry_focus();
    }

    #[test]
    fn a_list_chip_expands_to_its_members_in_addresses() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let field = RecipientEntry::new("To");
        field.append_suggestions(&[Suggestion::List(sample_list())]);
        assert_eq!(field.addresses(), vec!["kirk@x.com", "spock@x.com"]);
        assert_eq!(field.text_value(), "kirk@x.com, spock@x.com");
    }

    #[test]
    fn append_suggestions_adds_addresses_and_lists() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let field = RecipientEntry::new("To");
        field.append_suggestions(&[Suggestion::Address(EmailAddress::new("ada@x.com")), Suggestion::List(sample_list())]);
        assert_eq!(field.addresses(), vec!["ada@x.com", "kirk@x.com", "spock@x.com"]);
    }

    fn sample_directory_person() -> DirectoryPerson {
        DirectoryPerson {
            id: Some("graph-id".to_string()),
            name: Some("Grace Hopper".to_string()),
            address: "grace@y.com".to_string(),
            title: None,
            company: None,
        }
    }

    #[test]
    fn directory_person_address_skips_blank_addresses_and_trims() {
        assert!(directory_person_address(&sample_directory_person()).is_some());
        let blank = DirectoryPerson {
            id: None,
            name: Some("No Address".to_string()),
            address: "   ".to_string(),
            title: None,
            company: None,
        };
        assert!(directory_person_address(&blank).is_none());

        let padded = DirectoryPerson {
            address: " grace@y.com ".to_string(),
            ..sample_directory_person()
        };
        let address = directory_person_address(&padded).unwrap();
        assert_eq!(address.address, "grace@y.com");
        assert_eq!(address.name.as_deref(), Some("Grace Hopper"));
    }

    #[test]
    fn a_directory_suggestion_commits_as_a_plain_address() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let field = RecipientEntry::new("To");
        field.append_suggestions(&[Suggestion::Directory(sample_directory_person())]);
        assert_eq!(field.addresses(), vec!["Grace Hopper <grace@y.com>"]);
    }

    #[test]
    fn a_list_chip_can_be_collapsed_and_expanded() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let field = RecipientEntry::new("To");
        field.append_suggestions(&[Suggestion::List(sample_list())]);
        assert_eq!(field.tokens.borrow().len(), 1);
        let expanded = {
            let mut tokens = field.tokens.borrow_mut();
            match tokens.get_mut(0) {
                Some(Chip::List { expanded, .. }) => {
                    *expanded = !*expanded;
                    *expanded
                }
                _ => false,
            }
        };
        assert!(expanded);
        // Expansion never changes what would be sent.
        assert_eq!(field.addresses(), vec!["kirk@x.com", "spock@x.com"]);
    }
}
