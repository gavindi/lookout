//! The message list's model layer: what each row *is*, how messages are
//! bucketed into the collapsible date sections the list groups by, and the
//! `Gtk.TreeListModel` bundle that `window.rs` drives.
//!
//! Kept out of `window.rs` because the interesting parts here - bucketing,
//! labelling, layout - are pure functions over `EmailSummary` that can be
//! unit-tested without a GTK main loop, and because the tree model's
//! re-entrancy discipline (see `MessageListModel::repopulate`) is easier to
//! keep honest when it isn't interleaved with 3000 lines of widget wiring.

/// Copyright (C) <2026>  <Gavin Graham & Contributors>
/// Software released under the GPL3 license
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use chrono::{DateTime, Datelike, Local, NaiveDate, Utc};
use gtk::prelude::*;
use gtk::{gio, glib};
use lookout_core::{EmailSummary, MailboxId, ThreadKey, Uid};

use crate::worker::Worker;

/// Which field the message list is ordered by. Paired with
/// `UiState::sort_descending`, this is the whole of the list's ordering
/// policy - see `sort_messages`. The key also decides how the list is
/// grouped: every key groups its rows under headers derived from the same
/// field (see `group_of`), matching Outlook's "Arrange by".
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortKey {
    Date,
    Sender,
    Subject,
    Size,
    Importance,
    Flag,
    Category,
    To,
    Attachments,
}

impl SortKey {
    /// The sort dropdown's button label for this key.
    pub fn label(self) -> &'static str {
        match self {
            SortKey::Date => "By Date",
            SortKey::Sender => "By Sender",
            SortKey::Subject => "By Subject",
            SortKey::Size => "By Size",
            SortKey::Importance => "By Importance",
            SortKey::Flag => "By Flag",
            SortKey::Category => "By Category",
            SortKey::To => "By To",
            SortKey::Attachments => "By Attachments",
        }
    }

    /// The key's name in the `sort-key` `gio::SimpleAction`'s state, which is
    /// what the sort menu's radio items are bound to.
    pub fn action_state(self) -> &'static str {
        match self {
            SortKey::Date => "date",
            SortKey::Sender => "sender",
            SortKey::Subject => "subject",
            SortKey::Size => "size",
            SortKey::Importance => "importance",
            SortKey::Flag => "flag",
            SortKey::Category => "category",
            SortKey::To => "to",
            SortKey::Attachments => "attachments",
        }
    }

    pub fn from_action_state(name: &str) -> Option<Self> {
        match name {
            "date" => Some(SortKey::Date),
            "sender" => Some(SortKey::Sender),
            "subject" => Some(SortKey::Subject),
            "size" => Some(SortKey::Size),
            "importance" => Some(SortKey::Importance),
            "flag" => Some(SortKey::Flag),
            "category" => Some(SortKey::Category),
            "to" => Some(SortKey::To),
            "attachments" => Some(SortKey::Attachments),
            _ => None,
        }
    }

    /// The direction a click on this field's column header uses first: the
    /// "most first" order for the keys that have one (newest, largest, high
    /// importance, flagged, with attachments) and A-Z for the text keys. A
    /// second click on the same header reverses it. This is separate from the
    /// sort menu, which keeps the current direction while switching keys -
    /// Outlook behaves the same way.
    pub fn natural_descending(self) -> bool {
        match self {
            SortKey::Date | SortKey::Size | SortKey::Importance | SortKey::Flag | SortKey::Attachments => true,
            SortKey::Sender | SortKey::Subject | SortKey::Category | SortKey::To => false,
        }
    }

    /// The sort-direction toggle's tooltip when it is "descending" - the
    /// natural "most first" order for this key.
    pub fn descending_label(self) -> &'static str {
        match self {
            SortKey::Date => "Newest first",
            SortKey::Size => "Largest first",
            SortKey::Importance => "High to low",
            SortKey::Flag => "Flagged first",
            SortKey::Attachments => "With attachments first",
            SortKey::Sender | SortKey::Subject | SortKey::Category | SortKey::To => "Z to A",
        }
    }

    /// The sort-direction toggle's tooltip when it is "ascending" - the
    /// mirror of [`SortKey::descending_label`].
    pub fn ascending_label(self) -> &'static str {
        match self {
            SortKey::Date => "Oldest first",
            SortKey::Size => "Smallest first",
            SortKey::Importance => "Low to high",
            SortKey::Flag => "Unflagged first",
            SortKey::Attachments => "No attachments first",
            SortKey::Sender | SortKey::Subject | SortKey::Category | SortKey::To => "A to Z",
        }
    }
}

/// One independent message filter, mirroring Outlook's Filter menu (item 1.6).
/// Several can be active at once - see [`FilterSet`] - and a message must pass
/// every active one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Filter {
    Unread,
    Flagged,
    HasAttachments,
    HighImportance,
    Categorized,
    ToMe,
    /// Messages whose body mentions one of the user's own identities
    /// (`@Name` or an address token, M-25 / item 2.13).
    Mentions,
    /// Pinned (`\Flagged`) messages. Kept apart from `Flagged`, which since
    /// item 1.16 means an open follow-up flag (UX-02).
    Pinned,
}

impl Filter {
    /// Every filter, in menu order.
    pub const ALL: [Filter; 8] = [
        Filter::Unread,
        Filter::Flagged,
        Filter::Pinned,
        Filter::HasAttachments,
        Filter::HighImportance,
        Filter::Categorized,
        Filter::ToMe,
        Filter::Mentions,
    ];

    /// The filter menu's item label.
    pub fn label(self) -> &'static str {
        match self {
            Filter::Unread => "Unread",
            Filter::Flagged => "Flagged",
            Filter::HasAttachments => "Has files",
            Filter::HighImportance => "High importance",
            Filter::Categorized => "Categorized",
            Filter::ToMe => "To me",
            Filter::Mentions => "Mentions me",
            Filter::Pinned => "Pinned",
        }
    }

    /// The filter's name in its `gio::SimpleAction`'s state, and the string
    /// persisted in the `mail-filters` setting.
    pub fn action_state(self) -> &'static str {
        match self {
            Filter::Unread => "unread",
            Filter::Flagged => "flagged",
            Filter::HasAttachments => "has-attachments",
            Filter::HighImportance => "high-importance",
            Filter::Categorized => "categorized",
            Filter::ToMe => "to-me",
            Filter::Mentions => "mentions",
            Filter::Pinned => "pinned",
        }
    }

    pub fn from_action_state(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|filter| filter.action_state() == name)
    }

    /// This filter's bit in a [`FilterSet`].
    const fn bit(self) -> u8 {
        match self {
            Filter::Unread => 1 << 0,
            Filter::Flagged => 1 << 1,
            Filter::HasAttachments => 1 << 2,
            Filter::HighImportance => 1 << 3,
            Filter::Categorized => 1 << 4,
            Filter::ToMe => 1 << 5,
            Filter::Mentions => 1 << 6,
            Filter::Pinned => 1 << 7,
        }
    }

    /// Whether `message` passes this filter. `viewer` is the set of the
    /// viewer's own lowercased addresses, used only by [`Filter::ToMe`].
    fn matches(self, message: &EmailSummary, viewer: &HashSet<String>) -> bool {
        match self {
            Filter::Unread => message.is_unread(),
            Filter::Flagged => message.is_flagged_for_follow_up(),
            Filter::Pinned => message.is_pinned(),
            Filter::HasAttachments => message.has_attachment,
            Filter::HighImportance => message.importance == lookout_core::Importance::High,
            Filter::Categorized => message.keywords.iter().any(|k| lookout_core::tag_key_from_keyword(k).is_some()),
            Filter::ToMe => message.to.iter().chain(message.cc.iter()).any(|address| viewer.contains(&address.address.to_lowercase())),
            Filter::Mentions => message.mentions,
        }
    }
}

/// A set of active [`Filter`]s, applied as a pre-sort subset of the incoming
/// message set. The model keeps the *unfiltered* set as its source of truth
/// (see `MessageListModel::all_messages`), so changing the filters re-renders
/// from the full set rather than from an already-filtered subset. An empty set
/// shows everything.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct FilterSet(u8);

impl FilterSet {
    /// No filters: everything passes.
    pub fn none() -> Self {
        FilterSet(0)
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn contains(self, filter: Filter) -> bool {
        self.0 & filter.bit() != 0
    }

    /// How many filters are active.
    pub fn count(self) -> u32 {
        self.0.count_ones()
    }

    /// Turns one filter on or off, returning the updated set.
    pub fn with(mut self, filter: Filter, on: bool) -> Self {
        if on {
            self.0 |= filter.bit();
        } else {
            self.0 &= !filter.bit();
        }
        self
    }

    /// The active filters' action states, for persisting in `mail-filters`.
    pub fn to_states(self) -> Vec<String> {
        Filter::ALL
            .into_iter()
            .filter(|filter| self.contains(*filter))
            .map(|filter| filter.action_state().to_string())
            .collect()
    }

    /// Rebuilds a set from persisted action states; unknown entries are
    /// ignored.
    pub fn from_states<S: AsRef<str>>(states: &[S]) -> Self {
        let mut set = FilterSet::none();
        for state in states {
            if let Some(filter) = Filter::from_action_state(state.as_ref()) {
                set = set.with(filter, true);
            }
        }
        set
    }

    /// Whether `message` passes every active filter.
    fn matches(self, message: &EmailSummary, viewer: &HashSet<String>) -> bool {
        if self.is_empty() {
            return true;
        }
        Filter::ALL.into_iter().all(|filter| !self.contains(filter) || filter.matches(message, viewer))
    }
}

/// Which Focused Inbox bucket the list shows (M-03 / item 5.4): everything, or
/// just Outlook's Focused or Other classification. `All` is the default; the
/// Focused/Other tabs are only shown for an account that provides a
/// classification, and the three are mutually exclusive (unlike [`FilterSet`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum FocusedView {
    #[default]
    All,
    Focused,
    Other,
}

impl FocusedView {
    /// Whether `message` belongs in this view.
    fn matches(self, message: &EmailSummary) -> bool {
        match self {
            FocusedView::All => true,
            FocusedView::Focused => message.inference_classification == lookout_core::InferenceClassification::Focused,
            FocusedView::Other => message.inference_classification == lookout_core::InferenceClassification::Other,
        }
    }
}

/// The date range one section header covers.
///
/// Deliberately payload-free and `Copy + Eq + Hash`: the set of
/// user-collapsed sections is keyed by this, and a `Month(year, month)`
/// variant would silently orphan that state every time the calendar rolls
/// over into a new month. `LastMonth` carries its name in the *label*
/// instead (see `bucket_label`), so the identity stays stable. `Year` is the
/// one exception to being payload-free - an old message's calendar year is
/// fixed for good, so a collapse recorded against `Year(2023)` can never
/// silently stop matching.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum DateBucket {
    /// Dated in the future - clock skew or a spammer's forged Date header.
    /// Pinned above `Today` so such messages don't vanish into the middle of
    /// the list.
    Later,
    Today,
    Yesterday,
    ThisWeek,
    LastWeek,
    ThisMonth,
    /// Labelled with the month's name ("July"), not "Last Month".
    LastMonth,
    /// From a bit over a month to a year ago - not yet old enough for its own
    /// year header.
    Older,
    /// Dated more than a year ago, labelled with the message's own calendar
    /// year ("2024"). `LastMonth` and `Older` shade into this as time passes,
    /// but a message already in one `Year` never moves to another.
    Year(i32),
}

/// The first day of the week the "This week"/"Last week" groups use, as
/// days from Monday - the Calendar's "Week starts on" preference (item 3.1,
/// as Outlook's date grouping follows it). Set by `set_week_start`; Monday
/// until then.
static WEEK_START: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Sets the first day of the week for the date groups. The caller re-lays
/// the list afterwards.
pub fn set_week_start(day: chrono::Weekday) {
    WEEK_START.store(day.num_days_from_monday() as u8, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn current_week_start() -> chrono::Weekday {
    chrono::Weekday::try_from(WEEK_START.load(std::sync::atomic::Ordering::Relaxed)).unwrap_or(chrono::Weekday::Mon)
}

/// The `first` weekday on or before `date`.
fn week_start(date: NaiveDate, first: chrono::Weekday) -> NaiveDate {
    let offset = (date.weekday().num_days_from_monday() as i64 - first.num_days_from_monday() as i64).rem_euclid(7);
    date - chrono::Duration::days(offset)
}

/// `(year, month)` of the calendar month before `date`'s.
fn previous_month(date: NaiveDate) -> (i32, u32) {
    if date.month() == 1 {
        (date.year() - 1, 12)
    } else {
        (date.year(), date.month() - 1)
    }
}

/// Which section `date` belongs to, relative to `now`.
///
/// Compares *calendar dates in local time* rather than elapsed durations, so
/// a message from 11pm yesterday reads as "Yesterday" rather than "Today"
/// just because it's within 24 hours. The clause order matters: it's what
/// puts the 1st of the current month in `ThisWeek` (where a reader looking
/// for a two-day-old mail expects it) rather than in `ThisMonth`.
pub fn bucket_for(date: DateTime<Utc>, now: DateTime<Local>) -> DateBucket {
    bucket_for_week(date, now, current_week_start())
}

/// [`bucket_for`] with the week starting on `first`.
fn bucket_for_week(date: DateTime<Utc>, now: DateTime<Local>, first: chrono::Weekday) -> DateBucket {
    let d = date.with_timezone(&Local).date_naive();
    let today = now.date_naive();

    if d > today {
        return DateBucket::Later;
    }
    if d == today {
        return DateBucket::Today;
    }
    if d == today - chrono::Duration::days(1) {
        return DateBucket::Yesterday;
    }
    let this_week = week_start(today, first);
    if d >= this_week {
        return DateBucket::ThisWeek;
    }
    if d >= this_week - chrono::Duration::days(7) {
        return DateBucket::LastWeek;
    }
    if (d.year(), d.month()) == (today.year(), today.month()) {
        return DateBucket::ThisMonth;
    }
    if (d.year(), d.month()) == previous_month(today) {
        return DateBucket::LastMonth;
    }
    // Older than a year: give the message its own year header ("2024")
    // rather than lumping every old mail under one "Older" section. The
    // cutoff is by age (a December 2025 mail is still "Older" in August
    // 2026), not by calendar year.
    if let Some(cutoff) = today.checked_sub_months(chrono::Months::new(12)) {
        if d < cutoff {
            return DateBucket::Year(d.year());
        }
    }
    DateBucket::Older
}

/// The header text for `bucket`. Only `LastMonth` depends on `now` - it
/// renders as the month's own name ("July"), which is why the bucket itself
/// doesn't carry one.
pub fn bucket_label(bucket: DateBucket, now: DateTime<Local>) -> String {
    match bucket {
        DateBucket::Later => "Later".to_string(),
        DateBucket::Today => "Today".to_string(),
        DateBucket::Yesterday => "Yesterday".to_string(),
        DateBucket::ThisWeek => "This Week".to_string(),
        DateBucket::LastWeek => "Last Week".to_string(),
        DateBucket::ThisMonth => "This Month".to_string(),
        DateBucket::LastMonth => {
            let (year, month) = previous_month(now.date_naive());
            NaiveDate::from_ymd_opt(year, month, 1)
                .map(|d| d.format("%B").to_string())
                .unwrap_or_else(|| "Last Month".to_string())
        }
        DateBucket::Older => "Older".to_string(),
        DateBucket::Year(year) => format!("{year}"),
    }
}

/// The date column's text for one row: a weekday and time for the last week
/// ("Mon 10:20 PM"), a numeric date beyond that ("15/07/2026").
///
/// Deliberately not locale-formatted (`glib::DateTime`'s `%x`/`%X`) - the
/// two-tier weekday/numeric split is the point, and `%x` would render the
/// recent tier as a bare date with no time. A weekday abbreviation is only
/// unambiguous within a week, which is what sets the cutoff.
pub fn format_row_date(date: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let local = date.with_timezone(&Local);
    if now.signed_duration_since(date) < chrono::Duration::days(7) {
        local.format("%a %-I:%M %p").to_string()
    } else {
        local.format("%-d/%m/%Y").to_string()
    }
}

/// The size ranges the "Arrange by: Size" grouping buckets messages into.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum SizeBucket {
    Under10K,
    Under100K,
    Under1M,
    Under5M,
    Over5M,
}

/// Which section header a row sits under. One variant per `SortKey` (plus the
/// special `Pinned`), so grouping can follow whichever field the list is
/// arranged by - Outlook's "Arrange by" behaviour - rather than date only.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum GroupKey {
    Date(DateBucket),
    /// A single initial letter (A-Z) or "#" for anything else.
    Sender(String),
    Subject(String),
    To(String),
    /// The alphabetically-first `$Lookout-tag-*` key, or `""` for none.
    Category(String),
    Size(SizeBucket),
    /// Importance rank: 0 = High, 1 = Normal, 2 = Low.
    Importance(u8),
    /// The follow-up flag bucket (item 1.16): due date, then undated,
    /// completed and unflagged.
    Flag(crate::follow_up::FlagBucket),
    Attachment(bool),
    Pinned,
}

/// Importance rank used for both the sort and grouping: High first, Low last.
fn importance_rank(importance: lookout_core::Importance) -> u8 {
    match importance {
        lookout_core::Importance::High => 0,
        lookout_core::Importance::Normal => 1,
        lookout_core::Importance::Low => 2,
    }
}

fn size_bucket(size: u32) -> SizeBucket {
    const KB: u32 = 1024;
    const MB: u32 = 1024 * 1024;
    if size < 10 * KB {
        SizeBucket::Under10K
    } else if size < 100 * KB {
        SizeBucket::Under100K
    } else if size < MB {
        SizeBucket::Under1M
    } else if size < 5 * MB {
        SizeBucket::Under5M
    } else {
        SizeBucket::Over5M
    }
}

fn size_bucket_label(bucket: SizeBucket) -> &'static str {
    match bucket {
        SizeBucket::Under10K => "Under 10 KB",
        SizeBucket::Under100K => "10-100 KB",
        SizeBucket::Under1M => "100 KB - 1 MB",
        SizeBucket::Under5M => "1-5 MB",
        SizeBucket::Over5M => "Over 5 MB",
    }
}

/// The initial-letter bucket for a text field: the first character uppercased
/// when it is alphabetic, otherwise "#" (covering blank and non-Latin values).
fn initial_letter(value: Option<&str>) -> String {
    match value.and_then(|value| value.trim_start().chars().next()) {
        Some(c) if c.is_alphabetic() => c.to_uppercase().to_string(),
        _ => "#".to_string(),
    }
}

/// The alphabetically-first `$Lookout-tag-*` key on a message, lowercased, or
/// `None` when it carries no category. `keywords` is a `BTreeSet`, so the
/// first match is deterministic.
fn tag_sort_key(message: &EmailSummary) -> Option<String> {
    message
        .keywords
        .iter()
        .find_map(|keyword| lookout_core::tag_key_from_keyword(keyword))
        .map(str::to_lowercase)
}

/// The grouping key and header label for `message` under `key`. Because the
/// list is already sorted by `key`, equal keys come out contiguous - which is
/// what lets `build_layout` cut sections from runs without sorting.
fn group_of(key: SortKey, message: &EmailSummary, now: DateTime<Local>) -> (GroupKey, String) {
    let group = match key {
        SortKey::Date => GroupKey::Date(bucket_for(message.date, now)),
        SortKey::Sender => GroupKey::Sender(initial_letter(message.from.first().map(|a| a.display_label()))),
        SortKey::Subject => GroupKey::Subject(initial_letter(message.subject.as_deref())),
        SortKey::To => GroupKey::To(initial_letter(message.to.first().map(|a| a.display_label()))),
        SortKey::Category => GroupKey::Category(tag_sort_key(message).unwrap_or_default()),
        SortKey::Size => GroupKey::Size(size_bucket(message.size)),
        SortKey::Importance => GroupKey::Importance(importance_rank(message.importance)),
        SortKey::Flag => GroupKey::Flag(crate::follow_up::bucket(message.follow_up().as_ref(), now.date_naive(), current_week_start())),
        SortKey::Attachments => GroupKey::Attachment(message.has_attachment),
    };
    let label = group_label(&group, now);
    (group, label)
}

/// The header text for `group`. Only `LastMonth`'s date label depends on
/// `now`.
fn group_label(group: &GroupKey, now: DateTime<Local>) -> String {
    match group {
        GroupKey::Date(bucket) => bucket_label(*bucket, now),
        GroupKey::Sender(letter) | GroupKey::Subject(letter) | GroupKey::To(letter) => letter.clone(),
        GroupKey::Category(key) if key.is_empty() => "No category".to_string(),
        GroupKey::Category(key) => key.clone(),
        GroupKey::Size(bucket) => size_bucket_label(*bucket).to_string(),
        GroupKey::Importance(0) => "High importance".to_string(),
        GroupKey::Importance(2) => "Low importance".to_string(),
        GroupKey::Importance(_) => "Normal importance".to_string(),
        GroupKey::Flag(bucket) => bucket.label().to_string(),
        GroupKey::Attachment(true) => "With attachments".to_string(),
        GroupKey::Attachment(false) => "No attachments".to_string(),
        GroupKey::Pinned => "Pinned".to_string(),
    }
}

/// What a `Gtk.TreeListRow`'s `glib::BoxedAnyObject` actually holds. Mirrors
/// `folder_tree::TreeItem`'s approach: a plain Rust enum behind
/// `BoxedAnyObject` rather than a `glib::Object` subclass, because the list
/// is always rebuilt wholesale by `splice` and so never needs per-property
/// change notification.
pub enum MessageItem {
    /// A collapsible date-bucket header.
    Section(SectionRow),
    /// A collapsible conversation header - the date section's children when
    /// threading is on, itself the parent of its messages' rows. Shared with
    /// the row's key, like `Message`.
    Thread(Arc<ThreadRow>),
    /// One message. Behind a pointer because `EmailSummary` is large, and an
    /// unboxed variant would size every section row to it too. An `Arc`
    /// shared with the model's `truth`, its row keys and (in All Inboxes)
    /// `UiState::unified_snapshots`, so a message is held once however many
    /// of those see it, and a row's bind can keep the summary it shows
    /// without copying it. `Arc` rather than `Rc` because `compute_layout`
    /// runs on the blocking pool for a large mailbox.
    Message(Arc<EmailSummary>),
}

pub struct SectionRow {
    pub group: GroupKey,
    pub label: String,
}

/// Thread identity: the `(mailbox, thread key)` pair the messages of one
/// conversation share. Mailbox-prefixed so identical `ThreadKey`s from
/// different mailboxes - the `subject:`-normalized fallback keys above all -
/// can't merge unrelated messages in the unified "All Inboxes" view, where
/// every mailbox's key set was computed independently by
/// `lookout_core::thread::compute_thread_keys`.
pub type ThreadId = (MailboxId, ThreadKey);

/// The header row of one collapsible conversation, derived from the thread's
/// newest message (the one its section placement and the row's date column
/// follow) plus the aggregate state of its whole message set.
///
/// Its equality is the header's row key: every field is something the header
/// renders, plus its identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadRow {
    pub id: ThreadId,
    /// The newest message's sender, rendered like a message row's sender.
    pub sender: String,
    /// Every participant's display name, newest-message first - the header's
    /// tooltip, so who's in the conversation is a hover away.
    pub participants: Vec<String>,
    /// The newest message's subject. `None` (→ "(no subject)") matches how a
    /// plain message row renders.
    pub subject: Option<String>,
    /// The newest message's body preview, on the conversation header's third
    /// line (UX-28). `None` while the snippet is still being fetched.
    pub preview: Option<String>,
    /// The newest message's `$Lookout-tag-*` category keywords - the chip
    /// strip the header shows under its preview.
    pub tags: BTreeSet<String>,
    /// How many messages the conversation contains. Hidden for the
    /// count-1 case - a lone message renders as itself, not as a thread.
    pub count: usize,
    /// The newest message's date - the header's date column.
    pub latest: DateTime<Utc>,
    /// The thread's total size, for the single-line Size column (M-07).
    pub size: u32,
    /// Any message in the thread is unread - the header bolds like an unread
    /// message row does.
    pub has_unread: bool,
    /// Any message in the thread is pinned - the header shows the pin icon.
    pub has_pinned: bool,
    /// The thread's most urgent open follow-up flag (earliest due, dated
    /// before undated), if any message has one - the header's flag icon.
    pub follow_up: Option<lookout_core::FollowUpFlag>,
    /// Any message in the thread mentions the user (M-25) - the header shows
    /// the `@` icon, mirroring a lone message row's own.
    pub has_mentions: bool,
    /// Any message in the thread has an attachment - the header shows the
    /// attachment icon, mirroring how a lone message row renders its own.
    pub has_attachment: bool,
    /// Any message in the thread carries an iCalendar part (a meeting invite
    /// or related message) - the header shows the calendar icon.
    pub has_calendar: bool,
    /// The thread's aggregate importance: `High` if any message is high,
    /// else `Low` if any is low, else `Normal` - the header shows the
    /// matching importance glyph, mirroring a lone message row's own.
    pub importance: lookout_core::Importance,
}

/// One row a date section's child store holds in threaded mode: a
/// multi-message conversation (a collapsible `Thread` header) or a lone
/// message (rendered exactly as in unthreaded mode, since a thread of one
/// would be a header that exists only to hide its single child).
#[derive(Debug)]
enum ThreadEntry {
    Thread(ThreadLayout),
    Single(Arc<EmailSummary>),
}

/// A conversation in the display layout: the header row that goes in the
/// section's store, plus the messages that fill its child store.
#[derive(Debug)]
struct ThreadLayout {
    row: Arc<ThreadRow>,
    /// The thread's messages, oldest-first (natural reading order for a
    /// conversation). Kept here rather than in `ThreadRow` because the boxed
    /// row object never needs the messages themselves - only the splice that
    /// builds the child store does.
    messages: Vec<Arc<EmailSummary>>,
}

