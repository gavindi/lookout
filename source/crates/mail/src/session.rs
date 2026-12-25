/// Copyright (C) <2026>  <Gavin Graham & Contributors>
/// Software released under the GPL3 license
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use async_imap::imap_proto::types::{MailboxDatum, MessageSection, NameAttribute, Response, SectionPath, Status, StatusAttribute};
use async_imap::types::Fetch;
use async_imap::Session;
use futures::TryStreamExt;
use lookout_core::mailbox::{guess_role_from_name, settle_roles, special_use_role};
use lookout_core::{AccountId, BodyPart, EmailBody, EmailSummary, Mailbox, MailboxId, MailboxRole, SystemFlagBit, Uid, UidValidity};

use crate::auth::XOAuth2Authenticator;
use crate::body::{parse_body, preview_from_raw};
use crate::config::{AccountConfig, Credential, Security};
use crate::connection::{connect_plain, connect_tls, tls_connect_over, SessionStream};
use crate::envelope::{flags_from_fetch, summary_from_fetch};
use crate::error::{Error, Result};
use crate::search_query::{imap_quote, SearchQuery};
use crate::send::{build_draft_raw_message, send_smtp, ComposedMessage, OutboxMessage};

/// How many of the most recent messages the background body prefetch queues
/// for download on a folder it hasn't warmed yet. Bounds the *body* warm-up
/// only - the display/envelope sync fetches the whole folder (see
/// `sync_mailbox`) - so a folder's newest N get bodies downloaded in batches
/// while anything older fetches on demand. Since the prefetch learns each
/// message's `BODYSTRUCTURE` in its envelope pass, "download" here means the
/// text parts only - attachments are never fetched for the cache. On
/// CONDSTORE connections the steady-state sync is itself a `CHANGEDSINCE`
/// delta (see `sync_mailbox`); with QRESYNC enabled the wake's `SELECT
/// (QRESYNC ...)` additionally reports expunged UIDs via `VANISHED`,
/// replacing the delta path's `UID SEARCH ALL` membership pass. This is the
/// aggressive-off default; Config → Advanced's "Messages per folder"
/// ([`PrefetchPolicy::folder_limit`]) replaces it when aggressive prefetch
/// is on.
const INITIAL_FETCH_LIMIT: u32 = 200;

/// How long a single IDLE wait runs before we re-enter it purely as a
/// keepalive, well under RFC 2177's ~29-minute server timeout. On-demand
/// commands don't wait for this timeout: the IDLE wait future is raced
/// against `commands.recv()` directly (see `connect_and_run`'s main loop),
/// and dropping the `Handle`'s `StopSource` cancels the wait immediately,
/// so a command arriving mid-IDLE is picked up right away.
const IDLE_SLICE: Duration = Duration::from_secs(25 * 60);

/// How many folder-count STATUS calls the drain runs between `FoldersUpdated`
/// emits. The drain itself yields to the command queue before *every* round
/// trip - this only bounds how often the sidebar repaints while the counts
/// fill in, so a hundred-folder account doesn't emit a hundred folder lists.
const COUNT_STATUS_BATCH: usize = 5;

/// How many previewless messages one sync will fetch snippets for. The list
/// only ever shows a screenful at a time, and `sync_mailbox` re-runs on
/// every IDLE wake - so this bounds the *first* sync of a mailbox (one extra
/// round trip, ~50 x 4 KB) while steady-state resyncs, where almost every
/// uid already has a cached preview, fetch only the handful that are new.
/// Anything past this keeps `preview: None` and renders a blank snippet line
/// until a later sync reaches it.
const PREVIEW_FETCH_LIMIT: usize = 50;

/// How many messages each sync round trip covers. A user action waits for at
/// most one of these requests, so they are sized to answer quickly: flag
/// lines are tiny, envelopes with `BODYSTRUCTURE` run to a kilobyte or so,
/// bodies and previews to many.
const SYNC_FLAGS_CHUNK: u32 = 5000;
const SYNC_ENVELOPE_CHUNK: usize = 500;
const SYNC_BODY_CHUNK: usize = 5;
const PREVIEW_FETCH_CHUNK: usize = 10;
const PREFETCH_ENVELOPE_CHUNK: u32 = 200;

/// How much of each message body to pull for its preview. `BODY.PEEK[]<0.N>`
/// asks for a byte prefix, which needs no BODYSTRUCTURE round trip and no
/// part-number guessing - `preview_from_raw` is built to tolerate the
/// truncated MIME that comes back.
///
/// Generous because the *raw* prefix is what's bounded, not the readable
/// text in it: a marketing HTML mail can spend its first several KB on
/// headers and a `<style>` block, and quoted-printable/base64 inflates
/// whatever text follows. Too small a window reliably yields an empty
/// snippet for exactly the bulk mail whose subject lines say least. At the
/// `PREVIEW_FETCH_LIMIT` above this is ~800 KB on a mailbox's first sync
/// only - steady-state resyncs fetch just the newly-arrived uids.
const PREVIEW_FETCH_BYTES: u32 = 16384;

/// How many full message bodies to fetch per round trip during background
/// prefetch. A batch's `UID FETCH` round trip can't be interrupted once sent,
/// since the connection is one-command-at-a-time, so this is also the
/// worst-case delay a user command (a folder switch, an open message) can
/// queue behind. One per round trip keeps that worst case to a single body
/// download - the entire point of the prefetch being cooperative - while
/// aggressive prefetch lets the user raise it (Config → Advanced's "Bodies
/// per batch") for faster warm-ups on connections where a click's response
/// time doesn't matter as much.
const PREFETCH_BATCH_SIZE: usize = 1;

/// The longest the session runs prefetch batches back to back, skipping
/// IDLE, before it returns to the open folder for one short IDLE wait
/// (`PREFETCH_DRAIN_PAUSE`). That return trip re-SELECTs the open folder and
/// checks its `UIDNEXT`, so new mail is still noticed promptly on a server
/// that refuses the dedicated IDLE connection. Draining never delays a user
/// action by more than one batch, because `no_work_pending` is checked
/// before every round trip.
const PREFETCH_DRAIN_SLICE: Duration = Duration::from_secs(10);

/// The IDLE wait between two drain slices while a prefetch pass still has
/// work left. Short, because it exists only to give the open folder a
/// moment of IDLE (and its arrival check), not to pace the prefetch.
const PREFETCH_DRAIN_PAUSE: Duration = Duration::from_secs(1);

/// Prefetched messages whose whole raw size exceeds this many bytes are
/// skipped: a prefetch round trip must never be able to hold the connection
/// hostage behind one pathological message (a multi-megabyte text part, a
/// server that ignores section fetches and returns the whole message on the
/// whole-message fallback path). Such messages stay uncached and fetch on
/// demand, exactly as if the prefetch had never reached them. The
/// `RFC822.SIZE` value comes free with the prefetch's envelope pass.
const PREFETCH_SIZE_CAP_BYTES: u64 = 4 * 1024 * 1024;

/// How many times in a row a folder's background-prefetch `SELECT` or envelope
/// `FETCH` may fail before the prefetch stops trying it for the rest of the
/// process's lifetime. A malformed message that aborts the IMAP response
/// stream takes the whole connection down with it, and the reconnect
/// re-fetches the same message - an infinite loop that starves the entire
/// account; a folder that has vanished from the server behaves the same way
/// for its `SELECT`. Two strikes (not one) so a transient network blip during
/// a prefetch never permanently sidelines a folder; once skipped the folder is
/// only left out of the *background* pass, and opening it still fetches it on
/// demand. The count is cleared whenever a prefetch fetch for the folder
/// succeeds.
const PREFETCH_FAILURE_LIMIT: u32 = 2;

/// How many of a sync's genuinely-new messages get their bodies fetched
/// immediately, inline in the sync, so a brand-new email is cached (and the
/// reading pane opens it instantly) without waiting for the background
/// prefetch pass to reach it. The newest messages only: the list shows
/// newest-first, so the top of the folder is what the user actually opens.
/// The rest of the new set stays uncached and fetches on demand (or joins
/// the prefetch queue), exactly as before.
const INLINE_BODY_FETCH_LIMIT: usize = 25;

/// Inline new-email body fetches skip messages whose whole raw size exceeds
/// this many bytes: caching one giant message must not stretch the sync
/// itself - the sync is what makes the new email *visible* - so oversized
/// messages are left to the on-demand path and the (size-capped) prefetch.
const INLINE_BODY_FETCH_SIZE_CAP: u32 = 2 * 1024 * 1024;

/// The `FETCH` items that build an `EmailSummary`: the envelope pass plus the
/// small selected-header block `summary_from_fetch` reads importance,
/// sensitivity and `List-Id` from (see OUTLOOK_PARITY.md §4.1). Kept in one
/// place so every summary-building fetch - first sync, new-arrival chunk,
/// server-search fallback and the prefetch's indexing branch - requests the
/// same fields. `BODY.PEEK` leaves `\Seen` alone; the response comes back as
/// `BODY[HEADER.FIELDS (...)]`, which async-imap's `Fetch::header()` surfaces
/// like a plain `BODY[HEADER]` (the vendored parser folds both to the same
/// `SectionPath`).
const ENVELOPE_FETCH_ITEMS: &str =
    "(UID FLAGS ENVELOPE RFC822.SIZE INTERNALDATE BODYSTRUCTURE BODY.PEEK[HEADER.FIELDS (IMPORTANCE X-PRIORITY X-MSMAIL-PRIORITY PRIORITY SENSITIVITY LIST-ID AUTHENTICATION-RESULTS)])";

/// The `FETCH` items for the prefetch's non-indexing branch, which only needs
/// sizes and part structures to warm bodies - no summary is built, so neither
/// the envelope nor the header block is requested.
const STRUCTURE_ONLY_FETCH_ITEMS: &str = "(UID RFC822.SIZE BODYSTRUCTURE)";

/// How many times the outbox retries a message the SMTP server rejects before
/// giving up and leaving the row `failed` for the user to act on (item 1.14),
/// rather than retrying forever. Retries back off via `outbox_retry_delay`.
const MAX_OUTBOX_ATTEMPTS: u32 = 5;

/// How many bytes of sequence-set syntax one `UID`-prefixed command line may
/// carry before it is split into further commands. Servers cap command-line
/// length - Dovecot's default `imap_max_line_length` is 64 KiB, and a line
/// beyond it tears the connection down, which is exactly the failure this
/// chunking exists to prevent. 40 KiB leaves room for the command prefix
/// (`UID FETCH ... (query)`) and for servers with tighter limits, while a
/// dense 7-digit UID space still packs ~5k uids per chunk.
const UID_SET_BYTE_BUDGET: usize = 40 * 1024;

/// Tracks progress of the background body prefetch across all mailboxes.
struct PrefetchState {
    /// Mailbox IDs to prefetch, in processing order. INBOX is typically first.
    mailboxes: Vec<MailboxId>,
    /// Index into `mailboxes` — which mailbox we're currently prefetching.
    current: usize,
    /// UIDs remaining to fetch in the current mailbox, newest first.
    pending_uids: Vec<Uid>,
    /// The uidvalidity of the current mailbox.
    uidvalidity: UidValidity,
    /// Whether we've fetched envelope UIDs for the current mailbox.
    envelopes_fetched: bool,
    /// The IMAP folder path of the current prefetch mailbox (for SELECT).
    current_folder_name: String,
    /// Per-uid `BODYSTRUCTURE`-derived part lists, learned in the envelope
    /// pass so the body fetches can be text-parts-only (see
    /// `fetch_body_partial`) instead of whole-message downloads.
    structures: HashMap<Uid, Vec<BodyPart>>,
    /// When this pass started, so aggressive prefetch can restart the whole
    /// pass once `refresh_interval` elapses.
    started: std::time::Instant,
}

impl PrefetchState {
    fn new(mailboxes: Vec<MailboxId>) -> Self {
        Self {
            mailboxes,
            current: 0,
            pending_uids: Vec::new(),
            uidvalidity: UidValidity(0),
            envelopes_fetched: false,
            current_folder_name: String::new(),
            structures: HashMap::new(),
            started: std::time::Instant::now(),
        }
    }

    fn is_done(&self) -> bool {
        self.current >= self.mailboxes.len()
    }

    fn advance(&mut self) {
        self.current += 1;
        self.pending_uids.clear();
        self.uidvalidity = UidValidity(0);
        self.envelopes_fetched = false;
        self.current_folder_name.clear();
        self.structures.clear();
    }

    /// Drops the folder `root` and everything beneath it from the pass, after
    /// that subtree was renamed, moved or deleted (a renamed folder rejoins
    /// under its new id with the next re-list). If the in-flight mailbox was
    /// one of them its per-mailbox progress is reset - its later body fetches
    /// would otherwise run against whatever mailbox is SELECTed now - and its
    /// id is returned when it had already announced `PrefetchStarted`, so the
    /// caller can send the matching `PrefetchFinished`.
    fn forget_tree(&mut self, root: &MailboxId, delimiter: char) -> Option<MailboxId> {
        let affected = |id: &MailboxId| crate::mailbox_name::is_same_or_descendant(id, root, delimiter);
        let in_flight = self.mailboxes.get(self.current).filter(|id| affected(id)).cloned();
        let announced = in_flight.clone().filter(|_| !self.current_folder_name.is_empty());
        let kept_before_current = self.mailboxes[..self.current.min(self.mailboxes.len())].iter().filter(|id| !affected(id)).count();
        self.mailboxes.retain(|id| !affected(id));
        self.current = kept_before_current;
        if in_flight.is_some() {
            self.pending_uids.clear();
            self.uidvalidity = UidValidity(0);
            self.envelopes_fetched = false;
            self.current_folder_name.clear();
            self.structures.clear();
        }
        announced
    }
}

/// Adds every folder in `folders` the prefetch pass doesn't already know
/// about (other than the open one, which `sync_mailbox` covers) to the end
/// of the pass, starting a pass if none is running. Extends rather than
/// replaces, so a pass already in flight keeps its progress. Folders in
/// `skip` (those whose prefetch has repeatedly failed - see
/// `PREFETCH_FAILURE_LIMIT`) are never queued.
fn queue_new_prefetch_mailboxes(prefetch: &mut Option<PrefetchState>, folders: &[Mailbox], current: &MailboxId, skip: &HashMap<MailboxId, u32>) {
    let new_mailboxes: Vec<MailboxId> = folders
        .iter()
        .filter(|m| &m.id != current && skip.get(&m.id).copied().unwrap_or(0) < PREFETCH_FAILURE_LIMIT)
        .map(|m| m.id.clone())
        .collect();
    match prefetch.as_mut() {
        Some(pf) => {
            let existing: HashSet<MailboxId> = pf.mailboxes.iter().cloned().collect();
            pf.mailboxes.extend(new_mailboxes.into_iter().filter(|m| !existing.contains(m)));
        }
        None if !new_mailboxes.is_empty() => {
            *prefetch = Some(PrefetchState::new(new_mailboxes));
        }
        None => {}
    }
}

/// Whether the main loop should skip IDLE and run the next prefetch batch at
/// once: the pass has work left and the current drain slice (begun at
/// `drain_started`, which this starts on the first call of a slice) is
/// younger than `PREFETCH_DRAIN_SLICE`. Only consulted once every command
/// queue is empty. The caller clears `drain_started` when it really enters
/// IDLE, which starts the next slice.
fn prefetch_drain_due(prefetch: Option<&PrefetchState>, drain_started: &mut Option<std::time::Instant>, now: std::time::Instant) -> bool {
    if !prefetch.is_some_and(|pf| !pf.is_done()) {
        return false;
    }
    let started = *drain_started.get_or_insert(now);
    now.saturating_duration_since(started) < PREFETCH_DRAIN_SLICE
}

/// Records a failed background-prefetch step (a folder `SELECT` or its
/// envelope `FETCH`) for `mailbox_id` and returns the error unchanged so a
/// caller whose connection is genuinely broken can still tear it down. The
/// count persists across reconnects, so once a folder reaches
/// [`PREFETCH_FAILURE_LIMIT`] consecutive failures the rebuilt prefetch pass
/// skips it instead of looping the account on the one message - or the one
/// name - that can never be prepared.
fn note_prefetch_failure(failures: &mut HashMap<MailboxId, u32>, mailbox_id: &MailboxId, error: Error) -> Error {
    let count = failures.entry(mailbox_id.clone()).or_insert(0);
    *count += 1;
    tracing::warn!(
        mailbox = %mailbox_id,
        failures = *count,
        limit = PREFETCH_FAILURE_LIMIT,
        "prefetch failed for {mailbox_id}; the account will keep working and skip this folder in the background once it reaches the limit: {error}"
    );
    error
}

/// Whether a failed `SELECT` is a tagged server rejection (`NO`/`BAD`) rather
/// than a broken connection. A rejection means the command stream is still in
/// sync - the folder vanished, was renamed, or isn't selectable - so the
/// caller can skip that mailbox and carry on with the same session. IO,
/// connection-loss and parse failures leave the connection unusable and must
/// still propagate to the reconnect loop.
fn is_recoverable_select_error(error: &async_imap::error::Error) -> bool {
    matches!(error, async_imap::error::Error::No(_) | async_imap::error::Error::Bad(_))
}

/// The background body prefetch's behavior, settable live from the app (Config
/// → Advanced → "Aggressive prefetch") via [`AccountCommand::SetPrefetchPolicy`].
/// `Default` is the cooperative pass: batches drain back to back while the
/// session has nothing else to do (see `prefetch_drain_due`), the newest
/// [`INITIAL_FETCH_LIMIT`] messages per folder, [`PREFETCH_BATCH_SIZE`] bodies
/// per round trip, no re-scans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrefetchPolicy {
    /// Whether the aggressive mode is on. Off means `Default` behavior even
    /// if the other fields carry non-default values.
    pub aggressive: bool,
    /// How long a quiet session's IDLE slice lasts while aggressive and the
    /// pass is done, so it wakes this often to see whether the re-scan
    /// (`refresh_interval`) is due. A pass with work left drains back to back
    /// in either mode, so this no longer paces the batches themselves.
    pub batch_interval: std::time::Duration,
    /// How many of a folder's newest messages the prefetch warms up. Replaces
    /// [`INITIAL_FETCH_LIMIT`] when aggressive.
    pub folder_limit: u32,
    /// Message bodies per prefetch round trip. Replaces
    /// [`PREFETCH_BATCH_SIZE`] when aggressive.
    pub batch_size: usize,
    /// How often the whole prefetch pass re-runs while aggressive, so mail
    /// that arrived in unopened folders gets its bodies cached too. The
    /// pass restarts when this elapses after the previous pass started.
    pub refresh_interval: std::time::Duration,
}

impl Default for PrefetchPolicy {
    fn default() -> Self {
        Self {
            aggressive: false,
            batch_interval: Duration::from_secs(30),
            folder_limit: INITIAL_FETCH_LIMIT,
            batch_size: PREFETCH_BATCH_SIZE,
            refresh_interval: Duration::from_secs(60 * 60),
        }
    }
}

#[derive(Debug, Clone)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Idle,
    Busy,
    /// Work Offline (M-40): the user paused this account. Distinct from
    /// `Disconnected` (a dropped connection) and `Error` (a failure) so the UI
    /// can say why nothing is syncing and offer "Go online".
    Offline,
    Error {
        message: String,
        retryable: bool,
    },
}

/// How `AccountCommand::SaveDraft` should remove the copy its new draft
/// replaces.
#[derive(Debug, Clone)]
pub enum DraftReplace {
    /// A brand-new draft: nothing to purge first.
    None,
    /// A resave of a draft this compose session created (or has already
    /// replaced once): purge any draft in the Drafts mailbox whose
    /// `Message-ID` header matches the saved message's.
    ByMessageId,
    /// The first save of a *reopened* draft: purge this exact mailbox and
    /// UID instead of searching by `Message-ID`, so a foreign draft without
    /// a `Message-ID` header is still replaced rather than duplicated. The
    /// composer switches to `ByMessageId` for subsequent saves.
    ByUid { mailbox: MailboxId, uid: Uid },
}

/// How far a Focused/Other change (M-03) reaches: just the selected messages,
/// or every message from their senders (a per-sender override, Outlook's
/// "Always move…").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusedScope {
    /// Reclassify only the named messages.
    Message,
    /// Also record a per-sender override so future mail follows.
    Sender,
}

/// The local Focused Inbox classifier's session state (M-03 / item 2.12).
/// Seeded from [`AccountConfig`] once in `run_account_session` and passed
/// through `connect_and_run`, so a reconnect keeps the current opt-in and
/// contact set rather than reverting to the values from process start.
#[derive(Debug, Clone, Default)]
struct LocalFocusSettings {
    enabled: bool,
    contacts: Vec<String>,
}

#[derive(Debug)]
pub enum AccountCommand {
    /// Select a mailbox and (re)fetch its envelopes.
    SyncMailbox(MailboxId),
    /// Fetch a message's body - the viewer's renderable text, not
    /// attachments. With a `BODYSTRUCTURE`-derived part structure in the
    /// message's summary this SELECTs `mailbox` on demand and downloads only
    /// the headers and text parts (`BODY.PEEK[HEADER]` + `BODY.PEEK[<part>]`);
    /// without one (server omitted it, or the summary predates this feature)
    /// it falls back to a whole-message `BODY.PEEK[]` fetch.
    FetchBody {
        mailbox: MailboxId,
        uid: Uid,
    },
    /// Fetch one attachment part's *decoded* bytes on demand - the other half
    /// of `FetchBody`, which deliberately never downloads attachments. `part`
    /// is the `BodyPart` (part number + transfer encoding) the viewer's
    /// reading pane already knows from the message's `BODYSTRUCTURE`; the
    /// session SELECTs `mailbox` on demand (same contract as `StoreFlags`),
    /// fetches `BODY.PEEK[<part.part_number>]`, decodes the wire bytes, stores
    /// them in the flat-file attachment cache, and answers with
    /// `AccountEvent::PartFetched`. A previously-fetched part is served from
    /// the cache with no network round trip.
    FetchAttachment {
        mailbox: MailboxId,
        uid: Uid,
        part: BodyPart,
    },
    /// Fetch a message's whole raw RFC 5322 bytes (`BODY.PEEK[]`, so `\Seen`
    /// is never set) for the .eml export/cache. Same contract as
    /// `FetchAttachment`: the session SELECTs `mailbox` on demand, serves a
    /// previously-fetched copy from the flat-file raw-message cache with no
    /// network round trip, stores freshly-fetched bytes back into it, and
    /// answers with `AccountEvent::RawMessageFetched` (or
    /// `RawMessageFetchFailed`).
    FetchRawMessage {
        mailbox: MailboxId,
        uid: Uid,
    },
    /// Force a folder-list + current-mailbox resync outside of IDLE's own cadence.
    Refresh,
    /// Queue a composed message in the account's local outbox (item 0.3)
    /// rather than sending inline. The session's loop drains due outbox rows,
    /// sends them over SMTP and best-effort `APPEND`s them to the Sent
    /// mailbox, emitting `OutboxQueued`/`OutboxSent`/`OutboxFailed`. A normal
    /// send is due immediately; a future `not_before` gives schedule send and
    /// undo send for free.
    /// Boxed: the message can be large (an iMIP reply carries a whole
    /// iCalendar document), and commands are passed one at a time through an
    /// mpsc channel - the heap indirection keeps the command enum compact.
    SendMessage {
        message: Box<ComposedMessage>,
        /// When the message may go out; `None` sends as soon as possible.
        /// A few seconds ahead is undo send (item 1.13), further out is
        /// schedule send (item 1.14).
        not_before: Option<chrono::DateTime<chrono::Utc>>,
        /// An opaque caller-chosen tag echoed back on `OutboxQueued` (and on
        /// `OutboxFailed` if queueing itself fails), so the UI can tie the
        /// outbox row to the send it started.
        client_token: Option<u64>,
    },
    /// Withdraws a queued outbox row before it goes out - undo send (item
    /// 1.13). Answered with `OutboxCancelled` when the row was still waiting,
    /// or `OutboxCancelFailed` when it has already been sent (or given up
    /// on). Commands are handled before the outbox drain runs, so a cancel
    /// queued ahead of the row's due time always wins.
    CancelOutbox {
        id: i64,
    },
    /// Moves a queued (or permanently failed) outbox row's due time to
    /// `not_before` with a fresh retry budget - the scheduled-messages
    /// dialog's "Send now" and "Retry" (item 1.14). Answered with a fresh
    /// `OutboxContents`.
    RescheduleOutbox {
        id: i64,
        not_before: chrono::DateTime<chrono::Utc>,
    },
    /// A hint that it's worth retrying the connection now rather than
    /// waiting out the current backoff delay - e.g. the app crate's
    /// `Gio.NetworkMonitor` reporting connectivity just came back. A no-op
    /// if the session is already connected (nothing to reconnect).
    Reconnect,
    /// Update the background body prefetch's behavior live (Config → Advanced
    /// → "Aggressive prefetch"). Applied on the next main-loop iteration:
    /// the batch interval reshapes the IDLE slice, the per-folder limit the
    /// next envelope pass, the batch size the next batch, and the refresh
    /// interval the next pass restart. Sent again by the app on every change
    /// and on every (re)connect, so a reconnect never leaves a stale policy
    /// in place.
    SetPrefetchPolicy(PrefetchPolicy),
    /// Moves a message from its current mailbox into the account's mailbox
    /// with the given special-use role (Trash for Delete, Archive for
    /// Archive, Junk for Report-as-junk) - via IMAP MOVE (RFC 6851) if the
    /// server advertises it, else COPY + STORE `\Deleted` + EXPUNGE. If no
    /// mailbox with that role exists, this fails with an `Error` event
    /// rather than silently permanent-deleting - there's no
    /// confirmation-dialog UI in this app yet, so no destructive fallback
    /// without one.
    MoveMessage {
        mailbox: MailboxId,
        uid: Uid,
        role: MailboxRole,
    },
    /// `MoveMessage` for a whole batch of messages in one mailbox at once -
    /// one `MOVE`/`COPY`+`STORE`+`EXPUNGE` over a joined UID set instead of
    /// one round trip per message, and one resync at the end instead of one
    /// per message. Cross-mailbox batches are the caller's job: send one of
    /// these per `(account, mailbox)` group.
    MoveMessages {
        mailbox: MailboxId,
        uids: Vec<Uid>,
        role: MailboxRole,
    },
    /// `MoveMessages` to an explicit target mailbox rather than by
    /// special-use role - the drag-to-folder path, where the drop target can
    /// be any folder (not just Trash/Archive/Junk). `target` is the
    /// destination `MailboxId`; same MOVE/COPY+EXPUNGE semantics and the
    /// same one-resync-on-success contract as `MoveMessages`.
    MoveMessagesTo {
        mailbox: MailboxId,
        uids: Vec<Uid>,
        target: MailboxId,
    },
    /// Undoes an earlier move (item 1.13): puts the messages that were
    /// `uids` in `moved_from` back there from `moved_to`. A move gives each
    /// message a new UID in its destination, so the session resolves them
    /// from what it recorded when it made the move - the server's `COPYUID`
    /// map (UIDPLUS), else a search of `moved_to` for the `Message-ID` the
    /// message had in the local cache. Answered with an `Error` if none of
    /// the messages can be found.
    RevertMove {
        moved_from: MailboxId,
        moved_to: MailboxId,
        uids: Vec<Uid>,
    },
    /// Copies `uids` from `mailbox` into `target` (the message context
    /// menu's Copy ▸, item 1.17): `UID COPY` over the joined UID set, the
    /// originals staying where they are. The session records where the
    /// copies landed - the `COPYUID` map (UIDPLUS), else the cached
    /// `Message-ID` plus the target's pre-copy `UIDNEXT` - so `RevertCopy`
    /// removes exactly them. A failure is answered with an `Error`.
    CopyMessagesTo {
        mailbox: MailboxId,
        uids: Vec<Uid>,
        target: MailboxId,
    },
    /// Undoes an earlier `CopyMessagesTo`: permanently removes from
    /// `copied_to` the copies made of `uids` in `copied_from` (`\Deleted` +
    /// expunge), found the way `RevertMove` finds moved messages. A
    /// `Message-ID` search only looks above the target's pre-copy `UIDNEXT`,
    /// so a message that was already there is never touched. Answered with
    /// an `Error` if none of the copies can be found.
    RevertCopy {
        copied_from: MailboxId,
        copied_to: MailboxId,
        uids: Vec<Uid>,
    },
    /// Permanently deletes every message in `mailbox` - the "empty Trash /
    /// Junk" quick action, so the UI only offers it for those roles. SELECTs
    /// the mailbox on demand, then `UID SEARCH ALL` + STORE `\Deleted` +
    /// EXPUNGE (same mechanics as `purge_by_message_id`, and the whole-mailbox
    /// `\Deleted` caveat of `move_uids_to_path` is exactly the intent here).
    /// Irreversible: no move-to-Trash fallback for this one.
    EmptyMailbox {
        mailbox: MailboxId,
    },
    /// The folder pane's "Mark all as read": `UID STORE 1:* +FLAGS (\Seen)`
    /// over the whole of `mailbox`, SELECTing it on demand.
    MarkMailboxRead {
        mailbox: MailboxId,
    },
    /// `CREATE`s (and `SUBSCRIBE`s) a folder called `name` - as typed, encoded
    /// to modified UTF-7 here - directly under `parent`, or at the top level
    /// (see `mailbox_name::top_level_prefix`) when `parent` is `None`. Answered
    /// with `MailboxCreated` and a re-list.
    CreateMailbox {
        parent: Option<MailboxId>,
        name: String,
    },
    /// `RENAME`s `mailbox` to `new_name` (as typed) under the same parent.
    /// Answered with `MailboxRenamed`; the folder's subtree moves with it.
    RenameMailbox {
        mailbox: MailboxId,
        new_name: String,
    },
    /// `RENAME`s `mailbox` (keeping its own name) to sit under `new_parent`,
    /// or at the top level when `None`. Answered with `MailboxRenamed`.
    MoveMailbox {
        mailbox: MailboxId,
        new_parent: Option<MailboxId>,
    },
    /// Deletes `mailbox` and its subfolders. Outside Trash it is moved under
    /// the account's Trash (a recoverable `RENAME`, answered with
    /// `MailboxRenamed { to_trash: true }`); a folder already inside Trash -
    /// or on an account with no Trash - is `DELETE`d permanently, deepest
    /// subfolder first, answered with `MailboxDeleted`.
    DeleteMailbox {
        mailbox: MailboxId,
    },
    /// Hides the message until `until` (IMAP has no native snooze). Where the
    /// account allows it the message moves to the server "Scheduled" folder
    /// carrying a `$Lookout-snooze-<unix>` keyword, so any Lookout install
    /// wakes it (item 1.15 / §4.2); otherwise `until` is recorded in the
    /// local cache and the message is filtered out of `MessagesUpdated`.
    /// Either way it comes back on time (the session caps its IDLE slice).
    SnoozeMessage {
        mailbox: MailboxId,
        uid: Uid,
        until: chrono::DateTime<chrono::Utc>,
    },
    /// `SnoozeMessage` for a whole batch of messages in one mailbox at once.
    SnoozeMessages {
        mailbox: MailboxId,
        uids: Vec<Uid>,
        until: chrono::DateTime<chrono::Utc>,
    },
    /// Undoes `SnoozeMessages` (item 1.13): `mailbox`/`uids` are where the
    /// messages were snoozed from. A server-side snooze (item 1.15) moves
    /// them back out of Scheduled without their wake keyword; a local one is
    /// just forgotten, so they show again right away.
    UnsnoozeMessages {
        mailbox: MailboxId,
        uids: Vec<Uid>,
    },
    /// Wakes `uids` waiting in the Scheduled folder `mailbox` right now
    /// (item 1.15, the reading pane's "Unsnooze"): their wake keyword and
    /// `\Seen` are removed and they move back to the Inbox.
    WakeSnoozed {
        mailbox: MailboxId,
        uids: Vec<Uid>,
    },
    /// Adds and/or removes IMAP system flags on one message (`STORE`), for
    /// the client-driven flag changes this app makes: marking a message read
    /// when it's opened (bodies are fetched with `BODY.PEEK`, so the server
    /// never sets `\Seen` on its own) and the toolbar's Flag/Unflag toggle.
    /// Unlike `FetchBody`, this doesn't require `mailbox` to be the
    /// currently-open folder - it SELECTs the message's own folder if
    /// needed, and the main loop re-selects the user's folder before the
    /// next IDLE.
    StoreFlags {
        mailbox: MailboxId,
        uid: Uid,
        add: Vec<SystemFlagBit>,
        remove: Vec<SystemFlagBit>,
    },
    /// `StoreFlags` for a whole batch of messages in one mailbox at once -
    /// one `STORE` per add/remove side over a joined UID set, and the cache
    /// patched (or a single resync issued) for the whole batch rather than
    /// once per message. Backs the toolbar's batch Flag/Unflag and Mark
    /// read/unread actions.
    StoreFlagsMany {
        mailbox: MailboxId,
        uids: Vec<Uid>,
        add: Vec<SystemFlagBit>,
        remove: Vec<SystemFlagBit>,
    },
    /// Adds and/or removes custom IMAP keywords (raw flag atoms, e.g.
    /// `$Lookout-tag-<key>` - see `lookout_core::tag_keyword`) on one
    /// message: the server side of color tags. Same `STORE .SILENT`
    /// mechanics and the same folder-handling contract as `StoreFlags` (it
    /// SELECTs the message's own folder when it isn't the open one, and the
    /// main loop re-selects the user's folder before the next IDLE).
    StoreKeywords {
        mailbox: MailboxId,
        uid: Uid,
        add: Vec<String>,
        remove: Vec<String>,
    },
    /// `StoreKeywords` for a whole batch of messages in one mailbox at once -
    /// one `STORE` per add/remove side over a joined UID set, and the cache
    /// patched (or a single resync issued) for the whole batch. Backs the
    /// drag-messages-onto-a-tag action.
    StoreKeywordsMany {
        mailbox: MailboxId,
        uids: Vec<Uid>,
        add: Vec<String>,
        remove: Vec<String>,
    },
    /// Marks `uids` as junk (`junk == true`) or not junk (`junk == false`) by
    /// setting the RFC 5788 `$Junk` / `$NotJunk` keyword - one `STORE` that
    /// adds one atom and removes the other, so they stay mutually exclusive
    /// and server-side spam filters learn from the user's decision (item 1.24
    /// / M-17). Same folder-handling contract as `StoreKeywords`. The move to
    /// the Junk (or back to the Inbox) folder is a separate `MoveMessages` the
    /// caller queues alongside this one.
    SetJunk {
        mailbox: MailboxId,
        uids: Vec<Uid>,
        junk: bool,
    },
    /// Sets the follow-up flag (item 1.16 / M-10) on `uids`, replacing
    /// whatever flag state they had; `FlagStatus::NotFlagged` clears it.
    /// Stored as `$Lookout-flagged` / `$Lookout-flag-due-<unix>` /
    /// `$Lookout-flag-done` keywords (§4.2) where the folder's
    /// `PERMANENTFLAGS` allow custom keywords, and in the cache's local
    /// `follow_up_flags` table otherwise (Exchange IMAP). Answered by
    /// `MessagesUpdated` and `FlaggedMessages`, or `FollowUpFailed`.
    SetFollowUp {
        mailbox: MailboxId,
        uids: Vec<Uid>,
        flag: lookout_core::FollowUpFlag,
    },
    /// Sets `uids`' importance (M-12). There is no IMAP way to change a
    /// message's importance header, so it is stored in the cache's local
    /// overlay and answered by `ImportanceSet` plus a list repaint; the app
    /// mirrors it to Graph on Microsoft 365.
    SetImportance {
        mailbox: MailboxId,
        uids: Vec<Uid>,
        importance: lookout_core::Importance,
    },
    /// Sets `uids`' Focused/Other classification (M-03). `scope` reclassifies
    /// just the named messages, or also records a per-sender override so
    /// future mail from their senders follows. Answered by `FocusedSet`.
    SetFocused {
        mailbox: MailboxId,
        uids: Vec<Uid>,
        classification: lookout_core::InferenceClassification,
        scope: FocusedScope,
    },
    /// Applies one incremental page of the `/me/messages/delta` feed (item
    /// 5.4): each named message's non-default Outlook properties, the graph
    /// ids of the tombstones (`removed_graph_ids`), and the fresh cursor.
    /// Answered by a repaint of the open mailbox and the flagged-mail list.
    ApplyRemoteMailProperties {
        properties: Vec<crate::cache::RemoteMailProperties>,
        removed_graph_ids: Vec<String>,
        delta_cursor: Option<String>,
        taken_at: chrono::DateTime<chrono::Utc>,
    },
    /// Replaces the local Focused/Other override rows with a Graph snapshot
    /// (M-03 / item 5.4), as `(sender, classification, Graph override id)`.
    /// Rows changed here after `taken_at` are kept.
    ApplyInferenceOverrides {
        overrides: Vec<(String, lookout_core::InferenceClassification, Option<String>)>,
        taken_at: chrono::DateTime<chrono::Utc>,
    },
    /// Drops a sender's local Focused/Other override row - "Stop moving"
    /// (M-03).
    ClearInferenceOverride {
        sender: String,
    },
    /// Enables or disables the local Focused Inbox classifier (M-03 / item
    /// 2.12), updates its known contacts, and optionally backfills the cached
    /// Inbox from the Sent folders already in the cache. Sent by the app on
    /// the Settings switch and whenever the contact set changes.
    ConfigureLocalFocus {
        enabled: bool,
        contacts: Vec<String>,
        backfill: bool,
    },
    /// Kick off background body prefetch for all mailboxes. The prefetch
    /// runs cooperatively in batches whenever the session is otherwise idle, fetching full
    /// message bodies and caching them on disk so subsequent message views
    /// are instant. Triggered automatically after the initial sync.
    PrefetchBodies,
    /// Best-effort draft autosave: build `msg` into a raw RFC 5322 message
    /// and `APPEND` it to the account's Drafts mailbox with `\Draft \Seen`
    /// flags. `msg.message_id` carries a stable per-compose-session id;
    /// `replace` says which previous copy to delete first (by `Message-ID`,
    /// or by an exact UID when a reopened draft is being saved for the first
    /// time), so repeated autosaves never accumulate duplicates. If
    /// the account has no Drafts mailbox yet, one is `CREATE`d. Failures are
    /// warning-level and silent in the UI (a draft is housekeeping, not a
    /// user action - same convention as the Sent `APPEND` after sending).
    SaveDraft {
        msg: Box<ComposedMessage>,
        replace: DraftReplace,
    },
    /// The IMAP `SEARCH` fallback for full-text search: translate the query's
    /// operators into `UID SEARCH` criteria (M-18, see
    /// [`SearchQuery::to_imap_criteria`]) against `mailbox` (SELECTing it on
    /// demand, like `StoreFlags`), fetch the matching messages' envelopes, and
    /// answer with an `AccountEvent::SearchResults` - always emitted, even for
    /// an empty match set, so the UI knows the live pass is complete. One round
    /// trip per folder, which is why the app only sends it for the mailbox the
    /// user is actually viewing; everything already synced is covered
    /// instantly by the local index (`Cache::search_query`).
    SearchMailbox {
        mailbox: MailboxId,
        query: String,
    },
    /// Best-effort counterpart of `SaveDraft`: permanently remove the draft
    /// stored under `message_id` from the Drafts mailbox - sent right before
    /// `SendMessage` when the message being sent was draft-autosaved, so the
    /// sent mail doesn't linger in Drafts too.
    DeleteDraft {
        message_id: String,
    },
    /// Upload `script` to the account's ManageSieve server as Lookout's own
    /// script and make it active (item 2.5, the Sieve rules backend). The
    /// script is compiled by the caller (`crate::sieve::rules_to_sieve`);
    /// `SieveScriptUpdated`/`SieveFailed` reports the outcome.
    PutSieveScript {
        script: String,
    },
    /// Ask the account's ManageSieve server which extensions it advertises
    /// (item 2.11). The automatic-replies settings page needs this before it
    /// can offer settings: the `vacation` extension backs the feature at all,
    /// and `date` + `relational` (RFC 5260 `currentdate`) back scheduling.
    /// Best effort - the answer reports `reachable: false` when the Sieve port
    /// can't be talked to, and nothing else happens (no toast: this is a
    /// question, not an action).
    FetchSieveCapabilities,
    Shutdown,
}

impl AccountCommand {
    /// Whether this is something the user just did to their mail and is
    /// waiting on - opening, moving, deleting, flagging, switching folders -
    /// as opposed to background work. User actions travel on the interactive
    /// channel ([`CommandSender`] routes them), which interrupts a running
    /// sync at its next round trip.
    ///
    /// Everything that touches a message or folder must be in the same class,
    /// because only commands on the same channel keep their order: a move and
    /// its undo, or opening a message and then deleting it. The match is
    /// exhaustive so a new command has to be classified.
    pub fn is_user_action(&self) -> bool {
        match self {
            Self::SyncMailbox(_)
            | Self::FetchBody { .. }
            | Self::FetchAttachment { .. }
            | Self::FetchRawMessage { .. }
            | Self::MoveMessage { .. }
            | Self::MoveMessages { .. }
            | Self::MoveMessagesTo { .. }
            | Self::RevertMove { .. }
            | Self::CopyMessagesTo { .. }
            | Self::RevertCopy { .. }
            | Self::EmptyMailbox { .. }
            | Self::MarkMailboxRead { .. }
            | Self::CreateMailbox { .. }
            | Self::RenameMailbox { .. }
            | Self::MoveMailbox { .. }
            | Self::DeleteMailbox { .. }
            | Self::SnoozeMessage { .. }
            | Self::SnoozeMessages { .. }
            | Self::UnsnoozeMessages { .. }
            | Self::WakeSnoozed { .. }
            | Self::StoreFlags { .. }
            | Self::StoreFlagsMany { .. }
            | Self::StoreKeywords { .. }
            | Self::StoreKeywordsMany { .. }
            | Self::SetJunk { .. }
            | Self::SetFollowUp { .. }
            | Self::SetImportance { .. }
            | Self::SetFocused { .. }
            | Self::ClearInferenceOverride { .. } => true,
            // The outbox and draft commands stay together on the background
            // channel: a cancel must not overtake the send it withdraws.
            Self::Refresh
            | Self::SendMessage { .. }
            | Self::CancelOutbox { .. }
            | Self::RescheduleOutbox { .. }
            | Self::SaveDraft { .. }
            | Self::DeleteDraft { .. }
            | Self::Reconnect
            | Self::SetPrefetchPolicy(_)
            | Self::ApplyRemoteMailProperties { .. }
            | Self::ApplyInferenceOverrides { .. }
            | Self::ConfigureLocalFocus { .. }
            | Self::PrefetchBodies
            | Self::SearchMailbox { .. }
            | Self::PutSieveScript { .. }
            | Self::FetchSieveCapabilities
            | Self::Shutdown => false,
        }
    }

    /// Whether this only reads content for display. Such a request is
    /// answered with a failure while offline rather than kept for later.
    fn is_fetch(&self) -> bool {
        matches!(
            self,
            Self::SyncMailbox(_) | Self::FetchBody { .. } | Self::FetchAttachment { .. } | Self::FetchRawMessage { .. }
        )
    }
}

/// The sending half of a mail session's two command channels. Each command
/// goes to the interactive or the background channel according to
/// [`AccountCommand::is_user_action`], so callers can't queue a user's action
/// behind background work by picking the wrong sender.
#[derive(Clone, Debug)]
pub struct CommandSender {
    background: async_channel::Sender<AccountCommand>,
    interactive: async_channel::Sender<AccountCommand>,
}

impl CommandSender {
    pub fn new(background: async_channel::Sender<AccountCommand>, interactive: async_channel::Sender<AccountCommand>) -> Self {
        Self { background, interactive }
    }

    fn channel_for(&self, command: &AccountCommand) -> &async_channel::Sender<AccountCommand> {
        if command.is_user_action() {
            &self.interactive
        } else {
            &self.background
        }
    }

    pub async fn send(&self, command: AccountCommand) -> std::result::Result<(), async_channel::SendError<AccountCommand>> {
        self.channel_for(&command).send(command).await
    }

    pub fn send_blocking(&self, command: AccountCommand) -> std::result::Result<(), async_channel::SendError<AccountCommand>> {
        self.channel_for(&command).send_blocking(command)
    }
}

#[derive(Debug)]
pub enum AccountEvent {
    ConnectionStateChanged(ConnectionState),
    FoldersUpdated(Vec<Mailbox>),
    MessagesUpdated {
        mailbox: MailboxId,
        messages: Vec<EmailSummary>,
    },
    /// The shared `sync_mailbox` has begun a full envelope re-fetch of
    /// `mailbox` - whatever triggered it: an explicit `SyncMailbox`/
    /// `Refresh` command, an IDLE push, or a background move/flag/keyword/
    /// snooze/send/draft-save/STATUS-drain resync of the mailbox on screen.
    /// Paired with `mailbox`'s next `MessagesUpdated` as this event's
    /// "finished" signal. A user action can interrupt the sync, in which case
    /// it resumes (and emits this again) once the action is done, or ends in
    /// `MailboxSyncAbandoned`. Not emitted by the
    /// `SyncMailbox` handler's cache-hit shortcut (`emit_cached_messages`),
    /// which answers from the cache without ever calling `sync_mailbox` - no
    /// real round trip happens there.
    MailboxSyncStarted {
        mailbox: MailboxId,
    },
    /// An interrupted sync of `mailbox` won't be resumed on its own, because
    /// the user is no longer looking at that folder. No `MessagesUpdated`
    /// will answer the outstanding sync; opening the folder again syncs it.
    MailboxSyncAbandoned {
        mailbox: MailboxId,
    },
    /// The background body prefetch (see `PrefetchState`) has just SELECTed
    /// `mailbox` and begun warming its bodies. Distinct from
    /// `MessagesUpdated` - a prefetch pass never re-syncs or repaints a
    /// mailbox's envelope list, it only fills the body cache - so the UI's
    /// only use for this is a "background activity" indicator (the
    /// folder-pane spinner) rather than anything that touches the message
    /// list.
    PrefetchStarted {
        mailbox: MailboxId,
    },
    /// `mailbox`'s prefetch pass is done - either every wanted body was
    /// fetched, or the batch fetch failed and there was nothing left to
    /// retry this pass. Always paired with an earlier `PrefetchStarted` for
    /// the same mailbox; never emitted for a mailbox prefetch skipped
    /// outright (deleted since the folder list was built), since that
    /// mailbox never got a `PrefetchStarted` either.
    PrefetchFinished {
        mailbox: MailboxId,
    },
    /// A subset of a `MessagesUpdated` sync: just the messages that are both
    /// genuinely new (their UID is above every UID cached before this sync)
    /// and still unread, for a desktop "new mail" notification. Never emitted on a
    /// mailbox's first-ever sync (nothing cached yet to compare against) -
    /// see `new_unread_for_notification` - so connecting an account doesn't
    /// notify once per message already sitting in the inbox.
    NewMessages {
        mailbox: MailboxId,
        messages: Vec<EmailSummary>,
    },
    /// Every genuinely new arrival this sync, read or unread, for the rules
    /// engine (item 2.5 / M-14). Unlike `NewMessages` - the unread-only
    /// desktop-notification subset - this carries the whole new-arrival set so
    /// a rule can match read mail too. Emitted only when the mailbox already
    /// had a cache baseline (never on a first sync or after a UIDVALIDITY
    /// change), so connecting an account doesn't replay its whole history
    /// through the rules. The app applies rules only to arriving Inbox mail
    /// (Outlook's scope); `mailbox` is carried so it can check the folder.
    NewMailArrived {
        mailbox: MailboxId,
        messages: Vec<EmailSummary>,
    },
    /// A subset of a `MessagesUpdated` sync: just the up-to-`PREVIEW_FETCH_LIMIT`
    /// list-row snippets `fetch_previews` fetched this round, keyed by uid.
    /// Replaces a second whole-mailbox `MessagesUpdated` that changed nothing
    /// but `preview` on these messages - the UI patches just these rows in
    /// place instead of re-diffing/repainting the entire mailbox.
    PreviewsFetched {
        mailbox: MailboxId,
        previews: HashMap<Uid, String>,
        /// `@mentions` verdicts (M-25) for the uids whose fetched body
        /// mentions one of the user's identities - only the `true` entries, so
        /// a uid absent from the map keeps its cached (default `false`) value.
        mentions: HashMap<Uid, bool>,
    },
    BodyFetched {
        mailbox: MailboxId,
        uid: Uid,
        body: EmailBody,
    },
    /// The answer to an `AccountCommand::FetchAttachment`: `bytes` are the
    /// part's transfer-decoded content bytes, `part` echoes the request (so
    /// the UI can match it to the strip row it came from and name the saved
    /// file from `BodyPart::filename`). Emitted on both the cache-hit and the
    /// live-fetch path, mirroring `BodyFetched`.
    PartFetched {
        mailbox: MailboxId,
        uid: Uid,
        part: BodyPart,
        bytes: Vec<u8>,
    },
    /// The answer to an `AccountCommand::FetchAttachment` when the part's
    /// bytes couldn't be produced: the server didn't return the section, or
    /// the fetch failed. Unlike a connection failure (which is the session's
    /// problem to recover from), this is a per-request outcome - the UI uses
    /// it to restore the Save button and tell the user, instead of leaving it
    /// stuck on "Fetching…" forever.
    PartFetchFailed {
        mailbox: MailboxId,
        uid: Uid,
        part_number: String,
        message: String,
    },
    /// The answer to an `AccountCommand::FetchRawMessage`: `bytes` are the
    /// whole raw RFC 5322 message exactly as `BODY.PEEK[]` returned it - a
    /// valid `.eml` file, unmodified. Emitted on both the cache-hit and the
    /// live-fetch path, mirroring `PartFetched`.
    RawMessageFetched {
        mailbox: MailboxId,
        uid: Uid,
        bytes: Vec<u8>,
    },
    /// The answer to an `AccountCommand::FetchRawMessage` when the raw message
    /// couldn't be produced: the server didn't return it (it may have been
    /// expunged) or the fetch failed. Mirrors `PartFetchFailed`, so the UI
    /// restores the export action and tells the user rather than leaving it
    /// stuck on "Exporting…".
    RawMessageFetchFailed {
        mailbox: MailboxId,
        uid: Uid,
        message: String,
    },
    /// A composed message was persisted to the account's local outbox (item
    /// 0.3). It goes out when its `not_before` time arrives - immediately for
    /// an ordinary send, later for schedule send/undo send. `id` is the outbox
    /// row, quoted again by the matching `OutboxSent`/`OutboxFailed`.
    OutboxQueued {
        id: i64,
        /// The `SendMessage`'s `client_token`, echoed back.
        client_token: Option<u64>,
        /// When the row is due to go out.
        not_before: chrono::DateTime<chrono::Utc>,
    },
    /// An outbox row was delivered: SMTP accepted it and it was archived to
    /// Sent. Replaces the old synchronous-send `SendCompleted`, so the UI can
    /// retract the "Sending…" toast exactly as before.
    OutboxSent {
        id: i64,
    },
    /// An outbox row couldn't be delivered and its retries are exhausted (or
    /// the failure couldn't be recorded), so it's left for the user to act on
    /// (item 1.14). Intermediate retries stay silent - the "Sending…" toast
    /// stays up - so a blip that recovers doesn't cry wolf. Kept distinct from
    /// the generic `Error` below so the UI can retract that toast for this
    /// specific message.
    OutboxFailed {
        id: i64,
        /// The `SendMessage`'s `client_token` when the failure was queueing
        /// it in the first place (`id` is then 0); `None` for a delivery
        /// failure, which is identified by `id`.
        client_token: Option<u64>,
        message: String,
    },
    /// A `CancelOutbox` withdrew the row before it went out. `message` is
    /// the withdrawn payload (`None` only if it couldn't be decoded), so the
    /// UI can reopen a send it holds no copy of - one scheduled in an earlier
    /// run, or withdrawn from the scheduled-messages dialog (item 1.14).
    OutboxCancelled {
        id: i64,
        message: Option<Box<OutboxMessage>>,
    },
    /// Everything in the account's local outbox: scheduled sends, messages
    /// waiting to go out, and ones that permanently failed (item 1.14).
    /// Emitted once at session start - before connecting, so it works
    /// offline - and again after every outbox change.
    OutboxContents {
        items: Vec<OutboxItem>,
    },
    /// A `CancelOutbox` came too late: the row was already sent (or had
    /// permanently failed), so nothing was withdrawn.
    OutboxCancelFailed {
        id: i64,
    },
    /// A `MoveMessage`/`MoveMessages`/`MoveMessagesTo` request failed. Kept
    /// distinct from `Error` below, mirroring `SendFailed`, so the UI can
    /// restore exactly the rows it optimistically removed from the message
    /// list on send, without also swallowing unrelated errors.
    MoveFailed {
        mailbox: MailboxId,
        uids: Vec<Uid>,
        role: MailboxRole,
        message: String,
    },
    /// A `StoreFlags`/`StoreFlagsMany` request failed. Kept distinct from
    /// `Error` below, mirroring `MoveFailed`, so the UI can restore exactly
    /// the summaries it optimistically flag-patched (if any - harmless
    /// no-op otherwise), without also swallowing unrelated errors.
    StoreFlagsFailed {
        mailbox: MailboxId,
        uids: Vec<Uid>,
        message: String,
    },
    /// A `SaveDraft` request landed server-side; `message_id` is the draft's
    /// stable `Message-ID`, so only the compose session that owns that id
    /// acts on it.
    DraftSaved {
        message_id: String,
    },
    /// A `SaveDraft` couldn't reach the server - specifically, the account is
    /// working offline (M-40), where there is no local draft store. The
    /// composer keeps the text it holds and shows why it wasn't saved; the
    /// queued send is unaffected (the outbox payload is independent of the
    /// Drafts copy).
    DraftSaveFailed {
        message_id: String,
        message: String,
    },
    MessageMoved {
        role: MailboxRole,
    },
    MessageSnoozed,
    /// A `SetFollowUp` couldn't be stored anywhere; the UI restores the flag
    /// state it optimistically showed for `uids`.
    FollowUpFailed {
        mailbox: MailboxId,
        uids: Vec<Uid>,
        message: String,
    },
    /// A `SetFollowUp` was stored (on the server or locally): `message_ids`
    /// are the affected messages' `Message-ID`s, so the UI can mirror the
    /// change to Outlook through Graph on Microsoft 365 (item 1.16) whatever
    /// sent it - an action or its undo.
    FollowUpSet {
        message_ids: Vec<String>,
        flag: lookout_core::FollowUpFlag,
    },
    /// A category (tag) change was stored (item 5.4 / M-09), on the server or
    /// in the local overlay: each affected message's `Message-ID` paired with
    /// its resulting Lookout category *keys*, so the UI can replace that
    /// message's Outlook categories through Graph whatever sent it - a toggle,
    /// a drag-drop, or its undo.
    CategoriesChanged {
        updates: Vec<(String, Vec<String>)>,
    },
    /// A `SetImportance` was stored (M-12): the affected messages' `Message-ID`s
    /// and the new importance, for the app to mirror to Graph.
    ImportanceSet {
        message_ids: Vec<String>,
        importance: lookout_core::Importance,
    },
    /// A `SetFocused` was stored (M-03): the affected messages' `Message-ID`s,
    /// the new classification, and - for a `FocusedScope::Sender` change - the
    /// sender whose override the app should create ("Always move…").
    FocusedSet {
        message_ids: Vec<String>,
        classification: lookout_core::InferenceClassification,
        sender: Option<lookout_core::EmailAddress>,
    },
    /// Every cached message on the account carrying a follow-up flag, open
    /// or complete (item 1.16) - the Tasks view's "Flagged email". Emitted
    /// at session start (before connecting) and after each sync or flag
    /// change.
    FlaggedMessages {
        messages: Vec<EmailSummary>,
    },
    /// The answer to an `AccountCommand::EmptyMailbox`: every message the
    /// search snapshot saw is gone from the server (mail delivered after that
    /// snapshot survives). `role` is the emptied mailbox's role (Trash/Junk),
    /// so the UI can name the confirmation toast.
    MailboxExpunged {
        role: MailboxRole,
    },
    /// The answer to an `AccountCommand::CreateMailbox`: `mailbox` now exists
    /// (the re-list that follows brings it into `FoldersUpdated`).
    MailboxCreated {
        mailbox: MailboxId,
    },
    /// The folder `from` - and every folder beneath it, by the same path
    /// prefix - now lives at `to`, after a rename, a move, or a delete that
    /// moved it under Trash (`to_trash`). Anything the UI keys by mailbox id
    /// (favourites, folder colours, expansion state, the open folder) is
    /// re-keyed with `mailbox_name::rekey_mailbox_id`.
    MailboxRenamed {
        from: MailboxId,
        to: MailboxId,
        delimiter: char,
        to_trash: bool,
    },
    /// The folder `mailbox` and everything beneath it were permanently
    /// deleted.
    MailboxDeleted {
        mailbox: MailboxId,
        delimiter: char,
    },
    /// The answer to an `AccountCommand::SearchMailbox`: the envelopes of
    /// every message in `mailbox` whose headers/body matched `query` per the
    /// server's `UID SEARCH`. Emitted even when `messages` is empty, so the
    /// UI can tell "searched, nothing found" apart from "still searching".
    SearchResults {
        mailbox: MailboxId,
        query: String,
        messages: Vec<EmailSummary>,
    },
    /// Whether this account's server advertises ManageSieve (item 2.5). Emitted
    /// once at each login, so the rules UI can offer or hide the Sieve backend.
    SieveAdvertised(bool),
    /// The answer to `AccountCommand::PutSieveScript`: the script is uploaded
    /// and active.
    SieveScriptUpdated,
    /// `PutSieveScript` failed (no ManageSieve server, a bad script, or an
    /// authentication the Sieve port wouldn't accept).
    SieveFailed {
        message: String,
    },
    /// The answer to `AccountCommand::FetchSieveCapabilities` (item 2.11):
    /// whether the ManageSieve server was reachable at all, and which RFC 5230
    /// `vacation` extensions it advertises. `vacation` gates the Sieve backend
    /// for automatic replies; `date` + `relational` gate scheduled replies. A
    /// false `reachable` leaves the other flags meaninglessly false.
    SieveCapabilities {
        reachable: bool,
        vacation: bool,
        date: bool,
        relational: bool,
    },
    Error(String),
}

/// Fetches a fresh credential immediately before each (re)connect attempt or
/// SMTP send. `lookout-mail` never caches credentials itself; the app crate
/// implements this trait against `lookout-goa`, keeping this crate free of
/// D-Bus concerns and independently testable (see the `imap_integration` test).
#[async_trait::async_trait]
pub trait CredentialProvider: Send + Sync {
    async fn imap_credential(&self) -> std::result::Result<Credential, String>;
    async fn smtp_credential(&self) -> std::result::Result<Credential, String>;

    /// Drops a cached access token after the server rejected it
    /// (`AUTHENTICATE`/`AUTH` failed). The next credential fetch then refreshes
    /// instead of replaying the same stale token through the reconnect
    /// backoff. Defaulted to a no-op for password and GOA providers.
    async fn invalidate_credential(&self) {}
}

/// The session's optional on-disk cache, shared with the blocking thread pool.
/// `Cache` is already `Sync` (its connection is `Mutex`-guarded - see
/// `cache.rs`), so a plain `Arc` makes it shareable: every cache touch runs on
/// the blocking pool via `cache_op`, keeping SQLite reads/writes, JSON
/// parse/serialize, and FTS index work off the session's async worker - the
/// same worker every account's session runs on, where a multi-second
/// whole-folder write would stall this account's actor and hold the worker
/// against every other account's session too.
type CacheHandle = std::sync::Arc<Option<crate::cache::Cache>>;

/// The account's `@mentions` detection context (M-25), installed on the cache
/// by `run_account_session`, or an empty matcher (matching nothing) when the
/// session runs without a cache.
fn mention_matcher(cache: &CacheHandle) -> lookout_core::MentionMatcher {
    match cache.as_ref() {
        Some(cache) => cache.mention_matcher(),
        None => lookout_core::MentionMatcher::default(),
    }
}

/// Loads the cached summaries for `uids` (empty when uncached or cacheless) -
/// what the item-5.4 property writes key on and report by `Message-ID`.
async fn load_summaries_for(cache: &CacheHandle, mailbox: &MailboxId, uids: &[Uid]) -> Vec<EmailSummary> {
    cache_op(cache, {
        let mailbox = mailbox.clone();
        let uids = uids.to_vec();
        move |c| c.load_summaries(&mailbox, &uids)
    })
    .await
    .and_then(|result| result.ok())
    .map(|found| found.into_values().collect())
    .unwrap_or_default()
}

/// The Lookout category keys among a list of `$Lookout-tag-<key>` atoms.
fn tag_keys(atoms: &[String]) -> Vec<String> {
    atoms.iter().filter_map(|atom| lookout_core::tag_key_from_keyword(atom).map(str::to_string)).collect()
}

/// Reports a stored category change (item 5.4) so the app can mirror it to
/// Graph on Microsoft 365: each message's resulting category *keys*, computed
/// from its current (pre-change) keywords adjusted by the delta.
async fn emit_categories_changed(events: &async_channel::Sender<AccountEvent>, summaries: &[EmailSummary], add: &[String], remove: &[String]) {
    let add_keys = tag_keys(add);
    let remove_keys = tag_keys(remove);
    let mut updates: Vec<(String, Vec<String>)> = Vec::new();
    for summary in summaries {
        let Some(message_id) = summary.message_id.clone() else {
            continue;
        };
        let mut keys: std::collections::BTreeSet<&str> = summary.keywords.iter().filter_map(|keyword| lookout_core::tag_key_from_keyword(keyword)).collect();
        for key in &add_keys {
            keys.insert(key.as_str());
        }
        for key in &remove_keys {
            keys.remove(key.as_str());
        }
        updates.push((message_id, keys.into_iter().map(str::to_string).collect()));
    }
    if updates.is_empty() {
        return;
    }
    let _ = events.send(AccountEvent::CategoriesChanged { updates }).await;
}

/// One row of the local outbox as the UI lists it (item 1.14): the payload's
/// display fields, without the raw message bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxItem {
    pub id: i64,
    /// When the row is (next) due to go out.
    pub not_before: chrono::DateTime<chrono::Utc>,
    /// Every retry failed; the row waits for the user to retry or edit it.
    pub failed: bool,
    pub attempts: u32,
    pub subject: String,
    /// The visible recipients (To and Cc): the SMTP envelope minus Bcc.
    pub recipients: Vec<String>,
    /// The bare `Message-ID` of the Drafts copy the send replaces, if any.
    pub draft_message_id: Option<String>,
}

/// The UI's view of the outbox rows, oldest due first. Rows whose payload
/// doesn't decode are skipped - the drain drops them when they come due.
///
/// Public so the Graph mail session (MAIL_GRAPH_OVERVIEW.md item 5.7.5), which
/// drives the same local outbox over `sendMail`, reports `OutboxContents` in
/// exactly the shape the app already renders.
pub fn outbox_items(entries: Vec<crate::cache::OutboxEntry>) -> Vec<OutboxItem> {
    let mut items: Vec<OutboxItem> = entries
        .into_iter()
        .filter_map(|entry| {
            let message = serde_json::from_slice::<OutboxMessage>(&entry.payload).ok()?;
            let bcc: HashSet<String> = message.bcc.iter().map(|b| bare_address(b).to_ascii_lowercase()).collect();
            Some(OutboxItem {
                id: entry.id,
                not_before: entry.not_before,
                failed: entry.state == crate::cache::OutboxState::Failed,
                attempts: entry.attempts,
                subject: message.subject,
                recipients: message.recipients.into_iter().filter(|r| !bcc.contains(&bare_address(r).to_ascii_lowercase())).collect(),
                draft_message_id: message.draft_message_id,
            })
        })
        .collect();
    items.sort_by_key(|item| (item.not_before, item.id));
    items
}

/// The address inside a `Name <address>` token, or the token itself.
fn bare_address(token: &str) -> &str {
    match (token.rfind('<'), token.rfind('>')) {
        (Some(start), Some(end)) if start < end => token[start + 1..end].trim(),
        _ => token.trim(),
    }
}

/// Emits every cached follow-up-flagged message as `FlaggedMessages` (item
/// 1.16).
async fn emit_flagged_messages(cache: &CacheHandle, events: &async_channel::Sender<AccountEvent>) {
    if let Some(Ok(messages)) = cache_op(cache, |c| c.flagged_messages()).await {
        let _ = events.send(AccountEvent::FlaggedMessages { messages }).await;
    }
}

/// Emits the outbox's current contents as `OutboxContents` (item 1.14).
async fn emit_outbox_contents(cache: &CacheHandle, events: &async_channel::Sender<AccountEvent>) {
    if let Some(Ok(entries)) = cache_op(cache, |c| c.all_outbox()).await {
        let _ = events.send(AccountEvent::OutboxContents { items: outbox_items(entries) }).await;
    }
}

/// Persists one composed message into the local outbox - the cache-only half
/// of `AccountCommand::SendMessage`, shared by the connected loop and the
/// offline pump so the two can never drift. Returns the row's due time when
/// it was queued, so the caller can wake for it.
async fn queue_outbox_message(
    cache: &CacheHandle,
    events: &async_channel::Sender<AccountEvent>,
    account_id: &AccountId,
    message: &ComposedMessage,
    not_before: Option<chrono::DateTime<chrono::Utc>>,
    client_token: Option<u64>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let queue_failed = |message: String| AccountEvent::OutboxFailed { id: 0, client_token, message };
    let payload = match serde_json::to_vec(&OutboxMessage::from_composed(message)) {
        Ok(payload) => payload,
        Err(e) => {
            tracing::warn!("couldn't serialize outgoing message: {e}");
            let _ = events.send(queue_failed(format!("Couldn't queue message: {e}"))).await;
            return None;
        }
    };
    let due = not_before.unwrap_or_else(chrono::Utc::now);
    let queued = cache_op(cache, {
        let account_id = account_id.clone();
        move |c| c.enqueue_outbox(&account_id, due, &payload)
    })
    .await;
    match queued {
        Some(Ok(id)) => {
            let _ = events
                .send(AccountEvent::OutboxQueued {
                    id,
                    client_token,
                    not_before: due,
                })
                .await;
            emit_outbox_contents(cache, events).await;
            Some(due)
        }
        Some(Err(e)) => {
            tracing::warn!("couldn't queue outgoing message: {e}");
            let _ = events.send(queue_failed(format!("Couldn't queue message: {e}"))).await;
            None
        }
        None => {
            tracing::warn!("no cache open; dropping outgoing message");
            let _ = events.send(queue_failed("Couldn't queue message: no local cache".to_string())).await;
            None
        }
    }
}

/// Withdraws a waiting outbox row - the cache-only half of
/// `AccountCommand::CancelOutbox`, shared by the connected loop and the
/// offline pump.
async fn cancel_outbox_row(cache: &CacheHandle, events: &async_channel::Sender<AccountEvent>, id: i64) {
    let withdrawn = cache_op(cache, move |c| c.cancel_outbox(id)).await.and_then(|r| r.ok()).flatten();
    let event = match withdrawn {
        Some(entry) => AccountEvent::OutboxCancelled {
            id,
            message: serde_json::from_slice::<OutboxMessage>(&entry.payload).ok().map(Box::new),
        },
        None => AccountEvent::OutboxCancelFailed { id },
    };
    let _ = events.send(event).await;
    emit_outbox_contents(cache, events).await;
}

/// Moves a queued row's due time - the cache-only half of
/// `AccountCommand::RescheduleOutbox`, shared by the connected loop and the
/// offline pump.
async fn reschedule_outbox_row(cache: &CacheHandle, events: &async_channel::Sender<AccountEvent>, id: i64, not_before: chrono::DateTime<chrono::Utc>) {
    if let Some(Err(e)) = cache_op(cache, move |c| c.reschedule_outbox(id, not_before)).await {
        tracing::warn!(id, "couldn't reschedule outbox row: {e}");
    }
    emit_outbox_contents(cache, events).await;
}

/// Runs `op` against the on-disk cache on the blocking thread pool, returning
/// `None` when no cache is open (or the task was cancelled) and `Some(result)`
/// otherwise. Every cache call in the session goes through here so no SQLite
/// or JSON work ever executes on the async worker; `op` must own all its
/// inputs (it is `'static`, so callers clone arguments the closure needs).
async fn cache_op<T, F>(cache: &CacheHandle, op: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce(&crate::cache::Cache) -> T + Send + 'static,
{
    let cache = cache.clone();
    tokio::task::spawn_blocking(move || (*cache).as_ref().map(op)).await.ok().flatten()
}

/// True when neither the background command queue, the interactive one, nor
/// a pending push from the dedicated IDLE connection (see
/// `run_idle_supervisor`) holds anything, so background work (a STATUS
/// drain, a prefetch batch) may take another round trip. Background work
/// checks this before every round trip (a running `sync_mailbox` yields to the
/// interactive channel only): a user command - or a real
/// server-observed change reported by the IDLE connection - arriving
/// mid-flight still has to wait out the one round trip already in hand (the
/// connection is one-command-at-a-time, so an in-flight command can't be
/// interrupted), but never more than that.
fn no_work_pending(
    commands: &async_channel::Receiver<AccountCommand>,
    interactive_commands: &async_channel::Receiver<AccountCommand>,
    idle_notify: &async_channel::Receiver<MailboxId>,
) -> bool {
    commands.is_empty() && interactive_commands.is_empty() && idle_notify.is_empty()
}

/// How a `sync_mailbox` call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncOutcome {
    Complete,
    /// A user action arrived and the sync stopped early to let it through.
    /// The mailbox is in `SyncState::dirty` and what the sync had learned is
    /// in `SyncState::interrupted`, ready for the next call to pick up.
    Interrupted,
}

/// What an interrupted `sync_mailbox` leaves for the call that resumes it.
/// Deliberately not written to the message cache: the cache is the baseline
/// that decides which messages are new, so half a sync stored there would
/// skip notifications and rules for some messages and replay them for others.
#[derive(Debug)]
struct InterruptedSync {
    /// The sync wasn't a `CHANGEDSINCE` delta, so the resumed one mustn't be
    /// either: the baseline modseq may already be past changes to messages
    /// that only a full flag fetch would report.
    full: bool,
    /// The modseq a delta started from. The folder list's copy can move on
    /// before the sync resumes (a STATUS after the interrupting action), and
    /// a delta from there would miss what this one hadn't finished applying.
    baseline: Option<u64>,
    uidvalidity: UidValidity,
    /// Envelopes fetched so far for messages the cache doesn't have.
    envelopes: HashMap<Uid, EmailSummary>,
    /// Synced messages whose bodies were still to be fetched ahead.
    bodies: Vec<Uid>,
}

/// Which mailboxes still need a sync, for one connection.
#[derive(Debug, Default)]
struct SyncState {
    /// Mailboxes whose message cache is known to be behind the server - see
    /// where `connect_and_run` creates this.
    dirty: HashSet<MailboxId>,
    interrupted: HashMap<MailboxId, InterruptedSync>,
}

impl SyncState {
    fn interrupt(&mut self, mailbox: &MailboxId, progress: InterruptedSync) -> SyncOutcome {
        tracing::debug!(%mailbox, full = progress.full, fetched = progress.envelopes.len(), "mailbox sync interrupted by a user action");
        self.dirty.insert(mailbox.clone());
        self.interrupted.insert(mailbox.clone(), progress);
        SyncOutcome::Interrupted
    }
}

/// Splits the sequence numbers `first..=exists` into `FETCH` ranges of at most
/// `size` messages, so a user action can get in between them. The last range
/// is open-ended to include anything that has arrived since the `SELECT`.
/// Sequence numbers stay valid from one range to the next because a server
/// may not report an expunge while answering a `FETCH` (RFC 3501 §7.4.1).
fn sequence_ranges(first: u32, exists: u32, size: u32) -> Vec<String> {
    let mut ranges = Vec::new();
    let mut from = first.max(1);
    while exists.saturating_sub(from) >= size {
        ranges.push(format!("{from}:{}", from + size - 1));
        from += size;
    }
    ranges.push(format!("{from}:*"));
    ranges
}

/// What to do with a mailbox the dedicated IDLE connection just reported as
/// changed. Mirrors the STATUS drain's own on-screen/off-screen split
/// (`relist_folders`'s caller and the STATUS drain in `connect_and_run`): the
/// mailbox the user is actually looking at is resynced immediately, while any
/// other mailbox is just flagged so a later switch to it doesn't serve a
/// stale cache.
#[derive(Debug, PartialEq, Eq)]
enum PushOutcome {
    ResyncNow,
    MarkDirty,
}

fn idle_push_outcome(pushed: &MailboxId, current: &MailboxId) -> PushOutcome {
    if pushed == current {
        PushOutcome::ResyncNow
    } else {
        PushOutcome::MarkDirty
    }
}

/// How many syncs in a row the main loop will run purely because the
/// session's unsolicited-response channel reported a change (see
/// `take_mailbox_change`) before it enters IDLE regardless. A server that
/// re-announces `EXISTS` after every command would otherwise keep the session
/// resyncing forever instead of ever reaching the IDLE wait.
const MAX_CHANGE_RESYNCS: u8 = 3;

/// Whether an unsolicited response says the *selected* mailbox's membership
/// moved: a new message (`EXISTS`/`RECENT`) or an expunge (`EXPUNGE`, or a
/// QRESYNC `VANISHED`, which async-imap files under `Other`). A `STATUS` is
/// about a named mailbox, not the selected one, and is ignored.
fn is_mailbox_change(resp: &async_imap::types::UnsolicitedResponse) -> bool {
    use async_imap::types::UnsolicitedResponse as U;
    match resp {
        U::Exists(_) | U::Expunge(_) | U::Recent(_) => true,
        U::Other(data) => is_change_response(data.parsed()),
        U::Status { .. } => false,
    }
}

/// The `Other` half of [`is_mailbox_change`], split out so it can be tested
/// against a hand-built `Response` (async-imap's `ResponseData` wrapper isn't
/// constructible outside that crate).
fn is_change_response(resp: &Response) -> bool {
    matches!(resp, Response::Vanished { .. })
}

/// Drains everything queued on a session's unsolicited-response channel and
/// returns whether any of it reported a change to the selected mailbox (see
/// [`is_mailbox_change`]).
///
/// async-imap routes every untagged response that isn't part of the reply
/// being parsed - an `EXISTS` the server sends at the end of a `FETCH`, or
/// while `IDLE` is starting up or being torn down with `DONE` - into this
/// channel rather than surfacing it. The server considers such a change
/// *delivered*, so it is never reported again: the next IDLE stays silent
/// and the new message stays invisible until something unrelated triggers a
/// sync. Checking the channel at the points a change can slip through is what
/// closes that gap. Always drains the whole channel - it's bounded and
/// silently drops on overflow, so leaving it full would lose later signals.
fn take_mailbox_change(rx: &async_channel::Receiver<async_imap::types::UnsolicitedResponse>) -> bool {
    let mut changed = false;
    while let Ok(resp) = rx.try_recv() {
        changed |= is_mailbox_change(&resp);
    }
    changed
}

/// Runs one account's IMAP connection lifecycle on the calling task (spawn
/// this onto the shared tokio worker thread - see the crate docs). Reconnects
/// with backoff on any connection error; re-fetches credentials from
/// `credentials` on every attempt rather than reusing a possibly-expired one.
///
/// `commands` is the *background* queue and `interactive_commands` the
/// *interactive* one; see [`connect_and_run`] for how the session prioritizes
/// the latter. The app sends through a [`CommandSender`], which puts the
/// user's own actions (opening, moving, deleting, flagging a message) on the
/// interactive one: they are never queued behind background work, and they
/// interrupt a sync that is already running.
///
/// `offline_rx` is the app-wide Work Offline signal (M-40). While it reads
/// `true` the session parks without connecting: cached folders, messages and
/// the outbox were already painted, and only the cache-only outbox commands
/// (queue, cancel, reschedule) are answered. Keep the sender alive for the
/// session's lifetime; a dropped sender makes `changed()` return `Err`.
pub async fn run_account_session(
    config: AccountConfig,
    credentials: std::sync::Arc<dyn CredentialProvider>,
    commands: async_channel::Receiver<AccountCommand>,
    interactive_commands: async_channel::Receiver<AccountCommand>,
    events: async_channel::Sender<AccountEvent>,
    mut offline_rx: tokio::sync::watch::Receiver<bool>,
) {
    // Opening runs the file open, pragmas, DDL and migrations, so it goes to
    // the blocking pool like every other cache call (`cache_op`).
    let open_id = config.account_id.clone();
    let cache: CacheHandle = std::sync::Arc::new(match tokio::task::spawn_blocking(move || crate::cache::Cache::open(&open_id)).await {
        Ok(Ok(cache)) => Some(cache),
        Ok(Err(e)) => {
            tracing::warn!("couldn't open local cache, continuing without it: {e}");
            None
        }
        Err(e) => {
            tracing::warn!("the local cache open task failed, continuing without it: {e}");
            None
        }
    });

    // The `@mentions` detection context (M-25): the account's own addresses
    // and names, compiled once. Hung off the cache handle so every body-parsing
    // path (the preview pass, the new-message fetch, on-demand bodies) can read
    // it without threading a matcher through `sync_mailbox`'s many call sites.
    if let Some(c) = cache.as_ref() {
        c.set_mention_matcher(lookout_core::MentionMatcher::new(&config.mention_addresses, &config.mention_names));
    }

    // Seed the local Focused Inbox classifier's Sent-recipient set from the
    // cache before the first sync (M-03 / item 2.12). A setting that was
    // already on at launch doesn't send a `ConfigureLocalFocus` command, and
    // the first Sent sync may see everything as already cached - so without
    // this, known correspondents from previous sessions would be missing
    // exactly when the first Inbox sync classifies. A later enable goes
    // through the command's own backfill instead.
    if config.local_focus_enabled {
        let account_id = config.account_id.clone();
        if let Some(Ok(mailboxes)) = cache_op(&cache, move |c| c.load_mailboxes(&account_id)).await {
            let sent_mailboxes: Vec<MailboxId> = mailboxes
                .into_iter()
                .filter(|mailbox| mailbox.role == MailboxRole::Sent)
                .map(|mailbox| mailbox.id)
                .collect();
            if !sent_mailboxes.is_empty() {
                if let Some(Err(e)) = cache_op(&cache, move |c| c.rebuild_sent_correspondents(&sent_mailboxes)).await {
                    tracing::warn!("failed to rebuild the local Focused Inbox correspondents: {e}");
                }
            }
        }
    }

    // Fast first paint: emit whatever's cached from the previous session
    // before the network connection even starts. This is immediately
    // superseded by live data once the connection succeeds - the cache is
    // never treated as authoritative (see `Cache`'s doc comment).
    if let Some(Ok(folders)) = cache_op(&cache, {
        let account_id = config.account_id.clone();
        move |c| c.load_mailboxes(&account_id)
    })
    .await
    {
        if !folders.is_empty() {
            let _ = events.send(AccountEvent::FoldersUpdated(folders)).await;
        }
    }
    let inbox_id = MailboxId::new(&config.account_id, "INBOX");
    if let Some(Ok(messages)) = cache_op(&cache, {
        let inbox_id = inbox_id.clone();
        move |c| c.load_messages(&inbox_id)
    })
    .await
    {
        if !messages.is_empty() {
            let _ = events
                .send(AccountEvent::MessagesUpdated {
                    mailbox: inbox_id.clone(),
                    messages,
                })
                .await;
        }
    }

    // The outbox too, so scheduled and unsent messages are listed (item
    // 1.14) even while the account can't connect.
    emit_outbox_contents(&cache, &events).await;
    emit_flagged_messages(&cache, &events).await;

    // One-time FTS backfill, fired off to the blocking pool *without*
    // awaiting. It used to run inline before the connection was even
    // attempted - re-parsing every cached row and body on the async worker -
    // which delayed login on every launch. It now runs concurrently with the
    // connect attempt; the search index is incremental either way (rows are
    // indexed as they sync), and the pass is a cheap no-op once the index
    // exists. `Cache::open` deliberately doesn't do this itself (see that
    // method's note), because the app also opens a read-side handle from the
    // main thread at connect time.
    let backfill_cache = cache.clone();
    tokio::task::spawn_blocking(move || {
        if let Some(c) = backfill_cache.as_ref() {
            if let Err(e) = c.backfill_search_index() {
                tracing::warn!("failed to backfill the search index: {e}");
            }
        }
    });

    // Cache housekeeping is split in two. The correctness half - sweeping
    // attachment `.bin`/`.eml` flat files that have no matching `messages`
    // row, and pruning `graph_uids` - is *awaited before the first sync*, the
    // way the Graph session already does it: run concurrently with a sync, the
    // sweep could delete a freshly-synced message's file between its write and
    // the walk that reaches it (or one a user-triggered fetch just wrote).
    // The expensive one-time `auto_vacuum` migration/reclaim stays on the
    // blocking pool without awaiting, so a large existing cache never delays
    // login (same reasoning as the search-index backfill above).
    let cleanup_cache = cache.clone();
    match tokio::task::spawn_blocking(move || cleanup_cache.as_ref().as_ref().map(|c| c.run_startup_cleanup()).transpose()).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::warn!("failed to run cache cleanup: {e}"),
        Err(e) => tracing::warn!("cache cleanup task failed: {e}"),
    }
    let reclaim_cache = cache.clone();
    tokio::task::spawn_blocking(move || {
        if let Some(c) = reclaim_cache.as_ref() {
            if let Err(e) = c.run_space_reclaim() {
                tracing::warn!("failed to run cache space reclaim: {e}");
            }
        }
    });

    const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
    let mut backoff = INITIAL_BACKOFF;
    const MAX_BACKOFF: Duration = Duration::from_secs(60);

    // Commands that arrived while disconnected (see below), or just as the
    // connection turned out to be dead, and must not be lost. `connect_and_run`
    // takes them first once a session exists again; any it doesn't reach (the
    // login failed, say) stay here for the attempt after.
    let mut carried_commands: VecDeque<AccountCommand> = VecDeque::new();

    // Folders whose background-prefetch envelope `FETCH` keeps failing,
    // keyed to a consecutive-failure count. Deliberately lives outside the
    // reconnect loop: a parse failure desyncs the connection and forces a
    // reconnect, so this is what lets the *next* session's prefetch skip a
    // folder whose message can never be parsed instead of looping on it
    // forever (see `PREFETCH_FAILURE_LIMIT`).
    let mut prefetch_failures: HashMap<MailboxId, u32> = HashMap::new();
    // The local Focused Inbox opt-in and contacts (M-03 / item 2.12). Lives
    // outside `connect_and_run` so a `ConfigureLocalFocus` command sent while
    // disconnected survives the reconnect, and the next connection's first
    // sync classifies with the current setting rather than the startup one.
    let mut local_focus = LocalFocusSettings {
        enabled: config.local_focus_enabled,
        contacts: config.local_focus_contacts.clone(),
    };
    // The background prefetch policy outlives a reconnect (and an offline
    // pause), so a setting changed while offline is in force on return.
    let mut prefetch_policy = PrefetchPolicy::default();
    // Where this session's moves put each message, for undo (`RevertMove`).
    // Outlives a reconnect, like `prefetch_failures`: undo is offered for a
    // few seconds and a network blip in between mustn't defeat it.
    let mut move_ledger = MoveLedger::default();
    // Where this session's copies landed, for undo (`RevertCopy`) - kept
    // apart from `move_ledger` so copying and then moving the same message
    // can't overwrite one record with the other.
    let mut copy_ledger = MoveLedger::default();

    // The dedicated IDLE-only connection's coordination channels (see
    // `run_idle_supervisor`/`run_idle_connection` and the design note above
    // `no_work_pending`). `mailbox_tx` is kept alive here, for the account's
    // whole lifetime, so `connect_and_run` can tell the IDLE connection which
    // mailbox to watch on every folder switch. `idle_notify_tx` is likewise
    // kept alive here (in addition to the clone handed to the supervisor
    // task) so the channel never closes for the account's lifetime even if
    // the supervisor exits for good (no IDLE capability) - see
    // `no_work_pending` and the `Wake::IdlePush` select arm in
    // `connect_and_run` for why a closed `idle_notify` must never be
    // mistaken for a shutdown signal.
    let (mailbox_tx, mailbox_rx) = tokio::sync::watch::channel(inbox_id.clone());
    let (idle_notify_tx, idle_notify_rx) = async_channel::unbounded::<MailboxId>();
    // A launch that starts already offline must not even attempt the spare
    // IDLE connection; it is spawned when the account first goes online.
    let mut idle_task = (!*offline_rx.borrow()).then(|| tokio::spawn(run_idle_supervisor(config.clone(), credentials.clone(), mailbox_rx, idle_notify_tx.clone())));

    loop {
        // Work Offline (M-40): no network module runs while the user has
        // paused syncing. Park here, still answering the cache-only outbox
        // commands, until the signal goes back online.
        if *offline_rx.borrow() {
            let _ = events.send(AccountEvent::ConnectionStateChanged(ConnectionState::Offline)).await;
            if let Some(task) = idle_task.take() {
                task.abort();
            }
            match wait_offline(
                &config,
                &commands,
                &interactive_commands,
                &mut carried_commands,
                &events,
                &cache,
                &mut local_focus,
                &mut prefetch_policy,
                &mut offline_rx,
            )
            .await
            {
                OfflineWait::Online => {
                    backoff = INITIAL_BACKOFF;
                    idle_task = Some(tokio::spawn(run_idle_supervisor(
                        config.clone(),
                        credentials.clone(),
                        mailbox_tx.subscribe(),
                        idle_notify_tx.clone(),
                    )));
                    continue;
                }
                OfflineWait::Shutdown => {
                    let _ = events.send(AccountEvent::ConnectionStateChanged(ConnectionState::Disconnected)).await;
                    return;
                }
            }
        }
        let _ = events.send(AccountEvent::ConnectionStateChanged(ConnectionState::Connecting)).await;
        match connect_and_run(
            &config,
            credentials.as_ref(),
            &commands,
            &interactive_commands,
            &events,
            &cache,
            &mailbox_tx,
            &idle_notify_rx,
            &mut carried_commands,
            &mut prefetch_failures,
            &mut local_focus,
            &mut prefetch_policy,
            &mut offline_rx,
            &mut move_ledger,
            &mut copy_ledger,
        )
        .await
        {
            Ok(ShutdownReason::Requested) => {
                let _ = events.send(AccountEvent::ConnectionStateChanged(ConnectionState::Disconnected)).await;
                if let Some(task) = idle_task.take() {
                    task.abort();
                }
                return;
            }
            Ok(ShutdownReason::Offline) => {
                // The toggle won inside the connection: drop the IDLE
                // supervisor now and park on the next pass without a backoff.
                if let Some(task) = idle_task.take() {
                    task.abort();
                }
                backoff = INITIAL_BACKOFF;
                continue;
            }
            Err(e) => {
                tracing::warn!("account session error, will reconnect: {e}");
                // Connection failures are warning-level: the loop below
                // retries with backoff, so only the connection-lifecycle
                // event is sent (no duplicate `AccountEvent::Error`). The UI
                // treats retryable states as non-actionable and stays quiet.
                let _ = events
                    .send(AccountEvent::ConnectionStateChanged(ConnectionState::Error {
                        message: e.to_string(),
                        retryable: true,
                    }))
                    .await;
                // A panic only kills the supervisor's own task (tokio
                // isolates panics per task); since the primary loop never
                // otherwise awaits it, respawn here so a silently-dead IDLE
                // connection doesn't linger unnoticed for the rest of the
                // session.
                if idle_task.as_ref().is_none_or(|task| task.is_finished()) {
                    idle_task = Some(tokio::spawn(run_idle_supervisor(
                        config.clone(),
                        credentials.clone(),
                        mailbox_tx.subscribe(),
                        idle_notify_tx.clone(),
                    )));
                }
            }
        }

        // The toggle may have flipped while the connection was failing; park
        // now instead of waiting out a backoff first.
        if *offline_rx.borrow() {
            backoff = INITIAL_BACKOFF;
            continue;
        }

        // Wait out the backoff delay, but cut it short if a command arrives
        // in the meantime (in particular `Reconnect`, sent by the app crate
        // when `Gio.NetworkMonitor` reports connectivity is back - no point
        // waiting out a multi-second delay once the network is actually
        // usable again). `Shutdown` received while disconnected exits
        // immediately rather than looping back into another connect attempt;
        // any other command (the user opened a message, switched folders,
        // ...) can't be answered without a session, but must not just vanish
        // either - it's carried into the next `connect_and_run` above rather
        // than dropped, so reconnecting doesn't silently eat the interaction
        // that was waiting on it. Both channels are raced: an interactive
        // fetch carries just as faithfully as a background command.
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            changed = offline_rx.changed() => {
                // A signal that never fires again is a shutdown, not a reason
                // to spin; otherwise re-evaluate at the top, where a newly
                // offline state parks immediately and an online one retries
                // without waiting out the backoff.
                if changed.is_err() {
                    let _ = events.send(AccountEvent::ConnectionStateChanged(ConnectionState::Disconnected)).await;
                    if let Some(task) = idle_task.take() {
                        task.abort();
                    }
                    return;
                }
                backoff = INITIAL_BACKOFF;
                continue;
            }
            cmd = commands.recv() => {
                match cmd {
                    Ok(AccountCommand::Shutdown) => {
                        let _ = events.send(AccountEvent::ConnectionStateChanged(ConnectionState::Disconnected)).await;
                        if let Some(task) = idle_task.take() {
                            task.abort();
                        }
                        return;
                    }
                    Ok(other) => carried_commands.push_back(other),
                    Err(_) => {}
                }
            }
            cmd = interactive_commands.recv() => {
                if let Ok(other) = cmd {
                    carried_commands.push_back(other);
                }
            }
        }
        backoff = std::cmp::min(backoff * 2, MAX_BACKOFF);
    }
}

enum ShutdownReason {
    Requested,
    /// The user turned Work Offline on; the outer loop parks the account in
    /// `wait_offline` until it is turned back off.
    Offline,
}

/// How a parked `wait_offline` ended.
enum OfflineWait {
    /// The signal went back to online; reconnect.
    Online,
    /// The app is shutting down (a command channel closed or `Shutdown`).
    Shutdown,
}

/// Parks an offline account without a connection (M-40). Cached folders and
/// messages are already painted; this only keeps the outbox usable and
/// refuses everything that would need the network. The session stays parked
/// across repeated commands, so one refused write doesn't drop the account
/// back into a reconnect loop.
#[allow(clippy::too_many_arguments)]
async fn wait_offline(
    config: &AccountConfig,
    commands: &async_channel::Receiver<AccountCommand>,
    interactive_commands: &async_channel::Receiver<AccountCommand>,
    carried_commands: &mut VecDeque<AccountCommand>,
    events: &async_channel::Sender<AccountEvent>,
    cache: &CacheHandle,
    local_focus: &mut LocalFocusSettings,
    prefetch_policy: &mut PrefetchPolicy,
    offline_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> OfflineWait {
    // Commands accepted before the account went offline. The user's changes
    // to their mail wait for the reconnect; the rest (outbox, settings,
    // fetches) is answered now, like anything arriving while parked.
    for command in std::mem::take(carried_commands) {
        if command.is_user_action() && !command.is_fetch() {
            carried_commands.push_back(command);
        } else if !handle_offline_command(config, events, cache, local_focus, prefetch_policy, command).await {
            return OfflineWait::Shutdown;
        }
    }
    loop {
        tokio::select! {
            changed = offline_rx.changed() => match changed {
                Ok(()) => {
                    if !*offline_rx.borrow() {
                        return OfflineWait::Online;
                    }
                }
                // The app holds the sender for its whole lifetime, so this
                // only happens at teardown. Returning beats spinning.
                Err(_) => return OfflineWait::Shutdown,
            },
            cmd = interactive_commands.recv() => match cmd {
                Ok(command) => {
                    if !handle_offline_command(config, events, cache, local_focus, prefetch_policy, command).await {
                        return OfflineWait::Shutdown;
                    }
                }
                Err(_) => return OfflineWait::Shutdown,
            },
            cmd = commands.recv() => match cmd {
                Ok(command) => {
                    if !handle_offline_command(config, events, cache, local_focus, prefetch_policy, command).await {
                        return OfflineWait::Shutdown;
                    }
                }
                Err(_) => return OfflineWait::Shutdown,
            },
        }
    }
}

/// Answers one command while offline. Returns `false` for `Shutdown`.
///
/// Only the outbox operations and purely local settings are honoured; a fetch
/// or a server write is answered with a per-request failure where the UI has
/// a place to show it, and dropped otherwise (the reconnect sync supersedes
/// it, and the app's own guards keep most of these from being sent at all).
async fn handle_offline_command(
    config: &AccountConfig,
    events: &async_channel::Sender<AccountEvent>,
    cache: &CacheHandle,
    local_focus: &mut LocalFocusSettings,
    prefetch_policy: &mut PrefetchPolicy,
    command: AccountCommand,
) -> bool {
    match command {
        AccountCommand::Shutdown => return false,
        AccountCommand::SendMessage {
            message,
            not_before,
            client_token,
        } => {
            // The cache-only queue path: it lands in the Outbox and the
            // reconnect's drain sends it.
            queue_outbox_message(cache, events, &config.account_id, &message, not_before, client_token).await;
        }
        AccountCommand::CancelOutbox { id } => cancel_outbox_row(cache, events, id).await,
        AccountCommand::RescheduleOutbox { id, not_before } => reschedule_outbox_row(cache, events, id, not_before).await,
        AccountCommand::FetchAttachment { mailbox, uid, part } => {
            let _ = events
                .send(AccountEvent::PartFetchFailed {
                    mailbox,
                    uid,
                    part_number: part.part_number,
                    message: "You're working offline.".to_string(),
                })
                .await;
        }
        AccountCommand::FetchRawMessage { mailbox, uid } => {
            let _ = events
                .send(AccountEvent::RawMessageFetchFailed {
                    mailbox,
                    uid,
                    message: "You're working offline.".to_string(),
                })
                .await;
        }
        AccountCommand::SaveDraft { msg, .. } => {
            // There is no local draft store: the composer keeps its text and
            // reports that it wasn't saved. The send itself still queues.
            let _ = events
                .send(AccountEvent::DraftSaveFailed {
                    message_id: msg.message_id.clone().unwrap_or_default(),
                    message: "You're working offline — the draft wasn't saved.".to_string(),
                })
                .await;
        }
        AccountCommand::SetPrefetchPolicy(policy) => *prefetch_policy = policy,
        AccountCommand::ConfigureLocalFocus { enabled, contacts, .. } => {
            local_focus.enabled = enabled;
            local_focus.contacts = contacts;
        }
        // Already parked; nothing to reconnect to.
        AccountCommand::Reconnect => {}
        other => tracing::debug!(?other, "dropping a command that needs the network while offline"),
    }
    true
}

// The two dedicated-IDLE-connection parameters (`mailbox_tx`/`idle_notify`)
// push this over clippy's default limit; each is single-purpose plumbing
// shared with `run_idle_supervisor`, not a case for a bundling struct.
#[allow(clippy::too_many_arguments)]
async fn connect_and_run(
    config: &AccountConfig,
    credentials: &dyn CredentialProvider,
    commands: &async_channel::Receiver<AccountCommand>,
    interactive_commands: &async_channel::Receiver<AccountCommand>,
    events: &async_channel::Sender<AccountEvent>,
    cache: &CacheHandle,
    mailbox_tx: &tokio::sync::watch::Sender<MailboxId>,
    idle_notify: &async_channel::Receiver<MailboxId>,
    carried_commands: &mut VecDeque<AccountCommand>,
    prefetch_failures: &mut HashMap<MailboxId, u32>,
    local_focus: &mut LocalFocusSettings,
    prefetch_policy: &mut PrefetchPolicy,
    offline_rx: &mut tokio::sync::watch::Receiver<bool>,
    move_ledger: &mut MoveLedger,
    copy_ledger: &mut MoveLedger,
) -> Result<ShutdownReason> {
    // The outer loop normally parks before calling us, but the toggle can win
    // the race between that check and this call; don't log in at all then.
    if *offline_rx.borrow() {
        return Ok(ShutdownReason::Offline);
    }
    let credential = credentials.imap_credential().await.map_err(Error::LoginFailed)?;
    let (mut session, caps) = match login(config, credential).await {
        Ok(connected) => connected,
        Err(error) => {
            // A rejected token must not be replayed from the cache through
            // every backoff attempt: drop it so the reconnect refreshes.
            if matches!(error, Error::AuthRejected(_)) {
                credentials.invalidate_credential().await;
            }
            return Err(error);
        }
    };
    // `has_idle` isn't consulted here - the primary connection's own IDLE
    // wait is unconditional, as before. It's only used by the dedicated
    // IDLE-only connection's own `login()` (see `run_idle_supervisor`) to
    // decide whether that second connection is worth attempting at all.
    let ServerCapabilities {
        has_move,
        condstore,
        has_list_status,
        qresync,
        has_uidplus,
        has_idle: _,
        sieve,
    } = caps;

    // The toggle may have flipped while login was in flight; leave cleanly
    // instead of starting a full folder and Inbox sync.
    if *offline_rx.borrow() {
        let _ = session.logout().await;
        return Ok(ShutdownReason::Offline);
    }

    // Tell the app whether the Sieve rules backend is available for this
    // account (item 2.5).
    let _ = events.send(AccountEvent::SieveAdvertised(sieve)).await;

    let account_id = config.account_id.clone();
    let (mut folders, list_counts_supplied) = list_mailboxes(&mut session, &account_id, condstore, has_list_status).await?;
    // Fast first paint: the folder tree shows immediately and the INBOX sync
    // that fills the message list starts right away. On a LIST-STATUS (RFC
    // 5819) connection the list just answered every folder's counts in that
    // one round trip, so the sidebar paints them instantly and no per-folder
    // STATUS pass is queued; otherwise the counts are queued for the main
    // loop's cooperative drain (see below) rather than issued here, so a
    // large account's count pass never stalls the session for commands.
    //
    // A LIST that carried no counts arrives all-zero, so the ones learned
    // last run are carried over from the cache first - otherwise this emit
    // would visibly blank every count the pre-connect cache replay just
    // painted, and the sidebar would flash counts -> zeros -> counts on every
    // launch. A LIST-STATUS list keeps its fresh values and fills only gaps.
    let mut known_folders: Option<Vec<Mailbox>> = None;
    if let Some(Ok(known)) = cache_op(cache, {
        let account_id = account_id.clone();
        move |c| c.load_mailboxes(&account_id)
    })
    .await
    {
        carry_counts_forward(&mut folders, &known, list_counts_supplied);
        known_folders = Some(known);
    }
    publish_folders(&folders, &account_id, cache, events).await;

    let inbox_id = MailboxId::new(&account_id, "INBOX");
    // Mailboxes *other than the one currently on screen* whose server-side
    // counts have moved since their message cache was last synced - new mail
    // landing in a folder that isn't selected/IDLE'd. Plain IDLE only reports
    // the selected mailbox, and even a freshly re-entered IDLE never reports
    // a change that happened before it started; the STATUS drain (or, on a
    // LIST-STATUS connection, the fresh counts of the last LIST) is what
    // notices. `SyncMailbox`'s cache-hit shortcut consults this so a folder
    // switch doesn't repaint a stale envelope list just because the cache
    // happens to be non-empty; `sync_mailbox` clears the entry once it has run
    // to the end. The currently-open mailbox is only in this set while a sync
    // of it is waiting to be resumed after a user action interrupted it - see
    // the resume step after the command drain.
    let mut sync_state = SyncState::default();
    // The mailbox the IMAP session is actually SELECTed on, kept current by
    // everything that SELECTs. This normally tracks `current_mailbox_id`, but
    // diverges whenever the cache-skip path serves a folder switch without a
    // SELECT (see `SyncMailbox`). IDLE waits monitor whichever folder is
    // selected, so before re-entering IDLE we re-SELECT the user's folder if
    // they've drifted apart. Empty (matching no mailbox) on a fresh session.
    let mut session_selected = MailboxId(String::new());
    sync_mailbox(
        &mut session,
        &account_id,
        "INBOX",
        &inbox_id,
        events,
        cache,
        &mut folders,
        interactive_commands,
        &mut session_selected,
        &mut sync_state,
        condstore,
        qresync,
        local_focus,
    )
    .await?;

    // Folders still awaiting their STATUS count, drained cooperatively below.
    // Held as ids rather than indices so a re-list that reorders (or shortens)
    // the folder list can't leave the queue pointing at the wrong mailbox.
    // Re-filled by `relist_folders` whenever the list changes. Empty when the
    // LIST-STATUS path already supplied the counts in one round trip.
    let mut counts_pending: VecDeque<MailboxId> = if list_counts_supplied {
        VecDeque::new()
    } else {
        queue_folder_counts(&folders, &inbox_id)
    };

    // With LIST-STATUS there is no drain pass to notice count moves later -
    // the comparison runs now, against the pre-list state just carried over
    // from the cache. The open folder (INBOX) is synced above regardless, so
    // only off-screen mailboxes are marked.
    if list_counts_supplied {
        if let Some(known) = &known_folders {
            mark_count_changes(known, &folders, &inbox_id, &mut sync_state.dirty);
        }
    }

    let mut current_mailbox_name = "INBOX".to_string();
    let mut current_mailbox_id = inbox_id.clone();

    // Build the initial prefetch list from all selectable mailboxes except
    // INBOX (already synced above) and any a previous session gave up on
    // (`prefetch_failures` - see `PREFETCH_FAILURE_LIMIT`). The prefetch will
    // run cooperatively in batches whenever the session is otherwise idle.
    let prefetch_mailboxes: Vec<MailboxId> = folders
        .iter()
        .filter(|m| m.id != inbox_id && prefetch_failures.get(&m.id).copied().unwrap_or(0) < PREFETCH_FAILURE_LIMIT)
        .map(|m| m.id.clone())
        .collect();
    let mut prefetch = if prefetch_mailboxes.is_empty() {
        None
    } else {
        tracing::info!(count = prefetch_mailboxes.len(), "starting background body prefetch");
        Some(PrefetchState::new(prefetch_mailboxes))
    };

    // The background prefetch's behavior, live-updatable from the app via
    // `SetPrefetchPolicy` (Config → Advanced → "Aggressive prefetch"). Owned
    // by `run_account_session` so a policy set while offline survives the
    // reconnect, and re-sent by the app on every settings change and connect.

    // What ended a main-loop iteration's wait. Declared outside the loop
    // because the wait itself is now conditional - a command already sitting
    // in the queue produces a `Wake` without any IDLE at all.
    enum Wake {
        Idle(std::result::Result<async_imap::extensions::idle::IdleResponse, async_imap::error::Error>),
        Command(AccountCommand),
        /// The dedicated IDLE-only connection (`run_idle_supervisor`) saw a
        /// change on the mailbox it's watching. Carries just the mailbox id -
        /// the two connections share no protocol state, so this session
        /// re-derives everything itself via its own SELECT/FETCH rather than
        /// trying to hand over parsed IMAP data from the other connection.
        IdlePush(MailboxId),
        /// This connection's own unsolicited-response channel reported a
        /// change to the open mailbox that no IDLE wait will ever report
        /// (see `take_mailbox_change`), or the pre-IDLE re-SELECT found the
        /// open mailbox's `UIDNEXT` had moved. Resynced exactly like an
        /// IDLE wake.
        ServerChanged,
        /// Work Offline turned on while waiting in IDLE.
        Offline,
        /// Nothing is queued and the background prefetch still has work, so
        /// the iteration skips IDLE entirely and runs the next prefetch batch
        /// straight away (see `prefetch_drain_due`).
        PrefetchTick,
        ChannelClosed,
    }

    // When the current run of back-to-back prefetch batches began, or `None`
    // while the session isn't draining. Cleared each time the loop really
    // enters IDLE, so every `PREFETCH_DRAIN_SLICE` of draining is followed by
    // one pass through the pre-IDLE reselect and its arrival check.
    let mut drain_started: Option<std::time::Instant> = None;

    // Consecutive `Wake::ServerChanged` syncs since the session last reached
    // an IDLE wait - see `MAX_CHANGE_RESYNCS`.
    let mut change_resyncs: u8 = 0;

    // When the earliest pending outbox message is due, or `None` when the
    // outbox is empty. Updated whenever a message is queued or a drain runs,
    // and used to cap the IDLE slice below so a scheduled send (or an
    // undo-send timer) wakes the session on time instead of waiting out the
    // keepalive.
    let mut next_outbox_due: Option<chrono::DateTime<chrono::Utc>> = cache_op(cache, |c| c.next_outbox_not_before()).await.and_then(|r| r.ok()).flatten();

    // Snooze (item 1.15). Whether this account's Scheduled folder can hold
    // the wake-time keyword (`None` until first checked - a server without
    // custom keywords keeps snoozes local), when the earliest server-side
    // snooze wakes, when the earliest local-only one does, and when to rescan
    // Scheduled for snoozes another Lookout install made. All of them cap the
    // IDLE slice like `next_outbox_due`, so a snooze wakes on time.
    let mut scheduled_keywords_ok: Option<bool> = None;
    // Per folder: whether its `PERMANENTFLAGS` allow custom keywords, learnt
    // on the first follow-up flag set there (item 1.16).
    let mut keywords_ok: HashMap<MailboxId, bool> = HashMap::new();
    let mut server_snooze_wake: Option<chrono::DateTime<chrono::Utc>> = None;
    let mut local_snooze_wake: Option<chrono::DateTime<chrono::Utc>> = cache_op(cache, |c| c.next_snooze_wake()).await.and_then(|r| r.ok()).flatten();
    let mut next_scheduled_scan = chrono::Utc::now();

    loop {
        // Work Offline (M-40): checked before the outbox drain so a toggle
        // during the undo-send window prevents the send, not after it. Log out
        // best-effort and let the outer loop park the account.
        if *offline_rx.borrow() {
            let _ = session.logout().await;
            return Ok(ShutdownReason::Offline);
        }
        // Deliver any queued outbox message whose time has arrived (item 0.3).
        // This runs before the IDLE wait on every iteration, so a message the
        // command drain just queued goes out on the next pass and a scheduled
        // send goes out as soon as the (outbox-capped) IDLE slice wakes. Gated
        // on a due time and `no_work_pending`, so an empty outbox costs one
        // comparison and a queued command always wins over delivery.
        if next_outbox_due.is_some_and(|due| due <= chrono::Utc::now()) && no_work_pending(commands, interactive_commands, idle_notify) {
            let due = cache_op(cache, {
                let now = chrono::Utc::now();
                move |c| c.due_outbox(now)
            })
            .await
            .and_then(|r| r.ok())
            .unwrap_or_default();
            // Post-send work is deferred until the whole due batch is done:
            // one Sent resync and one reselect for N messages instead of N of
            // each. `selection_moved` tracks a draft delete leaving the
            // session SELECTed on Drafts.
            let mut sent_to_sync: Option<MailboxId> = None;
            let mut selection_moved = false;
            for entry in due {
                let id = entry.id;
                let attempts = entry.attempts;
                // A payload we can't decode can never be sent - drop it rather
                // than retrying forever.
                let decoded = serde_json::from_slice::<OutboxMessage>(&entry.payload).ok().and_then(|m| m.raw().map(|raw| (m, raw)));
                let Some((message, raw)) = decoded else {
                    tracing::warn!(id, "dropping an undecodable outbox row");
                    cache_op(cache, move |c| c.delete_outbox(id)).await;
                    continue;
                };
                let sent = match credentials.smtp_credential().await {
                    Ok(cred) => send_smtp(&config.smtp, cred, &message.from, &message.recipients, &raw, message.request_delivery_receipt).await,
                    Err(e) => Err(Error::LoginFailed(e)),
                };
                match sent {
                    Ok(()) => {
                        // The transport accepted the message, so the row has
                        // done its job: delete it *before* the archive and
                        // draft round trips. A crash, quit or lost network in
                        // between must not leave a `pending` row that sends
                        // the message again on the next start.
                        cache_op(cache, move |c| c.delete_outbox(id)).await;
                        let _ = events.send(AccountEvent::OutboxSent { id }).await;

                        // Everything below is best-effort: the message *was*
                        // sent. Archive the sent copy, then delete the draft
                        // it replaces so a queued send leaves drafts in place
                        // until it actually lands.
                        if let Some(sent_id) = archive_sent_message(&mut session, &folders, &account_id, &raw).await {
                            sent_to_sync.get_or_insert(sent_id);
                        }
                        if let Some(draft_id) = message.draft_message_id.as_deref() {
                            if let Err(e) = delete_draft(&mut session, &folders, &account_id, draft_id, has_uidplus).await {
                                tracing::warn!("message sent but deleting its draft failed: {e}");
                            }
                            selection_moved = true;
                        }
                    }
                    Err(e) => {
                        if matches!(&e, Error::AuthRejected(_)) {
                            // SMTP rejected the token itself: evict it so the
                            // retry refreshes instead of replaying a stale one.
                            credentials.invalidate_credential().await;
                        }
                        let retry_at = chrono::Utc::now() + outbox_retry_delay(attempts + 1);
                        let state = cache_op(cache, move |c| c.outbox_attempt_failed(id, retry_at, MAX_OUTBOX_ATTEMPTS)).await;
                        match state {
                            // Still within the retry budget: keep the
                            // "Sending…" toast up and stay quiet, so a blip
                            // that recovers doesn't cry wolf.
                            Some(Ok(crate::cache::OutboxState::Pending)) => tracing::warn!(id, "send failed, will retry: {e}"),
                            // Exhausted (or the attempt couldn't be recorded):
                            // surface it and let the user act (item 1.14).
                            _ => {
                                tracing::warn!(id, "send failed permanently: {e}");
                                let _ = events
                                    .send(AccountEvent::OutboxFailed {
                                        id,
                                        client_token: None,
                                        message: format!("Couldn't send message: {e}"),
                                    })
                                    .await;
                            }
                        }
                    }
                }
            }
            // One Sent resync for the whole drained batch, then restore the
            // user's folder. (Moved here from the old synchronous
            // `SendMessage` handler; batching keeps an N-message offline
            // outbox from costing N Sent syncs and N reselects.)
            let mut selection_restored = false;
            if let Some(sent_id) = sent_to_sync {
                if let Some(path) = sent_id.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) {
                    let mut ids = vec![sent_id.clone()];
                    if sent_id != current_mailbox_id {
                        ids.push(current_mailbox_id.clone());
                    }
                    let open_changed = refresh_folders_targeted(
                        &mut session,
                        &mut folders,
                        &mut counts_pending,
                        interactive_commands,
                        &account_id,
                        &ids,
                        &current_mailbox_id,
                        condstore,
                        cache,
                        events,
                        &mut sync_state.dirty,
                    )
                    .await;
                    let outcome = sync_mailbox(
                        &mut session,
                        &account_id,
                        &path,
                        &sent_id,
                        events,
                        cache,
                        &mut folders,
                        interactive_commands,
                        &mut session_selected,
                        &mut sync_state,
                        condstore,
                        qresync,
                        local_focus,
                    )
                    .await?;
                    if outcome == SyncOutcome::Interrupted && sent_id != current_mailbox_id {
                        let _ = events.send(AccountEvent::MailboxSyncAbandoned { mailbox: sent_id.clone() }).await;
                    }
                    if session_selected != current_mailbox_id {
                        session.select(&current_mailbox_name).await?;
                        session_selected = current_mailbox_id.clone();
                    }
                    // The re-list's LIST-STATUS counts said the open folder
                    // changed and the Sent sync above didn't cover it - resync
                    // so the sidebar and the list on screen agree.
                    if open_changed && sent_id != current_mailbox_id {
                        sync_mailbox(
                            &mut session,
                            &account_id,
                            &current_mailbox_name,
                            &current_mailbox_id,
                            events,
                            cache,
                            &mut folders,
                            interactive_commands,
                            &mut session_selected,
                            &mut sync_state,
                            condstore,
                            qresync,
                            local_focus,
                        )
                        .await?;
                    }
                    selection_restored = true;
                }
            }
            if !selection_restored && selection_moved {
                // A draft delete left the session SELECTed on Drafts and
                // there's no Sent resync to restore the user's folder.
                session.select(&current_mailbox_name).await?;
                session_selected = current_mailbox_id.clone();
            }
            next_outbox_due = cache_op(cache, |c| c.next_outbox_not_before()).await.and_then(|r| r.ok()).flatten();
            emit_outbox_contents(cache, events).await;
        }
        // Wake snoozed messages whose time has come (item 1.15), behind the
        // same "nothing queued" gate as the outbox drain. Local-only snoozes
        // just stop hiding their messages; server-side ones (in Scheduled,
        // carrying `$Lookout-snooze-<unix>`) move back to the Inbox, unread.
        // Scheduled is also rescanned every `SCHEDULED_RESCAN` for snoozes
        // another Lookout install made, so every install wakes them.
        let now = chrono::Utc::now();
        let scheduled = scheduled_folder(&folders, &account_id);
        let local_due = local_snooze_wake.is_some_and(|due| due <= now);
        let server_due = scheduled.is_some() && scheduled_keywords_ok != Some(false) && (server_snooze_wake.is_some_and(|due| due <= now) || next_scheduled_scan <= now);
        if (local_due || server_due) && no_work_pending(commands, interactive_commands, idle_notify) {
            if local_due {
                let woken = cache_op(cache, move |c| c.purge_expired_snoozed(now)).await.and_then(|r| r.ok()).unwrap_or_default();
                for mailbox in woken {
                    emit_cached_messages(cache, &mailbox, events).await;
                }
                local_snooze_wake = cache_op(cache, |c| c.next_snooze_wake()).await.and_then(|r| r.ok()).flatten();
            }
            if let Some((path, scheduled_id)) = scheduled.filter(|_| server_due) {
                next_scheduled_scan = now + SCHEDULED_RESCAN;
                let accepts = select_accepting_keywords(&mut session, &path).await?;
                session_selected = scheduled_id.clone();
                scheduled_keywords_ok = Some(accepts);
                let items = if accepts { scan_scheduled(&mut session).await? } else { Vec::new() };
                let (due, next) = due_wakes(&items, now);
                server_snooze_wake = next;
                if !due.is_empty() {
                    let uids: Vec<Uid> = due.iter().map(|item| item.uid).collect();
                    let keywords: Vec<String> = due.iter().flat_map(|item| item.keywords.clone()).collect();
                    match wake_scheduled_uids(&mut session, &uids, &keywords, has_move, has_uidplus).await {
                        Ok(()) => {
                            tracing::info!(count = uids.len(), "woke snoozed messages");
                            let info = cached_move_info(cache, &scheduled_id, &uids).await;
                            let arrived = uids.len() as u32;
                            if let Some(Err(e)) = cache_op(cache, {
                                let scheduled_id = scheduled_id.clone();
                                move |c| c.delete_messages(&scheduled_id, &uids)
                            })
                            .await
                            {
                                tracing::warn!("failed to drop woken messages from cache: {e}");
                            }
                            emit_cached_messages_after_removal(cache, &scheduled_id, events).await;
                            if apply_move_unread_delta(&mut folders, &scheduled_id, Some(&inbox_id), info.unread, arrived) {
                                publish_folders(&folders, &account_id, cache, events).await;
                            }
                            refresh_folders_targeted(
                                &mut session,
                                &mut folders,
                                &mut counts_pending,
                                interactive_commands,
                                &account_id,
                                &[scheduled_id.clone(), inbox_id.clone()],
                                &current_mailbox_id,
                                condstore,
                                cache,
                                events,
                                &mut sync_state.dirty,
                            )
                            .await;
                            if current_mailbox_id == inbox_id || current_mailbox_id == scheduled_id {
                                sync_mailbox(
                                    &mut session,
                                    &account_id,
                                    &current_mailbox_name,
                                    &current_mailbox_id,
                                    events,
                                    cache,
                                    &mut folders,
                                    interactive_commands,
                                    &mut session_selected,
                                    &mut sync_state,
                                    condstore,
                                    qresync,
                                    local_focus,
                                )
                                .await?;
                            }
                        }
                        Err(e) => tracing::warn!("waking snoozed messages failed: {e}"),
                    }
                }
            }
        }
        // Take a command - or a push from the dedicated IDLE connection -
        // that's *already* queued without entering IDLE first. Establishing
        // an IDLE and tearing it down again costs two round trips, and the
        // previous shape paid them both before the wake select could even
        // look at the queue - so every command that arrived while the
        // session was busy with background work (a prefetch batch, a
        // folder-count STATUS) waited on a SELECT plus those two round trips
        // purely to be handed something already in hand. That is most of what
        // made a folder click land a beat late while counts were filling in.
        // A command carried over from a previous, failed connection attempt
        // (see `run_account_session`) takes priority over the queue - it's
        // already the oldest thing waiting to be answered. The interactive
        // channel is checked first: user-facing fetches are never made to
        // wait behind queued background work. A pending IDLE-connection push
        // is checked next, ahead of the background command queue: a real
        // server-observed change outranks queued busywork (a sync, a move, a
        // search), but never outranks an explicit user click already queued.
        let wake = match carried_commands.pop_front() {
            Some(cmd) => Wake::Command(cmd),
            None => match interactive_commands.try_recv() {
                Ok(cmd) => Wake::Command(cmd),
                // A closed interactive channel just means no interactive
                // commands will ever arrive again; the background channel
                // still drives the session exactly as before.
                Err(async_channel::TryRecvError::Closed) | Err(async_channel::TryRecvError::Empty) => match idle_notify.try_recv() {
                    Ok(mailbox_id) => Wake::IdlePush(mailbox_id),
                    // A closed `idle_notify` just means the dedicated IDLE
                    // connection isn't running (no IDLE capability, still
                    // reconnecting, or permanently unavailable) - the
                    // primary's own IDLE wait below is unaffected.
                    Err(async_channel::TryRecvError::Closed) | Err(async_channel::TryRecvError::Empty) => match commands.try_recv() {
                        Ok(cmd) => Wake::Command(cmd),
                        Err(async_channel::TryRecvError::Closed) => return Ok(ShutdownReason::Requested),
                        Err(async_channel::TryRecvError::Empty) if prefetch_drain_due(prefetch.as_ref(), &mut drain_started, std::time::Instant::now()) => Wake::PrefetchTick,
                        Err(async_channel::TryRecvError::Empty) => {
                            drain_started = None;
                            let idle_entry_started = std::time::Instant::now();
                            let _ = events.send(AccountEvent::ConnectionStateChanged(ConnectionState::Idle)).await;

                            // A cache-served folder switch (or an interrupted prefetch) can
                            // leave the session SELECTed on a different folder than the one
                            // the user is viewing. IDLE only reports changes to the
                            // currently-selected folder, so bring the session back in line
                            // before the wait. This is a cheap round trip (no FETCH) and is
                            // skipped whenever the session already matches. Only reached on
                            // the way *into* IDLE, so a queued command never pays for it -
                            // its own handler selects whatever folder it needs.
                            let mut server_changed = false;
                            if session_selected != current_mailbox_id {
                                // Anything the unsolicited channel holds was reported while the
                                // session sat on some other folder, so it says nothing about this
                                // one - discard it. This folder's own changes are judged from the
                                // SELECT's `UIDNEXT` below instead.
                                take_mailbox_change(&session.unsolicited_responses);
                                let meta = session.select(&current_mailbox_name).await?;
                                session_selected = current_mailbox_id.clone();
                                // Keep the folder list's `uidvalidity`/`uidnext` fresh so a
                                // sync that skips its SELECT (the session is already on the
                                // folder, see `sync_mailbox`) still keys the cache correctly
                                // instead of falling back to a stale pre-connect value.
                                if let Some(f) = folders.iter_mut().find(|f| f.id == current_mailbox_id) {
                                    if let Some(v) = meta.uid_validity {
                                        f.uidvalidity = UidValidity(v);
                                    }
                                    // Mail that landed while the session was elsewhere predates
                                    // the IDLE about to start, so IDLE will never report it.
                                    // A moved `UIDNEXT` catches it: resync instead of idling,
                                    // and keep the old `highest_modseq` so that sync's
                                    // `CHANGEDSINCE` delta still covers the arrival (advancing
                                    // it here would put the new message below the baseline).
                                    // A `uidnext` that was merely stale (delta syncs don't
                                    // refresh it) costs one cheap extra sync, after which the
                                    // write-back below keeps the comparison stable.
                                    let arrived = meta.uid_next.is_some_and(|next| next != f.uidnext);
                                    if let Some(next) = meta.uid_next {
                                        f.uidnext = next;
                                    }
                                    if arrived {
                                        server_changed = true;
                                    } else if let Some(modseq) = meta.highest_modseq {
                                        f.highest_modseq = Some(modseq);
                                    }
                                }
                            } else {
                                // Already on the open folder: an `EXISTS`/`EXPUNGE` that rode
                                // in on some earlier command's response (typically the push
                                // sync's own `FETCH`, sent before the server had shown this
                                // connection the new message) is a change IDLE won't repeat.
                                server_changed = take_mailbox_change(&session.unsolicited_responses);
                            }

                            if server_changed && change_resyncs < MAX_CHANGE_RESYNCS {
                                change_resyncs += 1;
                                tracing::debug!(mailbox = %current_mailbox_id, "server reported a change outside IDLE; resyncing before idling");
                                Wake::ServerChanged
                            } else {
                                // `Session::idle` consumes the session, so keep a handle on its
                                // unsolicited channel (clones share one queue) to see what
                                // `init()` routes there.
                                let unsolicited = session.unsolicited_responses.clone();
                                let mut handle = session.idle();
                                handle.init().await?;
                                // An `EXISTS` the server sends before its `+ idling` reply is
                                // routed to the unsolicited channel by `init()`, not reported by
                                // the wait below - which would then sit out a whole slice.
                                if take_mailbox_change(&unsolicited) && change_resyncs < MAX_CHANGE_RESYNCS {
                                    change_resyncs += 1;
                                    tracing::debug!(mailbox = %current_mailbox_id, "server reported a change while IDLE was starting; resyncing");
                                    session = handle.done().await?;
                                    Wake::ServerChanged
                                } else {
                                    change_resyncs = 0;
                                    // While a prefetch pass still has work, this IDLE is only
                                    // the short breather between drain slices (see
                                    // `prefetch_drain_due`). Once the pass is done, aggressive
                                    // prefetch keeps a short slice so its periodic re-scan tick
                                    // stays alive on a quiet session; otherwise the wait is the
                                    // usual keepalive slice.
                                    let slice = if prefetch.as_ref().is_some_and(|pf| !pf.is_done()) {
                                        PREFETCH_DRAIN_PAUSE
                                    } else if prefetch_policy.aggressive {
                                        prefetch_policy.batch_interval
                                    } else {
                                        IDLE_SLICE
                                    };
                                    // Wake early if a scheduled outbox send is
                                    // due sooner than the keepalive slice.
                                    // So is a snooze wake (item 1.15), or the
                                    // next rescan of the Scheduled folder.
                                    let scan_due = scheduled_folder(&folders, &account_id)
                                        .filter(|_| scheduled_keywords_ok != Some(false))
                                        .map(|_| next_scheduled_scan);
                                    let next_due = earliest([next_outbox_due, local_snooze_wake, server_snooze_wake, scan_due]);
                                    let slice = cap_slice_for_outbox(slice, next_due, chrono::Utc::now());
                                    let (wait_fut, stop_source) = handle.wait_with_timeout(slice);

                                    // Race the IDLE wait against the next command so an on-demand
                                    // request (open a message, switch folders, ...) doesn't wait for
                                    // IDLE_SLICE to elapse. Both channels race the wait: the
                                    // interactive one exists so a user-facing fetch isn't queued
                                    // behind background commands (and vice versa). If a command
                                    // branch wins, `wait_fut` is dropped along with `stop_source`;
                                    // dropping a `StopSource` cancels its associated wait
                                    // immediately (see `stop_token::StopSource`'s docs) - but since
                                    // we're also dropping `wait_fut` itself here, we don't even need
                                    // to observe that cancellation, we just move straight on to
                                    // `handle.done()` below to send IMAP's `DONE` and reclaim the
                                    // session.
                                    let wake = tokio::select! {
                                        r = wait_fut => Wake::Idle(r),
                                        c = interactive_commands.recv() => match c {
                                            Ok(cmd) => Wake::Command(cmd),
                                            Err(_) => Wake::ChannelClosed,
                                        },
                                        m = idle_notify.recv() => match m {
                                            Ok(mailbox_id) => Wake::IdlePush(mailbox_id),
                                            // `idle_notify` closing mid-race (the spare
                                            // sender `run_account_session` holds is only
                                            // ever dropped on account shutdown, alongside
                                            // `commands`/`interactive_commands`, which
                                            // will themselves produce `ChannelClosed` on
                                            // the very next iteration) is treated as a
                                            // no-op rather than tearing the session down
                                            // over an unrelated channel - `continue`
                                            // isn't safe here, since it would skip the
                                            // `handle.done()` teardown below and leave
                                            // the connection still mid-IDLE.
                                            Err(_) => Wake::Idle(Ok(async_imap::extensions::idle::IdleResponse::Timeout)),
                                        },
                                        c = commands.recv() => match c {
                                            Ok(cmd) => Wake::Command(cmd),
                                            Err(_) => Wake::ChannelClosed,
                                        },
                                        // Work Offline must interrupt a long
                                        // IDLE slice immediately, not after the
                                        // keepalive elapses.
                                        changed = offline_rx.changed() => match changed {
                                            Ok(()) if *offline_rx.borrow() => Wake::Offline,
                                            // Online-to-online (or a spurious
                                            // notification) is not a change
                                            // worth leaving IDLE for.
                                            Ok(()) => Wake::Idle(Ok(async_imap::extensions::idle::IdleResponse::Timeout)),
                                            Err(_) => Wake::ChannelClosed,
                                        },
                                    };

                                    // How long a command that arrived while we were entering
                                    // IDLE (the SELECT-if-needed above, plus `handle.init()`'s
                                    // own round trip) had to wait before it was even noticed -
                                    // independent of any background prefetch batch, which has
                                    // its own elapsed logging. Not logged for an `Idle`/
                                    // `ChannelClosed` wake since nothing was waiting on those.
                                    if let Wake::Command(_) = &wake {
                                        tracing::debug!(elapsed_ms = idle_entry_started.elapsed().as_millis(), "idle-entry: command noticed after SELECT+IDLE-init");
                                    }

                                    // Emit cached messages for instant display the instant a folder
                                    // switch arrives, *before* the IDLE teardown (handle.done().await)
                                    // so the UI paints from disk while we wait for the network round-trip.
                                    if let Wake::Command(AccountCommand::SyncMailbox(mailbox_id)) = &wake {
                                        emit_cached_messages(cache, mailbox_id, events).await;
                                    }

                                    drop(stop_source);
                                    match handle.done().await {
                                        Ok(reclaimed) => session = reclaimed,
                                        Err(e) => {
                                            // The connection died under IDLE, which often only
                                            // shows once a command needs it. Keep the command
                                            // for the reconnect.
                                            if let Wake::Command(command) = wake {
                                                carried_commands.push_front(command);
                                            }
                                            return Err(e.into());
                                        }
                                    }
                                    wake
                                }
                            }
                        }
                    },
                },
            },
        };

        let _ = events.send(AccountEvent::ConnectionStateChanged(ConnectionState::Busy)).await;

        let mut woke_on_command = None;
        match wake {
            // A server notification during IDLE (EXISTS/EXPUNGE/etc) means
            // the currently-selected mailbox changed; re-sync it. When
            // CONDSTORE is enabled this is a `CHANGEDSINCE` delta, not a
            // full flag re-fetch - see `sync_mailbox`.
            Wake::Idle(Ok(async_imap::extensions::idle::IdleResponse::Timeout)) | Wake::PrefetchTick => {}
            Wake::Idle(Ok(_)) | Wake::ServerChanged => {
                // `sync_mailbox` derives the open folder's count fields from what
                // this sync already fetched (the flag list for `unread`, SELECT
                // meta for `total`/`uidnext`) and re-publishes the sidebar only
                // when they changed - no STATUS round trip on top of the wake.
                sync_mailbox(
                    &mut session,
                    &account_id,
                    &current_mailbox_name,
                    &current_mailbox_id,
                    events,
                    cache,
                    &mut folders,
                    interactive_commands,
                    &mut session_selected,
                    &mut sync_state,
                    condstore,
                    qresync,
                    local_focus,
                )
                .await?;
            }
            Wake::Idle(Err(e)) => return Err(Error::Imap(e)),
            Wake::IdlePush(mailbox_id) => match idle_push_outcome(&mailbox_id, &current_mailbox_id) {
                PushOutcome::ResyncNow => {
                    tracing::debug!(mailbox = %mailbox_id, "idle-push: resyncing currently-open mailbox");
                    // The push comes from the *other* connection, and a
                    // server updates each connection's view of a mailbox
                    // separately - this one may not have been shown the new
                    // message yet, in which case the sync's `FETCH 1:*`
                    // would stop short of it. NOOP is IMAP's way of asking
                    // the server to catch this connection's view up first.
                    // Only needed when the sync will skip its own SELECT
                    // (which refreshes the view anyway).
                    if session_selected == current_mailbox_id {
                        session.noop().await?;
                    }
                    sync_mailbox(
                        &mut session,
                        &account_id,
                        &current_mailbox_name,
                        &current_mailbox_id,
                        events,
                        cache,
                        &mut folders,
                        interactive_commands,
                        &mut session_selected,
                        &mut sync_state,
                        condstore,
                        qresync,
                        local_focus,
                    )
                    .await?;
                }
                PushOutcome::MarkDirty => {
                    sync_state.dirty.insert(mailbox_id);
                }
            },
            Wake::Command(cmd) => woke_on_command = Some(cmd),
            Wake::Offline => {
                let _ = session.logout().await;
                return Ok(ShutdownReason::Offline);
            }
            Wake::ChannelClosed => return Ok(ShutdownReason::Requested),
        }

        // Process the command that woke us (if any), then drain any further
        // commands queued up while we were mid-teardown.
        //
        // Interactive commands are drained *ahead of* `pending` and the
        // background channel: they're user-facing (open a message, fetch an
        // attachment, export a `.eml`), so a click that landed behind a queue
        // of syncs, moves, or searches is never made to wait for all of it.
        // The only work a click still waits on is the one command in flight
        // when it arrived (the connection is one-command-at-a-time, so an
        // in-flight round trip can't be interrupted) - and the background
        // work yields before every round trip (`no_work_pending`, and
        // `sync_mailbox`'s own checks), so that in-flight command is itself
        // bounded.
        //
        // `front` holds interactive commands already taken off the channel -
        // the one that woke us, or one `coalesce_fetch_body` put back. They
        // are older than anything still queued there, so they run first: a
        // move must not be overtaken by its own undo.
        let (mut front, mut pending): (VecDeque<AccountCommand>, VecDeque<AccountCommand>) = woke_on_command.into_iter().partition(AccountCommand::is_user_action);
        loop {
            let next = front
                .pop_front()
                .or_else(|| interactive_commands.try_recv().ok())
                .or_else(|| pending.pop_front())
                .or_else(|| commands.try_recv().ok());
            let Some(command) = next else { break };
            match command {
                AccountCommand::Shutdown => {
                    let _ = session.logout().await;
                    return Ok(ShutdownReason::Requested);
                }
                AccountCommand::Refresh => {
                    relist_folders(
                        &mut session,
                        &mut folders,
                        &mut counts_pending,
                        &account_id,
                        &current_mailbox_id,
                        cache,
                        events,
                        condstore,
                        has_list_status,
                        &mut sync_state.dirty,
                    )
                    .await?;
                    sync_mailbox(
                        &mut session,
                        &account_id,
                        &current_mailbox_name,
                        &current_mailbox_id,
                        events,
                        cache,
                        &mut folders,
                        interactive_commands,
                        &mut session_selected,
                        &mut sync_state,
                        condstore,
                        qresync,
                        local_focus,
                    )
                    .await?;
                    // Add any newly-discovered folders to the prefetch queue
                    // rather than discarding whatever pass is already in
                    // flight: `Refresh` fires far more often than "a folder
                    // was added" now (the periodic account refresh, the
                    // message list's Sync button, "Clear cache"), and
                    // replacing `prefetch` wholesale on every one of those
                    // reset the current mailbox's progress back to the start
                    // - for a large folder that never lets it finish, which
                    // silently strands its `PrefetchStarted` (no matching
                    // `PrefetchFinished` ever follows) and leaves the
                    // folder-pane spinner stuck on forever.
                    queue_new_prefetch_mailboxes(&mut prefetch, &folders, &current_mailbox_id, prefetch_failures);
                }
                AccountCommand::SyncMailbox(mailbox_id) => {
                    // MailboxId is "<account_id>:<folder path>"; recover the folder path.
                    if let Some(path) = mailbox_id.0.strip_prefix(&format!("{}:", account_id.0)) {
                        current_mailbox_name = path.to_string();
                        let previous = std::mem::replace(&mut current_mailbox_id, mailbox_id);
                        if previous != current_mailbox_id && sync_state.dirty.contains(&previous) {
                            let _ = events.send(AccountEvent::MailboxSyncAbandoned { mailbox: previous }).await;
                        }
                        // Tell the dedicated IDLE connection (if running)
                        // which mailbox to watch now - see `run_idle_connection`.
                        // `send_replace` never blocks and simply overwrites
                        // the previous value; only the latest folder switch
                        // matters.
                        mailbox_tx.send_replace(current_mailbox_id.clone());
                        // If the cache already has envelope summaries for this
                        // mailbox, emit them and skip the full IMAP sync to
                        // avoid blocking the session for seconds on a network
                        // round trip that would produce identical data. This
                        // mirrors the pre-IDLE cached emit, but *must* happen
                        // here too: a SyncMailbox that arrived queued behind
                        // another command (e.g. a FetchBody that woke the
                        // session) never goes through the wake-command path,
                        // and without this emit the app's sync request would
                        // be answered by nothing - its pending entry would
                        // stick and suppress every later sync for this folder.
                        //
                        // The cache is safe to serve because `Cache::open`
                        // wipes the envelope table once when the on-disk
                        // format version changes, and every `sync_mailbox`
                        // since then writes the whole folder - so a non-empty
                        // cache is a complete snapshot, never a pre-fix
                        // windowed subset. (The prefetch's search-index window
                        // for a never-opened folder is stored `partial`, which
                        // `has_messages` doesn't count.) (A `STATUS (MESSAGES)` count is
                        // *not* a safe completeness reference: on Gmail's All
                        // Mail it over-reports vs. what a fetch returns, which
                        // would force a pointless full re-sync every open.)
                        // A STATUS pass may have observed this mailbox's count
                        // move while it wasn't selected (new mail arriving
                        // outside IDLE's view, see `dirty_mailboxes` above) -
                        // that makes the cached envelope list stale even
                        // though it's non-empty, so the shortcut below must
                        // not apply to it.
                        let cached = !sync_state.dirty.contains(&current_mailbox_id)
                            && cache_op(cache, {
                                let mailbox = current_mailbox_id.clone();
                                move |c| c.has_messages(&mailbox)
                            })
                            .await
                            .and_then(|r| r.ok())
                            .unwrap_or(false);
                        if cached {
                            tracing::debug!(mailbox = %current_mailbox_id, "SyncMailbox: cache hit, emitting cached messages without IMAP sync");
                            emit_cached_messages(cache, &current_mailbox_id, events).await;
                            continue;
                        }
                        sync_mailbox(
                            &mut session,
                            &account_id,
                            &current_mailbox_name,
                            &current_mailbox_id,
                            events,
                            cache,
                            &mut folders,
                            interactive_commands,
                            &mut session_selected,
                            &mut sync_state,
                            condstore,
                            qresync,
                            local_focus,
                        )
                        .await?;
                    }
                }
                AccountCommand::FetchBody { mailbox, uid } => {
                    // Fetch the body from whichever mailbox it actually lives
                    // in. Previously this required `mailbox` to be the open
                    // folder, which full-text search broke: a search result
                    // can come from any folder (or account) the local index
                    // covers, and opening it must not silently no-op. SELECTing
                    // on demand has the same contract as `StoreFlags` - the
                    // body may live anywhere - and the top of the loop puts
                    // the session back on the user's folder before the next
                    // IDLE wait.
                    let Some(path) = mailbox.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) else {
                        continue;
                    };
                    // Answer every other `FetchBody` already queued for this
                    // same mailbox with the same round trip - paging quickly
                    // through several uncached messages queues one per
                    // selection change well before the first one's fetch
                    // even starts. Further requests wait on the interactive
                    // channel, which the drain loop empties ahead of
                    // background work - that's where every `FetchBody`
                    // travels.
                    let uids = coalesce_fetch_body(&mailbox, uid, &mut front, interactive_commands);
                    if session_selected != mailbox {
                        session.select(&path).await?;
                        session_selected = mailbox.clone();
                    }
                    // The mailbox's uidvalidity guards the body cache against
                    // serving a stale body for a recycled uid after the
                    // mailbox was re-created (see `Cache::load_body`). The
                    // `UidValidity(0)` fallback (mailbox not in the list) is
                    // a deliberate cache-miss sentinel: no row can match 0.
                    let uidvalidity = folders.iter().find(|m| m.id == mailbox).map(|m| m.uidvalidity).unwrap_or(UidValidity(0));
                    let started = std::time::Instant::now();
                    let bodies = fetch_bodies_on_demand(cache, &mut session, &mailbox, uidvalidity, &uids).await?;
                    tracing::debug!(
                        ?mailbox,
                        requested = uids.len(),
                        fetched = bodies.len(),
                        elapsed_ms = started.elapsed().as_millis(),
                        "FetchBody: batch ready"
                    );
                    // Derive the `@mentions` verdict from each body now it's in
                    // hand (M-25), so opening an older message fills in its
                    // list glyph and the Mentions filter on demand.
                    let matcher = mention_matcher(cache);
                    let mut mentions: HashMap<Uid, bool> = HashMap::new();
                    for (uid, body) in bodies {
                        if crate::body::mentions_in_body(&matcher, &body) {
                            mentions.insert(uid, true);
                        }
                        let _ = events
                            .send(AccountEvent::BodyFetched {
                                mailbox: mailbox.clone(),
                                uid,
                                body,
                            })
                            .await;
                    }
                    if !mentions.is_empty() {
                        if let Some(Err(e)) = cache_op(cache, {
                            let mailbox = mailbox.clone();
                            let mentions = mentions.clone();
                            move |c| c.update_previews(&mailbox, &HashMap::new(), &mentions)
                        })
                        .await
                        {
                            tracing::warn!("failed to cache mentions for {mailbox}: {e}");
                        }
                        let _ = events
                            .send(AccountEvent::PreviewsFetched {
                                mailbox: mailbox.clone(),
                                previews: HashMap::new(),
                                mentions,
                            })
                            .await;
                    }
                }
                AccountCommand::FetchAttachment { mailbox, uid, part } => {
                    // Same on-demand-SELECT contract as `FetchBody` and
                    // `StoreFlags`: the attachment lives wherever the message
                    // does, and the top of the loop puts the session back on
                    // the user's folder before the next IDLE wait.
                    let Some(path) = mailbox.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) else {
                        continue;
                    };
                    if session_selected != mailbox {
                        session.select(&path).await?;
                        session_selected = mailbox.clone();
                    }
                    // The mailbox's uidvalidity guards the flat-file cache the
                    // same way it guards the body cache - a recycled uid after
                    // a mailbox re-create must not resolve to a stale part
                    // (see `Cache::load_attachment`). `UidValidity(0)` is the
                    // deliberate cache-miss sentinel used by `FetchBody`.
                    let uidvalidity = folders.iter().find(|m| m.id == mailbox).map(|m| m.uidvalidity).unwrap_or(UidValidity(0));
                    let started = std::time::Instant::now();
                    // A failed part fetch must answer the UI with
                    // `PartFetchFailed` rather than kill the whole session via
                    // `?` - one bad section shouldn't cost the connection.
                    let fetched = match cache_op(cache, {
                        let mailbox = mailbox.clone();
                        let part_number = part.part_number.clone();
                        move |c| c.load_attachment(&mailbox, uid, uidvalidity, &part_number)
                    })
                    .await
                    {
                        Some(Ok(Some(bytes))) => {
                            tracing::debug!(?mailbox, uid = uid.0, part = %part.part_number, "FetchAttachment: served from disk cache");
                            Ok(Some(bytes))
                        }
                        Some(Ok(None)) => fetch_attachment_bytes(cache, &mut session, &mailbox, uid, uidvalidity, &part).await,
                        Some(Err(e)) => {
                            tracing::warn!(?mailbox, uid = uid.0, part = %part.part_number, "failed to read cached attachment: {e}");
                            fetch_attachment_bytes(cache, &mut session, &mailbox, uid, uidvalidity, &part).await
                        }
                        None => fetch_attachment_bytes(cache, &mut session, &mailbox, uid, uidvalidity, &part).await,
                    };
                    let bytes = match fetched {
                        Ok(Some(bytes)) => Some(bytes),
                        // `None` means the server didn't return the requested
                        // section - a part number that doesn't match the
                        // server's view of the message. That's usually a
                        // structure that went stale after the message was
                        // rewritten server-side (mailing-list/gateway/proxy
                        // rewrites after the body or summary was cached): the
                        // part is still there, just not at the old section
                        // path. Re-derive it from the whole message before
                        // giving up.
                        Ok(None) => match fetch_stale_part_fallback(cache, &mut session, &mailbox, uid, uidvalidity, &part).await {
                            Ok(Some(bytes)) => Some(bytes),
                            // The re-derive found no such part either - the
                            // part genuinely no longer exists.
                            Ok(None) => {
                                tracing::warn!(?mailbox, uid = uid.0, part = %part.part_number, "FetchAttachment: server returned no such section");
                                let _ = events
                                    .send(AccountEvent::PartFetchFailed {
                                        mailbox: mailbox.clone(),
                                        uid,
                                        part_number: part.part_number.clone(),
                                        message: "the server didn't return this attachment's part - it may no longer exist".to_string(),
                                    })
                                    .await;
                                None
                            }
                            Err(e) => {
                                tracing::warn!(?mailbox, uid = uid.0, part = %part.part_number, "FetchAttachment: stale-structure fallback failed: {e}");
                                let _ = events
                                    .send(AccountEvent::PartFetchFailed {
                                        mailbox: mailbox.clone(),
                                        uid,
                                        part_number: part.part_number.clone(),
                                        message: format!("couldn't fetch this attachment: {e}"),
                                    })
                                    .await;
                                None
                            }
                        },
                        Err(e) => {
                            tracing::warn!(?mailbox, uid = uid.0, part = %part.part_number, "FetchAttachment: fetch failed: {e}");
                            let _ = events
                                .send(AccountEvent::PartFetchFailed {
                                    mailbox: mailbox.clone(),
                                    uid,
                                    part_number: part.part_number.clone(),
                                    message: format!("couldn't fetch this attachment: {e}"),
                                })
                                .await;
                            None
                        }
                    };
                    if let Some(bytes) = bytes {
                        if let Some(Err(e)) = cache_op(cache, {
                            let mailbox = mailbox.clone();
                            let part_number = part.part_number.clone();
                            let bytes = bytes.clone();
                            move |c| c.store_attachment(&mailbox, uid, uidvalidity, &part_number, &bytes)
                        })
                        .await
                        {
                            tracing::warn!(?mailbox, uid = uid.0, part = %part.part_number, "failed to cache attachment bytes: {e}");
                        }
                        tracing::debug!(?mailbox, uid = uid.0, part = %part.part_number, bytes = bytes.len(), elapsed_ms = started.elapsed().as_millis(), "FetchAttachment: part ready");
                        let _ = events.send(AccountEvent::PartFetched { mailbox, uid, part, bytes }).await;
                    }
                }
                AccountCommand::FetchRawMessage { mailbox, uid } => {
                    // Same on-demand-SELECT contract as `FetchBody`/`StoreFlags`
                    // - the message may live in any folder - and the top of the
                    // loop puts the session back on the user's folder before
                    // the next IDLE wait.
                    let Some(path) = mailbox.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) else {
                        continue;
                    };
                    if session_selected != mailbox {
                        session.select(&path).await?;
                        session_selected = mailbox.clone();
                    }
                    // The mailbox's uidvalidity guards the raw-message flat-file
                    // cache the same way it guards attachments and bodies; the
                    // `UidValidity(0)` fallback is the same cache-miss sentinel.
                    let uidvalidity = folders.iter().find(|m| m.id == mailbox).map(|m| m.uidvalidity).unwrap_or(UidValidity(0));
                    let started = std::time::Instant::now();
                    // A failure must answer the UI with `RawMessageFetchFailed`
                    // rather than kill the whole session via `?` - one bad
                    // message shouldn't cost the connection.
                    let fetched = fetch_raw_message_cached(cache, &mut session, &mailbox, uid, uidvalidity).await;
                    match fetched {
                        Ok(Some(bytes)) => {
                            tracing::debug!(
                                ?mailbox,
                                uid = uid.0,
                                bytes = bytes.len(),
                                elapsed_ms = started.elapsed().as_millis(),
                                "FetchRawMessage: raw message ready"
                            );
                            let _ = events.send(AccountEvent::RawMessageFetched { mailbox, uid, bytes }).await;
                        }
                        Ok(None) => {
                            tracing::warn!(?mailbox, uid = uid.0, "FetchRawMessage: server returned no such message");
                            let _ = events
                                .send(AccountEvent::RawMessageFetchFailed {
                                    mailbox: mailbox.clone(),
                                    uid,
                                    message: "the server didn't return this message - it may no longer exist".to_string(),
                                })
                                .await;
                        }
                        Err(e) => {
                            tracing::warn!(?mailbox, uid = uid.0, "FetchRawMessage: fetch failed: {e}");
                            let _ = events
                                .send(AccountEvent::RawMessageFetchFailed {
                                    mailbox: mailbox.clone(),
                                    uid,
                                    message: format!("couldn't fetch this message: {e}"),
                                })
                                .await;
                        }
                    }
                }
                AccountCommand::SearchMailbox { mailbox, query } => {
                    // The server-side search pass of full-text search. One
                    // round trip per folder, so the app only sends this for
                    // the mailbox the user is viewing; SELECTing on demand
                    // (same contract as `StoreFlags`/`FetchBody` above) covers
                    // a search result from any folder, and the top of the loop
                    // puts the session back on the user's folder afterwards.
                    let Some(path) = mailbox.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) else {
                        continue;
                    };
                    if session_selected != mailbox {
                        session.select(&path).await?;
                        session_selected = mailbox.clone();
                    }
                    let messages = match search_mailbox(&mut session, &account_id, &mailbox, &query, interactive_commands).await {
                        Ok(messages) => messages,
                        // A failed search must still complete the app's live
                        // pass (an empty answer), or its "searching" state
                        // would stick forever - and this is a background
                        // nicety, not a user action, so a warning is enough.
                        Err(e) => {
                            tracing::warn!(%mailbox, "mailbox search failed: {e}");
                            Vec::new()
                        }
                    };
                    let _ = events.send(AccountEvent::SearchResults { mailbox, query, messages }).await;
                }
                AccountCommand::SendMessage {
                    message: msg,
                    not_before,
                    client_token,
                } => {
                    // Persist to the local outbox instead of sending inline:
                    // the drain at the top of the loop delivers it when due,
                    // so a slow SMTP server can't stall the session and the
                    // same path backs undo send, schedule send and the offline
                    // outbox (items 1.13/1.14). The raw message is built once,
                    // here.
                    if let Some(due) = queue_outbox_message(cache, events, &account_id, &msg, not_before, client_token).await {
                        next_outbox_due = Some(next_outbox_due.map_or(due, |next| next.min(due)));
                    }
                }
                AccountCommand::CancelOutbox { id } => {
                    // A row still `pending` (or permanently `failed`) is
                    // withdrawn and handed back; one already delivered is gone
                    // from the table, and the drain can't be mid-send here
                    // because commands and the drain share this loop.
                    cancel_outbox_row(cache, events, id).await;
                    next_outbox_due = cache_op(cache, |c| c.next_outbox_not_before()).await.and_then(|r| r.ok()).flatten();
                }
                AccountCommand::RescheduleOutbox { id, not_before } => {
                    reschedule_outbox_row(cache, events, id, not_before).await;
                    next_outbox_due = cache_op(cache, |c| c.next_outbox_not_before()).await.and_then(|r| r.ok()).flatten();
                }
                AccountCommand::SaveDraft { msg, replace } => {
                    let had_drafts_folder = drafts_path(&folders, &account_id).is_some();
                    match save_draft(&mut session, &folders, &account_id, *msg, replace, has_uidplus).await {
                        Ok(message_id) => {
                            let _ = events.send(AccountEvent::DraftSaved { message_id }).await;
                        }
                        Err(e) => {
                            tracing::warn!("draft save failed: {e}");
                        }
                    }
                    // The draft path SELECTs the Drafts mailbox; bring the
                    // session back to the user's folder so IDLE and the next
                    // command operate on what's actually on screen.
                    session.select(&current_mailbox_name).await?;
                    session_selected = current_mailbox_id.clone();
                    // `save_draft` may have CREATEd a Drafts mailbox the
                    // folder list doesn't know about; refresh the list so
                    // the next save finds it (instead of CREATE-ing again)
                    // and the folder tree shows it. Same pattern as
                    // `MoveMessage`.
                    if !had_drafts_folder {
                        let open_changed = relist_folders(
                            &mut session,
                            &mut folders,
                            &mut counts_pending,
                            &account_id,
                            &current_mailbox_id,
                            cache,
                            events,
                            condstore,
                            has_list_status,
                            &mut sync_state.dirty,
                        )
                        .await?;
                        // The re-list's LIST-STATUS counts said the open
                        // folder changed while the draft save had the session
                        // elsewhere - resync it (the STATUS drain's
                        // immediate-resync counterpart).
                        if open_changed {
                            sync_mailbox(
                                &mut session,
                                &account_id,
                                &current_mailbox_name,
                                &current_mailbox_id,
                                events,
                                cache,
                                &mut folders,
                                interactive_commands,
                                &mut session_selected,
                                &mut sync_state,
                                condstore,
                                qresync,
                                local_focus,
                            )
                            .await?;
                        }
                    }
                }
                AccountCommand::DeleteDraft { message_id } => {
                    if let Err(e) = delete_draft(&mut session, &folders, &account_id, &message_id, has_uidplus).await {
                        tracing::warn!("draft delete failed: {e}");
                    }
                    session.select(&current_mailbox_name).await?;
                    session_selected = current_mailbox_id.clone();
                }
                // Sieve rules live on a separate ManageSieve connection, not
                // this IMAP session (item 2.5): fetch a fresh credential and
                // upload on a detached task so the IMAP connection isn't held
                // while the Sieve port is talked to.
                AccountCommand::PutSieveScript { script } => {
                    let script_config = config.clone();
                    let script_events = events.clone();
                    match credentials.imap_credential().await {
                        Ok(Credential::Password(password)) => {
                            tokio::spawn(async move {
                                match upload_sieve_script(&script_config.imap.host, &script_config.imap.username, &password, &script).await {
                                    Ok(()) => {
                                        let _ = script_events.send(AccountEvent::SieveScriptUpdated).await;
                                    }
                                    Err(e) => {
                                        let _ = script_events.send(AccountEvent::SieveFailed { message: e.to_string() }).await;
                                    }
                                }
                            });
                        }
                        Ok(Credential::OAuth2AccessToken(_)) => {
                            let _ = events
                                .send(AccountEvent::SieveFailed {
                                    message: "ManageSieve needs a password sign-in; the server doesn't accept OAuth2 tokens".to_string(),
                                })
                                .await;
                        }
                        Err(e) => {
                            let _ = events.send(AccountEvent::SieveFailed { message: e }).await;
                        }
                    }
                }
                // ManageSieve capability probe for item 2.11 - the same
                // detached-connection pattern as `PutSieveScript`, and always
                // answered so the settings page can stop waiting.
                AccountCommand::FetchSieveCapabilities => {
                    let probe_config = config.clone();
                    let probe_events = events.clone();
                    match credentials.imap_credential().await {
                        Ok(Credential::Password(password)) => {
                            tokio::spawn(async move {
                                let event = match fetch_sieve_capabilities(&probe_config.imap.host, &probe_config.imap.username, &password).await {
                                    Ok(capabilities) => AccountEvent::SieveCapabilities {
                                        reachable: true,
                                        vacation: capabilities.has_extension("vacation"),
                                        date: capabilities.has_extension("date"),
                                        relational: capabilities.has_extension("relational"),
                                    },
                                    Err(_) => AccountEvent::SieveCapabilities {
                                        reachable: false,
                                        vacation: false,
                                        date: false,
                                        relational: false,
                                    },
                                };
                                let _ = probe_events.send(event).await;
                            });
                        }
                        // OAuth accounts can't authenticate over ManageSieve
                        // (see `PutSieveScript`), so there's nothing to ask.
                        Ok(Credential::OAuth2AccessToken(_)) | Err(_) => {
                            let _ = events
                                .send(AccountEvent::SieveCapabilities {
                                    reachable: false,
                                    vacation: false,
                                    date: false,
                                    relational: false,
                                })
                                .await;
                        }
                    }
                }
                // Already connected - nothing to reconnect. This variant
                // only does something useful while backed off between
                // connection attempts, see `run_account_session`.
                AccountCommand::Reconnect => {}
                AccountCommand::SetPrefetchPolicy(policy) => {
                    *prefetch_policy = policy;
                }
                AccountCommand::MoveMessage { mailbox, uid, role } => {
                    let Some(path) = mailbox.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) else {
                        continue;
                    };
                    // SELECT the message's own folder on demand, same
                    // contract as `StoreFlags` below: a move can race a
                    // folder switch, and the unified "All Inboxes" view
                    // shows messages from mailboxes this session doesn't
                    // currently have open at all. The main loop's own
                    // re-select puts the session back on the user's folder
                    // before the next IDLE wait.
                    if session_selected != mailbox {
                        session.select(&path).await?;
                        session_selected = mailbox.clone();
                    }
                    match move_message_to_role(&mut session, &folders, &account_id, &[uid], role, has_move, has_uidplus).await {
                        Ok((destination, moved)) => {
                            let info = cached_move_info(cache, &mailbox, &[uid]).await;
                            move_ledger.record(&mailbox, &destination, &[uid], &moved, &info.message_ids);
                            let _ = events.send(AccountEvent::MessageMoved { role }).await;
                            // The MOVE already succeeded server-side, so drop the
                            // message from the cache and republish the remaining
                            // cached set right away. Without this, the row only
                            // disappears once the authoritative resync below has
                            // re-fetched the whole envelope window - seconds of
                            // network round trips the user experiences as lag.
                            // The subsequent `sync_mailbox` emit is byte-identical
                            // (the message is gone from the server too), so the UI
                            // rebuilds once and the list never flickers.
                            if let Some(Err(e)) = cache_op(cache, {
                                let mailbox = mailbox.clone();
                                move |c| c.delete_messages(&mailbox, &[uid])
                            })
                            .await
                            {
                                tracing::warn!("failed to drop moved message from cache: {e}");
                            }
                            emit_cached_messages_after_removal(cache, &mailbox, events).await;
                            let mut ids = vec![mailbox.clone()];
                            if let Some(dest) = folders.iter().find(|m| m.role == role) {
                                ids.push(dest.id.clone());
                            }
                            if apply_move_unread_delta(&mut folders, &mailbox, Some(&destination), info.unread, info.unread) {
                                publish_folders(&folders, &account_id, cache, events).await;
                            }
                            refresh_folders_targeted(
                                &mut session,
                                &mut folders,
                                &mut counts_pending,
                                interactive_commands,
                                &account_id,
                                &ids,
                                &current_mailbox_id,
                                condstore,
                                cache,
                                events,
                                &mut sync_state.dirty,
                            )
                            .await;
                            sync_mailbox(
                                &mut session,
                                &account_id,
                                &current_mailbox_name,
                                &current_mailbox_id,
                                events,
                                cache,
                                &mut folders,
                                interactive_commands,
                                &mut session_selected,
                                &mut sync_state,
                                condstore,
                                qresync,
                                local_focus,
                            )
                            .await?;
                        }
                        Err(e) => {
                            let _ = events
                                .send(AccountEvent::MoveFailed {
                                    mailbox,
                                    uids: vec![uid],
                                    role,
                                    message: format!("Couldn't move message: {e}"),
                                })
                                .await;
                        }
                    }
                }
                AccountCommand::MoveMessages { mailbox, uids, role } => {
                    if uids.is_empty() {
                        continue;
                    }
                    let Some(path) = mailbox.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) else {
                        continue;
                    };
                    if session_selected != mailbox {
                        session.select(&path).await?;
                        session_selected = mailbox.clone();
                    }
                    match move_message_to_role(&mut session, &folders, &account_id, &uids, role, has_move, has_uidplus).await {
                        Ok((destination, moved)) => {
                            let info = cached_move_info(cache, &mailbox, &uids).await;
                            move_ledger.record(&mailbox, &destination, &uids, &moved, &info.message_ids);
                            let _ = events.send(AccountEvent::MessageMoved { role }).await;
                            if let Some(Err(e)) = cache_op(cache, {
                                let mailbox = mailbox.clone();
                                let uids = uids.clone();
                                move |c| c.delete_messages(&mailbox, &uids)
                            })
                            .await
                            {
                                tracing::warn!("failed to drop moved messages from cache: {e}");
                            }
                            emit_cached_messages_after_removal(cache, &mailbox, events).await;
                            let mut ids = vec![mailbox.clone()];
                            if let Some(dest) = folders.iter().find(|m| m.role == role) {
                                ids.push(dest.id.clone());
                            }
                            if apply_move_unread_delta(&mut folders, &mailbox, Some(&destination), info.unread, info.unread) {
                                publish_folders(&folders, &account_id, cache, events).await;
                            }
                            refresh_folders_targeted(
                                &mut session,
                                &mut folders,
                                &mut counts_pending,
                                interactive_commands,
                                &account_id,
                                &ids,
                                &current_mailbox_id,
                                condstore,
                                cache,
                                events,
                                &mut sync_state.dirty,
                            )
                            .await;
                            sync_mailbox(
                                &mut session,
                                &account_id,
                                &current_mailbox_name,
                                &current_mailbox_id,
                                events,
                                cache,
                                &mut folders,
                                interactive_commands,
                                &mut session_selected,
                                &mut sync_state,
                                condstore,
                                qresync,
                                local_focus,
                            )
                            .await?;
                        }
                        Err(e) => {
                            let _ = events
                                .send(AccountEvent::MoveFailed {
                                    mailbox,
                                    uids,
                                    role,
                                    message: format!("Couldn't move messages: {e}"),
                                })
                                .await;
                        }
                    }
                }
                AccountCommand::MoveMessagesTo { mailbox, uids, target } => {
                    if uids.is_empty() {
                        continue;
                    }
                    let Some(path) = mailbox.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) else {
                        continue;
                    };
                    let Some(target_path) = target.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) else {
                        continue;
                    };
                    if path == target_path {
                        continue;
                    }
                    if session_selected != mailbox {
                        session.select(&path).await?;
                        session_selected = mailbox.clone();
                    }
                    match move_uids_to_path(&mut session, &uids, &target_path, has_move, has_uidplus).await {
                        Ok(moved) => {
                            let info = cached_move_info(cache, &mailbox, &uids).await;
                            move_ledger.record(&mailbox, &target, &uids, &moved, &info.message_ids);
                            // `Custom` here is just a marker for the generic
                            // "Moved" toast - the target was an arbitrary
                            // folder, not a special-use role.
                            let _ = events.send(AccountEvent::MessageMoved { role: MailboxRole::Custom }).await;
                            if let Some(Err(e)) = cache_op(cache, {
                                let mailbox = mailbox.clone();
                                let uids = uids.clone();
                                move |c| c.delete_messages(&mailbox, &uids)
                            })
                            .await
                            {
                                tracing::warn!("failed to drop moved messages from cache: {e}");
                            }
                            emit_cached_messages_after_removal(cache, &mailbox, events).await;
                            if apply_move_unread_delta(&mut folders, &mailbox, Some(&target), info.unread, info.unread) {
                                publish_folders(&folders, &account_id, cache, events).await;
                            }
                            refresh_folders_targeted(
                                &mut session,
                                &mut folders,
                                &mut counts_pending,
                                interactive_commands,
                                &account_id,
                                &[mailbox.clone(), target.clone()],
                                &current_mailbox_id,
                                condstore,
                                cache,
                                events,
                                &mut sync_state.dirty,
                            )
                            .await;
                            sync_mailbox(
                                &mut session,
                                &account_id,
                                &current_mailbox_name,
                                &current_mailbox_id,
                                events,
                                cache,
                                &mut folders,
                                interactive_commands,
                                &mut session_selected,
                                &mut sync_state,
                                condstore,
                                qresync,
                                local_focus,
                            )
                            .await?;
                        }
                        Err(e) => {
                            let _ = events
                                .send(AccountEvent::MoveFailed {
                                    mailbox,
                                    uids,
                                    role: MailboxRole::Custom,
                                    message: format!("Couldn't move messages: {e}"),
                                })
                                .await;
                        }
                    }
                }
                AccountCommand::RevertMove { moved_from, moved_to, uids } => {
                    if uids.is_empty() {
                        continue;
                    }
                    let prefix = format!("{}:", account_id.0);
                    let (Some(from_path), Some(to_path)) = (moved_from.0.strip_prefix(&prefix).map(str::to_string), moved_to.0.strip_prefix(&prefix).map(str::to_string)) else {
                        continue;
                    };
                    if from_path == to_path {
                        continue;
                    }
                    if session_selected != moved_to {
                        session.select(&to_path).await?;
                        session_selected = moved_to.clone();
                    }
                    let reverted = match resolve_moved_uids(&mut session, move_ledger, &moved_from, &moved_to, &uids).await {
                        Ok(found) if found.is_empty() => Err("the messages are no longer there".to_string()),
                        Ok(found) => move_uids_to_path(&mut session, &found, &from_path, has_move, has_uidplus)
                            .await
                            .map(|pairs| (found, pairs))
                            .map_err(|e| e.to_string()),
                        Err(e) => Err(e.to_string()),
                    };
                    match reverted {
                        Ok((found, pairs)) => {
                            let info = cached_move_info(cache, &moved_to, &found).await;
                            if let Some(Err(e)) = cache_op(cache, {
                                let moved_to = moved_to.clone();
                                move |c| c.delete_messages(&moved_to, &found)
                            })
                            .await
                            {
                                tracing::warn!("failed to drop un-moved messages from cache: {e}");
                            }
                            emit_cached_messages_after_removal(cache, &moved_to, events).await;
                            // Clear the junk keywords the undone report set:
                            // reporting junk writes `$Junk` (and "not junk"
                            // `$NotJunk`), and a moved message carries its
                            // keywords, so undoing the move strips them from the
                            // messages that came back (item 1.24). Best-effort:
                            // without UIDPLUS there are no destination-to-source
                            // UID pairs to target, so it's skipped.
                            let back: Vec<Uid> = pairs.iter().map(|(_, to)| *to).collect();
                            if !back.is_empty() {
                                let prefix = format!("{}:", account_id.0);
                                if session_selected != moved_from {
                                    if let Some(path) = moved_from.0.strip_prefix(&prefix) {
                                        match session.select(path).await {
                                            Ok(_) => session_selected = moved_from.clone(),
                                            Err(e) => tracing::warn!(%moved_from, "SELECT before clearing junk keywords failed: {e}"),
                                        }
                                    }
                                }
                                if session_selected == moved_from {
                                    let junk_atoms: Vec<String> = lookout_core::junk_keywords().into_iter().map(str::to_string).collect();
                                    if let Err(e) = store_raw_flags(&mut session, &back, &[], &junk_atoms).await {
                                        tracing::warn!("couldn't clear junk keywords after undo: {e}");
                                    } else if let Some(Err(e)) = cache_op(cache, {
                                        let moved_from = moved_from.clone();
                                        let back = back.clone();
                                        let junk_atoms = junk_atoms.clone();
                                        move |c| c.update_keywords_many(&moved_from, &back, &[], &junk_atoms)
                                    })
                                    .await
                                    {
                                        tracing::warn!("failed to cache junk keyword removal: {e}");
                                    }
                                }
                            }
                            if apply_move_unread_delta(&mut folders, &moved_to, Some(&moved_from), info.unread, info.unread) {
                                publish_folders(&folders, &account_id, cache, events).await;
                            }
                            refresh_folders_targeted(
                                &mut session,
                                &mut folders,
                                &mut counts_pending,
                                interactive_commands,
                                &account_id,
                                &[moved_from.clone(), moved_to.clone()],
                                &current_mailbox_id,
                                condstore,
                                cache,
                                events,
                                &mut sync_state.dirty,
                            )
                            .await;
                            sync_mailbox(
                                &mut session,
                                &account_id,
                                &current_mailbox_name,
                                &current_mailbox_id,
                                events,
                                cache,
                                &mut folders,
                                interactive_commands,
                                &mut session_selected,
                                &mut sync_state,
                                condstore,
                                qresync,
                                local_focus,
                            )
                            .await?;
                        }
                        Err(e) => {
                            tracing::warn!(%moved_from, %moved_to, "undo move failed: {e}");
                            let _ = events.send(AccountEvent::Error(format!("Couldn't undo: {e}"))).await;
                        }
                    }
                }
                AccountCommand::CopyMessagesTo { mailbox, uids, target } => {
                    if uids.is_empty() {
                        continue;
                    }
                    let prefix = format!("{}:", account_id.0);
                    let (Some(path), Some(target_path)) = (mailbox.0.strip_prefix(&prefix).map(str::to_string), target.0.strip_prefix(&prefix).map(str::to_string)) else {
                        continue;
                    };
                    if path == target_path {
                        continue;
                    }
                    // The target's UIDNEXT before the copy: every copy lands
                    // at or above it, which bounds `RevertCopy`'s Message-ID
                    // fallback to the copies alone. STATUS runs before the
                    // SELECT so the target is never the selected mailbox
                    // (RFC 3501 §6.3.10 advises against STATUS on it).
                    let floor = match session.status(&target_path, "(UIDNEXT)").await {
                        Ok(meta) => meta.uid_next.map(Uid),
                        Err(e) => {
                            tracing::warn!(%target, "STATUS before copy failed: {e}");
                            None
                        }
                    };
                    if session_selected != mailbox {
                        session.select(&path).await?;
                        session_selected = mailbox.clone();
                    }
                    match copy_uids_to_path(&mut session, &uids, &target_path).await {
                        Ok(copied) => {
                            let info = cached_move_info(cache, &mailbox, &uids).await;
                            copy_ledger.record_above(&mailbox, &target, &uids, &copied, &info.message_ids, floor);
                            refresh_folders_targeted(
                                &mut session,
                                &mut folders,
                                &mut counts_pending,
                                interactive_commands,
                                &account_id,
                                std::slice::from_ref(&target),
                                &current_mailbox_id,
                                condstore,
                                cache,
                                events,
                                &mut sync_state.dirty,
                            )
                            .await;
                            sync_mailbox(
                                &mut session,
                                &account_id,
                                &current_mailbox_name,
                                &current_mailbox_id,
                                events,
                                cache,
                                &mut folders,
                                interactive_commands,
                                &mut session_selected,
                                &mut sync_state,
                                condstore,
                                qresync,
                                local_focus,
                            )
                            .await?;
                        }
                        Err(e) => {
                            tracing::warn!(%mailbox, %target, "copy failed: {e}");
                            let _ = events.send(AccountEvent::Error(format!("Couldn't copy messages: {e}"))).await;
                        }
                    }
                }
                AccountCommand::RevertCopy { copied_from, copied_to, uids } => {
                    if uids.is_empty() {
                        continue;
                    }
                    let Some(to_path) = copied_to.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) else {
                        continue;
                    };
                    if session_selected != copied_to {
                        session.select(&to_path).await?;
                        session_selected = copied_to.clone();
                    }
                    let removed = match resolve_moved_uids(&mut session, copy_ledger, &copied_from, &copied_to, &uids).await {
                        Ok(found) if found.is_empty() => Err("the copies are no longer there".to_string()),
                        Ok(found) => purge_uids(&mut session, &found, has_uidplus).await.map(|_| found).map_err(|e| e.to_string()),
                        Err(e) => Err(e.to_string()),
                    };
                    match removed {
                        Ok(found) => {
                            if let Some(Err(e)) = cache_op(cache, {
                                let copied_to = copied_to.clone();
                                move |c| c.delete_messages(&copied_to, &found)
                            })
                            .await
                            {
                                tracing::warn!("failed to drop removed copies from cache: {e}");
                            }
                            emit_cached_messages_after_removal(cache, &copied_to, events).await;
                            refresh_folders_targeted(
                                &mut session,
                                &mut folders,
                                &mut counts_pending,
                                interactive_commands,
                                &account_id,
                                std::slice::from_ref(&copied_to),
                                &current_mailbox_id,
                                condstore,
                                cache,
                                events,
                                &mut sync_state.dirty,
                            )
                            .await;
                            sync_mailbox(
                                &mut session,
                                &account_id,
                                &current_mailbox_name,
                                &current_mailbox_id,
                                events,
                                cache,
                                &mut folders,
                                interactive_commands,
                                &mut session_selected,
                                &mut sync_state,
                                condstore,
                                qresync,
                                local_focus,
                            )
                            .await?;
                        }
                        Err(e) => {
                            tracing::warn!(%copied_from, %copied_to, "undo copy failed: {e}");
                            let _ = events.send(AccountEvent::Error(format!("Couldn't undo: {e}"))).await;
                        }
                    }
                }
                AccountCommand::EmptyMailbox { mailbox } => {
                    let Some(path) = mailbox.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) else {
                        continue;
                    };
                    if session_selected != mailbox {
                        session.select(&path).await?;
                        session_selected = mailbox.clone();
                    }
                    match empty_mailbox(&mut session, has_uidplus).await {
                        Ok(uids) => {
                            let role = folders.iter().find(|m| m.id == mailbox).map(|m| m.role).unwrap_or(MailboxRole::Custom);
                            let _ = events.send(AccountEvent::MailboxExpunged { role }).await;
                            if !uids.is_empty() {
                                // Delete exactly what was expunged, not the
                                // whole cached folder: a message that arrived
                                // after the search was never deleted on the
                                // server and must stay visible here too.
                                if let Some(Err(e)) = cache_op(cache, {
                                    let mailbox = mailbox.clone();
                                    move |c| c.delete_messages(&mailbox, &uids)
                                })
                                .await
                                {
                                    tracing::warn!("failed to clear emptied mailbox from cache: {e}");
                                }
                            }
                            refresh_folders_targeted(
                                &mut session,
                                &mut folders,
                                &mut counts_pending,
                                interactive_commands,
                                &account_id,
                                std::slice::from_ref(&mailbox),
                                &current_mailbox_id,
                                condstore,
                                cache,
                                events,
                                &mut sync_state.dirty,
                            )
                            .await;
                            sync_mailbox(
                                &mut session,
                                &account_id,
                                &current_mailbox_name,
                                &current_mailbox_id,
                                events,
                                cache,
                                &mut folders,
                                interactive_commands,
                                &mut session_selected,
                                &mut sync_state,
                                condstore,
                                qresync,
                                local_focus,
                            )
                            .await?;
                        }
                        Err(e) => {
                            let _ = events.send(AccountEvent::Error(format!("Couldn't empty folder: {e}"))).await;
                        }
                    }
                }
                AccountCommand::MarkMailboxRead { mailbox } => {
                    let Some(path) = crate::mailbox_name::mailbox_path(&account_id, &mailbox).map(str::to_string) else {
                        continue;
                    };
                    if session_selected != mailbox {
                        session.select(&path).await?;
                        session_selected = mailbox.clone();
                    }
                    match mark_mailbox_read(&mut session).await {
                        Ok(count) => {
                            if count > 0 {
                                if let Some(Err(e)) = cache_op(cache, {
                                    let mailbox = mailbox.clone();
                                    move |c| c.mark_mailbox_seen(&mailbox)
                                })
                                .await
                                {
                                    tracing::warn!("failed to mark cached mailbox read: {e}");
                                }
                            }
                            refresh_folders_targeted(
                                &mut session,
                                &mut folders,
                                &mut counts_pending,
                                interactive_commands,
                                &account_id,
                                std::slice::from_ref(&mailbox),
                                &current_mailbox_id,
                                condstore,
                                cache,
                                events,
                                &mut sync_state.dirty,
                            )
                            .await;
                            sync_mailbox(
                                &mut session,
                                &account_id,
                                &current_mailbox_name,
                                &current_mailbox_id,
                                events,
                                cache,
                                &mut folders,
                                interactive_commands,
                                &mut session_selected,
                                &mut sync_state,
                                condstore,
                                qresync,
                                local_focus,
                            )
                            .await?;
                        }
                        Err(e) => {
                            let _ = events.send(AccountEvent::Error(format!("Couldn't mark folder as read: {e}"))).await;
                        }
                    }
                }
                AccountCommand::CreateMailbox { parent, name } => {
                    let path = match plan_create_mailbox(parent.as_ref(), &name, &account_id, &folders) {
                        Ok(path) => path,
                        Err(reason) => {
                            let _ = events.send(AccountEvent::Error(format!("Couldn't create folder: {reason}"))).await;
                            continue;
                        }
                    };
                    match session.create(&path).await {
                        Ok(()) => {
                            let _ = session.subscribe(&path).await;
                            let _ = events
                                .send(AccountEvent::MailboxCreated {
                                    mailbox: MailboxId::new(&account_id, &path),
                                })
                                .await;
                        }
                        Err(e) => {
                            let _ = events.send(AccountEvent::Error(format!("Couldn't create folder: {e}"))).await;
                        }
                    }
                    relist_folders(
                        &mut session,
                        &mut folders,
                        &mut counts_pending,
                        &account_id,
                        &current_mailbox_id,
                        cache,
                        events,
                        condstore,
                        has_list_status,
                        &mut sync_state.dirty,
                    )
                    .await?;
                    queue_new_prefetch_mailboxes(&mut prefetch, &folders, &current_mailbox_id, prefetch_failures);
                }
                command @ (AccountCommand::RenameMailbox { .. } | AccountCommand::MoveMailbox { .. } | AccountCommand::DeleteMailbox { .. }) => {
                    let change = match plan_folder_change(&command, &account_id, &folders) {
                        Ok(Some(change)) => change,
                        Ok(None) => continue,
                        Err(reason) => {
                            let verb = if matches!(command, AccountCommand::DeleteMailbox { .. }) { "delete" } else { "rename" };
                            let _ = events.send(AccountEvent::Error(format!("Couldn't {verb} folder: {reason}"))).await;
                            continue;
                        }
                    };
                    let root = change.root().clone();
                    let delimiter = change.delimiter();
                    // Step out of the subtree first: servers may refuse to
                    // rename or delete the SELECTed mailbox, and an IDLE left
                    // watching a path that's about to vanish would error.
                    if crate::mailbox_name::is_same_or_descendant(&session_selected, &root, delimiter) {
                        let inbox_path = crate::mailbox_name::mailbox_path(&account_id, &inbox_id).unwrap_or("INBOX").to_string();
                        session.select(&inbox_path).await?;
                        session_selected = inbox_id.clone();
                    }
                    match apply_folder_change(&mut session, &change).await {
                        Ok(()) => {
                            let current_before = current_mailbox_id.clone();
                            match &change {
                                FolderChange::Rename { from, to_path, to_trash, .. } => {
                                    let to = MailboxId::new(&account_id, to_path);
                                    if let Some(Err(e)) = cache_op(cache, {
                                        let (from, to) = (from.clone(), to.clone());
                                        move |c| c.rekey_snoozed(&from, &to, delimiter).and_then(|()| c.forget_mailbox_tree(&from, delimiter))
                                    })
                                    .await
                                    {
                                        tracing::warn!("failed to re-key the renamed folder's cache: {e}");
                                    }
                                    if let Some(rekeyed) = crate::mailbox_name::rekey_mailbox_id(&current_mailbox_id, from, &to, delimiter) {
                                        current_mailbox_id = rekeyed;
                                    }
                                    let _ = events
                                        .send(AccountEvent::MailboxRenamed {
                                            from: from.clone(),
                                            to,
                                            delimiter,
                                            to_trash: *to_trash,
                                        })
                                        .await;
                                }
                                FolderChange::Delete { root, .. } => {
                                    if let Some(Err(e)) = cache_op(cache, {
                                        let root = root.clone();
                                        move |c| c.forget_mailbox_tree(&root, delimiter)
                                    })
                                    .await
                                    {
                                        tracing::warn!("failed to clear the deleted folder's cache: {e}");
                                    }
                                    if crate::mailbox_name::is_same_or_descendant(&current_mailbox_id, root, delimiter) {
                                        current_mailbox_id = inbox_id.clone();
                                    }
                                    let _ = events.send(AccountEvent::MailboxDeleted { mailbox: root.clone(), delimiter }).await;
                                }
                            }
                            if current_mailbox_id != current_before {
                                if sync_state.dirty.remove(&current_before) {
                                    let _ = events.send(AccountEvent::MailboxSyncAbandoned { mailbox: current_before }).await;
                                }
                                current_mailbox_name = crate::mailbox_name::mailbox_path(&account_id, &current_mailbox_id).unwrap_or("INBOX").to_string();
                                mailbox_tx.send_replace(current_mailbox_id.clone());
                            }
                            if let Some(finished) = prefetch.as_mut().and_then(|pf| pf.forget_tree(&root, delimiter)) {
                                let _ = events.send(AccountEvent::PrefetchFinished { mailbox: finished }).await;
                            }
                        }
                        Err(e) => {
                            let _ = events.send(AccountEvent::Error(format!("Couldn't {} folder: {e}", change.verb()))).await;
                        }
                    }
                    // Re-list either way: a failed multi-folder delete may
                    // have got part of the way.
                    relist_folders(
                        &mut session,
                        &mut folders,
                        &mut counts_pending,
                        &account_id,
                        &current_mailbox_id,
                        cache,
                        events,
                        condstore,
                        has_list_status,
                        &mut sync_state.dirty,
                    )
                    .await?;
                    queue_new_prefetch_mailboxes(&mut prefetch, &folders, &current_mailbox_id, prefetch_failures);
                    sync_mailbox(
                        &mut session,
                        &account_id,
                        &current_mailbox_name,
                        &current_mailbox_id,
                        events,
                        cache,
                        &mut folders,
                        interactive_commands,
                        &mut session_selected,
                        &mut sync_state,
                        condstore,
                        qresync,
                        local_focus,
                    )
                    .await?;
                }
                command @ (AccountCommand::SnoozeMessage { .. } | AccountCommand::SnoozeMessages { .. }) => {
                    let (mailbox, uids, until) = match command {
                        AccountCommand::SnoozeMessage { mailbox, uid, until } => (mailbox, vec![uid], until),
                        AccountCommand::SnoozeMessages { mailbox, uids, until } => (mailbox, uids, until),
                        _ => unreachable!("matched just above"),
                    };
                    if uids.is_empty() {
                        continue;
                    }
                    // Server-side snooze (item 1.15 / §4.2): the messages move
                    // to the Scheduled folder carrying `$Lookout-snooze-<unix>`,
                    // so every Lookout install on the account sees and wakes
                    // them. It needs that folder (created on demand) to accept
                    // custom keywords; otherwise - or if any step fails - the
                    // snooze stays local to this install, as before.
                    let mut on_server = false;
                    if scheduled_keywords_ok != Some(false) {
                        if scheduled_folder(&folders, &account_id).is_none() {
                            match session.create(lookout_core::SCHEDULED_FOLDER_NAME).await {
                                Ok(()) => {
                                    let _ = session.subscribe(lookout_core::SCHEDULED_FOLDER_NAME).await;
                                    relist_folders(
                                        &mut session,
                                        &mut folders,
                                        &mut counts_pending,
                                        &account_id,
                                        &current_mailbox_id,
                                        cache,
                                        events,
                                        condstore,
                                        has_list_status,
                                        &mut sync_state.dirty,
                                    )
                                    .await?;
                                }
                                Err(e) => tracing::warn!("couldn't create the Scheduled folder, snoozing locally: {e}"),
                            }
                        }
                        if let Some((scheduled_path, scheduled_id)) = scheduled_folder(&folders, &account_id) {
                            if scheduled_keywords_ok.is_none() {
                                let accepts = select_accepting_keywords(&mut session, &scheduled_path).await?;
                                session_selected = scheduled_id.clone();
                                scheduled_keywords_ok = Some(accepts);
                                if !accepts {
                                    tracing::info!("the Scheduled folder can't store keywords; snoozes stay local");
                                }
                            }
                            if scheduled_keywords_ok == Some(true) {
                                let keyword = lookout_core::snooze_keyword(until);
                                if mailbox == scheduled_id {
                                    // Re-snoozing a message that's already in
                                    // Scheduled just replaces its wake time.
                                    if session_selected != mailbox {
                                        session.select(&scheduled_path).await?;
                                        session_selected = mailbox.clone();
                                    }
                                    let old: Vec<String> = snooze_keywords_by_uid(&mut session, &uids)
                                        .await?
                                        .into_iter()
                                        .flat_map(|(_, k)| k)
                                        .filter(|k| *k != keyword)
                                        .collect();
                                    match store_raw_flags(&mut session, &uids, std::slice::from_ref(&keyword), &old).await {
                                        Ok(()) => on_server = true,
                                        Err(e) => tracing::warn!("re-snoozing in Scheduled failed: {e}"),
                                    }
                                } else if let Some(path) = mailbox.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) {
                                    if session_selected != mailbox {
                                        session.select(&path).await?;
                                        session_selected = mailbox.clone();
                                    }
                                    // The keyword goes on first, so it travels
                                    // with the message into Scheduled.
                                    match store_raw_flags(&mut session, &uids, std::slice::from_ref(&keyword), &[]).await {
                                        Err(e) => tracing::warn!("couldn't tag messages for snooze, snoozing locally: {e}"),
                                        Ok(()) => match move_uids_to_path(&mut session, &uids, &scheduled_path, has_move, has_uidplus).await {
                                            Ok(moved) => {
                                                let info = cached_move_info(cache, &mailbox, &uids).await;
                                                move_ledger.record(&mailbox, &scheduled_id, &uids, &moved, &info.message_ids);
                                                if let Some(Err(e)) = cache_op(cache, {
                                                    let mailbox = mailbox.clone();
                                                    let uids = uids.clone();
                                                    move |c| c.delete_messages(&mailbox, &uids)
                                                })
                                                .await
                                                {
                                                    tracing::warn!("failed to drop snoozed messages from cache: {e}");
                                                }
                                                emit_cached_messages_after_removal(cache, &mailbox, events).await;
                                                if apply_move_unread_delta(&mut folders, &mailbox, Some(&scheduled_id), info.unread, info.unread) {
                                                    publish_folders(&folders, &account_id, cache, events).await;
                                                }
                                                refresh_folders_targeted(
                                                    &mut session,
                                                    &mut folders,
                                                    &mut counts_pending,
                                                    interactive_commands,
                                                    &account_id,
                                                    &[mailbox.clone(), scheduled_id.clone()],
                                                    &current_mailbox_id,
                                                    condstore,
                                                    cache,
                                                    events,
                                                    &mut sync_state.dirty,
                                                )
                                                .await;
                                                on_server = true;
                                            }
                                            Err(e) => {
                                                tracing::warn!("moving messages to Scheduled failed, snoozing locally: {e}");
                                                let _ = store_raw_flags(&mut session, &uids, &[], std::slice::from_ref(&keyword)).await;
                                            }
                                        },
                                    }
                                }
                            }
                        }
                    }
                    if on_server {
                        server_snooze_wake = earliest([server_snooze_wake, Some(until)]);
                    } else {
                        if let Some(Err(e)) = cache_op(cache, {
                            let mailbox = mailbox.clone();
                            let uids = uids.clone();
                            move |c| c.snooze_messages(&mailbox, &uids, until)
                        })
                        .await
                        {
                            tracing::warn!("failed to record snooze: {e}");
                        }
                        local_snooze_wake = earliest([local_snooze_wake, Some(until)]);
                    }
                    let _ = events.send(AccountEvent::MessageSnoozed).await;
                    sync_mailbox(
                        &mut session,
                        &account_id,
                        &current_mailbox_name,
                        &current_mailbox_id,
                        events,
                        cache,
                        &mut folders,
                        interactive_commands,
                        &mut session_selected,
                        &mut sync_state,
                        condstore,
                        qresync,
                        local_focus,
                    )
                    .await?;
                }
                AccountCommand::UnsnoozeMessages { mailbox, uids } => {
                    // Undo of a server-side snooze (the move ledger says these
                    // went to Scheduled): find them there - by `COPYUID` map
                    // or Message-ID - drop the wake keyword and move them back.
                    // Otherwise the snooze was local: just forget it.
                    let server = scheduled_folder(&folders, &account_id).filter(|(_, id)| move_ledger.moved_any(&mailbox, &uids, id));
                    if let Some((scheduled_path, scheduled_id)) = server {
                        let Some(from_path) = mailbox.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) else {
                            continue;
                        };
                        if session_selected != scheduled_id {
                            session.select(&scheduled_path).await?;
                            session_selected = scheduled_id.clone();
                        }
                        let found = resolve_moved_uids(&mut session, move_ledger, &mailbox, &scheduled_id, &uids).await?;
                        if found.is_empty() {
                            let _ = events.send(AccountEvent::Error("Couldn't undo: the messages are no longer snoozed".to_string())).await;
                            continue;
                        }
                        let keywords: Vec<String> = snooze_keywords_by_uid(&mut session, &found).await?.into_iter().flat_map(|(_, k)| k).collect();
                        store_raw_flags(&mut session, &found, &[], &keywords).await?;
                        match move_uids_to_path(&mut session, &found, &from_path, has_move, has_uidplus).await {
                            Ok(_) => {
                                let info = cached_move_info(cache, &scheduled_id, &found).await;
                                if let Some(Err(e)) = cache_op(cache, {
                                    let scheduled_id = scheduled_id.clone();
                                    move |c| c.delete_messages(&scheduled_id, &found)
                                })
                                .await
                                {
                                    tracing::warn!("failed to drop unsnoozed messages from cache: {e}");
                                }
                                emit_cached_messages_after_removal(cache, &scheduled_id, events).await;
                                if apply_move_unread_delta(&mut folders, &scheduled_id, Some(&mailbox), info.unread, info.unread) {
                                    publish_folders(&folders, &account_id, cache, events).await;
                                }
                                refresh_folders_targeted(
                                    &mut session,
                                    &mut folders,
                                    &mut counts_pending,
                                    interactive_commands,
                                    &account_id,
                                    &[mailbox.clone(), scheduled_id.clone()],
                                    &current_mailbox_id,
                                    condstore,
                                    cache,
                                    events,
                                    &mut sync_state.dirty,
                                )
                                .await;
                            }
                            Err(e) => {
                                tracing::warn!("undo snooze failed: {e}");
                                let _ = events.send(AccountEvent::Error(format!("Couldn't undo: {e}"))).await;
                                continue;
                            }
                        }
                    } else if let Some(Err(e)) = cache_op(cache, {
                        let mailbox = mailbox.clone();
                        move |c| c.unsnooze_messages(&mailbox, &uids)
                    })
                    .await
                    {
                        tracing::warn!("failed to clear snooze: {e}");
                    }
                    sync_mailbox(
                        &mut session,
                        &account_id,
                        &current_mailbox_name,
                        &current_mailbox_id,
                        events,
                        cache,
                        &mut folders,
                        interactive_commands,
                        &mut session_selected,
                        &mut sync_state,
                        condstore,
                        qresync,
                        local_focus,
                    )
                    .await?;
                }
                AccountCommand::WakeSnoozed { mailbox, uids } => {
                    // "Unsnooze" on a message waiting in Scheduled (item 1.15):
                    // wake it now - back to the Inbox, unread.
                    let Some((scheduled_path, scheduled_id)) = scheduled_folder(&folders, &account_id).filter(|(_, id)| *id == mailbox) else {
                        continue;
                    };
                    if uids.is_empty() {
                        continue;
                    }
                    if session_selected != scheduled_id {
                        session.select(&scheduled_path).await?;
                        session_selected = scheduled_id.clone();
                    }
                    match wake_scheduled_uids(&mut session, &uids, &[], has_move, has_uidplus).await {
                        Ok(()) => {
                            let info = cached_move_info(cache, &scheduled_id, &uids).await;
                            let arrived = uids.len() as u32;
                            if let Some(Err(e)) = cache_op(cache, {
                                let scheduled_id = scheduled_id.clone();
                                move |c| c.delete_messages(&scheduled_id, &uids)
                            })
                            .await
                            {
                                tracing::warn!("failed to drop woken messages from cache: {e}");
                            }
                            emit_cached_messages_after_removal(cache, &scheduled_id, events).await;
                            if apply_move_unread_delta(&mut folders, &scheduled_id, Some(&inbox_id), info.unread, arrived) {
                                publish_folders(&folders, &account_id, cache, events).await;
                            }
                            refresh_folders_targeted(
                                &mut session,
                                &mut folders,
                                &mut counts_pending,
                                interactive_commands,
                                &account_id,
                                &[scheduled_id.clone(), inbox_id.clone()],
                                &current_mailbox_id,
                                condstore,
                                cache,
                                events,
                                &mut sync_state.dirty,
                            )
                            .await;
                            sync_mailbox(
                                &mut session,
                                &account_id,
                                &current_mailbox_name,
                                &current_mailbox_id,
                                events,
                                cache,
                                &mut folders,
                                interactive_commands,
                                &mut session_selected,
                                &mut sync_state,
                                condstore,
                                qresync,
                                local_focus,
                            )
                            .await?;
                        }
                        Err(e) => {
                            let _ = events.send(AccountEvent::Error(format!("Couldn't unsnooze: {e}"))).await;
                        }
                    }
                }
                AccountCommand::StoreFlags { mailbox, uid, add, remove } => {
                    let Some(path) = mailbox.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) else {
                        continue;
                    };
                    // A flag change is triggered by the user's own selection,
                    // which can race a folder switch (and in the unified
                    // "All Inboxes" view the message needn't be in the folder
                    // this session has open at all). SELECTing here rather
                    // than dropping the command keeps mark-as-read reliable;
                    // the top of the loop puts the session back on the user's
                    // folder before the next IDLE wait.
                    if session_selected != mailbox {
                        session.select(&path).await?;
                        session_selected = mailbox.clone();
                    }
                    match store_flags(&mut session, &[uid], &add, &remove).await {
                        Ok(()) => {
                            // The server is now authoritative-and-changed;
                            // patch the cached summary to match so the list
                            // repaints from cache without a re-fetch (and so
                            // a restart before the next sync doesn't show the
                            // message unread again).
                            let patched = match cache_op(cache, {
                                let mailbox = mailbox.clone();
                                let add = add.clone();
                                let remove = remove.clone();
                                move |c| c.update_flags(&mailbox, uid, &add, &remove)
                            })
                            .await
                            {
                                Some(Ok(patched)) => patched,
                                Some(Err(e)) => {
                                    tracing::warn!("failed to update cached flags: {e}");
                                    false
                                }
                                None => false,
                            };
                            if patched {
                                emit_cached_messages(cache, &mailbox, events).await;
                            } else if mailbox == current_mailbox_id {
                                // No cache (or the uid fell outside the
                                // cached window): re-sync so the UI still
                                // sees the new flags.
                                sync_mailbox(
                                    &mut session,
                                    &account_id,
                                    &current_mailbox_name,
                                    &current_mailbox_id,
                                    events,
                                    cache,
                                    &mut folders,
                                    interactive_commands,
                                    &mut session_selected,
                                    &mut sync_state,
                                    condstore,
                                    qresync,
                                    local_focus,
                                )
                                .await?;
                            }
                            // A \Seen store changes the folder's unread count;
                            // patch it locally so the sidebar reflects the
                            // change immediately instead of waiting for the
                            // next re-list. The full STATUS pass corrects it
                            // on the next re-list; saturating arithmetic keeps
                            // a best-effort delta from going negative.
                            let mut delta = 0i64;
                            if add.contains(&SystemFlagBit::Seen) {
                                delta -= 1;
                            }
                            if remove.contains(&SystemFlagBit::Seen) {
                                delta += 1;
                            }
                            let count_changed = delta != 0
                                && folders.iter_mut().any(|f| {
                                    if f.id == mailbox {
                                        f.unread = (f.unread as i64 + delta).max(0) as u32;
                                        true
                                    } else {
                                        false
                                    }
                                });
                            if count_changed {
                                publish_folders(&folders, &account_id, cache, events).await;
                            }
                        }
                        Err(e) => {
                            let _ = events
                                .send(AccountEvent::StoreFlagsFailed {
                                    mailbox,
                                    uids: vec![uid],
                                    message: format!("Couldn't update message flags: {e}"),
                                })
                                .await;
                        }
                    }
                }
                AccountCommand::StoreFlagsMany { mailbox, uids, add, remove } => {
                    if uids.is_empty() {
                        continue;
                    }
                    let Some(path) = mailbox.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) else {
                        continue;
                    };
                    if session_selected != mailbox {
                        session.select(&path).await?;
                        session_selected = mailbox.clone();
                    }
                    match store_flags(&mut session, &uids, &add, &remove).await {
                        Ok(()) => {
                            // Resync if even one uid couldn't be cache-patched
                            // (fell outside the cached window, say), rather
                            // than partially patching and partially resyncing -
                            // a full resync is already the correct, cheap
                            // fallback path for a single message, and stays
                            // so for a batch.
                            let all_patched = matches!(
                                cache_op(cache, {
                                    let mailbox = mailbox.clone();
                                    let uids = uids.clone();
                                    let add = add.clone();
                                    let remove = remove.clone();
                                    move |c| c.update_flags_many(&mailbox, &uids, &add, &remove)
                                })
                                .await,
                                Some(Ok(true))
                            );
                            if all_patched {
                                emit_cached_messages(cache, &mailbox, events).await;
                            } else if mailbox == current_mailbox_id {
                                sync_mailbox(
                                    &mut session,
                                    &account_id,
                                    &current_mailbox_name,
                                    &current_mailbox_id,
                                    events,
                                    cache,
                                    &mut folders,
                                    interactive_commands,
                                    &mut session_selected,
                                    &mut sync_state,
                                    condstore,
                                    qresync,
                                    local_focus,
                                )
                                .await?;
                            }
                            // Best-effort delta scaled by batch size, same
                            // caveat as the single-message case above (and
                            // same self-correction on the next STATUS
                            // re-list): a uid whose \Seen state didn't
                            // actually need to change (e.g. "mark all read"
                            // applied to a selection that included some
                            // already-read messages) still counts toward the
                            // delta here.
                            let mut delta = 0i64;
                            if add.contains(&SystemFlagBit::Seen) {
                                delta -= uids.len() as i64;
                            }
                            if remove.contains(&SystemFlagBit::Seen) {
                                delta += uids.len() as i64;
                            }
                            let count_changed = delta != 0
                                && folders.iter_mut().any(|f| {
                                    if f.id == mailbox {
                                        f.unread = (f.unread as i64 + delta).max(0) as u32;
                                        true
                                    } else {
                                        false
                                    }
                                });
                            if count_changed {
                                publish_folders(&folders, &account_id, cache, events).await;
                            }
                        }
                        Err(e) => {
                            let _ = events
                                .send(AccountEvent::StoreFlagsFailed {
                                    mailbox,
                                    uids,
                                    message: format!("Couldn't update message flags: {e}"),
                                })
                                .await;
                        }
                    }
                }
                AccountCommand::StoreKeywords { mailbox, uid, add, remove } => {
                    let Some(path) = mailbox.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) else {
                        continue;
                    };
                    // Same folder-handling contract as `StoreFlags`: the
                    // command races a folder switch (or the unified view),
                    // so SELECT the message's own folder when needed; the
                    // top of the loop re-selects the user's folder before
                    // the next IDLE wait. The SELECT also learns whether the
                    // folder keeps custom keywords (item 5.4): Exchange IMAP
                    // doesn't, so the category lives in the cache overlay.
                    if session_selected != mailbox || !keywords_ok.contains_key(&mailbox) {
                        let accepts = select_accepting_keywords(&mut session, &path).await?;
                        session_selected = mailbox.clone();
                        keywords_ok.insert(mailbox.clone(), accepts);
                    }
                    // Keywords are client-supplied atoms; drop anything that
                    // isn't one so a malformed atom can't be sent (servers
                    // are entitled to reject the whole STORE).
                    let add: Vec<String> = add.into_iter().filter(|k| valid_keyword_atom(k)).collect();
                    let remove: Vec<String> = remove.into_iter().filter(|k| valid_keyword_atom(k)).collect();
                    let summaries = load_summaries_for(cache, &mailbox, &[uid]).await;
                    if keywords_ok.get(&mailbox) == Some(&true) {
                        match store_raw_flags(&mut session, &[uid], &add, &remove).await {
                            Ok(()) => {
                                let patched = match cache_op(cache, {
                                    let mailbox = mailbox.clone();
                                    let add = add.clone();
                                    let remove = remove.clone();
                                    move |c| c.update_keywords(&mailbox, uid, &add, &remove)
                                })
                                .await
                                {
                                    Some(Ok(patched)) => patched,
                                    Some(Err(e)) => {
                                        tracing::warn!("failed to update cached keywords: {e}");
                                        false
                                    }
                                    None => false,
                                };
                                // The server keywords are authoritative now:
                                // drop any local overlay row masking them.
                                if let Some(Err(e)) = cache_op(cache, {
                                    let summaries = summaries.clone();
                                    move |c| c.clear_local_categories(&summaries)
                                })
                                .await
                                {
                                    tracing::warn!("failed to clear local categories: {e}");
                                }
                                if patched {
                                    emit_cached_messages(cache, &mailbox, events).await;
                                } else if mailbox == current_mailbox_id {
                                    // No cache (or the uid fell outside the
                                    // cached window): re-sync so the UI still
                                    // sees the new keywords.
                                    sync_mailbox(
                                        &mut session,
                                        &account_id,
                                        &current_mailbox_name,
                                        &current_mailbox_id,
                                        events,
                                        cache,
                                        &mut folders,
                                        interactive_commands,
                                        &mut session_selected,
                                        &mut sync_state,
                                        condstore,
                                        qresync,
                                        local_focus,
                                    )
                                    .await?;
                                }
                                emit_categories_changed(events, &summaries, &add, &remove).await;
                            }
                            Err(e) => {
                                let _ = events.send(AccountEvent::Error(format!("Couldn't update message tags: {e}"))).await;
                            }
                        }
                    } else {
                        // The folder can't keep custom keywords (Exchange IMAP):
                        // store the category in the cache overlay (item 5.4).
                        let stored = matches!(
                            cache_op(cache, {
                                let summaries = summaries.clone();
                                let add_keys = tag_keys(&add);
                                let remove_keys = tag_keys(&remove);
                                move |c| c.update_local_categories(&summaries, &add_keys, &remove_keys, chrono::Utc::now())
                            })
                            .await,
                            Some(Ok(()))
                        );
                        if stored {
                            emit_cached_messages(cache, &mailbox, events).await;
                            emit_categories_changed(events, &summaries, &add, &remove).await;
                        } else if mailbox == current_mailbox_id {
                            sync_mailbox(
                                &mut session,
                                &account_id,
                                &current_mailbox_name,
                                &current_mailbox_id,
                                events,
                                cache,
                                &mut folders,
                                interactive_commands,
                                &mut session_selected,
                                &mut sync_state,
                                condstore,
                                qresync,
                                local_focus,
                            )
                            .await?;
                        }
                    }
                }
                AccountCommand::StoreKeywordsMany { mailbox, uids, add, remove } => {
                    if uids.is_empty() {
                        continue;
                    }
                    let Some(path) = mailbox.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) else {
                        continue;
                    };
                    // As `StoreKeywords`: SELECT on demand and learn whether
                    // the folder keeps custom keywords (item 5.4).
                    if session_selected != mailbox || !keywords_ok.contains_key(&mailbox) {
                        let accepts = select_accepting_keywords(&mut session, &path).await?;
                        session_selected = mailbox.clone();
                        keywords_ok.insert(mailbox.clone(), accepts);
                    }
                    let add: Vec<String> = add.into_iter().filter(|k| valid_keyword_atom(k)).collect();
                    let remove: Vec<String> = remove.into_iter().filter(|k| valid_keyword_atom(k)).collect();
                    let summaries = load_summaries_for(cache, &mailbox, &uids).await;
                    if keywords_ok.get(&mailbox) == Some(&true) {
                        match store_raw_flags(&mut session, &uids, &add, &remove).await {
                            Ok(()) => {
                                // Same all-or-resync contract as `StoreFlagsMany`:
                                // patch the cache for every uid, or resync once.
                                let all_patched = matches!(
                                    cache_op(cache, {
                                        let mailbox = mailbox.clone();
                                        let uids = uids.clone();
                                        let add = add.clone();
                                        let remove = remove.clone();
                                        move |c| c.update_keywords_many(&mailbox, &uids, &add, &remove)
                                    })
                                    .await,
                                    Some(Ok(true))
                                );
                                // The server keywords are authoritative now:
                                // drop any local overlay rows masking them.
                                if let Some(Err(e)) = cache_op(cache, {
                                    let summaries = summaries.clone();
                                    move |c| c.clear_local_categories(&summaries)
                                })
                                .await
                                {
                                    tracing::warn!("failed to clear local categories: {e}");
                                }
                                if all_patched {
                                    emit_cached_messages(cache, &mailbox, events).await;
                                } else if mailbox == current_mailbox_id {
                                    sync_mailbox(
                                        &mut session,
                                        &account_id,
                                        &current_mailbox_name,
                                        &current_mailbox_id,
                                        events,
                                        cache,
                                        &mut folders,
                                        interactive_commands,
                                        &mut session_selected,
                                        &mut sync_state,
                                        condstore,
                                        qresync,
                                        local_focus,
                                    )
                                    .await?;
                                }
                                emit_categories_changed(events, &summaries, &add, &remove).await;
                            }
                            Err(e) => {
                                let _ = events.send(AccountEvent::Error(format!("Couldn't update message tags: {e}"))).await;
                            }
                        }
                    } else {
                        // The folder can't keep custom keywords (Exchange IMAP):
                        // store the categories in the cache overlay (item 5.4).
                        let stored = matches!(
                            cache_op(cache, {
                                let summaries = summaries.clone();
                                let add_keys = tag_keys(&add);
                                let remove_keys = tag_keys(&remove);
                                move |c| c.update_local_categories(&summaries, &add_keys, &remove_keys, chrono::Utc::now())
                            })
                            .await,
                            Some(Ok(()))
                        );
                        if stored {
                            emit_cached_messages(cache, &mailbox, events).await;
                            emit_categories_changed(events, &summaries, &add, &remove).await;
                        } else if mailbox == current_mailbox_id {
                            sync_mailbox(
                                &mut session,
                                &account_id,
                                &current_mailbox_name,
                                &current_mailbox_id,
                                events,
                                cache,
                                &mut folders,
                                interactive_commands,
                                &mut session_selected,
                                &mut sync_state,
                                condstore,
                                qresync,
                                local_focus,
                            )
                            .await?;
                        }
                    }
                }
                AccountCommand::SetJunk { mailbox, uids, junk } => {
                    if uids.is_empty() {
                        continue;
                    }
                    let Some(path) = mailbox.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) else {
                        continue;
                    };
                    // Same folder contract as `StoreKeywords`.
                    if session_selected != mailbox {
                        session.select(&path).await?;
                        session_selected = mailbox.clone();
                    }
                    let (add, remove) = lookout_core::junk_keyword_change(junk);
                    let add = vec![add.to_string()];
                    let remove = vec![remove.to_string()];
                    match store_raw_flags(&mut session, &uids, &add, &remove).await {
                        Ok(()) => {
                            let all_patched = matches!(
                                cache_op(cache, {
                                    let mailbox = mailbox.clone();
                                    let uids = uids.clone();
                                    let add = add.clone();
                                    let remove = remove.clone();
                                    move |c| c.update_keywords_many(&mailbox, &uids, &add, &remove)
                                })
                                .await,
                                Some(Ok(true))
                            );
                            if all_patched {
                                emit_cached_messages(cache, &mailbox, events).await;
                            } else if mailbox == current_mailbox_id {
                                sync_mailbox(
                                    &mut session,
                                    &account_id,
                                    &current_mailbox_name,
                                    &current_mailbox_id,
                                    events,
                                    cache,
                                    &mut folders,
                                    interactive_commands,
                                    &mut session_selected,
                                    &mut sync_state,
                                    condstore,
                                    qresync,
                                    local_focus,
                                )
                                .await?;
                            }
                        }
                        Err(e) => {
                            let _ = events.send(AccountEvent::Error(format!("Couldn't update the junk state: {e}"))).await;
                        }
                    }
                }
                AccountCommand::SetFollowUp { mailbox, uids, flag } => {
                    if uids.is_empty() {
                        continue;
                    }
                    let Some(path) = mailbox.0.strip_prefix(&format!("{}:", account_id.0)).map(str::to_string) else {
                        continue;
                    };
                    // Same folder contract as `StoreKeywords`; the SELECT also
                    // learns whether the folder keeps custom keywords.
                    if session_selected != mailbox || !keywords_ok.contains_key(&mailbox) {
                        let accepts = select_accepting_keywords(&mut session, &path).await?;
                        session_selected = mailbox.clone();
                        if !accepts {
                            tracing::info!(%mailbox, "folder can't store keywords; follow-up flags stay local");
                        }
                        keywords_ok.insert(mailbox.clone(), accepts);
                    }
                    let summaries: Vec<EmailSummary> = cache_op(cache, {
                        let mailbox = mailbox.clone();
                        let uids = uids.clone();
                        move |c| c.load_summaries(&mailbox, &uids)
                    })
                    .await
                    .and_then(|r| r.ok())
                    .map(|found| found.into_values().collect())
                    .unwrap_or_default();
                    let add = lookout_core::follow_up_keywords(&flag);
                    let mut on_server = false;
                    if keywords_ok.get(&mailbox) == Some(&true) {
                        // Strip whatever flag keywords are on the server now
                        // (an older due date, a stray done) and add the new
                        // state's, in one STORE per side.
                        let stored = match flag_keywords_by_uid(&mut session, &uids).await {
                            Ok(found) => {
                                let remove: Vec<String> = found
                                    .into_iter()
                                    .flat_map(|(_, keywords)| keywords)
                                    .filter(|keyword| !add.contains(keyword) && valid_keyword_atom(keyword))
                                    .collect::<std::collections::BTreeSet<_>>()
                                    .into_iter()
                                    .collect();
                                store_raw_flags(&mut session, &uids, &add, &remove).await.map(|()| remove)
                            }
                            Err(e) => Err(e),
                        };
                        match stored {
                            Ok(remove) => {
                                on_server = true;
                                // The cached rows may hold flag keywords the
                                // server didn't (a local overlay), so those go too.
                                let cached = summaries.iter().flat_map(|summary| lookout_core::flag_keywords(&summary.keywords));
                                let flag_keywords: Vec<String> = remove.into_iter().chain(cached).filter(|keyword| !add.contains(keyword)).collect();
                                if let Some(Err(e)) = cache_op(cache, {
                                    let mailbox = mailbox.clone();
                                    let uids = uids.clone();
                                    let add = add.clone();
                                    let summaries = summaries.clone();
                                    move |c| {
                                        c.update_keywords_many(&mailbox, &uids, &add, &flag_keywords)?;
                                        // The keywords are authoritative now;
                                        // drop any local row that would mask them.
                                        c.clear_local_follow_ups(&summaries)
                                    }
                                })
                                .await
                                {
                                    tracing::warn!("failed to cache follow-up flags: {e}");
                                }
                            }
                            Err(e) => tracing::warn!("couldn't store follow-up keywords, keeping the flag locally: {e}"),
                        }
                    }
                    let mut stored = on_server;
                    if !on_server {
                        let result = cache_op(cache, {
                            let summaries = summaries.clone();
                            let flag = flag.clone();
                            move |c| c.set_local_follow_ups(&summaries, &flag, chrono::Utc::now())
                        })
                        .await;
                        let failure = match &result {
                            Some(Ok(())) if summaries.len() == uids.len() => None,
                            Some(Ok(())) => Some("some messages aren't cached yet".to_string()),
                            Some(Err(e)) => Some(e.to_string()),
                            None => Some("no local cache".to_string()),
                        };
                        stored = !matches!(result, Some(Err(_)) | None);
                        if let Some(message) = failure {
                            let _ = events
                                .send(AccountEvent::FollowUpFailed {
                                    mailbox: mailbox.clone(),
                                    uids: uids.clone(),
                                    message: format!("Couldn't flag the message: {message}"),
                                })
                                .await;
                        }
                    }
                    if stored {
                        let message_ids: Vec<String> = summaries.iter().filter_map(|summary| summary.message_id.clone()).collect();
                        let _ = events.send(AccountEvent::FollowUpSet { message_ids, flag }).await;
                    }
                    emit_cached_messages(cache, &mailbox, events).await;
                    emit_flagged_messages(cache, events).await;
                }
                AccountCommand::ApplyRemoteMailProperties {
                    properties,
                    removed_graph_ids,
                    delta_cursor,
                    taken_at,
                } => {
                    let applied = matches!(
                        cache_op(cache, move |c| c.apply_remote_mail_properties(
                            &properties,
                            &removed_graph_ids,
                            delta_cursor.as_deref(),
                            taken_at
                        ))
                        .await,
                        Some(Ok(()))
                    );
                    if applied {
                        emit_cached_messages(cache, &current_mailbox_id, events).await;
                        emit_flagged_messages(cache, events).await;
                    }
                }
                AccountCommand::ApplyInferenceOverrides { overrides, taken_at } => {
                    if let Some(Err(e)) = cache_op(cache, move |c| c.apply_inference_overrides(&overrides, taken_at)).await {
                        tracing::warn!("failed to apply Outlook's Focused/Other overrides: {e}");
                    }
                }
                AccountCommand::ClearInferenceOverride { sender } => {
                    if let Some(Err(e)) = cache_op(cache, move |c| c.clear_inference_override(&sender)).await {
                        tracing::warn!("failed to clear a Focused/Other override: {e}");
                    }
                }
                AccountCommand::ConfigureLocalFocus { enabled, contacts, backfill } => {
                    local_focus.enabled = enabled;
                    local_focus.contacts = contacts;
                    if backfill && enabled {
                        // Rebuild the known-sender set from the Sent folders
                        // already cached on disk (including prefetch rows),
                        // then classify the cached Inbox. The first-sync path
                        // above covers everything that arrives after this; this
                        // is what makes enabling the switch reclassify the mail
                        // already listed. Only a pass that inserted rows needs a
                        // repaint.
                        let sent_mailboxes: Vec<MailboxId> = folders.iter().filter(|folder| folder.role == MailboxRole::Sent).map(|folder| folder.id.clone()).collect();
                        let contacts = local_focus.contacts.clone();
                        let inserted = cache_op(cache, {
                            let inbox_id = inbox_id.clone();
                            let sent_mailboxes = sent_mailboxes.clone();
                            move |c| {
                                if !sent_mailboxes.is_empty() {
                                    c.rebuild_sent_correspondents(&sent_mailboxes)?;
                                }
                                let messages = c.load_messages(&inbox_id)?;
                                c.classify_local_inference(&messages, &contacts)
                            }
                        })
                        .await;
                        match inserted {
                            Some(Ok(inserted)) => {
                                if inserted > 0 {
                                    emit_cached_messages(cache, &inbox_id, events).await;
                                }
                            }
                            Some(Err(e)) => tracing::warn!("failed to backfill the local Focused Inbox: {e}"),
                            None => {}
                        }
                    }
                }
                AccountCommand::SetImportance { mailbox, uids, importance } => {
                    if uids.is_empty() {
                        continue;
                    }
                    let summaries = load_summaries_for(cache, &mailbox, &uids).await;
                    let stored = matches!(
                        cache_op(cache, {
                            let summaries = summaries.clone();
                            move |c| c.set_local_importance(&summaries, importance, chrono::Utc::now())
                        })
                        .await,
                        Some(Ok(()))
                    );
                    if stored {
                        let message_ids: Vec<String> = summaries.iter().filter_map(|summary| summary.message_id.clone()).collect();
                        let _ = events.send(AccountEvent::ImportanceSet { message_ids, importance }).await;
                        emit_cached_messages(cache, &mailbox, events).await;
                    } else {
                        let _ = events.send(AccountEvent::Error("Couldn't set the message importance: no local cache".to_string())).await;
                    }
                }
                AccountCommand::SetFocused {
                    mailbox,
                    uids,
                    classification,
                    scope,
                } => {
                    if uids.is_empty() {
                        continue;
                    }
                    let summaries = load_summaries_for(cache, &mailbox, &uids).await;
                    let mut stored = matches!(
                        cache_op(cache, {
                            let summaries = summaries.clone();
                            move |c| c.set_local_inference(&summaries, classification, chrono::Utc::now())
                        })
                        .await,
                        Some(Ok(()))
                    );
                    // A "Always move…" change also records a per-sender
                    // override (M-03), so future mail from them follows.
                    let mut sender: Option<lookout_core::EmailAddress> = None;
                    if scope == FocusedScope::Sender {
                        if let Some(from) = summaries.iter().find_map(|summary| summary.from.first()).cloned() {
                            let address = from.address.clone();
                            let override_stored = matches!(
                                cache_op(cache, {
                                    let address = address.clone();
                                    move |c| c.set_inference_override(&address, classification, None, chrono::Utc::now())
                                })
                                .await,
                                Some(Ok(()))
                            );
                            stored &= override_stored;
                            if override_stored {
                                sender = Some(from);
                            }
                        }
                    }
                    if stored {
                        let message_ids: Vec<String> = summaries.iter().filter_map(|summary| summary.message_id.clone()).collect();
                        let _ = events
                            .send(AccountEvent::FocusedSet {
                                message_ids,
                                classification,
                                sender,
                            })
                            .await;
                        emit_cached_messages(cache, &mailbox, events).await;
                    } else {
                        let _ = events
                            .send(AccountEvent::Error("Couldn't change the Focused/Other classification: no local cache".to_string()))
                            .await;
                    }
                }
                AccountCommand::PrefetchBodies => {
                    tracing::debug!("PrefetchBodies command received");
                    // Already handled by the automatic trigger after initial
                    // sync; this command is a no-op if prefetch is already
                    // running or has completed.
                }
            }
        }

        // --- resume an interrupted sync of the open folder ---
        // Whatever interrupted it has been dealt with by the drain above. An
        // interruption always leaves a command queued, so the loop is sure to
        // pass here again before it can go idle.
        if sync_state.dirty.contains(&current_mailbox_id) && no_work_pending(commands, interactive_commands, idle_notify) {
            sync_mailbox(
                &mut session,
                &account_id,
                &current_mailbox_name,
                &current_mailbox_id,
                events,
                cache,
                &mut folders,
                interactive_commands,
                &mut session_selected,
                &mut sync_state,
                condstore,
                qresync,
                local_focus,
            )
            .await?;
        }

        // --- folder-count STATUS drain (cooperative) ---
        // Runs to completion in this one iteration rather than a few calls
        // per IDLE cycle: a STATUS is a single round trip, so a whole pass is
        // cheap, whereas re-entering and tearing down IDLE around every few of
        // them cost two extra round trips per batch and kept the session
        // audibly busy for the entire pass - which is what a folder click had
        // to queue behind. `no_commands_pending` is checked before every round
        // trip, so the longest a user action ever waits here is one in-flight
        // STATUS; the queue is resumed on the next iteration exactly where it
        // stopped. Deliberately ahead of the prefetch batch below: counts are
        // one round trip each and immediately visible in the sidebar, while
        // prefetch is minutes of bulk body downloading.
        if !counts_pending.is_empty() {
            let mut since_emit = 0usize;
            let mut dirty = false;
            while no_work_pending(commands, interactive_commands, idle_notify) {
                let Some(mailbox_id) = counts_pending.pop_front() else { break };
                // The folder may have vanished from a re-list between being
                // queued and being drained; skip it rather than miscounting.
                let Some(index) = folders.iter().position(|m| m.id == mailbox_id) else { continue };
                let changed = refresh_folder_counts(&mut session, &mut folders[index], &account_id, condstore).await;
                dirty |= changed;
                if changed {
                    if mailbox_id == current_mailbox_id {
                        // This STATUS drain - not IDLE - is what caught the
                        // change: new mail can land while the session is
                        // SELECTed elsewhere (a prefetch batch, another
                        // command's folder), and a plain IDLE re-entered
                        // afterward never reports a change that happened
                        // before it started (see the module notes on
                        // `dirty_mailboxes`). Since the user is looking at
                        // this exact mailbox right now, don't wait for a
                        // folder switch to notice the dirty flag - resync it
                        // immediately so the message list and the sidebar
                        // count land together.
                        sync_mailbox(
                            &mut session,
                            &account_id,
                            &current_mailbox_name,
                            &current_mailbox_id,
                            events,
                            cache,
                            &mut folders,
                            interactive_commands,
                            &mut session_selected,
                            &mut sync_state,
                            condstore,
                            qresync,
                            local_focus,
                        )
                        .await?;
                    } else {
                        // Not on screen right now - the message cache (if
                        // any) no longer matches the server's count for this
                        // mailbox, so a later folder switch must not serve it
                        // from cache until a real sync runs.
                        sync_state.dirty.insert(mailbox_id);
                    }
                }
                since_emit += 1;
                if since_emit >= COUNT_STATUS_BATCH {
                    since_emit = 0;
                    if dirty {
                        publish_folders(&folders, &account_id, cache, events).await;
                        dirty = false;
                    }
                }
            }
            if dirty {
                publish_folders(&folders, &account_id, cache, events).await;
            }
        }

        // --- background body prefetch batch ---
        // Run a small batch of body fetches when no user
        // commands are in flight. This is cooperative: every batch yields
        // back to IDLE, so user actions (message clicks, folder switches)
        // are never starved. While a pass has work left the main loop skips
        // IDLE between batches (see `prefetch_drain_due`), so a quiet session
        // drains a folder in minutes instead of one body per keepalive slice.

        // Aggressive prefetch re-scans on a timer: once a pass is done and
        // `refresh_interval` has elapsed since it started, restart it over
        // the whole folder list so mail that arrived in unopened folders
        // gets its bodies cached too. The short aggressive IDLE slice keeps
        // this tick firing on a quiet session. Already-cached bodies are
        // filtered out by the envelope pass's `has_bodies` query, so a re-run
        // over warm folders is one SELECT + envelope fetch per folder, not a
        // re-download.
        if let Some(pf) = prefetch.as_ref() {
            if pf.is_done() && prefetch_policy.aggressive && pf.started.elapsed() >= prefetch_policy.refresh_interval {
                let mailboxes: Vec<MailboxId> = folders
                    .iter()
                    .filter(|m| m.id != inbox_id && prefetch_failures.get(&m.id).copied().unwrap_or(0) < PREFETCH_FAILURE_LIMIT)
                    .map(|m| m.id.clone())
                    .collect();
                if !mailboxes.is_empty() {
                    tracing::info!(count = mailboxes.len(), "restarting background body prefetch");
                    prefetch = Some(PrefetchState::new(mailboxes));
                }
            }
        }

        if let Some(pf) = prefetch.as_mut() {
            if !pf.is_done() {
                // Check before starting any batch work (SELECT, envelope
                // fetch, body fetch) so a rapid stream of user clicks
                // never waits for even one IMAP round trip.
                if !no_work_pending(commands, interactive_commands, idle_notify) {
                    continue;
                }

                // Resolve the current prefetch mailbox's folder path from the
                // folder list if we haven't yet.
                if pf.current_folder_name.is_empty() {
                    if let Some(mailbox) = folders.iter().find(|m| m.id == pf.mailboxes[pf.current]) {
                        pf.current_folder_name = pf.mailboxes[pf.current].0.strip_prefix(&format!("{}:", account_id.0)).unwrap_or(&mailbox.name).to_string();
                        pf.uidvalidity = mailbox.uidvalidity;
                        let _ = events
                            .send(AccountEvent::PrefetchStarted {
                                mailbox: pf.mailboxes[pf.current].clone(),
                            })
                            .await;
                    } else {
                        // Mailbox not found (deleted since list); skip it.
                        pf.advance();
                        continue;
                    }
                }

                // Fetch envelope UIDs for this mailbox if not done yet. The
                // query also asks for BODYSTRUCTURE so the body fetches below
                // can be text-parts-only rather than whole-message downloads
                // (see `fetch_body_partial`).
                if !pf.envelopes_fetched {
                    // Check before SELECT to avoid blocking the session if a
                    // user command arrived during the previous body fetch.
                    if !no_work_pending(commands, interactive_commands, idle_notify) {
                        continue;
                    }
                    let folder_name = pf.current_folder_name.clone();
                    let mailbox_id = pf.mailboxes[pf.current].clone();
                    let mailbox_meta = match session.select(&folder_name).await {
                        Ok(meta) => meta,
                        // A tagged NO/BAD leaves the connection usable: the
                        // folder vanished or was renamed since LIST, or (the
                        // Gmail case `\NonExistent` exists for) the name is a
                        // non-selectable hierarchy placeholder. Skip it like
                        // any other prefetch failure instead of taking the
                        // whole account down to reconnect on every pass.
                        Err(e) if is_recoverable_select_error(&e) => {
                            let _ = note_prefetch_failure(prefetch_failures, &mailbox_id, e.into());
                            let _ = events.send(AccountEvent::PrefetchFinished { mailbox: mailbox_id }).await;
                            pf.advance();
                            continue;
                        }
                        Err(e) => return Err(e.into()),
                    };
                    session_selected = pf.mailboxes[pf.current].clone();
                    // The prefetch is the first SELECT most folders ever get
                    // (only the open folder and STATUS-dirty ones go through
                    // `sync_mailbox`), so it's the primary place their
                    // `highest_modseq` gets learned - CONDSTORE-enabled
                    // SELECTs report it in the OK response.
                    if let Some(f) = folders.iter_mut().find(|f| f.id == pf.mailboxes[pf.current]) {
                        if let Some(modseq) = mailbox_meta.highest_modseq {
                            f.highest_modseq = Some(modseq);
                        }
                    }
                    // The SELECT's own UIDVALIDITY is authoritative; the folder
                    // list's copy may predate it (or be 0 before any STATUS),
                    // and the envelopes indexed below must be keyed by the
                    // value `sync_mailbox` will look them up under.
                    if let Some(validity) = mailbox_meta.uid_validity {
                        pf.uidvalidity = UidValidity(validity);
                    }
                    // A folder with no full-sync snapshot (never opened) isn't
                    // in the search index at all. Its envelopes ride along on
                    // this same newest-N fetch and are indexed as `partial`
                    // rows (see `Cache::store_partial_messages`), so the
                    // global search finds its recent mail. An opened folder's
                    // own syncs already keep its full snapshot indexed.
                    let index_envelopes = !cache_op(cache, {
                        let mailbox_id = mailbox_id.clone();
                        move |c| c.has_messages(&mailbox_id)
                    })
                    .await
                    .and_then(|r| r.ok())
                    .unwrap_or(true);
                    let fetch_from = mailbox_meta.exists.saturating_sub(prefetch_policy.folder_limit.saturating_sub(1)).max(1);
                    let started = std::time::Instant::now();
                    // `RFC822.SIZE` rides along so the oversized-message
                    // filter below has a size to compare against; indexing
                    // adds the items `summary_from_fetch` builds a summary from.
                    let items = if index_envelopes { ENVELOPE_FETCH_ITEMS } else { STRUCTURE_ONLY_FETCH_ITEMS };
                    let mut fetches: Vec<Fetch> = Vec::new();
                    let mut interrupted = false;
                    for range in sequence_ranges(fetch_from, mailbox_meta.exists, PREFETCH_ENVELOPE_CHUNK) {
                        if !no_work_pending(commands, interactive_commands, idle_notify) {
                            interrupted = true;
                            break;
                        }
                        let chunk: std::result::Result<Vec<Fetch>, _> = match session.fetch(&range, items).await {
                            Ok(stream) => stream.try_collect().await,
                            Err(e) => Err(e),
                        };
                        match chunk {
                            Ok(chunk) => fetches.extend(chunk),
                            Err(e) => return Err(note_prefetch_failure(prefetch_failures, &mailbox_id, e.into())),
                        }
                    }
                    if interrupted {
                        // Start this folder's envelope pass again afterwards.
                        continue;
                    }
                    // A clean pass clears any prior failures, so a one-off
                    // blip never accumulates toward the skip limit.
                    prefetch_failures.remove(&mailbox_id);
                    let envelope_fetch_elapsed_ms = started.elapsed().as_millis();

                    if index_envelopes {
                        let mut summaries: Vec<EmailSummary> = fetches.iter().filter_map(|f| summary_from_fetch(&mailbox_id, f)).collect();
                        let keys = lookout_core::thread::compute_thread_keys(&summaries);
                        for msg in &mut summaries {
                            if let Some(key) = keys.get(&msg.uid) {
                                msg.thread_key = key.clone();
                            }
                        }
                        let count = summaries.len();
                        let uidvalidity = pf.uidvalidity;
                        match cache_op(cache, {
                            let mailbox_id = mailbox_id.clone();
                            move |c| c.store_partial_messages(&mailbox_id, uidvalidity, &summaries)
                        })
                        .await
                        {
                            Some(Err(e)) => tracing::warn!("prefetch: failed to index envelopes for {mailbox_id}: {e}"),
                            _ => tracing::debug!(mailbox = %mailbox_id, count, "prefetch: indexed envelopes for search"),
                        }
                    }

                    // Collect UIDs, newest first.
                    let mut uids: Vec<Uid> = fetches.iter().filter_map(|f| f.uid.map(Uid)).collect();
                    uids.sort_by_key(|u| std::cmp::Reverse(u.0));

                    // Filter out already-cached bodies. One query for the whole
                    // envelope batch rather than a SELECT per UID - on a first
                    // sync of a big folder that's thousands of statements.
                    let have = cache_op(cache, {
                        let mailbox = pf.mailboxes[pf.current].clone();
                        let uidvalidity = pf.uidvalidity;
                        let uids = uids.clone();
                        move |c| c.has_bodies(&mailbox, &uids, uidvalidity)
                    })
                    .await
                    .and_then(|r| r.ok())
                    .unwrap_or_default();
                    uids.retain(|uid| !have.contains(uid));

                    // Skip oversized messages (`RFC822.SIZE` rides free with
                    // the envelope fetch): one giant message must never hold
                    // the connection hostage behind a prefetch round trip
                    // (see `PREFETCH_SIZE_CAP_BYTES`).
                    let sizes: HashMap<Uid, u64> = fetches.iter().filter_map(|f| f.uid.map(Uid).zip(f.size.map(u64::from))).collect();
                    let skipped = uids.len();
                    uids.retain(|uid| sizes.get(uid).is_none_or(|s| *s <= PREFETCH_SIZE_CAP_BYTES));
                    if skipped != uids.len() {
                        tracing::debug!(mailbox = %pf.mailboxes[pf.current], oversized = skipped - uids.len(), "prefetch: skipped oversized bodies");
                    }

                    // Remember each still-wanted uid's part structure (only the
                    // per-folder limit's worth) so its body fetch skips
                    // attachments entirely.
                    pf.structures.clear();
                    for fetch in &fetches {
                        let (Some(uid), Some(structure)) = (fetch.uid.map(Uid), fetch.bodystructure()) else {
                            continue;
                        };
                        if uids.contains(&uid) {
                            pf.structures.insert(uid, crate::structure::parts_from_bodystructure(structure));
                        }
                    }

                    tracing::debug!(
                        mailbox = %pf.mailboxes[pf.current],
                        total = uids.len(),
                        elapsed_ms = envelope_fetch_elapsed_ms,
                        "prefetch: queued UIDs for body download"
                    );
                    pf.pending_uids = uids;
                    pf.envelopes_fetched = true;
                }

                // Fetch up to the policy's batch size bodies in **one** `UID
                // FETCH` round trip (see `fetch_bodies_batch`), yielding to
                // user commands between batches so they are never blocked for
                // more than one batch's transfer. The default batch size is
                // `PREFETCH_BATCH_SIZE`; aggressive prefetch lets the user
                // raise it.
                if !pf.pending_uids.is_empty() {
                    // Check before starting the batch fetch.
                    if !no_work_pending(commands, interactive_commands, idle_notify) {
                        continue;
                    }
                    // `UID FETCH` acts on whichever folder is SELECTed, and
                    // anything since the envelope pass - a command, an IDLE
                    // slice on the open folder - may have moved the session.
                    // Without this the batch would fetch another folder's
                    // messages that happen to share these uids and cache them
                    // under this one.
                    if session_selected != pf.mailboxes[pf.current] {
                        let mailbox_id = pf.mailboxes[pf.current].clone();
                        let meta = match session.select(&pf.current_folder_name).await {
                            Ok(meta) => meta,
                            // Same reasoning as the envelope pass's SELECT:
                            // the folder may have vanished since it was listed.
                            // Its queued uids can't be fetched here any more,
                            // so drop them and move on rather than reconnecting.
                            Err(e) if is_recoverable_select_error(&e) => {
                                let _ = note_prefetch_failure(prefetch_failures, &mailbox_id, e.into());
                                let _ = events.send(AccountEvent::PrefetchFinished { mailbox: mailbox_id }).await;
                                pf.advance();
                                continue;
                            }
                            Err(e) => return Err(e.into()),
                        };
                        session_selected = pf.mailboxes[pf.current].clone();
                        if meta.uid_validity.is_some_and(|validity| UidValidity(validity) != pf.uidvalidity) {
                            // Recreated since the envelope pass: its uids now
                            // name different messages, so learn them again.
                            pf.pending_uids.clear();
                            pf.structures.clear();
                            pf.envelopes_fetched = false;
                            continue;
                        }
                    }
                    let batch: Vec<Uid> = pf.pending_uids.drain(..pf.pending_uids.len().min(prefetch_policy.batch_size)).collect();
                    let batch_len = batch.len();
                    let started = std::time::Instant::now();
                    let fetched = match fetch_bodies_batch(cache, &mut session, &pf.mailboxes[pf.current], pf.uidvalidity, &batch, &pf.structures).await {
                        Ok(bodies) => bodies.len(),
                        Err(e) => {
                            tracing::warn!(?e, "prefetch: batch fetch failed");
                            0
                        }
                    };
                    // Logged unconditionally, not just when `fetched > 0`: a
                    // batch that's mostly (or entirely) already cached still
                    // pays the round trip - `elapsed_ms` here is exactly the
                    // window a queued user command (a folder switch, an open
                    // message) can be stuck behind, since one IMAP connection
                    // can't service two commands at once.
                    tracing::debug!(
                        mailbox = %pf.mailboxes[pf.current],
                        batch = batch_len,
                        fetched,
                        remaining = pf.pending_uids.len(),
                        elapsed_ms = started.elapsed().as_millis(),
                        "prefetch: batch complete"
                    );
                }

                // If all UIDs for this mailbox are done, advance to the next.
                if pf.pending_uids.is_empty() {
                    let finished_mailbox = pf.mailboxes[pf.current].clone();
                    pf.advance();
                    let _ = events.send(AccountEvent::PrefetchFinished { mailbox: finished_mailbox }).await;
                    if pf.is_done() {
                        tracing::info!("background body prefetch complete");
                    }
                }
            }
        }

        // No re-SELECT of the user's folder here: a command handler SELECTs
        // the folder it needs (tracked in `session_selected`), the next
        // prefetch batch SELECTs its own, and the pre-IDLE path puts the
        // session back on the open folder - with the `UIDNEXT` check that
        // notices mail which landed while the session was elsewhere.
    }
}

/// Backoff curve for the dedicated IDLE-only connection's own reconnect loop
/// (`run_idle_supervisor`), independent of the primary connection's backoff.
/// Same shape for the first few attempts - starts at 1s, doubles - but after
/// `COOLDOWN_THRESHOLD` consecutive failures it stops doubling and settles
/// into a long, infrequent probe instead of retrying forever at a short
/// interval. This stands in for "fall back to single-connection behavior"
/// when the second connection just isn't going to work (a provider's
/// simultaneous-connection cap that isn't going away): cheap enough to be
/// harmless if the server later allows it, rare enough not to be spammy if
/// it never does. Never reset once it reaches the cooldown floor, matching
/// `run_account_session`'s own backoff, which likewise only ratchets up and
/// plateaus rather than resetting after a successful run.
fn next_idle_probe_delay(consecutive_failures: u32) -> Duration {
    const MAX_BACKOFF: Duration = Duration::from_secs(60);
    const COOLDOWN_THRESHOLD: u32 = 5;
    const COOLDOWN: Duration = Duration::from_secs(30 * 60);
    if consecutive_failures >= COOLDOWN_THRESHOLD {
        return COOLDOWN;
    }
    let secs = 1u64.checked_shl(consecutive_failures).unwrap_or(u64::MAX);
    std::cmp::min(Duration::from_secs(secs), MAX_BACKOFF)
}

/// How one attempt of the dedicated IDLE-only connection ended.
enum IdleConnectionOutcome {
    /// The server doesn't advertise IDLE. Capabilities don't change
    /// mid-lifetime, so `run_idle_supervisor` stops retrying permanently -
    /// the primary connection's own IDLE wait remains the sole mechanism for
    /// this account, exactly as before this feature existed.
    NoIdleCapability,
}

/// Owns a second IMAP connection whose only job is watching whatever mailbox
/// the user currently has open and reporting changes to `idle_notify` - see
/// the module-level design note above `no_work_pending`. Never touches the
/// cache, the folder list, or CONDSTORE/QRESYNC bookkeeping, and never issues
/// `FETCH`/`SEARCH`/`STORE`; the primary connection (`connect_and_run`)
/// re-derives everything itself once notified. Runs its own reconnect loop
/// independent of the primary's (`run_account_session`'s outer loop) - the
/// two connections' failure causes are uncorrelated in practice, and neither
/// needs the other to be healthy: see `run_idle_connection`'s doc comment.
async fn run_idle_supervisor(
    config: AccountConfig,
    credentials: std::sync::Arc<dyn CredentialProvider>,
    mut mailbox_rx: tokio::sync::watch::Receiver<MailboxId>,
    idle_notify: async_channel::Sender<MailboxId>,
) {
    let mut consecutive_failures: u32 = 0;
    loop {
        match run_idle_connection(&config, credentials.as_ref(), &mut mailbox_rx, &idle_notify).await {
            Ok(IdleConnectionOutcome::NoIdleCapability) => {
                tracing::warn!(account = %config.account_id, "server doesn't advertise IDLE; dedicated IDLE connection disabled for this account");
                return;
            }
            Err(e) => {
                tracing::debug!(account = %config.account_id, error = %e, consecutive_failures, "dedicated IDLE connection error, will retry");
            }
        }
        consecutive_failures += 1;
        tokio::time::sleep(next_idle_probe_delay(consecutive_failures)).await;
    }
}

/// One connection attempt's lifetime for the dedicated IDLE-only connection.
/// Logs in independently of the primary connection (same `login()`, same
/// credentials - a stale/expired token is refreshed the same way the primary
/// would) and then loops: SELECT whichever mailbox `mailbox_rx` currently
/// names (re-SELECTing whenever it changes), IDLE, and on a real change push
/// that mailbox id to `idle_notify`. Returns only on error, or once at
/// startup if the server lacks IDLE entirely.
///
/// This needs no cache handle and no knowledge of the account's folder list:
/// unlike the primary connection, it never resolves a `MailboxId` against
/// `folders` to find a display name, since the folder path is already
/// embedded in the `MailboxId` string itself (`<account_id>:<folder path>`).
async fn run_idle_connection(
    config: &AccountConfig,
    credentials: &dyn CredentialProvider,
    mailbox_rx: &mut tokio::sync::watch::Receiver<MailboxId>,
    idle_notify: &async_channel::Sender<MailboxId>,
) -> Result<IdleConnectionOutcome> {
    let credential = credentials.imap_credential().await.map_err(Error::LoginFailed)?;
    let (mut session, caps) = match login(config, credential).await {
        Ok(connected) => connected,
        Err(error) => {
            // Same rule as the primary connection: a rejected token is
            // evicted so the supervisor's next probe refreshes it.
            if matches!(error, Error::AuthRejected(_)) {
                credentials.invalidate_credential().await;
            }
            return Err(error);
        }
    };
    if !caps.has_idle {
        return Ok(IdleConnectionOutcome::NoIdleCapability);
    }

    let prefix = format!("{}:", config.account_id.0);
    let mut selected: Option<MailboxId> = None;

    loop {
        let watched = mailbox_rx.borrow_and_update().clone();
        let Some(path) = watched.0.strip_prefix(&prefix) else {
            // Can't happen in practice - every `MailboxId` in this codebase
            // is synthesized via `MailboxId::new(account_id, path)` - but if
            // it ever did, there's nothing sane to SELECT; wait for the next
            // change rather than erroring the whole connection out over it.
            if mailbox_rx.changed().await.is_err() {
                return Err(Error::LoginFailed("mailbox watch channel closed".to_string()));
            }
            continue;
        };
        if selected.as_ref() != Some(&watched) {
            session.select(path).await?;
            selected = Some(watched.clone());
            // Whatever the unsolicited channel held was about the previously
            // watched folder.
            take_mailbox_change(&session.unsolicited_responses);
        }

        // `Session::idle` consumes the session; keep a handle on its
        // unsolicited channel (clones share one queue). async-imap routes an
        // `EXISTS` that arrives while IDLE is starting (before `+ idling`) or
        // being torn down (during `DONE`) there instead of reporting it, and
        // the server never repeats it - see `take_mailbox_change`.
        let unsolicited = session.unsolicited_responses.clone();
        let mut handle = session.idle();
        handle.init().await?;
        if take_mailbox_change(&unsolicited) {
            let _ = idle_notify.send(watched.clone()).await;
            session = handle.done().await?;
            // Anything `DONE` itself brought in is covered by the push just
            // sent: the primary connection resyncs after it.
            take_mailbox_change(&unsolicited);
            continue;
        }
        let (wait_fut, stop_source) = handle.wait_with_timeout(IDLE_SLICE);
        // A mailbox switch mid-wait re-selects the new target on the next
        // loop iteration; dropping `wait_fut`/`stop_source` (via `select!`'s
        // implicit drop of the losing branch) cancels the IDLE wait
        // immediately, same as the primary connection's own race.
        let idle_result = tokio::select! {
            r = wait_fut => Some(r),
            changed = mailbox_rx.changed() => {
                if changed.is_err() {
                    return Err(Error::LoginFailed("mailbox watch channel closed".to_string()));
                }
                None
            }
        };
        drop(stop_source);
        session = handle.done().await?;
        // Drained on every path so it can't go stale; only a timeout wake
        // acts on it, since a change wake pushes regardless and a mailbox
        // switch makes it about a folder no longer being watched.
        let changed_during_done = take_mailbox_change(&unsolicited);

        match idle_result {
            None => {}
            Some(Ok(async_imap::extensions::idle::IdleResponse::Timeout)) => {
                if changed_during_done {
                    let _ = idle_notify.send(watched.clone()).await;
                }
            }
            Some(Ok(_)) => {
                let _ = idle_notify.send(watched.clone()).await;
            }
            Some(Err(e)) => return Err(Error::Imap(e)),
        }
    }
}

/// Splits `uids` into one or more IMAP sequence-set strings (`1,3,5` or
/// `1:5,9:12`) that are safe to put on a single command line. Sorts and
/// dedups first (callers hand over `HashSet`-derived data), then range-
/// compresses contiguous runs into `a:b` pairs (RFC 3501 §6.4.8) and flushes
/// a chunk before its rendered length would exceed `UID_SET_BYTE_BUDGET` - so
/// a dense big folder collapses to one short `1:<n>` command while a sparse
/// UID space still chunks into lines servers will accept. Returns nothing
/// for an empty input; callers loop over zero chunks and send no command.
fn uid_set_chunks(uids: &[Uid]) -> Vec<String> {
    let mut sorted: Vec<u32> = uids.iter().map(|u| u.0).collect();
    sorted.sort_unstable();
    sorted.dedup();

    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut iter = sorted.into_iter().peekable();
    while let Some(first) = iter.next() {
        let mut run_end = first;
        while iter.peek().is_some_and(|&next| next == run_end.saturating_add(1)) {
            run_end = iter.next().expect("peeked value is present");
        }
        let token = if run_end > first { format!("{first}:{run_end}") } else { first.to_string() };
        if !current.is_empty() && current.len() + token.len() + 1 > UID_SET_BYTE_BUDGET {
            chunks.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(',');
        }
        current.push_str(&token);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Issues `STORE +FLAGS.SILENT` / `STORE -FLAGS.SILENT` for raw flag atoms
/// on `uids` (one or many) in the currently selected mailbox. `.SILENT` so the
/// server doesn't echo an untagged FETCH per affected message: the caller
/// already knows the resulting flag set (it applies the same add/remove to
/// its cached summary), and the next `sync_mailbox` re-reads the real flags
/// from the server regardless.
///
/// Add and remove are two separate STOREs because IMAP has no combined form;
/// an empty side is skipped rather than sent as an empty flag list, which
/// servers are entitled to reject.
async fn store_raw_flags(session: &mut Session<SessionStream>, uids: &[Uid], add: &[String], remove: &[String]) -> Result<()> {
    let uid_chunks = uid_set_chunks(uids);
    for (op, flags) in [('+', add), ('-', remove)] {
        if flags.is_empty() {
            continue;
        }
        let list = flags.join(" ");
        let query = format!("{op}FLAGS.SILENT ({list})");
        for uid_set in &uid_chunks {
            let _: Vec<_> = session.uid_store(uid_set, &query).await?.try_collect().await?;
        }
    }
    Ok(())
}

/// `store_raw_flags` for system flags: maps each `SystemFlagBit` to its IMAP
/// atom and delegates.
async fn store_flags(session: &mut Session<SessionStream>, uids: &[Uid], add: &[SystemFlagBit], remove: &[SystemFlagBit]) -> Result<()> {
    let add = add.iter().map(|f| f.as_imap_flag().to_string()).collect::<Vec<_>>();
    let remove = remove.iter().map(|f| f.as_imap_flag().to_string()).collect::<Vec<_>>();
    store_raw_flags(session, uids, &add, &remove).await
}

/// A keyword atom must be non-empty, not start with `\` (that's a flag), and
/// contain none of the characters RFC 3501 reserves for flag-list
/// punctuation: spaces, control characters, and `( ) { } % * " \`. Lookout's
/// own tag keys are sanitized into this shape at creation (see
/// `lookout_core::sanitize_tag_key`); this guard just keeps an arbitrary
/// atom from ever reaching the wire.
fn valid_keyword_atom(keyword: &str) -> bool {
    !keyword.is_empty()
        && !keyword.starts_with('\\')
        && keyword
            .chars()
            .all(|c| c.is_ascii_graphic() && !matches!(c, '(' | ')' | '{' | '}' | '%' | '*' | '"' | '\\'))
}

/// Moves `uids` (one or many) from the currently selected mailbox into the
/// account's mailbox with special-use role `role`, via IMAP MOVE (RFC 6851)
/// if the server advertises it, else COPY + STORE `\Deleted` + EXPUNGE.
async fn move_message_to_role(
    session: &mut Session<SessionStream>,
    folders: &[Mailbox],
    account_id: &AccountId,
    uids: &[Uid],
    role: MailboxRole,
    has_move: bool,
    has_uidplus: bool,
) -> Result<(MailboxId, Vec<(Uid, Uid)>)> {
    let Some(target) = folders.iter().find(|m| m.role == role) else {
        return Err(Error::NoSuchFolder(role));
    };
    let Some(path) = target.id.0.strip_prefix(&format!("{}:", account_id.0)) else {
        return Ok((target.id.clone(), Vec::new()));
    };
    let moved = move_uids_to_path(session, uids, path, has_move, has_uidplus).await?;
    Ok((target.id.clone(), moved))
}

/// The IMAP move itself, shared by the role-based (`MoveMessages`) and
/// explicit-target (`MoveMessagesTo`) paths: one MOVE over the joined UID
/// set (RFC 6851) when the server advertises it, else COPY + STORE
/// `\Deleted` + EXPUNGE. `has_move`/`has_uidplus` come from the single
/// post-login `CAPABILITY` fetch, never a per-batch round trip.
///
/// A server's `OK` is not proof the source lost the messages. Gmail accepts
/// `UID MOVE`/`STORE`+`EXPUNGE` while treating both as label changes, and has
/// been seen to return success without removing the source label (INBOX in
/// particular). Trusting that OK is what left a dragged message in both
/// folders: the app dropped it from its cache, then its own post-move resync
/// read it straight back from the server. Every move is therefore verified
/// with a `UID SEARCH` in the source; any survivors are copied to the target
/// (so a source deletion can never lose a message a partially-failed MOVE
/// left behind) and then explicitly deleted, and only a genuinely clean
/// source counts as a move - a source that still holds them is an error, so
/// the caller reports failure instead of lying about it.
///
/// Returns the `(source UID, destination UID)` pairs the server reported in
/// its `COPYUID` response codes (RFC 4315) - what lets `RevertMove` find the
/// messages again for undo. Empty when the server doesn't send them.
async fn move_uids_to_path(session: &mut Session<SessionStream>, uids: &[Uid], path: &str, has_move: bool, has_uidplus: bool) -> Result<Vec<(Uid, Uid)>> {
    let mut moved = Vec::new();
    if has_move {
        for uid_set in &uid_set_chunks(uids) {
            if let Some(copy_uid) = session.uid_mv_mapped(uid_set, path).await? {
                moved.extend(copy_uid.pairs.into_iter().map(|(from, to)| (Uid(from), Uid(to))));
            }
        }
    } else {
        moved = copy_uids_to_path(session, uids, path).await?;
        delete_uids_from_selected(session, uids, has_uidplus).await?;
    }
    let remaining = uids_still_present(session, uids).await?;
    if !remaining.is_empty() {
        tracing::warn!(
            count = remaining.len(),
            "server accepted the move but left messages in the source; removing them explicitly"
        );
        if has_move {
            // The server acknowledged `MOVE` without removing the source.
            // Copy first: RFC 6851 lets a partially failed message be
            // "unaffected" (not copied at all), so deleting blind could lose
            // it. On Gmail, whose label model is why this path exists, a copy
            // to a label the message already carries is a no-op.
            moved.extend(copy_uids_to_path(session, &remaining, path).await?);
        }
        delete_uids_from_selected(session, &remaining, has_uidplus).await?;
        let still = uids_still_present(session, &remaining).await?;
        if !still.is_empty() {
            return Err(Error::Imap(async_imap::error::Error::No(format!(
                "{} message(s) are still in the source folder after the move",
                still.len()
            ))));
        }
    }
    Ok(moved)
}

/// Marks `uids` `\Deleted` in the currently selected mailbox and expunges
/// them - the source half of a move, used by the COPY fallback (servers
/// without RFC 6851 MOVE) and to retry a `MOVE` the server acknowledged but
/// didn't apply. One transaction per UID set: a large sparse batch is several
/// STORE/EXPUNGE pairs rather than one oversized command line.
async fn delete_uids_from_selected(session: &mut Session<SessionStream>, uids: &[Uid], has_uidplus: bool) -> Result<()> {
    if uids.is_empty() {
        return Ok(());
    }
    let uid_chunks = uid_set_chunks(uids);
    for uid_set in &uid_chunks {
        let _: Vec<_> = session.uid_store(uid_set, "+FLAGS (\\Deleted)").await?.try_collect().await?;
    }
    if has_uidplus {
        for uid_set in &uid_chunks {
            let _: Vec<_> = session.uid_expunge(uid_set).await?.try_collect().await?;
        }
    } else {
        // NB: expunges every \Deleted-flagged message in the currently
        // selected mailbox, not just this batch - a documented, accepted
        // simplification since nothing else in this crate ever sets
        // \Deleted, used only when the server lacks UIDPLUS.
        let _: Vec<_> = session.expunge().await?.try_collect().await?;
    }
    Ok(())
}

/// Which of `uids` the currently selected mailbox still contains, ascending.
/// One `UID SEARCH UID` per set chunk; the post-move check for servers whose
/// `OK` didn't mean what it said.
async fn uids_still_present(session: &mut Session<SessionStream>, uids: &[Uid]) -> Result<Vec<Uid>> {
    let mut present: HashSet<u32> = HashSet::new();
    for uid_set in &uid_set_chunks(uids) {
        present.extend(session.uid_search(format!("UID {uid_set}")).await?);
    }
    let mut found: Vec<Uid> = uids.iter().copied().filter(|uid| present.contains(&uid.0)).collect();
    found.sort_by_key(|uid| uid.0);
    found.dedup();
    Ok(found)
}

/// `UID COPY` of `uids` from the *currently selected* mailbox into `path`,
/// one command per UID-set chunk - the Copy ▸ path (`CopyMessagesTo`) and the
/// first half of a MOVE on servers without RFC 6851. Returns the `(source
/// UID, copy UID)` pairs from the `COPYUID` response codes (RFC 4315); empty
/// when the server doesn't send them.
async fn copy_uids_to_path(session: &mut Session<SessionStream>, uids: &[Uid], path: &str) -> Result<Vec<(Uid, Uid)>> {
    let mut copied = Vec::new();
    for uid_set in &uid_set_chunks(uids) {
        if let Some(copy_uid) = session.uid_copy_mapped(uid_set, path).await? {
            copied.extend(copy_uid.pairs.into_iter().map(|(from, to)| (Uid(from), Uid(to))));
        }
    }
    Ok(copied)
}

/// How many moved messages `MoveLedger` remembers. Undo is only offered for
/// a few seconds after a move, so this only has to outlast a burst of moves.
const MOVE_LEDGER_CAPACITY: usize = 2048;

/// What `MoveLedger` remembers about one moved message.
#[derive(Debug, Clone, PartialEq)]
struct MovedMessage {
    /// The mailbox it was moved to.
    to: MailboxId,
    /// Its UID there, from the move's `COPYUID` (`None` without UIDPLUS).
    new_uid: Option<Uid>,
    /// Its `Message-ID` (bare), from the cached envelope, for finding it by
    /// search when there's no `new_uid` (or it has gone stale).
    message_id: Option<String>,
    /// The lowest UID it can have in `to` - the destination's `UIDNEXT`
    /// before a copy - so a `Message-ID` search never picks a message that
    /// was there beforehand (the original, for a copy). `None` for moves.
    floor: Option<Uid>,
}

/// Where the messages this session moved ended up, keyed by `(source
/// mailbox, source UID)`. A MOVE renumbers each message in its destination,
/// so this is how `RevertMove` (undo) finds them again: by the `COPYUID` UID
/// when the server reported one, else by `Message-ID`. Lives for the whole
/// account session (across reconnects), bounded by [`MOVE_LEDGER_CAPACITY`]
/// with the oldest entries evicted first.
#[derive(Default)]
struct MoveLedger {
    entries: HashMap<(MailboxId, Uid), MovedMessage>,
    order: VecDeque<(MailboxId, Uid)>,
}

impl MoveLedger {
    /// Records that `uids` moved from `from` to `to`; `moved` is the
    /// `COPYUID` pairing (possibly empty) and `message_ids` the cached
    /// `Message-ID`s by source UID.
    fn record(&mut self, from: &MailboxId, to: &MailboxId, uids: &[Uid], moved: &[(Uid, Uid)], message_ids: &HashMap<Uid, String>) {
        self.record_above(from, to, uids, moved, message_ids, None);
    }

    /// `record` for a copy: `floor` is `to`'s `UIDNEXT` before the copy,
    /// below which a `Message-ID` search must not look (see
    /// [`MovedMessage::floor`]).
    fn record_above(&mut self, from: &MailboxId, to: &MailboxId, uids: &[Uid], moved: &[(Uid, Uid)], message_ids: &HashMap<Uid, String>, floor: Option<Uid>) {
        let new_uids: HashMap<Uid, Uid> = moved.iter().copied().collect();
        for &uid in uids {
            let entry = MovedMessage {
                to: to.clone(),
                new_uid: new_uids.get(&uid).copied(),
                message_id: message_ids.get(&uid).cloned(),
                floor,
            };
            if entry.new_uid.is_none() && entry.message_id.is_none() {
                continue;
            }
            let key = (from.clone(), uid);
            if self.entries.insert(key.clone(), entry).is_none() {
                self.order.push_back(key);
            }
        }
        while self.order.len() > MOVE_LEDGER_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }

    /// Whether any of `uids` in `from` was last recorded moving to `to` -
    /// how `UnsnoozeMessages` tells a server-side snooze (moved to Scheduled,
    /// item 1.15) from a local-only one.
    fn moved_any(&self, from: &MailboxId, uids: &[Uid], to: &MailboxId) -> bool {
        uids.iter().any(|&uid| self.entries.get(&(from.clone(), uid)).is_some_and(|entry| entry.to == *to))
    }

    /// What was recorded for the message that was `uid` in `from`, if its
    /// last recorded move went to `to`, forgetting the entry.
    fn take(&mut self, from: &MailboxId, uid: Uid, to: &MailboxId) -> Option<MovedMessage> {
        let key = (from.clone(), uid);
        if self.entries.get(&key).is_none_or(|entry| entry.to != *to) {
            return None;
        }
        self.order.retain(|k| k != &key);
        self.entries.remove(&key)
    }
}

/// What the move paths read from the cache before a move drops the messages:
/// their bare `Message-ID`s (what `MoveLedger`'s undo lookup is keyed by) and
/// how many of them were unread (what `apply_move_unread_delta` patches the
/// folder list with).
struct CachedMoveInfo {
    message_ids: HashMap<Uid, String>,
    unread: u32,
}

/// The cached `Message-ID`s (bare) of `uids` in `mailbox` plus their unread
/// tally, read before a move drops them from the cache.
async fn cached_move_info(cache: &CacheHandle, mailbox: &MailboxId, uids: &[Uid]) -> CachedMoveInfo {
    let summaries = cache_op(cache, {
        let mailbox = mailbox.clone();
        let uids = uids.to_vec();
        move |c| c.load_summaries(&mailbox, &uids)
    })
    .await
    .and_then(|r| r.ok())
    .unwrap_or_default();
    let mut info = CachedMoveInfo {
        message_ids: HashMap::new(),
        unread: 0,
    };
    for (uid, summary) in summaries {
        if summary.is_unread() {
            info.unread += 1;
        }
        if let Some(id) = summary.message_id {
            let id = id.trim().trim_matches(|c| c == '<' || c == '>').to_string();
            if !id.is_empty() {
                info.message_ids.insert(uid, id);
            }
        }
    }
    info
}

/// Patches the folder list's unread counts the moment a move succeeds, so the
/// sidebar badges track the messages the user just watched leave (or arrive)
/// instead of waiting out the STATUS round trips every move path runs next -
/// the same best-effort contract as `StoreFlags`' patch above. The STATUS
/// refresh that follows still overwrites this with the server's number, so a
/// miscount (a concurrent arrival, a message the cache didn't have) costs a
/// brief blink, never a stale count that sticks. `unread_before` is how many
/// moved messages were unread in the source; `unread_arrived` how many land
/// unread - the same number for a plain move, every message for
/// `wake_scheduled_uids` (it strips `\Seen`, so read ones arrive unread too).
/// Returns whether a count changed; the caller only publishes then.
fn apply_move_unread_delta(folders: &mut [Mailbox], source: &MailboxId, dest: Option<&MailboxId>, unread_before: u32, unread_arrived: u32) -> bool {
    let mut changed = false;
    for folder in folders.iter_mut() {
        if folder.id == *source {
            let next = folder.unread.saturating_sub(unread_before);
            changed |= next != folder.unread;
            folder.unread = next;
        } else if dest == Some(&folder.id) {
            let next = folder.unread.saturating_add(unread_arrived);
            changed |= next != folder.unread;
            folder.unread = next;
        }
    }
    changed
}

/// Finds, in the *currently selected* mailbox (`moved_to`), the messages
/// `RevertMove` should put back: the `COPYUID` UIDs the ledger recorded for
/// them (kept only if they still exist - one `UID SEARCH UID` round trip),
/// else a `HEADER Message-Id` search per message whose id was cached. A
/// search matching several copies picks the newest (highest UID) not
/// already chosen.
async fn resolve_moved_uids(session: &mut Session<SessionStream>, ledger: &mut MoveLedger, moved_from: &MailboxId, moved_to: &MailboxId, uids: &[Uid]) -> Result<Vec<Uid>> {
    let recorded: Vec<MovedMessage> = uids.iter().filter_map(|&uid| ledger.take(moved_from, uid, moved_to)).collect();
    let candidates: Vec<Uid> = recorded.iter().filter_map(|m| m.new_uid).collect();
    let mut present: HashSet<u32> = HashSet::new();
    for uid_set in uid_set_chunks(&candidates) {
        present.extend(session.uid_search(format!("UID {uid_set}")).await?);
    }
    let mut resolved: Vec<Uid> = Vec::new();
    for moved in recorded {
        if let Some(uid) = moved.new_uid.filter(|uid| present.contains(&uid.0)) {
            resolved.push(uid);
            continue;
        }
        let Some(message_id) = moved.message_id else { continue };
        let header = format!("HEADER Message-Id {}", imap_quote(&format!("<{message_id}>")));
        let query = match moved.floor {
            Some(floor) => format!("UID {}:* {header}", floor.0),
            None => header,
        };
        // `n:*` still matches the highest UID when every UID is below `n`
        // (RFC 3501 §6.4.8), hence the floor is re-checked on the results.
        let found = session.uid_search(query).await?;
        let above_floor = |uid: &Uid| moved.floor.is_none_or(|floor| uid.0 >= floor.0);
        if let Some(uid) = found.into_iter().map(Uid).filter(|uid| above_floor(uid) && !resolved.contains(uid)).max_by_key(|uid| uid.0) {
            resolved.push(uid);
        }
    }
    Ok(resolved)
}

/// Best-effort `APPEND` of a just-sent raw message to the account's Sent
/// mailbox (if one was identified in `folders`) so it shows up in the Sent
/// view - IMAP has no server-side "file to Sent on submit" the way JMAP's
/// EmailSubmission does. Returns the Sent mailbox's id when the APPEND
/// actually landed, so the caller can resync it; archiving is best-effort, but
/// the resync must not run against a mailbox nothing was appended to.
async fn archive_sent_message(session: &mut Session<SessionStream>, folders: &[Mailbox], account_id: &AccountId, raw: &[u8]) -> Option<MailboxId> {
    let sent = folders.iter().find(|m| matches!(m.role, lookout_core::MailboxRole::Sent))?;
    let Some(path) = sent.id.0.strip_prefix(&format!("{}:", account_id.0)) else {
        tracing::warn!("Sent mailbox id has an unexpected prefix; sent message not archived");
        return None;
    };
    if let Err(e) = session.append(path, Some("(\\Seen)"), None, raw).await {
        tracing::warn!("message was sent but APPEND to Sent failed: {e}");
        return None;
    }
    Some(sent.id.clone())
}

/// The delay before retrying a failed outbox send, after `attempts` failed
/// tries: a minute, doubling per attempt, capped at an hour.
fn outbox_retry_delay(attempts: u32) -> chrono::Duration {
    let shift = attempts.saturating_sub(1).min(6);
    chrono::Duration::seconds(60i64.saturating_mul(1i64 << shift).min(60 * 60))
}

/// Caps an IDLE slice so a due (or soon-due) outbox send wakes the session
/// instead of waiting out the keepalive. A time already due collapses to a
/// short floor so the next iteration drains promptly without busy-looping.
fn cap_slice_for_outbox(requested: Duration, next_due: Option<chrono::DateTime<chrono::Utc>>, now: chrono::DateTime<chrono::Utc>) -> Duration {
    let Some(due) = next_due else {
        return requested;
    };
    let until = (due - now).num_seconds().max(0) as u64;
    requested.min(Duration::from_secs(until.max(1))).max(Duration::from_millis(250))
}

/// How often the Scheduled folder is rescanned for snoozes made by another
/// Lookout install (item 1.15), which this connection otherwise never hears
/// about - IDLE only watches the open folder.
const SCHEDULED_RESCAN: chrono::Duration = chrono::Duration::minutes(15);

/// The account's top-level "Scheduled" folder (item 1.15 / §4.2: where
/// snoozed mail waits, new Outlook's name for it) from the latest folder
/// list, matched case-insensitively, as `(path, id)`.
fn scheduled_folder(folders: &[Mailbox], account_id: &AccountId) -> Option<(String, MailboxId)> {
    let prefix = format!("{}:", account_id.0);
    folders.iter().find_map(|m| {
        let path = m.id.0.strip_prefix(&prefix)?;
        path.eq_ignore_ascii_case(lookout_core::SCHEDULED_FOLDER_NAME).then(|| (path.to_string(), m.id.clone()))
    })
}

/// One message waiting in the Scheduled folder: its UID there, its wake time
/// and the snooze keyword(s) carrying it.
#[derive(Debug, Clone, PartialEq)]
struct ScheduledItem {
    uid: Uid,
    until: chrono::DateTime<chrono::Utc>,
    keywords: Vec<String>,
}

/// The items due to wake at `now`, and the earliest wake time left after
/// them (`None` when nothing else is waiting). Pure, so the wake schedule is
/// unit-testable.
fn due_wakes(items: &[ScheduledItem], now: chrono::DateTime<chrono::Utc>) -> (Vec<ScheduledItem>, Option<chrono::DateTime<chrono::Utc>>) {
    let (due, waiting): (Vec<_>, Vec<_>) = items.iter().cloned().partition(|item| item.until <= now);
    (due, waiting.iter().map(|item| item.until).min())
}

/// The earliest of several optional due times.
fn earliest(times: impl IntoIterator<Item = Option<chrono::DateTime<chrono::Utc>>>) -> Option<chrono::DateTime<chrono::Utc>> {
    times.into_iter().flatten().min()
}

/// SELECTs the Scheduled folder at `path` and reports whether it can store
/// Lookout's wake-time keyword: its `PERMANENTFLAGS` must include `\*`.
/// Servers without it (Exchange IMAP, typically) keep snoozes local.
/// SELECTs `path` and reports whether its `PERMANENTFLAGS` include `\*`, i.e.
/// whether custom keywords stored there persist (Exchange IMAP's don't).
async fn select_accepting_keywords(session: &mut Session<SessionStream>, path: &str) -> Result<bool> {
    let mailbox = session.select(path).await?;
    Ok(mailbox.permanent_flags.iter().any(|flag| matches!(flag, async_imap::types::Flag::MayCreate)))
}

/// The snooze keywords on `uids` in the SELECTed mailbox, per UID.
async fn snooze_keywords_by_uid(session: &mut Session<SessionStream>, uids: &[Uid]) -> Result<Vec<(Uid, Vec<String>)>> {
    keywords_by_uid(session, uids, |keywords| lookout_core::snooze_keywords(keywords)).await
}

/// The follow-up flag keywords on `uids` in the SELECTed mailbox, per UID.
async fn flag_keywords_by_uid(session: &mut Session<SessionStream>, uids: &[Uid]) -> Result<Vec<(Uid, Vec<String>)>> {
    keywords_by_uid(session, uids, |keywords| lookout_core::flag_keywords(keywords)).await
}

/// The keywords `pick` selects from each of `uids` in the SELECTed mailbox.
async fn keywords_by_uid(session: &mut Session<SessionStream>, uids: &[Uid], pick: impl Fn(&std::collections::BTreeSet<String>) -> Vec<String>) -> Result<Vec<(Uid, Vec<String>)>> {
    let mut found = Vec::new();
    for uid_set in uid_set_chunks(uids) {
        let fetches: Vec<Fetch> = session.uid_fetch(uid_set, "FLAGS").await?.try_collect().await?;
        for fetch in &fetches {
            let Some(uid) = fetch.uid else { continue };
            let (_, keywords) = flags_from_fetch(fetch);
            found.push((Uid(uid), pick(&keywords)));
        }
    }
    Ok(found)
}

/// Every snoozed message in the SELECTed Scheduled folder (one `UID SEARCH
/// ALL` plus a `FLAGS` fetch). Messages there without a readable wake keyword
/// (put there by Outlook, or by hand) are left alone.
async fn scan_scheduled(session: &mut Session<SessionStream>) -> Result<Vec<ScheduledItem>> {
    let mut uids: Vec<Uid> = session.uid_search("ALL").await?.into_iter().map(Uid).collect();
    uids.sort_by_key(|uid| uid.0);
    let found = snooze_keywords_by_uid(session, &uids).await?;
    Ok(found
        .into_iter()
        .filter_map(|(uid, keywords)| {
            let until = lookout_core::snooze_until_from_keywords(&keywords)?;
            Some(ScheduledItem { uid, until, keywords })
        })
        .collect())
}

/// Wakes `uids` in the SELECTed Scheduled folder: drops their snooze
/// keywords (`keywords`, plus whatever the server shows if empty) and
/// `\Seen`, so they come back unread, then moves them to the Inbox, as
/// Outlook returns snoozed mail (item 1.15).
async fn wake_scheduled_uids(session: &mut Session<SessionStream>, uids: &[Uid], keywords: &[String], has_move: bool, has_uidplus: bool) -> Result<()> {
    if uids.is_empty() {
        return Ok(());
    }
    let mut remove: Vec<String> = keywords.to_vec();
    if remove.is_empty() {
        remove = snooze_keywords_by_uid(session, uids).await?.into_iter().flat_map(|(_, k)| k).collect();
    }
    remove.sort();
    remove.dedup();
    remove.retain(|k| valid_keyword_atom(k));
    remove.push("\\Seen".to_string());
    store_raw_flags(session, uids, &[], &remove).await?;
    move_uids_to_path(session, uids, "INBOX", has_move, has_uidplus).await?;
    Ok(())
}

/// The account's Drafts folder path from the latest folder list, or `None`
/// if it has no Drafts mailbox (yet).
fn drafts_path<'a>(folders: &'a [Mailbox], account_id: &AccountId) -> Option<&'a str> {
    let drafts = folders.iter().find(|m| matches!(m.role, MailboxRole::Drafts))?;
    drafts.id.0.strip_prefix(&format!("{}:", account_id.0))
}

/// What a folder rename, move or delete does on the server, decided up front
/// from the folder list by [`plan_folder_change`] so the IMAP side is a plain
/// replay and the decision itself is unit-testable.
#[derive(Debug, Clone, PartialEq)]
enum FolderChange {
    /// `RENAME from_path to_path`; the folder's subtree moves with it.
    Rename {
        from: MailboxId,
        from_path: String,
        to_path: String,
        delimiter: char,
        to_trash: bool,
    },
    /// `DELETE` each path, deepest subfolder first (servers differ on whether
    /// deleting a parent takes its children with it, so they go explicitly).
    Delete {
        root: MailboxId,
        paths_deepest_first: Vec<String>,
        delimiter: char,
    },
}

impl FolderChange {
    fn root(&self) -> &MailboxId {
        match self {
            FolderChange::Rename { from, .. } => from,
            FolderChange::Delete { root, .. } => root,
        }
    }

    fn delimiter(&self) -> char {
        match self {
            FolderChange::Rename { delimiter, .. } | FolderChange::Delete { delimiter, .. } => *delimiter,
        }
    }

    /// The verb a failure toast uses ("Couldn't rename folder: ...").
    fn verb(&self) -> &'static str {
        match self {
            FolderChange::Rename { to_trash: true, .. } => "delete",
            FolderChange::Rename { .. } => "rename",
            FolderChange::Delete { .. } => "delete",
        }
    }
}

/// Decides what a `RenameMailbox`/`MoveMailbox`/`DeleteMailbox` command
/// does, or why it can't - the special folders (Inbox, Sent, Trash, ...) are
/// never renamed, moved or deleted, and a folder can't move into itself.
/// `Ok(None)` is a no-op (renaming or moving a folder to where it already is).
fn plan_folder_change(command: &AccountCommand, account_id: &AccountId, folders: &[Mailbox]) -> std::result::Result<Option<FolderChange>, String> {
    use crate::mailbox_name::{is_same_or_descendant, leaf, mailbox_path, renamed_path, top_level_prefix, trash_target_path};
    let target = match command {
        AccountCommand::RenameMailbox { mailbox, .. } | AccountCommand::MoveMailbox { mailbox, .. } | AccountCommand::DeleteMailbox { mailbox } => mailbox,
        _ => return Ok(None),
    };
    let folder = folders.iter().find(|m| &m.id == target).ok_or("the folder no longer exists")?;
    if folder.role != MailboxRole::Custom {
        return Err(format!("{} is a special folder", folder.name));
    }
    let from_path = mailbox_path(account_id, &folder.id).ok_or("the folder belongs to another account")?.to_string();
    let delimiter = folder.delimiter;
    let rename = |to_path: String, to_trash: bool| {
        (to_path != from_path).then(|| FolderChange::Rename {
            from: folder.id.clone(),
            from_path: from_path.clone(),
            to_path,
            delimiter,
            to_trash,
        })
    };
    match command {
        AccountCommand::RenameMailbox { new_name, .. } => {
            let new_name = new_name.trim();
            if new_name.is_empty() {
                return Err("the name can't be empty".to_string());
            }
            if new_name.contains(delimiter) {
                return Err(format!("the name can't contain \"{delimiter}\""));
            }
            Ok(rename(renamed_path(&from_path, delimiter, new_name), false))
        }
        AccountCommand::MoveMailbox { new_parent, .. } => {
            let raw_leaf = leaf(&from_path, delimiter);
            let to_path = match new_parent {
                Some(parent) => {
                    if is_same_or_descendant(parent, &folder.id, delimiter) {
                        return Err("a folder can't be moved into itself".to_string());
                    }
                    let parent_path = mailbox_path(account_id, parent).ok_or("the destination belongs to another account")?;
                    format!("{parent_path}{delimiter}{raw_leaf}")
                }
                None => format!("{}{raw_leaf}", top_level_prefix(account_id, folders)),
            };
            Ok(rename(to_path, false))
        }
        AccountCommand::DeleteMailbox { .. } => {
            let trash = folders.iter().find(|m| m.role == MailboxRole::Trash);
            if let Some(trash) = trash.filter(|t| !is_same_or_descendant(&folder.id, &t.id, delimiter)) {
                let trash_path = mailbox_path(account_id, &trash.id).ok_or("the Trash folder belongs to another account")?;
                let existing: Vec<&str> = folders.iter().filter_map(|m| mailbox_path(account_id, &m.id)).collect();
                return Ok(rename(trash_target_path(trash_path, delimiter, leaf(&from_path, delimiter), &existing), true));
            }
            let mut paths: Vec<String> = folders
                .iter()
                .filter(|m| is_same_or_descendant(&m.id, &folder.id, delimiter))
                .filter_map(|m| mailbox_path(account_id, &m.id).map(str::to_string))
                .collect();
            paths.sort_by_key(|path| std::cmp::Reverse(path.matches(delimiter).count()));
            Ok(Some(FolderChange::Delete {
                root: folder.id.clone(),
                paths_deepest_first: paths,
                delimiter,
            }))
        }
        _ => Ok(None),
    }
}

/// The wire path a `CreateMailbox { parent, name }` creates, or why it can't.
fn plan_create_mailbox(parent: Option<&MailboxId>, name: &str, account_id: &AccountId, folders: &[Mailbox]) -> std::result::Result<String, String> {
    use crate::mailbox_name::{child_path, mailbox_path, top_level_prefix};
    let name = name.trim();
    if name.is_empty() {
        return Err("the name can't be empty".to_string());
    }
    let (parent_path, delimiter) = match parent {
        Some(parent) => {
            let folder = folders.iter().find(|m| &m.id == parent).ok_or("the parent folder no longer exists")?;
            if folder.flags.iter().any(|flag| flag.eq_ignore_ascii_case("NoInferiors")) {
                return Err(format!("{} can't hold subfolders", folder.name));
            }
            (Some(mailbox_path(account_id, parent).ok_or("the parent belongs to another account")?), folder.delimiter)
        }
        None => (None, folders.iter().find(|m| m.role == MailboxRole::Inbox).map_or('/', |inbox| inbox.delimiter)),
    };
    if name.contains(delimiter) {
        return Err(format!("the name can't contain \"{delimiter}\""));
    }
    let path = child_path(parent_path, &top_level_prefix(account_id, folders), delimiter, name);
    if folders.iter().any(|m| mailbox_path(account_id, &m.id) == Some(path.as_str())) {
        return Err(format!("a folder called \"{name}\" already exists there"));
    }
    Ok(path)
}

/// Replays a [`FolderChange`] against the server.
async fn apply_folder_change(session: &mut Session<SessionStream>, change: &FolderChange) -> Result<()> {
    match change {
        FolderChange::Rename { from_path, to_path, .. } => {
            session.rename(from_path, to_path).await?;
            // A renamed folder keeps its subscription on most servers, but
            // some (RFC 3501 leaves it open) drop it - and an unsubscribed
            // folder vanishes from clients that list subscriptions only.
            let _ = session.subscribe(to_path).await;
        }
        FolderChange::Delete { paths_deepest_first, .. } => {
            for path in paths_deepest_first {
                session.delete(path).await?;
                let _ = session.unsubscribe(path).await;
            }
        }
    }
    Ok(())
}

/// Marks every unread message in the *currently selected* mailbox `\Seen`:
/// the server side of `AccountCommand::MarkMailboxRead`. Searches for the
/// unseen uids first (rather than a blind `1:*`, which some servers reject
/// on an empty mailbox) and stores them in command-line-safe chunks. Returns
/// how many messages it marked.
async fn mark_mailbox_read(session: &mut Session<SessionStream>) -> Result<u32> {
    let uids: Vec<Uid> = session.uid_search("UNSEEN").await?.into_iter().map(Uid).collect();
    for uid_set in &uid_set_chunks(&uids) {
        let _: Vec<_> = session.uid_store(uid_set, "+FLAGS.SILENT (\\Seen)").await?.try_collect().await?;
    }
    Ok(uids.len() as u32)
}

/// Permanently removes every message in the *currently selected* mailbox -
/// the server side of `AccountCommand::EmptyMailbox`. `UID SEARCH ALL` +
/// STORE `\Deleted` + EXPUNGE, reusing the same wire pattern as
/// `purge_by_message_id`. Returns the UIDs that were flagged and expunged
/// (empty when the folder is already empty, with no round trips beyond the
/// search).
///
/// Only the *searched* set is flagged, never the whole mailbox (`1:*`): a
/// message delivered between the search and the STORE - exactly the misfiled
/// legitimate mail a "Empty Junk" confirmation is likely to race - must not
/// be deleted unseen. The snapshot is compressed into UID ranges with
/// [`uid_set_chunks`], so a big folder stays inside the server's command-line
/// limit without reaching past the snapshot. On a non-UIDPLUS server the
/// whole-mailbox `EXPUNGE` is still safe: only the snapshot's UIDs carry
/// `\Deleted`.
async fn empty_mailbox(session: &mut Session<SessionStream>, has_uidplus: bool) -> Result<Vec<Uid>> {
    let uids: Vec<Uid> = session.uid_search("ALL").await?.into_iter().map(Uid).collect();
    if uids.is_empty() {
        return Ok(uids);
    }
    let chunks = uid_set_chunks(&uids);
    for uid_set in &chunks {
        let _: Vec<_> = session.uid_store(uid_set, "+FLAGS.SILENT (\\Deleted)").await?.try_collect().await?;
    }
    if has_uidplus {
        for uid_set in &chunks {
            let _: Vec<_> = session.uid_expunge(uid_set).await?.try_collect().await?;
        }
    } else {
        let _: Vec<_> = session.expunge().await?.try_collect().await?;
    }
    Ok(uids)
}

/// Permanently removes every message in the *currently selected* mailbox
/// whose `Message-ID` header equals `message_id` (bare id, no brackets).
/// `UID SEARCH HEADER` + `\Deleted` + expunge rather than MOVE so it works
/// on servers without RFC 6851. On a UIDPLUS server (RFC 4315) the expunge
/// is a targeted `UID EXPUNGE` over just the uids just flagged; otherwise it
/// falls back to a whole-mailbox `EXPUNGE` - the everything-`\Deleted`
/// caveat from `move_uids_to_path` applies to that fallback only, and is
/// harmless here because this crate only ever sets `\Deleted` on the uids it
/// just flagged.
async fn purge_by_message_id(session: &mut Session<SessionStream>, message_id: &str, has_uidplus: bool) -> Result<()> {
    let uids: Vec<Uid> = session.uid_search(format!("HEADER Message-Id <{message_id}>")).await?.into_iter().map(Uid).collect();
    if uids.is_empty() {
        return Ok(());
    }
    let chunks = uid_set_chunks(&uids);
    for uid_set in &chunks {
        let _: Vec<_> = session.uid_store(uid_set, "+FLAGS.SILENT (\\Deleted)").await?.try_collect().await?;
    }
    if has_uidplus {
        for uid_set in &chunks {
            let _: Vec<_> = session.uid_expunge(uid_set).await?.try_collect().await?;
        }
    } else {
        let _: Vec<_> = session.expunge().await?.try_collect().await?;
    }
    Ok(())
}

/// Permanently removes the single message `uid` from the *currently selected*
/// mailbox (`\Deleted` + expunge) - the exact-target counterpart of
/// `purge_by_message_id`, used for the first save of a reopened draft (whose
/// UID is known, and whose `Message-ID` may be missing on foreign drafts).
/// Same UIDPLUS caveat as `purge_by_message_id`'s non-UIDPLUS fallback.
async fn purge_uid(session: &mut Session<SessionStream>, uid: Uid, has_uidplus: bool) -> Result<()> {
    purge_uids(session, &[uid], has_uidplus).await
}

/// Permanently removes `uids` from the *currently selected* mailbox - the
/// batch form of `purge_uid`, used by `RevertCopy` to take back copies. Same
/// UIDPLUS caveat as `purge_by_message_id`'s non-UIDPLUS fallback.
async fn purge_uids(session: &mut Session<SessionStream>, uids: &[Uid], has_uidplus: bool) -> Result<()> {
    if uids.is_empty() {
        return Ok(());
    }
    let chunks = uid_set_chunks(uids);
    for uid_set in &chunks {
        let _: Vec<_> = session.uid_store(uid_set, "+FLAGS.SILENT (\\Deleted)").await?.try_collect().await?;
    }
    if has_uidplus {
        for uid_set in &chunks {
            let _: Vec<_> = session.uid_expunge(uid_set).await?.try_collect().await?;
        }
    } else {
        let _: Vec<_> = session.expunge().await?.try_collect().await?;
    }
    Ok(())
}

/// Saves `msg` as a draft: `APPEND`s the raw message to the account's
/// Drafts mailbox with `\Draft \Seen` flags (drafts must not show as
/// unread). `replace` names the previous copy to purge first so autosaves
/// update in place instead of accumulating - by `Message-ID` for a resave,
/// or by exact `(mailbox, uid)` for the first save of a reopened draft.
/// The saved raw message includes a `Bcc` header (see
/// `build_draft_raw_message`) so reopening the draft can restore its
/// blind-copy list. Accounts without a Drafts mailbox get one `CREATE`d -
/// servers aren't required to pre-create it, and refusing to autosave on
/// such an account would be a worse surprise than a new folder. Leaves the
/// session SELECTed on the Drafts mailbox; the caller re-selects the
/// user's folder. Returns the draft's `Message-ID`.
async fn save_draft(
    session: &mut Session<SessionStream>,
    folders: &[Mailbox],
    account_id: &AccountId,
    msg: ComposedMessage,
    replace: DraftReplace,
    has_uidplus: bool,
) -> Result<String> {
    let path = match drafts_path(folders, account_id) {
        Some(path) => path.to_string(),
        None => {
            tracing::debug!("no Drafts mailbox in folder list; creating one");
            // Tolerate a CREATE failure: the folder may exist server-side
            // already (created by another client since our last LIST, or
            // excluded from it) - the SELECT below is the real test.
            if let Err(e) = session.create("Drafts").await {
                tracing::debug!("CREATE Drafts failed (continuing, it may already exist): {e}");
            }
            "Drafts".to_string()
        }
    };
    // ByUid purges the source copy in its own mailbox before the append
    // below; the mailbox id carries the account prefix, which the wire path
    // doesn't take.
    if let DraftReplace::ByUid { mailbox, uid } = &replace {
        let source_path = mailbox.0.split_once(':').map(|(_, p)| p).unwrap_or(mailbox.0.as_str());
        session.select(source_path).await?;
        purge_uid(session, *uid, has_uidplus).await?;
    }
    let (raw, message_id, _) = build_draft_raw_message(&msg);
    session.select(&path).await?;
    if matches!(replace, DraftReplace::ByMessageId) {
        purge_by_message_id(session, &message_id, has_uidplus).await?;
    }
    session.append(&path, Some("(\\Draft \\Seen)"), None, raw.as_slice()).await?;
    Ok(message_id)
}

/// Deletes the draft stored under `message_id` from the account's Drafts
/// mailbox (a no-op when the account has no Drafts mailbox or the draft
/// isn't there). Leaves the session SELECTed on the Drafts mailbox; the
/// caller re-selects the user's folder.
async fn delete_draft(session: &mut Session<SessionStream>, folders: &[Mailbox], account_id: &AccountId, message_id: &str, has_uidplus: bool) -> Result<()> {
    let Some(path) = drafts_path(folders, account_id) else {
        return Ok(());
    };
    session.select(path).await?;
    purge_by_message_id(session, message_id, has_uidplus).await
}

/// Server capabilities detected once after login and cached for the
/// connection's whole lifetime (see `login`'s comment on why these are never
/// re-queried mid-session).
struct ServerCapabilities {
    has_move: bool,
    condstore: bool,
    has_list_status: bool,
    qresync: bool,
    has_uidplus: bool,
    /// RFC 2177 IDLE. Gates both the primary connection's own IDLE wait (a
    /// server lacking it falls back to a plain timed sleep) and whether the
    /// dedicated IDLE-only connection (`run_idle_supervisor`) is worth
    /// attempting at all.
    has_idle: bool,
    /// Whether the server advertises ManageSieve (an IMAP `SIEVE` / `SIEVE=`
    /// capability), so the Sieve rules backend has something to talk to
    /// (item 2.5). Advertised, not proven - the backend still degrades if the
    /// connection fails.
    sieve: bool,
}

/// Uploads a compiled Sieve script to the account's ManageSieve server
/// (item 2.5), making it Lookout's own active script. Requires STARTTLS
/// (see [`crate::managesieve::connect_starttls`]): a server that doesn't offer
/// the upgrade fails the upload rather than receiving the password in clear.
async fn upload_sieve_script(host: &str, username: &str, password: &str, script: &str) -> Result<()> {
    use crate::managesieve;
    let mut client = managesieve::connect_starttls(host, managesieve::DEFAULT_PORT).await?;
    client.authenticate_plain(username, password).await?;
    client.check_script(script).await?;
    client.put_script(crate::sieve::SCRIPT_NAME, script).await?;
    client.set_active(crate::sieve::SCRIPT_NAME).await?;
    let _ = client.logout().await;
    Ok(())
}

/// Asks the account's ManageSieve server which extensions it supports
/// (item 2.11's capability probe), on the same STARTTLS-only connection
/// [`upload_sieve_script`] uses.
async fn fetch_sieve_capabilities(host: &str, username: &str, password: &str) -> Result<crate::managesieve::SieveCapabilities> {
    use crate::managesieve;
    let mut client = managesieve::connect_starttls(host, managesieve::DEFAULT_PORT).await?;
    client.authenticate_plain(username, password).await?;
    let capabilities = client.capabilities().await?;
    let _ = client.logout().await;
    Ok(capabilities)
}

/// Whether an `AUTHENTICATE`/`LOGIN` failure was the server rejecting the
/// credential (rather than a network or protocol failure), so the cached
/// access token should be evicted before the next attempt.
fn is_authentication_rejection(error: &async_imap::error::Error) -> bool {
    matches!(
        error,
        async_imap::error::Error::Bad(_) | async_imap::error::Error::No(_) | async_imap::error::Error::Parse(async_imap::error::ParseError::Authentication(..))
    )
}

async fn login(config: &AccountConfig, credential: Credential) -> Result<(Session<SessionStream>, ServerCapabilities)> {
    let security = config.imap.security;
    tracing::debug!("login: connecting to {}:{} ({security:?})", config.imap.host, config.imap.port);
    let stream: SessionStream = match security {
        Security::ImplicitTls => Box::new(connect_tls(&config.imap.host, config.imap.port).await?),
        Security::StartTls | Security::Plain => Box::new(connect_plain(&config.imap.host, config.imap.port).await?),
    };
    let mut client = async_imap::Client::new(stream);
    client
        .read_response()
        .await?
        .ok_or_else(|| Error::LoginFailed("server closed before IMAP greeting".into()))?;
    if security == Security::StartTls {
        // Credentials go out only after the upgrade and certificate check
        // succeed; a refused STARTTLS fails the login instead of continuing
        // in plaintext. `into_inner` drops anything the server sent after
        // its OK, so nothing injected before the handshake is read as TLS-
        // protected (RFC 3501 §6.2.1).
        client.run_command_and_check_ok("STARTTLS", None).await?;
        let tls = tls_connect_over(client.into_inner(), &config.imap.host).await?;
        client = async_imap::Client::new(Box::new(tls) as SessionStream);
    }

    tracing::debug!("login: authenticating as {}", config.imap.username);
    let session = match credential {
        Credential::OAuth2AccessToken(token) => {
            let authenticator = XOAuth2Authenticator::new(&config.imap.username, token);
            client.authenticate("XOAUTH2", authenticator).await
        }
        Credential::Password(password) => client.login(&config.imap.username, password).await,
    };
    tracing::debug!("login: auth attempt complete, ok = {}", session.is_ok());
    let mut session = match session {
        Ok(session) => session,
        Err((error, _client)) if is_authentication_rejection(&error) => return Err(Error::AuthRejected(error.to_string())),
        Err((error, _client)) => return Err(Error::Imap(error)),
    };

    // Capabilities are stable for the connection's lifetime; read them once
    // after auth so every move batch doesn't re-issue a `CAPABILITY` round
    // trip to re-answer the same question.
    let capabilities = session.capabilities().await?;
    let has_move = capabilities.has_str("MOVE");
    let has_list_status = capabilities.has_str("LIST-STATUS");
    // UIDPLUS (RFC 4315): lets a targeted `UID EXPUNGE <uid-set>` remove just
    // the uids just flagged `\Deleted`, instead of the whole-mailbox
    // `EXPUNGE` every `\Deleted`-then-remove path here otherwise falls back
    // to (documented as "harmless" only because nothing else in this crate
    // sets `\Deleted` outside the uids it means to remove).
    let has_uidplus = capabilities.has_str("UIDPLUS");
    let has_idle = capabilities.has_str("IDLE");
    // ManageSieve is advertised either as a bare `SIEVE` atom or as `SIEVE=`
    // (with a value), depending on the server; `has_str` only matches the
    // bare form, so the iterator catches the parameterised one too.
    let sieve = capabilities.has_str("SIEVE")
        || capabilities
            .iter()
            .any(|cap| matches!(cap, async_imap::types::Capability::Atom(atom) if atom.len() > 6 && atom[..6].eq_ignore_ascii_case("SIEVE=")));
    tracing::debug!(has_move, has_list_status, has_uidplus, has_idle, sieve, "cached server capabilities after login");

    // CONDSTORE (RFC 7162): enables the per-mailbox `highest_modseq` bookkeeping
    // that incremental sync (`CHANGEDSINCE`) builds on. `ENABLE` applies to the
    // whole connection, so one post-auth command covers every later SELECT -
    // once enabled, each SELECT's OK response carries the folder's current
    // HIGHESTMODSEQ (parsed into `Mailbox::highest_modseq` by async-imap).
    // QRESYNC servers must support CONDSTORE too (RFC 7162 §4), so advertising
    // either capability is enough to ask. A rejection is not fatal: we just
    // fall back to full syncs - and crucially, `condstore` then reads *false*,
    // because a server that refuses `ENABLE CONDSTORE` must never be sent
    // `CHANGEDSINCE` or asked for `HIGHESTMODSEQ` (both are protocol errors on
    // a non-CONDSTORE connection).
    //
    // QRESYNC (RFC 7162 §4): when the server advertises it, also `ENABLE`
    // it so the delta sync's `SELECT ... (QRESYNC (modseq))` is legal. That
    // SELECT reports expunged UIDs via `VANISHED`, replacing the delta path's
    // `UID SEARCH ALL` membership pass. A rejection is a non-fatal downgrade:
    // `qresync` reads *false* and the delta path keeps using the search.
    // RFC 7162 §4 requires QRESYNC servers to support CONDSTORE too, so a
    // server that accepts QRESYNC but refuses CONDSTORE is a protocol
    // violation - `condstore` must stay false in that case (VANISHED and
    // `CHANGEDSINCE` are both CONDSTORE-only), so QRESYNC is only offered
    // once CONDSTORE actually enabled.
    let mut qresync = capabilities.has_str("QRESYNC");
    let mut condstore = capabilities.has_str("CONDSTORE") || qresync;
    if condstore {
        let enabled = if qresync { "ENABLE CONDSTORE QRESYNC" } else { "ENABLE CONDSTORE" };
        match session.run_command_and_check_ok(enabled).await {
            Ok(()) => tracing::debug!(qresync, "CONDSTORE enabled for connection"),
            Err(e) => {
                tracing::debug!("server rejected ENABLE {enabled}, continuing without incremental sync: {e}");
                condstore = false;
                qresync = false;
            }
        }
    }

    // COMPRESS=DEFLATE (RFC 4978): switch the whole connection to DEFLATE,
    // cutting 4-10x off the first sync of a large folder and the per-wake
    // flag fetch. Gated on the capability (servers that don't advertise it -
    // Gmail among them - keep the plain path). Rejection is a non-fatal
    // downgrade: `run_command_and_check_ok` borrows the session, so unlike
    // async-imap's stock `compress` (which consumes the session and loses the
    // connection on error), a BAD/NO answer leaves the uncompressed session
    // intact. On success the server starts compressing immediately after its
    // OK, so the stream is re-wrapped before anything else is read; the
    // DEFLATE wrapper goes inside the TLS session (compression is an IMAP-
    // layer concern, RFC 4978 §2.1).
    //
    // Both branches end on the same boxed `SessionStream` type so the
    // session's callers never see which transport is underneath.
    let session = if capabilities.has_str("COMPRESS=DEFLATE") {
        match session.run_command_and_check_ok("COMPRESS DEFLATE").await {
            Ok(()) => {
                tracing::debug!("COMPRESS DEFLATE enabled for connection");
                session.map_stream(|stream| Box::new(async_imap::DeflateStream::new(stream)) as SessionStream)
            }
            Err(e) => {
                tracing::debug!("server rejected COMPRESS DEFLATE, continuing uncompressed: {e}");
                session.map_stream(|stream| Box::new(stream) as SessionStream)
            }
        }
    } else {
        session.map_stream(|stream| Box::new(stream) as SessionStream)
    };
    Ok((
        session,
        ServerCapabilities {
            has_move,
            condstore,
            has_list_status,
            qresync,
            has_uidplus,
            has_idle,
            sieve,
        },
    ))
}

/// Whether a `LIST` attribute says the name can't be `SELECT`ed. `\Noselect`
/// is the standard one, but Gmail marks its placeholder hierarchy nodes -
/// `[Gmail]` and the parent of any nested label - with the RFC 5258
/// `\NonExistent` extension attribute instead. Treating only `\Noselect` as
/// unselectable let `[Gmail]` into the folder list, where the prefetch sent
/// `SELECT [Gmail]`, the server answered `NONEXISTENT`, and the whole account
/// session reconnected in an endless loop.
fn list_entry_is_unselectable(attributes: &[NameAttribute]) -> bool {
    attributes.iter().any(|attribute| match attribute {
        NameAttribute::NoSelect => true,
        // The vendored parser maps anything outside RFC 3501/6154 to
        // `Extension`, which keeps the leading backslash.
        NameAttribute::Extension(name) => name.eq_ignore_ascii_case("\\NonExistent") || name.eq_ignore_ascii_case("\\NoSelect"),
        _ => false,
    })
}

/// A `LIST` attribute as the server spelled it on the wire (`\Sent`,
/// `\NonExistent`, ...). The parser turns the RFC 6154 names into enum
/// variants whose `Debug` form drops the backslash (`Sent`), so reading roles
/// from the `Debug` strings never matched and every role came from a name
/// guess (issue #6).
fn wire_attribute(attribute: &NameAttribute) -> String {
    match attribute {
        NameAttribute::NoInferiors => "\\Noinferiors".into(),
        NameAttribute::NoSelect => "\\Noselect".into(),
        NameAttribute::Marked => "\\Marked".into(),
        NameAttribute::Unmarked => "\\Unmarked".into(),
        NameAttribute::All => "\\All".into(),
        NameAttribute::Archive => "\\Archive".into(),
        NameAttribute::Drafts => "\\Drafts".into(),
        NameAttribute::Flagged => "\\Flagged".into(),
        NameAttribute::Junk => "\\Junk".into(),
        NameAttribute::Sent => "\\Sent".into(),
        NameAttribute::Trash => "\\Trash".into(),
        NameAttribute::Extension(name) => name.to_string(),
        other => format!("{other:?}"),
    }
}

/// Builds a `Mailbox` from one LIST response entry, minus the count fields
/// (filled from the STATUS items a LIST-STATUS response pairs with it, or by
/// a later SELECT/STATUS). `None` for an unselectable name (`\NoSelect` or
/// `\NonExistent`) - those get no STATUS items (RFC 5819 §2) and can't be
/// SELECTed, so every caller must treat them as absent.
///
/// The `bool` says whether the role came from the server's own special-use
/// attribute rather than a guess from the name; `settle_roles` needs it.
fn mailbox_from_list_parts(account_id: &AccountId, name: &str, delimiter: Option<&str>, attributes: &[NameAttribute]) -> Option<(Mailbox, bool)> {
    if list_entry_is_unselectable(attributes) {
        return None;
    }
    // `flags` keeps the `Debug` spelling (`NoInferiors`), which the folder
    // menu and folder creation compare against.
    let attrs: Vec<String> = attributes.iter().map(|a| format!("{a:?}")).collect();
    let wire: Vec<String> = attributes.iter().map(wire_attribute).collect();
    let delimiter = delimiter.and_then(|d| d.chars().next()).unwrap_or('/');
    // The id keeps the raw wire path; only the displayed segment is decoded
    // from modified UTF-7, so a non-ASCII folder name reads as typed.
    let display_name = crate::mailbox_name::decode(crate::mailbox_name::leaf(name, delimiter));
    let special_use = special_use_role(&wire);
    let role = special_use.unwrap_or_else(|| guess_role_from_name(&display_name));

    let mailbox = Mailbox {
        id: MailboxId::new(account_id, name),
        account_id: account_id.clone(),
        name: display_name,
        parent: None, // Populated by the caller from the flat list via delimiter splitting (UI-layer concern).
        delimiter,
        role,
        uidvalidity: UidValidity(0), // Filled in by sync_mailbox() once the folder is SELECTed, or by STATUS below.
        uidnext: 0,
        highest_modseq: None,
        total: 0,
        unread: 0,
        flags: attrs,
        subscribed: true,
    };
    Some((mailbox, special_use.is_some()))
}

/// Settles a freshly listed account's roles (see `settle_roles`) and drops
/// the per-mailbox "role came from an attribute" markers.
fn settled_mailboxes(listed: Vec<(Mailbox, bool)>) -> Vec<Mailbox> {
    let (mut mailboxes, attributed): (Vec<Mailbox>, Vec<bool>) = listed.into_iter().unzip();
    settle_roles(&mut mailboxes, &attributed);
    mailboxes
}

/// Applies one mailbox's `STATUS` items to `mailbox` - the fields
/// `refresh_folder_counts` reads from a `STATUS` reply, mapped the same way.
fn apply_status_items(mailbox: &mut Mailbox, status: &[StatusAttribute]) {
    for item in status {
        match item {
            StatusAttribute::Messages(n) => mailbox.total = *n,
            StatusAttribute::Unseen(n) => mailbox.unread = *n,
            StatusAttribute::UidNext(n) => mailbox.uidnext = *n,
            StatusAttribute::UidValidity(n) => mailbox.uidvalidity = UidValidity(*n),
            StatusAttribute::HighestModSeq(n) => mailbox.highest_modseq = Some(*n),
            StatusAttribute::Recent(_) => {}
            _ => {}
        }
    }
}

/// The LIST-STATUS (RFC 5819) path: one `LIST "" "*" RETURN (STATUS ...)`
/// round trip whose response stream pairs each LIST entry with a `STATUS`
/// response carrying that mailbox's items - every folder's counts (and its
/// `uidvalidity`/`uidnext`, normally only learnable per-SELECT) arrive in one
/// command instead of ~1 STATUS round trip per folder. The server skips the
/// STATUS response for `\NoSelect` mailboxes (RFC 5819 §2), so those keep
/// LIST-only defaults - the same way `refresh_folder_counts` leaves a failed
/// STATUS alone.
async fn list_mailboxes_with_status(session: &mut Session<SessionStream>, account_id: &AccountId, condstore: bool) -> Result<Vec<Mailbox>> {
    let query = format!("LIST \"\" \"*\" RETURN (STATUS {})", status_count_query(condstore));
    session.run_command(query).await?;
    let mut mailboxes: Vec<(Mailbox, bool)> = Vec::new();
    let mut statuses: Vec<(String, Vec<StatusAttribute>)> = Vec::new();
    while let Some(response) = session.read_response().await? {
        match response.parsed() {
            Response::MailboxData(MailboxDatum::List { name_attributes, delimiter, name }) => {
                if let Some(mailbox) = mailbox_from_list_parts(account_id, name, delimiter.as_deref(), name_attributes) {
                    mailboxes.push(mailbox);
                }
            }
            Response::MailboxData(MailboxDatum::Status { mailbox, status }) => {
                statuses.push((mailbox.to_string(), status.clone()));
            }
            Response::Done { status: Status::Ok, .. } => break,
            Response::Done {
                status: done, code, information, ..
            } => {
                let message = format!("code: {code:?}, info: {information:?}");
                return Err(Error::Imap(match done {
                    Status::Bad => async_imap::error::Error::Bad(message),
                    _ => async_imap::error::Error::No(message),
                }));
            }
            _ => {}
        }
    }
    for (mailbox_name, status) in statuses {
        if let Some((mailbox, _)) = mailboxes.iter_mut().find(|(m, _)| m.name == mailbox_name) {
            apply_status_items(mailbox, &status);
        }
    }
    Ok(settled_mailboxes(mailboxes))
}

/// Lists the account's mailboxes. On a LIST-STATUS (RFC 5819) connection the
/// `STATUS (MESSAGES UNSEEN UIDNEXT UIDVALIDITY[ HIGHESTMODSEQ])` return
/// option rides the single LIST round trip, so the counts (and
/// `uidvalidity`/`uidnext`) for every folder arrive in one response stream
/// instead of ~1 STATUS round trip per folder. Returns `counts_supplied` =
/// whether the LIST answered the counts; when false the caller queues the
/// per-folder STATUS drain as before. Any server rejection - or a response
/// that can't be decoded - falls back to the plain LIST and the drain.
async fn list_mailboxes(session: &mut Session<SessionStream>, account_id: &AccountId, condstore: bool, has_list_status: bool) -> Result<(Vec<Mailbox>, bool)> {
    if has_list_status {
        match list_mailboxes_with_status(session, account_id, condstore).await {
            Ok(mailboxes) => return Ok((mailboxes, true)),
            Err(e) => {
                tracing::debug!("LIST RETURN (STATUS) failed, falling back to the per-folder STATUS drain: {e}");
            }
        }
    }
    let names: Vec<_> = session.list(Some(""), Some("*")).await?.try_collect().await?;
    let listed = names
        .iter()
        .filter_map(|name| mailbox_from_list_parts(account_id, name.name(), name.delimiter(), name.attributes()))
        .collect();
    Ok((settled_mailboxes(listed), false))
}

/// The STATUS data items a folder-count refresh asks for. `HIGHESTMODSEQ`
/// (RFC 7162 §3.2.1) rides along on CONDSTORE connections - it's the one
/// pass that visits every folder, so folders that never get SELECTed still
/// learn a modseq from it - but is a protocol error on servers that don't
/// advertise the capability, hence the per-connection selection.
fn status_count_query(condstore: bool) -> &'static str {
    if condstore {
        "(MESSAGES UNSEEN UIDNEXT UIDVALIDITY HIGHESTMODSEQ)"
    } else {
        "(MESSAGES UNSEEN UIDNEXT UIDVALIDITY)"
    }
}

/// One folder's best-effort STATUS count refresh (RFC 3501 §6.3.10): fills
/// `total`/`unread` (and, for free, `uidnext`/`uidvalidity`) from the server
/// and reports whether anything changed. Never fatal: a folder whose STATUS
/// fails (deleted since LIST, or a server that rejects the command) keeps
/// its LIST-only defaults, so unread counts degrade gracefully on servers
/// without a useful STATUS. Note the crate's `Mailbox` type reports the
/// STATUS `unseen` as a *count*, unlike SELECT's "sequence number of the
/// first unseen message", so it maps straight onto `Mailbox::unread`.
///
/// When the server supports CONDSTORE, the query also asks for
/// `HIGHESTMODSEQ` (RFC 7162 §3.2.1: a CONDSTORE server MUST support it as
/// a STATUS data item) - the STATUS drain is the one pass that touches every
/// folder, so it's how folders that never get SELECTed still learn a modseq.
async fn refresh_folder_counts(session: &mut Session<SessionStream>, folder: &mut Mailbox, account_id: &AccountId, condstore: bool) -> bool {
    let Some(path) = folder.id.0.strip_prefix(&format!("{}:", account_id.0)) else {
        return false;
    };
    // HIGHESTMODSEQ is only legal to *ask* for when the capability is
    // advertised; on a non-CONDSTORE server the data item is a protocol
    // error, so the query is built per-connection.
    let query = status_count_query(condstore);
    match session.status(path, query).await {
        Ok(meta) => {
            let mut changed = meta.exists != folder.total || meta.unseen.unwrap_or(0) != folder.unread;
            folder.total = meta.exists;
            if let Some(unseen) = meta.unseen {
                folder.unread = unseen;
            }
            if let Some(next) = meta.uid_next {
                folder.uidnext = next;
            }
            if let Some(validity) = meta.uid_validity {
                folder.uidvalidity = UidValidity(validity);
            }
            if meta.highest_modseq.is_some() {
                changed |= folder.highest_modseq != meta.highest_modseq;
                folder.highest_modseq = meta.highest_modseq;
            }
            changed
        }
        Err(e) => {
            tracing::debug!(mailbox = %folder.id, "STATUS failed for {}, leaving LIST-only defaults: {e}", folder.id);
            false
        }
    }
}

/// The order the main loop refreshes folder counts in: the folder the user is
/// looking at first, then the Inbox, then everything else in list order. The
/// drain is interruptible and a large account's pass takes a while, so what
/// matters is that the counts a user can actually see land first - draining in
/// list order (or, worse, from the back) leaves the open folder's count until
/// last on exactly the accounts where the pass is slowest.
fn queue_folder_counts(folders: &[Mailbox], current: &MailboxId) -> VecDeque<MailboxId> {
    let mut queue: VecDeque<MailboxId> = VecDeque::with_capacity(folders.len());
    let rank = |m: &Mailbox| {
        if m.id == *current {
            0
        } else if matches!(m.role, MailboxRole::Inbox) {
            1
        } else {
            2
        }
    };
    for wanted in 0..=2 {
        queue.extend(folders.iter().filter(|m| rank(m) == wanted).map(|m| m.id.clone()));
    }
    queue
}

/// Pulls every already-queued `FetchBody` command for `mailbox` out of
/// `pending`/`interactive_commands` into one uid batch, so the main loop's `FetchBody`
/// handler can answer them all with a single `UID FETCH` instead of one round
/// trip per message - the common case when a user pages quickly through
/// several uncached messages, each selection change queuing its own
/// `FetchBody` before the previous one's fetch has even started.
///
/// Preserves arrival order for everything else: the first command that
/// doesn't coalesce - a different mailbox, or a different command entirely -
/// is put back on the *front* of `pending` so it's the very next thing the
/// main loop processes, exactly as if it had never been peeked at. `pending`
/// (the main loop's `front`) is checked first, then `interactive_commands` -
/// `FetchBody` only ever travels on the interactive channel, so that's where
/// the remaining same-mailbox requests are queued.
fn coalesce_fetch_body(mailbox: &MailboxId, first_uid: Uid, pending: &mut VecDeque<AccountCommand>, interactive_commands: &async_channel::Receiver<AccountCommand>) -> Vec<Uid> {
    let mut uids = vec![first_uid];
    while let Some(next) = pending.pop_front().or_else(|| interactive_commands.try_recv().ok()) {
        match next {
            AccountCommand::FetchBody { mailbox: m, uid } if &m == mailbox => uids.push(uid),
            other => {
                pending.push_front(other);
                break;
            }
        }
    }
    uids
}

/// Copies the count fields a `LIST` can't report (`total`, `unread`, and the
/// `uidnext`/`uidvalidity` that come free with a STATUS) from a previously
/// Copies the count fields a `LIST` can't report (`total`, `unread`, and the
/// `uidnext`/`uidvalidity` that come free with a STATUS) from a previously
/// known folder list onto a freshly listed one, matching by id. A folder
/// list that arrived with counts already (the LIST-STATUS path, RFC 5819)
/// must keep them - its values are authoritative, and overwriting a real 0
/// (a mailbox emptied since the last run) with a stale old count would undo
/// the very freshness the one-round-trip list exists to provide - so with
/// `list_supplied_counts` only the gaps are filled: a `highest_modseq` the
/// server didn't report.
fn carry_counts_forward(folders: &mut [Mailbox], known: &[Mailbox], list_supplied_counts: bool) {
    for folder in folders {
        if let Some(known) = known.iter().find(|m| m.id == folder.id) {
            if list_supplied_counts {
                // A re-list can't always report a modseq either; carry the
                // last learned one so the persisted folder list never loses
                // its incremental-sync baseline just because LIST ran.
                if folder.highest_modseq.is_none() {
                    folder.highest_modseq = known.highest_modseq;
                }
                continue;
            }
            folder.total = known.total;
            folder.unread = known.unread;
            folder.uidnext = known.uidnext;
            folder.uidvalidity = known.uidvalidity;
            // A re-list can't report a modseq either; carry the last learned
            // one so the persisted folder list never loses its incremental-
            // sync baseline just because LIST ran.
            folder.highest_modseq = known.highest_modseq;
        }
    }
}

/// The LIST-STATUS (RFC 5819) counterpart of the STATUS drain's change
/// detection: marks every mailbox whose `total`/`unread`/`highest_modseq`
/// moved against `previous` (the pre-list state), so a later folder switch
/// can't serve a stale cached envelope list through the cache-hit shortcut.
/// Returns whether the open folder's counts moved - the caller decides what
/// to resync, mirroring the drain's immediate resync of the folder on screen.
fn mark_count_changes(previous: &[Mailbox], listed: &[Mailbox], current: &MailboxId, dirty: &mut HashSet<MailboxId>) -> bool {
    let mut open_changed = false;
    for mailbox in listed {
        let Some(old) = previous.iter().find(|m| m.id == mailbox.id) else { continue };
        let changed = old.total != mailbox.total || old.unread != mailbox.unread || old.highest_modseq != mailbox.highest_modseq;
        if !changed {
            continue;
        }
        if mailbox.id == *current {
            open_changed = true;
        } else {
            dirty.insert(mailbox.id.clone());
        }
    }
    open_changed
}

/// Persists the folder list to the cache and emits it to the UI - the one
/// place a mutated `folders` becomes visible. Every count update funnels
/// through here so the on-disk copy and the sidebar can never disagree.
async fn publish_folders(folders: &[Mailbox], account_id: &AccountId, cache: &CacheHandle, events: &async_channel::Sender<AccountEvent>) {
    if let Some(Err(e)) = cache_op(cache, {
        let account_id = account_id.clone();
        let owned = folders.to_vec();
        move |c| c.replace_mailboxes(&account_id, &owned)
    })
    .await
    {
        tracing::warn!("failed to cache mailbox list: {e}");
    }
    let _ = events.send(AccountEvent::FoldersUpdated(folders.to_vec())).await;
}

/// The re-list step shared by the Refresh command and the move/draft-create
/// paths: `list_mailboxes` + cache + a `FoldersUpdated` emit, and re-queue
/// every folder's STATUS count for the main loop's cooperative drain. The
/// drain runs these one round trip at a time, yielding to the command queue
/// before each, so these paths never block the session on a whole
/// STATUS-per-folder pass. On a LIST-STATUS (RFC 5819) connection the LIST
/// already carried every folder's counts, so nothing is queued and the
/// count-change detection the drain would have done runs inline instead.
///
/// The re-list resets every folder to its LIST-only zero counts, so the
/// counts already learned are carried across by id - otherwise a Refresh (or
/// any message move) would visibly blank the whole sidebar until the new pass
/// caught up.
///
/// Returns whether the open folder's counts moved at this re-list (only
/// meaningful on the LIST-STATUS path); most callers sync the open folder
/// right after the re-list anyway, and the two that don't (send, draft-create)
/// resync it on `true` - the drain's immediate-resync counterpart.
// The extra `has_list_status`/`dirty_mailboxes` arguments are what let the
// LIST-STATUS path skip the whole STATUS drain, so the count is worth it.
#[allow(clippy::too_many_arguments)]
async fn relist_folders(
    session: &mut Session<SessionStream>,
    folders: &mut Vec<Mailbox>,
    counts_pending: &mut VecDeque<MailboxId>,
    account_id: &AccountId,
    current: &MailboxId,
    cache: &CacheHandle,
    events: &async_channel::Sender<AccountEvent>,
    condstore: bool,
    has_list_status: bool,
    dirty_mailboxes: &mut HashSet<MailboxId>,
) -> Result<bool> {
    let previous = has_list_status.then(|| folders.clone());
    let (mut relisted, list_counts_supplied) = list_mailboxes(session, account_id, condstore, has_list_status).await?;
    carry_counts_forward(&mut relisted, folders, list_counts_supplied);
    let mut open_changed = false;
    if list_counts_supplied {
        if let Some(previous) = &previous {
            open_changed = mark_count_changes(previous, &relisted, current, dirty_mailboxes);
        }
    }
    *folders = relisted;
    *counts_pending = if list_counts_supplied { VecDeque::new() } else { queue_folder_counts(folders, current) };
    publish_folders(folders, account_id, cache, events).await;
    Ok(open_changed)
}

/// Targeted counterpart of `relist_folders` for the common case where a
/// mutation (move/empty/send) only changed one or two known folders' counts:
/// one `STATUS` round trip per id via `refresh_folder_counts`, instead of a
/// full account `LIST`. Unlike `relist_folders`, this never discovers new or
/// removed mailboxes and never touches `counts_pending` - it must only be
/// used where every affected id is already known to be in `folders` (not,
/// say, a Drafts mailbox this call just `CREATE`d). Marks any changed
/// non-`current` id dirty exactly as `mark_count_changes` does for the
/// full-relist path, so the cache-hit shortcut can't serve a stale envelope
/// list for a folder whose count moved off-screen. Returns whether
/// `current`'s own counts changed, mirroring `relist_folders`'s `open_changed`.
///
/// With another user action already waiting, the round trips are left to the
/// STATUS drain and the folders assumed changed, so a burst of moves isn't
/// slowed by bookkeeping after each one.
#[allow(clippy::too_many_arguments)]
async fn refresh_folders_targeted(
    session: &mut Session<SessionStream>,
    folders: &mut [Mailbox],
    counts_pending: &mut VecDeque<MailboxId>,
    interactive_commands: &async_channel::Receiver<AccountCommand>,
    account_id: &AccountId,
    ids: &[MailboxId],
    current: &MailboxId,
    condstore: bool,
    cache: &CacheHandle,
    events: &async_channel::Sender<AccountEvent>,
    dirty_mailboxes: &mut HashSet<MailboxId>,
) -> bool {
    let mut open_changed = false;
    let mut any_changed = false;
    for id in ids {
        if !interactive_commands.is_empty() {
            dirty_mailboxes.insert(id.clone());
            // The open folder's resync works out its counts by itself.
            if id == current {
                open_changed = true;
            } else if !counts_pending.contains(id) {
                counts_pending.push_back(id.clone());
            }
            continue;
        }
        let Some(index) = folders.iter().position(|m| m.id == *id) else {
            continue;
        };
        if !refresh_folder_counts(session, &mut folders[index], account_id, condstore).await {
            continue;
        }
        any_changed = true;
        if id == current {
            open_changed = true;
        } else {
            dirty_mailboxes.insert(id.clone());
        }
    }
    if any_changed {
        publish_folders(folders, account_id, cache, events).await;
    }
    open_changed
}

/// The IMAP `SEARCH` fallback for one mailbox: it translates the query's
/// operators into `UID SEARCH` criteria ([`SearchQuery::to_imap_criteria`]) -
/// `TEXT` for free text, plus `FROM`/`TO`/`CC`/`SUBJECT`/`BODY`, `UNSEEN`/
/// `SEEN`, `FLAGGED`, `KEYWORD`, `SINCE`/`BEFORE` and `LARGER`/`SMALLER` - then
/// a `UID FETCH` of the matching uids yields the same `EmailSummary` shape the
/// local index produces. The server can't express `has:attachment` or
/// `category:`, so each fetched summary is re-checked with
/// [`SearchQuery::matches_summary`] before it's returned. An empty match set is
/// a valid answer; `sync_mailbox`'s whole-folder strategy is not used here
/// because the server already did the filtering (and re-fetching a whole
/// folder to filter locally would defeat the fallback's purpose).
/// Runs the server-side search fallback for `mailbox` and fetches the matching
/// envelopes. Yields to the interactive command queue between envelope-fetch
/// chunks: a large match set is many round trips, and the user can click a
/// message while the search runs (the local FTS results are already on
/// screen), so the search stops fetching further chunks the moment an
/// interactive command arrives and returns the partial match set - the UI
/// merges the answer into its accumulated results, so a partial answer is a
/// degraded search, never a broken one.
async fn search_mailbox(
    session: &mut Session<SessionStream>,
    account_id: &AccountId,
    mailbox: &MailboxId,
    query: &str,
    interactive_commands: &async_channel::Receiver<AccountCommand>,
) -> Result<Vec<EmailSummary>> {
    let parsed = SearchQuery::parse(query);
    let criteria = parsed.to_imap_criteria();
    // A filter-only query whose operators IMAP can't express (e.g. just
    // `has:attachment`) has nothing to send; the local index handles it.
    if criteria.trim().is_empty() {
        return Ok(Vec::new());
    }
    let uids = session.uid_search(&criteria).await?;
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    // A sorted UID set gives the fetch (and the summaries) a stable order
    // rather than the HashSet's arbitrary iteration order; `uid_set_chunks`
    // preserves it across the chunked `UID FETCH`es a large match needs.
    let mut uid_list: Vec<Uid> = uids.into_iter().map(Uid).collect();
    uid_list.sort_by_key(|u| u.0);
    let mut fetches: Vec<_> = Vec::new();
    for uid_set in &uid_set_chunks(&uid_list) {
        // A user-facing fetch arrived mid-search: stop fetching chunks and
        // hand back what we have - the click wins over the rest of the
        // match set (the connection is one-command-at-a-time, so the
        // in-flight chunk still completes, but no further ones start).
        if !interactive_commands.is_empty() {
            tracing::debug!(account = %account_id, mailbox = %mailbox, "mailbox search interrupted by interactive command");
            break;
        }
        let chunk: Vec<_> = session.uid_fetch(uid_set, ENVELOPE_FETCH_ITEMS).await?.try_collect().await?;
        fetches.extend(chunk);
    }
    let mut messages: Vec<EmailSummary> = fetches.iter().filter_map(|f| summary_from_fetch(mailbox, f)).collect();
    // Enforce the operators IMAP has no key for (attachment, category,
    // exact to/cc) - otherwise the server answer would include false
    // positives the local pass would never have produced.
    messages.retain(|message| parsed.matches_summary(message));
    let keys = lookout_core::thread::compute_thread_keys(&messages);
    for msg in &mut messages {
        if let Some(key) = keys.get(&msg.uid) {
            msg.thread_key = key.clone();
        }
    }
    tracing::debug!(account = %account_id, mailbox = %mailbox, count = messages.len(), "mailbox search matched");
    Ok(messages)
}

/// SELECTs `folder_path` with the RFC 7162 §3.2.9.2 QRESYNC parameter on a
/// connection where `ENABLE QRESYNC` succeeded, asking the server to report -
/// via untagged `VANISHED` responses - which of the client's *known* UIDs
/// (`known_set`, spelling out the cached set) have been expunged since
/// `modseq`. Returns the expunged UIDs. Once the server has the known list,
/// it does the expunge diff itself, which is what makes this the replacement
/// for the delta path's `UID SEARCH ALL` membership pass.
///
/// `known_set` must fit on one command line: the caller renders it through
/// [`uid_set_chunks`] and only invokes this when it comes back as a single
/// chunk (a dense folder compresses to `1:<n>`; only a pathological sparse
/// set exceeds the budget, in which case the caller falls back to the
/// `UID SEARCH` delta instead). A server whose UIDVALIDITY doesn't match the
/// parameter treats the client as knowing nothing (an empty VANISHED set,
/// RFC 7162 §3.2.9.2) - the caller's `cached ∪ changed − vanished` diff then
/// simply keeps every cached row for one sync, and the next full-sync pass
/// (or a UIDVALIDITY mismatch elsewhere) corrects it, the same way a stale
/// baseline only ever widens a delta.
///
/// The response stream also carries the untagged `EXISTS`/`FLAGS`/OK-code
/// responses that accompany any SELECT; they're drained and discarded here -
/// the folder's actual counts come from the fetch the caller already ran.
/// Any `Err` means the caller should downgrade to the plain CONDSTORE delta.
async fn select_with_qresync(session: &mut Session<SessionStream>, folder_path: &str, uidvalidity: UidValidity, modseq: u64, known_set: &str) -> Result<HashSet<Uid>> {
    // `SELECT` goes through `run_command` rather than `Session::select` -
    // async-imap's select only supports the `(CONDSTORE)` parameter, and
    // QRESYNC's expunge reporting is exactly what this session needs. The
    // raw response loop mirrors `list_mailboxes_with_status`.
    let query = format!("SELECT {} (QRESYNC ({} {modseq} {known_set}))", imap_quote(folder_path), uidvalidity.0);
    session.run_command(query).await?;
    let mut vanished = HashSet::new();
    while let Some(response) = session.read_response().await? {
        match response.parsed() {
            Response::Vanished { uids, .. } => {
                for range in uids {
                    // The server reports expunges as a sequence set of UID
                    // ranges; expand each range into the wanted set. Bounded
                    // by what was actually expunged, never the folder size.
                    vanished.extend((*range.start()..=*range.end()).map(Uid));
                }
            }
            Response::Done { status: Status::Ok, .. } => break,
            Response::Done { status, code, information, .. } => {
                let message = format!("code: {code:?}, info: {information:?}");
                return Err(Error::Imap(match status {
                    Status::Bad => async_imap::error::Error::Bad(message),
                    _ => async_imap::error::Error::No(message),
                }));
            }
            _ => {}
        }
    }
    Ok(vanished)
}

// The extra `session_selected`/`qresync` arguments are what let the IDLE-wake
// path skip its re-SELECT and use the QRESYNC SELECT, so the count is worth it
// for the session-critical helper.
#[allow(clippy::too_many_arguments)]
async fn sync_mailbox(
    session: &mut Session<SessionStream>,
    account_id: &AccountId,
    folder_path: &str,
    mailbox_id: &MailboxId,
    events: &async_channel::Sender<AccountEvent>,
    cache: &CacheHandle,
    folders: &mut [Mailbox],
    interactive_commands: &async_channel::Receiver<AccountCommand>,
    session_selected: &mut MailboxId,
    sync_state: &mut SyncState,
    condstore: bool,
    qresync: bool,
    local_focus: &LocalFocusSettings,
) -> Result<SyncOutcome> {
    // A user action already waiting goes first. Nothing has been sent yet, so
    // the session stays on whatever folder it was on.
    if !interactive_commands.is_empty() {
        let baseline = folders.iter().find(|f| f.id == *mailbox_id).and_then(|f| f.highest_modseq);
        let would_be_delta = *session_selected == *mailbox_id && condstore && baseline.is_some();
        let progress = sync_state.interrupted.remove(mailbox_id).unwrap_or_else(|| InterruptedSync {
            full: !would_be_delta,
            baseline,
            uidvalidity: UidValidity(0),
            envelopes: HashMap::new(),
            bodies: Vec::new(),
        });
        return Ok(sync_state.interrupt(mailbox_id, progress));
    }
    let resumed = sync_state.interrupted.remove(mailbox_id);
    let _ = events.send(AccountEvent::MailboxSyncStarted { mailbox: mailbox_id.clone() }).await;
    // Any change already reported to this connection is covered by the fetch
    // below (the server only reports what it has added to this connection's
    // view), and anything reported while on another folder isn't about this
    // one - so neither should make the IDLE-entry check (`take_mailbox_change`
    // in `connect_and_run`) run a second, redundant sync. Only what arrives
    // *during* this sync is left for that check.
    take_mailbox_change(&session.unsolicited_responses);
    let is_sent = folders.iter().find(|f| f.id == *mailbox_id).is_some_and(|f| matches!(f.role, MailboxRole::Sent));
    let is_inbox = folders.iter().find(|f| f.id == *mailbox_id).is_some_and(|f| matches!(f.role, MailboxRole::Inbox));
    // When the session is already on this folder -
    // the IDLE wake path guarantees it via the pre-IDLE re-select, and
    // `FETCH 1:*` on the selected folder doesn't require being re-selected -
    // skip the SELECT: it would be a round trip on every wake that returns
    // nothing the fetch below doesn't already imply. Its `uidvalidity` is
    // then taken from the folder list, which the SELECT/STATUS paths keep
    // fresh (see the pre-IDLE re-select's write-back above).
    // Resuming an interrupted full sync SELECTs regardless, which also keeps
    // it off the delta path below.
    let already_selected = *session_selected == *mailbox_id && !resumed.as_ref().is_some_and(|r| r.full);
    let mailbox_meta = if already_selected { None } else { Some(session.select(folder_path).await?) };
    *session_selected = mailbox_id.clone();
    let uidvalidity = mailbox_meta
        .as_ref()
        .map(|meta| UidValidity(meta.uid_validity.unwrap_or(0)))
        .or_else(|| folders.iter().find(|f| f.id == *mailbox_id).map(|f| f.uidvalidity))
        .unwrap_or(UidValidity(0));
    let resumed_baseline = resumed.as_ref().and_then(|r| r.baseline);
    // What the interrupted sync had already fetched, unless the mailbox has
    // been re-created since and its uids name other messages.
    let (mut fetched_envelopes, resumed_bodies) = match resumed {
        Some(progress) if progress.uidvalidity == uidvalidity => (progress.envelopes, progress.bodies),
        _ => (HashMap::new(), Vec::new()),
    };
    // The display list shows every message in the folder, so every sync
    // still learns the full current UID set: any window - UID or sequence -
    // silently drops the older mail that large folders like Gmail's All Mail
    // exist to show (the account-global UID counter makes a UID window miss
    // still-present messages outright). But `ENVELOPE`/`BODYSTRUCTURE` never
    // change once a message exists - only `FLAGS` does - so a UID already
    // cached under the mailbox's current `uidvalidity` doesn't need either
    // refetched, just its flags refreshed.
    //
    // On the IDLE-wake path (this sync skipped its SELECT) with CONDSTORE
    // enabled and a baseline modseq known, the flag refresh can itself be a
    // delta: `FETCH 1:* (UID FLAGS MODSEQ) (CHANGEDSINCE <baseline>)` (RFC
    // 7162 §3.2.5.1) returns only messages whose flags changed since the
    // baseline - a steady-state wake costs O(changed) instead of O(mailbox).
    // New arrivals are reported too (their modseq exceeds the baseline), so
    // the delta doubles as the new-mail check. A stale baseline is safe: it
    // only makes the delta wider, never wrong.
    //
    // The one thing `CHANGEDSINCE` cannot report is an expunge - a deleted
    // message is no longer there to be fetched. On a QRESYNC connection the
    // `SELECT (QRESYNC ...)` below reports expunges directly via `VANISHED`;
    // otherwise they're discovered by UID-set diff, and the delta path
    // separately learns the full UID set with `UID SEARCH ALL` - a bare list
    // of numbers, far cheaper than the full flag fetch it replaces, and it
    // doubles as the folder's exists count. The full path needs no extra
    // pass - the full flag fetch *is* the membership set.
    let cached: HashMap<Uid, EmailSummary> = cache_op(cache, {
        let mailbox_id = mailbox_id.clone();
        move |c| c.load_messages_by_uid(&mailbox_id, uidvalidity)
    })
    .await
    .and_then(|r| r.ok())
    .unwrap_or_default();
    let baseline = resumed_baseline.or_else(|| folders.iter().find(|f| f.id == *mailbox_id).and_then(|f| f.highest_modseq));
    let delta = already_selected && condstore && baseline.is_some();
    let flag_fetches: Vec<_> = if delta {
        // The `MODSEQ` data item rides along so the fetch's responses carry
        // each message's modseq - the baseline can then advance without an
        // extra SELECT/STATUS round trip (see the folder update below).
        let bound = baseline.expect("delta requires a baseline, checked above");
        session.fetch("1:*", &format!("(UID FLAGS MODSEQ) (CHANGEDSINCE {bound})")).await?.try_collect().await?
    } else {
        // In ranges when the SELECT just told us how many messages there are.
        let ranges = match &mailbox_meta {
            Some(meta) => sequence_ranges(1, meta.exists, SYNC_FLAGS_CHUNK),
            None => vec!["1:*".to_string()],
        };
        let mut fetches = Vec::new();
        for range in &ranges {
            if !interactive_commands.is_empty() {
                return Ok(sync_state.interrupt(
                    mailbox_id,
                    InterruptedSync {
                        full: true,
                        baseline: None,
                        uidvalidity,
                        envelopes: fetched_envelopes,
                        bodies: resumed_bodies,
                    },
                ));
            }
            let chunk: Vec<_> = session.fetch(range, "(UID FLAGS)").await?.try_collect().await?;
            fetches.extend(chunk);
        }
        fetches
    };
    // The full current UID set. On the plain-CONDSTORE delta it comes from
    // `UID SEARCH ALL`, run *after* the fetch: a message arriving between the
    // two lands in both (its modseq exceeds the baseline, so the fetch
    // reports it too), while one expunged between the two is caught by the
    // search. The other ordering would let an arrival slip through both
    // passes and vanish from this sync's output until the next wake.
    //
    // With QRESYNC the SELECT below replaces that search: the server diffs
    // the client's known (cached) UID set against its own and reports which
    // are gone via `VANISHED`, so `present = cached ∪ changed − vanished` -
    // no full-UID-set round trip, and the ordering is the same fetch-first,
    // which closes the expunge window exactly as the search did (the SELECT
    // reports every expunge since the baseline, including one that raced in
    // between). An arrival that races in between the fetch and the SELECT
    // isn't in this sync's output, but its modseq exceeds the conservative
    // baseline this sync keeps (see the folder update below), so the next
    // wake's `CHANGEDSINCE` reports it - never permanently lost.
    let present_uids: HashSet<Uid> = if delta && qresync {
        let bound = baseline.expect("QRESYNC delta requires a baseline, checked above");
        let known_uids: Vec<Uid> = cached.keys().copied().collect();
        let known = uid_set_chunks(&known_uids);
        // The known list must fit one SELECT command line (uid_set_chunks
        // returns multiple chunks only once the byte budget is exhausted);
        // a set too large for one line falls back to the UID SEARCH delta.
        if known.len() == 1 {
            match select_with_qresync(session, folder_path, uidvalidity, bound, &known[0]).await {
                Ok(vanished) => {
                    let mut present: HashSet<Uid> = cached.keys().copied().collect();
                    present.extend(flag_fetches.iter().filter_map(|f| f.uid.map(Uid)));
                    for &uid in &vanished {
                        present.remove(&uid);
                    }
                    present
                }
                Err(e) => {
                    tracing::debug!("QRESYNC SELECT failed for {folder_path}, falling back to the UID SEARCH delta: {e}");
                    session.uid_search("ALL").await?.into_iter().map(Uid).collect()
                }
            }
        } else {
            session.uid_search("ALL").await?.into_iter().map(Uid).collect()
        }
    } else if delta {
        session.uid_search("ALL").await?.into_iter().map(Uid).collect()
    } else {
        flag_fetches.iter().filter_map(|f| f.uid.map(Uid)).collect()
    };

    let mut messages: Vec<EmailSummary> = Vec::with_capacity(flag_fetches.len() + cached.len());
    for fetch in &flag_fetches {
        let Some(uid) = fetch.uid.map(Uid) else { continue };
        if let Some(cached_summary) = cached.get(&uid) {
            let (flags, keywords) = flags_from_fetch(fetch);
            let mut msg = cached_summary.clone();
            msg.flags = flags;
            msg.keywords = keywords;
            messages.push(msg);
        }
    }
    if delta {
        // Cached messages the delta didn't report are unchanged - carry them
        // over as-is, or the diff below would treat them as expunged. New
        // arrivals are everything the membership set has that the cache
        // doesn't (on the delta path that's authoritative, not the fetch).
        let changed: HashSet<Uid> = flag_fetches.iter().filter_map(|f| f.uid.map(Uid)).collect();
        let mut untouched: Vec<&EmailSummary> = cached.values().filter(|m| !changed.contains(&m.uid)).collect();
        untouched.sort_by_key(|m| m.uid);
        messages.extend(untouched.into_iter().cloned());
        // Drop anything the membership search no longer sees - a message
        // expunged between the delta fetch and the search would otherwise
        // linger as a phantom row in this sync's output (and the cache) until
        // the next wake's membership pass.
        messages.retain(|m| present_uids.contains(&m.uid));
    }
    let new_uids: Vec<Uid> = {
        let cached_uids: HashSet<Uid> = cached.keys().copied().collect();
        present_uids.difference(&cached_uids).copied().collect()
    };
    // Full `ENVELOPE`/`BODYSTRUCTURE` fetch, but only for UIDs this mailbox
    // hasn't cached yet - new arrivals, or the first sync since a
    // `UIDVALIDITY` change invalidated everything cached. `BODYSTRUCTURE`
    // rides along so `summary_from_fetch` can fill in the part structure /
    // `has_attachment` without any body fetch - it's what lets opening a
    // message download only its text parts.
    if !new_uids.is_empty() {
        // Newest first, in chunks a user action can get in between. A first
        // sync of a large folder is many of them, so what has been fetched is
        // kept across an interruption. Past this loop the sync runs on until
        // the messages are stored: `NewMailArrived` below must go out exactly
        // once for each of them.
        let mut missing: Vec<Uid> = new_uids.iter().filter(|uid| !fetched_envelopes.contains_key(uid)).copied().collect();
        missing.sort_by_key(|uid| std::cmp::Reverse(uid.0));
        for chunk in missing.chunks(SYNC_ENVELOPE_CHUNK) {
            if !interactive_commands.is_empty() {
                return Ok(sync_state.interrupt(
                    mailbox_id,
                    InterruptedSync {
                        full: !delta,
                        baseline,
                        uidvalidity,
                        envelopes: fetched_envelopes,
                        bodies: resumed_bodies,
                    },
                ));
            }
            for uid_set in &uid_set_chunks(chunk) {
                let fetches: Vec<_> = session.uid_fetch(uid_set, ENVELOPE_FETCH_ITEMS).await?.try_collect().await?;
                fetched_envelopes.extend(fetches.iter().filter_map(|f| summary_from_fetch(mailbox_id, f)).map(|m| (m.uid, m)));
            }
        }
        // An envelope kept from before an interruption has the flags of that
        // time; this sync's flag fetch is newer.
        for fetch in &flag_fetches {
            if let Some(msg) = fetch.uid.and_then(|uid| fetched_envelopes.get_mut(&Uid(uid))) {
                (msg.flags, msg.keywords) = flags_from_fetch(fetch);
            }
        }
        let mut new_messages: Vec<EmailSummary> = new_uids.iter().filter_map(|uid| fetched_envelopes.remove(uid)).collect();
        new_messages.sort_by_key(|m| m.uid);

        // A Sent folder is never supposed to carry unread mail, regardless of
        // which client (or which path - this app's own send, another
        // device, webmail) put a message there. Only newly-arrived messages
        // are swept here, not every cached one on every sync, so a user who
        // deliberately marks a Sent message unread later isn't fought.
        if is_sent {
            let unseen: Vec<Uid> = new_messages.iter().filter(|m| !m.flags.contains(&SystemFlagBit::Seen)).map(|m| m.uid).collect();
            if !unseen.is_empty() {
                match store_flags(session, &unseen, &[SystemFlagBit::Seen], &[]).await {
                    Ok(()) => {
                        for msg in new_messages.iter_mut() {
                            if unseen.contains(&msg.uid) {
                                msg.flags.insert(SystemFlagBit::Seen);
                            }
                        }
                        if let Some(f) = folders.iter_mut().find(|f| f.id == *mailbox_id) {
                            f.unread = f.unread.saturating_sub(unseen.len() as u32);
                        }
                        publish_folders(folders, account_id, cache, events).await;
                    }
                    Err(e) => tracing::warn!("failed to auto-mark Sent arrival as read: {e}"),
                }
            }
        }

        let notify = new_unread_for_notification(cached.keys().max().copied(), &new_messages);
        if !notify.is_empty() {
            let _ = events
                .send(AccountEvent::NewMessages {
                    mailbox: mailbox_id.clone(),
                    messages: notify,
                })
                .await;
        }

        // The full new-arrival set for the rules engine (item 2.5). Only when
        // the mailbox had a prior cache baseline, so a first sync (or a
        // UIDVALIDITY-change re-fetch, which empties the cache) doesn't replay
        // the whole folder through the rules.
        if !cached.is_empty() && !new_messages.is_empty() {
            let _ = events
                .send(AccountEvent::NewMailArrived {
                    mailbox: mailbox_id.clone(),
                    messages: new_messages.clone(),
                })
                .await;
        }

        // The local Focused Inbox pass (M-03 / item 2.12) runs here, inside
        // the first sync too, before `connect_and_run`'s command loop starts -
        // so a fresh account's Inbox is classified as it lands rather than
        // waiting for the first `ConfigureLocalFocus`. `emit_messages` below
        // overlays every local property, including the rows this inserts.
        // Microsoft 365 never reaches this path (`local_focus.enabled` is
        // false there), so Graph remains its only classifier.
        if local_focus.enabled {
            if is_inbox {
                let contacts = local_focus.contacts.clone();
                match cache_op(cache, {
                    let new_messages = new_messages.clone();
                    move |c| c.classify_local_inference(&new_messages, &contacts)
                })
                .await
                {
                    Some(Ok(inserted)) if inserted > 0 => tracing::debug!(count = inserted, %mailbox_id, "local Focused Inbox classified new mail"),
                    Some(Err(e)) => tracing::warn!("failed to classify new mail for {mailbox_id}: {e}"),
                    _ => {}
                }
            } else if is_sent {
                if let Some(Err(e)) = cache_op(cache, {
                    let new_messages = new_messages.clone();
                    move |c| c.record_sent_correspondents(&new_messages)
                })
                .await
                {
                    tracing::warn!("failed to record Sent correspondents for {mailbox_id}: {e}");
                }
            }
        }

        messages.extend(new_messages);
    }

    // Thread keys only change when the message set's membership changes (a
    // new arrival, an expunge, or a UIDVALIDITY-invalidated re-fetch) or a
    // message's Message-ID changes (a server-side rewrite). On a steady-state
    // sync - the delta path carrying unchanged cached messages - every
    // message keeps the key already serialized into its cached summary, so
    // recomputing the whole O(mailbox) union-find pass would be wasted work.
    // The stability checks: no new UIDs fetched this sync, the same count as
    // the cache (an expunge paired with an arrival keeps the count, so the
    // Message-ID mapping below catches that case), and every message's
    // Message-ID still matching its cached value.
    let keys_are_stable = new_uids.is_empty() && messages.len() == cached.len() && messages.iter().all(|m| cached.get(&m.uid).is_some_and(|c| c.message_id == m.message_id));
    if !keys_are_stable {
        let keys = lookout_core::thread::compute_thread_keys(&messages);
        for msg in &mut messages {
            if let Some(key) = keys.get(&msg.uid) {
                msg.thread_key = key.clone();
            }
        }
    }

    tracing::debug!(
        account = %account_id,
        mailbox = %folder_path,
        exists = mailbox_meta.as_ref().map(|m| m.exists).unwrap_or(messages.len() as u32),
        count = messages.len(),
        new = new_uids.len(),
        reused = messages.len().saturating_sub(new_uids.len()),
        "synced mailbox"
    );
    emit_messages(mailbox_id, uidvalidity, &messages, events, cache).await;

    // The unread count comes straight from the flags this sync fetched, and
    // the total from the fetch size (see the folder update after the
    // previews).
    let total = messages.len() as u32;
    let unread = messages.iter().filter(|m| m.is_unread()).count() as u32;

    // Phase two: cache the sync's genuinely-new messages' bodies immediately.
    // The envelope pass already learned each new uid's `BODYSTRUCTURE`, so
    // this is one `UID FETCH` of text parts via `fetch_bodies_batch` - the
    // same round trip the old path would have spent on a separate preview
    // fetch, since the derived previews below let `fetch_previews` skip these
    // messages. A brand-new email is therefore cached (and its opening is
    // instant) one round trip after it appears, instead of whenever the
    // background prefetch pass happens to reach this folder. Bounded: only
    // the newest `INLINE_BODY_FETCH_LIMIT`, only under the size cap, and in
    // small chunks that a user action interrupts (the click wins; the rest are
    // fetched when the sync resumes). Best-effort like previews: a failure
    // leaves the message uncached, never breaks the sync.
    let mut bodies_left: Vec<Uid> = Vec::new();
    let body_uids: HashSet<Uid> = new_uids.iter().copied().chain(resumed_bodies).collect();
    if !body_uids.is_empty() {
        // Newest first - the top of the list is what the user opens.
        let mut candidates: Vec<(Uid, u32)> = messages.iter().filter(|m| body_uids.contains(&m.uid)).map(|m| (m.uid, m.size)).collect();
        candidates.sort_by_key(|(uid, _)| std::cmp::Reverse(uid.0));
        let inline_uids: Vec<Uid> = candidates
            .into_iter()
            .filter(|(_, size)| *size <= INLINE_BODY_FETCH_SIZE_CAP)
            .take(INLINE_BODY_FETCH_LIMIT)
            .map(|(uid, _)| uid)
            .collect();
        for (index, chunk) in inline_uids.chunks(SYNC_BODY_CHUNK).enumerate() {
            if !interactive_commands.is_empty() {
                bodies_left = inline_uids[index * SYNC_BODY_CHUNK..].to_vec();
                break;
            }
            let mut structures: HashMap<Uid, Vec<BodyPart>> = HashMap::new();
            for msg in messages.iter().filter(|m| chunk.contains(&m.uid)) {
                if let Some(parts) = &msg.structure {
                    structures.insert(msg.uid, parts.clone());
                }
            }
            match fetch_bodies_batch(cache, session, mailbox_id, uidvalidity, chunk, &structures).await {
                Ok(bodies) => {
                    let matcher = mention_matcher(cache);
                    let mut previews_from_bodies: HashMap<Uid, String> = HashMap::new();
                    let mut mentions_from_bodies: HashMap<Uid, bool> = HashMap::new();
                    for (uid, body) in &bodies {
                        // Warms the reading pane's in-memory body cache, so a
                        // click on the just-arrived message renders without
                        // any session round trip.
                        let _ = events
                            .send(AccountEvent::BodyFetched {
                                mailbox: mailbox_id.clone(),
                                uid: *uid,
                                body: body.clone(),
                            })
                            .await;
                        if let Some(preview) = crate::body::preview_from_body(body) {
                            previews_from_bodies.insert(*uid, preview);
                        }
                        if crate::body::mentions_in_body(&matcher, body) {
                            mentions_from_bodies.insert(*uid, true);
                        }
                    }
                    if !previews_from_bodies.is_empty() || !mentions_from_bodies.is_empty() {
                        // Patch the in-memory summaries so the preview pass
                        // below skips these uids, then persist and emit the
                        // derived previews/mentions exactly as `fetch_previews`
                        // would.
                        for msg in messages.iter_mut() {
                            if let Some(p) = previews_from_bodies.get(&msg.uid) {
                                msg.preview = Some(p.clone());
                            }
                            if let Some(m) = mentions_from_bodies.get(&msg.uid) {
                                msg.mentions = *m;
                            }
                        }
                        if let Some(Err(e)) = cache_op(cache, {
                            let mailbox_id = mailbox_id.clone();
                            let previews = previews_from_bodies.clone();
                            let mentions = mentions_from_bodies.clone();
                            move |c| c.update_previews(&mailbox_id, &previews, &mentions)
                        })
                        .await
                        {
                            tracing::warn!("failed to cache new-message previews for {mailbox_id}: {e}");
                        }
                        let _ = events
                            .send(AccountEvent::PreviewsFetched {
                                mailbox: mailbox_id.clone(),
                                previews: previews_from_bodies,
                                mentions: mentions_from_bodies,
                            })
                            .await;
                    }
                }
                Err(e) => tracing::warn!(?mailbox_id, count = chunk.len(), "inline body fetch for new messages failed: {e}"),
            }
        }
    }

    // Phase three: fill in the snippets this sync is still missing, then patch
    // them in as a narrow `PreviewsFetched` event. Deliberately *after* the
    // first emit - the list paints at the envelope fetch's latency, and
    // previews arrive a beat later rather than holding up first paint. New
    // uids whose bodies were fetched above already carry a derived preview,
    // so they're skipped here.
    let previews_done = fetch_previews(session, mailbox_id, &messages, events, cache, interactive_commands)
        .await
        .unwrap_or_else(|e| {
            // Never propagated: this function's caller tears the connection down
            // on `Err`, and a malformed message or a server that dislikes partial
            // fetches must not cost the user their IMAP session over a cosmetic
            // snippet.
            tracing::warn!("preview fetch for {mailbox_id} failed: {e}");
            true
        });

    // The open folder's count fields, previously refreshed by a STATUS round
    // trip after the wake (`refresh_one_folder_count`), are computable from
    // what this sync already fetched: the flag list gives `unread`, the fetch
    // size gives `total`, and SELECT (when it ran) gave `uidnext`/`uidvalidity`.
    // Update in place and re-publish only when something changed - steady-state
    // wakes change nothing and cost no event and no round trip.
    if let Some(folder) = folders.iter_mut().find(|f| f.id == *mailbox_id) {
        let mut changed = total != folder.total || unread != folder.unread;
        folder.total = total;
        folder.unread = unread;
        if let Some(meta) = &mailbox_meta {
            if let Some(next) = meta.uid_next {
                changed |= folder.uidnext != next;
                folder.uidnext = next;
            }
            changed |= folder.uidvalidity != uidvalidity;
            folder.uidvalidity = uidvalidity;
            // `highest_modseq` is only populated when CONDSTORE is enabled
            // (each SELECT then reports the folder's current modseq).
            if let Some(modseq) = meta.highest_modseq {
                changed |= folder.highest_modseq != Some(modseq);
                folder.highest_modseq = Some(modseq);
            }
        } else if delta {
            // The delta path learns no SELECT meta (its SELECT was skipped),
            // so the baseline advances from the fetched `MODSEQ`s instead:
            // every message the delta reported carries its own modseq, and
            // the highest of them is a safe next baseline - any message with
            // a modseq above it was returned by this very fetch, so its state
            // is known; a message expunged meanwhile is caught by the
            // membership diff next wake. A fetch that returned nothing
            // advances nothing: the next wake's delta is wider, never wrong.
            if let Some(folder_modseq) = folder.highest_modseq {
                let advanced = flag_fetches.iter().filter_map(|f| f.modseq).fold(folder_modseq, u64::max);
                if advanced > folder_modseq {
                    changed = true;
                    folder.highest_modseq = Some(advanced);
                }
            }
        }
        if changed {
            publish_folders(folders, account_id, cache, events).await;
        }
    }
    // The message list is complete and stored by now; only bodies or previews
    // can still be outstanding.
    if !bodies_left.is_empty() || !previews_done {
        let baseline = folders.iter().find(|f| f.id == *mailbox_id).and_then(|f| f.highest_modseq);
        return Ok(sync_state.interrupt(
            mailbox_id,
            InterruptedSync {
                full: false,
                baseline,
                uidvalidity,
                envelopes: HashMap::new(),
                bodies: bodies_left,
            },
        ));
    }
    sync_state.dirty.remove(mailbox_id);
    Ok(SyncOutcome::Complete)
}

/// Which of a sync's genuinely-new messages (UIDs `sync_mailbox` didn't find
/// in the pre-sync cache) are worth an `AccountEvent::NewMessages` desktop
/// notification: unread ones that arrived after the newest cached message.
/// `newest_cached` is `None` on the mailbox's first-ever sync (or after a
/// `UIDVALIDITY` change invalidated everything cached) - notifying once per
/// message already sitting in the folder would be spam, not a signal, so
/// nothing is returned in that case.
///
/// The UID bound matters for a folder the background prefetch indexed but
/// the user never opened: its cache holds only the newest-N window (see
/// `Cache::store_partial_messages`), so the first full sync "discovers" all
/// the older mail too. UIDs only ever grow within a `UIDVALIDITY`, so mail
/// that genuinely arrived since the cache was written is exactly what sits
/// above its newest UID - for a complete cache that's every uncached UID,
/// the same set as before the bound existed.
fn new_unread_for_notification(newest_cached: Option<Uid>, new_messages: &[EmailSummary]) -> Vec<EmailSummary> {
    let Some(newest_cached) = newest_cached else {
        return Vec::new();
    };
    new_messages.iter().filter(|m| m.uid > newest_cached && m.is_unread()).cloned().collect()
}

/// Emits whatever envelope summaries are cached on disk for `mailbox_id`,
/// minus currently-snoozed messages, as a `MessagesUpdated` event. Used for
/// instant paint on folder switch - both when `SyncMailbox` wakes the session
/// (pre-IDLE teardown) and when it's processed out of the drain queue with a
/// cache hit. A no-op when nothing is cached.
async fn emit_cached_messages(cache: &CacheHandle, mailbox_id: &MailboxId, events: &async_channel::Sender<AccountEvent>) {
    let Some(Ok(cached)) = cache_op(cache, {
        let mailbox_id = mailbox_id.clone();
        move |c| c.load_messages(&mailbox_id)
    })
    .await
    else {
        return;
    };
    if !cached.is_empty() {
        let snoozed = cache_op(cache, {
            let mailbox_id = mailbox_id.clone();
            move |c| {
                let now = chrono::Utc::now();
                if let Err(e) = c.purge_expired_snoozed(now) {
                    tracing::warn!("failed to purge expired snoozes: {e}");
                }
                c.active_snoozed_uids(&mailbox_id, now)
            }
        })
        .await
        .and_then(|r| r.ok())
        .unwrap_or_default();
        let filtered: Vec<_> = cached.iter().filter(|m| !snoozed.contains(&m.uid)).cloned().collect();
        if !filtered.is_empty() {
            tracing::debug!(mailbox = %mailbox_id, count = filtered.len(), "emitting cached messages for instant display");
            let _ = events
                .send(AccountEvent::MessagesUpdated {
                    mailbox: mailbox_id.clone(),
                    messages: filtered,
                })
                .await;
        }
    }
}

/// Emits the cached summaries for `mailbox_id` (minus snoozed) after one has
/// been deleted, publishing even an *empty* remaining set. Unlike
/// `emit_cached_messages`'s no-op-on-empty, the empty set is meaningful here:
/// the caller has just removed a message, so "no cached rows left" means the
/// list should be cleared, not "nothing cached yet, don't blank the list".
async fn emit_cached_messages_after_removal(cache: &CacheHandle, mailbox_id: &MailboxId, events: &async_channel::Sender<AccountEvent>) {
    if let Some(Ok(cached)) = cache_op(cache, {
        let mailbox_id = mailbox_id.clone();
        move |c| c.load_messages(&mailbox_id)
    })
    .await
    {
        let snoozed = cache_op(cache, {
            let mailbox_id = mailbox_id.clone();
            move |c| {
                let now = chrono::Utc::now();
                if let Err(e) = c.purge_expired_snoozed(now) {
                    tracing::warn!("failed to purge expired snoozes: {e}");
                }
                c.active_snoozed_uids(&mailbox_id, now)
            }
        })
        .await
        .and_then(|r| r.ok())
        .unwrap_or_default();
        let filtered: Vec<_> = cached.iter().filter(|m| !snoozed.contains(&m.uid)).cloned().collect();
        let _ = events
            .send(AccountEvent::MessagesUpdated {
                mailbox: mailbox_id.clone(),
                messages: filtered,
            })
            .await;
    }
}

/// Caches `messages` and publishes them to the UI, minus anything currently
/// snoozed. Snoozed messages are still fetched and cached normally - only
/// what's emitted is filtered, so a snooze is purely a display concern.
async fn emit_messages(mailbox_id: &MailboxId, uidvalidity: UidValidity, messages: &[EmailSummary], events: &async_channel::Sender<AccountEvent>, cache: &CacheHandle) {
    let mut messages = messages.to_vec();
    // The write, the address-book feed, and the snooze read in one blocking
    // hop: `replace_messages` is the session's heaviest cache write (a
    // whole-folder diff), and this function runs at the end of every sync.
    let cached = cache_op(cache, {
        let mailbox_id = mailbox_id.clone();
        let mut messages = messages.clone();
        move |c| {
            let now = chrono::Utc::now();
            if let Err(e) = c.purge_expired_snoozed(now) {
                tracing::warn!("failed to purge expired snoozes: {e}");
            }
            (
                c.replace_messages(&mailbox_id, uidvalidity, &messages),
                c.record_addresses(&messages),
                c.active_snoozed_uids(&mailbox_id, now),
                c.overlay_follow_ups(&mut messages).map(|()| messages),
            )
        }
    })
    .await;
    if let Some((replace, addresses, snoozed, overlaid)) = cached {
        // Messages whose folder can't store keywords carry their follow-up
        // flag in the cache's local table (item 1.16).
        if let Ok(overlaid) = overlaid {
            messages = overlaid;
        }
        if let Err(e) = replace {
            tracing::warn!("failed to cache messages for {mailbox_id}: {e}");
        }
        // Feeds the composer's recipient autocomplete. Kept here rather than
        // in `replace_messages` because the address book is cumulative -
        // `replace_messages` syncs a mailbox's window to the server's set,
        // and addresses must accumulate across those syncs.
        if let Err(e) = addresses {
            tracing::warn!("failed to record addresses for {mailbox_id}: {e}");
        }
        if let Ok(snoozed) = snoozed {
            messages.retain(|m| !snoozed.contains(&m.uid));
        }
    }
    let _ = events
        .send(AccountEvent::MessagesUpdated {
            mailbox: mailbox_id.clone(),
            messages,
        })
        .await;
    // A sync can bring flags set by another client, so the Tasks view's
    // flagged-mail list is re-read too.
    emit_flagged_messages(cache, events).await;
}

/// Fetches list-row snippets for the newest `PREVIEW_FETCH_LIMIT` messages in
/// `messages` that don't have one yet, and publishes them as a narrow
/// `PreviewsFetched` patch rather than re-running the whole-mailbox
/// `emit_messages` a second time - `messages` is only read here to find what
/// still needs a preview, never re-emitted.
///
/// A no-op (no round trip, no event) when every message already has a
/// preview, which is the steady state once a mailbox has been synced once.
///
/// Stops early when a user action is waiting, publishing what it has so far,
/// and returns whether it got through everything.
async fn fetch_previews(
    session: &mut Session<SessionStream>,
    mailbox_id: &MailboxId,
    messages: &[EmailSummary],
    events: &async_channel::Sender<AccountEvent>,
    cache: &CacheHandle,
    interactive_commands: &async_channel::Receiver<AccountCommand>,
) -> Result<bool> {
    let mut wanted: Vec<Uid> = messages.iter().filter(|m| m.preview.is_none()).map(|m| m.uid).collect();
    if wanted.is_empty() {
        return Ok(true);
    }
    // Newest first: the top of the list is what the user is looking at.
    wanted.sort_by_key(|uid| std::cmp::Reverse(uid.0));
    wanted.truncate(PREVIEW_FETCH_LIMIT);

    let query = format!("(UID BODY.PEEK[]<0.{PREVIEW_FETCH_BYTES}>)");
    let mut fetches: Vec<_> = Vec::new();
    let mut done = true;
    for uids in wanted.chunks(PREVIEW_FETCH_CHUNK) {
        if !interactive_commands.is_empty() {
            done = false;
            break;
        }
        for uid_set in &uid_set_chunks(uids) {
            let chunk: Vec<_> = session.uid_fetch(uid_set, &query).await?.try_collect().await?;
            fetches.extend(chunk);
        }
    }

    // `@mentions` is derived from the same fetched bytes (M-25); the context
    // is empty (matching nothing) when the session couldn't open a cache.
    let matcher = mention_matcher(cache);

    let mut previews = HashMap::new();
    let mut mentions = HashMap::new();
    for fetch in &fetches {
        let (Some(uid), Some(raw)) = (fetch.uid, fetch.body()) else { continue };
        if let Some(preview) = preview_from_raw(raw) {
            previews.insert(Uid(uid), preview);
        }
        if crate::body::mentions_in_raw(&matcher, raw) {
            mentions.insert(Uid(uid), true);
        }
    }
    if previews.is_empty() && mentions.is_empty() {
        return Ok(done);
    }

    tracing::debug!(mailbox = %mailbox_id, previews = previews.len(), mentions = mentions.len(), "fetched message previews");
    let mailbox_id = mailbox_id.clone();
    let cached = cache_op(cache, {
        let mailbox_id = mailbox_id.clone();
        let previews = previews.clone();
        let mentions = mentions.clone();
        move |c| c.update_previews(&mailbox_id, &previews, &mentions)
    })
    .await;
    if let Some(Err(e)) = cached {
        tracing::warn!("failed to cache previews for {mailbox_id}: {e}");
    }
    let _ = events
        .send(AccountEvent::PreviewsFetched {
            mailbox: mailbox_id,
            previews,
            mentions,
        })
        .await;
    Ok(done)
}

/// Fetches the full raw RFC 5322 message of `uid` in whatever mailbox is
/// currently SELECTed. This is the *fallback* body path, used when a
/// message's summary carries no `BODYSTRUCTURE`-derived part structure (see
/// `fetch_body_partial` for the normal path). Uses `BODY.PEEK[]` rather than
/// `BODY[]`/`RFC822` so reading a message doesn't implicitly set `\Seen`
/// server-side - the UI layer decides if/when to mark as read, per the
/// mark-as-read setting (item 1.8).
async fn fetch_body(session: &mut Session<SessionStream>, uid: Uid) -> Result<Option<Vec<u8>>> {
    let fetches: Vec<_> = session.uid_fetch(uid.0.to_string(), "BODY.PEEK[]").await?.try_collect().await?;
    let Some(fetch) = fetches.into_iter().find(|f| f.uid == Some(uid.0)) else {
        return Ok(None);
    };
    Ok(fetch.body().map(|body| body.to_vec()))
}

/// Fetches a message's whole raw RFC 5322 bytes, serving a previously-fetched
/// copy from the flat-file raw-message cache when one exists and storing
/// freshly-fetched bytes back into it. `uidvalidity` is passed through so a
/// recycled uid can never resolve to another message's `.eml`.
///
/// Used by both `AccountCommand::FetchRawMessage` (the .eml export path) and
/// the whole-message fallback inside `fetch_body_cached` - which already
/// downloads the full `BODY.PEEK[]` when a partial fetch isn't possible, so
/// persisting those bytes to the export cache costs nothing extra.
async fn fetch_raw_message_cached(cache: &CacheHandle, session: &mut Session<SessionStream>, mailbox: &MailboxId, uid: Uid, uidvalidity: UidValidity) -> Result<Option<Vec<u8>>> {
    if let Some(cached) = cache_op(cache, {
        let mailbox = mailbox.clone();
        move |c| c.load_raw_message(&mailbox, uid, uidvalidity)
    })
    .await
    {
        match cached {
            Ok(Some(bytes)) => {
                tracing::debug!(?mailbox, uid = uid.0, "FetchRawMessage: served from disk cache");
                return Ok(Some(bytes));
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(?mailbox, uid = uid.0, "failed to read cached raw message: {e}"),
        }
    }
    let Some(raw) = fetch_body(session, uid).await? else {
        return Ok(None);
    };
    if let Some(Err(e)) = cache_op(cache, {
        let mailbox = mailbox.clone();
        let raw = raw.clone();
        move |c| c.store_raw_message(&mailbox, uid, uidvalidity, &raw)
    })
    .await
    {
        tracing::warn!(?mailbox, uid = uid.0, "failed to cache raw message: {e}");
    }
    Ok(Some(raw))
}

/// The `SectionPath` that a `BODY.PEEK[<part_number>]` request resolves to in
/// the `FETCH` response. `BODY.PEEK[1.2]` parses back into the same
/// `SectionPath::Part` value the server's response carries, so `Fetch::section`
/// can match it by equality.
fn part_section_path(part_number: &str) -> SectionPath {
    SectionPath::Part(part_number.split('.').filter_map(|n| n.parse().ok()).collect(), None)
}

/// Assembles one message's [`EmailBody`] from its `FETCH` response, given the
/// message's `BODYSTRUCTURE`-derived part list: the raw `BODY.PEEK[HEADER]`
/// bytes become `EmailBody::headers`, and each text/calendar part's section
/// that the server returned becomes the body's decoded text. Shared by the
/// single-message `fetch_body_partial` and the prefetch's batched fetch.
///
/// Returns `None` (rather than an error) when the response carries no text
/// part for the message; the caller falls back to a whole-message fetch
/// rather than showing an empty pane.
fn body_from_fetch(uid: Uid, fetch: &Fetch, parts: &[BodyPart]) -> Option<EmailBody> {
    let headers = fetch
        .section(&SectionPath::Full(MessageSection::Header))
        .map(crate::body::parse_headers_section)
        .unwrap_or_default();

    let mut fetched: Vec<(String, Vec<u8>)> = Vec::new();
    // A delivery status notification's `message/delivery-status` and
    // `text/rfc822-headers` parts ride along so the reading pane can show the
    // report as a card (M-27) instead of just its prose body.
    for part in parts
        .iter()
        .filter(|p| p.is_text() || p.is_calendar() || p.is_tnef() || p.is_delivery_status() || p.is_rfc822_headers())
    {
        if let Some(bytes) = fetch.section(&part_section_path(&part.part_number)) {
            fetched.push((part.part_number.clone(), bytes.to_vec()));
        }
    }
    if fetched.is_empty() {
        return None;
    }
    Some(crate::body::assemble_body_from_parts(uid, headers, parts, &fetched))
}

/// Fetches just the parts a message viewer needs: the full header block and
/// the bytes of every `text/plain`/`text/html` part, each by its
/// `BODYSTRUCTURE`-derived section path, plus the `text/calendar` part (the
/// iMIP payload the reading pane's banner acts on). Attachment parts (images,
/// documents, ...) are *never* downloaded - `EmailBody::parts` carries their
/// metadata for a later on-demand fetch. One `UID FETCH` round trip covers
/// the header and all fetched parts.
///
/// Returns `None` (rather than an error) when the message has no text parts
/// to fetch or the server didn't return the requested sections; the caller
/// falls back to a whole-message fetch rather than showing an empty pane.
async fn fetch_body_partial(session: &mut Session<SessionStream>, uid: Uid, parts: &[BodyPart]) -> Result<Option<EmailBody>> {
    let text_parts: Vec<&BodyPart> = parts
        .iter()
        .filter(|p| p.is_text() || p.is_calendar() || p.is_tnef() || p.is_delivery_status() || p.is_rfc822_headers())
        .collect();
    if text_parts.is_empty() {
        return Ok(None);
    }

    let mut query = String::from("(BODY.PEEK[HEADER]");
    for part in &text_parts {
        query.push_str(&format!(" BODY.PEEK[{}]", part.part_number));
    }
    query.push(')');

    let fetches: Vec<_> = session.uid_fetch(uid.0.to_string(), &query).await?.try_collect().await?;
    let Some(fetch) = fetches.into_iter().find(|f| f.uid == Some(uid.0)) else {
        return Ok(None);
    };
    Ok(body_from_fetch(uid, &fetch, parts))
}

/// Fetches the text parts of a whole prefetch batch in **one** `UID FETCH`
/// round trip: the full header block and every text/calendar part's bytes for
/// each message, by the `BODYSTRUCTURE`-derived section paths the envelope
/// pass learned (`pf.structures`). The query's part list is the *union* of
/// the batch's part numbers - a message that lacks a part the union mentions
/// simply gets no section back for it. Responses are matched back to their
/// messages by the (explicitly requested) UID data item, so no per-message
/// ordering is assumed.
///
/// Bodies that landed in the cache since the envelope pass (a user click, a
/// previous run) are skipped with one `has_bodies` query rather than
/// re-downloaded - a single blocking-pool hop, where the per-message path
/// paid a `load_body` JSON decode per uid. A message whose response carries
/// no text part degrades to a whole-message fetch, the same fallback
/// `fetch_body_cached` applies. Returns every body actually fetched (a uid
/// already cached, or with nothing readable to fetch, is simply absent) -
/// the prefetch caller only needs the count, but `fetch_bodies_on_demand`
/// needs the bodies themselves to answer its callers.
async fn fetch_bodies_batch(
    cache: &CacheHandle,
    session: &mut Session<SessionStream>,
    mailbox: &MailboxId,
    uidvalidity: UidValidity,
    batch: &[Uid],
    structures: &HashMap<Uid, Vec<BodyPart>>,
) -> Result<Vec<(Uid, EmailBody)>> {
    if batch.is_empty() {
        return Ok(Vec::new());
    }

    // Drop uids whose body landed in the cache since the envelope pass.
    let have = cache_op(cache, {
        let mailbox = mailbox.clone();
        let batch = batch.to_vec();
        move |c| c.has_bodies(&mailbox, &batch, uidvalidity)
    })
    .await
    .and_then(|r| r.ok())
    .unwrap_or_default();
    let batch: Vec<Uid> = batch.iter().copied().filter(|uid| !have.contains(uid)).collect();
    if batch.is_empty() {
        return Ok(Vec::new());
    }

    // Union of the batch's text/calendar part numbers - one query item per
    // distinct part path. A message without any text part never matches a
    // section and falls back to a whole-message fetch below.
    let mut part_numbers: Vec<&str> = Vec::new();
    for parts in batch.iter().filter_map(|uid| structures.get(uid)) {
        for part in parts
            .iter()
            .filter(|p| p.is_text() || p.is_calendar() || p.is_tnef() || p.is_delivery_status() || p.is_rfc822_headers())
        {
            if !part_numbers.contains(&part.part_number.as_str()) {
                part_numbers.push(part.part_number.as_str());
            }
        }
    }

    let mut bodies: Vec<(Uid, EmailBody)> = Vec::new();
    // If nothing in the batch has a text/calendar part to ask for, there's no
    // `UID FETCH` worth sending - every uid needs the whole-message fallback
    // below regardless (previously this returned early here, skipping that
    // fallback entirely: a known but text-less `BODYSTRUCTURE` - not merely
    // absent, which the `None`-structure path already routes straight to the
    // fallback - silently produced no body at all instead of degrading).
    let missing: HashSet<Uid> = if part_numbers.is_empty() {
        batch.iter().copied().collect()
    } else {
        let mut query = String::from("(UID BODY.PEEK[HEADER]");
        for number in &part_numbers {
            query.push_str(" BODY.PEEK[");
            query.push_str(number);
            query.push(']');
        }
        query.push(')');

        // The prefetch caller's batch is at most its policy's batch size
        // (aggressive prefetch lets the user raise it), which still lands
        // in a single (range-compressed) chunk for any sane value; the
        // on-demand caller's batch has no cap, so every chunk
        // `uid_set_chunks` produces gets its own round trip rather than
        // assuming there's only one.
        let mut fetches = Vec::new();
        for set in uid_set_chunks(&batch) {
            let chunk_fetches: Vec<_> = session.uid_fetch(&set, &query).await?.try_collect().await?;
            fetches.extend(chunk_fetches);
        }

        for fetch in &fetches {
            let Some(uid) = fetch.uid.map(Uid) else { continue };
            let Some(parts) = structures.get(&uid) else { continue };
            if let Some(body) = body_from_fetch(uid, fetch, parts) {
                bodies.push((uid, body));
            }
        }

        // Messages the batch response carried no text part for degrade to the
        // whole-message fetch, exactly as the per-message path does.
        batch.iter().copied().filter(|uid| !bodies.iter().any(|(u, _)| u == uid)).collect()
    };
    for uid in &missing {
        match fetch_raw_message_cached(cache, session, mailbox, *uid, uidvalidity).await {
            Ok(Some(raw)) => {
                if let Some(body) = parse_body(*uid, &raw) {
                    bodies.push((*uid, body));
                }
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(?uid, "prefetch: whole-message fallback failed: {e}"),
        }
    }

    if !bodies.is_empty() {
        if let Some(Err(e)) = cache_op(cache, {
            let mailbox = mailbox.clone();
            let bodies = bodies.clone();
            move |c| c.store_bodies(&mailbox, uidvalidity, &bodies)
        })
        .await
        {
            tracing::warn!(?mailbox, "prefetch: failed to cache bodies: {e}");
        }
    }
    Ok(bodies)
}

/// The on-demand counterpart of `fetch_bodies_batch`: answers a batch of
/// `AccountCommand::FetchBody` requests gathered from the command queue
/// (`coalesce_fetch_body`) rather than the prefetch's own known set, so
/// paging quickly through several uncached messages costs one round trip for
/// the whole batch instead of one per message.
///
/// Mirrors `fetch_body_cached`'s per-uid steps, batched: a cached body is
/// served with no round trip at all (`load_bodies`), and every remaining
/// uid's `BODYSTRUCTURE`-derived part structure is learned in one query
/// (`load_summaries`) rather than one cache read per uid. Uids a structure is
/// known for are answered by `fetch_bodies_batch` in a single `UID FETCH`;
/// a uid with no known structure at all - never learned a BODYSTRUCTURE, or
/// its summary isn't cached - is rare enough to fall back to
/// `fetch_body_cached`'s existing per-uid whole-message path, exactly as the
/// single-uid handler already did for that case.
async fn fetch_bodies_on_demand(
    cache: &CacheHandle,
    session: &mut Session<SessionStream>,
    mailbox: &MailboxId,
    uidvalidity: UidValidity,
    uids: &[Uid],
) -> Result<Vec<(Uid, EmailBody)>> {
    if uids.is_empty() {
        return Ok(Vec::new());
    }

    let cached = cache_op(cache, {
        let mailbox = mailbox.clone();
        let uids = uids.to_vec();
        move |c| c.load_bodies(&mailbox, &uids, uidvalidity)
    })
    .await
    .and_then(|r| r.ok())
    .unwrap_or_default();

    let mut results: Vec<(Uid, EmailBody)> = cached.iter().map(|(&uid, body)| (uid, body.clone())).collect();
    let remaining: Vec<Uid> = uids.iter().copied().filter(|uid| !cached.contains_key(uid)).collect();
    tracing::debug!(?mailbox, requested = ?uids, cached = ?cached.keys().collect::<Vec<_>>(), remaining = ?remaining, "fetch_bodies_on_demand: cache split");
    if remaining.is_empty() {
        return Ok(results);
    }

    let summaries = cache_op(cache, {
        let mailbox = mailbox.clone();
        let remaining = remaining.clone();
        move |c| c.load_summaries(&mailbox, &remaining)
    })
    .await
    .and_then(|r| r.ok())
    .unwrap_or_default();

    let mut structures: HashMap<Uid, Vec<BodyPart>> = HashMap::new();
    let mut unstructured: Vec<Uid> = Vec::new();
    for uid in remaining {
        match summaries.get(&uid).and_then(|s| s.structure.clone()) {
            Some(structure) => {
                structures.insert(uid, structure);
            }
            None => unstructured.push(uid),
        }
    }
    tracing::debug!(
        ?mailbox,
        have_summary = ?summaries.keys().collect::<Vec<_>>(),
        structured = ?structures.keys().collect::<Vec<_>>(),
        unstructured = ?unstructured,
        "fetch_bodies_on_demand: structure split"
    );

    let structured_uids: Vec<Uid> = structures.keys().copied().collect();
    let structured_results = fetch_bodies_batch(cache, session, mailbox, uidvalidity, &structured_uids, &structures).await?;
    tracing::debug!(?mailbox, requested = ?structured_uids, got = ?structured_results.iter().map(|(u, _)| *u).collect::<Vec<_>>(), "fetch_bodies_on_demand: fetch_bodies_batch result");
    results.extend(structured_results);

    for uid in unstructured {
        let body = fetch_body_cached(cache, session, mailbox, uid, uidvalidity, None).await?;
        tracing::debug!(?mailbox, uid = uid.0, got_body = body.is_some(), "fetch_bodies_on_demand: unstructured fallback result");
        if let Some(body) = body {
            results.push((uid, body));
        }
    }
    Ok(results)
}

/// Fetches one attachment part's wire bytes for the on-demand
/// `AccountCommand::FetchAttachment`, keyed by its BODYSTRUCTURE-derived part
/// number, and returns them *transfer-decoded* (base64/quoted-printable undone
/// via `transfer_part_bytes`). An embedded `message/rfc822` attachment is
/// returned whole, not re-parsed. Returns `None` if the server didn't return
/// the section (rather than erroring), so the caller can no-op gracefully.
async fn fetch_attachment_part(session: &mut Session<SessionStream>, uid: Uid, part: &BodyPart) -> Result<Option<Vec<u8>>> {
    // `BODY.PEEK[1.2]` parses back into the same `SectionPath::Part` the
    // server's response carries, exactly as `fetch_body_partial` relies on.
    let path = part_section_path(&part.part_number);
    let query = format!("(BODY.PEEK[{}])", part.part_number);
    let fetches: Vec<_> = session.uid_fetch(uid.0.to_string(), &query).await?.try_collect().await?;
    let Some(fetch) = fetches.into_iter().find(|f| f.uid == Some(uid.0)) else {
        return Ok(None);
    };
    let Some(bytes) = fetch.section(&path) else {
        return Ok(None);
    };
    Ok(Some(crate::body::transfer_part_bytes(part, bytes)))
}

/// Fetches one attachment part's bytes for the on-demand
/// `AccountCommand::FetchAttachment`: an ordinary MIME part through
/// `fetch_attachment_part`, or - for the synthetic `tnef:<source>:<index>`
/// part number an inner TNEF attachment carries (item 1.21 / M-45) - the
/// source TNEF part decoded and its `index`-th (1-based) attachment returned.
/// The synthetic number never reaches IMAP: it isn't a valid section path.
async fn fetch_attachment_bytes(
    cache: &CacheHandle,
    session: &mut Session<SessionStream>,
    mailbox: &MailboxId,
    uid: Uid,
    uidvalidity: UidValidity,
    part: &BodyPart,
) -> Result<Option<Vec<u8>>> {
    let Some((source_part, index)) = lookout_core::tnef_attachment_ref(&part.part_number) else {
        return fetch_attachment_part(session, uid, part).await;
    };
    let Some(payload) = fetch_tnef_source(cache, session, mailbox, uid, uidvalidity, source_part).await? else {
        return Ok(None);
    };
    let Ok(contents) = lookout_core::interop::tnef::parse(&payload) else {
        tracing::warn!(?mailbox, uid = uid.0, part = %part.part_number, "FetchAttachment: TNEF payload failed to decode");
        return Ok(None);
    };
    Ok(contents.attachments.get(index - 1).map(|attachment| attachment.data.clone()))
}

/// The transfer-decoded bytes of the TNEF part numbered `source_part`, for a
/// synthetic inner-attachment fetch: the attachment flat-file cache first
/// (an earlier fetch may have stored it), then the message's
/// `BODYSTRUCTURE`-derived part, then a re-derive from the whole raw message
/// when the structure is missing or stale - the same ladder
/// `fetch_stale_part_fallback` uses for ordinary parts.
async fn fetch_tnef_source(
    cache: &CacheHandle,
    session: &mut Session<SessionStream>,
    mailbox: &MailboxId,
    uid: Uid,
    uidvalidity: UidValidity,
    source_part: &str,
) -> Result<Option<Vec<u8>>> {
    if let Some(Ok(Some(bytes))) = cache_op(cache, {
        let mailbox = mailbox.clone();
        let source_part = source_part.to_string();
        move |c| c.load_attachment(&mailbox, uid, uidvalidity, &source_part)
    })
    .await
    {
        return Ok(Some(bytes));
    }

    let structure = cache_op(cache, {
        let mailbox = mailbox.clone();
        move |c| c.load_summary(&mailbox, uid)
    })
    .await
    .and_then(|result| result.ok())
    .flatten()
    .and_then(|summary| summary.structure);
    if let Some(source) = structure
        .as_deref()
        .and_then(|parts| parts.iter().find(|part| part.part_number == source_part && part.is_tnef()))
    {
        return fetch_attachment_part(session, uid, source).await;
    }

    let Some(raw) = fetch_raw_message_cached(cache, session, mailbox, uid, uidvalidity).await? else {
        return Ok(None);
    };
    // Content-type matching only: the real part's filename isn't known when
    // the structure is gone, and `application/ms-tnef` is unique enough.
    let requested = BodyPart {
        part_number: source_part.to_string(),
        content_type: lookout_core::TNEF_CONTENT_TYPE.to_string(),
        charset: None,
        transfer_encoding: None,
        filename: None,
        cid: None,
        size: 0,
        is_attachment: true,
    };
    Ok(crate::body::find_part_in_raw(&raw, &requested))
}

/// Fallback for an attachment part whose section no longer exists on the
/// server: fetch the whole message (serving the raw-message cache when one
/// is already stored) and re-derive the part from its actual bytes via
/// `find_part_in_raw`, which matches by `cid` (inline images), filename, or
/// content type instead of the stale section path. A part structure can go
/// stale when the message is rewritten server-side after its body or
/// summary was cached (mailing-list/gateway/proxy rewrites) - the part is
/// still there, just not at the `BODY[<n>]` path the cache remembers.
/// Returns `Ok(None)` when the part genuinely can't be found, which the
/// caller reports as a missing part.
async fn fetch_stale_part_fallback(
    cache: &CacheHandle,
    session: &mut Session<SessionStream>,
    mailbox: &MailboxId,
    uid: Uid,
    uidvalidity: UidValidity,
    part: &BodyPart,
) -> Result<Option<Vec<u8>>> {
    let Some(raw) = fetch_raw_message_cached(cache, session, mailbox, uid, uidvalidity).await? else {
        return Ok(None);
    };
    let Some(bytes) = crate::body::find_part_in_raw(&raw, part) else {
        return Ok(None);
    };
    tracing::warn!(?mailbox, uid = uid.0, part = %part.part_number, "FetchAttachment: stale part structure - re-derived the part from the whole message");
    Ok(Some(bytes))
}

/// Resolves the body of `uid` in the currently SELECTed mailbox, serving a
/// previously-fetched copy from the on-disk cache when one exists (no network
/// round trip) and storing freshly-fetched bodies back into it, so re-opening
/// a message doesn't re-download it. `uidvalidity` is passed through to the
/// cache so a recycled uid can never resolve to another message's body.
///
/// The fetch itself is `BODYSTRUCTURE`-driven when a part structure is
/// available - `known_structure` (the prefetch path already learned it) or
/// the message's cached summary - and falls back to a whole-message
/// `BODY.PEEK[]` fetch otherwise. The result is an assembled [`EmailBody`]
/// either way.
async fn fetch_body_cached(
    cache: &CacheHandle,
    session: &mut Session<SessionStream>,
    mailbox: &MailboxId,
    uid: Uid,
    uidvalidity: UidValidity,
    known_structure: Option<&[BodyPart]>,
) -> Result<Option<EmailBody>> {
    if let Some(cached) = cache_op(cache, {
        let mailbox = mailbox.clone();
        move |c| c.load_body(&mailbox, uid, uidvalidity)
    })
    .await
    {
        match cached {
            Ok(Some(body)) => {
                tracing::debug!(?mailbox, uid = uid.0, "FetchBody: served from disk cache");
                return Ok(Some(body));
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(?mailbox, uid = uid.0, "failed to read cached message body: {e}"),
        }
    }
    // The part structure that makes a partial fetch possible: prefer the
    // caller-provided one (the prefetch learns it in its envelope pass), else
    // the cached summary's (the open-folder path synced it). Messages whose
    // summaries predate BODYSTRUCTURE fetching - or servers that never
    // returned one - fall back to the whole-message fetch below.
    let structure = match known_structure {
        Some(structure) => Some(structure.to_vec()),
        None => cache_op(cache, {
            let mailbox = mailbox.clone();
            move |c| c.load_summary(&mailbox, uid)
        })
        .await
        .and_then(|r| r.ok())
        .flatten()
        .and_then(|s| s.structure),
    };
    let body = match &structure {
        Some(parts) => match fetch_body_partial(session, uid, parts).await {
            // A partial fetch that fails - or yields nothing readable (a
            // weird server, a structure that didn't match reality, or text
            // parts that didn't decode) - must degrade to the whole-message
            // fetch, not an empty reading pane.
            Ok(Some(body)) if body.text_body.is_some() || body.html_body.is_some() => Some(body),
            _ => fetch_raw_message_cached(cache, session, mailbox, uid, uidvalidity)
                .await?
                .and_then(|raw| parse_body(uid, &raw)),
        },
        None => fetch_raw_message_cached(cache, session, mailbox, uid, uidvalidity)
            .await?
            .and_then(|raw| parse_body(uid, &raw)),
    };
    if let Some(body) = &body {
        if let Some(Err(e)) = cache_op(cache, {
            let mailbox = mailbox.clone();
            let body = body.clone();
            move |c| c.store_body(&mailbox, uid, uidvalidity, &body)
        })
        .await
        {
            tracing::warn!(?mailbox, uid = uid.0, "failed to cache message body: {e}");
        }
    }
    Ok(body)
}

#[cfg(test)]
mod interrupt_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejected_starttls_never_sends_credentials() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"* OK test server\r\n").await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut command = String::new();
            reader.read_line(&mut command).await.unwrap();
            let tag = command.split_whitespace().next().unwrap();
            assert_eq!(command.trim_end(), format!("{tag} STARTTLS"));
            reader.get_mut().write_all(format!("{tag} NO TLS unavailable\r\n").as_bytes()).await.unwrap();
            let mut rest = Vec::new();
            reader.read_to_end(&mut rest).await.unwrap();
            assert!(rest.is_empty(), "client sent data after rejected STARTTLS");
        });
        let endpoint = crate::EndpointConfig {
            host: "127.0.0.1".into(),
            port,
            security: Security::StartTls,
            username: "test-user".into(),
        };
        let config = AccountConfig {
            account_id: AccountId("test".into()),
            display_name: "Test".into(),
            email: "test@example.com".into(),
            mention_addresses: Vec::new(),
            mention_names: Vec::new(),
            local_focus_enabled: false,
            local_focus_contacts: Vec::new(),
            imap: endpoint.clone(),
            smtp: endpoint,
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            assert!(login(&config, Credential::Password("secret".into())).await.is_err());
            server.await.unwrap();
        })
        .await
        .unwrap();
    }

    /// A STARTTLS account upgrades the connection before it logs in: the
    /// server sees `STARTTLS` in plaintext, completes a TLS handshake, and
    /// only then receives the credentials. Uses a throwaway CA and a
    /// `127.0.0.1` certificate from `testdata/` (`openssl`, P-256, 100 years).
    #[tokio::test]
    async fn starttls_upgrades_before_sending_credentials() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio_rustls::rustls::pki_types::pem::PemObject;
        use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

        crate::connection::ensure_crypto_provider_installed();
        let ca = CertificateDer::from_pem_slice(include_bytes!("testdata/test-ca.pem")).unwrap();
        let _ = crate::connection::TEST_ROOT_CERTIFICATE.set(ca);
        let server_cert = CertificateDer::from_pem_slice(include_bytes!("testdata/test-server.pem")).unwrap();
        let server_key = PrivateKeyDer::from_pem_slice(include_bytes!("testdata/test-server.key")).unwrap();
        let server_config = tokio_rustls::rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![server_cert], server_key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(server_config));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"* OK test server\r\n").await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut command = String::new();
            reader.read_line(&mut command).await.unwrap();
            let tag = command.split_whitespace().next().unwrap().to_string();
            assert_eq!(command.trim_end(), format!("{tag} STARTTLS"));
            reader.get_mut().write_all(format!("{tag} OK Begin TLS negotiation now\r\n").as_bytes()).await.unwrap();
            assert!(reader.buffer().is_empty(), "client sent data before the TLS handshake");
            let tls = acceptor.accept(reader.into_inner()).await.expect("TLS handshake");
            let mut reader = BufReader::new(tls);
            let mut login = String::new();
            reader.read_line(&mut login).await.unwrap();
            let tag = login.split_whitespace().next().unwrap().to_string();
            reader
                .get_mut()
                .write_all(format!("{tag} NO [AUTHENTICATIONFAILED] test server\r\n").as_bytes())
                .await
                .unwrap();
            reader.get_mut().flush().await.unwrap();
            login
        });
        let endpoint = crate::EndpointConfig {
            host: "127.0.0.1".into(),
            port,
            security: Security::StartTls,
            username: "test-user".into(),
        };
        let config = AccountConfig {
            account_id: AccountId("test".into()),
            display_name: "Test".into(),
            email: "test@example.com".into(),
            mention_addresses: Vec::new(),
            mention_names: Vec::new(),
            local_focus_enabled: false,
            local_focus_contacts: Vec::new(),
            imap: endpoint.clone(),
            smtp: endpoint,
        };
        let login = tokio::time::timeout(Duration::from_secs(5), async {
            let result = login(&config, Credential::Password("secret".into())).await;
            assert!(matches!(result, Err(Error::AuthRejected(_))), "{:?}", result.err());
            server.await.unwrap()
        })
        .await
        .unwrap();
        assert!(login.contains("LOGIN") && login.contains("test-user") && login.contains("secret"), "{login:?}");
    }

    /// `OutboxContents` rows (item 1.14): decoded display fields, Bcc kept
    /// out of the visible recipients, failed state carried, oldest due first,
    /// undecodable payloads skipped.
    #[test]
    fn outbox_items_list_display_fields_without_bcc() {
        let now = chrono::Utc::now();
        let payload = |subject: &str, recipients: &[&str], bcc: &[&str]| {
            serde_json::to_vec(&OutboxMessage {
                from: "me@example.com".into(),
                recipients: recipients.iter().map(|r| r.to_string()).collect(),
                raw_base64: String::new(),
                draft_message_id: Some(format!("{subject}@lookout.local")),
                subject: subject.into(),
                bcc: bcc.iter().map(|b| b.to_string()).collect(),
                request_delivery_receipt: false,
            })
            .unwrap()
        };
        let entry = |id: i64, due: chrono::DateTime<chrono::Utc>, state, payload: Vec<u8>| crate::cache::OutboxEntry {
            id,
            account_id: AccountId("acct".into()),
            not_before: due,
            attempts: 0,
            payload,
            state,
        };
        let items = outbox_items(vec![
            entry(
                1,
                now + chrono::Duration::hours(2),
                crate::cache::OutboxState::Pending,
                payload("later", &["a@example.com", "Hidden@Example.com"], &["Ada <hidden@example.com>"]),
            ),
            entry(2, now, crate::cache::OutboxState::Failed, payload("failed", &["b@example.com"], &[])),
            entry(3, now, crate::cache::OutboxState::Pending, b"not json".to_vec()),
        ]);
        assert_eq!(items.iter().map(|i| i.id).collect::<Vec<_>>(), vec![2, 1]);
        assert!(items[0].failed);
        assert_eq!(items[1].subject, "later");
        assert_eq!(items[1].recipients, vec!["a@example.com".to_string()]);
        assert_eq!(items[1].draft_message_id.as_deref(), Some("later@lookout.local"));
    }

    fn mailbox(account_id: &AccountId, name: &str, role: MailboxRole, unread: u32) -> Mailbox {
        Mailbox {
            id: MailboxId::new(account_id, name),
            account_id: account_id.clone(),
            name: name.to_string(),
            parent: None,
            delimiter: '/',
            role,
            uidvalidity: UidValidity(1),
            uidnext: 1,
            highest_modseq: None,
            total: 0,
            unread,
            flags: vec![],
            subscribed: true,
        }
    }

    #[test]
    fn count_queue_puts_the_open_folder_first_then_the_inbox() {
        let account = AccountId("acc".into());
        let folders = vec![
            mailbox(&account, "Archive", MailboxRole::Archive, 0),
            mailbox(&account, "INBOX", MailboxRole::Inbox, 0),
            mailbox(&account, "Work", MailboxRole::Custom, 0),
        ];
        let open = MailboxId::new(&account, "Work");
        let queue: Vec<MailboxId> = queue_folder_counts(&folders, &open).into();
        assert_eq!(
            queue,
            vec![MailboxId::new(&account, "Work"), MailboxId::new(&account, "INBOX"), MailboxId::new(&account, "Archive"),]
        );
    }

    #[test]
    fn count_queue_covers_every_folder_exactly_once() {
        // The open folder is also the Inbox here - it must not be queued
        // twice by matching both the "current" and the "inbox" rank.
        let account = AccountId("acc".into());
        let folders = vec![mailbox(&account, "INBOX", MailboxRole::Inbox, 0), mailbox(&account, "Work", MailboxRole::Custom, 0)];
        let queue: Vec<MailboxId> = queue_folder_counts(&folders, &MailboxId::new(&account, "INBOX")).into();
        assert_eq!(queue, vec![MailboxId::new(&account, "INBOX"), MailboxId::new(&account, "Work")]);
    }

    /// Paging quickly through several uncached messages queues one
    /// `FetchBody` per selection change - `coalesce_fetch_body` must gather
    /// all of them (draining `pending` before the channel, both in arrival
    /// order) so the main loop answers them with a single round trip, and
    /// stop cleanly the moment it hits a different mailbox's request.
    #[test]
    fn coalesce_fetch_body_gathers_same_mailbox_requests_in_order() {
        let account = AccountId("acc".into());
        let mailbox_a = MailboxId::new(&account, "INBOX");
        let mailbox_b = MailboxId::new(&account, "Archive");

        let (tx, rx) = async_channel::unbounded();
        // Already sitting in the channel: two more same-mailbox requests,
        // then a different mailbox's request that must stop the coalesce.
        tx.send_blocking(AccountCommand::FetchBody {
            mailbox: mailbox_a.clone(),
            uid: Uid(2),
        })
        .unwrap();
        tx.send_blocking(AccountCommand::FetchBody {
            mailbox: mailbox_a.clone(),
            uid: Uid(3),
        })
        .unwrap();
        tx.send_blocking(AccountCommand::FetchBody {
            mailbox: mailbox_b.clone(),
            uid: Uid(9),
        })
        .unwrap();

        // Already sitting in `pending`, as if peeked by an earlier call and
        // not consumed - must drain before the channel is even touched.
        let mut pending: VecDeque<AccountCommand> = VecDeque::from([AccountCommand::FetchBody {
            mailbox: mailbox_a.clone(),
            uid: Uid(1),
        }]);

        let uids = coalesce_fetch_body(&mailbox_a, Uid(0), &mut pending, &rx);
        assert_eq!(uids, vec![Uid(0), Uid(1), Uid(2), Uid(3)], "pending drains before the channel, both in arrival order");

        // The different-mailbox request that stopped the coalesce is back at
        // the front of `pending`, unchanged - the very next thing to process.
        assert_eq!(pending.len(), 1);
        assert!(matches!(pending.front(), Some(AccountCommand::FetchBody { mailbox, uid }) if *mailbox == mailbox_b && *uid == Uid(9)));
    }

    /// A non-`FetchBody` command must stop the coalesce and land back at the
    /// front of `pending` untouched, leaving whatever's still behind it in
    /// the channel exactly where it was - order is preserved for everything
    /// this function didn't fold into the batch.
    #[test]
    fn coalesce_fetch_body_stops_at_a_non_fetch_body_command_and_puts_it_back() {
        let account = AccountId("acc".into());
        let mailbox_a = MailboxId::new(&account, "INBOX");

        let (tx, rx) = async_channel::unbounded();
        tx.send_blocking(AccountCommand::FetchBody {
            mailbox: mailbox_a.clone(),
            uid: Uid(2),
        })
        .unwrap();
        tx.send_blocking(AccountCommand::Refresh).unwrap();
        tx.send_blocking(AccountCommand::FetchBody {
            mailbox: mailbox_a.clone(),
            uid: Uid(3),
        })
        .unwrap();

        let mut pending: VecDeque<AccountCommand> = VecDeque::new();
        let uids = coalesce_fetch_body(&mailbox_a, Uid(1), &mut pending, &rx);
        assert_eq!(uids, vec![Uid(1), Uid(2)], "a non-FetchBody command stops the coalesce");

        assert!(matches!(pending.front(), Some(AccountCommand::Refresh)), "the stopping command is put back at the front");
        assert_eq!(pending.len(), 1);
        assert!(
            matches!(rx.try_recv(), Ok(AccountCommand::FetchBody { uid, .. }) if uid == Uid(3)),
            "the channel's remaining item is untouched"
        );
    }

    fn summary(uid: u32, mailbox: &MailboxId, seen: bool) -> EmailSummary {
        let mut flags = std::collections::BTreeSet::new();
        if seen {
            flags.insert(SystemFlagBit::Seen);
        }
        EmailSummary {
            inference_classification: Default::default(),
            uid: Uid(uid),
            mailbox: mailbox.clone(),
            message_id: None,
            in_reply_to: None,
            references: Vec::new(),
            thread_key: lookout_core::thread::ThreadKey(format!("thread-{uid}")),
            subject: Some(format!("Subject {uid}")),
            from: Vec::new(),
            to: Vec::new(),
            cc: Vec::new(),
            date: chrono::Utc::now(),
            flags,
            keywords: std::collections::BTreeSet::new(),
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

    #[test]
    fn first_sync_never_notifies() {
        // An empty pre-sync cache means this mailbox has never synced before
        // (or UIDVALIDITY changed) - every "new" message is really just the
        // whole folder, not something worth a notification.
        let account = AccountId("acc".into());
        let mailbox = MailboxId::new(&account, "INBOX");
        let new_messages = vec![summary(1, &mailbox, false), summary(2, &mailbox, false)];
        assert!(new_unread_for_notification(None, &new_messages).is_empty());
    }

    #[test]
    fn resync_notifies_only_unread_new_messages() {
        let account = AccountId("acc".into());
        let mailbox = MailboxId::new(&account, "INBOX");
        let new_messages = vec![summary(11, &mailbox, false), summary(12, &mailbox, true)];
        let notify = new_unread_for_notification(Some(Uid(10)), &new_messages);
        assert_eq!(notify.iter().map(|m| m.uid).collect::<Vec<_>>(), vec![Uid(11)]);
    }

    #[test]
    fn resync_with_no_new_messages_notifies_nothing() {
        assert!(new_unread_for_notification(Some(Uid(10)), &[]).is_empty());
    }

    #[test]
    fn backfilling_older_mail_below_a_partial_window_never_notifies() {
        // A prefetch-indexed folder caches only its newest window (uids
        // 50..=60 here); its first full sync fetches the older mail as
        // "new", but only a uid above the window actually arrived since.
        let account = AccountId("acc".into());
        let mailbox = MailboxId::new(&account, "Projects");
        let new_messages = vec![summary(3, &mailbox, false), summary(49, &mailbox, false), summary(61, &mailbox, false)];
        let notify = new_unread_for_notification(Some(Uid(60)), &new_messages);
        assert_eq!(notify.iter().map(|m| m.uid).collect::<Vec<_>>(), vec![Uid(61)]);
    }

    #[test]
    fn a_relist_keeps_the_counts_already_learned() {
        // LIST reports no counts, so a re-list arrives all-zero; without the
        // carry-over the sidebar would blank on every Refresh and message move.
        let account = AccountId("acc".into());
        let known = vec![mailbox(&account, "INBOX", MailboxRole::Inbox, 7)];
        let mut relisted = vec![mailbox(&account, "INBOX", MailboxRole::Inbox, 0), mailbox(&account, "New", MailboxRole::Custom, 0)];
        carry_counts_forward(&mut relisted, &known, false);
        assert_eq!(relisted[0].unread, 7);
        // A folder that's new since the last list has nothing to carry over
        // and keeps its zeros until the drain reaches it.
        assert_eq!(relisted[1].unread, 0);
    }

    #[test]
    fn a_list_status_relist_keeps_its_fresh_counts() {
        // A LIST-STATUS list carries authoritative counts and must not be
        // overwritten by the carry-over - a mailbox emptied since the last
        // run reads a real 0, and the stale old count must not come back.
        let account = AccountId("acc".into());
        let mut known = vec![mailbox(&account, "INBOX", MailboxRole::Inbox, 7)];
        let mut relisted = vec![mailbox(&account, "INBOX", MailboxRole::Inbox, 3), mailbox(&account, "New", MailboxRole::Custom, 0)];
        relisted[0].total = 3;
        carry_counts_forward(&mut relisted, &known, true);
        assert_eq!(relisted[0].unread, 3, "the fresh LIST-STATUS count wins");
        assert_eq!(relisted[0].total, 3, "the fresh LIST-STATUS total wins");
        // A modseq the server didn't report is still carried - the incremental
        // sync baseline must survive a re-list.
        known[0].highest_modseq = Some(4_200_000_000);
        let mut relisted = vec![mailbox(&account, "INBOX", MailboxRole::Inbox, 3)];
        carry_counts_forward(&mut relisted, &known, true);
        assert_eq!(relisted[0].highest_modseq, Some(4_200_000_000));
        // ... but a reported one wins.
        let mut relisted = vec![mailbox(&account, "INBOX", MailboxRole::Inbox, 3)];
        relisted[0].highest_modseq = Some(5_000_000_000);
        carry_counts_forward(&mut relisted, &known, true);
        assert_eq!(relisted[0].highest_modseq, Some(5_000_000_000));
    }

    #[test]
    fn a_relist_carries_the_learned_modseq_forward() {
        // LIST can't report `highest_modseq`, so a re-list must not wipe the
        // baseline the incremental-sync paths persist per folder.
        let account = AccountId("acc".into());
        let mut known = vec![mailbox(&account, "INBOX", MailboxRole::Inbox, 0)];
        let mut relisted = vec![mailbox(&account, "INBOX", MailboxRole::Inbox, 0)];
        relisted[0].highest_modseq = Some(4_200_000_000);
        carry_counts_forward(&mut relisted, &known, false);
        assert_eq!(relisted[0].highest_modseq, None);

        let mut relisted = vec![mailbox(&account, "INBOX", MailboxRole::Inbox, 0)];
        known[0].highest_modseq = Some(4_200_000_000);
        carry_counts_forward(&mut relisted, &known, false);
        assert_eq!(relisted[0].highest_modseq, Some(4_200_000_000));
    }

    #[test]
    fn status_query_asks_for_modseq_only_on_condstore_connections() {
        assert_eq!(status_count_query(true), "(MESSAGES UNSEEN UIDNEXT UIDVALIDITY HIGHESTMODSEQ)");
        assert_eq!(status_count_query(false), "(MESSAGES UNSEEN UIDNEXT UIDVALIDITY)");
    }

    #[test]
    fn uid_set_chunks_sorts_dedups_and_compresses_contiguous_runs() {
        let chunks = uid_set_chunks(&[Uid(3), Uid(1), Uid(2), Uid(2), Uid(7), Uid(5), Uid(6)]);
        assert_eq!(chunks, vec!["1:3,5:7"]);
    }

    #[test]
    fn uid_set_chunks_sparse_uids_stay_comma_joined() {
        assert_eq!(uid_set_chunks(&[Uid(1), Uid(3), Uid(5)]), vec!["1,3,5"]);
    }

    /// "Empty folder" flags and expunges only the UIDs its `SEARCH ALL`
    /// returned. A message that arrives after the snapshot has a higher UID
    /// and must not turn up in any generated set - that is what stops the
    /// operation deleting mail the user never saw.
    #[test]
    fn an_empty_folder_set_covers_the_search_snapshot_only() {
        let searched = [Uid(1), Uid(2), Uid(3), Uid(40), Uid(41)];
        let chunks = uid_set_chunks(&searched);
        assert_eq!(chunks, vec!["1:3,40:41"]);
        let covered: Vec<u32> = chunks
            .iter()
            .flat_map(|chunk| chunk.split(','))
            .flat_map(|part| match part.split_once(':') {
                Some((start, end)) => {
                    let start: u32 = start.parse().unwrap();
                    let end: u32 = end.parse().unwrap();
                    (start..=end).collect()
                }
                None => vec![part.parse().unwrap()],
            })
            .collect();
        assert_eq!(covered, vec![1, 2, 3, 40, 41]);
        assert!(!covered.contains(&42), "a message delivered after the search must survive");
    }

    #[test]
    fn uid_set_chunks_a_dense_big_folder_is_one_short_line() {
        // 100k contiguous uids must compress to a single tiny sequence set,
        // not 100k comma-joined numbers on one doomed command line.
        let uids: Vec<Uid> = (1..=100_000).map(Uid).collect();
        assert_eq!(uid_set_chunks(&uids), vec!["1:100000"]);
    }

    #[test]
    fn uid_set_chunks_splits_oversized_sparse_sets_below_the_byte_budget() {
        // 9-digit uids every other number: no run compresses, and 5000 of
        // them render past `UID_SET_BYTE_BUDGET`, so the set must split into
        // multiple lines, each under the budget and together covering exactly
        // the input.
        let uids: Vec<Uid> = (0..5000).map(|i| Uid(10_000_001 + i * 2)).collect();
        let chunks = uid_set_chunks(&uids);
        assert!(chunks.len() > 1, "expected the set to split, got {} chunk(s)", chunks.len());
        for chunk in &chunks {
            assert!(chunk.len() <= UID_SET_BYTE_BUDGET, "chunk of {} bytes exceeds the budget", chunk.len());
            for part in chunk.split(',') {
                let parsed: u32 = part.parse().unwrap_or_else(|_| panic!("chunk holds a non-UID token: {part:?}"));
                assert_eq!(parsed % 2, 1, "chunk lost a uid or gained one: {parsed}");
            }
        }
        let union: Vec<u32> = chunks.iter().flat_map(|chunk| chunk.split(',')).map(|part| part.parse().unwrap()).collect();
        assert_eq!(union, uids.iter().map(|u| u.0).collect::<Vec<_>>());
    }

    #[test]
    fn uid_set_chunks_empty_input_sends_no_command() {
        assert!(uid_set_chunks(&[]).is_empty());
    }

    /// `RevertMove` finds moved messages through the ledger: an entry is
    /// handed out once, only for the destination it actually went to, with
    /// whatever was known (COPYUID UID and/or cached Message-ID); a message
    /// with neither isn't recorded at all.
    #[test]
    fn move_ledger_maps_a_moved_uid_to_its_destination_once() {
        let account = AccountId("acc".into());
        let inbox = MailboxId::new(&account, "INBOX");
        let trash = MailboxId::new(&account, "Trash");
        let archive = MailboxId::new(&account, "Archive");
        let mut ledger = MoveLedger::default();
        let ids = HashMap::from([(Uid(10), "a@x".to_string()), (Uid(12), "c@x".to_string())]);
        ledger.record(&inbox, &trash, &[Uid(10), Uid(11), Uid(12), Uid(13)], &[(Uid(10), Uid(501)), (Uid(11), Uid(502))], &ids);

        assert_eq!(ledger.take(&inbox, Uid(10), &archive), None, "wrong destination");
        let first = ledger.take(&inbox, Uid(10), &trash).unwrap();
        assert_eq!((first.new_uid, first.message_id.as_deref()), (Some(Uid(501)), Some("a@x")));
        assert_eq!(ledger.take(&inbox, Uid(10), &trash), None, "handed out once");
        assert_eq!(ledger.take(&inbox, Uid(11), &trash).unwrap().new_uid, Some(Uid(502)));
        let by_id = ledger.take(&inbox, Uid(12), &trash).unwrap();
        assert_eq!((by_id.new_uid, by_id.message_id.as_deref()), (None, Some("c@x")), "no COPYUID: Message-ID only");
        assert_eq!(ledger.take(&inbox, Uid(13), &trash), None, "nothing to find it by");
        assert_eq!(ledger.take(&trash, Uid(501), &inbox), None, "never recorded");
    }

    /// `UnsnoozeMessages` picks the server path only for messages the ledger
    /// saw move to Scheduled (item 1.15).
    #[test]
    fn move_ledger_reports_moves_to_a_given_folder() {
        let account = AccountId("acc".into());
        let inbox = MailboxId::new(&account, "INBOX");
        let scheduled = MailboxId::new(&account, "Scheduled");
        let trash = MailboxId::new(&account, "Trash");
        let mut ledger = MoveLedger::default();
        ledger.record(&inbox, &scheduled, &[Uid(4)], &[(Uid(4), Uid(90))], &HashMap::new());
        ledger.record(&inbox, &trash, &[Uid(5)], &[(Uid(5), Uid(91))], &HashMap::new());
        assert!(ledger.moved_any(&inbox, &[Uid(4), Uid(7)], &scheduled));
        assert!(!ledger.moved_any(&inbox, &[Uid(5)], &scheduled));
        assert!(!ledger.moved_any(&trash, &[Uid(4)], &scheduled));
    }

    /// The Scheduled folder is found by name, case-insensitively, at the top
    /// level only.
    #[test]
    fn scheduled_folder_is_the_top_level_scheduled_mailbox() {
        let account = AccountId("acc".into());
        let folders = vec![
            mailbox(&account, "INBOX", MailboxRole::Inbox, 0),
            mailbox(&account, "Projects/Scheduled", MailboxRole::Custom, 0),
            mailbox(&account, "SCHEDULED", MailboxRole::Custom, 0),
        ];
        assert_eq!(scheduled_folder(&folders, &account), Some(("SCHEDULED".to_string(), MailboxId::new(&account, "SCHEDULED"))));
        assert_eq!(scheduled_folder(&folders[..2], &account), None);
    }

    /// The wake pass takes everything due and reports the next wake time;
    /// `earliest` folds the session's several due times into one.
    #[test]
    fn due_wakes_split_due_items_from_the_next_wake() {
        let now = chrono::Utc::now();
        let item = |uid: u32, minutes: i64| ScheduledItem {
            uid: Uid(uid),
            until: now + chrono::Duration::minutes(minutes),
            keywords: vec![lookout_core::snooze_keyword(now + chrono::Duration::minutes(minutes))],
        };
        let items = vec![item(1, -5), item(2, 0), item(3, 30), item(4, 10)];
        let (due, next) = due_wakes(&items, now);
        assert_eq!(due.iter().map(|i| i.uid).collect::<Vec<_>>(), vec![Uid(1), Uid(2)]);
        assert_eq!(next, Some(now + chrono::Duration::minutes(10)));
        assert_eq!(due_wakes(&[], now), (Vec::new(), None));
        assert_eq!(
            earliest([None, Some(now), Some(now - chrono::Duration::seconds(1)), None]),
            Some(now - chrono::Duration::seconds(1))
        );
        assert_eq!(earliest([None, None]), None);
    }

    /// The ledger stays bounded: the oldest moves are forgotten first.
    #[test]
    fn move_ledger_evicts_the_oldest_entries_past_capacity() {
        let account = AccountId("acc".into());
        let inbox = MailboxId::new(&account, "INBOX");
        let trash = MailboxId::new(&account, "Trash");
        let mut ledger = MoveLedger::default();
        let uids: Vec<Uid> = (0..MOVE_LEDGER_CAPACITY as u32 + 3).map(Uid).collect();
        let moved: Vec<(Uid, Uid)> = uids.iter().map(|uid| (*uid, Uid(uid.0 + 100_000))).collect();
        ledger.record(&inbox, &trash, &uids, &moved, &HashMap::new());

        assert_eq!(ledger.entries.len(), MOVE_LEDGER_CAPACITY);
        assert_eq!(ledger.take(&inbox, Uid(2), &trash), None, "evicted");
        assert_eq!(ledger.take(&inbox, Uid(3), &trash).unwrap().new_uid, Some(Uid(100_003)));
    }

    /// A copy's ledger entry carries the target's pre-copy UIDNEXT, so
    /// `RevertCopy`'s Message-ID fallback can't reach a message that was
    /// already there; a move's entry has no floor.
    #[test]
    fn copy_ledger_entries_carry_the_target_floor() {
        let account = AccountId("acc".into());
        let inbox = MailboxId::new(&account, "INBOX");
        let projects = MailboxId::new(&account, "Projects");
        let ids: HashMap<Uid, String> = [(Uid(7), "a@example.com".to_string())].into();
        let mut copies = MoveLedger::default();
        copies.record_above(&inbox, &projects, &[Uid(6), Uid(7)], &[(Uid(6), Uid(40))], &ids, Some(Uid(40)));

        let by_uid = copies.take(&inbox, Uid(6), &projects).unwrap();
        assert_eq!((by_uid.new_uid, by_uid.floor), (Some(Uid(40)), Some(Uid(40))));
        let by_id = copies.take(&inbox, Uid(7), &projects).unwrap();
        assert_eq!(by_id.new_uid, None);
        assert_eq!(by_id.message_id.as_deref(), Some("a@example.com"));
        assert_eq!(by_id.floor, Some(Uid(40)));

        let mut moves = MoveLedger::default();
        moves.record(&inbox, &projects, &[Uid(7)], &[], &ids);
        assert_eq!(moves.take(&inbox, Uid(7), &projects).unwrap().floor, None);
    }

    #[test]
    fn mark_count_changes_flags_moved_counts_and_skips_unchanged() {
        let account = AccountId("acc".into());
        let inbox = MailboxId::new(&account, "INBOX");
        let archive = MailboxId::new(&account, "Archive");
        let current = inbox.clone();
        let previous = vec![mailbox(&account, "INBOX", MailboxRole::Inbox, 2), mailbox(&account, "Archive", MailboxRole::Archive, 5)];
        let mut listed = vec![mailbox(&account, "INBOX", MailboxRole::Inbox, 2), mailbox(&account, "Archive", MailboxRole::Archive, 6)];
        listed[0].total = 9; // the open folder's total moved too
        let mut dirty = HashSet::new();
        let open_changed = mark_count_changes(&previous, &listed, &current, &mut dirty);
        assert!(open_changed, "the open folder's count moved");
        assert_eq!(dirty, HashSet::from([archive]), "only the off-screen moved mailbox is marked");

        // Unchanged counts mark nothing.
        let mut dirty = HashSet::new();
        let open_changed = mark_count_changes(&previous, &previous, &current, &mut dirty);
        assert!(!open_changed);
        assert!(dirty.is_empty());
    }

    #[test]
    fn mark_count_changes_treats_a_modseq_advance_as_a_change() {
        let account = AccountId("acc".into());
        let inbox = MailboxId::new(&account, "INBOX");
        let previous = vec![mailbox(&account, "INBOX", MailboxRole::Inbox, 2)];
        let mut listed = vec![mailbox(&account, "INBOX", MailboxRole::Inbox, 2)];
        listed[0].highest_modseq = Some(4_200_000_000);
        let mut dirty = HashSet::new();
        // The open folder changed -> reported, not dirtied.
        assert!(mark_count_changes(&previous, &listed, &inbox, &mut dirty));
        assert!(dirty.is_empty());
        // An off-screen folder with a fresh modseq is dirtied - the same
        // `changed` semantics as `refresh_folder_counts`.
        let work = MailboxId::new(&account, "Work");
        let previous = vec![mailbox(&account, "INBOX", MailboxRole::Inbox, 2), mailbox(&account, "Work", MailboxRole::Custom, 2)];
        let mut listed = vec![mailbox(&account, "Work", MailboxRole::Custom, 2)];
        listed[0].highest_modseq = Some(4_200_000_000);
        let mut dirty = HashSet::new();
        assert!(!mark_count_changes(&previous, &listed, &inbox, &mut dirty));
        assert_eq!(dirty, HashSet::from([work]));
    }

    #[test]
    fn move_unread_delta_shifts_both_ends_only_when_something_was_unread() {
        let account = AccountId("acc".into());
        let inbox = MailboxId::new(&account, "INBOX");
        let trash = MailboxId::new(&account, "Trash");
        let mut folders = vec![
            mailbox(&account, "INBOX", MailboxRole::Inbox, 5),
            mailbox(&account, "Trash", MailboxRole::Trash, 1),
            mailbox(&account, "Archive", MailboxRole::Archive, 3),
        ];
        assert!(apply_move_unread_delta(&mut folders, &inbox, Some(&trash), 2, 2));
        assert_eq!(folders[0].unread, 3, "the moved unread messages leave the source");
        assert_eq!(folders[1].unread, 3, "and arrive at the destination");
        assert_eq!(folders[2].unread, 3, "uninvolved folders keep their counts");

        // A move of already-read messages changes no badge, so the caller
        // publishes nothing for it.
        assert!(!apply_move_unread_delta(&mut folders, &inbox, Some(&trash), 0, 0));
        assert_eq!((folders[0].unread, folders[1].unread), (3, 3));
    }

    #[test]
    fn move_unread_delta_saturates_and_tolerates_a_missing_destination() {
        let account = AccountId("acc".into());
        let inbox = MailboxId::new(&account, "INBOX");
        let ghost = MailboxId::new(&account, "Ghost");
        let mut folders = vec![mailbox(&account, "INBOX", MailboxRole::Inbox, 1)];
        // The count can lag the cache (another device just read a message);
        // the best-effort math must not wrap.
        assert!(apply_move_unread_delta(&mut folders, &inbox, Some(&ghost), 3, 3));
        assert_eq!(folders[0].unread, 0);
        // Neither side present - a folder list that hasn't caught up yet -
        // changes nothing, so nothing publishes.
        assert!(!apply_move_unread_delta(&mut folders, &ghost, None, 1, 1));
    }

    #[test]
    fn move_unread_delta_models_a_wake_arriving_all_unread() {
        let account = AccountId("acc".into());
        let scheduled = MailboxId::new(&account, "Scheduled");
        let inbox = MailboxId::new(&account, "INBOX");
        let mut folders = vec![mailbox(&account, "INBOX", MailboxRole::Inbox, 4), mailbox(&account, "Scheduled", MailboxRole::Custom, 3)];
        // Waking strips \Seen: only the previously unread leave Scheduled,
        // every woken message lands in the Inbox unread.
        assert!(apply_move_unread_delta(&mut folders, &scheduled, Some(&inbox), 2, 5));
        assert_eq!(folders[1].unread, 1);
        assert_eq!(folders[0].unread, 9);
    }

    fn unread_summary(mailbox_id: &MailboxId, uid: u32, unread: bool) -> EmailSummary {
        EmailSummary {
            inference_classification: Default::default(),
            uid: Uid(uid),
            mailbox: mailbox_id.clone(),
            message_id: Some(format!("<{uid}@example.com>")),
            in_reply_to: None,
            references: Vec::new(),
            thread_key: lookout_core::ThreadKey(String::new()),
            subject: None,
            from: Vec::new(),
            to: Vec::new(),
            cc: Vec::new(),
            date: chrono::Utc::now(),
            flags: if unread {
                std::collections::BTreeSet::new()
            } else {
                std::collections::BTreeSet::from([SystemFlagBit::Seen])
            },
            keywords: std::collections::BTreeSet::new(),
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

    #[tokio::test]
    async fn cached_move_info_counts_unread_and_bares_message_ids() {
        let tag = uuid::Uuid::new_v4().to_string();
        let account_id = AccountId(format!("/test/session_move_info_{tag}"));
        let cache: CacheHandle = std::sync::Arc::new(Some(crate::cache::Cache::open(&account_id).unwrap()));
        let mailbox_id = MailboxId::new(&account_id, "INBOX");
        let stored = cache_op(&cache, {
            let mailbox_id = mailbox_id.clone();
            let messages = vec![
                unread_summary(&mailbox_id, 1, true),
                unread_summary(&mailbox_id, 2, false),
                unread_summary(&mailbox_id, 3, true),
            ];
            move |c| c.replace_messages(&mailbox_id, UidValidity(1), &messages)
        })
        .await;
        assert!(matches!(stored, Some(Ok(()))));

        let info = cached_move_info(&cache, &mailbox_id, &[Uid(1), Uid(2), Uid(3), Uid(9)]).await;
        assert_eq!(info.unread, 2, "only the unread cached messages count");
        assert_eq!(info.message_ids.get(&Uid(2)).map(String::as_str), Some("2@example.com"));
        assert_eq!(info.message_ids.len(), 3, "an uncached uid contributes nothing");

        if let Ok(entries) = std::fs::read_dir(crate::cache::cache_info().0) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().contains(&tag) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }

    /// A stored category change reports the affected Message-IDs and the
    /// added/removed keys - what the app mirrors to Graph (item 5.4).
    #[tokio::test]
    async fn emit_categories_changed_reports_keys_and_message_ids() {
        let tag = uuid::Uuid::new_v4().to_string();
        let account_id = AccountId(format!("/test/session_categories_{tag}"));
        let cache: CacheHandle = std::sync::Arc::new(Some(crate::cache::Cache::open(&account_id).unwrap()));
        let mailbox_id = MailboxId::new(&account_id, "INBOX");
        let mut message = unread_summary(&mailbox_id, 1, true);
        message.message_id = Some("<one@example.com>".to_string());
        let stored = cache_op(&cache, {
            let mailbox_id = mailbox_id.clone();
            move |c| c.replace_messages(&mailbox_id, UidValidity(1), &[message])
        })
        .await;
        assert!(matches!(stored, Some(Ok(()))));

        let summaries = load_summaries_for(&cache, &mailbox_id, &[Uid(1)]).await;
        assert_eq!(summaries.len(), 1);

        let (tx, rx) = async_channel::bounded(4);
        emit_categories_changed(&tx, &summaries, &[lookout_core::tag_keyword("work")], &[lookout_core::tag_keyword("red")]).await;
        match rx.recv().await.unwrap() {
            AccountEvent::CategoriesChanged { updates } => {
                assert_eq!(updates, vec![("<one@example.com>".to_string(), vec!["work".to_string()])]);
            }
            other => panic!("expected CategoriesChanged, got {other:?}"),
        }

        if let Ok(entries) = std::fs::read_dir(crate::cache::cache_info().0) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().contains(&tag) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }

    #[test]
    fn apply_status_items_fills_the_count_fields() {
        let account = AccountId("acc".into());
        let mut m = mailbox(&account, "INBOX", MailboxRole::Inbox, 0);
        apply_status_items(
            &mut m,
            &[
                StatusAttribute::Messages(42),
                StatusAttribute::Unseen(7),
                StatusAttribute::UidNext(100),
                StatusAttribute::UidValidity(1),
                StatusAttribute::HighestModSeq(12345),
            ],
        );
        assert_eq!(m.total, 42);
        assert_eq!(m.unread, 7);
        assert_eq!(m.uidnext, 100);
        assert_eq!(m.uidvalidity, UidValidity(1));
        assert_eq!(m.highest_modseq, Some(12345));
        // Items not requested leave the LIST-only defaults alone.
        let mut m = mailbox(&account, "INBOX", MailboxRole::Inbox, 0);
        apply_status_items(&mut m, &[StatusAttribute::Messages(3)]);
        assert_eq!(m.total, 3);
        assert_eq!(m.unread, 0);
        assert_eq!(m.highest_modseq, None);
    }

    #[test]
    fn mailbox_from_list_parts_skips_noselect_and_maps_the_rest() {
        let account = AccountId("acc".into());
        assert!(mailbox_from_list_parts(&account, "INBOX", Some("/"), &[]).is_some());
        assert!(mailbox_from_list_parts(&account, "NoAccess", Some("/"), &[NameAttribute::NoSelect]).is_none());
        // Gmail's non-selectable hierarchy nodes use the RFC 5258 extension
        // attribute instead of `\Noselect`. Letting these through put
        // `[Gmail]` in the prefetch list, where `SELECT` answered
        // NONEXISTENT and took the account session down with it.
        assert!(mailbox_from_list_parts(
            &account,
            "[Gmail]",
            Some("/"),
            &[NameAttribute::Extension("\\HasChildren".into()), NameAttribute::Extension("\\NonExistent".into())]
        )
        .is_none());
        assert!(mailbox_from_list_parts(&account, "Registrations", Some("/"), &[NameAttribute::Extension("\\nonexistent".into())]).is_none());
        // The role comes from the special-use attribute, not the name: a
        // localized Gmail folder carries `\Sent` under any name.
        let (m, attributed) = mailbox_from_list_parts(&account, "[Gmail]/Gesendet", Some("/"), &[NameAttribute::Sent]).unwrap();
        assert_eq!(m.id, MailboxId::new(&account, "[Gmail]/Gesendet"));
        assert_eq!(m.name, "Gesendet");
        assert_eq!(m.delimiter, '/');
        assert_eq!(m.role, MailboxRole::Sent);
        assert!(attributed);
        // XLIST-era attributes arrive as extensions.
        let (m, _) = mailbox_from_list_parts(&account, "[Gmail]/Spam", Some("/"), &[NameAttribute::Extension("\\Spam".into())]).unwrap();
        assert_eq!(m.role, MailboxRole::Junk);
        // `flags` keeps the spelling the folder menu compares against.
        let (m, _) = mailbox_from_list_parts(&account, "Leaf", Some("/"), &[NameAttribute::NoInferiors]).unwrap();
        assert_eq!(m.flags, vec!["NoInferiors".to_string()]);
        // A name guess is a guess, and says so.
        let (m, attributed) = mailbox_from_list_parts(&account, "Sent", Some("/"), &[]).unwrap();
        assert_eq!(m.role, MailboxRole::Sent);
        assert!(!attributed);
    }

    #[test]
    fn gmail_labels_named_like_its_folders_do_not_take_their_roles() {
        // Issue #6: a Gmail account with "Sent" and "Deleted Items" labels
        // showed two "Sent Items" and two "Deleted Items" folders.
        let account = AccountId("acc".into());
        let hc = || NameAttribute::Extension("\\HasNoChildren".into());
        let entries: Vec<(&str, Vec<NameAttribute>)> = vec![
            ("INBOX", vec![hc()]),
            ("Deleted Items", vec![hc()]),
            ("Sent", vec![hc()]),
            ("[Gmail]", vec![NameAttribute::Extension("\\HasChildren".into()), NameAttribute::NoSelect]),
            ("[Gmail]/All Mail", vec![hc(), NameAttribute::All]),
            ("[Gmail]/Bin", vec![hc(), NameAttribute::Trash]),
            ("[Gmail]/Sent Mail", vec![hc(), NameAttribute::Sent]),
            ("[Gmail]/Starred", vec![hc(), NameAttribute::Flagged]),
        ];
        let listed = entries
            .iter()
            .filter_map(|(name, attributes)| mailbox_from_list_parts(&account, name, Some("/"), attributes))
            .collect();
        let folders = settled_mailboxes(listed);
        let role_of = |path: &str| folders.iter().find(|f| f.id == MailboxId::new(&account, path)).unwrap().role;
        assert_eq!(role_of("INBOX"), MailboxRole::Inbox);
        assert_eq!(role_of("Deleted Items"), MailboxRole::Custom);
        assert_eq!(role_of("Sent"), MailboxRole::Custom);
        assert_eq!(role_of("[Gmail]/All Mail"), MailboxRole::Archive);
        assert_eq!(role_of("[Gmail]/Bin"), MailboxRole::Trash);
        assert_eq!(role_of("[Gmail]/Sent Mail"), MailboxRole::Sent);
        assert_eq!(role_of("[Gmail]/Starred"), MailboxRole::Custom);
        for role in [MailboxRole::Sent, MailboxRole::Trash] {
            assert_eq!(folders.iter().filter(|f| f.role == role).count(), 1, "{role:?}");
        }
    }

    #[test]
    fn tagged_select_rejections_are_recoverable_but_connection_failures_are_not() {
        assert!(is_recoverable_select_error(&async_imap::error::Error::No("[NONEXISTENT] Unknown Mailbox: [Gmail]".into())));
        assert!(is_recoverable_select_error(&async_imap::error::Error::Bad("bad command".into())));
        assert!(!is_recoverable_select_error(&async_imap::error::Error::ConnectionLost));
        assert!(!is_recoverable_select_error(&async_imap::error::Error::Io(std::io::Error::other("broken pipe"))));
    }

    #[test]
    fn mailbox_from_list_parts_decodes_a_modified_utf7_display_name() {
        let account = AccountId("acc".into());
        let (m, _) = mailbox_from_list_parts(&account, "Projects/Caf&AOk-", Some("/"), &[]).unwrap();
        assert_eq!(m.id, MailboxId::new(&account, "Projects/Caf&AOk-"), "the id keeps the wire path");
        assert_eq!(m.name, "Café");
    }

    fn folder_tree(account: &AccountId) -> Vec<Mailbox> {
        vec![
            mailbox(account, "INBOX", MailboxRole::Inbox, 0),
            mailbox(account, "Trash", MailboxRole::Trash, 0),
            mailbox(account, "Trash/Old", MailboxRole::Custom, 0),
            mailbox(account, "Work", MailboxRole::Custom, 0),
            mailbox(account, "Work/2026", MailboxRole::Custom, 0),
            mailbox(account, "Work/2026/Q1", MailboxRole::Custom, 0),
            mailbox(account, "Old", MailboxRole::Custom, 0),
        ]
    }

    #[test]
    fn folder_changes_are_planned_from_the_folder_list() {
        let account = AccountId("acc".into());
        let folders = folder_tree(&account);
        let id = |path: &str| MailboxId::new(&account, path);
        let rename = |from: &str, to: &str, to_trash: bool| {
            Ok(Some(FolderChange::Rename {
                from: id(from),
                from_path: from.to_string(),
                to_path: to.to_string(),
                delimiter: '/',
                to_trash,
            }))
        };

        let command = AccountCommand::RenameMailbox {
            mailbox: id("Work/2026"),
            new_name: " Café ".into(),
        };
        assert_eq!(plan_folder_change(&command, &account, &folders), rename("Work/2026", "Work/Caf&AOk-", false));
        let command = AccountCommand::RenameMailbox {
            mailbox: id("Work"),
            new_name: "Work".into(),
        };
        assert_eq!(plan_folder_change(&command, &account, &folders), Ok(None), "renaming to the same name is a no-op");
        let command = AccountCommand::RenameMailbox {
            mailbox: id("Work"),
            new_name: "a/b".into(),
        };
        assert!(plan_folder_change(&command, &account, &folders).is_err(), "the delimiter is refused");

        let command = AccountCommand::MoveMailbox {
            mailbox: id("Work/2026"),
            new_parent: None,
        };
        assert_eq!(plan_folder_change(&command, &account, &folders), rename("Work/2026", "2026", false));
        let command = AccountCommand::MoveMailbox {
            mailbox: id("Old"),
            new_parent: Some(id("Work")),
        };
        assert_eq!(plan_folder_change(&command, &account, &folders), rename("Old", "Work/Old", false));
        let command = AccountCommand::MoveMailbox {
            mailbox: id("Work"),
            new_parent: Some(id("Work/2026")),
        };
        assert!(plan_folder_change(&command, &account, &folders).is_err(), "a folder can't move into its own subtree");

        let command = AccountCommand::DeleteMailbox { mailbox: id("Old") };
        assert_eq!(plan_folder_change(&command, &account, &folders), rename("Old", "Trash/Old (2)", true), "Trash/Old is taken");
        let command = AccountCommand::DeleteMailbox { mailbox: id("Trash/Old") };
        assert_eq!(
            plan_folder_change(&command, &account, &folders),
            Ok(Some(FolderChange::Delete {
                root: id("Trash/Old"),
                paths_deepest_first: vec!["Trash/Old".into()],
                delimiter: '/',
            })),
            "a folder already in Trash is deleted for good"
        );

        for special in ["INBOX", "Trash"] {
            let command = AccountCommand::DeleteMailbox { mailbox: id(special) };
            assert!(plan_folder_change(&command, &account, &folders).is_err(), "{special} is locked");
        }
    }

    #[test]
    fn a_permanent_delete_removes_subfolders_first() {
        let account = AccountId("acc".into());
        let folders: Vec<Mailbox> = folder_tree(&account).into_iter().filter(|m| m.role != MailboxRole::Trash).collect();
        let command = AccountCommand::DeleteMailbox {
            mailbox: MailboxId::new(&account, "Work"),
        };
        let Ok(Some(FolderChange::Delete { paths_deepest_first, .. })) = plan_folder_change(&command, &account, &folders) else {
            panic!("an account with no Trash deletes permanently");
        };
        assert_eq!(paths_deepest_first, vec!["Work/2026/Q1".to_string(), "Work/2026".into(), "Work".into()]);
    }

    #[test]
    fn create_plans_validate_the_name_and_parent() {
        let account = AccountId("acc".into());
        let mut folders = folder_tree(&account);
        let id = |path: &str| MailboxId::new(&account, path);
        assert_eq!(plan_create_mailbox(Some(&id("Work")), "Reports", &account, &folders), Ok("Work/Reports".into()));
        assert_eq!(plan_create_mailbox(None, "Café", &account, &folders), Ok("Caf&AOk-".into()));
        assert!(plan_create_mailbox(Some(&id("Work")), "2026", &account, &folders).is_err(), "duplicate sibling");
        assert!(plan_create_mailbox(Some(&id("Work")), "  ", &account, &folders).is_err(), "empty name");
        assert!(plan_create_mailbox(Some(&id("Work")), "a/b", &account, &folders).is_err(), "delimiter in the name");
        folders.iter_mut().find(|m| m.id == id("Old")).unwrap().flags.push("NoInferiors".into());
        assert!(plan_create_mailbox(Some(&id("Old")), "Child", &account, &folders).is_err(), "\\Noinferiors parent");
    }

    #[test]
    fn prefetch_drains_back_to_back_only_within_a_slice_and_while_work_is_left() {
        let account = AccountId("acct".to_string());
        let start = std::time::Instant::now();
        let mut drain_started = None;

        assert!(!prefetch_drain_due(None, &mut drain_started, start), "no pass, nothing to drain");
        let done = PrefetchState::new(Vec::new());
        assert!(!prefetch_drain_due(Some(&done), &mut drain_started, start), "a finished pass idles");
        assert_eq!(drain_started, None, "a pass with nothing left never starts a slice");

        let pass = PrefetchState::new(vec![MailboxId::new(&account, "Abode")]);
        assert!(prefetch_drain_due(Some(&pass), &mut drain_started, start), "work left: skip IDLE");
        assert_eq!(drain_started, Some(start), "the first tick starts the slice");
        assert!(prefetch_drain_due(Some(&pass), &mut drain_started, start + PREFETCH_DRAIN_SLICE - Duration::from_millis(1)));
        assert!(
            !prefetch_drain_due(Some(&pass), &mut drain_started, start + PREFETCH_DRAIN_SLICE),
            "an expired slice goes back to IDLE on the open folder"
        );

        // Entering IDLE clears the slice, so the next tick starts a new one.
        drain_started = None;
        let later = start + PREFETCH_DRAIN_SLICE * 2;
        assert!(prefetch_drain_due(Some(&pass), &mut drain_started, later));
        assert_eq!(drain_started, Some(later));
    }

    #[test]
    fn prefetch_forgets_a_renamed_subtree_and_reports_the_in_flight_folder() {
        let account = AccountId("acc".into());
        let id = |path: &str| MailboxId::new(&account, path);
        let mut pf = PrefetchState::new(vec![id("A"), id("Work"), id("Work/2026"), id("Work2"), id("B")]);
        pf.advance();
        pf.current_folder_name = "Work".into();
        assert_eq!(pf.forget_tree(&id("Work"), '/'), Some(id("Work")), "Work had announced PrefetchStarted");
        assert_eq!(pf.mailboxes, vec![id("A"), id("Work2"), id("B")], "a shared-prefix sibling stays");
        assert_eq!(pf.mailboxes[pf.current], id("Work2"), "the pass carries on with the next folder");
        assert!(pf.current_folder_name.is_empty());
        assert_eq!(pf.forget_tree(&id("A"), '/'), None, "an already-finished folder has nothing to announce");
        assert_eq!(pf.mailboxes[pf.current], id("Work2"));
    }

    #[test]
    fn idle_probe_delay_doubles_then_settles_into_a_long_cooldown() {
        assert_eq!(next_idle_probe_delay(0), Duration::from_secs(1));
        assert_eq!(next_idle_probe_delay(1), Duration::from_secs(2));
        assert_eq!(next_idle_probe_delay(2), Duration::from_secs(4));
        assert_eq!(next_idle_probe_delay(3), Duration::from_secs(8));
        assert_eq!(next_idle_probe_delay(4), Duration::from_secs(16));
        // From here on it stops doubling and settles into the cooldown floor
        // rather than retrying forever at a short interval - this is what
        // stands in for "fall back to single-connection behavior" once a
        // second connection just isn't going to work.
        assert_eq!(next_idle_probe_delay(5), Duration::from_secs(30 * 60));
        assert_eq!(next_idle_probe_delay(6), Duration::from_secs(30 * 60));
        assert_eq!(next_idle_probe_delay(1000), Duration::from_secs(30 * 60));
    }

    #[test]
    fn idle_push_resyncs_the_open_mailbox_and_marks_others_dirty() {
        let account = AccountId("acc".into());
        let inbox = MailboxId::new(&account, "INBOX");
        let work = MailboxId::new(&account, "Work");
        assert_eq!(idle_push_outcome(&inbox, &inbox), PushOutcome::ResyncNow);
        assert_eq!(idle_push_outcome(&work, &inbox), PushOutcome::MarkDirty);
    }

    #[test]
    fn mailbox_membership_responses_count_as_a_change() {
        use async_imap::types::UnsolicitedResponse as U;
        assert!(is_mailbox_change(&U::Exists(12)));
        assert!(is_mailbox_change(&U::Expunge(3)));
        assert!(is_mailbox_change(&U::Recent(1)));
        // A STATUS names some mailbox, not necessarily the selected one.
        assert!(!is_mailbox_change(&U::Status {
            mailbox: "INBOX".into(),
            attributes: vec![StatusAttribute::Messages(12)],
        }));
        assert!(is_change_response(&Response::Vanished {
            earlier: false,
            uids: vec![4..=6],
        }));
        assert!(!is_change_response(&Response::Fetch(1, Vec::new())));
        assert!(!is_change_response(&Response::Expunge(1)), "a bare EXPUNGE arrives as its own variant, never via Other");
    }

    #[test]
    fn take_mailbox_change_drains_the_channel_and_reports_any_change() {
        use async_imap::types::UnsolicitedResponse as U;
        let (tx, rx) = async_channel::bounded(10);
        assert!(!take_mailbox_change(&rx), "nothing queued, nothing changed");

        tx.try_send(U::Status {
            mailbox: "Work".into(),
            attributes: vec![StatusAttribute::Unseen(2)],
        })
        .unwrap();
        assert!(!take_mailbox_change(&rx), "a STATUS alone isn't a change to the selected mailbox");
        assert!(rx.is_empty(), "drained even when nothing counted");

        tx.try_send(U::Status {
            mailbox: "Work".into(),
            attributes: vec![StatusAttribute::Unseen(2)],
        })
        .unwrap();
        tx.try_send(U::Exists(7)).unwrap();
        tx.try_send(U::Recent(1)).unwrap();
        assert!(take_mailbox_change(&rx));
        assert!(rx.is_empty(), "the whole channel is drained, not just up to the first change");
        assert!(!take_mailbox_change(&rx), "a change is reported once, then consumed");
    }

    #[test]
    fn no_work_pending_is_false_if_any_channel_holds_something() {
        let account = AccountId("acc".into());
        let mailbox_id = MailboxId::new(&account, "INBOX");

        // All empty: background work may proceed.
        let (commands_tx, commands_rx) = async_channel::unbounded::<AccountCommand>();
        let (interactive_tx, interactive_rx) = async_channel::unbounded::<AccountCommand>();
        let (idle_tx, idle_rx) = async_channel::unbounded::<MailboxId>();
        assert!(no_work_pending(&commands_rx, &interactive_rx, &idle_rx));

        // A queued background command blocks it.
        commands_tx.try_send(AccountCommand::Refresh).unwrap();
        assert!(!no_work_pending(&commands_rx, &interactive_rx, &idle_rx));
        commands_rx.try_recv().unwrap();

        // A queued interactive command blocks it.
        interactive_tx.try_send(AccountCommand::Refresh).unwrap();
        assert!(!no_work_pending(&commands_rx, &interactive_rx, &idle_rx));
        interactive_rx.try_recv().unwrap();

        // A pending IDLE-connection push blocks it too - this is the whole
        // point of the change: prefetch must yield to a real server-observed
        // update just as readily as to a queued command.
        idle_tx.try_send(mailbox_id).unwrap();
        assert!(!no_work_pending(&commands_rx, &interactive_rx, &idle_rx));
        idle_rx.try_recv().unwrap();

        assert!(no_work_pending(&commands_rx, &interactive_rx, &idle_rx));
    }

    #[test]
    fn outbox_retry_delay_backs_off_and_caps_at_an_hour() {
        assert_eq!(outbox_retry_delay(1).num_seconds(), 60);
        assert_eq!(outbox_retry_delay(2).num_seconds(), 120);
        assert_eq!(outbox_retry_delay(3).num_seconds(), 240);
        // 2^6 * 60 = 3840s, clamped to an hour.
        assert_eq!(outbox_retry_delay(7).num_seconds(), 3600);
        assert_eq!(outbox_retry_delay(100).num_seconds(), 3600);
    }

    #[test]
    fn cap_slice_for_outbox_only_shortens_for_a_soon_due_send() {
        let now = chrono::Utc::now();
        let base = Duration::from_secs(300);
        assert_eq!(cap_slice_for_outbox(base, None, now), base);
        assert_eq!(cap_slice_for_outbox(base, Some(now + chrono::Duration::seconds(5)), now), Duration::from_secs(5));
        // A due-in-the-past time floors to a second rather than busy-looping.
        assert_eq!(cap_slice_for_outbox(base, Some(now - chrono::Duration::seconds(5)), now), Duration::from_secs(1));
        // A far-future due never widens the slice.
        assert_eq!(
            cap_slice_for_outbox(Duration::from_secs(2), Some(now + chrono::Duration::hours(1)), now),
            Duration::from_secs(2)
        );
    }
}