/// How the list is arranged for a given sort: grouped under headers, or
/// headers over collapsible conversations.
#[derive(Debug)]
enum ListLayout {
    Grouped(Vec<(GroupKey, String, Vec<Arc<EmailSummary>>)>),
    Threaded(Vec<(GroupKey, String, Vec<ThreadEntry>)>),
}

/// `compute_layout`'s full result, bundled into one value rather than three
/// separate `apply_layout` parameters: the Pinned section's messages,
/// everything else's layout, and the fingerprint `apply_layout`'s no-op
/// check compares against what's already displayed.
struct ComputedLayout {
    pinned: Vec<Arc<EmailSummary>>,
    layout: ListLayout,
    keys: Vec<MessageRowKey>,
}

/// Splits an already-sorted message list into the sections the list renders.
///
/// Sections follow the sort key: each key has its own `group_of` (date
/// ranges, sender initial, size range, and so on), matching Outlook's
/// "Arrange by" grouping.
///
/// Sections are cut from *consecutive runs* of the sorted slice rather than
/// collected into a map and sorted afterwards. Because the messages are
/// sorted by the same field the group is derived from, equal groups come out
/// contiguous and already in order - and, for free, an ascending sort yields
/// the sections in mirrored order, exactly as the descending layout. That's
/// why `GroupKey` needs no `Ord`.
///
/// With `threaded` set, conversations (`group_threads`) are cut instead of
/// bare messages, and each conversation sits in the section of its *newest*
/// message - a two-day-old root whose reply landed today belongs to Today,
/// not to the root's group. The section run-cut stays valid because each
/// thread's newest message is the first of its members in the newest-first
/// scan, so the per-thread latest values the cuts follow are monotone in the
/// same way single messages' values were.
fn build_layout<M: Into<Arc<EmailSummary>>>(sorted: Vec<M>, key: SortKey, now: DateTime<Local>, threaded: bool, descending: bool) -> ListLayout {
    let sorted: Vec<Arc<EmailSummary>> = sorted.into_iter().map(Into::into).collect();
    let sections: Vec<(GroupKey, String, Vec<ThreadEntry>)> = if threaded {
        // `group_threads` scans newest-first (it needs each thread's newest
        // member to place it), so an ascending sort is mirrored by reversing
        // the scan order first and then the finished sections, exactly as the
        // run-cut below mirrors itself.
        let mut messages = sorted;
        if !descending {
            messages.reverse();
        }
        let mut sections: Vec<(GroupKey, String, Vec<ThreadEntry>)> = Vec::new();
        for entry in group_threads(&messages) {
            let representative = match &entry {
                ThreadEntry::Thread(thread) => thread.messages.last().expect("a thread keeps at least its newest message"),
                ThreadEntry::Single(message) => message,
            };
            let (group, label) = group_of(key, representative, now);
            match sections.last_mut() {
                Some((last, _, entries)) if *last == group => entries.push(entry),
                _ => sections.push((group, label, vec![entry])),
            }
        }
        if !descending {
            // Mirror the descending layout: sections oldest-first, threads
            // within a section by oldest latest first. A thread's own message
            // order is *not* reversed - oldest-first is the natural reading
            // order of a conversation whichever way the list sorts.
            sections.reverse();
            for (_, _, entries) in &mut sections {
                entries.reverse();
            }
        }
        sections
    } else {
        let mut sections: Vec<(GroupKey, String, Vec<ThreadEntry>)> = Vec::new();
        for message in sorted {
            let (group, label) = group_of(key, &message, now);
            match sections.last_mut() {
                Some((last, _, entries)) if *last == group => entries.push(ThreadEntry::Single(message)),
                _ => sections.push((group, label, vec![ThreadEntry::Single(message)])),
            }
        }
        sections
    };
    if !threaded {
        // The unthreaded layout holds bare messages inside each section.
        let grouped = sections
            .into_iter()
            .map(|(group, label, entries)| {
                let messages = entries.into_iter().map(|e| match e {
                    ThreadEntry::Single(message) => message,
                    ThreadEntry::Thread(_) => unreachable!("unthreaded layout never holds thread entries"),
                });
                (group, label, messages.collect())
            })
            .collect();
        return ListLayout::Grouped(grouped);
    }
    ListLayout::Threaded(sections)
}

/// Splits a newest-first message list into display entries, in scan order:
/// multi-message conversations as `Thread` headers (their messages carried
/// oldest-first) and lone messages as `Single`s.
///
/// A conversation's identity is the `(mailbox, thread key)` pair the
/// summaries already carry (`EmailSummary::thread_key`, computed by
/// `lookout_core::thread::compute_thread_keys` at sync time and persisted in
/// the envelope cache), so no re-derivation is needed here - and the key's
/// stability across re-syncs is what lets a thread's collapse state (keyed by
/// the same pair) survive the constant rebuilds. A thread of one renders as
/// its message, not a header: a header whose only child is itself adds a row
/// to every conversation without earning its keep.
fn group_threads(messages: &[Arc<EmailSummary>]) -> Vec<ThreadEntry> {
    let mut threads: HashMap<ThreadId, Vec<Arc<EmailSummary>>> = HashMap::new();
    let mut order: Vec<ThreadId> = Vec::new();
    for message in messages {
        let id = (message.mailbox.clone(), message.thread_key.clone());
        if !threads.contains_key(&id) {
            order.push(id.clone());
        }
        threads.entry(id).or_default().push(message.clone());
    }
    let mut entries = Vec::with_capacity(order.len());
    for id in order {
        // Newest-first (inserted in scan order), so the first member is the
        // one the header and the section placement follow.
        let mut emails = threads.remove(&id).expect("order only lists inserted ids");
        // An empty key means no sync ever computed one (a summary read from
        // an old cache, or one that never went through `sync_mailbox`).
        // Grouping it would merge every such message into one conversation,
        // so each renders as a lone row instead.
        if id.1 .0.is_empty() {
            entries.extend(emails.into_iter().map(ThreadEntry::Single));
            continue;
        }
        let latest = emails.remove(0);
        if emails.is_empty() {
            entries.push(ThreadEntry::Single(latest));
            continue;
        }
        // The child store carries the *whole* conversation, oldest-first (the
        // natural reading order); `latest` goes back on as the newest member.
        emails.reverse();
        emails.push(latest.clone());
        let sender = latest.from.first().map(|a| a.display_label().to_string()).unwrap_or_else(|| "(unknown)".into());
        let mut participants: Vec<String> = Vec::new();
        for message in &emails {
            for address in &message.from {
                let label = address.display_label().to_string();
                if !participants.contains(&label) {
                    participants.push(label);
                }
            }
        }
        let row = ThreadRow {
            id,
            sender,
            participants,
            subject: latest.subject.clone(),
            preview: latest.preview.clone(),
            tags: latest.keywords.iter().filter(|k| lookout_core::tag_key_from_keyword(k).is_some()).cloned().collect(),
            count: emails.len(),
            latest: latest.date,
            size: emails.iter().map(|message| message.size).sum(),
            has_unread: latest.is_unread() || emails.iter().any(|m| m.is_unread()),
            has_pinned: latest.is_pinned() || emails.iter().any(|m| m.is_pinned()),
            follow_up: thread_follow_up(&emails),
            has_mentions: latest.mentions || emails.iter().any(|m| m.mentions),
            has_attachment: latest.has_attachment || emails.iter().any(|m| m.has_attachment),
            has_calendar: latest.has_calendar || emails.iter().any(|m| m.has_calendar),
            importance: thread_importance(&emails),
        };
        entries.push(ThreadEntry::Thread(ThreadLayout {
            row: Arc::new(row),
            messages: emails,
        }));
    }
    entries
}

/// A thread's most urgent open follow-up flag, for its header icon.
fn thread_follow_up(messages: &[Arc<EmailSummary>]) -> Option<lookout_core::FollowUpFlag> {
    messages
        .iter()
        .filter_map(|message| message.follow_up())
        .filter(|flag| flag.status == lookout_core::FlagStatus::Flagged)
        .min_by_key(|flag| (flag.due.is_none(), flag.due))
}

/// A thread's aggregate importance, for its header glyph: `High` if any
/// message is high, else `Low` if any is low, else `Normal`.
fn thread_importance(messages: &[Arc<EmailSummary>]) -> lookout_core::Importance {
    if messages.iter().any(|m| m.importance == lookout_core::Importance::High) {
        lookout_core::Importance::High
    } else if messages.iter().any(|m| m.importance == lookout_core::Importance::Low) {
        lookout_core::Importance::Low
    } else {
        lookout_core::Importance::Normal
    }
}

/// The fingerprint of what one message-list row displays: message identity,
/// the two flag-derived styles (unread, flagged), the four text fields a row
/// renders, the color-tag keywords it carries, its thread key, importance,
/// follow-up flag and the mention verdict.
///
/// Holds the row's shared summary rather than copies of those fields, so a
/// key costs one pointer instead of a second copy of the subject, sender,
/// preview and tags (`displayed`, `root_keys` and every child store's `keys`
/// each keep one per row - MEMORY_OPTIMISATION1.md finding 7). Equality is
/// computed over the displayed fields on demand; two keys for the same `Arc`
/// are equal without looking further, which is the common case once
/// `MessageListModel::intern` has reused the summaries an unchanged sync
/// re-delivers.
///
/// Every field the row renders has to be compared here, or a change to it
/// will be mistaken for no change at all: `preview` in particular arrives
/// after the envelope emit, patched in separately by
/// `AccountEvent::PreviewsFetched` (see `window::patch_previews`), so
/// omitting it would silently discard every snippet.
#[derive(Clone)]
struct MessageRowKey(Arc<EmailSummary>);

impl PartialEq for MessageRowKey {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || same_rendered_row(&self.0, &other.0)
    }
}

impl Eq for MessageRowKey {}

impl std::fmt::Debug for MessageRowKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessageRowKey")
            .field("mailbox", &self.0.mailbox)
            .field("uid", &self.0.uid)
            .finish_non_exhaustive()
    }
}

/// The `$Lookout-tag-*` keywords of `m`, in keyword order - the row's tag dots.
fn row_tags(m: &EmailSummary) -> impl Iterator<Item = &String> {
    m.keywords.iter().filter(|k| lookout_core::tag_key_from_keyword(k).is_some())
}

/// The sender label a row shows.
fn row_sender(m: &EmailSummary) -> &str {
    m.from.first().map(|a| a.display_label()).unwrap_or("(unknown)")
}

/// Whether `a` and `b` render as the same row - `MessageRowKey`'s equality.
fn same_rendered_row(a: &EmailSummary, b: &EmailSummary) -> bool {
    // Identity and the cheap scalar fields first, so most differences are
    // found without touching a string.
    a.uid == b.uid
        && a.date == b.date
        && a.mentions == b.mentions
        && a.importance == b.importance
        && a.mailbox == b.mailbox
        // Read *and* flagged state are both part of the key: each drives how
        // the row is drawn, so a `STORE` that only changes a flag must still
        // count as a change - otherwise `repopulate`'s no-op check would
        // swallow the rebuild and the row would keep its old accent bar / pin
        // icon.
        && a.is_unread() == b.is_unread()
        && a.is_pinned() == b.is_pinned()
        && a.subject == b.subject
        && row_sender(a) == row_sender(b)
        && a.preview == b.preview
        // A tag toggle changes only the message's keywords, and the row's tag
        // dots are drawn from them. (A tag *recolor/rename* changes no
        // keyword, so it can't be detected here - `MessageListModel::refresh`
        // exists for that.)
        && row_tags(a).eq(row_tags(b))
        // `thread_key` decides which conversation a row belongs to when the
        // list is threaded, so a re-sync that re-groups messages must count
        // as a change even when every rendered field is identical.
        && a.thread_key == b.thread_key
        // The follow-up flag drives the row's flag icon and due label.
        && a.follow_up() == b.follow_up()
}

/// A compact fingerprint of the fields one message-list row displays, keyed
/// to keep the row distinct from any other. Used to detect "nothing changed"
/// and skip a rebuild. Takes anything convertible to a shared summary so
/// tests can pass a plain `EmailSummary`; the app always passes an `Arc`,
/// which this only clones.
fn message_row_key<M: Clone + Into<Arc<EmailSummary>>>(m: &M) -> MessageRowKey {
    MessageRowKey(m.clone().into())
}

/// The `message_row_key` fingerprint of every message in `messages`, in
/// order - the precomputed form `repopulate` compares against `displayed`.
fn message_row_keys<M: Clone + Into<Arc<EmailSummary>>>(messages: &[M]) -> Vec<MessageRowKey> {
    messages.iter().map(message_row_key).collect()
}

/// `repopulate`'s pure-data prefix: filter, sort, fingerprint, then bucket
/// into a `ListLayout` - everything up to (but not including) the point
/// where a result gets wrapped into a `glib::BoxedAnyObject` and spliced into
/// a `gio::ListStore`. No GTK type appears anywhere in this function or
/// anything it calls, which is what makes it safe to run on
/// `tokio::task::spawn_blocking` for a mailbox large enough that this is
/// worth doing off the main thread (see `BACKGROUND_REPOPULATE_THRESHOLD`).
///
/// `now` is captured by the caller rather than read here with `Local::now()`,
/// the same reason `build_layout` already takes it as a parameter: a
/// deterministic input makes this testable, and it means a background
/// dispatch buckets relative to the moment `repopulate` was called, not
/// whenever the blocking pool happened to get around to it.
///
/// Pinned messages are pulled out of `messages` before `build_layout` ever
/// sees them (unless the Pinned filter is active, in which case every visible
/// message is pinned and a pinned copy would just duplicate the list) - `apply_layout`'s
/// `splice_pinned_section` renders them as their own leading section,
/// independent of `sort_key`/`threaded`.
#[allow(clippy::too_many_arguments)]
fn compute_layout<M: Into<Arc<EmailSummary>>>(
    truth: Vec<M>,
    filter: FilterSet,
    focused: FocusedView,
    viewer: &HashSet<String>,
    sort_key: SortKey,
    sort_descending: bool,
    threaded: bool,
    now: DateTime<Local>,
) -> ComputedLayout {
    let mut messages: Vec<Arc<EmailSummary>> = truth.into_iter().map(Into::into).filter(|m| filter.matches(m, viewer) && focused.matches(m)).collect();
    sort_messages(&mut messages, sort_key, sort_descending);
    let pinned = if filter.contains(Filter::Pinned) {
        Vec::new()
    } else {
        // `partition` preserves each output's relative order, so both halves
        // stay sorted without a second `sort_messages` pass.
        let (pinned, rest): (Vec<Arc<EmailSummary>>, Vec<Arc<EmailSummary>>) = messages.into_iter().partition(|m| m.is_pinned());
        messages = rest;
        pinned
    };
    let keys = message_row_keys(&pinned).into_iter().chain(message_row_keys(&messages)).collect();
    let layout = build_layout(messages, sort_key, now, threaded, sort_descending);
    ComputedLayout { pinned, layout, keys }
}

/// A `SectionRow` fingerprint: group identity plus its label, so a relabel
/// (e.g. `LastMonth`'s label crossing a month boundary between rebuilds)
/// still counts as a change even though the group itself didn't move.
type SectionRowKey = (GroupKey, String);

fn section_row_key(group: GroupKey, label: &str) -> SectionRowKey {
    (group, label.to_string())
}

/// A `ThreadRow` header fingerprint: the header itself, shared with its row
/// object. `ThreadRow`'s derived equality covers every field the header
/// renders plus its identity, so a key needs no copy of them. Does not cover
/// the thread's own messages; those are a separate diff against the thread's
/// child store.
type ThreadRowKey = Arc<ThreadRow>;

/// The uniform per-row fingerprint every store's incremental diff runs on -
/// whichever of the three row kinds `MessageItem` can hold in that store.
#[derive(Clone, PartialEq, Eq)]
enum RowKey {
    Section(SectionRowKey),
    Thread(ThreadRowKey),
    Message(MessageRowKey),
}

/// How much of `old`'s start/end is shared with `new`'s start/end at the same
/// positions - `[prefix, len-suffix)` is the range that actually needs
/// replacing. Sound here because both sequences are always freshly
/// recomputed in sort order on every call, never a patched-in-place
/// reordering of a stable set - so a common prefix/suffix is the whole diff
/// worth computing; no interior row moves independently of the rows around
/// it changing too. Degrades to a full replace (`prefix = suffix = 0`) when
/// nothing is shared, e.g. a filter toggle or a threading-mode flip - still
/// exactly one splice either way.
struct RowDiff {
    prefix: usize,
    suffix: usize,
}

impl RowDiff {
    fn old_removed(&self, old_len: usize) -> Range<usize> {
        self.prefix..old_len - self.suffix
    }

    fn new_inserted(&self, new_len: usize) -> Range<usize> {
        self.prefix..new_len - self.suffix
    }
}

fn diff_range<K: PartialEq>(old: &[K], new: &[K]) -> RowDiff {
    let max_common = old.len().min(new.len());
    let prefix = old.iter().zip(new.iter()).take_while(|(a, b)| a == b).count();
    // The suffix search must not re-cover ground the prefix search already
    // claimed, or a short list where everything is shared could double-count
    // and yield a negative-length middle range.
    let remaining = max_common - prefix;
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take(remaining)
        .take_while(|(a, b)| a == b)
        .count();
    RowDiff { prefix, suffix }
}

/// Splices `store`'s stale middle range (per `diff_range(old_keys, new_keys)`)
/// with freshly built rows for the matching range of the new content - the
/// incremental counterpart of `store.splice(0, store.n_items(), &rows)`.
/// `row_at(i)` builds the row for `new_keys[i]`; it is only called for the
/// range that actually changed, so an event that touches one message no
/// longer allocates a row object for every message in the store just to
/// throw all but one away (MEMORY_OPTIMISATION1.md finding 7).
fn splice_diff(store: &gio::ListStore, old_keys: &[RowKey], new_keys: &[RowKey], row_at: impl Fn(usize) -> glib::Object) {
    let diff = diff_range(old_keys, new_keys);
    let removed = diff.old_removed(old_keys.len());
    let inserted: Vec<glib::Object> = diff.new_inserted(new_keys.len()).map(row_at).collect();
    store.splice(removed.start as u32, removed.len() as u32, &inserted);
}

/// A message row object for `message`, sharing its summary.
fn message_row(message: &Arc<EmailSummary>) -> glib::Object {
    glib::BoxedAnyObject::new(MessageItem::Message(message.clone())).upcast()
}

/// A section header row object.
fn section_row(group: &GroupKey, label: &str) -> glib::Object {
    glib::BoxedAnyObject::new(MessageItem::Section(SectionRow {
        group: group.clone(),
        label: label.to_string(),
    }))
    .upcast()
}

/// Keeps only the parts of `message.structure` the UI reads - attachments
/// (`window::conversation`'s attachment tiles and menu) - before the summary
/// joins the list. The text and inline parts are only needed by the account
/// session, which reads its own copy from the cache, so the list doesn't have
/// to carry them for every message it shows (MEMORY_OPTIMISATION1.md
/// finding 7). No summary in the list is ever written back to the cache or
/// sent to a session.
pub(crate) fn trim_for_list(mut message: EmailSummary) -> EmailSummary {
    if let Some(parts) = &mut message.structure {
        parts.retain(|part| part.is_attachment);
        if parts.is_empty() {
            message.structure = None;
        } else {
            parts.shrink_to_fit();
        }
    }
    message
}

/// `trim_for_list`s every message and wraps it for sharing - the form the
/// list and `UiState::unified_snapshots` hold.
pub(crate) fn share_for_list(messages: Vec<EmailSummary>) -> Vec<Arc<EmailSummary>> {
    messages.into_iter().map(|message| Arc::new(trim_for_list(message))).collect()
}

/// The list's contents as last rendered, plus the sort, filter, and threading
/// mode that produced them - the comparison `repopulate` skips a rebuild on.
/// Holds each row's `MessageRowKey` fingerprint rather than the summaries
/// themselves: the fingerprint is the only thing the comparison needs, and
/// key vectors make it a plain `Vec` equality (allocation-free) instead of a
/// per-message key rebuild on both sides of every event.
type DisplayedMessages = Option<(SortKey, bool, FilterSet, bool, FocusedView, Vec<MessageRowKey>)>;

/// What the message list's selection currently points at. The cases are
/// genuinely distinct to the reading pane: nothing selected clears it, a
/// section header leaves it alone (unreachable via click - headers are
/// unselectable, see `bind()` in `window.rs` - but kept as a defensive
/// no-op case), a single message drives it, and two or more messages show
/// a "N selected" placeholder instead - see the selection handler in
/// `window.rs`.
#[derive(Debug)]
pub enum SelectionKind {
    Empty,
    // Never constructed by `selection_kind()` today - headers are
    // unselectable, so no click/ctrl-click/shift-click can ever produce
    // this - but kept as a real variant, not deleted, so the window.rs
    // selection handler's defensive no-op arm for it has something to match
    // against if a header is ever selected some other way (e.g. a future
    // programmatic `select_item` on a header's row index).
    #[allow(dead_code)]
    Section,
    Message(Box<EmailSummary>),
    /// A conversation header alone (item 1.7): the conversation's listed
    /// messages, oldest first. Ribbon verbs act on all of them, and the
    /// reading pane shows the whole conversation.
    Thread(ThreadId, Vec<EmailSummary>),
    Multiple(Vec<EmailSummary>),
}

/// One selected row's identity, header or message - what a rebuild restores
/// the highlight from, since a selected conversation header has no message
/// identity of its own.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum RowIdentity {
    Message(MailboxId, Uid),
    Thread(ThreadId),
}

/// What the reading pane should show for the current selection (item 1.7).
/// A message that belongs to a listed conversation, or the conversation's
/// header, shows the whole conversation; a lone message (or any message
/// when conversations are off) shows on its own, as before.
#[derive(Debug)]
pub enum ReadingTarget {
    Empty,
    Single(Box<EmailSummary>),
    /// `messages` are the conversation's listed messages; `focus` is the
    /// selected child row, or `None` when the header itself is selected.
    Conversation {
        id: ThreadId,
        messages: Vec<EmailSummary>,
        focus: Option<(MailboxId, Uid)>,
    },
    Multiple(Vec<EmailSummary>),
}

/// Resolves a selection into a reading-pane target. `conversation_of` names
/// the listed conversation (identity and messages) a message belongs to,
/// or `None` for a message shown on its own - always `None` while
/// conversations are off, since the list then has no conversation rows.
pub fn reading_target_for(kind: SelectionKind, conversation_of: impl Fn(&EmailSummary) -> Option<(ThreadId, Vec<EmailSummary>)>) -> ReadingTarget {
    match kind {
        SelectionKind::Empty | SelectionKind::Section => ReadingTarget::Empty,
        SelectionKind::Multiple(summaries) => ReadingTarget::Multiple(summaries),
        SelectionKind::Thread(id, messages) => ReadingTarget::Conversation { id, messages, focus: None },
        SelectionKind::Message(summary) => match conversation_of(&summary) {
            Some((id, messages)) if messages.len() > 1 => ReadingTarget::Conversation {
                id,
                messages,
                focus: Some((summary.mailbox.clone(), summary.uid)),
            },
            _ => ReadingTarget::Single(summary),
        },
    }
}

/// The newest of a conversation's messages - what single-message verbs
/// (Reply, Forward, Open, Print) act on when a conversation header is the
/// target, as in Outlook.
pub fn newest_message(messages: &[EmailSummary]) -> Option<EmailSummary> {
    messages.iter().max_by_key(|m| m.date).cloned()
}

/// A child `gio::ListStore` (a section's or a thread's) paired with the
/// `RowKey` fingerprints of what it currently displays - `repopulate`'s diff
/// target for that store on the next rebuild.
struct TrackedStore {
    store: gio::ListStore,
    keys: Vec<RowKey>,
}

impl TrackedStore {
    fn new() -> Self {
        TrackedStore {
            store: gio::ListStore::new::<glib::BoxedAnyObject>(),
            keys: Vec::new(),
        }
    }
}

/// The message list's model: a `Gtk.TreeListModel` whose root rows are
/// collapsible date sections and whose children are either the messages in
/// each (unthreaded) or collapsible conversation headers whose own children
/// are their messages (threaded), plus the selection over it. Replaces what
/// used to be a flat `gio::ListStore` of messages paired with a
/// `SingleSelection`.
///
/// The selection is a `MultiSelection` (not `SingleSelection`) so batch
/// actions can act on more than one message - `GtkListView` handles
/// ctrl/shift-click natively once bound to a multi-selection model, and the
/// per-row checkbox in `window.rs` toggles the same underlying selection
/// through the ordinary `GtkSelectionModel` interface. Unlike
/// `SingleSelection`, `MultiSelection` never autoselects row 0 on a rebuild -
/// see `restore_selection`'s doc for what that means for this model.
///
/// Cloning is cheap and shares the same underlying model - handlers close
/// over clones freely, exactly as they did over the old store/selection pair.
#[derive(Clone)]
pub struct MessageListModel {
    /// The tree's root level: `Section` rows when grouped, `Message` rows
    /// when flat.
    root: gio::ListStore,
    /// `root`'s content as last spliced, as `RowKey` fingerprints - the diff
    /// target `repopulate` compares against to find the middle range that
    /// actually changed, so a rebuild only touches the rows that did.
    root_keys: Rc<RefCell<Vec<RowKey>>>,
    tree: gtk::TreeListModel,
    pub selection: gtk::MultiSelection,
    /// One child store per bucket, handed out by the tree's create-child
    /// closure, plus that store's content as last spliced (`root_keys`'s
    /// per-section counterpart - kept alongside the store, not in a parallel
    /// map, so a store and its diff target can never desync). These must
    /// outlive any individual rebuild: a `TreeListRow` that survives a
    /// `splice` still holds the child model it was given, so swapping in a
    /// fresh store would leave that row pointing at a discarded one.
    /// Rebuilds splice *into* these instead. A group that leaves the layout is
    /// forgotten once its row is gone (`prune_sections`).
    sections: Rc<RefCell<HashMap<GroupKey, TrackedStore>>>,
    /// One child store per conversation, for the thread rows' own children -
    /// the third tree level, only populated while threading is on. Same
    /// outlive-the-rebuild discipline and diff-target pairing as `sections`;
    /// a conversation that leaves the layout is forgotten (`clear_threads`).
    threads: Rc<RefCell<HashMap<ThreadId, TrackedStore>>>,
    /// Sections the user has collapsed. Collapse is the exception, so an
    /// absent group means expanded and a newly-appearing section defaults
    /// open. Lives outside the model so it survives the constant rebuilds
    /// (cache replay, live sync, on-demand sync) that recreate every row.
    collapsed: Rc<RefCell<HashSet<GroupKey>>>,
    /// Conversations the user has collapsed, keyed by the thread's stable
    /// `(mailbox, thread key)` identity - the same discipline as `collapsed`,
    /// and the reason `ThreadRow` keeps its id rather than deriving anything
    /// from display data. Kept even across threading-mode toggles (a capture
    /// only rewrites it when thread rows were actually on screen), so
    /// off-and-on doesn't forget the user's collapses.
    collapsed_threads: Rc<RefCell<HashSet<ThreadId>>>,
    /// Whether the Pinned section is collapsed. Kept separate from
    /// `collapsed` rather than folded in as one more `GroupKey` member -
    /// see `capture_collapsed`/`apply_expansion`'s matching special cases.
    collapsed_pinned: Rc<Cell<bool>>,
    /// Whether conversations render collapsed under their headers (on) or as
    /// bare messages (off). Owned by the model rather than `UiState`, like
    /// `filter`, so the rebuild-skipping check in `repopulate` can compare it
    /// without threading it through every call site; `set_threaded` is the
    /// one way in.
    threaded: Rc<RefCell<bool>>,
    /// What's currently on screen, in display order, and the sort + filter
    /// that produced it, stored as each row's `MessageRowKey` fingerprint.
    /// Kept here rather than in `UiState` so `repopulate` never has to hold a
    /// `UiState` borrow across a `splice` - which synchronously re-enters the
    /// selection handler, and would panic on the re-borrow.
    displayed: Rc<RefCell<DisplayedMessages>>,
    /// The *unfiltered* message set from the last `repopulate` - the source
    /// of truth a filter change re-renders from. `displayed` is derived from
    /// this (filtered, then sorted), so toggling the filter off can bring
    /// back messages the filtered subset no longer contains.
    ///
    /// Shared with the row objects and row keys (see `MessageItem::Message`),
    /// so the list holds one copy of each message rather than one per place
    /// that looks at it.
    truth: Rc<RefCell<Vec<Arc<EmailSummary>>>>,
    /// The active filters, applied inside `repopulate` to every incoming
    /// message set. Owned by the model rather than `UiState` (unlike the
    /// sort), so every caller that rebuilds the list gets the same subset
    /// without threading the filters through each call site.
    filter: Rc<RefCell<FilterSet>>,
    /// The active Focused Inbox bucket (M-03 / item 5.4), applied inside
    /// `repopulate` alongside `filter`. Owned by the model, like `filter`, so a
    /// tab switch re-renders from `truth` without threading it through every
    /// call site.
    focused: Rc<RefCell<FocusedView>>,
    /// The viewer's own lowercased email addresses (every connected account's
    /// address), used to evaluate [`Filter::ToMe`]. Empty until the window
    /// seeds it, which makes `ToMe` match nothing - a safe default.
    viewer: Rc<RefCell<HashSet<String>>>,
    /// Bumped on every `repopulate` call (both the inline and background
    /// paths), and captured at the start of a background dispatch. When that
    /// dispatch's reply lands, it's discarded unless this still reads the
    /// same value - otherwise a newer call (a rapid filter toggle, mailbox
    /// switch, or another sync) has already superseded it. Same idiom as
    /// `RecipientEntry::suggestion_generation`.
    generation: Rc<Cell<u64>>,
    /// The background dispatcher for `repopulate`'s pure compute prefix on a
    /// mailbox large enough for it to matter (see `BACKGROUND_REPOPULATE_THRESHOLD`).
    /// `None` for a model built via the plain `build()` (every test) - those
    /// always take the inline path, so no test needs a real `Worker` (an OS
    /// thread plus a tokio runtime) just to construct a model.
    worker: Option<Rc<Worker>>,
    /// The widgets this model is rendered through, set once by `window.rs`
    /// via `attach_scroller` right after it builds them - the only reason the
    /// model knows about widgets at all is `apply_layout`'s stay-at-the-top
    /// re-pin (see `pin_to_top`). `None` in every test-built model, and in a
    /// model whose widgets haven't been wired yet; both simply skip the pin.
    scroller: Rc<RefCell<Option<(gtk::ScrolledWindow, gtk::ListView)>>>,
}

/// Above this many messages, `repopulate`'s pure-data prefix (filter + sort +
/// row-key fingerprinting + `build_layout`) is dispatched to the `Worker`'s
/// blocking pool instead of running inline. Below it, the cost is
/// imperceptible and dispatching would only add latency and complexity for
/// nothing.
///
/// Chosen from a release-build timing probe (`repopulate_cost_at_scale`):
/// 1,000 messages cost ~1.0ms total, 10,000 ~9.2ms (the first point close to
/// a 16ms frame budget), 50,000 ~40ms, 100,000 ~74ms. 5,000 leaves headroom
/// under that budget once the still-inline splice/`capture_collapsed`/
/// `restore_selection` cost is added on top.
const BACKGROUND_REPOPULATE_THRESHOLD: usize = 5_000;

/// How far down the list still counts as "at the top" for `apply_layout`'s
/// re-pin - roughly one row's height, so a sub-pixel residue left by kinetic
/// scrolling (or a few pixels of overscroll) can't silently disable it.
const AT_TOP_THRESHOLD_PX: f64 = 48.0;

impl MessageListModel {
    /// Builds a model that always computes `repopulate`'s layout inline,
    /// regardless of size - used by every test (all of which use fixture
    /// lists far under `BACKGROUND_REPOPULATE_THRESHOLD` anyway) so no test
    /// needs a real `Worker` just to construct a model. The app itself always
    /// has a `Worker` and uses `build_with_worker`.
    #[cfg(test)]
    pub fn build() -> Self {
        Self::build_internal(None)
    }

    /// Builds a model that dispatches `repopulate`'s pure-compute prefix to
    /// `worker`'s blocking pool once the incoming message set exceeds
    /// `BACKGROUND_REPOPULATE_THRESHOLD`. Used at the app's one real
    /// construction site (`window.rs`'s `build_window`).
    pub fn build_with_worker(worker: Rc<Worker>) -> Self {
        Self::build_internal(Some(worker))
    }

    fn build_internal(worker: Option<Rc<Worker>>) -> Self {
        let root = gio::ListStore::new::<glib::BoxedAnyObject>();
        let sections: Rc<RefCell<HashMap<GroupKey, TrackedStore>>> = Rc::new(RefCell::new(HashMap::new()));
        let threads: Rc<RefCell<HashMap<ThreadId, TrackedStore>>> = Rc::new(RefCell::new(HashMap::new()));
        let tree = gtk::TreeListModel::new(root.clone(), false, false, {
            let sections = sections.clone();
            let threads = threads.clone();
            move |item| {
                let boxed = item.downcast_ref::<glib::BoxedAnyObject>()?;
                let item = boxed.borrow::<MessageItem>();
                let store = match &*item {
                    // A section's children are its conversation headers and
                    // lone messages.
                    MessageItem::Section(section) => sections.borrow_mut().entry(section.group.clone()).or_insert_with(TrackedStore::new).store.clone(),
                    // A conversation's children are its messages.
                    MessageItem::Thread(thread) => threads.borrow_mut().entry(thread.id.clone()).or_insert_with(TrackedStore::new).store.clone(),
                    // A message is a leaf: no child model, no expander.
                    MessageItem::Message(_) => return None,
                };
                Some(store.upcast::<gio::ListModel>())
            }
        });
        // `passthrough = false` (as in the folder tree) means the selection
        // and the row factory see `Gtk.TreeListRow`s, which is what drives
        // the section expanders. `autoexpand = false` because expansion is
        // driven from `collapsed`, not left to the model.
        let selection = gtk::MultiSelection::new(Some(tree.clone()));
        MessageListModel {
            root,
            root_keys: Rc::new(RefCell::new(Vec::new())),
            tree,
            selection,
            sections,
            threads,
            collapsed: Rc::new(RefCell::new(HashSet::new())),
            collapsed_threads: Rc::new(RefCell::new(HashSet::new())),
            collapsed_pinned: Rc::new(Cell::new(false)),
            threaded: Rc::new(RefCell::new(true)),
            displayed: Rc::new(RefCell::new(None)),
            truth: Rc::new(RefCell::new(Vec::new())),
            filter: Rc::new(RefCell::new(FilterSet::none())),
            focused: Rc::new(RefCell::new(FocusedView::All)),
            viewer: Rc::new(RefCell::new(HashSet::new())),
            generation: Rc::new(Cell::new(0)),
            worker,
            scroller: Rc::new(RefCell::new(None)),
        }
    }

    /// Tells the model which widgets it is being rendered through, so
    /// `apply_layout` can keep the list pinned to the top when new mail lands
    /// while the user is already there (see `pin_to_top`). Called once, from
    /// `window.rs`'s `build_ui`, immediately after the `ListView` and its
    /// `ScrolledWindow` are built; a model that never gets this call behaves
    /// exactly as it did before the pin existed.
    pub fn attach_scroller(&self, scroller: &gtk::ScrolledWindow, view: &gtk::ListView) {
        *self.scroller.borrow_mut() = Some((scroller.clone(), view.clone()));
    }

    /// Whether the list is currently scrolled to (or within one row of) the
    /// top. `false` when no widgets are attached - nothing to pin, and no way
    /// to know. Read *before* `apply_layout` splices anything, because the
    /// splice itself is what moves the adjustment.
    fn scroll_at_top(&self) -> bool {
        match &*self.scroller.borrow() {
            Some((scroller, _)) => scroller.vadjustment().value() <= AT_TOP_THRESHOLD_PX,
            None => false,
        }
    }

    /// Whether keyboard focus is on the attached list view or one of its
    /// rows. `false` when no widgets are attached. Read *before*
    /// `apply_layout` splices anything, for the same reason as
    /// `scroll_at_top`: the splice can destroy the focused row.
    fn list_has_focus(&self) -> bool {
        let Some((_, view)) = self.scroller.borrow().clone() else {
            return false;
        };
        let focus = view.root().and_then(|root| root.focus());
        focus.is_some_and(|widget| widget == *view.upcast_ref::<gtk::Widget>() || widget.is_ancestor(&view))
    }

    /// Moves the list's keyboard focus to row `index` - not its selection,
    /// which the caller has already set - so the arrow keys move on from
    /// that row. `GtkListView` keeps its own focus position, separate from
    /// the selection, and loses it when the focused row is spliced out; with
    /// none, the next arrow key starts again at row 0.
    fn focus_row(&self, index: u32) {
        let Some((_, view)) = self.scroller.borrow().clone() else {
            return;
        };
        if index < self.selection.n_items() {
            view.scroll_to(index, gtk::ListScrollFlags::FOCUS, None);
        }
    }

    /// Puts the viewport back at row 0 after a rebuild that started there.
    ///
    /// `GtkListView` anchors its viewport to an *item*, not to a pixel offset:
    /// when a rebuild splices new rows in above the anchored (focused or
    /// selected) row, `GtkListBase` compensates by raising the scroll value so
    /// that row stays visually still - which pushes the newly arrived mail off
    /// the top of the view, exactly where the user was looking. `scroll_to` is
    /// the load-bearing call here rather than a bare `set_value`: it re-points
    /// that anchor at item 0, so the next size-allocate doesn't simply undo the
    /// adjustment. The flags are empty on purpose - `FOCUS`/`SELECT` would move
    /// the highlight, and the user's selected message must keep both its
    /// highlight and the reading pane it drives. The `set_value` afterwards
    /// covers the case where the view isn't allocated yet and so has no anchor
    /// to move.
    fn pin_to_top(&self) {
        let Some((scroller, view)) = self.scroller.borrow().clone() else {
            return;
        };
        // `scroll_to` on an empty model is a programming error to GTK.
        if self.selection.n_items() == 0 {
            return;
        }
        view.scroll_to(0, gtk::ListScrollFlags::empty(), None);
        scroller.vadjustment().set_value(0.0);
    }

    /// Every message the list is currently backed by, before filtering - the
    /// unfiltered source of truth. Lets a sort or filter change re-order /
    /// re-subset the visible list without re-fetching: single-mailbox views
    /// keep no snapshot in `UiState` (only the unified view does), so this is
    /// the only copy of what's being shown.
    ///
    /// An owned copy, for callers that edit it and hand it back to
    /// `repopulate`; `shared_messages` and `find_message` are cheaper when
    /// only reading.
    pub fn all_messages(&self) -> Vec<EmailSummary> {
        self.truth.borrow().iter().map(|message| (**message).clone()).collect()
    }

    /// The message `(mailbox, uid)` the list is backed by, if any - filtered
    /// out or not.
    pub fn find_message(&self, mailbox: &MailboxId, uid: Uid) -> Option<EmailSummary> {
        self.truth.borrow().iter().find(|m| m.mailbox == *mailbox && m.uid == uid).map(|m| (**m).clone())
    }

    /// Replaces each message `edit` returns a new version of and re-renders,
    /// leaving every other message shared as it was - the copy-free form of
    /// `all_messages` → edit → `repopulate` for a patch that touches a few
    /// messages (a preview or flag change). Returns whether anything changed;
    /// nothing is re-rendered when nothing did.
    pub fn patch_messages(&self, mut edit: impl FnMut(&EmailSummary) -> Option<EmailSummary>, sort_key: SortKey, sort_descending: bool) -> bool {
        let changed = {
            let mut truth = self.truth.borrow_mut();
            let mut changed = false;
            for message in truth.iter_mut() {
                if let Some(updated) = edit(message) {
                    *message = Arc::new(trim_for_list(updated));
                    changed = true;
                }
            }
            changed
        };
        if changed {
            self.recompute_and_apply(sort_key, sort_descending);
        }
        changed
    }

    /// Reuses the summaries already in `truth` for every incoming message
    /// that is identical to one of them, so a sync that re-delivers an
    /// unchanged folder (most IDLE wakes, every cache replay) doesn't leave
    /// the list holding the old copy in its rows and keys and a new, equal
    /// copy in `truth`. It also lets the row-key comparisons take their
    /// pointer-equality shortcut for every unchanged row.
    pub(crate) fn intern(&self, incoming: Vec<Arc<EmailSummary>>) -> Vec<Arc<EmailSummary>> {
        let truth = self.truth.borrow();
        if truth.is_empty() {
            return incoming;
        }
        let existing: HashMap<(&str, Uid), &Arc<EmailSummary>> = truth.iter().map(|m| ((m.mailbox.0.as_str(), m.uid), m)).collect();
        incoming
            .into_iter()
            .map(|message| match existing.get(&(message.mailbox.0.as_str(), message.uid)) {
                Some(current) if Arc::ptr_eq(current, &message) || **current == message => (*current).clone(),
                _ => message,
            })
            .collect()
    }

    /// The active filter set, for the window's filter-menu actions to toggle.
    pub fn filter(&self) -> FilterSet {
        *self.filter.borrow()
    }

    /// The selected row's message, or `None` when nothing is selected, the
    /// selection has landed on a section header, or more than one message is
    /// selected.
    /// With a conversation header selected, its newest message - what
    /// single-message verbs act on, as in Outlook.
    pub fn selected_summary(&self) -> Option<EmailSummary> {
        match self.selection_kind() {
            SelectionKind::Message(summary) => Some(*summary),
            SelectionKind::Thread(_, messages) => newest_message(&messages),
            _ => None,
        }
    }

    /// Every message currently selected, in ascending row-position order. A
    /// selected conversation header stands for every listed message of its
    /// conversation (item 1.7), each listed once even when some of its rows
    /// are selected too. A lone section header can never appear here since
    /// section headers are unselectable (see `bind()` in `window.rs`).
    pub fn selected_summaries(&self) -> Vec<EmailSummary> {
        let mut out = Vec::new();
        let mut seen: HashSet<(MailboxId, Uid)> = HashSet::new();
        for row in self.selected_rows() {
            let messages = match row {
                RowIdentity::Message(..) => Vec::new(),
                RowIdentity::Thread(id) => self.thread_messages(&id),
            };
            for summary in messages {
                if seen.insert((summary.mailbox.clone(), summary.uid)) {
                    out.push(summary);
                }
            }
        }
        for p in self.selected_positions() {
            if let Some(summary) = self.summary_at(p) {
                if seen.insert((summary.mailbox.clone(), summary.uid)) {
                    out.push(summary);
                }
            }
        }
        out
    }

    /// The flat positions of every selected row, ascending.
    fn selected_positions(&self) -> Vec<u32> {
        let bitset = self.selection.selection();
        let mut out = Vec::with_capacity(bitset.size() as usize);
        if let Some((mut iter, first)) = gtk::BitsetIter::init_first(&bitset) {
            let mut pos = Some(first);
            while let Some(p) = pos {
                out.push(p);
                pos = iter.next();
            }
        }
        out
    }

    /// The identity of every selected row, header or message.
    fn selected_rows(&self) -> Vec<RowIdentity> {
        self.selected_positions().into_iter().filter_map(|p| self.row_identity_at(p)).collect()
    }

    pub fn selection_kind(&self) -> SelectionKind {
        let rows = self.selected_rows();
        if let [RowIdentity::Thread(id)] = rows.as_slice() {
            return SelectionKind::Thread(id.clone(), self.thread_messages(id));
        }
        let mut summaries = self.selected_summaries();
        match summaries.len() {
            0 => SelectionKind::Empty,
            1 => SelectionKind::Message(Box::new(summaries.remove(0))),
            _ => SelectionKind::Multiple(summaries),
        }
    }

    /// What the reading pane shows for the current selection (item 1.7): a
    /// header, or a message inside a listed conversation, shows the whole
    /// conversation.
    pub fn reading_target(&self) -> ReadingTarget {
        reading_target_for(self.selection_kind(), |summary| {
            let id = self.conversation_of(&summary.mailbox, summary.uid)?;
            let messages = self.thread_messages(&id);
            Some((id, messages))
        })
    }

    /// The listed conversation `(mailbox, uid)` belongs to, or `None` when
    /// the message isn't under a conversation header (a lone message, or
    /// conversations are off).
    pub fn conversation_of(&self, mailbox: &MailboxId, uid: Uid) -> Option<ThreadId> {
        if !*self.threaded.borrow() {
            return None;
        }
        let threads = self.threads.borrow();
        threads
            .iter()
            .find(|(_, tracked)| {
                (0..tracked.store.n_items())
                    .filter_map(|i| tracked.store.item(i).and_downcast::<glib::BoxedAnyObject>())
                    .any(|boxed| matches!(&*boxed.borrow::<MessageItem>(), MessageItem::Message(m) if m.mailbox == *mailbox && m.uid == uid))
            })
            .map(|(id, _)| id.clone())
    }

    /// The `EmailSummary` at flat list position `position`; for a
    /// conversation header, its newest message (Outlook opens that one on
    /// Enter / double-click); `None` for a section header. Used by the
    /// message list view's `activate` handler, whose position is relative
    /// to the same model (`selection`) `summary_at` walks.
    pub fn summary_at_position(&self, position: u32) -> Option<EmailSummary> {
        match self.row_identity_at(position)? {
            RowIdentity::Thread(id) => newest_message(&self.thread_messages(&id)),
            RowIdentity::Message(..) => self.summary_at(position),
        }
    }

    /// Every listed message of the conversation `id`, whether or not its
    /// header is expanded - what a right-click on a conversation header acts
    /// on (item 1.17). Messages hidden by the active filter aren't listed,
    /// so they aren't included either.
    pub fn thread_messages(&self, id: &ThreadId) -> Vec<EmailSummary> {
        let threads = self.threads.borrow();
        let Some(tracked) = threads.get(id) else { return Vec::new() };
        (0..tracked.store.n_items())
            .filter_map(|i| tracked.store.item(i).and_downcast::<glib::BoxedAnyObject>())
            .filter_map(|boxed| match &*boxed.borrow::<MessageItem>() {
                MessageItem::Message(summary) => Some((**summary).clone()),
                MessageItem::Section(_) | MessageItem::Thread(_) => None,
            })
            .collect()
    }

    /// The full `EmailSummary` at flat position `i`, or `None` if that row is
    /// a section or thread header. Like `message_at`, but cloning the whole
    /// summary rather than just its `(mailbox, uid)` identity - `message_at`
    /// stays separate since `restore_selection`'s identity-only walk
    /// shouldn't pay for a clone it doesn't need.
    fn summary_at(&self, i: u32) -> Option<EmailSummary> {
        let row = self.selection.item(i).and_downcast::<gtk::TreeListRow>()?;
        let boxed = row.item().and_downcast::<glib::BoxedAnyObject>()?;
        let item = boxed.borrow::<MessageItem>();
        match &*item {
            MessageItem::Message(summary) => Some((**summary).clone()),
            MessageItem::Section(_) | MessageItem::Thread(_) => None,
        }
    }

    /// Replaces the list's contents with `messages` in the given sort order,
    /// filtered by the active [`FilterSet`], grouped under headers derived
    /// from the sort key, preserving the current highlight and the user's
    /// collapsed sections where possible.
    ///
    /// The *unfiltered* `messages` are kept as the model's source of truth
    /// before the filter is applied, so `set_filter` and the sort controls can
    /// re-derive the display from the full set rather than from an
    /// already-filtered subset.
    ///
    /// A no-op when the incoming list is identical to what's already
    /// displayed: the startup burst - each account's cache replay plus its
    /// live sync plus the app's on-demand syncs - delivers the same envelope
    /// set several times in a row, and rebuilding for each one would tear
    /// down and rebuild every row for nothing, needlessly re-running
    /// `restore_selection` below and risking a spurious flicker in the
    /// reading pane even though the selection ultimately restores to the
    /// same place.
    ///
    /// Every model mutation in `apply_layout` below - each `splice`, each
    /// `set_expanded` - synchronously fires `items-changed`, which reaches
    /// the selection handler and thence `UiState`. So no `RefCell` borrow may
    /// be held across one; each step snapshots what it needs and drops the
    /// borrow first.
    ///
    /// Above `BACKGROUND_REPOPULATE_THRESHOLD` messages, the pure compute
    /// (`compute_layout`: filter, sort, fingerprint, bucket) is dispatched to
    /// `self.worker`'s blocking pool instead of running inline, so a large
    /// mailbox's sync doesn't stall the GTK main thread. `self.generation` is
    /// bumped on every call (both paths) and captured before a background
    /// dispatch; if a newer call - a rapid filter toggle, a mailbox switch,
    /// another sync - starts before that dispatch's reply lands, the reply is
    /// discarded as stale instead of applying an out-of-date layout over
    /// whatever the newer call already rendered (same idiom as
    /// `RecipientEntry::suggestion_generation`).
    pub fn repopulate(&self, messages: Vec<EmailSummary>, sort_key: SortKey, sort_descending: bool) {
        self.repopulate_shared(share_for_list(messages), sort_key, sort_descending);
    }

    /// `repopulate` for messages already wrapped by `share_for_list` - the
    /// All Inboxes rebuilds, which share the summaries with
    /// `UiState::unified_snapshots` instead of copying them.
    pub fn repopulate_shared(&self, messages: Vec<Arc<EmailSummary>>, sort_key: SortKey, sort_descending: bool) {
        // Remember the full, unfiltered set first - a filter toggle
        // re-renders from this, so messages hidden by the filter aren't lost.
        // `compute_layout` only ever sees the filtered subset, but `truth`
        // must still see every incoming change - including one the filter
        // hides - or a later filter toggle would render stale data.
        let messages = self.intern(messages);
        *self.truth.borrow_mut() = messages;
        self.recompute_and_apply(sort_key, sort_descending);
    }

    /// Splices one account's slice into `truth` in place - for the unified
    /// ("All Inboxes") view, where `truth` is the merge of every connected
    /// account's Inbox and a single account's sync should cost O(that
    /// account's messages), not O(every account's combined total). `truth`
    /// must already be in `unified_merge_order`; this method preserves that
    /// invariant so repeated calls keep working. `new_slice` must contain
    /// only messages belonging to `mailbox` - a `MessagesUpdated` payload
    /// always satisfies this (it's scoped to one mailbox at the source), so a
    /// violation is a logic bug worth catching in debug builds rather than a
    /// runtime condition to handle.
    ///
    /// `new_slice` comes from `share_for_list`, shared with the mailbox's
    /// `UiState::unified_snapshots` entry.
    pub fn repopulate_unified_slice(&self, mailbox: &MailboxId, new_slice: Vec<Arc<EmailSummary>>, sort_key: SortKey, sort_descending: bool) {
        debug_assert!(
            new_slice.iter().all(|m| &m.mailbox == mailbox),
            "repopulate_unified_slice: new_slice must belong to `mailbox`"
        );
        let mut new_slice = self.intern(new_slice);
        {
            let mut truth = self.truth.borrow_mut();
            let rest = std::mem::take(&mut *truth).into_iter().filter(|m| &m.mailbox != mailbox);
            new_slice.sort_by(|a, b| unified_merge_order(a, b));
            new_slice.dedup_by(|a, b| a.mailbox == b.mailbox && a.uid == b.uid);
            *truth = merge_by_order(rest, new_slice.into_iter());
        }
        self.recompute_and_apply(sort_key, sort_descending);
    }

    /// The compute-and-apply tail shared by `repopulate` and
    /// `repopulate_unified_slice`: filter/sort/fingerprint/bucket `truth`
    /// (`compute_layout`, offloaded to the worker above
    /// `BACKGROUND_REPOPULATE_THRESHOLD`), then splice the result onto the
    /// GTK model (`apply_layout`). See `repopulate`'s doc comment for the
    /// generation-guard rationale.
    fn recompute_and_apply(&self, sort_key: SortKey, sort_descending: bool) {
        let filter = *self.filter.borrow();
        let focused = *self.focused.borrow();
        let viewer = self.viewer.borrow().clone();
        let threaded = *self.threaded.borrow();
        let now = Local::now();
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);

        // The full (unfiltered) truth to hand to `compute_layout` - inline or
        // on the blocking pool, either way it needs an owned `Vec` to
        // filter/sort/consume. Only the `Arc`s are cloned, not the messages.
        let truth_snapshot = self.truth.borrow().clone();

        let worker = if truth_snapshot.len() > BACKGROUND_REPOPULATE_THRESHOLD {
            self.worker.as_ref()
        } else {
            None
        };
        let Some(worker) = worker else {
            // Small enough to be imperceptible inline (or no worker - every
            // test-built model), or under the threshold: compute and apply
            // in the same call, exactly as before this split existed.
            let computed = compute_layout(truth_snapshot, filter, focused, &viewer, sort_key, sort_descending, threaded, now);
            self.apply_layout(sort_key, sort_descending, filter, focused, threaded, now, computed);
            return;
        };

        let (reply_tx, reply_rx) = async_channel::bounded(1);
        worker.spawn(async move {
            if let Ok(result) = tokio::task::spawn_blocking(move || compute_layout(truth_snapshot, filter, focused, &viewer, sort_key, sort_descending, threaded, now)).await {
                let _ = reply_tx.send(result).await;
            }
        });
        let model = self.clone();
        glib::spawn_future_local(async move {
            let Ok(computed) = reply_rx.recv().await else { return };
            if model.generation.get() != generation {
                return;
            }
            model.apply_layout(sort_key, sort_descending, filter, focused, threaded, now, computed);
        });
    }

    /// The GTK-touching half of `repopulate`: given an already-computed
    /// layout (either just now, inline, or from a background
    /// `compute_layout` dispatch), does the no-op check, snapshots collapse
    /// and selection state, and splices the result into the tree. See
    /// `repopulate`'s doc comment for the two ways this gets called.
    #[allow(clippy::too_many_arguments)]
    fn apply_layout(&self, sort_key: SortKey, sort_descending: bool, filter: FilterSet, focused: FocusedView, threaded: bool, now: DateTime<Local>, computed: ComputedLayout) {
        let ComputedLayout { pinned, layout, keys } = computed;
        // The sort is part of the comparison, not just the contents: a list
        // can be element-identical under ascending and descending order yet
        // still need re-grouping, because the sections come out mirrored. So
        // is the filter - a change to it must rebuild even when the surviving
        // subset happens to be element-identical. And so is the threading
        // mode: the same message set renders a different tree under
        // conversations than under bare messages, and flipping the View-tab
        // toggle must rebuild even when nothing else moved.
        let unchanged = self
            .displayed
            .borrow()
            .as_ref()
            .is_some_and(|(key, descending, shown_filter, shown_threaded, shown_focused, current_keys)| {
                *key == sort_key && *descending == sort_descending && *shown_filter == filter && *shown_threaded == threaded && *shown_focused == focused && *current_keys == keys
            });
        if unchanged {
            return;
        }

        // Whether the user is sitting at the top of the list, read before the
        // splices move the adjustment - see `pin_to_top` for why arriving mail
        // otherwise lands off-screen above them.
        let was_at_top = self.scroll_at_top();
        // Likewise whether keyboard focus is in the list: the splices can
        // destroy the focused row widget, after which focus is elsewhere.
        let had_focus = self.list_has_focus();

        // Snapshot what the user has collapsed before anything is spliced.
        self.capture_collapsed();

        // Remember the current highlight(s) before the rebuild wipes them:
        // the splices drop the old row objects, which would otherwise lose
        // the user's selection every time a delete/archive/snooze lands a
        // `MessagesUpdated`. The single previously-focused position is kept
        // separately (only meaningful when exactly one row was selected) as
        // the N=1 fallback `restore_selection` uses when that one row didn't
        // survive the rebuild.
        let bitset = self.selection.selection();
        let previous_selection = self.selected_rows();
        let previous_single_index = if bitset.size() == 1 {
            gtk::BitsetIter::init_first(&bitset).map(|(_, first)| first).unwrap_or(gtk::INVALID_LIST_POSITION)
        } else {
            gtk::INVALID_LIST_POSITION
        };

        *self.displayed.borrow_mut() = Some((sort_key, sort_descending, filter, threaded, focused, keys));

        // The Pinned section, spliced first and unconditionally -
        // it exists independent of `layout`'s own grouping/threading mode,
        // so every arm below prepends its root row (if any) and folds its
        // bucket into whatever set it hands `clear_sections`.
        let (pinned_live, pinned_root_keys, pinned_root_rows) = self.splice_pinned_section(&pinned, now);

        match layout {
            ListLayout::Grouped(sections) => {
                // Children before roots: a root row whose child store is
                // already correct spends no time reporting a stale child
                // count to the tree model.
                let mut live: HashSet<GroupKey> = pinned_live;
                live.extend(sections.iter().map(|(group, _, _)| group.clone()));
                for (group, _, messages) in &sections {
                    let new_keys: Vec<RowKey> = messages.iter().map(|m| RowKey::Message(message_row_key(m))).collect();
                    // Store handle cloned and the borrow dropped *before*
                    // splicing: `items-changed` re-enters synchronously, and
                    // a held `RefCell` borrow across it would panic on the
                    // re-borrow (same discipline `clear_sections` already
                    // follows below).
                    let (store, old_keys) = {
                        let mut sections = self.sections.borrow_mut();
                        let tracked = sections.entry(group.clone()).or_insert_with(TrackedStore::new);
                        let old_keys = std::mem::replace(&mut tracked.keys, new_keys.clone());
                        (tracked.store.clone(), old_keys)
                    };
                    splice_diff(&store, &old_keys, &new_keys, |i| message_row(&messages[i]));
                }
                self.clear_sections(&live);
                // A grouped layout holds no thread rows, so every thread store
                // drains too - stale threads must not survive into a rebuild
                // that re-threads and finds the same id again.
                self.clear_threads(&HashSet::new());

                let pinned_rows = pinned_root_rows.len();
                let mut new_keys: Vec<RowKey> = pinned_root_keys;
                new_keys.extend(sections.iter().map(|(group, label, _)| RowKey::Section(section_row_key(group.clone(), label))));
                let old_keys = std::mem::replace(&mut *self.root_keys.borrow_mut(), new_keys.clone());
                splice_diff(&self.root, &old_keys, &new_keys, |i| match i.checked_sub(pinned_rows) {
                    None => pinned_root_rows[i].clone(),
                    Some(i) => section_row(&sections[i].0, &sections[i].1),
                });
                self.prune_sections(&live);
                self.apply_expansion();
            }
            ListLayout::Threaded(sections) => {
                // Two child levels to splice before the roots: each section's
                // store holds its conversation headers and lone messages, and
                // each conversation's store holds its messages.
                let mut live_groups: HashSet<GroupKey> = pinned_live;
                live_groups.extend(sections.iter().map(|(group, _, _)| group.clone()));
                let mut live_threads: HashSet<ThreadId> = HashSet::new();
                for (group, _, entries) in &sections {
                    let new_keys: Vec<RowKey> = entries
                        .iter()
                        .map(|entry| match entry {
                            ThreadEntry::Thread(thread) => RowKey::Thread(thread.row.clone()),
                            ThreadEntry::Single(message) => RowKey::Message(message_row_key(message)),
                        })
                        .collect();
                    // See the `Grouped` arm's comment: store handle cloned
                    // and the borrow dropped before splicing.
                    let (store, old_keys) = {
                        let mut sections = self.sections.borrow_mut();
                        let tracked = sections.entry(group.clone()).or_insert_with(TrackedStore::new);
                        let old_keys = std::mem::replace(&mut tracked.keys, new_keys.clone());
                        (tracked.store.clone(), old_keys)
                    };
                    splice_diff(&store, &old_keys, &new_keys, |i| match &entries[i] {
                        ThreadEntry::Thread(thread) => glib::BoxedAnyObject::new(MessageItem::Thread(thread.row.clone())).upcast(),
                        ThreadEntry::Single(message) => message_row(message),
                    });

                    for entry in entries {
                        let ThreadEntry::Thread(thread) = entry else { continue };
                        live_threads.insert(thread.row.id.clone());
                        // Children oldest-first (the order `group_threads`
                        // left them in) - the natural reading order of a
                        // conversation regardless of the list's sort.
                        let new_message_keys: Vec<RowKey> = thread.messages.iter().map(|m| RowKey::Message(message_row_key(m))).collect();
                        let (thread_store, old_message_keys) = {
                            let mut threads = self.threads.borrow_mut();
                            let tracked = threads.entry(thread.row.id.clone()).or_insert_with(TrackedStore::new);
                            let old_keys = std::mem::replace(&mut tracked.keys, new_message_keys.clone());
                            (tracked.store.clone(), old_keys)
                        };
                        splice_diff(&thread_store, &old_message_keys, &new_message_keys, |i| message_row(&thread.messages[i]));
                    }
                }
                self.clear_sections(&live_groups);
                self.clear_threads(&live_threads);

                let pinned_rows = pinned_root_rows.len();
                let mut new_keys: Vec<RowKey> = pinned_root_keys;
                new_keys.extend(sections.iter().map(|(group, label, _)| RowKey::Section(section_row_key(group.clone(), label))));
                let old_keys = std::mem::replace(&mut *self.root_keys.borrow_mut(), new_keys.clone());
                splice_diff(&self.root, &old_keys, &new_keys, |i| match i.checked_sub(pinned_rows) {
                    None => pinned_root_rows[i].clone(),
                    Some(i) => section_row(&sections[i].0, &sections[i].1),
                });
                self.prune_sections(&live_groups);
                self.apply_expansion();
            }
        }

        let fallback = self.restore_selection(previous_selection, previous_single_index);

        // The selected row was replaced (a delete, archive or move of it):
        // its row widget, and with it the list's keyboard focus, went with
        // the splice. Put focus on the row now highlighted, so the arrow
        // keys carry on from there rather than from the top of the list.
        // Only when the list had focus to begin with, so a rebuild never
        // pulls focus out of the search box or the reading pane.
        if had_focus {
            if let Some(index) = fallback {
                self.focus_row(index);
            }
        }

        // Last, after `restore_selection` and `focus_row`: they can move
        // the selection and focus, and with them the anchor `pin_to_top` is
        // correcting.
        if was_at_top {
            self.pin_to_top();
        }
    }

    /// Switches which messages the list shows and re-renders from the stored
    /// unfiltered set under the current sort, so toggling filters round-trips
    /// without losing a message. A no-op when the filter is already in effect.
    pub fn set_filter(&self, filter: FilterSet) {
        if *self.filter.borrow() == filter {
            return;
        }
        *self.filter.borrow_mut() = filter;
        let (sort_key, sort_descending) = match *self.displayed.borrow() {
            Some((key, descending, ..)) => (key, descending),
            // Nothing has ever been rendered; the defaults are what a first
            // repopulate would use anyway.
            None => (SortKey::Date, true),
        };
        self.recompute_and_apply(sort_key, sort_descending);
    }

    /// Switches which Focused Inbox bucket the list shows (M-03 / item 5.4) -
    /// everything, or just Outlook's Focused or Other classification - and
    /// re-renders from the stored unfiltered set. A no-op when the view is
    /// already in effect. All three views are mutually exclusive.
    pub fn set_focused(&self, view: FocusedView) {
        if *self.focused.borrow() == view {
            return;
        }
        *self.focused.borrow_mut() = view;
        let (sort_key, sort_descending) = match *self.displayed.borrow() {
            Some((key, descending, ..)) => (key, descending),
            None => (SortKey::Date, true),
        };
        self.recompute_and_apply(sort_key, sort_descending);
    }

    /// Replaces the viewer's own addresses used to evaluate [`Filter::ToMe`],
    /// and re-renders when the set actually changed (so a message list built
    /// before the accounts connected picks the filter up).
    pub fn set_viewer_addresses(&self, viewer: HashSet<String>) {
        if *self.viewer.borrow() == viewer {
            return;
        }
        *self.viewer.borrow_mut() = viewer;
        if self.contains_to_me_filter() {
            self.refresh();
        }
    }

    fn contains_to_me_filter(&self) -> bool {
        self.filter.borrow().contains(Filter::ToMe)
    }

    /// Turns conversation grouping on or off and re-renders from the stored
    /// unfiltered set. Every sort key groups, so this only decides whether the
    /// list's rows are collapsible conversations. A no-op when the mode is
    /// already in effect.
    pub fn set_threaded(&self, threaded: bool) {
        if *self.threaded.borrow() == threaded {
            return;
        }
        *self.threaded.borrow_mut() = threaded;
        let (sort_key, sort_descending) = match *self.displayed.borrow() {
            Some((key, descending, ..)) => (key, descending),
            None => (SortKey::Date, true),
        };
        self.recompute_and_apply(sort_key, sort_descending);
    }

    /// Re-renders from the unfiltered source of truth under the current sort
    /// and filter, bypassing the "nothing changed" check. Used after tag
    /// definition edits: a rename or recolor changes how existing rows draw
    /// without changing any message's keywords, so `repopulate`'s identity
    /// comparison (`message_row_key`) would see identical input and skip the
    /// rebuild. Clearing `displayed` first makes the no-op check see "nothing
    /// rendered yet" and rebuild unconditionally.
    pub fn refresh(&self) {
        let (sort_key, sort_descending) = match *self.displayed.borrow() {
            Some((key, descending, ..)) => (key, descending),
            None => (SortKey::Date, true),
        };
        // Clearing `displayed` first makes the no-op check see "nothing
        // rendered yet" and rebuild unconditionally.
        *self.displayed.borrow_mut() = None;
        self.recompute_and_apply(sort_key, sort_descending);
    }

    /// Empties every section store whose group isn't in `live`, so a group
    /// that has gone away stops contributing rows. The stores themselves are
    /// kept (see the `sections` field's note).
    fn clear_sections(&self, live: &HashSet<GroupKey>) {
        let stale: Vec<(GroupKey, gio::ListStore)> = self
            .sections
            .borrow()
            .iter()
            .filter(|(group, _)| !live.contains(*group))
            .map(|(group, tracked)| (group.clone(), tracked.store.clone()))
            .collect();
        // Borrow dropped before splicing: `items-changed` re-enters.
        for (_, store) in &stale {
            store.splice(0, store.n_items(), &[] as &[glib::Object]);
        }
        // Second pass, after every splice has settled: zero the stale
        // entries' cached keys too, or a group that's kept around (see the
        // `sections` field's note) but now empty would diff its next
        // reappearance against a stale non-empty baseline.
        let mut sections = self.sections.borrow_mut();
        for (group, _) in &stale {
            if let Some(tracked) = sections.get_mut(group) {
                tracked.keys.clear();
            }
        }
    }

    /// Empties and forgets every conversation store whose thread id isn't in
    /// `live` (grouped layouts pass an empty set), so a stale thread store can
    /// never resurface its old messages under a row the next threaded rebuild
    /// re-creates for the same id.
    ///
    /// Unlike a section store, a stale thread store can be dropped here: both
    /// layout arms call this after every section store has been spliced and
    /// `clear_sections` has emptied the stale ones, so no row left in the tree
    /// still holds it. Keeping the entries made the map grow with every
    /// conversation ever shown, and every rebuild walk all of them
    /// (MEMORY_OPTIMISATION1.md finding 5).
    fn clear_threads(&self, live: &HashSet<ThreadId>) {
        let stale: Vec<(ThreadId, gio::ListStore)> = self
            .threads
            .borrow()
            .iter()
            .filter(|(id, _)| !live.contains(*id))
            .map(|(id, tracked)| (id.clone(), tracked.store.clone()))
            .collect();
        for (_, store) in &stale {
            store.splice(0, store.n_items(), &[] as &[glib::Object]);
        }
        let mut threads = self.threads.borrow_mut();
        for (id, _) in &stale {
            threads.remove(id);
        }
    }

    /// Forgets the section stores whose group isn't in `live`. Only safe once
    /// the root splice has removed those groups' rows: until then a stale
    /// `Section` row still holds its store (see the `sections` field's note),
    /// which is why `clear_sections` only empties them. Bounds the map to the
    /// groups on screen; a From or Subject grouping would otherwise keep one
    /// entry per sender or subject ever shown.
    fn prune_sections(&self, live: &HashSet<GroupKey>) {
        self.sections.borrow_mut().retain(|group, _| live.contains(group));
    }

    /// Splices the Pinned section's message rows into its own
    /// tracked store (reusing `self.sections`'s per-group-store machinery,
    /// keyed by the special `GroupKey::Pinned`) and returns what
    /// `apply_layout` needs to give it priority: the group to keep out of
    /// `clear_sections`, and the 0-or-1 `SectionRow` to place ahead of
    /// whatever the active sort/grouping renders below it. Called first,
    /// unconditionally, in every `apply_layout` arm - the pinned section
    /// exists independent of the active grouping (`compute_layout` already
    /// pulled pinned messages out of `build_layout`'s input).
    fn splice_pinned_section(&self, pinned: &[Arc<EmailSummary>], now: DateTime<Local>) -> (HashSet<GroupKey>, Vec<RowKey>, Vec<glib::Object>) {
        if pinned.is_empty() {
            return (HashSet::new(), Vec::new(), Vec::new());
        }
        let new_keys: Vec<RowKey> = pinned.iter().map(|m| RowKey::Message(message_row_key(m))).collect();
        let (store, old_keys) = {
            let mut sections = self.sections.borrow_mut();
            let tracked = sections.entry(GroupKey::Pinned).or_insert_with(TrackedStore::new);
            let old_keys = std::mem::replace(&mut tracked.keys, new_keys.clone());
            (tracked.store.clone(), old_keys)
        };
        splice_diff(&store, &old_keys, &new_keys, |i| message_row(&pinned[i]));
        let label = group_label(&GroupKey::Pinned, now);
        let root_keys = vec![RowKey::Section(section_row_key(GroupKey::Pinned, &label))];
        let root_rows: Vec<glib::Object> = vec![section_row(&GroupKey::Pinned, &label)];
        (HashSet::from([GroupKey::Pinned]), root_keys, root_rows)
    }

    /// Re-projects the user's collapsed-section set onto the freshly-created
    /// `TreeListRow`s, and re-arms the handler that keeps it up to date. This
    /// is what makes a collapse survive the constant rebuilds.
    ///
    /// Deliberately done here rather than in the row factory's `bind`: bind
    /// only runs for rows in the viewport, so a scrolled-off section would
    /// never contribute its children to the flat model and the list's row
    /// count and scroll extent would be wrong.
    fn apply_expansion(&self) {
        let collapsed = self.collapsed.borrow().clone();
        let collapsed_threads = self.collapsed_threads.borrow().clone();
        for i in 0..self.root.n_items() {
            // `child_row` indexes the *root* model, so this walk is immune to
            // the flat row count changing underneath it as each expansion
            // splices children in. Iterating `tree.n_items()` would not be.
            let Some(row) = self.tree.child_row(i) else { continue };
            let Some(group) = section_group(&row) else { continue };
            if group == GroupKey::Pinned {
                // Kept out of `collapsed`: the Pinned section can coexist
                // with any active grouping, and folding its state into the
                // same set `capture_collapsed` wholesale-overwrites would
                // start forgetting remembered section collapses on every
                // rebuild that groups differently. It also never threads (see
                // `compute_layout`), so there's no child walk to do here
                // either.
                row.set_expanded(!self.collapsed_pinned.get());
                continue;
            }
            row.set_expanded(!collapsed.contains(&group));
            // One level deeper: each section's children include conversation
            // headers, which get their own expansion state. `row.child_row`
            // is the tree's own child accessor (the section must be expanded
            // first, hence the order above); `row.children()` would hand back
            // the *raw* child store - `BoxedAnyObject` items, not
            // `TreeListRow`s - and a thread collapsed by the user would then
            // silently re-expand here.
            if row.is_expanded() {
                let mut c = 0;
                while let Some(child) = row.child_row(c) {
                    c += 1;
                    if let Some(id) = thread_id(&child) {
                        child.set_expanded(!collapsed_threads.contains(&id));
                    }
                }
            }
        }
    }

    /// Records which sections - and, one level deeper, which conversations -
    /// are collapsed right now, so the next rebuild can put them back. Must
    /// run before any splice - the rows it reads are exactly what the splice
    /// destroys.
    ///
    /// Reading the model beats listening to `notify::expanded`, which was the
    /// obvious approach and does not work: `TreeListModel` hands out
    /// `TreeListRow`s on demand and doesn't retain them, so a handler
    /// connected during a rebuild is dropped with its row and never sees the
    /// user's later collapse. The same signal also fires when a splice tears
    /// rows down, which is indistinguishable from a real collapse. The
    /// model's own expansion state has neither problem.
    ///
    /// A thread row nested under a *collapsed* section is invisible, so it
    /// can never have been collapsed by the user and reads as expanded
    /// whatever the model materialized - capturing that as "not collapsed" is
    /// exactly right.
    fn capture_collapsed(&self) {
        // Start from the remembered sets and update only the groups/threads
        // that are actually on screen now: a group that isn't visible under
        // the current sort key (e.g. a date group while sorting by sender)
        // must keep its remembered collapse, since `collapsed` is keyed by
        // `GroupKey` across every sort. Visible groups are set to their
        // current state either way, so expanding one still forgets it.
        let mut collapsed = self.collapsed.borrow().clone();
        let mut collapsed_threads = self.collapsed_threads.borrow().clone();
        let mut saw_section = false;
        let mut saw_thread = false;
        for i in 0..self.root.n_items() {
            let Some(row) = self.tree.child_row(i) else { continue };
            let Some(group) = section_group(&row) else { continue };
            if group == GroupKey::Pinned {
                // See `apply_expansion`'s matching special case: tracked
                // separately so its presence alongside any grouping can't wipe
                // remembered section collapses.
                self.collapsed_pinned.set(!row.is_expanded());
                continue;
            }
            saw_section = true;
            if row.is_expanded() {
                collapsed.remove(&group);
            } else {
                collapsed.insert(group.clone());
            }
            // Only an expanded section's thread rows can carry a user's
            // collapse - a collapsed one hides its threads from interaction.
            if row.is_expanded() {
                let mut c = 0;
                while let Some(child) = row.child_row(c) {
                    c += 1;
                    if let Some(id) = thread_id(&child) {
                        saw_thread = true;
                        if child.is_expanded() {
                            collapsed_threads.remove(&id);
                        } else {
                            collapsed_threads.insert(id);
                        }
                    }
                }
            }
        }
        // Only a list with rows of a kind can speak for that kind's set, so a
        // there-and-back sort/threading change never writes an empty set over
        // remembered collapses it had no rows to observe.
        if saw_section {
            *self.collapsed.borrow_mut() = collapsed;
        }
        if saw_thread {
            *self.collapsed_threads.borrow_mut() = collapsed_threads;
        }
    }

    /// Restores the highlight(s) after a rebuild: every previously-selected
    /// message that's still present (the rebuild wasn't a delete of it),
    /// plus - only when exactly one row was selected before and it didn't
    /// survive - whatever now occupies its old spot. There is no equivalent
    /// fallback for a multi-message selection that didn't survive at all:
    /// unlike a single highlight, there's no one "next best" row to guess at
    /// for several deleted messages, so the selection legitimately ends up
    /// empty (the reading pane's `Empty` arm handles that correctly, unlike
    /// `GtkSingleSelection`'s old autoselect-row-0 behavior, which this model
    /// doesn't have - see `MessageListModel`'s doc).
    ///
    /// Every survivor is applied in one `set_selection` call rather than a
    /// loop of `select_item` calls, so a rebuild that restores N previously-
    /// selected rows fires `selection-changed` once, not N times - the
    /// selection handler in `window.rs` re-derives its state from scratch
    /// each time it fires, so N firings would re-run that logic (and briefly
    /// flash through intermediate partial-selection states) for no reason.
    ///
    /// Returns the position it fell back to, when it did, so `apply_layout`
    /// can move keyboard focus there too (see `focus_row`); `None` when the
    /// selection was restored, left empty, or there was nothing to restore.
    fn restore_selection(&self, previous: Vec<RowIdentity>, previous_single_index: u32) -> Option<u32> {
        let n = self.selection.n_items();
        if n == 0 {
            return None;
        }
        let previous: HashSet<RowIdentity> = previous.into_iter().collect();
        let survivors = gtk::Bitset::new_empty();
        let mut survivor_count = 0u32;
        for i in 0..n {
            if let Some(identity) = self.row_identity_at(i) {
                if previous.contains(&identity) {
                    survivors.add(i);
                    survivor_count += 1;
                }
            }
        }
        if survivor_count > 0 {
            self.selection.set_selection(&survivors, &gtk::Bitset::new_range(0, n));
            return None;
        }
        if previous.len() != 1 || previous_single_index == gtk::INVALID_LIST_POSITION {
            // Either nothing was selected before, or several messages were
            // and none survived - there's no single fallback position that
            // makes sense for a vanished multi-selection (see doc above).
            return None;
        }
        // Exactly one row was selected before and it's gone: preserve the
        // old single-selection "highlight follows deletion" UX by falling
        // back to whatever now occupies its old position, walking forward
        // past any header so the highlight never parks on one. When nothing
        // follows (the last message was the one removed), walk back to the
        // message before it instead.
        let start = previous_single_index.min(n - 1);
        let index = (start..n)
            .find(|&i| self.message_at(i).is_some())
            .or_else(|| (0..start).rev().find(|&i| self.message_at(i).is_some()))?;
        self.selection.select_item(index, true);
        Some(index)
    }

    /// The identity of the row at flat position `i`: a message or a
    /// conversation header; `None` for a section header.
    fn row_identity_at(&self, i: u32) -> Option<RowIdentity> {
        let row = self.selection.item(i).and_downcast::<gtk::TreeListRow>()?;
        let boxed = row.item().and_downcast::<glib::BoxedAnyObject>()?;
        let item = boxed.borrow::<MessageItem>();
        match &*item {
            MessageItem::Message(summary) => Some(RowIdentity::Message(summary.mailbox.clone(), summary.uid)),
            MessageItem::Thread(thread) => Some(RowIdentity::Thread(thread.id.clone())),
            MessageItem::Section(_) => None,
        }
    }

    /// The `(mailbox, uid)` of the message at flat position `i`, or `None`
    /// if that row is a section or thread header.
    fn message_at(&self, i: u32) -> Option<(MailboxId, Uid)> {
        let row = self.selection.item(i).and_downcast::<gtk::TreeListRow>()?;
        let boxed = row.item().and_downcast::<glib::BoxedAnyObject>()?;
        let item = boxed.borrow::<MessageItem>();
        match &*item {
            MessageItem::Message(summary) => Some((summary.mailbox.clone(), summary.uid)),
            MessageItem::Section(_) | MessageItem::Thread(_) => None,
        }
    }

    /// Selects the message identified by `(mailbox, uid)`, force-expanding
    /// its containing date section and/or thread first if either is
    /// currently collapsed - a deep link (an AI Chat reply's link, say)
    /// naming a message under a collapsed header would otherwise have no
    /// flat row position to select. Returns whether the message was found
    /// (and thus selected) at all.
    ///
    /// Searches `self.sections`/`self.threads` directly rather than the flat
    /// `self.selection` - those per-bucket/per-thread stores are populated
    /// regardless of the containing row's current expand state, so the
    /// message can be located without expanding anything first; only
    /// *selecting* it afterward needs the row to actually be flat.
    ///
    /// A message hidden by an active filter (e.g. "Unread only")
    /// isn't in these stores at all - an accepted v1 limitation, not a bug:
    /// this returns `false` rather than silently resetting the user's
    /// filter as a side effect of a chat link click.
    pub fn select_uid(&self, mailbox: &MailboxId, uid: Uid) -> bool {
        let mut target_section: Option<GroupKey> = None;
        let mut target_thread: Option<ThreadId> = None;
        let mut located = false;

        'search: for i in 0..self.root.n_items() {
            let Some(boxed) = self.root.item(i).and_downcast::<glib::BoxedAnyObject>() else {
                continue;
            };
            let item = boxed.borrow::<MessageItem>();
            match &*item {
                // Messages sit at root only in a degenerate (empty) layout;
                // normally every message is under a section.
                MessageItem::Message(summary) if summary.mailbox == *mailbox && summary.uid == uid => {
                    located = true;
                    break 'search;
                }
                MessageItem::Section(section) => {
                    let sections = self.sections.borrow();
                    let Some(tracked) = sections.get(&section.group) else { continue };
                    for j in 0..tracked.store.n_items() {
                        let Some(sboxed) = tracked.store.item(j).and_downcast::<glib::BoxedAnyObject>() else {
                            continue;
                        };
                        let sitem = sboxed.borrow::<MessageItem>();
                        match &*sitem {
                            MessageItem::Message(summary) if summary.mailbox == *mailbox && summary.uid == uid => {
                                target_section = Some(section.group.clone());
                                located = true;
                            }
                            MessageItem::Thread(thread) => {
                                let threads = self.threads.borrow();
                                if let Some(tstore) = threads.get(&thread.id) {
                                    for k in 0..tstore.store.n_items() {
                                        let Some(mboxed) = tstore.store.item(k).and_downcast::<glib::BoxedAnyObject>() else {
                                            continue;
                                        };
                                        let mitem = mboxed.borrow::<MessageItem>();
                                        if let MessageItem::Message(summary) = &*mitem {
                                            if summary.mailbox == *mailbox && summary.uid == uid {
                                                target_section = Some(section.group.clone());
                                                target_thread = Some(thread.id.clone());
                                                located = true;
                                            }
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                        if located {
                            break;
                        }
                    }
                }
                _ => {}
            }
            if located {
                break 'search;
            }
        }

        if !located {
            return false;
        }

        let mut changed = false;
        if let Some(group) = target_section {
            if self.collapsed.borrow_mut().remove(&group) {
                changed = true;
            }
        }
        if let Some(id) = &target_thread {
            if self.collapsed_threads.borrow_mut().remove(id) {
                changed = true;
            }
        }
        if changed {
            self.apply_expansion();
        }

        for i in 0..self.selection.n_items() {
            if self.message_at(i) == Some((mailbox.clone(), uid)) {
                self.selection.select_item(i, true);
                return true;
            }
        }
        false
    }
}

/// The group a root-level `TreeListRow` heads, or `None` if the row is a
/// message rather than a section.
fn section_group(row: &gtk::TreeListRow) -> Option<GroupKey> {
    let boxed = row.item().and_downcast::<glib::BoxedAnyObject>()?;
    let item = boxed.borrow::<MessageItem>();
    match &*item {
        MessageItem::Section(section) => Some(section.group.clone()),
        MessageItem::Message(_) | MessageItem::Thread(_) => None,
    }
}

/// The thread identity a section-level `TreeListRow` heads, or `None` if the
/// row is a section header or a message.
fn thread_id(row: &gtk::TreeListRow) -> Option<ThreadId> {
    let boxed = row.item().and_downcast::<glib::BoxedAnyObject>()?;
    let item = boxed.borrow::<MessageItem>();
    match &*item {
        MessageItem::Thread(thread) => Some(thread.id.clone()),
        MessageItem::Section(_) | MessageItem::Message(_) => None,
    }
}

/// Orders the message list by the header's chosen key. Every key tie-breaks on
/// date, newest first, so the order is total - two messages with the same
/// sender, subject or size can't shuffle between otherwise-identical rebuilds
/// and defeat `repopulate`'s identity check.
///
/// Comparators are written in the "descending" direction (newest/largest/
/// High/Z-A first); an ascending request is the exact mirror, produced by
/// reversing - which also flips the date tie-break, as intended.
pub fn sort_messages<M: std::borrow::Borrow<EmailSummary>>(messages: &mut [M], key: SortKey, descending: bool) {
    // A missing text value sorts after every real value in the descending
    // order (so blanks land last, as Outlook's "None" groups do).
    const NO_KEY: &str = "\u{10FFFF}";
    let sender_of = |m: &EmailSummary| m.from.first().map(|a| a.display_label().to_lowercase()).unwrap_or_else(|| NO_KEY.to_string());
    let subject_of = |m: &EmailSummary| m.subject.as_ref().map(|s| s.to_lowercase()).unwrap_or_else(|| NO_KEY.to_string());
    let to_of = |m: &EmailSummary| m.to.first().map(|a| a.display_label().to_lowercase()).unwrap_or_else(|| NO_KEY.to_string());
    let category_of = |m: &EmailSummary| tag_sort_key(m).unwrap_or_else(|| NO_KEY.to_string());
    let date_tie = |a: &EmailSummary, b: &EmailSummary| b.date.cmp(&a.date);
    // Every comparator below reads through `Borrow`, so the same sort serves
    // a plain `[EmailSummary]` and the list's shared `[Arc<EmailSummary>]`.
    fn by<M: std::borrow::Borrow<EmailSummary>>(cmp: impl Fn(&EmailSummary, &EmailSummary) -> std::cmp::Ordering) -> impl Fn(&M, &M) -> std::cmp::Ordering {
        move |a, b| cmp(a.borrow(), b.borrow())
    }
    match key {
        SortKey::Date => messages.sort_by_key(|m| std::cmp::Reverse(m.borrow().date)),
        SortKey::Sender => messages.sort_by(by(|a, b| sender_of(a).cmp(&sender_of(b)).then_with(|| date_tie(a, b)))),
        SortKey::Subject => messages.sort_by(by(|a, b| subject_of(a).cmp(&subject_of(b)).then_with(|| date_tie(a, b)))),
        SortKey::To => messages.sort_by(by(|a, b| to_of(a).cmp(&to_of(b)).then_with(|| date_tie(a, b)))),
        SortKey::Category => messages.sort_by(by(|a, b| category_of(a).cmp(&category_of(b)).then_with(|| date_tie(a, b)))),
        SortKey::Size => messages.sort_by(by(|a, b| b.size.cmp(&a.size).then_with(|| date_tie(a, b)))),
        SortKey::Importance => messages.sort_by(by(|a, b| importance_rank(a.importance).cmp(&importance_rank(b.importance)).then_with(|| date_tie(a, b)))),
        SortKey::Flag => messages.sort_by(by(|a, b| flag_rank(a).cmp(&flag_rank(b)).then_with(|| date_tie(a, b)))),
        SortKey::Attachments => messages.sort_by(by(|a, b| b.has_attachment.cmp(&a.has_attachment).then_with(|| date_tie(a, b)))),
    }
    // Ascending is the descending order reversed rather than a second set of
    // comparators - which also flips the date tie-break, so "oldest first"
    // really is the exact mirror of what was on screen.
    if !descending {
        messages.reverse();
    }
}

/// A message's place under the Flag sort (item 1.16), "flagged first": open
/// flags by due date, then undated ones, then completed, then unflagged -
/// the same order `follow_up::FlagBucket` groups in.
fn flag_rank(message: &EmailSummary) -> (u8, Option<DateTime<Utc>>) {
    match message.follow_up() {
        Some(flag) if flag.status == lookout_core::FlagStatus::Flagged => match flag.due {
            Some(due) => (0, Some(due)),
            None => (1, None),
        },
        Some(flag) if flag.status == lookout_core::FlagStatus::Complete => (2, None),
        _ => (3, None),
    }
}

/// Total order the unified-inbox merge (`truth` when `mail_view ==
/// UnifiedInbox`) is kept in at all times, independent of the active display
/// sort - `compute_layout` always re-sorts under the real `SortKey` anyway, so
/// this only needs to be *a* well-defined total order, not the displayed one.
/// It exists so `repopulate_unified_slice`'s two-pointer merge has a
/// consistent order to merge against, and so date ties (unlike `HashMap`
/// iteration order) resolve deterministically instead of by accident.
pub(crate) fn unified_merge_order(a: &EmailSummary, b: &EmailSummary) -> std::cmp::Ordering {
    b.date.cmp(&a.date).then_with(|| a.mailbox.cmp(&b.mailbox)).then_with(|| a.uid.cmp(&b.uid))
}

/// Merges `rest` (already in `unified_merge_order`) with `new_slice` (sorted
/// the same way by the caller), producing one `Vec` in that same order. A
/// plain two-pointer mergesort merge step - every element is moved, never
/// cloned.
fn merge_by_order(rest: impl Iterator<Item = Arc<EmailSummary>>, new_slice: impl Iterator<Item = Arc<EmailSummary>>) -> Vec<Arc<EmailSummary>> {
    let mut rest = rest.peekable();
    let mut new_slice = new_slice.peekable();
    let mut merged = Vec::with_capacity(rest.size_hint().0 + new_slice.size_hint().0);
    loop {
        match (rest.peek(), new_slice.peek()) {
            (Some(a), Some(b)) => {
                if unified_merge_order(a, b) != std::cmp::Ordering::Greater {
                    merged.push(rest.next().unwrap());
                } else {
                    merged.push(new_slice.next().unwrap());
                }
            }
            (Some(_), None) => merged.push(rest.next().unwrap()),
            (None, Some(_)) => merged.push(new_slice.next().unwrap()),
            (None, None) => break,
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn local(y: i32, m: u32, d: u32, h: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, m, d, h, 0, 0).unwrap()
    }

    fn utc_on(now: DateTime<Local>, y: i32, m: u32, d: u32) -> DateTime<Utc> {
        // Noon local, so the value can't slide across a date boundary when
        // converted back for comparison, whatever the test machine's zone.
        let _ = now;
        Local.with_ymd_and_hms(y, m, d, 12, 0, 0).unwrap().with_timezone(&Utc)
    }

    /// The reference screenshot: captured 4 Aug 2026, a message from 15 July
    /// sits under "July" while one from 22 February - the same year - sits
    /// under "Older". The named-month bucket is last month only.
    #[test]
    fn last_month_is_named_and_earlier_months_are_older() {
        let now = local(2026, 8, 4, 8);
        assert_eq!(bucket_for(utc_on(now, 2026, 7, 15), now), DateBucket::LastMonth);
        assert_eq!(bucket_label(DateBucket::LastMonth, now), "July");
        assert_eq!(bucket_for(utc_on(now, 2026, 2, 22), now), DateBucket::Older);
        assert_eq!(bucket_for(utc_on(now, 2025, 12, 4), now), DateBucket::Older);
    }

    /// Mail older than a year is grouped by its own calendar year rather than
    /// lumped under "Older". The cutoff is by *age* (12 months), so a
    /// December 2025 mail still reads "Older" in August 2026 while a July
    /// 2025 mail is already "2025" - and the year is fixed for good, so a
    /// collapse recorded against `Year(2024)` never goes stale.
    #[test]
    fn mail_older_than_a_year_is_grouped_by_its_own_year() {
        let now = local(2026, 8, 4, 8);
        // Exactly a year back is not *older* than a year; one day more is.
        assert_eq!(bucket_for(utc_on(now, 2025, 8, 4), now), DateBucket::Older, "exactly 12 months old stays Older");
        assert_eq!(bucket_for(utc_on(now, 2025, 8, 3), now), DateBucket::Year(2025));
        assert_eq!(bucket_for(utc_on(now, 2025, 7, 15), now), DateBucket::Year(2025));
        assert_eq!(bucket_label(DateBucket::Year(2025), now), "2025");
        assert_eq!(bucket_for(utc_on(now, 2024, 12, 25), now), DateBucket::Year(2024));
        assert_eq!(bucket_for(utc_on(now, 2023, 1, 1), now), DateBucket::Year(2023));
        // Eleven months back is still "Older", not "2025".
        assert_eq!(bucket_for(utc_on(now, 2025, 9, 4), now), DateBucket::Older);
    }

    /// Drives the real `TreeListModel` end to end: default expansion, a
    /// collapse surviving rebuilds, and the flat (non-date) layout.
    ///
    /// One test rather than three because GTK may only be initialised on a
    /// single thread, and libtest gives each `#[test]` its own - so the
    /// GTK-touching tests contend on a shared init lock and every thread
    /// that doesn't own GTK skips (see `gtk_test::gtk_ready`). Skipped when
    /// the host has no display to initialise against.
    #[test]
    fn tree_model_expansion_and_layout() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let today = Utc::now();
        let yesterday = today - chrono::Duration::days(1);
        let older = today - chrono::Duration::days(400);

        // --- Sections are expanded by default ---
        let model = MessageListModel::build();
        model.repopulate(vec![summary(1, today), summary(2, older)], SortKey::Date, true);
        // Two headers + two messages, all in the flat model the ListView
        // renders; a collapsed section would contribute its header alone.
        assert_eq!(model.selection.n_items(), 4, "sections did not expand");
        let kinds: Vec<bool> = (0..model.selection.n_items()).map(|i| model.message_at(i).is_some()).collect();
        assert_eq!(kinds, vec![false, true, false, true], "expected header/message/header/message");

        // A section appearing in a *later* rebuild also defaults open. This
        // is the case the `rebuilding` guard exists for: without it, the
        // root splice's teardown of the rows it replaces fired
        // `notify::expanded` and recorded a collapse nobody asked for.
        model.repopulate(vec![summary(1, today), summary(3, yesterday), summary(2, older)], SortKey::Date, true);
        assert_eq!(model.selection.n_items(), 6, "a newly-appearing section did not expand");
        assert!(model.collapsed.borrow().is_empty(), "a rebuild recorded a phantom collapse");

        // --- A user's collapse outlives the constant rebuilds ---
        model.tree.child_row(0).expect("root row 0").set_expanded(false);
        assert_eq!(model.selection.n_items(), 5, "collapsing hid nothing");
        // A rebuild with different contents, so the identity check can't
        // short-circuit it.
        model.repopulate(vec![summary(1, today), summary(4, today), summary(3, yesterday), summary(2, older)], SortKey::Date, true);
        assert!(!model.tree.child_row(0).expect("root row 0").is_expanded(), "the collapse did not survive a rebuild");
        // 3 headers + Yesterday's 1 + Older's 1; Today's 2 stay hidden.
        assert_eq!(model.selection.n_items(), 5, "only the collapsed section should be hidden");
        model.tree.child_row(0).expect("root row 0").set_expanded(true);
        assert_eq!(model.selection.n_items(), 7, "re-expanding did not restore the messages");

        // --- A non-date sort groups by that field instead of date ---
        let grouped = MessageListModel::build();
        grouped.repopulate(vec![summary(1, today), summary(2, older)], SortKey::Sender, true);
        // The fixtures carry no sender, so both land in the "#" group: one
        // header + two messages.
        assert_eq!(grouped.selection.n_items(), 3);
        let kinds: Vec<bool> = (0..grouped.selection.n_items()).map(|i| grouped.message_at(i).is_some()).collect();
        assert_eq!(kinds, vec![false, true, true], "a sender sort grouped both messages under one header");
        // Switching back to date regroups.
        grouped.repopulate(vec![summary(1, today), summary(2, older)], SortKey::Date, true);
        assert_eq!(grouped.selection.n_items(), 4);

        // --- A filter renders a subset and re-renders from the unfiltered
        // truth when it changes ---
        let filtered = MessageListModel::build();
        let seen = {
            let mut s = summary(1, today);
            s.flags = std::collections::BTreeSet::from([lookout_core::SystemFlagBit::Seen]);
            s
        };
        let unread = summary(2, older);
        let flagged_unread = {
            let mut s = summary(3, today);
            s.flags = std::collections::BTreeSet::from([lookout_core::SystemFlagBit::Flagged]);
            s
        };
        let flagged_read = {
            let mut s = summary(4, today);
            s.flags = std::collections::BTreeSet::from([lookout_core::SystemFlagBit::Seen, lookout_core::SystemFlagBit::Flagged]);
            s
        };
        let full = vec![seen.clone(), unread.clone(), flagged_unread.clone(), flagged_read.clone()];
        filtered.repopulate(full.clone(), SortKey::Date, true);
        // The two flagged messages pin into their own Pinned section
        // (1 section + 2 messages); `seen`/`unread` split across Today and
        // Older (2 sections + 2 messages).
        assert_eq!(filtered.selection.n_items(), 7, "unfiltered: Pinned section + two date sections + four messages");
        assert_eq!(filtered.all_messages().len(), 4, "the unfiltered truth is kept");

        filtered.set_filter(FilterSet::none().with(Filter::Unread, true));
        // `seen` and `flagged_read` are read; the two unread survive.
        assert_eq!(filtered.selection.n_items(), 4, "Unread: two sections + two messages");
        assert_eq!(filtered.all_messages().len(), 4, "filtering never discards the truth");

        filtered.set_filter(FilterSet::none().with(Filter::Pinned, true));
        // Both pinned messages, read or not, in the single Today section.
        assert_eq!(filtered.selection.n_items(), 3, "Pinned: one section + two messages");

        // A repopulate carrying the same full set under the same filter is
        // the identity case - the rebuild is skipped, so the row count (and
        // the selection that goes with it) is untouched.
        filtered.repopulate(full.clone(), SortKey::Date, true);
        assert_eq!(filtered.selection.n_items(), 3);

        // Clearing the filters restores everything from the truth.
        filtered.set_filter(FilterSet::none());
        assert_eq!(filtered.selection.n_items(), 7, "clearing the filters restored the hidden rows");

        // --- The pinned section stays root row 0 under another sort key too,
        // and collapsing it is tracked independently of any group's own
        // collapse - so a round trip through Sender sort (which groups by a
        // different field) can't forget a collapsed date group, and vice
        // versa. ---
        let pinned = MessageListModel::build();
        let pinned_msg = {
            let mut s = summary(5, today);
            s.flags = std::collections::BTreeSet::from([lookout_core::SystemFlagBit::Flagged]);
            s
        };
        pinned.repopulate(vec![pinned_msg.clone(), summary(1, today), summary(2, older)], SortKey::Date, true);
        // Pinned + Today + Older headers, three messages.
        assert_eq!(pinned.selection.n_items(), 6);
        assert_eq!(pinned.message_at(0), None, "row 0 must be a header");
        assert_eq!(
            pinned.selection.item(0).and_downcast::<gtk::TreeListRow>().and_then(|r| section_group(&r)),
            Some(GroupKey::Pinned)
        );

        // Collapse Pinned and Older - `tree.child_row` indexes *root* rows
        // (one per section header), so with Pinned/Today/Older as the three
        // root sections that's index 0 and index 2.
        pinned.tree.child_row(0).expect("Pinned row").set_expanded(false);
        pinned.tree.child_row(2).expect("Older row").set_expanded(false);
        assert_eq!(pinned.selection.n_items(), 4, "both collapses hid their one message each");

        // A Sender-sort round trip groups by sender instead (all the fixtures
        // are senderless, so one "#" section) - it must not forget Older's
        // remembered collapse - and Pinned still appears (still collapsed).
        pinned.repopulate(vec![pinned_msg.clone(), summary(1, today), summary(2, older)], SortKey::Sender, true);
        assert_eq!(pinned.selection.n_items(), 4, "Pinned (collapsed) + one # section + two messages");
        assert!(pinned.collapsed_pinned.get(), "the Pinned collapse must survive a sort-key round trip");

        pinned.repopulate(vec![pinned_msg, summary(1, today), summary(2, older)], SortKey::Date, true);
        assert!(
            !pinned.tree.child_row(2).expect("Older row").is_expanded(),
            "Older's collapse must not have been wiped by the flat-sort round trip"
        );
        assert!(
            !pinned.tree.child_row(0).expect("Pinned row").is_expanded(),
            "Pinned's own collapse must also survive the round trip"
        );

        // --- Conversations: a thread of two collapses under one header, and
        // the collapse survives both rebuilds and a threading-mode round-trip
        // ---
        let threaded = MessageListModel::build();
        // The reply is today's, the root yesterday's - the thread's section is
        // the *newest* member's, so only Today remains.
        let root = in_thread(summary(1, yesterday), "t");
        let reply = in_thread(summary(2, today), "t");
        let single = summary(3, today);
        threaded.repopulate(vec![reply, root, single], SortKey::Date, true);
        // Today's header + thread header + its 2 children + the single.
        assert_eq!(threaded.selection.n_items(), 5, "the thread did not expand");
        assert!(threaded.collapsed_threads.borrow().is_empty(), "a rebuild recorded a phantom thread collapse");

        // --- A conversation header is a selection target (item 1.7): it
        // stands for the whole conversation, the newest message for the
        // single-message verbs, and the reading pane shows the conversation;
        // a child row shows the conversation focused on it; a lone message
        // shows on its own ---
        // Rows: Today, thread header, its two children (oldest first), single.
        threaded.selection.select_item(1, true);
        match threaded.selection_kind() {
            SelectionKind::Thread(_, messages) => assert_eq!(messages.iter().map(|m| m.uid.0).collect::<Vec<_>>(), vec![1, 2]),
            other => panic!("a selected header is a Thread selection, got {other:?}"),
        }
        assert_eq!(threaded.selected_summaries().len(), 2, "the header stands for both messages");
        assert_eq!(threaded.selected_summary().map(|m| m.uid.0), Some(2), "single-message verbs take the newest");
        assert_eq!(threaded.summary_at_position(1).map(|m| m.uid.0), Some(2), "Enter on the header opens the newest");
        assert!(matches!(threaded.reading_target(), ReadingTarget::Conversation { focus: None, .. }));
        // The header's selection survives a rebuild that keeps the thread.
        threaded.repopulate(
            vec![in_thread(summary(2, today), "t"), in_thread(summary(1, yesterday), "t"), summary(3, today)],
            SortKey::Date,
            false,
        );
        threaded.repopulate(
            vec![in_thread(summary(2, today), "t"), in_thread(summary(1, yesterday), "t"), summary(3, today)],
            SortKey::Date,
            true,
        );
        assert!(matches!(threaded.selection_kind(), SelectionKind::Thread(..)), "a rebuild lost the header selection");
        threaded.selection.select_item(2, true);
        match threaded.reading_target() {
            ReadingTarget::Conversation { messages, focus, .. } => {
                assert_eq!(messages.len(), 2);
                assert_eq!(focus.map(|(_, uid)| uid.0), Some(1), "a child row focuses the conversation on itself");
            }
            other => panic!("a child row shows its conversation, got {other:?}"),
        }
        threaded.selection.select_item(4, true);
        assert!(matches!(threaded.reading_target(), ReadingTarget::Single(m) if m.uid.0 == 3));
        // Header plus a lone message: both count, the conversation in full.
        threaded.selection.select_item(1, true);
        threaded.selection.select_item(4, false);
        assert_eq!(threaded.selected_summaries().iter().map(|m| m.uid.0).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert!(matches!(threaded.reading_target(), ReadingTarget::Multiple(_)));
        threaded.selection.unselect_all();

        threaded.tree.child_row(0).expect("root row 0").set_expanded(true);
        let thread_row = threaded.tree.child_row(0).expect("root row 0").child_row(0).expect("thread row");
        assert!(thread_row.is_expandable(), "the thread header is not a collapsible row");
        thread_row.set_expanded(false);
        assert_eq!(threaded.selection.n_items(), 3, "collapsing the thread hid its messages");

        // A rebuild with different contents can't short-circuit the identity
        // check - the thread collapse must survive it.
        threaded.repopulate(
            vec![in_thread(summary(4, today), "t"), in_thread(summary(1, yesterday), "t"), summary(3, today)],
            SortKey::Date,
            true,
        );
        let thread_row = threaded.tree.child_row(0).expect("root row 0").child_row(0).expect("thread row");
        assert!(!thread_row.is_expanded(), "the thread collapse did not survive a rebuild");

        // Toggling conversations off flattens the thread back into messages,
        // and back on re-groups it - with the collapse remembered.
        threaded.set_threaded(false);
        assert_eq!(threaded.selection.n_items(), 5, "unthreaded: two sections + three messages");
        threaded.set_threaded(true);
        assert_eq!(threaded.selection.n_items(), 3, "threading back on must not expand a collapsed thread");
        let thread_row = threaded.tree.child_row(0).expect("root row 0").child_row(0).expect("thread row");
        assert!(!thread_row.is_expanded(), "the collapse was forgotten across the mode toggle");

        // --- A threading toggle is a real change even when the message set
        // is byte-identical, so the no-op check can't swallow the rebuild ---
        threaded.set_threaded(false);
        threaded.set_threaded(true);
        assert_eq!(threaded.selection.n_items(), 3, "flipping the mode did not rebuild");

        // --- A sender sort still groups (here into one "#" section, since the
        // fixtures carry no sender) ---
        threaded.repopulate(vec![summary(1, today), summary(2, today)], SortKey::Sender, true);
        assert_eq!(threaded.selection.n_items(), 3, "a sender sort groups under one # header + two messages");

        // --- A rebuild whose diff only touches one section must not perturb
        // an untouched section's collapsed state or the selection. This pins
        // the incremental-splice change: `apply_expansion` still runs
        // unconditionally after every root splice, re-asserting
        // `set_expanded` on every root row even when most of them weren't
        // touched by this rebuild's diff - this guards that reasserting an
        // already-correct value doesn't fire a spurious collapse. ---
        let partial = MessageListModel::build();
        partial.repopulate(vec![summary(1, today), summary(2, yesterday), summary(3, older)], SortKey::Date, true);
        // Collapse "Older" (root row 2) - the section a Today-only change
        // below won't touch.
        partial.tree.child_row(2).expect("Older row").set_expanded(false);
        assert_eq!(partial.selection.n_items(), 5, "collapsing Older hid its one message");
        // Select Today's message (flat position 1: Today header, Today
        // message, Yesterday header, Yesterday message, Older header).
        partial.selection.select_item(1, true);
        assert_eq!(partial.selected_summary().map(|s| s.uid), Some(Uid(1)));

        // A rebuild that only adds a message to Today - Yesterday's and
        // Older's stores/keys are untouched by the diff.
        partial.repopulate(vec![summary(1, today), summary(4, today), summary(2, yesterday), summary(3, older)], SortKey::Date, true);
        assert!(
            !partial.tree.child_row(2).expect("Older row").is_expanded(),
            "an untouched section's collapse must survive a partial diff"
        );
        assert_eq!(partial.selected_summary().map(|s| s.uid), Some(Uid(1)), "selection must survive a partial diff");

        // --- Above BACKGROUND_REPOPULATE_THRESHOLD, repopulate dispatches to
        // a real Worker instead of computing inline - the splice must still
        // land, once the background job answers, exactly as the inline path
        // would have produced it. Appended here rather than a separate
        // `#[test]` for the same reason this whole test is one function: GTK
        // may only be `gtk::init()`'d once per process. ---
        let big = MessageListModel::build_with_worker(Rc::new(Worker::new()));
        let n = BACKGROUND_REPOPULATE_THRESHOLD + 1;
        big.repopulate((0..n as u32).map(|uid| summary(uid, today)).collect(), SortKey::Date, true);
        // The dispatch must not block or apply synchronously - nothing is
        // spliced until the background reply lands.
        assert_eq!(big.selection.n_items(), 0, "a background dispatch must return immediately, before its reply lands");

        let main_loop = glib::MainLoop::new(Some(&glib::MainContext::default()), false);
        // Safety net: a wiring bug (a dropped channel, a generation-guard
        // that never matches) must fail the assertion below instead of
        // hanging the test suite.
        glib::timeout_add_local_once(std::time::Duration::from_secs(10), {
            let main_loop = main_loop.clone();
            move || main_loop.quit()
        });
        glib::timeout_add_local(std::time::Duration::from_millis(5), {
            let main_loop = main_loop.clone();
            let big = big.clone();
            move || {
                if big.selection.n_items() > 0 {
                    main_loop.quit();
                    glib::ControlFlow::Break
                } else {
                    glib::ControlFlow::Continue
                }
            }
        });
        main_loop.run();

        // One "Today" section header plus every message.
        assert_eq!(
            big.selection.n_items() as usize,
            n + 1,
            "the background-computed layout must splice exactly as the inline path would"
        );

        // --- `repopulate_unified_slice` matches a from-scratch merge ---
        // Appended here for the same `gtk::init()`-once-per-process reason as
        // the background-dispatch case above.
        let d1 = today - chrono::Duration::days(3);
        let d2 = today - chrono::Duration::days(2);
        let d3 = today - chrono::Duration::days(1);
        let d_newest = today;
        let mut initial = vec![
            summary_in(1, "a:INBOX", d1),
            summary_in(1, "b:INBOX", d2),
            summary_in(1, "c:INBOX", d3),
            summary_in(2, "b:INBOX", d1),
        ];
        initial.sort_by(unified_merge_order);
        let unified = MessageListModel::build();
        unified.repopulate(initial, SortKey::Date, true);

        // Account "b" resyncs: uid 1 unchanged, uid 2 dropped (expunged), a
        // new uid 3 arrives. "a" and "c" are untouched by this call.
        let b_new = vec![summary_in(1, "b:INBOX", d2), summary_in(3, "b:INBOX", d_newest)];
        unified.repopulate_unified_slice(&MailboxId("b:INBOX".into()), share_for_list(b_new), SortKey::Date, true);

        let mut expected = vec![
            summary_in(1, "a:INBOX", d1),
            summary_in(1, "b:INBOX", d2),
            summary_in(3, "b:INBOX", d_newest),
            summary_in(1, "c:INBOX", d3),
        ];
        expected.sort_by(unified_merge_order);
        assert_eq!(merge_keys(&unified.all_messages()), merge_keys(&expected), "merge-slice diverged from a from-scratch merge");

        // --- A cross-account date tie breaks deterministically, and stays
        // that way across repeated calls (nothing here relies on any
        // hash-map iteration order) ---
        let tie = today - chrono::Duration::days(3);
        let tied = MessageListModel::build();
        let mut tied_initial = vec![summary_in(1, "a:INBOX", tie)];
        tied_initial.sort_by(unified_merge_order);
        tied.repopulate(tied_initial, SortKey::Date, true);
        let tie_b = vec![summary_in(1, "b:INBOX", tie)];
        tied.repopulate_unified_slice(&MailboxId("b:INBOX".into()), share_for_list(tie_b), SortKey::Date, true);
        let mut tie_expected = vec![summary_in(1, "a:INBOX", tie), summary_in(1, "b:INBOX", tie)];
        tie_expected.sort_by(unified_merge_order);
        let tie_expected_keys = merge_keys(&tie_expected);
        assert_eq!(merge_keys(&tied.all_messages()), tie_expected_keys, "date tie did not break deterministically");
        let tie_b_again = vec![summary_in(1, "b:INBOX", tie)];
        tied.repopulate_unified_slice(&MailboxId("b:INBOX".into()), share_for_list(tie_b_again), SortKey::Date, true);
        assert_eq!(merge_keys(&tied.all_messages()), tie_expected_keys, "repeat call produced a different tie order");

        // --- The mailbox-mismatch guard fires in debug builds ---
        let guarded = MessageListModel::build();
        let wrong_mailbox = vec![summary_in(1, "other:INBOX", today)];
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            guarded.repopulate_unified_slice(&MailboxId("b:INBOX".into()), share_for_list(wrong_mailbox), SortKey::Date, true)
        }));
        assert!(result.is_err(), "repopulate_unified_slice accepted a message from the wrong mailbox");

        // --- select_uid finds a message hidden by a collapsed date section,
        // force-expanding it before selecting the row. Own model, appended
        // here for the same gtk::init()-once-per-process reason as the rest
        // of this function. ---
        let mailbox = MailboxId("acct:INBOX".into());
        let section_target = MessageListModel::build();
        section_target.repopulate(vec![summary(1, today), summary(2, older)], SortKey::Date, true);
        section_target.tree.child_row(1).expect("Older row").set_expanded(false);
        // A genuine content change re-triggers `capture_collapsed`,
        // snapshotting the collapse into `self.collapsed` - an identical
        // repopulate would short-circuit as a no-op and never capture it.
        section_target.repopulate(vec![summary(1, today), summary(3, today), summary(2, older)], SortKey::Date, true);
        assert!(!section_target.tree.child_row(1).expect("Older row").is_expanded(), "sanity: Older starts collapsed");

        assert!(section_target.select_uid(&mailbox, Uid(2)), "a message under a collapsed section must still be found");
        assert!(
            section_target.tree.child_row(1).expect("Older row").is_expanded(),
            "select_uid must expand the collapsed section"
        );
        assert_eq!(section_target.selected_summary().map(|s| s.uid), Some(Uid(2)));
        assert!(!section_target.select_uid(&mailbox, Uid(999)), "a uid absent from the list must report not-found");

        // --- select_uid finds a message inside a collapsed thread,
        // force-expanding both its section and the thread ---
        let thread_target = MessageListModel::build();
        let root_msg = in_thread(summary(1, yesterday), "t");
        let reply_msg = in_thread(summary(2, today), "t");
        thread_target.repopulate(vec![reply_msg, root_msg], SortKey::Date, true);
        let thread_row = thread_target.tree.child_row(0).expect("Today row").child_row(0).expect("thread row");
        thread_row.set_expanded(false);
        // Same reasoning as above: a genuine content change is needed to
        // re-trigger `capture_collapsed` and snapshot the collapse.
        thread_target.repopulate(
            vec![in_thread(summary(1, yesterday), "t"), in_thread(summary(2, today), "t"), summary(3, today)],
            SortKey::Date,
            true,
        );
        let thread_row = thread_target.tree.child_row(0).expect("Today row").child_row(0).expect("thread row");
        assert!(!thread_row.is_expanded(), "sanity: the thread starts collapsed");

        assert!(thread_target.select_uid(&mailbox, Uid(1)), "a message inside a collapsed thread must still be found");
        let thread_row = thread_target.tree.child_row(0).expect("Today row").child_row(0).expect("thread row");
        assert!(thread_row.is_expanded(), "select_uid must expand the collapsed thread");
        assert_eq!(thread_target.selected_summary().map(|s| s.uid), Some(Uid(1)));

        // --- New mail arriving while the user is at the top of the list puts
        // them back at the top; arriving while they're scrolled down leaves
        // their place alone. Own model, appended here for the same
        // gtk::init()-once-per-process reason as the rest of this function.
        //
        // What these lock is the *decision* - the at-top capture taken before
        // the splice, and the re-pin (or lack of one) after it. They can't
        // reproduce the bug itself: an unrealized `ListView` never runs the
        // size-allocate in which `GtkListBase` re-anchors the viewport and
        // pushes newly spliced rows off the top.
        //
        // The view is deliberately *not* made the scroller's child here. A
        // `GtkListView` inside a `GtkScrolledWindow` owns that scroller's
        // adjustment, and an unallocated one publishes upper = page_size = 0,
        // which clamps every value the test sets back to 0 - so the two cases
        // below would be indistinguishable. Kept apart, the adjustment reads
        // back exactly what the model did to it. ---
        let scrolled = MessageListModel::build();
        let scroller = gtk::ScrolledWindow::new();
        let list_view = gtk::ListView::new(Some(scrolled.selection.clone()), None::<gtk::SignalListItemFactory>);
        scroller.set_vadjustment(Some(&gtk::Adjustment::new(0.0, 0.0, 1000.0, 0.0, 0.0, 0.0)));
        let adjustment = scroller.vadjustment();
        scrolled.attach_scroller(&scroller, &list_view);
        scrolled.repopulate(vec![summary(1, yesterday), summary(2, older)], SortKey::Date, true);

        // Scrolled well down: a rebuild must not drag the view to the top.
        adjustment.set_value(500.0);
        scrolled.repopulate(vec![summary(3, today), summary(1, yesterday), summary(2, older)], SortKey::Date, true);
        assert_eq!(adjustment.value(), 500.0, "a rebuild must not snap a scrolled-down list to the top");

        // Within one row of the top: the same rebuild pins back to 0.
        adjustment.set_value(10.0);
        scrolled.repopulate(vec![summary(4, today), summary(3, today), summary(1, yesterday), summary(2, older)], SortKey::Date, true);
        assert_eq!(adjustment.value(), 0.0, "new mail arriving at the top must leave the list pinned there");

        // A model with no widgets attached - every other test in this file,
        // and the model between construction and `attach_scroller` - must
        // rebuild without reaching for a scroller it hasn't got.
        let detached = MessageListModel::build();
        detached.repopulate(vec![summary(1, today)], SortKey::Date, true);
        assert_eq!(detached.selection.n_items(), 2, "an unattached model still rebuilds normally");
    }

    #[test]
    fn recent_buckets() {
        // Tuesday 4 Aug 2026.
        let now = local(2026, 8, 4, 8);
        assert_eq!(bucket_for(utc_on(now, 2026, 8, 5), now), DateBucket::Later);
        assert_eq!(bucket_for(utc_on(now, 2026, 8, 4), now), DateBucket::Today);
        assert_eq!(bucket_for(utc_on(now, 2026, 8, 3), now), DateBucket::Yesterday);
    }

    #[test]
    fn week_boundaries_take_precedence_over_the_month() {
        // Tuesday 4 Aug 2026; this week starts Monday 3 Aug, so 1-2 Aug fall
        // in *last* week even though they're in the current month.
        let now = local(2026, 8, 4, 8);
        assert_eq!(bucket_for(utc_on(now, 2026, 8, 2), now), DateBucket::LastWeek);
        assert_eq!(bucket_for(utc_on(now, 2026, 7, 28), now), DateBucket::LastWeek);
        // Two weeks back is out of both week buckets, and out of the month.
        assert_eq!(bucket_for(utc_on(now, 2026, 7, 20), now), DateBucket::LastMonth);

        // Mid-month, so "this week" sits wholly inside the current month.
        let now = local(2026, 8, 20, 8);
        assert_eq!(bucket_for(utc_on(now, 2026, 8, 17), now), DateBucket::ThisWeek);
        assert_eq!(bucket_for(utc_on(now, 2026, 8, 10), now), DateBucket::LastWeek);
        assert_eq!(bucket_for(utc_on(now, 2026, 8, 3), now), DateBucket::ThisMonth);
    }

    /// With Sunday as the first day of the week (the Calendar preference),
    /// Sunday 2 Aug is *this* week from Tuesday 4 Aug, and Saturday 1 Aug
    /// last week.
    #[test]
    fn week_groups_follow_the_configured_week_start() {
        let now = local(2026, 8, 4, 8);
        assert_eq!(bucket_for_week(utc_on(now, 2026, 8, 2), now, chrono::Weekday::Sun), DateBucket::ThisWeek);
        assert_eq!(bucket_for_week(utc_on(now, 2026, 8, 1), now, chrono::Weekday::Sun), DateBucket::LastWeek);
        assert_eq!(bucket_for_week(utc_on(now, 2026, 8, 2), now, chrono::Weekday::Mon), DateBucket::LastWeek);
        assert_eq!(
            week_start(NaiveDate::from_ymd_opt(2026, 8, 4).unwrap(), chrono::Weekday::Sat),
            NaiveDate::from_ymd_opt(2026, 8, 1).unwrap()
        );
    }

    #[test]
    fn month_bucket_rolls_over_the_year() {
        // 15 Jan 2027: last month is December *2026*.
        let now = local(2027, 1, 15, 8);
        assert_eq!(bucket_for(utc_on(now, 2026, 12, 10), now), DateBucket::LastMonth);
        assert_eq!(bucket_label(DateBucket::LastMonth, now), "December");
        assert_eq!(bucket_for(utc_on(now, 2026, 11, 10), now), DateBucket::Older);
    }

    fn summary(uid: u32, date: DateTime<Utc>) -> EmailSummary {
        EmailSummary {
            inference_classification: Default::default(),
            uid: Uid(uid),
            mailbox: MailboxId("acct:INBOX".into()),
            message_id: None,
            in_reply_to: None,
            references: Vec::new(),
            thread_key: lookout_core::ThreadKey(String::new()),
            subject: None,
            from: Vec::new(),
            to: Vec::new(),
            cc: Vec::new(),
            date,
            flags: Default::default(),
            keywords: Default::default(),
            size: 0,
            has_attachment: false,
            has_calendar: false,
            preview: None,
            mentions: false,
            importance: Default::default(),
            sensitivity: Default::default(),
            list_id: None,
            structure: None,
        }
    }

    /// Manual timing probe (not a regression test) for OPT_TODO's "move the
    /// sort/group off the main thread" item - measures whether `repopulate`'s
    /// pure-data prefix (sort + build_layout + row-key fingerprinting) is
    /// actually expensive enough at realistic-to-extreme mailbox sizes to
    /// justify a `spawn_blocking` redesign, before committing to the extra
    /// complexity (channel plumbing, staleness guards, a re-entrancy window
    /// while a background job is in flight). Run with:
    /// `cargo test -p lookout-app --release message_list::tests::repopulate_cost_at_scale -- --ignored --nocapture`
    #[test]
    #[ignore = "manual timing probe, not a regression test"]
    fn repopulate_cost_at_scale() {
        let now = local(2026, 8, 4, 8);
        for n in [1_000usize, 10_000, 50_000, 100_000] {
            let messages: Vec<EmailSummary> = (0..n).map(|i| summary(i as u32, utc_on(now, 2026, 8, (i % 28 + 1) as u32))).collect();

            let start = std::time::Instant::now();
            let mut sorted = messages.clone();
            sort_messages(&mut sorted, SortKey::Date, true);
            let sort_time = start.elapsed();

            let start = std::time::Instant::now();
            let keys = message_row_keys(&sorted);
            let keys_time = start.elapsed();

            let start = std::time::Instant::now();
            let layout = build_layout(sorted, SortKey::Date, now, false, true);
            let layout_time = start.elapsed();

            let sections = match &layout {
                ListLayout::Grouped(s) => s.len(),
                ListLayout::Threaded(s) => s.len(),
            };
            let total = sort_time + keys_time + layout_time;
            println!("n={n:>7}: sort={sort_time:>9?}  keys={keys_time:>9?}  build_layout={layout_time:>9?}  total={total:>9?}  sections={sections}");
            let _ = keys;
        }
    }

    #[test]
    fn non_date_sorts_group_by_their_key() {
        let now = local(2026, 8, 4, 8);
        let messages = vec![summary(1, utc_on(now, 2026, 8, 4)), summary(2, utc_on(now, 2026, 2, 1))];
        // The fixtures have no sender, so a Sender sort groups both under "#".
        let ListLayout::Grouped(sections) = build_layout(messages, SortKey::Sender, now, false, true) else {
            panic!("expected a grouped layout");
        };
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].0, GroupKey::Sender("#".into()));
        assert_eq!(sections[0].2.len(), 2);
    }

    fn pinned(uid: u32, date: DateTime<Utc>) -> EmailSummary {
        let mut m = summary(uid, date);
        m.flags = std::collections::BTreeSet::from([lookout_core::SystemFlagBit::Flagged]);
        m
    }

    /// `compute_layout` pulls pinned messages out ahead of `build_layout`
    /// entirely, so the pinned section applies under every sort key.
    #[test]
    fn pinned_messages_render_ahead_of_the_grouped_body_and_are_excluded_from_it() {
        let now = local(2026, 8, 4, 8);
        let messages = vec![pinned(1, utc_on(now, 2026, 8, 4)), summary(2, utc_on(now, 2026, 2, 1)), pinned(3, utc_on(now, 2026, 1, 1))];
        let computed = compute_layout(messages, FilterSet::none(), FocusedView::All, &HashSet::new(), SortKey::Sender, true, false, now);
        assert_eq!(
            computed.pinned.iter().map(|m| m.uid.0).collect::<Vec<_>>(),
            vec![1, 3],
            "both pinned messages appear, in sort order"
        );
        let ListLayout::Grouped(sections) = computed.layout else {
            panic!("expected a grouped body")
        };
        let body: Vec<u32> = sections.iter().flat_map(|(_, _, m)| m.iter().map(|m| m.uid.0)).collect();
        assert_eq!(body, vec![2], "the pinned messages must not also appear in the grouped body");
    }

    /// The pinned section would just duplicate the entire visible list under
    /// the Pinned filter (everything shown is already pinned), so
    /// `compute_layout` skips pulling anything out in that case.
    #[test]
    fn pinned_section_is_empty_under_the_pinned_filter() {
        let now = local(2026, 8, 4, 8);
        let messages = vec![pinned(1, utc_on(now, 2026, 8, 4)), summary(2, utc_on(now, 2026, 8, 4))];
        let computed = compute_layout(
            messages,
            FilterSet::none().with(Filter::Pinned, true),
            FocusedView::All,
            &HashSet::new(),
            SortKey::Date,
            true,
            false,
            now,
        );
        assert!(computed.pinned.is_empty(), "Pinned already shows nothing but pinned messages - no separate pin needed");
        let ListLayout::Grouped(sections) = computed.layout else {
            panic!("expected a grouped layout under Date sort")
        };
        assert_eq!(sections.len(), 1, "the lone flagged message still renders in its normal date section");
        assert_eq!(sections[0].2.iter().map(|m| m.uid.0).collect::<Vec<_>>(), vec![1]);
    }

    #[test]
    fn date_sort_cuts_one_section_per_run() {
        let now = local(2026, 8, 4, 8);
        // Newest-first, as `sort_messages` leaves a descending Date sort.
        let messages = vec![
            summary(1, utc_on(now, 2026, 8, 4)),
            summary(2, utc_on(now, 2026, 8, 4)),
            summary(3, utc_on(now, 2026, 7, 15)),
            summary(4, utc_on(now, 2026, 2, 22)),
        ];
        let ListLayout::Grouped(sections) = build_layout(messages, SortKey::Date, now, false, true) else {
            panic!("expected a grouped layout");
        };
        let shape: Vec<(GroupKey, &str, usize)> = sections.iter().map(|(b, l, m)| (b.clone(), l.as_str(), m.len())).collect();
        assert_eq!(
            shape,
            vec![
                (GroupKey::Date(DateBucket::Today), "Today", 2),
                (GroupKey::Date(DateBucket::LastMonth), "July", 1),
                (GroupKey::Date(DateBucket::Older), "Older", 1),
            ]
        );
    }

    /// Year headers cut as their own consecutive runs, newest year first -
    /// the same run-cutting that makes the recent sections fall out in order.
    #[test]
    fn year_buckets_cut_one_section_per_year() {
        let now = local(2026, 8, 4, 8);
        let messages = vec![
            summary(1, utc_on(now, 2025, 7, 15)),
            summary(2, utc_on(now, 2025, 3, 10)),
            summary(3, utc_on(now, 2024, 12, 25)),
            summary(4, utc_on(now, 2023, 1, 1)),
        ];
        let ListLayout::Grouped(sections) = build_layout(messages, SortKey::Date, now, false, true) else {
            panic!("expected a grouped layout");
        };
        let shape: Vec<(GroupKey, &str, usize)> = sections.iter().map(|(b, l, m)| (b.clone(), l.as_str(), m.len())).collect();
        assert_eq!(
            shape,
            vec![
                (GroupKey::Date(DateBucket::Year(2025)), "2025", 2),
                (GroupKey::Date(DateBucket::Year(2024)), "2024", 1),
                (GroupKey::Date(DateBucket::Year(2023)), "2023", 1),
            ]
        );
    }

    /// `compute_layout` (the pure prefix `repopulate` dispatches to a
    /// background thread once the incoming set exceeds
    /// `BACKGROUND_REPOPULATE_THRESHOLD`) must bucket, sort, and fingerprint
    /// a set above that threshold exactly as `build_layout` does for a small
    /// one - scaling up doesn't change the logic, only where it runs.
    #[test]
    fn compute_layout_buckets_and_fingerprints_a_set_above_the_background_threshold() {
        let now = local(2026, 8, 4, 8);
        let dates = [utc_on(now, 2026, 8, 4), utc_on(now, 2026, 7, 15), utc_on(now, 2026, 2, 22)];
        let n = BACKGROUND_REPOPULATE_THRESHOLD + 1;
        let messages: Vec<EmailSummary> = (0..n as u32).map(|uid| summary(uid, dates[uid as usize % 3])).collect();

        let computed = compute_layout(messages, FilterSet::none(), FocusedView::All, &HashSet::new(), SortKey::Date, true, false, now);
        assert!(computed.pinned.is_empty(), "none of the fixture messages are pinned");
        assert_eq!(computed.keys.len(), n, "every message produced one row-key fingerprint");

        let ListLayout::Grouped(sections) = computed.layout else {
            panic!("expected a grouped layout");
        };
        let shape: Vec<(GroupKey, usize)> = sections.iter().map(|(b, _, m)| (b.clone(), m.len())).collect();
        // n is a multiple of 3 (BACKGROUND_REPOPULATE_THRESHOLD + 1 = 5001),
        // so the three buckets split evenly.
        assert_eq!(n % 3, 0);
        assert_eq!(
            shape,
            vec![
                (GroupKey::Date(DateBucket::Today), n / 3),
                (GroupKey::Date(DateBucket::LastMonth), n / 3),
                (GroupKey::Date(DateBucket::Older), n / 3),
            ],
            "the same three buckets `build_layout` produces for this exact date mix at small scale (see date_sort_cuts_one_section_per_run), just at scale"
        );
    }

    /// An ascending sort is the descending layout mirrored, sections and all -
    /// which falls out of cutting runs rather than sorting buckets.
    #[test]
    fn ascending_dates_yield_oldest_section_first() {
        let now = local(2026, 8, 4, 8);
        let messages = vec![
            summary(4, utc_on(now, 2026, 2, 22)),
            summary(3, utc_on(now, 2026, 7, 15)),
            summary(1, utc_on(now, 2026, 8, 4)),
        ];
        let ListLayout::Grouped(sections) = build_layout(messages, SortKey::Date, now, false, false) else {
            panic!("expected a grouped layout");
        };
        let groups: Vec<GroupKey> = sections.iter().map(|(b, _, _)| b.clone()).collect();
        assert_eq!(
            groups,
            vec![GroupKey::Date(DateBucket::Older), GroupKey::Date(DateBucket::LastMonth), GroupKey::Date(DateBucket::Today),]
        );
    }

    /// The reading pane's target (item 1.7): a header or a conversation's
    /// row shows the conversation, a lone message (or a one-message
    /// "conversation") shows on its own.
    #[test]
    fn reading_target_shows_conversations_for_headers_and_their_rows() {
        let today = Utc::now();
        let a = in_thread(summary(1, today - chrono::Duration::hours(1)), "t");
        let b = in_thread(summary(2, today), "t");
        let id: ThreadId = (a.mailbox.clone(), a.thread_key.clone());
        let both = vec![a.clone(), b.clone()];
        let lookup = |m: &EmailSummary| (m.thread_key.0 == "t").then(|| (id.clone(), both.clone()));

        match reading_target_for(SelectionKind::Thread(id.clone(), both.clone()), lookup) {
            ReadingTarget::Conversation { focus, messages, .. } => {
                assert!(focus.is_none());
                assert_eq!(messages.len(), 2);
            }
            other => panic!("{other:?}"),
        }
        match reading_target_for(SelectionKind::Message(Box::new(b.clone())), lookup) {
            ReadingTarget::Conversation { focus, .. } => assert_eq!(focus, Some((b.mailbox.clone(), b.uid))),
            other => panic!("{other:?}"),
        }
        let lone = summary(3, today);
        assert!(matches!(reading_target_for(SelectionKind::Message(Box::new(lone)), lookup), ReadingTarget::Single(_)));
        let only = |_: &EmailSummary| Some((id.clone(), vec![a.clone()]));
        assert!(
            matches!(reading_target_for(SelectionKind::Message(Box::new(a.clone())), only), ReadingTarget::Single(_)),
            "a conversation of one is just a message"
        );
        assert!(matches!(reading_target_for(SelectionKind::Empty, lookup), ReadingTarget::Empty));
        assert!(matches!(reading_target_for(SelectionKind::Multiple(both.clone()), lookup), ReadingTarget::Multiple(_)));
        assert_eq!(newest_message(&[b, a]).map(|m| m.uid.0), Some(2), "the newest by date, not by position");
    }

    fn in_thread(mut summary: EmailSummary, key: &str) -> EmailSummary {
        summary.thread_key = ThreadKey(key.into());
        summary
    }

    fn from_alice(mut summary: EmailSummary) -> EmailSummary {
        summary.from = vec![lookout_core::EmailAddress {
            name: Some("Alice".to_string()),
            address: "alice@example.com".to_string(),
        }];
        summary
    }

    /// The latest message a thread header's `messages` vec ends with -
    /// `messages` is oldest-first, so the newest member is its last element.
    fn latest_uid(entry: &ThreadEntry) -> u32 {
        match entry {
            ThreadEntry::Thread(t) => t.messages.last().map(|m| m.uid.0).unwrap_or(t.row.latest.timestamp() as u32),
            ThreadEntry::Single(m) => m.uid.0,
        }
    }

    fn shape(sections: &[(GroupKey, String, Vec<ThreadEntry>)]) -> Vec<(GroupKey, &str, Vec<&str>)> {
        sections
            .iter()
            .map(|(b, l, entries)| {
                let kinds = entries.iter().map(|e| match e {
                    ThreadEntry::Thread(t) => t.row.subject.as_deref().unwrap_or("(no subject)"),
                    ThreadEntry::Single(m) => m.subject.as_deref().unwrap_or("(no subject)"),
                });
                (b.clone(), l.as_str(), kinds.collect())
            })
            .collect()
    }

    /// A two-message conversation (root + reply) collapses under one thread
    /// header, which sits in the section of its *newest* message - the reply
    /// landing today pulls the whole thread (two-day-old root included) up
    /// into Today. A lone message stays a bare row.
    #[test]
    fn threaded_layout_buckets_by_the_newest_message_and_keeps_singletons_flat() {
        let now = local(2026, 8, 4, 8);
        let root = with_subject(from_alice(in_thread(summary(1, utc_on(now, 2026, 8, 2)), "kickoff")), "Project kickoff");
        let mut reply = with_subject(from_alice(in_thread(summary(2, utc_on(now, 2026, 8, 4)), "kickoff")), "Re: Project kickoff");
        reply.preview = Some("Latest snippet".into());
        reply.keywords.insert(lookout_core::tag_keyword("work"));
        let single = with_subject(summary(3, utc_on(now, 2026, 7, 15)), "Standalone");
        let messages = vec![reply.clone(), single.clone(), root.clone()];
        let ListLayout::Threaded(sections) = build_layout(messages, SortKey::Date, now, true, true) else {
            panic!("expected a threaded layout");
        };
        // The thread's root stays inside it (not a second Today row) and the
        // thread itself sits in the bucket of its newest member.
        assert_eq!(
            shape(&sections),
            vec![
                (GroupKey::Date(DateBucket::Today), "Today", vec!["Re: Project kickoff"]),
                (GroupKey::Date(DateBucket::LastMonth), "July", vec!["Standalone"])
            ]
        );
        let (_, _, today) = &sections[0];
        match &today[0] {
            ThreadEntry::Thread(thread) => {
                assert_eq!(thread.row.count, 2);
                assert_eq!(thread.row.subject.as_deref(), Some("Re: Project kickoff"));
                // The header's third line and chip strip follow the newest
                // message, like its subject and date.
                assert_eq!(thread.row.preview.as_deref(), Some("Latest snippet"));
                assert!(thread.row.tags.contains(&lookout_core::tag_keyword("work")));
                // Oldest-first reading order inside the conversation.
                assert_eq!(thread.messages.iter().map(|m| m.uid.0).collect::<Vec<_>>(), vec![1, 2]);
                // The sender and aggregate flags follow the newest message
                // (the test fixtures are unread by default, so the header
                // inherits that from its newest member).
                assert_eq!(thread.row.sender, "Alice");
                assert!(thread.row.has_unread);
            }
            ThreadEntry::Single(_) => panic!("the conversation should be a thread header"),
        }
    }

    /// An ascending date sort mirrors the sections and the threads within
    /// them, but a conversation's own message order stays oldest-first - the
    /// natural reading order, whatever direction the list sorts.
    #[test]
    fn threaded_layout_mirrors_sections_not_thread_contents() {
        let now = local(2026, 8, 4, 8);
        // Two threads, both with replies today; the earlier-started one is
        // also the one with the older latest reply.
        let older_thread = {
            let root = in_thread(summary(1, utc_on(now, 2026, 8, 1)), "a");
            let reply = in_thread(summary(2, utc_on(now, 2026, 8, 4) + chrono::Duration::hours(9)), "a");
            vec![root, reply]
        };
        let newer_thread = {
            let root = in_thread(summary(3, utc_on(now, 2026, 8, 2)), "b");
            let reply = in_thread(summary(4, utc_on(now, 2026, 8, 4) + chrono::Duration::hours(11)), "b");
            vec![root, reply]
        };
        let mut descending = older_thread.clone();
        descending.extend(newer_thread.iter().cloned());
        sort_messages(&mut descending, SortKey::Date, true);
        let ListLayout::Threaded(desc) = build_layout(descending, SortKey::Date, now, true, true) else {
            panic!("expected a threaded layout");
        };
        let (_, _, entries) = &desc[0];
        let desc_order: Vec<u32> = entries.iter().map(latest_uid).collect();
        assert_eq!(desc_order, vec![4, 2], "newest latest-reply first");

        let mut ascending = older_thread;
        ascending.extend(newer_thread);
        // The ascending caller passes the list oldest-first, matching what
        // `sort_messages` produces for `descending = false`.
        sort_messages(&mut ascending, SortKey::Date, false);
        let ListLayout::Threaded(asc) = build_layout(ascending, SortKey::Date, now, true, false) else {
            panic!("expected a threaded layout");
        };
        let (_, _, entries) = &asc[0];
        let asc_order: Vec<u32> = entries.iter().map(latest_uid).collect();
        assert_eq!(asc_order, vec![2, 4], "oldest latest-reply first when ascending");
        let ThreadEntry::Thread(first) = &entries[0] else { panic!("expected a thread") };
        assert_eq!(first.messages.iter().map(|m| m.uid.0).collect::<Vec<_>>(), vec![1, 2], "thread contents never mirror");
    }

    /// Two mailboxes can produce identical `ThreadKey`s (the subject-fallback
    /// keys in particular), and the unified view merges both mailboxes into
    /// one list - so the thread identity must be mailbox-prefixed or the
    /// unrelated messages would merge into one conversation.
    #[test]
    fn thread_identity_is_mailbox_scoped() {
        let now = local(2026, 8, 4, 8);
        let mut a = with_subject(in_thread(at(1, "one:INBOX", 2026, 8, 4, 9), "weekly"), "Weekly sync");
        let mut b = with_subject(in_thread(at(2, "two:INBOX", 2026, 8, 4, 9), "weekly"), "Weekly sync");
        a.message_id = Some("<a@x>".into());
        b.message_id = Some("<b@x>".into());
        let ListLayout::Threaded(sections) = build_layout(vec![a, b], SortKey::Date, now, true, true) else {
            panic!("expected a threaded layout");
        };
        let (_, _, entries) = &sections[0];
        assert_eq!(entries.len(), 2, "same subject-fallback key in two mailboxes must not merge");
        assert!(entries.iter().all(|e| matches!(e, ThreadEntry::Single(_))));
    }

    fn with_subject(mut summary: EmailSummary, subject: &str) -> EmailSummary {
        summary.subject = Some(subject.to_string());
        summary
    }

    /// True when two ordered message lists are display-identical - the pure
    /// core of `repopulate`'s rebuild-skipping check, testable without a
    /// widget tree.
    fn same_message_list(a: &[EmailSummary], b: &[EmailSummary]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| message_row_key(x) == message_row_key(y))
    }

    fn at(uid: u32, mailbox: &str, y: i32, m: u32, d: u32, h: u32) -> EmailSummary {
        let mut s = summary(uid, Utc.with_ymd_and_hms(y, m, d, h, 0, 0).unwrap());
        s.mailbox = MailboxId(mailbox.into());
        s
    }

    #[test]
    fn identical_message_lists_are_skipped_but_any_displayed_change_is_not() {
        let a = vec![at(2, "a:INBOX", 2024, 1, 10, 10), at(1, "a:INBOX", 2024, 1, 10, 9)];
        // The startup burst: the same envelope set replayed by cache + live
        // sync + on-demand sync. Display-identical, so no repopulate needed.
        assert!(same_message_list(&a, &a));

        // A message arriving (extra row) is a real change.
        let with_new = vec![at(3, "a:INBOX", 2024, 1, 10, 11), at(2, "a:INBOX", 2024, 1, 10, 10), at(1, "a:INBOX", 2024, 1, 10, 9)];
        assert!(!same_message_list(&a, &with_new));

        // A re-order of the same messages is a real change.
        let reordered = vec![at(1, "a:INBOX", 2024, 1, 10, 9), at(2, "a:INBOX", 2024, 1, 10, 10)];
        assert!(!same_message_list(&a, &reordered));

        // An unread->read flip is a real change (the row's emphasis changes).
        let mut read_flip = a.clone();
        read_flip[0].flags = std::collections::BTreeSet::from([lookout_core::SystemFlagBit::Seen]);
        assert!(!same_message_list(&a, &read_flip));

        // A preview arriving is a real change - the two-phase sync's second
        // event differs from the first in nothing else, so if this compared
        // equal no snippet would ever reach the screen.
        let mut with_preview = a.clone();
        with_preview[0].preview = Some("Truffle Security Co. says it scanned...".into());
        assert!(!same_message_list(&a, &with_preview));
    }

    #[test]
    fn message_row_keys_match_the_same_list_and_differ_on_any_rendered_change() {
        let a = vec![at(2, "a:INBOX", 2024, 1, 10, 10), at(1, "a:INBOX", 2024, 1, 10, 9)];
        // The keys repopulate now compares: a Vec equality, so the identical
        // set must key identically.
        assert_eq!(message_row_keys(&a), message_row_keys(&a));

        // A preview arriving (the two-phase sync's second emit) must change
        // the keys, or the rebuild that shows the snippet would be skipped.
        let mut with_preview = a.clone();
        with_preview[0].preview = Some("snippet".into());
        assert_ne!(message_row_keys(&a), message_row_keys(&with_preview));

        // Order is part of the comparison: repopulate keys *after* sorting,
        // so a different display order must read as a change.
        let reordered = vec![a[1].clone(), a[0].clone()];
        assert_ne!(message_row_keys(&a), message_row_keys(&reordered));
    }

    #[test]
    fn section_row_key_differs_on_label_or_group_change() {
        let today = GroupKey::Date(DateBucket::Today);
        let yesterday = GroupKey::Date(DateBucket::Yesterday);
        assert_eq!(section_row_key(today.clone(), "Today"), section_row_key(today.clone(), "Today"));
        assert_ne!(section_row_key(today.clone(), "Today"), section_row_key(today.clone(), "Relabeled"));
        assert_ne!(section_row_key(today, "x"), section_row_key(yesterday, "x"));
    }

    fn base_thread_row() -> ThreadRow {
        ThreadRow {
            id: (MailboxId("a:INBOX".into()), ThreadKey("t".into())),
            sender: "Alice".into(),
            participants: vec!["Alice".into(), "Bob".into()],
            subject: Some("Subject".into()),
            preview: Some("Snippet".into()),
            tags: BTreeSet::new(),
            count: 2,
            latest: Utc.with_ymd_and_hms(2024, 1, 10, 10, 0, 0).unwrap(),
            size: 2048,
            has_unread: false,
            has_pinned: false,
            follow_up: None,
            has_attachment: false,
            has_calendar: false,
            has_mentions: false,
            importance: lookout_core::Importance::Normal,
        }
    }

    /// A header's row key, as `apply_layout` builds it.
    fn thread_row_key(row: &ThreadRow) -> ThreadRowKey {
        Arc::new(row.clone())
    }

    /// Every field `ThreadRow`'s header renders has to count in its row key
    /// (`ThreadRow`'s equality), or a change to it would be mistaken for no
    /// change - same contract `message_row_key`'s doc comment demands for
    /// `EmailSummary`.
    #[test]
    fn thread_row_key_covers_every_rendered_field() {
        let base = base_thread_row();
        let base_key = thread_row_key(&base);
        assert_eq!(thread_row_key(&base), base_key);

        let mut other_id = base.clone();
        other_id.id = (MailboxId("a:INBOX".into()), ThreadKey("other".into()));
        assert_ne!(thread_row_key(&other_id), base_key);

        let mut other_sender = base.clone();
        other_sender.sender = "Carol".into();
        assert_ne!(thread_row_key(&other_sender), base_key);

        let mut other_participants = base.clone();
        other_participants.participants = vec!["Carol".into()];
        assert_ne!(thread_row_key(&other_participants), base_key);

        let mut other_subject = base.clone();
        other_subject.subject = Some("Different".into());
        assert_ne!(thread_row_key(&other_subject), base_key);

        let mut other_preview = base.clone();
        other_preview.preview = Some("Different snippet".into());
        assert_ne!(thread_row_key(&other_preview), base_key);

        let mut other_tags = base.clone();
        other_tags.tags.insert(lookout_core::tag_keyword("work"));
        assert_ne!(thread_row_key(&other_tags), base_key);

        let mut other_count = base.clone();
        other_count.count = 3;
        assert_ne!(thread_row_key(&other_count), base_key);

        let mut other_latest = base.clone();
        other_latest.latest = Utc.with_ymd_and_hms(2024, 1, 11, 10, 0, 0).unwrap();
        assert_ne!(thread_row_key(&other_latest), base_key);

        let mut other_size = base.clone();
        other_size.size = 4096;
        assert_ne!(thread_row_key(&other_size), base_key);

        let mut other_unread = base.clone();
        other_unread.has_unread = true;
        assert_ne!(thread_row_key(&other_unread), base_key);

        let mut other_pinned = base.clone();
        other_pinned.has_pinned = true;
        assert_ne!(thread_row_key(&other_pinned), base_key);

        let mut other_follow_up = base.clone();
        other_follow_up.follow_up = Some(crate::follow_up::flagged(None));
        assert_ne!(thread_row_key(&other_follow_up), base_key);

        let mut other_attachment = base.clone();
        other_attachment.has_attachment = true;
        assert_ne!(thread_row_key(&other_attachment), base_key);

        let mut other_calendar = base.clone();
        other_calendar.has_calendar = true;
        assert_ne!(thread_row_key(&other_calendar), base_key);

        let mut other_mentions = base.clone();
        other_mentions.has_mentions = true;
        assert_ne!(thread_row_key(&other_mentions), base_key);

        let mut other_importance = base.clone();
        other_importance.importance = lookout_core::Importance::High;
        assert_ne!(thread_row_key(&other_importance), base_key);
    }

    #[test]
    fn diff_range_finds_common_prefix_and_suffix() {
        // Insertion in the middle: prefix and suffix both nonempty. `5` is
        // found as a shared suffix even though `3, 4` were inserted ahead of
        // it, so nothing needs removing from `old` at all - only `3, 4` get
        // inserted before the untouched `5`.
        let old = vec![1, 2, 5];
        let new = vec![1, 2, 3, 4, 5];
        let d = diff_range(&old, &new);
        assert_eq!(d.old_removed(old.len()), 2..2);
        assert_eq!(d.new_inserted(new.len()), 2..4);

        // Deletion in the middle.
        let old = vec![1, 2, 3, 4, 5];
        let new = vec![1, 2, 5];
        let d = diff_range(&old, &new);
        assert_eq!(d.old_removed(old.len()), 2..4);
        assert_eq!(d.new_inserted(new.len()), 2..2);

        // No overlap at all: full replace.
        let old = vec![1, 2, 3];
        let new = vec![9, 8, 7];
        let d = diff_range(&old, &new);
        assert_eq!(d.old_removed(old.len()), 0..3);
        assert_eq!(d.new_inserted(new.len()), 0..3);

        // Identical: empty middle range.
        let old = vec![1, 2, 3];
        let new = vec![1, 2, 3];
        let d = diff_range(&old, &new);
        assert_eq!(d.old_removed(old.len()), 3..3);
        assert_eq!(d.new_inserted(new.len()), 3..3);

        // Old empty: first population of a brand-new section/thread store.
        let old: Vec<i32> = vec![];
        let new = vec![1, 2];
        let d = diff_range(&old, &new);
        assert_eq!(d.old_removed(0), 0..0);
        assert_eq!(d.new_inserted(2), 0..2);

        // New empty: every row removed.
        let old = vec![1, 2];
        let new: Vec<i32> = vec![];
        let d = diff_range(&old, &new);
        assert_eq!(d.old_removed(2), 0..2);
        assert_eq!(d.new_inserted(0), 0..0);

        // Shifted-by-one: no shared prefix or suffix even though most
        // elements appear in both, since none sit at a shared position.
        let old = vec![1, 2, 3];
        let new = vec![2, 3, 4];
        let d = diff_range(&old, &new);
        assert_eq!(d.old_removed(3), 0..3);
        assert_eq!(d.new_inserted(3), 0..3);
    }

    /// Regression guard for the `remaining` clamp in `diff_range`: with equal-
    /// length lists whose only match is a single shared middle element, the
    /// prefix and suffix searches must not double-count that element into
    /// both a "shared prefix" and a "shared suffix".
    #[test]
    fn diff_range_does_not_overlap_prefix_and_suffix_on_short_common_runs() {
        let old = vec![9, 5, 8];
        let new = vec![1, 5, 2];
        let d = diff_range(&old, &new);
        assert_eq!(d.old_removed(3), 0..3);
        assert_eq!(d.new_inserted(3), 0..3);
    }

    fn uids(messages: &[EmailSummary]) -> Vec<u32> {
        messages.iter().map(|m| m.uid.0).collect()
    }

    fn with_sender_and_subject(mut summary: EmailSummary, sender: &str, subject: &str) -> EmailSummary {
        summary.from = vec![lookout_core::EmailAddress {
            name: Some(sender.to_string()),
            address: format!("{}@example.com", sender.to_lowercase()),
        }];
        summary.subject = Some(subject.to_string());
        summary
    }

    #[test]
    fn group_of_derives_a_header_per_sort_key() {
        let now = local(2026, 8, 4, 8);
        let mut alice = with_sender_and_subject(summary(1, utc_on(now, 2026, 8, 4)), "alice", "Zebra");
        alice.size = 2_000_000;
        alice.importance = lookout_core::Importance::High;
        alice.keywords = std::collections::BTreeSet::from([lookout_core::tag_keyword("work")]);
        alice.to = vec![lookout_core::EmailAddress {
            name: Some("Bob".to_string()),
            address: "bob@example.com".to_string(),
        }];
        alice.has_attachment = true;

        assert_eq!(group_of(SortKey::Sender, &alice, now).0, GroupKey::Sender("A".to_string()));
        assert_eq!(group_of(SortKey::Subject, &alice, now).0, GroupKey::Subject("Z".to_string()));
        assert_eq!(group_of(SortKey::To, &alice, now).0, GroupKey::To("B".to_string()));
        assert_eq!(group_of(SortKey::Category, &alice, now).0, GroupKey::Category("work".to_string()));
        assert_eq!(group_of(SortKey::Size, &alice, now).0, GroupKey::Size(SizeBucket::Under5M));
        assert_eq!(group_of(SortKey::Importance, &alice, now).0, GroupKey::Importance(0));
        assert_eq!(group_of(SortKey::Flag, &alice, now).0, GroupKey::Flag(crate::follow_up::FlagBucket::Unflagged));
        let mut flagged = alice.clone();
        flagged
            .keywords
            .extend(lookout_core::follow_up_keywords(&crate::follow_up::flagged(Some(now.date_naive()))));
        assert_eq!(
            group_of(SortKey::Flag, &flagged, now),
            (GroupKey::Flag(crate::follow_up::FlagBucket::Today), "Today".to_string())
        );
        assert_eq!(group_of(SortKey::Attachments, &alice, now).0, GroupKey::Attachment(true));

        // A senderless, categoryless fixture groups under "#" / "".
        let bare = summary(9, utc_on(now, 2026, 8, 4));
        assert_eq!(group_of(SortKey::Sender, &bare, now).0, GroupKey::Sender("#".to_string()));
        assert_eq!(group_of(SortKey::Category, &bare, now).0, GroupKey::Category(String::new()));
    }

    #[test]
    fn sort_messages_orders_the_size_importance_flag_and_attachment_keys() {
        let same = Utc.with_ymd_and_hms(2024, 1, 1, 9, 0, 0).unwrap();
        let mk = |uid: u32, size: u32, importance: lookout_core::Importance, flagged: bool, attachment: bool| {
            let mut m = summary(uid, same);
            m.size = size;
            m.importance = importance;
            m.has_attachment = attachment;
            if flagged {
                m.keywords.insert(lookout_core::FLAG_KEYWORD.to_string());
            }
            m
        };
        let plain = mk(1, 100, lookout_core::Importance::Low, false, false);
        let rich = mk(2, 5_000_000, lookout_core::Importance::High, true, true);

        let mut messages = vec![plain.clone(), rich.clone()];
        sort_messages(&mut messages, SortKey::Size, true);
        assert_eq!(uids(&messages), vec![2, 1], "largest first");
        sort_messages(&mut messages, SortKey::Size, false);
        assert_eq!(uids(&messages), vec![1, 2], "ascending mirrors to smallest first");

        sort_messages(&mut messages, SortKey::Importance, true);
        assert_eq!(uids(&messages), vec![2, 1], "High before Low");
        sort_messages(&mut messages, SortKey::Flag, true);
        assert_eq!(uids(&messages), vec![2, 1], "flagged first");

        // Open flags by due date, then undated, then completed, then none.
        let with_flag = |uid: u32, flag: lookout_core::FollowUpFlag| {
            let mut m = summary(uid, same);
            m.keywords.extend(lookout_core::follow_up_keywords(&flag));
            m
        };
        let day = |d: u32| Some(chrono::NaiveDate::from_ymd_opt(2026, 10, d).unwrap());
        let mut flags = vec![
            summary(5, same),
            with_flag(4, crate::follow_up::completed()),
            with_flag(3, crate::follow_up::flagged(None)),
            with_flag(2, crate::follow_up::flagged(day(20))),
            with_flag(1, crate::follow_up::flagged(day(14))),
        ];
        sort_messages(&mut flags, SortKey::Flag, true);
        assert_eq!(uids(&flags), vec![1, 2, 3, 4, 5]);
        sort_messages(&mut messages, SortKey::Attachments, true);
        assert_eq!(uids(&messages), vec![2, 1], "with attachments first");
    }

    #[test]
    fn sort_messages_orders_by_the_chosen_key_and_mirrors_exactly_when_ascending() {
        // Same date on the two "b"/"c" rows so the sender/subject keys are what
        // actually decides their order, not the date tie-break.
        let mut messages = vec![
            with_sender_and_subject(at(1, "a:INBOX", 2024, 1, 10, 9), "Carol", "Zebra"),
            with_sender_and_subject(at(2, "a:INBOX", 2024, 1, 10, 11), "alice", "middle"),
            with_sender_and_subject(at(3, "a:INBOX", 2024, 1, 10, 10), "Bob", "Apple"),
        ];

        sort_messages(&mut messages, SortKey::Date, true);
        assert_eq!(uids(&messages), vec![2, 3, 1]);

        // Sender and subject are case-insensitive - "alice" must lead "Bob".
        sort_messages(&mut messages, SortKey::Sender, true);
        assert_eq!(uids(&messages), vec![2, 3, 1]);
        sort_messages(&mut messages, SortKey::Subject, true);
        assert_eq!(uids(&messages), vec![3, 2, 1]);

        // Ascending is the exact mirror of descending, tie-break included.
        sort_messages(&mut messages, SortKey::Sender, false);
        assert_eq!(uids(&messages), vec![1, 3, 2]);
        sort_messages(&mut messages, SortKey::Date, false);
        assert_eq!(uids(&messages), vec![1, 3, 2]);
    }

    #[test]
    fn sort_messages_tie_breaks_equal_keys_by_date_so_rebuilds_are_stable() {
        // Two messages the sender key can't tell apart: only the date decides,
        // and it must decide the same way every time - otherwise identical
        // rebuilds could shuffle and defeat the rebuild-skipping check.
        let older = with_sender_and_subject(at(1, "a:INBOX", 2024, 1, 10, 9), "Dana", "one");
        let newer = with_sender_and_subject(at(2, "a:INBOX", 2024, 1, 10, 12), "Dana", "two");

        let mut forwards = vec![older.clone(), newer.clone()];
        let mut backwards = vec![newer, older];
        sort_messages(&mut forwards, SortKey::Sender, true);
        sort_messages(&mut backwards, SortKey::Sender, true);
        assert_eq!(uids(&forwards), vec![2, 1]);
        assert_eq!(uids(&forwards), uids(&backwards));
    }

    #[test]
    fn row_date_switches_from_weekday_to_numeric_after_a_week() {
        let now = Local.with_ymd_and_hms(2026, 8, 4, 8, 0, 0).unwrap();
        let recent = Local.with_ymd_and_hms(2026, 8, 3, 22, 20, 0).unwrap().with_timezone(&Utc);
        assert_eq!(format_row_date(recent, now.with_timezone(&Utc)), "Mon 10:20 PM");
        let old = Local.with_ymd_and_hms(2026, 7, 15, 9, 0, 0).unwrap().with_timezone(&Utc);
        assert_eq!(format_row_date(old, now.with_timezone(&Utc)), "15/07/2026");
        // No leading zero on the day, per the reference screenshot.
        let older = Local.with_ymd_and_hms(2025, 12, 4, 9, 0, 0).unwrap().with_timezone(&Utc);
        assert_eq!(format_row_date(older, now.with_timezone(&Utc)), "4/12/2025");
    }

    #[test]
    fn filter_set_matches_read_and_pinned_state() {
        let viewer = HashSet::new();
        let mut read = summary(1, Utc::now());
        read.flags = std::collections::BTreeSet::from([lookout_core::SystemFlagBit::Seen]);
        assert!(FilterSet::none().matches(&read, &viewer), "no filters shows everything");
        assert!(!FilterSet::none().with(Filter::Unread, true).matches(&read, &viewer));
        assert!(!FilterSet::none().with(Filter::Pinned, true).matches(&read, &viewer));

        let unread = summary(2, Utc::now());
        assert!(FilterSet::none().with(Filter::Unread, true).matches(&unread, &viewer));
        assert!(!FilterSet::none().with(Filter::Pinned, true).matches(&unread, &viewer));

        let mut pinned = summary(3, Utc::now());
        pinned.flags = std::collections::BTreeSet::from([lookout_core::SystemFlagBit::Flagged]);
        assert!(
            FilterSet::none().with(Filter::Unread, true).matches(&pinned, &viewer),
            "a pinned-but-unread message belongs to both filters"
        );
        assert!(FilterSet::none().with(Filter::Pinned, true).matches(&pinned, &viewer));

        let mut pinned_read = summary(4, Utc::now());
        pinned_read.flags = std::collections::BTreeSet::from([lookout_core::SystemFlagBit::Seen, lookout_core::SystemFlagBit::Flagged]);
        assert!(FilterSet::none().with(Filter::Pinned, true).matches(&pinned_read, &viewer));
        assert!(!FilterSet::none().with(Filter::Unread, true).matches(&pinned_read, &viewer));

        // Combined filters are ANDed: a read, unpinned message fails both.
        let both = FilterSet::none().with(Filter::Unread, true).with(Filter::Pinned, true);
        assert!(both.matches(&pinned, &viewer), "the pinned-unread message passes both");
        assert!(!both.matches(&unread, &viewer), "an unpinned unread message fails Pinned");
    }

    /// Flagged means an open follow-up flag (item 1.16), never Pin (UX-02).
    #[test]
    fn flagged_filter_matches_open_follow_up_flags_only() {
        let viewer = HashSet::new();
        let flagged = FilterSet::none().with(Filter::Flagged, true);
        let mut open = summary(1, Utc::now());
        open.keywords.extend(lookout_core::follow_up_keywords(&crate::follow_up::flagged(None)));
        assert!(flagged.matches(&open, &viewer));
        let mut done = summary(2, Utc::now());
        done.keywords.extend(lookout_core::follow_up_keywords(&crate::follow_up::completed()));
        assert!(!flagged.matches(&done, &viewer), "a completed flag isn't open");
        assert!(!flagged.matches(&pinned(3, Utc::now()), &viewer), "Pin isn't a follow-up flag");
    }

    #[test]
    fn filter_set_matches_message_intrinsic_predicates() {
        let mut m = summary(1, Utc::now());
        m.has_attachment = true;
        m.importance = lookout_core::Importance::High;
        m.keywords = std::collections::BTreeSet::from([lookout_core::tag_keyword("work")]);
        m.to = vec![lookout_core::EmailAddress {
            name: None,
            address: "me@example.com".to_string(),
        }];
        let viewer: HashSet<String> = ["me@example.com".to_string()].into_iter().collect();

        assert!(FilterSet::none().with(Filter::HasAttachments, true).matches(&m, &viewer));
        assert!(FilterSet::none().with(Filter::HighImportance, true).matches(&m, &viewer));
        assert!(FilterSet::none().with(Filter::Categorized, true).matches(&m, &viewer));
        assert!(FilterSet::none().with(Filter::ToMe, true).matches(&m, &viewer));
        assert!(!FilterSet::none().with(Filter::ToMe, true).matches(&m, &HashSet::new()), "an empty viewer matches nothing");

        // The mention verdict is stored on the summary (M-25), not derived
        // from the viewer set.
        assert!(!FilterSet::none().with(Filter::Mentions, true).matches(&m, &viewer));
        m.mentions = true;
        assert!(FilterSet::none().with(Filter::Mentions, true).matches(&m, &viewer));
    }

    #[test]
    fn filter_set_round_trips_action_states() {
        assert!(FilterSet::none().to_states().is_empty());
        let set = FilterSet::none().with(Filter::Unread, true).with(Filter::ToMe, true).with(Filter::HasAttachments, true);
        assert_eq!(set.count(), 3);
        let states = set.to_states();
        assert_eq!(FilterSet::from_states(&states), set);
        assert_eq!(FilterSet::from_states(&["bogus".to_string()]), FilterSet::none());
        // The menu wiring's action-state round-trip.
        assert_eq!(Filter::from_action_state(Filter::Flagged.action_state()), Some(Filter::Flagged));
        assert_eq!(Filter::from_action_state("bogus"), None);
    }

    fn summary_in(uid: u32, mailbox: &str, date: DateTime<Utc>) -> EmailSummary {
        let mut m = summary(uid, date);
        m.mailbox = MailboxId(mailbox.into());
        m
    }

    /// `EmailSummary` has no `PartialEq` (it's not meaningful in production
    /// code); tests compare on the fields that matter here instead.
    fn merge_key(m: &EmailSummary) -> (String, u32, DateTime<Utc>) {
        (m.mailbox.0.clone(), m.uid.0, m.date)
    }
    fn merge_keys(messages: &[EmailSummary]) -> Vec<(String, u32, DateTime<Utc>)> {
        messages.iter().map(merge_key).collect()
    }

    #[test]
    fn unified_merge_order_ties_break_on_mailbox_then_uid() {
        let now = local(2026, 8, 4, 8);
        let date = utc_on(now, 2026, 8, 1);
        let a = summary_in(2, "a:INBOX", date);
        let b = summary_in(1, "b:INBOX", date);
        // Same date: mailbox breaks the tie ("a" < "b"), so `a` sorts first
        // despite its higher uid.
        assert_eq!(unified_merge_order(&a, &b), std::cmp::Ordering::Less);
        let c = summary_in(1, "a:INBOX", date);
        // Same date and mailbox: uid breaks the tie.
        assert_eq!(unified_merge_order(&c, &a), std::cmp::Ordering::Less);
        let newer = summary_in(1, "a:INBOX", utc_on(now, 2026, 8, 2));
        // Newest-first regardless of the tie-break fields.
        assert_eq!(unified_merge_order(&newer, &a), std::cmp::Ordering::Less);
    }

    /// The Focused/Other tabs select by Graph's `inferenceClassification`
    /// (M-03 / item 5.4); `All` shows everything.
    #[test]
    fn focused_view_selects_by_classification() {
        let mut focused = summary(1, chrono::Utc::now());
        focused.inference_classification = lookout_core::InferenceClassification::Focused;
        let mut other = summary(2, chrono::Utc::now());
        other.inference_classification = lookout_core::InferenceClassification::Other;

        assert!(FocusedView::All.matches(&focused) && FocusedView::All.matches(&other));
        assert!(FocusedView::Focused.matches(&focused) && !FocusedView::Focused.matches(&other));
        assert!(!FocusedView::Other.matches(&focused) && FocusedView::Other.matches(&other));
    }

    /// The per-conversation and per-group child stores only cover what is on
    /// screen: a conversation that leaves the list, or every conversation when
    /// threading is switched off, is forgotten, and so is a group that empties
    /// out. They used to stay in the maps for the life of the list, so the
    /// maps grew with every conversation and sender ever shown and each
    /// rebuild walked all of them (MEMORY_OPTIMISATION1.md finding 5). The
    /// rows that stay keep working across the pruning rebuilds.
    #[test]
    fn child_stores_are_dropped_when_their_rows_leave_the_list() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let today = Utc::now();
        let earlier = today - chrono::Duration::hours(1);
        let model = MessageListModel::build();
        model.set_threaded(true);
        let thread = |uid: u32, key: &str, at| in_thread(summary(uid, at), key);
        let live_threads = |model: &MessageListModel| -> HashSet<String> { model.threads.borrow().keys().map(|(_, key)| key.0.clone()).collect() };

        model.repopulate(
            vec![thread(1, "a", earlier), thread(2, "a", today), thread(3, "b", earlier), thread(4, "b", today)],
            SortKey::Date,
            true,
        );
        assert_eq!(live_threads(&model), HashSet::from(["a".to_string(), "b".to_string()]));

        // "a" leaves the folder: its store goes, "b" keeps its own.
        model.repopulate(vec![thread(3, "b", earlier), thread(4, "b", today)], SortKey::Date, true);
        assert_eq!(live_threads(&model), HashSet::from(["b".to_string()]));
        // Today's header + b's header + its two messages.
        assert_eq!(model.selection.n_items(), 4, "the surviving conversation still shows its messages");

        // Threading off: no conversation rows, so no conversation stores.
        model.set_threaded(false);
        assert!(model.threads.borrow().is_empty(), "flat layouts keep no thread stores");

        // A Sender grouping, then a regroup by date: the sender groups go.
        let mut alice = from_alice(summary(5, today));
        alice.thread_key = ThreadKey("c".into());
        model.repopulate(vec![alice.clone(), summary(6, today)], SortKey::Sender, true);
        let sender_groups = model.sections.borrow().len();
        assert!(sender_groups >= 2, "Alice and the senderless group");
        model.repopulate(vec![alice, summary(6, today)], SortKey::Date, true);
        let groups: Vec<GroupKey> = model.sections.borrow().keys().cloned().collect();
        assert_eq!(groups.len(), 1, "only the Today group is left: {groups:?}");
        assert_eq!(model.selection.n_items(), 3, "Today's header and both messages");
    }

    /// Deleting the focused, selected message moves keyboard focus to the
    /// message now highlighted in its place, so the arrow keys carry on from
    /// there. `GtkListView` keeps a focus position apart from the selection,
    /// and loses it when the focused row is spliced out; with none, the next
    /// Up or Down started again at the top of the list. Focus elsewhere in
    /// the window is left alone, and deleting the last message highlights the
    /// one before it.
    #[test]
    fn deleting_the_focused_message_keeps_keyboard_focus_in_place() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        // All in the "Older" section: its header is row 0, messages 1..
        let base = Utc::now() - chrono::Duration::days(400);
        let at = |uid: u32| summary(uid, base - chrono::Duration::hours(uid as i64));
        let model = Rc::new(MessageListModel::build());

        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().expect("a list item");
            item.set_child(Some(&gtk::Label::new(None)));
        });
        let weak_model = Rc::downgrade(&model);
        factory.connect_bind(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().expect("a list item");
            let label = item.child().and_downcast::<gtk::Label>().expect("a label");
            let text = weak_model
                .upgrade()
                .and_then(|model| model.message_at(item.position()))
                .map(|(_, uid)| uid.0.to_string())
                .unwrap_or_default();
            label.set_text(&text);
        });
        let view = gtk::ListView::new(Some(model.selection.clone()), Some(factory));
        let scroller = gtk::ScrolledWindow::builder().child(&view).vexpand(true).build();
        let entry = gtk::Entry::new();
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&entry);
        content.append(&scroller);
        let window = gtk::Window::builder().child(&content).default_width(300).default_height(400).build();
        model.attach_scroller(&scroller, &view);
        window.present();
        let drain = || {
            let context = glib::MainContext::default();
            while context.pending() {
                context.iteration(false);
            }
        };
        // The uid on the row that has keyboard focus, if a row has it.
        let focused_uid = || -> Option<String> {
            let focus = gtk::prelude::GtkWindowExt::focus(&window)?;
            let label = focus.downcast_ref::<gtk::Label>().cloned().or_else(|| focus.first_child().and_downcast::<gtk::Label>())?;
            Some(label.text().to_string())
        };
        let selected_uids = || -> Vec<u32> { model.selected_summaries().iter().map(|m| m.uid.0).collect() };

        model.repopulate(vec![at(1), at(2), at(3), at(4)], SortKey::Date, true);
        drain();
        model.selection.select_item(2, true);
        view.grab_focus();
        view.scroll_to(2, gtk::ListScrollFlags::FOCUS, None);
        drain();
        assert_eq!(focused_uid().as_deref(), Some("2"), "the test needs message 2 focused to start with");

        // Delete message 2: message 3 takes its place, highlighted and focused.
        model.repopulate(vec![at(1), at(3), at(4)], SortKey::Date, true);
        drain();
        assert_eq!(selected_uids(), vec![3], "the next message is highlighted");
        assert_eq!(focused_uid().as_deref(), Some("3"), "keyboard focus moved to the highlighted message");

        // Delete the last message: the one before it is highlighted and focused.
        model.selection.select_item(3, true);
        view.scroll_to(3, gtk::ListScrollFlags::FOCUS, None);
        drain();
        assert_eq!(focused_uid().as_deref(), Some("4"));
        model.repopulate(vec![at(1), at(3)], SortKey::Date, true);
        drain();
        assert_eq!(selected_uids(), vec![3], "deleting the last message highlights the one before it");
        assert_eq!(focused_uid().as_deref(), Some("3"));

        // Focus in another widget stays there when the selected message goes.
        entry.grab_focus();
        drain();
        model.repopulate(vec![at(1)], SortKey::Date, true);
        drain();
        assert_eq!(selected_uids(), vec![1]);
        assert!(
            entry.has_focus() || entry.focus_child().is_some() || gtk::prelude::GtkWindowExt::focus(&window).is_some_and(|w| w.is_ancestor(&entry)),
            "a rebuild must not take focus from outside the list"
        );
        window.destroy();
    }

    /// Every message row object in the model's section stores, in order.
    fn row_summaries(model: &MessageListModel) -> Vec<Arc<EmailSummary>> {
        let mut out = Vec::new();
        for i in 0..model.root.n_items() {
            let Some(boxed) = model.root.item(i).and_downcast::<glib::BoxedAnyObject>() else {
                continue;
            };
            let item = boxed.borrow::<MessageItem>();
            let MessageItem::Section(section) = &*item else { continue };
            let sections = model.sections.borrow();
            let Some(tracked) = sections.get(&section.group) else { continue };
            for j in 0..tracked.store.n_items() {
                let Some(row) = tracked.store.item(j).and_downcast::<glib::BoxedAnyObject>() else {
                    continue;
                };
                let item = row.borrow::<MessageItem>();
                if let MessageItem::Message(message) = &*item {
                    out.push(message.clone());
                }
            }
        }
        out
    }

    /// The list holds one copy of each message: its row objects and row keys
    /// share the summaries in `truth`, and a sync that re-delivers the same
    /// messages reuses them instead of keeping an equal second copy
    /// (MEMORY_OPTIMISATION1.md Phase 4).
    #[test]
    fn rows_and_keys_share_the_truth_and_an_unchanged_resync_reuses_it() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let today = Utc::now();
        let model = MessageListModel::build();
        model.set_threaded(false);
        model.repopulate(vec![summary(1, today), summary(2, today - chrono::Duration::minutes(5))], SortKey::Date, true);
        let truth = model.truth.borrow().clone();
        let rows = row_summaries(&model);
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert!(truth.iter().any(|m| Arc::ptr_eq(m, row)), "row {:?} shares its summary with truth", row.uid);
        }
        let displayed_keys: Vec<MessageRowKey> = model.displayed.borrow().as_ref().expect("rendered").5.clone();
        for key in &displayed_keys {
            assert!(truth.iter().any(|m| Arc::ptr_eq(m, &key.0)), "the row key shares its summary too");
        }

        // The same messages again, as fresh copies: nothing is re-rendered
        // and `truth` keeps the summaries it already had.
        model.repopulate(vec![summary(1, today), summary(2, today - chrono::Duration::minutes(5))], SortKey::Date, true);
        let after = model.truth.borrow().clone();
        assert!(
            after.iter().zip(&truth).all(|(a, b)| Arc::ptr_eq(a, b)),
            "an unchanged resync reuses the existing summaries"
        );
        assert!(row_summaries(&model).iter().zip(&rows).all(|(a, b)| Arc::ptr_eq(a, b)), "and leaves the rows alone");

        // A changed message gets a new summary; the unchanged one stays shared.
        let mut read = summary(2, today - chrono::Duration::minutes(5));
        read.flags.insert(lookout_core::SystemFlagBit::Seen);
        model.repopulate(vec![summary(1, today), read], SortKey::Date, true);
        let changed = model.truth.borrow().clone();
        let one = |list: &[Arc<EmailSummary>]| list.iter().find(|m| m.uid == Uid(1)).cloned().unwrap();
        let two = |list: &[Arc<EmailSummary>]| list.iter().find(|m| m.uid == Uid(2)).cloned().unwrap();
        assert!(Arc::ptr_eq(&one(&changed), &one(&truth)), "the unchanged message is still shared");
        assert!(!Arc::ptr_eq(&two(&changed), &two(&truth)), "the read message is a new summary");
        assert!(!two(&row_summaries(&model)).is_unread(), "and its row shows it read");
    }

    /// `patch_messages` replaces only the messages it edits and leaves every
    /// other summary shared, rows included.
    #[test]
    fn patch_messages_copies_only_the_patched_messages() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let today = Utc::now();
        let model = MessageListModel::build();
        model.set_threaded(false);
        model.repopulate(vec![summary(1, today), summary(2, today - chrono::Duration::minutes(5))], SortKey::Date, true);
        let before = model.truth.borrow().clone();
        let changed = model.patch_messages(
            |m| {
                (m.uid == Uid(2)).then(|| {
                    let mut patched = m.clone();
                    patched.preview = Some("hello".into());
                    patched
                })
            },
            SortKey::Date,
            true,
        );
        assert!(changed);
        let after = model.truth.borrow().clone();
        assert!(Arc::ptr_eq(&after[0], &before[0]), "uid 1 is untouched and still shared");
        assert_eq!(after[1].preview.as_deref(), Some("hello"));
        let rows = row_summaries(&model);
        assert_eq!(rows[1].preview.as_deref(), Some("hello"), "the patched row shows the preview");
        assert!(Arc::ptr_eq(&rows[0], &before[0]), "the untouched row was not rebuilt");
        assert!(!model.patch_messages(|_| None, SortKey::Date, true), "nothing to patch reports no change");
    }

    /// The list keeps only the attachment parts of a message's structure,
    /// the only ones the UI reads.
    #[test]
    fn list_summaries_keep_only_attachment_parts() {
        let part = |number: &str, content_type: &str, is_attachment: bool| lookout_core::BodyPart {
            part_number: number.into(),
            content_type: content_type.into(),
            charset: None,
            transfer_encoding: None,
            filename: is_attachment.then(|| "report.pdf".into()),
            cid: None,
            size: 10,
            is_attachment,
        };
        let mut with_attachment = summary(1, Utc::now());
        with_attachment.structure = Some(vec![part("1", "text/plain", false), part("2", "text/html", false), part("3", "application/pdf", true)]);
        let trimmed = trim_for_list(with_attachment);
        let parts = trimmed.structure.expect("the attachment part stays");
        assert_eq!(parts.iter().map(|p| p.part_number.as_str()).collect::<Vec<_>>(), vec!["3"]);

        let mut text_only = summary(2, Utc::now());
        text_only.structure = Some(vec![part("1", "text/plain", false)]);
        assert!(trim_for_list(text_only).structure.is_none(), "a message without attachments keeps no parts");
    }

    /// Manual measurement (not a regression test) for MEMORY_OPTIMISATION1.md
    /// Phase 4: the heap the message list keeps for 20,000 realistic
    /// messages after an initial load and one unchanged resync. Run with:
    /// `cargo test -p lookout-app --release message_list::tests::resident_heap_per_message -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn resident_heap_per_message() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        #[repr(C)]
        struct MallInfo2 {
            arena: usize,
            ordblks: usize,
            smblks: usize,
            hblks: usize,
            hblkhd: usize,
            usmblks: usize,
            fsmblks: usize,
            uordblks: usize,
            fordblks: usize,
            keepcost: usize,
        }
        extern "C" {
            fn mallinfo2() -> MallInfo2;
        }
        let in_use = || {
            let info = unsafe { mallinfo2() };
            info.uordblks + info.hblkhd
        };
        const N: u32 = 20_000;
        let now = Utc::now();
        let make = || -> Vec<EmailSummary> {
            (0..N)
                .map(|i| {
                    let part = |number: &str, content_type: &str, is_attachment: bool| lookout_core::BodyPart {
                        part_number: number.into(),
                        content_type: content_type.into(),
                        charset: Some("utf-8".into()),
                        transfer_encoding: Some("quoted-printable".into()),
                        filename: is_attachment.then(|| format!("attachment-{i}.pdf")),
                        cid: None,
                        size: 2048,
                        is_attachment,
                    };
                    let mut structure = vec![part("1", "text/plain", false), part("2", "text/html", false)];
                    if i % 3 == 0 {
                        structure.push(part("3", "application/pdf", true));
                    }
                    EmailSummary {
                        inference_classification: Default::default(),
                        uid: Uid(i + 1),
                        mailbox: MailboxId("_org_gnome_OnlineAccounts_Accounts_account_1676251201_0:INBOX".into()),
                        message_id: Some(format!("<message-{i}@mail.example.com>")),
                        in_reply_to: None,
                        references: Vec::new(),
                        thread_key: lookout_core::ThreadKey(format!("<message-{i}@mail.example.com>")),
                        subject: Some(format!("Quarterly planning notes and the follow-up actions, part {i}")),
                        from: vec![lookout_core::EmailAddress {
                            name: Some(format!("Sender Person {}", i % 200)),
                            address: format!("sender{}@example.com", i % 200),
                        }],
                        to: vec![lookout_core::EmailAddress {
                            name: Some("Me".into()),
                            address: "me@example.com".into(),
                        }],
                        cc: Vec::new(),
                        date: now - chrono::Duration::minutes(i64::from(i) * 7),
                        flags: [lookout_core::SystemFlagBit::Seen].into_iter().collect(),
                        keywords: Default::default(),
                        size: 40_000,
                        has_attachment: i % 3 == 0,
                        has_calendar: false,
                        preview: Some("Hi all, following on from the meeting earlier today here are the notes we took and the list of actions each team agreed to pick up before next week. Please reply with corrections by Friday so the final version can go out to everyone on Monday morning as planned, thanks again.".into()),
                        mentions: false,
                        importance: Default::default(),
                        sensitivity: Default::default(),
                        list_id: None,
                        structure: Some(structure),
                    }
                })
                .collect()
        };
        let before = in_use();
        let model = MessageListModel::build();
        model.set_threaded(false);
        model.repopulate(make(), SortKey::Date, true);
        let after_load = in_use();
        model.repopulate(make(), SortKey::Date, true);
        let after_resync = in_use();
        eprintln!(
            "MEASURE after load: {:.1} MB ({} B/message); after unchanged resync: {:.1} MB ({} B/message)",
            (after_load - before) as f64 / 1048576.0,
            (after_load - before) / N as usize,
            (after_resync - before) as f64 / 1048576.0,
            (after_resync - before) / N as usize
        );
        drop(model);
    }
}
