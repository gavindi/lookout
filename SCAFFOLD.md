# Lookout — Architectural Scaffold

This document describes how Lookout is put together: the crate boundaries, the actor/event
architecture that talks to IMAP and CalDAV/CardDAV servers, the GTK4/libadwaita UI layer built on
top of it, and the important data structures and pipelines that connect them. It's a map for
navigating the codebase, not a tutorial — read it alongside the source, not instead of it.

Line numbers cited below are accurate as of the time of writing but will drift as the code
changes; treat them as a starting point for `grep`, not a guarantee.

## 1. What Lookout is

A native GNOME mail client written in Rust (GTK4 + libadwaita + WebKitGTK), positioned as a
reimplementation of Outlook's desktop experience: Mail (IMAP/SMTP, with an optional Microsoft
Graph transport), Calendar (CalDAV and Microsoft Graph), People (CardDAV and Microsoft Graph),
Tasks (CalDAV VTODO, Google Tasks and Microsoft To Do), and a local-data AI assistant ("Lookout"
tab). Accounts are sourced from **GNOME Online Accounts** (GOA) wherever possible — Lookout holds
no credentials of its own for GOA accounts, only fetching short-lived tokens/passwords from GOA
over D-Bus on each (re)connect. Manually-configured ("other") IMAP/SMTP accounts are supported
alongside GOA ones, with secrets held in the GNOME keyring. Desktop address books come from
Evolution Data Server through the separate `lookout-eds` client.

## 2. Workspace layout and crate dependency graph

```
source/crates/
├── core/         lookout-core   — pure domain types, zero I/O
├── goa/          lookout-goa    — GNOME Online Accounts discovery (zbus/D-Bus)
├── eds/          lookout-eds    — Evolution Data Server client (zbus/D-Bus; EDS_TODO.md) — desktop address books in directory lookups
├── mail/         lookout-mail   — IMAP/SMTP account-session actor + SQLite cache
├── dav/          lookout-dav    — CalDAV/CardDAV client + iCalendar/RRULE + SQLite caches
├── graph/        lookout-graph  — Microsoft Graph client and calendar/contacts/To Do/mail backends (paging, delta, throttling)
├── imap-proto/   vendored fork of `imap-proto` (one upstream fix, patched via [patch.crates-io])
├── async-imap/   vendored fork of `async-imap` (in-place compress upgrade, buffer perf fix)
└── app/          lookout-app    — the `lookout` binary: GTK4/libadwaita UI
```

Dependency direction is strictly one-way and fan-out from `core`:

```
lookout-core  (no I/O deps at all — tokio-free, zbus-free, gtk-free)
   ↑       ↑          ↑             ↑
   |       |          |             └── lookout-dav   (reqwest, quick-xml, icalendar, rrule, rusqlite)
   |       |          └── lookout-mail                (async-imap[patched], lettre, mail-parser, rusqlite)
   |       └── lookout-goa                            (zbus/D-Bus)
   └── lookout-eds                                    (zbus/D-Bus)

lookout-graph  (reqwest)
   ↑ lookout-core
   ↑ lookout-mail       (shares the mail cache/outbox and its command/event types)

lookout-app (gtk4, libadwaita, webkit6, zbus, ksni, secret-service)
   ↑ lookout-core, lookout-goa, lookout-eds, lookout-mail, lookout-dav, lookout-graph
```

Both `lookout-mail` and `lookout-dav` are explicitly documented as having **no dependency on
`lookout-goa`/`zbus`** — each takes credentials through a small trait (`CredentialProvider` /
`CalendarCredentialProvider`) instead, so both crates are unit-testable (and, for `lookout-mail`,
integration-testable against a real IMAP server via `tests/imap_integration.rs`) without any
GNOME/D-Bus session present. `lookout-graph` follows the same seam: its `TokenProvider` trait is
implemented in `lookout-app` against `microsoft_oauth.rs` (`TokenAudience::Graph`), keeping the
Graph transport free of OAuth/keyring/browser code. It sits above `lookout-mail` because the
Graph mail transport reuses that crate's cache, outbox, command/event protocol and MIME builders;
there is no cycle, since `lookout-mail` never depends on `lookout-graph`. `lookout-eds` is the
pure `zbus` client for the desktop's Evolution Data Server, used by the app's directory and
desktop-address-book code. `lookout-app` is the only crate that touches GOA, GTK, or D-Bus tray
integration — it is the composition root.

**The mail and calendar engines mirror each other by design.** `lookout-dav`'s own crate doc
comment calls itself a client "mirroring `lookout-mail`'s IMAP session actor," and this mirroring
shows up everywhere: both expose a `Command`/`Event` channel-pair actor per account, both cache
disposable, server-re-fetchable data in a per-account SQLite file under `$XDG_CACHE_HOME`, both
treat their cache as a non-authoritative fast-paint hint (not source of truth), and both take
credentials through a trait rather than a concrete GOA dependency.

## 3. Domain model — `lookout-core`

Zero I/O dependencies by design (`lib.rs:1-4`) so it can be exercised with plain `cargo test` and
reused by any future front end. The crate is a set of small domain modules, all re-exported flat
from `lib.rs`: `ids`, `email`, `mailbox`, `thread`, `calendar`, `calendar_protocol`, `vcard`,
`trust`, `identity`, `signature`, `template`, `text`, `rules`, `quick_step`, `contact_merge`,
`freebusy`, `automatic_replies`, `holidays`, `tzmap`, and `interop/` (Outlook wire mappings,
categories, flags, follow-up, junk, snooze, TNEF, mentions and online-meeting detection).

### 3.1 Opaque identifiers (`ids.rs`)

Neither IMAP nor CalDAV expose durable opaque object ids, so Lookout manufactures its own
composite string keys:

| Type | Shape | Notes |
|---|---|---|
| `AccountId(String)` | GOA D-Bus object path, `other:<uuid>`, or `shared:<mailbox>` | |
| `Uid(u32)` | IMAP UID | Unique only within `(MailboxId, UidValidity)` |
| `UidValidity(u32)` | IMAP UIDVALIDITY | A change invalidates every cached UID for that mailbox |
| `MailboxId(String)` | `"{account_id}:{folder_path}"` | Synthesized — IMAP has no folder id |
| `CalendarId(String)` | `"{account_id}:{calendar_href}"` | Same synthesis pattern for CalDAV |
| `EventUid(String)` | iCalendar `UID` | Unique only within a `CalendarId` |
| `TaskUid(String)` | VTODO `UID` | Same scoping as `EventUid` |

On the optional Graph mail transport (MAIL_GRAPH_OVERVIEW.md item 5.7, the session actor is wired behind a per-account opt-in since item 5.7.6) the
same types carry Graph identities (`lookout_graph::mail::identity`):

| Type | Graph shape | Notes |
|---|---|---|
| `MailboxId` | `"{account_id}:{graph folder id}"` | Parsed back only by stripping the known account prefix (`graph_folder_id`, `mailbox_name::mailbox_path`), never by splitting on `:` — `other:` and `shared:` account ids contain one |
| `Uid` | Synthetic, from the cache's `graph_uids` map (Graph immutable id → u32) | Unique per **account**, so a moved message keeps its Uid; a copy gets a new one. Starts at 1, never reused |
| `UidValidity` | One random nonzero value per account (`graph_uid_space`) | Changes only when the map is lost; an expired Graph delta cursor keeps it |
| `BodyPart::part_number` | The Graph attachment id in base64url form (`graph_part_number`) | Filename-safe for the attachment flat files; `attachment_id_from_part` reverses it |

### 3.2 Mail types (`email.rs`, `mailbox.rs`)

- **`EmailSummary`** — the list-row "weight" projection: cheap to fetch (`ENVELOPE` + `FLAGS` +
  `RFC822.SIZE` + `BODYSTRUCTURE`, no body) and cheap to cache. Carries `uid`, `mailbox`,
  `message_id`/`in_reply_to`/`references` (threading inputs), `thread_key: ThreadKey` (precomputed
  at sync time), `subject`, `from`/`to`/`cc`, `date`, `flags: BTreeSet<SystemFlagBit>`,
  `keywords: BTreeSet<String>`, `size`, `has_attachment`, `has_calendar`, `preview: Option<String>`,
  `mentions`, `importance`, `sensitivity`, `inference_classification` (Focused/Other),
  `list_id`, and `structure: Option<Vec<BodyPart>>` (the BODYSTRUCTURE walk, reused later to drive a
  partial-fetch body request). `Serialize`/`Deserialize` — this is the JSON payload stored in the
  cache's `messages` table. The follow-up flag is derived from `keywords` (`follow_up()`), not
  stored as a separate field.
- **`EmailBody`** — the fetched-on-open renderable body: `text_body`/`html_body`, `calendar_ics`
  (iMIP payload), `parts: Vec<BodyPart>` (attachment/inline-image metadata only — text parts are
  already merged into `text_body`/`html_body`), `headers`, `auth_results`. Also JSON-serialized,
  as the `bodies` table's BLOB payload.
- **`BodyPart`** — one MIME leaf: `part_number` (IMAP section path, e.g. `"1.2"`; the Graph
  attachment id in base64url on the Graph transport), `content_type`, `charset`,
  `transfer_encoding`, `filename`, `cid` (for `cid:` resolution), `size`, `is_attachment`.
- **`SystemFlagBit`** — `Seen | Answered | Flagged | Deleted | Draft` (RFC 3501 §2.3.2), excluding
  `\Recent` deliberately (session-scoped, not cacheable).
- **Categories** are implemented as IMAP custom keywords: `$Lookout-tag-<key>`
  (`TAG_KEYWORD_PREFIX`), following the `$`-prefix convention other clients use for custom
  keywords. `tag_keyword`/`tag_key_from_keyword`/`sanitize_tag_key` round-trip between the two.
- **`Mailbox`** — `id`, `account_id`, `name`, `parent: Option<MailboxId>`, `delimiter`,
  `role: MailboxRole`, `uidvalidity`, `uidnext`, `highest_modseq: Option<u64>` (CONDSTORE/QRESYNC
  only), `total`/`unread`, `flags`, `subscribed`. `MailboxRole` (`Inbox|Sent|Drafts|Trash|Junk|
  Archive|Custom`) is resolved from IMAP SPECIAL-USE (RFC 6154) with a name-guessing fallback for
  servers that don't advertise it.
- **`ComposedMessage`** lives in `lookout-mail::send`, not here: the composer's outbound envelope,
  body, attachments, identity, importance/sensitivity, receipt request, `In-Reply-To`/`References`
  and iMIP calendar part. The core crate only supplies the pieces that are shared with parsing and
  display.
- Auth-results types (`SpfResult`/`DkimResult`/`DmarcResult`/`AuthenticationResults`), read-receipt
  parsing (`parse_disposition_notification_to`, RFC 8098), List-Unsubscribe parsing
  (`ListUnsubscribe`, RFC 2369/8058), and iMIP method/invitation parsing (`ImipMethod`,
  `ImipInvitation`, RFC 5546) round out this module.

### 3.3 Calendar types (`calendar.rs`)

- **`CalendarEvent`** — a VEVENT *master* (not an expansion): `uid`, `calendar_id`,
  `summary`/`description`/`location`, `start`/`end`, `all_day`, `time_zone`, `rrule: Option<String>`
  (kept *raw* — RRULE parsing lives in `lookout-dav`, not here), `recurrence_id`/`recurrence_range`
  (override semantics), `exdates`/`rdates`, `href`/`etag` (write targets — `etag` becomes an
  `If-Match` precondition), `sequence`, `attendees`, `organizer`, `schedule_agent`, `categories`,
  `sensitivity`, `show_as` (the five-state CDO busy status, with the old `transparency` JSON name
  as an alias), `status`, `reminder_minutes_before`, `conference_url`, `attachments` and
  `is_online_meeting` (Graph `isOnlineMeeting` for Teams-link creation).
- **`EventOccurrence`** — the thinner, renderable expansion of one RRULE instance (or a
  non-recurring event as-is), carrying `master_start`/`master_end`/`master_href`/`master_etag` so
  the editor can open the true series master without a re-lookup. It also carries the master's
  `rrule`, `recurrence_id`, `exdates`, `sequence`, attendee/scheduling fields and attachments, so
  an edit from any occurrence can preserve or update the series correctly.
- **`CalendarTask`** — the VTODO mirror of `CalendarEvent`, including `due`/`start`,
  `rrule: Option<String>` (raw, expanded by `lookout-dav` for roll-forward), `created`,
  `completed`, `status`, `priority`, `percent_complete`, `reminder_minutes_before`, `categories`
  and `href`/`etag`.
- **`CalendarInfo`** — per-collection metadata: `display_name`, `color`, `href`, `supports_tasks`
  (VTODO in `supported-calendar-component-set`) and `owner` (Graph shared/delegated calendar).
- **`EventAttachment`** — one RFC 5545 `ATTACH`: display name, MIME type, size, URI, RFC 8607
  `MANAGED-ID`, and/or base64 inline contents (`MAX_INLINE_EVENT_ATTACHMENT_BYTES` = 10 MiB).
- **`WebcalSubscription`** — a fetch-only feed: `{ id, display_name, url }`, surfaced as a
  synthetic `CalendarId("webcal:<id>")`.
- **`Attendee`/`AttendeeRole`/`AttendeeStatus`**, `EventSensitivity`, `BusyStatus`, `EventStatus`,
  `ScheduleAgent`, `TaskStatus`, `TaskPriority` and `RecurrenceRange` model the iCalendar/iTIP
  values the DAV and Graph backends round-trip.

### 3.4 Threading algorithm (`thread.rs`)

`compute_thread_keys` builds a **union-find (disjoint-set)** over normalized Message-IDs —
deliberately not a full JWZ container tree, since the UI only needs a flat grouping key, not a
reply hierarchy:

1. For each message, build its ancestor chain from `References` (oldest-first), falling back to a
   single-element `In-Reply-To` chain.
2. Union every adjacent pair in the chain, then union the chain's last id with the message's own
   Message-ID.
3. Within each connected component, pick the canonical `ThreadKey`: the id that's referenced by
   another message but has no ancestor chain of its own (the "true root"); if that root isn't in
   the fetched set (it lives in another mailbox), fall back to the earliest-dated message in the
   component — keeping the key stable across re-fetches.
4. A message with no Message-ID at all falls back to `"subject:<normalized>"` (stripping recursive
   `Re:`/`Fwd:`/`Fw:` prefixes).

`ThreadKey` is computed once at sync time and persisted on `EmailSummary`; `message_list.rs` in
the app crate does the *grouping* (not the key computation) when threaded view is on.

### 3.5 Trust model (`trust.rs`)

Decides reading-pane *display* behavior (a banner), not a security boundary — WebKit's own
`decide-policy` handler is the actual blocker. `TrustLevel::Images` (default) allows only
`image/*`; `TrustLevel::AllContent` also allows stylesheets/fonts/media (link-click/iframe vetoes
and JS-disable still apply regardless). `sender_matches_trust_entry` supports exact
(`name@example.com`) and whole-domain (`@example.com`) entries. `html_remote_content_scan` scans
decoded HTML for `http(s)://` refs behind a subresource marker (`src=`, `srcset=`, CSS `url()`,
`@import`, `poster=`, `<link href>`), classifying by extension into images vs. other — plain
`<a href>` navigation is excluded, and `cid:`/`data:`/relative URLs never match by construction.
Context collection walks backward from each URL up to 48 *bytes* looking for a structural break
(`>`/`{`/`;`); since that bound is byte- not char-based, `context_start` is snapped forward to the
next `is_char_boundary` afterward so a multi-byte character (e.g. an en dash) straddling the
48-byte cutoff can't produce a non-UTF-8-boundary slice and panic.

### 3.6 Contacts (`vcard.rs`)

A hand-rolled RFC 6350/2426 vCard parser/serializer accepting both vCard 3.0 (Google's CardDAV
export) and 4.0. `VCard::parse_all` isolates one card's parse failure from the rest of a
multi-card `.vcf` document. `Birthday { date, omit_year }` distinguishes a recurring yearless
birthday (`BDAY:--MMDD` or Apple's `X-APPLE-OMIT-YEAR`) from a one-time date.

### 3.7 Identities, signatures and templates (`identity.rs`, `signature.rs`, `template.rs`)

`Identity` is purely local SMTP `MAIL FROM` sending-identity config (name, email, reply-to, bcc,
text/HTML signature) — no server-stored counterpart, unlike e.g. JMAP identities. `Signature` and
`MailTemplate` are user-authored rich-text snippets, stored globally (not pinned to one account)
in `AppConfig`; the composer inserts them as HTML or plain text.

### 3.8 Rules, automation and Outlook interop (`rules.rs`, `quick_step.rs`, `interop/`)

- **`Rule`/`RuleCondition`/`RuleAction`/`RuleBackend`** — the single rule model executed by the
  client engine, Sieve and Graph backends. `QuickStep` reuses the same action list as a named,
  manually-run chain. Keeping both in `lookout-core` means the UI and every backend share one
  serialization and matching vocabulary.
- **`AutomaticReplies`**, **`FreeBusyInterval`/`AttendeeAvailability`**, **`HolidayCountry`** and
  the `contact_merge` model are pure data/transform types used by the app and the DAV/Graph
  backends.
- **`interop/`** is the single home for Microsoft wire strings and mappings: importance and
  sensitivity headers, `X-MICROSOFT-CDO-*` busy status, category colour presets (`preset0`–`24`),
  follow-up-flag keywords, `$Junk`/`$NotJunk`, snooze keywords, TNEF/RTF decoding, `@mentions`
  detection, online-meeting URL detection, Focused-Inbox classification and RFC 3461/3464
  delivery receipts (`dsn.rs`: the `NOTIFY` request value and the report parser). Feature code
  calls these helpers rather than hard-coding Outlook-specific values.

### Serde convention

Nearly every domain type derives `Serialize`/`Deserialize`. `EmailSummary` and `EmailBody` are the
two types actually persisted as JSON in `lookout-mail`'s cache; `CalendarEvent`,
`EventOccurrence` and `CalendarTask` are persisted as JSON in the DAV caches. Their many
`#[serde(default)]` fields and aliases exist specifically so old cached JSON rows keep
deserializing as the schema grows. `TrustLevel` is the notable exception — encoded manually as
`i64` rather than through serde.

## 4. Mail engine — `lookout-mail`

Crate doc: "IMAP/SMTP account-session actor and local cache." One
`session::run_account_session` future runs per connected account, driven by `AccountCommand`s and
emitting `AccountEvent`s over `async_channel`.

### 4.1 The `AccountCommand` / `AccountEvent` protocol

This channel pair is the seam between the mail engine and the UI — the app crate never touches
IMAP directly, only sends commands and reacts to events.

**`AccountCommand`** (`session.rs`) — the enum is the authoritative list; its groups are:
- sync and reads: `SyncMailbox`, `Refresh`, `Reconnect`, `FetchBody`, `FetchAttachment`,
  `FetchRawMessage`, `PrefetchBodies`, `SearchMailbox`;
- outgoing mail and drafts: `SendMessage`, `CancelOutbox`, `RescheduleOutbox`, `SaveDraft`,
  `DeleteDraft`;
- message state: `StoreFlags`/`StoreFlagsMany`, `StoreKeywords`/`StoreKeywordsMany`, `SetJunk`,
  `SetFollowUp`, `SetImportance`, `SetFocused`, `ApplyRemoteMailProperties`,
  `ApplyInferenceOverrides`, `ClearInferenceOverride`, `ConfigureLocalFocus`;
- moves, copies and mailbox management: `MoveMessage`/`MoveMessages`/`MoveMessagesTo`,
  `RevertMove`, `CopyMessagesTo`, `RevertCopy`, `EmptyMailbox`, `MarkMailboxRead`,
  `CreateMailbox`, `RenameMailbox`, `MoveMailbox`, `DeleteMailbox`;
- snooze: `SnoozeMessage`/`SnoozeMessages`, `UnsnoozeMessages`, `WakeSnoozed`;
- server automation: `PutSieveScript`, `FetchSieveCapabilities`;
- lifecycle: `SetPrefetchPolicy`, `Shutdown`.

Two command channels feed one actor: a background one and an `interactive_commands` one — the
latter carries everything the user just did and is waiting on (fetches, folder switches, moves,
deletes, flag changes, folder edits, snooze) and is drained *first* on every wake.
`AccountHandle::cmd_tx` is a `CommandSender` that picks the channel by
`AccountCommand::is_user_action`. Sending, drafts and searches stay on the background channel. A
running `sync_mailbox` works in small requests and stops between them when a user action is
waiting, then resumes once the queues are empty; a request already sent can't be recalled.

**`AccountEvent`** — the enum is likewise authoritative; its groups are:
- connection, folders and message snapshots: `ConnectionStateChanged`, `FoldersUpdated`,
  `MessagesUpdated`, `MailboxSyncStarted`, `MailboxExpunged`, `NewMessages`, `NewMailArrived`,
  `PreviewsFetched`;
- background work: `PrefetchStarted`/`PrefetchFinished`;
- fetch answers: `BodyFetched`, `PartFetched`/`PartFetchFailed`,
  `RawMessageFetched`/`RawMessageFetchFailed`;
- outbox: `OutboxQueued`/`OutboxSent`/`OutboxFailed`, `OutboxCancelled`/`OutboxCancelFailed`,
  `OutboxContents` (§4.6);
- mutations and their failures: `MoveFailed`, `StoreFlagsFailed`, `DraftSaved`, `MessageMoved`,
  `MessageSnoozed`, `FollowUpFailed`, `FollowUpSet`, `CategoriesChanged`, `ImportanceSet`,
  `FocusedSet`, `FlaggedMessages`;
- mailbox management: `MailboxCreated`, `MailboxRenamed`, `MailboxDeleted`;
- search and Sieve: `SearchResults`, `SieveAdvertised`, `SieveScriptUpdated`, `SieveFailed`,
  `SieveCapabilities`;
- `Error` for everything else.

### 4.2 The actor loop

- **`run_account_session`** — entry point: opens the cache, does a **fast first paint** from
  cached folders/INBOX messages *before connecting at all*, fires-and-forgets a one-time FTS
  backfill and cache maintenance (`Cache::run_maintenance`) onto the blocking pool (unawaited —
  must not delay login), then loops calling `connect_and_run` with **exponential backoff** (1s
  doubling to a 60s cap) on error. A command that arrives while disconnected is *carried* into the
  next connection attempt rather than dropped.
- **`connect_and_run`** (~1700 lines, the actor's core) — a plain `async fn` driven by
  `tokio::select!`, not a raw OS thread:
  1. Connect + login (TLS via `rustls`, `XOAUTH2` or password auth), then negotiate capabilities:
     `MOVE`, `LIST-STATUS`, `UIDPLUS`, `CONDSTORE`/`QRESYNC` (via `ENABLE`), `COMPRESS=DEFLATE`.
     Every capability is a soft downgrade on rejection, never fatal.
  2. Initial folder list + INBOX sync.
  3. **Main loop**: checks for an already-queued command *before* entering IDLE (avoids paying two
     round trips for work already in hand); otherwise enters IMAP IDLE with a timeout slice
     (25 min normally, or the prefetch policy's `batch_interval` — default 30s — when aggressive
     prefetch is on), racing the IDLE wait against both command channels **and a third,
     `Wake::IdlePush` channel** (§4.2.1) via `tokio::select!`. A server push (EXISTS/EXPUNGE/etc.)
     re-runs `sync_mailbox` on the current folder; a command dispatches through one large `match`
     over every `AccountCommand` variant, draining both command channels to empty before returning
     to IDLE so a burst of commands is serviced in one pass.
     A cooperative folder-count STATUS drain and the background body-prefetch batch (§4.3) run at
     the tail of each iteration, each yielding back to command-dispatch if anything is queued.

#### 4.2.1 The dedicated IDLE connection

Because IMAP is one-command-at-a-time per connection, the primary connection above timeshares
IDLE against prefetch and on-demand fetches — a prefetch `UID FETCH` already in flight can't be
aborted mid-stream (canceling a response mid-stream would corrupt protocol state), so a slow round
trip could delay how soon the session got back to IDLE and noticed new mail. Each account now also
runs a **second, lightweight IMAP connection** whose only job is SELECT + IDLE on whichever
mailbox the primary connection currently has open:

- **`run_idle_supervisor`** — an outer reconnect-with-backoff wrapper around
  `run_idle_connection`, spawned via `tokio::spawn` (not the primary's own future) both at session
  start and on every primary reconnect. Backoff is independent of the primary connection's.
- **`run_idle_connection`** — connects, logs in, and loops SELECT+IDLE, restarting IDLE whenever
  the primary tells it (over a `tokio::sync::watch`-style `mailbox_rx`) that the visible mailbox
  changed. On seeing a push, it sends `Wake::IdlePush(MailboxId)` back to the primary loop, which
  either resyncs the mailbox immediately (if it's the one currently open) or marks it dirty for
  next visit — the same routing an out-of-IDLE-view STATUS change already used.
- If the server doesn't advertise IDLE (checked once against the capability list read at primary
  login), or the second connection can't be established at all (a provider's simultaneous-
  connection cap), the supervisor logs once and backs off to an infrequent 30-minute probe rather
  than retrying forever — this is a pure accelerant, and the primary connection's own IDLE stays
  fully capable without it.
- `no_work_pending` (checked before every prefetch/STATUS round trip) reads all three channels —
  the two command channels plus `idle_notify` — so a push from the dedicated connection also makes
  the primary loop yield promptly instead of finishing an in-flight prefetch step first.

- **`sync_mailbox`** — the shared full/delta envelope sync (called at connect, on IDLE wake, on
  `Refresh`/`SyncMailbox`, and after mutations). Three phases:
  1. **Membership + flags** — skips its own SELECT if already on this folder. With CONDSTORE and a
     known `highest_modseq` baseline, does a `FETCH 1:* (UID FLAGS MODSEQ) (CHANGEDSINCE
     <baseline>)` delta (RFC 7162) instead of a full flag fetch; membership comes from `UID SEARCH
     ALL` or, with QRESYNC, from `VANISHED` reporting on `SELECT (QRESYNC ...)`.
  2. **New-arrival envelope fetch** — one `UID FETCH` for uncached UIDs only, chunked to a 40 KiB
     command-line budget. Emits `AccountEvent::NewMessages` for the newly-arrived unread subset
     (never on first sync).
  3. Thread-key recompute only when membership/Message-IDs actually changed — a steady-state delta
     wake skips the O(mailbox) union-find pass entirely.
  - **Inline body fetch**: up to 25 newest new messages (under a 2 MiB cap) get their bodies
    fetched right inside the sync, so a brand-new email is cache-warm the moment it's visible
    rather than waiting for the prefetch pass.
  - **Preview fill-in**: up to 50 missing snippets per sync, `BODY.PEEK[]<0,16384>` byte-prefix
    fetches, emitted as a narrow `PreviewsFetched` patch rather than a full `MessagesUpdated`.

### 4.3 Background body-prefetch

`PrefetchState` tracks `mailboxes` (processing order, INBOX excluded), a `current` index,
`pending_uids`, and structures learned during the envelope pass (so body fetches can request
text-parts-only). `PrefetchPolicy` (live-updatable via `SetPrefetchPolicy`) governs `aggressive`
(off = cooperative default), `batch_interval` (default 30s), `folder_limit` (default 200
newest/folder), `batch_size` (default 1 body/round-trip), `refresh_interval` (default 1h before a
finished pass restarts). Pacing is entirely cooperative: every phase checks whether a command is
queued before issuing an IMAP round trip and yields back to the main loop if so — one command in
flight is the worst-case delay a user action ever queues behind, since the connection is
one-command-at-a-time. A `Refresh` extends the current prefetch's mailbox list rather than
resetting it wholesale, so a large in-progress folder is never restarted from zero.

### 4.4 Message-body assembly pipeline

Two paths converge on the same `EmailBody`:

1. **Partial-fetch path** (normal — when `EmailSummary.structure` is known): one `UID FETCH` for
   `BODY.PEEK[HEADER]` plus `BODY.PEEK[<n>]` for each text/plain, text/html, and text/calendar
   leaf by IMAP section path; `body::assemble_body_from_parts` decodes each part (reusing
   `mail_parser` for charset/transfer-decoding) and applies `multipart/alternative` semantics to
   pick real vs. fallback text.
2. **Whole-message fallback** (no known structure, or the partial fetch yielded no text): a
   `BODY.PEEK[]` whole-message fetch, run through `mail_parser::MessageParser`, computing each
   attachment's IMAP-equivalent section path itself so a later on-demand attachment fetch can
   still target it correctly.

Either way, the result is persisted via `Cache::store_body`/`store_bodies`, which also
re-indexes the message in the FTS5 index with the full decoded text (upgrading from a
preview-only index row). Attachment bytes proper never flow through this pipeline — they're a
separate on-demand path (`FetchAttachment`) caching to a flat file.

### 4.5 Local cache — SQLite schema (`cache.rs`)

Per-account file at `$XDG_CACHE_HOME/lookout/mail/<sanitized-account-id>.sqlite3`, WAL mode,
`synchronous=NORMAL` (data is disposable/rebuildable from the server):

```sql
CREATE TABLE mailboxes (mailbox_id TEXT PRIMARY KEY, account_id TEXT NOT NULL, data TEXT NOT NULL);

CREATE TABLE messages (
    mailbox_id TEXT NOT NULL, uid INTEGER NOT NULL, uidvalidity INTEGER NOT NULL,
    data TEXT NOT NULL, partial INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (mailbox_id, uid)
);
CREATE INDEX messages_by_mailbox ON messages (mailbox_id);

CREATE TABLE snoozed (
    mailbox_id TEXT NOT NULL, uid INTEGER NOT NULL, snoozed_until INTEGER NOT NULL,
    PRIMARY KEY (mailbox_id, uid)
);

CREATE TABLE follow_up_flags (
    message_key TEXT PRIMARY KEY, status INTEGER NOT NULL, due INTEGER,
    completed INTEGER, updated_at INTEGER NOT NULL
);

-- Microsoft 365 property overlays, all keyed by the bare Message-ID
-- (`message_key`) and holding only non-default values:
CREATE TABLE message_graph_ids (message_key TEXT PRIMARY KEY, graph_id TEXT NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE local_categories (message_key TEXT PRIMARY KEY, category_keys TEXT NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE local_importance (message_key TEXT PRIMARY KEY, importance INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE local_inference (message_key TEXT PRIMARY KEY, classification INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE inference_overrides (sender TEXT PRIMARY KEY, classify_as INTEGER NOT NULL, override_id TEXT, updated_at INTEGER NOT NULL);
CREATE TABLE sent_correspondents (address TEXT PRIMARY KEY, last_seen INTEGER NOT NULL);
CREATE TABLE graph_delta_cursor (id INTEGER PRIMARY KEY CHECK (id = 1), cursor TEXT NOT NULL, updated_at INTEGER NOT NULL);

CREATE TABLE graph_uids (graph_id TEXT PRIMARY KEY, uid INTEGER NOT NULL UNIQUE);
CREATE TABLE graph_uid_space (
    id INTEGER PRIMARY KEY CHECK (id = 1), uidvalidity INTEGER NOT NULL, next_uid INTEGER NOT NULL
);
CREATE TABLE graph_folder_cursors (mailbox_id TEXT PRIMARY KEY, cursor TEXT NOT NULL, updated_at INTEGER NOT NULL);

CREATE TABLE bodies (
    mailbox_id TEXT NOT NULL, uid INTEGER NOT NULL, uidvalidity INTEGER NOT NULL,
    data BLOB NOT NULL, PRIMARY KEY (mailbox_id, uid)
);
CREATE INDEX bodies_by_mailbox ON bodies (mailbox_id);

CREATE TABLE addresses (
    address TEXT PRIMARY KEY, name TEXT, seen_count INTEGER NOT NULL, last_seen INTEGER NOT NULL
);
CREATE INDEX addresses_by_count ON addresses (seen_count DESC);

CREATE TABLE outbox (
    id INTEGER PRIMARY KEY AUTOINCREMENT, account_id TEXT NOT NULL, not_before INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0, payload BLOB NOT NULL, state TEXT NOT NULL DEFAULT 'pending'
);
CREATE INDEX outbox_due ON outbox (state, not_before);

CREATE VIRTUAL TABLE search_fts USING fts5(
    mailbox_id UNINDEXED, uid UNINDEXED, subject, sender, recipients, body,
    tokenize = 'unicode61 remove_diacritics 2'
);
```

- `mailboxes.data`/`messages.data` are JSON text (`Mailbox`/`EmailSummary`); `bodies.data` is a
  JSON BLOB (`EmailBody`). `messages.partial` marks a row indexed from a prefetch window rather
  than a full folder sync: it is searchable but never served as the folder's contents.
- `addresses` is a deliberately cumulative, capped (20,000 rows) address book feeding the
  composer's recipient autocomplete — entries outlive the envelopes that introduced them; least-
  contacted/oldest rows are pruned once over the cap.
- `follow_up_flags` is the local fallback for servers whose folders lack `\*` in
  `PERMANENTFLAGS`; it is keyed by Message-ID so a flag follows a move, and a `NotFlagged` row is
  a tombstone that masks a stale keyword. Every read path overlays it onto the summaries.
- `local_categories`, `local_importance`, `local_inference` and `message_graph_ids` are the
  Microsoft 365 overlays: Exchange IMAP cannot store custom keywords, so the app keeps the
  non-default values locally and syncs them through Graph. `inference_overrides` holds the
  per-sender Focused/Other decisions; `sent_correspondents` feeds the local classifier on
  non-Microsoft accounts.
- `search_fts` is populated by delete-then-insert (FTS5 has no UPDATE) from `replace_messages`
  (envelope sync) and `store_body`/`store_bodies` (which upgrade the indexed text from
  preview-only to the full decoded body, capped at 256 KiB). Queries are sanitized so every bare
  word becomes a quoted phrase, ANDed — neutralizing FTS5 query-syntax injection.
- Schema versioning via `PRAGMA user_version` triggers a one-time full wipe of `messages` or
  `bodies` on a format change (e.g. `EmailBody`'s JSON shape changing). The overlay and outbox
  tables are append-only, so they survive an envelope/body wipe.
- `outbox` is the local outgoing-mail queue (§4.6, item 0.3): `payload` is an opaque JSON BLOB the
  session owns (`send::OutboxMessage`), `not_before` schedules it, and `state`/`attempts` drive the
  retry backoff. Append-only, so it needs no `user_version` wipe.
- The Graph mail transport (MAIL_GRAPH_OVERVIEW.md item 5.7, session actor at
  `lookout_graph::mail::session`, selected by an account's item 5.7.6 opt-in)
  reuses this cache as is: a folder delta is stored with `upsert_messages` (the incremental counterpart of
  `replace_messages`) and `delete_messages`, and its Outlook properties through
  `apply_remote_mail_properties`. Its folder ids aren't paths, so the delimiter-based
  `forget_mailbox_tree`/`rekey_snoozed` don't apply to it. `graph_folder_cursors` persists each
  folder's `@odata.deltaLink` (item 5.7.8), so a restart resumes incrementally; an expired cursor
  is cleared and the folder resnapshots under the same Uids. `graph_delta_cursor` remains the
  5.4 property sync's single cursor. Switching an account between transports clears its
  per-account cache: the two folder/Uid spaces can't be merged.
  Its tests are `crates/graph/tests/graph_mail_cache.rs` (fixtures into the
  cache), `graph_mail_session.rs` (a fake Graph server driving the real
  session) and the ignored, read-only `graph_mail_integration.rs` live-tenant
  harness (item 5.7.9).
- `graph_uids`/`graph_uid_space` are the Graph mail transport's identity map (MAIL_GRAPH_OVERVIEW.md
  item 5.7.3): `graph_uids()` returns or allocates one account-unique `Uid` per Graph message id in
  one `IMMEDIATE` transaction, `graph_ids_for()` reverses it, and `graph_uid_validity()` is the
  account's single `UidValidity`. Both tables sit outside `messages`, so an envelope wipe keeps
  every Uid; both are empty on IMAP accounts. Append-only, so no `user_version` wipe.
- Periodic maintenance (`run_maintenance`, called once per session start on the blocking pool):
  sweeps orphaned flat files with no matching `messages` row, migrates to
  `auto_vacuum=INCREMENTAL` on first run (a one-time full `VACUUM`), and runs `PRAGMA
  incremental_vacuum` on every run afterward to reclaim freed pages cheaply. It also prunes
  `graph_uids` rows no `messages` row uses (`prune_graph_uids`).

**Flat-file storage** (outside SQLite, under the same cache root): attachments at
`attachments/<account>/<mailbox-hash>-<uidvalidity>-<uid>-<part>.bin`; raw `.eml` exports at
`messages/<account>/<mailbox-hash>-<uidvalidity>-<uid>.eml`. Both written atomically (temp file +
rename). A purge sweep removes both stores' files for expunged `(uid, uidvalidity)` pairs.

### 4.6 Outgoing mail (`send.rs`)

SMTP via `lettre` (`AsyncSmtpTransport<Tokio1Executor>`), MIME building via
`mail_builder::MessageBuilder`. `build_raw_message` assembles raw RFC 5322 bytes from a
`ComposedMessage`, branching into `multipart/report` for read receipts (RFC 8098 §3),
`multipart/alternative` with a `text/calendar;method=...` part for iMIP invites (RFC 6047 §3.3),
or plain text/HTML `multipart/alternative` + attachments otherwise. Port 465 → implicit TLS;
anything else → STARTTLS (chosen by port, since GOA's TLS/SSL flags are ambiguous for some
providers). Drafts are handled in `session.rs`, not `send.rs`: `SaveDraft`/`DeleteDraft` append to
(and, on replace, first delete) the Drafts mailbox, keyed by a stable per-compose-session
Message-ID.

**Outbox and scheduler (item 0.3).** `SendMessage` no longer sends inline: it serializes a
`send::OutboxMessage` (the pre-built raw bytes, base64-encoded, plus the `from`/recipients envelope
and the draft's Message-ID) into the per-account `outbox` table and emits `OutboxQueued`. The
session drains due rows (`state = 'pending'` and `not_before` passed) at the top of every
`connect_and_run` loop iteration — so it runs on connect and on each IDLE wake — sending over SMTP,
best-effort APPENDing to Sent, deleting the draft only after a successful send, then emitting
`OutboxSent`. Failures back off exponentially (`outbox_retry_delay`) and increment `attempts`; once
`MAX_OUTBOX_ATTEMPTS` is reached the row is marked `failed` and `OutboxFailed` is emitted, while a
retry that could still succeed stays silent. The main loop caps its IDLE slice to the next
`not_before` (`cap_slice_for_outbox`), so a scheduled or undo-send timer wakes the session on time
rather than waiting out the 25-minute keepalive. `CancelOutbox` withdraws a pending or failed row
and hands its payload back in `OutboxCancelled` (undo send, item 1.13; schedule send's "Cancel
send", item 1.14); `RescheduleOutbox` moves a row's due time with a fresh retry budget ("Send now",
"Retry"). After every outbox change, and once at session start before connecting, the session
emits `OutboxContents` with the decoded rows (`OutboxItem`), which drives the app's
scheduled-messages banner and dialog and a scheduled draft's "Cancel send" bar.
On the Graph mail transport (`lookout_graph::mail::session`, item 5.7.5) the same
`outbox` table is the offline/undo/schedule queue, but a due row is delivered with Graph's
MIME form of `sendMail` (`Content-Type: text/rfc822`) rather than SMTP: the raw bytes the
mail crate built are posted unchanged, with a `Bcc:` header added because Graph derives the
recipients from the MIME headers (Exchange strips it on delivery).

**Snooze (item 1.15).** `SnoozeMessages` moves the messages to the account's top-level "Scheduled"
folder (created on demand) after tagging them `$Lookout-snooze-<unix>`
(`lookout_core::snooze_keyword`), recording the move in the `MoveLedger` so `UnsnoozeMessages`
can revert it. That needs the folder's `PERMANENTFLAGS` to include `\*` (checked once per
connection); otherwise - or if a step fails - the snooze is local, as before: a row in the cache's
`snoozed` table that filters the message out of `MessagesUpdated`. The loop wakes snoozes the same
way it drains the outbox: local ones by `purge_expired_snoozed` and a re-emit, server ones by
scanning Scheduled (`scan_scheduled`: `UID SEARCH ALL` plus a `FLAGS` fetch) and moving due
messages to INBOX with the keyword and `\Seen` removed. Scheduled is rescanned every 15 minutes
(`SCHEDULED_RESCAN`) for snoozes made by other installs, and the IDLE slice is capped against the
earliest wake. `WakeSnoozed` is the reading pane's "Unsnooze".

**Follow-up flags (item 1.16).** `SetFollowUp { mailbox, uids, flag }` replaces the messages' flag
state with `flag` (`FlagStatus::NotFlagged` clears it). Where the folder's `PERMANENTFLAGS` include
`\*` (learnt per folder on first use, `keywords_ok`) it is stored as keywords -
`$Lookout-flagged` plus `$Lookout-flag-due-<unix>`, or `$Lookout-flag-done` (`lookout_core::
follow_up_keywords`) - after stripping whatever flag keywords the server shows. Otherwise (Exchange
IMAP) it goes to the cache's `follow_up_flags` table, keyed by bare Message-ID so it follows a move,
and every read path (`load_messages`, `load_summaries`, `search`, `recent_messages`, and
`emit_messages` via `overlay_follow_ups`) rewrites the summaries' keywords from it, so the UI reads
one representation. A `NotFlagged` row is a tombstone that masks a stale keyword. After a stored
change the session emits `FollowUpSet` (the Message-IDs, for the app's Graph mirror) and re-emits the
folder; `FollowUpFailed` reports a change stored nowhere. `FlaggedMessages` (`Cache::
flagged_messages`, every cached flagged message, partial rows included) is emitted at start-up,
after each sync and after each flag change, for the Tasks view. `ApplyRemoteMailProperties`
replaces the cached Outlook property rows with a Graph snapshot (Microsoft 365), keeping rows
written after the snapshot was taken.

### 4.7 Auth and connection (`auth.rs`, `connection.rs`)

`Credential::Password(String) | OAuth2AccessToken(String)`, fetched fresh from the caller's
`CredentialProvider` on every (re)connect — never cached in this crate. OAuth2 uses SASL `XOAUTH2`
(`XOAuth2Authenticator`). TLS is built from OS-native root certs (`rustls_native_certs`, skipping
individual bad certs rather than failing the whole store) with TCP keepalive tuned specifically to
detect a silently-dropped connection during a long IDLE wait.

Now that an account routinely holds two simultaneous connections (§4.2.1), `MicrosoftOAuth`
(`crates/app/src/microsoft_oauth.rs`) serializes its check-then-refresh sequence per audience
(Exchange/Graph) behind a `tokio::sync::Mutex` (`refresh_exchange`/`refresh_graph`) held across the
whole cache-check-and-refresh — the token cache itself (`cached_exchange`/`cached_graph`, a plain
`std::sync::Mutex<Option<(String, Instant)>>`) is only ever mutated by whichever caller wins that
lock, so the primary and IDLE connections reconnecting around the same time (e.g. after a network
blip) can no longer both miss the cache and both fire a duplicate refresh-token exchange.

## 5. Calendar, contacts, and Graph engines — `lookout-dav` and `lookout-graph`

`lookout-dav` is the "minimal CalDAV client + iCalendar/RRULE parsing + a `CalendarSession` actor,
mirroring `lookout-mail`'s IMAP session actor." `lookout-graph` layers the Microsoft Graph backends
on the same shared domain types and actor-style command/event channels. Both take credentials
through traits rather than a concrete GOA dependency.

### 5.1 `DavClient` — the low-level HTTP layer (`client.rs`)

Holds no credentials — every request takes a fresh `&Credential`. Auth is plain HTTP headers per
request (`basic_auth` for `Password`, `bearer_auth` for `OAuth2AccessToken`) — CalDAV's actual auth
mechanism, unlike IMAP's SASL-inside-AUTHENTICATE. Implements: PROPFIND/REPORT/`sync-collection`,
calendar-home/addressbook-home discovery (RFC 4791/6352), `list_calendars`/`list_addressbooks`,
`fetch_events_in_range` (a `calendar-query` REPORT), `fetch_tasks` (a `todo-query` REPORT, no
time-range filter — tasks may carry only DUE, only DTSTART, or neither),
`sync_addressbook`/`sync_addressbook_delta` (RFC 6578 incremental sync, 404 responses mapped to
deletions), a full-fetch fallback via `addressbook-multiget` (deliberately not `sync-collection`
nor an empty-filter `addressbook-query` — Google CardDAV treats an empty filter as "match
nothing"), and `put`/`delete` for both calendar objects and vCards (etag-guarded: `If-Match` on
update, `If-None-Match: *` on create).

The same layer also implements the write-discovery operations: MKCALENDAR/PROPPATCH/DELETE for
task-list and calendar management and colours, `OPTIONS` capability probing for RFC 8607 managed
attachments, attachment upload/download, a VFREEBUSY `POST` to the schedule outbox (RFC 6638), and
the addressbook/contact primitives. A free function `fetch_webcal_ics` does an unauthenticated
GET for public `.ics` documents, capped at 5 MiB.

### 5.2 `CalendarSession` — the actor (`session.rs`)

CalDAV has no IMAP-IDLE equivalent, so this is a **fixed-interval poll** (5 minutes) rather than a
long-poll.

**`CalendarCommand`**: `SyncMonth`, `FetchMonth`, `Refresh`, `Reconnect`,
`CreateEvent`/`UpdateEvent`/`DeleteEvent`, `RespondInvitation`, `SyncTasks`,
`CreateTask`/`UpdateTask`/`DeleteTask`, `CreateCalendar`/`UpdateCalendar`/`SetCalendarColor`/
`DeleteCalendar`, `SetSharedCalendars`, `FetchFreeBusy`, `FetchEventAttachment`, `Shutdown`.

**`CalendarSessionEvent`**: `ConnectionStateChanged`, `CalendarsUpdated`, `SchedulingUpdated`,
`OccurrencesUpdated`, `TasksUpdated`, `FreeBusyUpdated`/`FreeBusyFailed`, `EventSaveFailed { uid,
recurrence_id, message }` (kept distinct from plain `Error` so the UI can roll back exactly the
occurrence it moved, explicitly mirroring `lookout-mail::AccountEvent::MoveFailed`),
`EventAttachmentFetched`/`EventAttachmentFetchFailed`, and `Error`.

Loop structure mirrors `lookout-mail`'s: an outer reconnect-with-backoff loop (1s doubling to 60s)
calling an inner `connect_and_run` that discovers calendars, does an initial sync, then loops
emitting `Idle`/`Busy` and racing `sleep(POLL_INTERVAL)` against the command channel via
`tokio::select!`. Per-calendar fetch failures are logged and skipped, not fatal — contrasted
explicitly against `lookout-mail`'s single-mailbox design, since one CalDAV account can have many
calendars.

`sync_month` fetches a ±7-day padded window (so cross-boundary recurring/multi-day events are
caught) then clips to the exact month; groups fetched VEVENTs by UID into masters vs.
RECURRENCE-ID overrides and hands them to `recurrence::expand_master_with_overrides`.
`write_event`/`write_task` serialize via `ical::build_vcalendar`/`build_vtodo_calendar`, PUT with
an etag precondition, and resync the affected month(s) on success or emit `EventSaveFailed` on
failure.

### 5.3 iCalendar parsing (`ical.rs`) and RRULE expansion (`recurrence.rs`)

Built on the `icalendar` crate rather than a hand-rolled parser. `convert_event`/`convert_todo`
map `icalendar::Event`/`Todo` onto `lookout_core::CalendarEvent`/`CalendarTask`. RRULE strings are
kept **raw** on `CalendarEvent.rrule` — no expansion happens in `ical.rs`; `recurrence.rs` (built
on the `rrule` crate) is the sole consumer, invoked from both `session.rs::sync_month` and
`subscription.rs::sync_feed`. `expand_master_with_overrides` merges a recurring master with its
`RECURRENCE-ID` siblings so an override doesn't double-render next to the master instance it
replaces; `RANGE=THISANDFUTURE` overrides replace their anchor and every later instance.
Timezone resolution falls back through `chrono_tz` then, for unrecognized TZIDs (Outlook/Exchange
stamping Windows zone names like `"W. Europe Standard Time"`), a CLDR-sourced Windows→IANA lookup
table in `lookout-core`'s `tzmap.rs` (shared with the Graph calendar backend).

### 5.4 XML handling (`xml.rs`)

A hand-rolled streaming parser over `quick_xml`'s namespace-resolving reader — not a DOM/serde
deserializer. Props are keyed by *resolved namespace URI*, not raw prefix, so nonstandard-prefix
servers parse correctly. Request bodies (PROPFIND/`calendar-query`/`todo-query`/
`addressbook-multiget`/`sync-collection`) are built as plain string templates.

### 5.5 Local caches (`cache.rs`) — two independent schemas

Both per-account SQLite files under `$XDG_CACHE_HOME/lookout/{calendar,contacts}/`, explicitly
documented as the CalDAV mirror of `lookout-mail::Cache` — same non-authoritative fast-paint
philosophy, with one key exception:

```sql
-- CalendarCache
CREATE TABLE occurrences (month TEXT PRIMARY KEY, data TEXT NOT NULL);  -- JSON array of EventOccurrence
CREATE TABLE tasks (data TEXT NOT NULL);                                 -- single-row JSON array of CalendarTask
-- Derived search index for CAL-22 (rebuilt from `occurrences` on a
-- `user_version` bump; one row per occurrence, deduped by the UI):
CREATE TABLE event_search (
    calendar_id TEXT, uid TEXT, start_utc TEXT, end_utc TEXT, all_day INTEGER,
    month TEXT, summary TEXT, location TEXT, description TEXT, attendees TEXT,
    organizer TEXT, search_blob TEXT, cancelled INTEGER, data TEXT,
    PRIMARY KEY (calendar_id, uid, start_utc, month)
);

-- ContactsCache
CREATE TABLE address_books (href TEXT PRIMARY KEY, displayname TEXT NOT NULL, sync_token TEXT);
CREATE TABLE contacts (href TEXT PRIMARY KEY, book_href TEXT NOT NULL, etag TEXT, card TEXT NOT NULL);
```

`ContactsCache` is the one DAV cache that **is** authoritative for something: it persists each
address book's RFC 6578 `sync_token`, so polls can run incremental `sync-collection` REPORTs, and
it's the baseline the People screen's "Deleted" bucket diffs against across restarts. Microsoft
365 contacts write the same cache through `upsert_contacts` (and `apply_delta` on the CardDAV
path), so the People screen has one snapshot shape regardless of backend. `CalendarCache` is
still non-authoritative, but `event_search` is a persisted read index for Calendar search
(CAL-22): it is derived from `occurrences`, rebuilt from scratch on a `user_version` bump, and
written by `store_month`, so it never needs its own sync path. Microsoft 365 months reach it
through `spawn_calendar_cache_store` in the app's calendar event loop (the Graph calendar actor
has no cache of its own).

### 5.6 Synthesized/derived calendars

- **`birthdays.rs`** — pure transform, no I/O: turns already-synced `ContactRecord`s into
  all-day `EventOccurrence`s (one per contact with a usable name + birthday), stamped with a
  synthetic `CalendarId` and a deterministic UID (`birthday:<account_id>:<contact-href-tail>`) so
  existing calendar-id-keyed UI mechanisms work unchanged. Age omitted when `Birthday::omit_year`
  is set; Feb 29 shifts to Feb 28 in non-leap years.
- **`subscription.rs`** — the fetch-only cousin of `run_calendar_session` for read-only webcal
  (ICS URL) feeds: same 5-minute poll cadence, but no auth, no discovery, no write commands, no
  reconnect/backoff (a failed fetch just keeps the last-good cached occurrences and sets a
  per-feed `error`, retried on the next poll), and no `sync-collection`/etag tracking — every poll
  is a full re-GET-and-reparse bounded by the 5 MiB cap.

### 5.7 `lookout-graph` — Microsoft Graph backends

`lookout-graph` is a `reqwest` client plus four feature modules. `GraphClient` attaches a bearer
token from a `TokenProvider` (implemented in `lookout-app` over `microsoft_oauth.rs`), follows
`@odata.nextLink` paging, reads `/delta` cursors, honours `Retry-After`, and exposes typed
`get`/`post`/`patch`/`delete`, raw-body and binary helpers. `GraphFeature` in `scopes.rs` owns the
per-feature consent sets, so new scopes are requested incrementally rather than all at once.

- **`calendar`** — `CalendarClient` and `run_calendar_session`, implementing the same
  `CalendarCommand`/`CalendarSessionEvent` contract as `lookout-dav`: month `calendarView` sync,
  event CRUD, RRULE mapping, RSVP responses, shared/delegated calendar paths, permissions,
  free/busy, rooms and event attachments.
- **`contacts`** — `ContactsClient`: contact folders, per-folder `/delta`, CRUD guarded by
  `If-Match`, photos, and the directory's `/me/people` and `/users?$search=`.
- **`todo`** — `TodoClient` and `run_todo_session`, mapping `/me/todo/lists` and tasks into the
  app's `CalendarTask`/synthetic `todo:<list id>` calendar ids.
- **`mail`** — the Graph mail transport: `run_graph_mail_session` is a second implementation of
  `lookout_mail`'s `AccountCommand`/`AccountEvent` seam, reusing that crate's `Cache` and outbox,
  plus the property and identity mappers (`graph_uids`, categories, flags, importance,
  Focused/Other) and the MIME send/draft paths.

The Graph crate has no GTK, keyring or OAuth code; the app owns consent and token storage.

## 6. Account and desktop discovery — `lookout-goa` and `lookout-eds`

Talks to GNOME Online Accounts over the session D-Bus (`org.gnome.OnlineAccounts`) via `zbus`
rather than linking `libgoa-1.0` (no maintained Rust GIR binding exists). **Never caches
credentials** — passwords and OAuth2 tokens are fetched fresh from GOA per connection attempt and
held only in memory for the session. `GoaClient::list_mail_accounts`/`list_calendar_accounts`/
`list_contacts_accounts` return `GoaMailAccount`/`GoaCalendarAccount`/`GoaContactsAccount`, each
carrying an `AuthMethod`/`CalendarAuthMethod`/`ContactsAuthMethod` (`OAuth2` or
`Password { <slot-id> }`) describing *how* to ask GOA for a credential, not the credential itself.
Microsoft 365 accounts are special-cased (`GoaMailAccount::is_microsoft_365`): GOA's own token for
them carries only Graph scopes, unusable against Exchange Online IMAP/SMTP, so `lookout-app`
supplies its own OAuth2 credentials instead (see §8.5, `microsoft_oauth.rs`).

### 6.1 Desktop address books — `lookout-eds`

`lookout-eds` is a pure `zbus` client for Evolution Data Server. `Eds::connect()` never starts
EDS; it checks whether the source registry and the address-book/calendar factories are running
or activatable, then `sources()` reads the registry's `GetManagedObjects` into
`EdsSource { uid, display_name, kind, parent_uid, enabled, backend, goa_account_id }`. The app uses
it for the People screen's read-only Desktop section and for the `EdsDirectoryBackend` that feeds
recipient autocomplete and People search. Books belonging to a GOA account Lookout already syncs
are skipped, so the same contacts do not arrive twice.

## 7. Vendored IMAP stack — `async-imap`, `imap-proto`

Local forks, patched via `[patch.crates-io]` in the workspace `Cargo.toml`:
- **`imap-proto`**: one unreleased upstream fix — `is_char` accepts 8-bit bytes so servers sending
  raw UTF-8 in ENVELOPE fields parse instead of failing the whole response stream.
- **`async-imap`**: `Session::map_stream`, an in-place stream swap letting the mail session enable
  `COMPRESS DEFLATE` without losing the connection if the server rejects it; and a buffering fix in
  `imap_stream.rs` — response buffering used to copy the entire unconsumed tail into a fresh
  allocation on every parsed response (O(k²) over a multi-response burst), now parses into an
  owned `Response` and advances the buffer in place.

## 8. Desktop application — `lookout-app`

The `lookout` binary. This is the composition root: it's the only crate that imports `gtk`, `adw`,
`webkit`, `zbus`, `ksni`, or `secret-service`, and the only crate with a dependency on
`lookout-goa`.

### 8.1 Process startup and the threading model

`main()` (`main.rs`) builds an `adw::Application` (`APP_ID = "io.github.gavindi.Lookout"`), builds
the single `worker::Worker` *before* any window exists, hands it to `launcher_entry::init`/
`tray::init` (both need its tokio reactor for D-Bus work), registers a `--hidden` CLI flag for
login autostart, and on `activate` builds (or re-presents) the one `adw::ApplicationWindow` via
`window::build_window`.

**`worker.rs`** is the tokio/glib bridge — "the standard gtk-rs pattern for combining a tokio
reactor with a glib main loop without running tokio inside it." One OS thread runs a
`tokio::runtime::Builder::new_multi_thread()` runtime and blocks forever keeping it alive;
`Worker::spawn(future)` is the single entry point everything in `window.rs` uses to push
IMAP/SMTP/CalDAV/Graph/GOA-D-Bus I/O off the GTK thread. It is *not* a task-queue/scheduler abstraction —
just a shared runtime handle. Every account session actor (`run_account_session`,
`run_calendar_session`, `run_graph_mail_session`, the Graph calendar/contacts/To Do loops, the
webcal/Google-Tasks pollers) is spawned onto it, and every result/event crosses back to the UI
thread over an `async_channel`, consumed via `glib::spawn_future_local`.

**`background.rs`** is unrelated to `worker.rs` despite the name — it implements "run without a
visible window": the XDG Background portal (`org.freedesktop.portal.Background` v2, requesting
`autostart: true` with `commandline: ["lookout", "--hidden"]`) with a self-managed
`~/.config/autostart/*.desktop` file as a fallback when the portal is absent or denies.

### 8.2 `UiState` and `CalendarUiState` — the two central state structs

`window/state.rs` (the shell is split by concern: `window.rs` keeps `build_window` and the module
tree, and the sibling `window/*` modules own the behaviour it wires up) holds two sibling
per-domain state blobs rather than one giant struct.

**`UiState`** (mail/reading-pane/session plumbing) groups roughly into:
- **Account handles & discovery bookkeeping**: `accounts: HashMap<AccountId, AccountHandle>`
  (per-account background and interactive command channels, folders, a read-side
  `Arc<lookout_mail::Cache>` for autocomplete, the Graph pin/flag/category/rules/automatic-reply
  clients, `microsoft_365`, `uses_graph_mail`, `sieve_advertised`), `goa_accounts`, `goa_client`,
  `goa_unavailable`, `contacts_by_account`, `contact_cmd_tx`, `app_config`, `settings`.
- **Navigation/selection**: `current_account`/`current_mailbox`, `mail_view` (`Single |
  UnifiedInbox | Search`), `pending_message_selection` (deep-link target from an AI chat link),
  `unified_snapshots` (per-mailbox sets merged for "All Inboxes").
- **Optimistic-update stashes**, one per operation kind so concurrent in-flight ops don't clobber
  each other's rollback snapshot: `pending_optimistic_removals` (delete/archive/junk),
  `pending_optimistic_flag_changes` (read/unread), `pending_optimistic_pinned_changes`;
  `CalendarUiState` has the equivalent `pending_calendar_moves`.
- **Reading-pane/body-fetch pipeline**: `pending_body_request`, `pending_attachment`,
  `pending_attachment_batch`, `pending_previews` (one per open attachment preview, matched on the
  preview still being alive rather than on the visible message), `pending_raw_message`, `pending_cid` (inline image fetches),
  `body_cache` (bounded LRU), `rendered_message`/`rendered_conversation` (identity of what is
  on-screen), plus banner state for List-Unsubscribe, iMIP invitations, read receipts, snooze and
  follow-up flags.
- **Sync/dedup tracking sets**: `syncing: HashSet<MailboxId>` (outstanding `SyncMailbox`
  requests), `prefetching: HashSet<MailboxId>` (kept *separate* from `syncing` so background
  prefetch never wrongly suppresses a real user-triggered sync), `refreshing: HashSet<AccountId>`
  (outstanding `Refresh`), `folder_row_spinners` (live spinner widgets bound to those sets — a
  `Vec` per mailbox because a starred folder has two simultaneous rows).
- **Outbox and server automation**: `outbox: HashMap<AccountId, Vec<OutboxItem>>` plus its banner
  and dialog handles; `sieve_support`; `automatic_replies` per account and their banner/dialog
  refresh hooks.
- **List display**: `sort_key`/`sort_descending`, `favorites: HashSet<MailboxId>`, the message
  list's `FilterSet`/`FocusedView`, and its single-line column/list-style state.
- **Composer/identity relay hooks**: late-bound `Rc<dyn Fn()>` callbacks
  (`composer_identities_refresh`, `manage_signatures`, `follow_up_status`/`follow_up_toggle`) —
  late-bound because the row factories that need them exist before the state that drives them
  does. `ribbon_style: Option<RibbonStyle>` and `compose_action_bar: Option<Rc<ComposeActionBar>>`
  are the shared ribbon/layout and composer-action-bar handles.
- **Search**: `search_active`/`search_query`/`search_results`/`search_pending`; the ribbon stack
  handle (`search_ribbon`) restores the contextual Search page.

**`CalendarUiState`** is the calendar-domain sibling: per-CalDAV/Graph-account handles
(`CalendarAccountHandle`, including a per-month occurrence cache for the dashboard's upcoming-
events window), `displayed_month`, `checked_calendar_ids` (sidebar checklist), `calendar_colors`,
`calendar_groups`/`hidden_calendars`, webcal subscription handles, a synthesized `birthdays`
handle, Google Tasks and Microsoft To Do handles, a local-tasks fallback store (`CalendarId("local")`,
used when no connected calendar supports VTODO), and its own `pending_calendar_moves`
optimistic-rollback map for drag-to-reschedule. Event search (CAL-22) adds
`calendar_search_active` / `_query` / `_results` / `_previous_view` / `_generation` /
`_pending` / `_checked_only` / `_backfilled` plus a late-bound `calendar_search_refresh` hook, and
its orchestration lives in `window/calendar_search.rs` (pure term parsing, cache fan-out, series
dedupe and the bounded `FetchMonth` backfill). `scheduling_pending` and `attachment_requests` are
the free/busy and event-attachment request ledgers; `my_day_day`/`my_day_pins` mirror the UI-state
My Day set; `eds_mirror` holds the desktop-calendar mirror pacing state.

### 8.3 Event dispatch — the uniform actor-consumption pattern

Every session type — mail, CalDAV, the Graph calendar/contacts/To Do sessions, webcal and Google
Tasks — is consumed the same way: the worker thread runs the actor and sends events over a
**bounded** `async_channel`; the UI thread runs a `glib::spawn_future_local` loop that:

1. Blocks on the first event.
2. **Batch-drains** everything currently queued via `try_recv` — the startup burst (cache replay,
   live sync, previews) queues duplicate snapshot events that must repaint once per batch, not
   once per copy.
3. **Collapses** the batch (`collapse_account_events`/`collapse_calendar_events`/etc.),
   deduplicating whole-snapshot events keyed by a `SnapshotKey` so only the *last* copy of a
   supersedable event (e.g. the latest `MessagesUpdated` for a given mailbox) survives.
4. Runs one large `match` over every event variant, each arm mutating `UiState`/`CalendarUiState`
   then calling a targeted repaint helper (`rebuild_folder_tree`, `message_list.repopulate`,
   `dashboard_refresh()`, a toast on error) rather than redrawing the whole window.

There are dozens of `glib::spawn_future_local` call sites across the window shell (`window/*`) —
one per connected-account event loop plus assorted one-shot async UI tasks. Command channels, in
contrast, are unbounded and sent via `send_blocking` straight from the GTK thread.

**Startup discovery order** (tail of `build_window`): webcal subscriptions connect first (they
aren't GOA accounts); manually-configured "other" accounts connect *synchronously* next (reading
`app_config.other_accounts`); then GOA mail/contacts/tasks/calendar discovery each run as an
independent async round trip (`GoaClient::connect` → `list_*_accounts` on the worker, result
delivered back over a one-shot channel), connecting every *enabled* discovered account and
independently driving that module's own empty-vs-populated page.

### 8.4 Widget tree and navigation

Root page switcher is a plain `gtk::Stack` (`root_stack`, not `adw::ViewStack` — homogeneous
sizing deliberately disabled on both axes so a hidden page's async fill-in can't reflow the
visible one), with named children `"empty"/"mail"`, `"calendar-empty"/"calendar"`,
`"tasks-empty"/"tasks"`, `"lookout-empty"/"lookout"`, `"contacts-empty"/"contacts"`. A nav rail of
toggle buttons swaps `root_stack`'s visible child. The window also has an `app_stack` for the
module view versus the **File** Backstage page (`window/file_page.rs`), and a ribbon stack
(`view_toolbar_stack`) whose pages are the per-module/per-tab command bands (`ribbon.rs`); a
single shared More/Layout group and overflow controller sit outside the stack.

- **Mail**: three `card_section`-wrapped panes — folder tree (`gtk::TreeListModel` built by
  `folder_tree::build_multi_account_tree_model`), message list (`message_list::MessageListModel`,
  §8.5), reading pane (a `webkit::WebView` for HTML + a header widget from `message_header.rs`) —
  combined via nested `gtk::Paned`s.
- **Calendar**: built by a dedicated `calendar_view::build_main()`/`build_sidebar()` pair, unlike
  Mail's inline construction.
- **Tasks**, **Lookout** (AI dashboard): each a single `card_section` around a module-owned root
  widget (`tasks_view::build_tasks_view()`, `lookout_view::build_lookout_view()`).
- **Contacts**: the one module built *inline* in `window.rs` rather than via a `build_*()`
  function — `contacts_view.rs` instead supplies pure population/logic functions
  (`rebuild_contacts_list_ui`, `sync_contacts_account`, `show_contact_editor_for`, etc.) that
  operate on window-owned widgets.
- **Settings**: `window/file_page.rs` owns the Backstage page and embeds `config_view::build()`
  as its Options section. `ConfigView` is a File-style category pane plus the selected category's
  settings; its rows are wired in `build_window` with `connect_active_notify`/
  `connect_value_notify` handlers writing through to `SettingsStore`/`AppConfig`. There is no
  separate Settings window.

### 8.5 Feature modules

**`message_list.rs`** — the message list's model layer, factored out to be pure-function-testable
without a GTK main loop. `SortKey` is `Date|Sender|Subject|Size|Importance|Flag|Category|To|
Attachments`; `GroupKey` and `DateBucket` derive section headers for every key (date buckets include
`Later`, `Today`, `Yesterday`, `ThisWeek`, `LastWeek`, `ThisMonth`, `LastMonth`, `Older` and
`Year(i32)`; `Year` embeds the message's own year so collapse state survives time passing). The
list's filters are a bit-set `FilterSet` (`Unread`, `Flagged`, `Pinned`, `HasAttachments`,
`HighImportance`, `Categorized`, `ToMe`, `Mentions`) plus a separate `FocusedView`
(`All|Focused|Other`) for the Focused Inbox tabs. Thread grouping (`group_threads`) scans
newest-first, grouping by `(mailbox, thread_key)` — an empty thread key (uncomputed/legacy cache)
renders as a lone message rather than merging, and a "thread" of exactly one message renders as
itself, not a header. `MessageListModel::repopulate` stores the full unfiltered set into `truth`,
then `recompute_and_apply` snapshots it and either computes inline or, above
`BACKGROUND_REPOPULATE_THRESHOLD` (5,000 messages — chosen from a release-build timing probe
against a ~16ms frame budget), dispatches the pure-data `compute_layout` to
`tokio::task::spawn_blocking` and re-checks a `generation` counter before applying the result, so a
stale reply from a superseded call is discarded. A `RowDiff`/`TrackedStore` pair finds the common
prefix/suffix between old and new layouts so only the changed middle range is spliced into the
live `gio::ListStore`.

`message_columns.rs` is the pure half of the single-line list: the visible `MessageColumn` set
(`Importance|Attachment|From|To|Subject|Received|Size`; `To` is off by default), its sort-key
mapping, each column's width, the stored-id parser and the narrow-pane shedding order. `window/sort.rs` owns the `ListStyle`
(`Auto|ThreeLine|SingleLine`) decision and the shared sort applier; `window/columns.rs` builds the
header and its column chooser. The three-line row, conversation headers and the column header all
use the same width/spacing model, so the automatic layout threshold and the drawn row cannot drift
apart.

`attach_scroller` (called once from `build_ui`, right after the `ScrolledWindow`/`ListView` are
built; `None` in every test-built model, which simply skips this) hands the model a handle on the
widgets it renders through so `apply_layout` can keep the list pinned to the top across a rebuild.
`GtkListView` anchors its viewport to whichever row is focused/selected rather than to a pixel
offset, so splicing a new message in at index 0 (plus, possibly, a new date-section header) would
otherwise push already-visible rows out of the viewport to keep the anchored row visually still —
most obvious as new mail appearing to scroll off the top while the first row's highlight stays put.
`apply_layout` reads `scroll_at_top()` (within `AT_TOP_THRESHOLD_PX` = 48px, so kinetic-scroll
sub-pixel residue can't silently disable it) *before* the splices run, and if `was_at_top`,
re-pins via `ListView::scroll_to(0, ListScrollFlags::empty(), None)` *after* `restore_selection`
— `scroll_to` rather than a bare `set_value` because only it re-points `GtkListBase`'s anchor at
item 0 (surviving the next size-allocate), and empty flags specifically to avoid `FOCUS`/`SELECT`
moving the highlight along with the scroll position.

**`calendar_view.rs`** — seven view modes as `gtk::Stack` children: `workweek`/`week`/`day` (all
built via a shared time-grid builder), `split` (a `MonthGrid` + `AgendaView` side-by-side pane),
`list` (the standalone `AgendaView`, a chronological day-grouped list over a rolling window),
`schedule` (calendars as rows on a horizontal time axis), and `month` (default). Time-grid views
use two stacked `gtk::DrawingArea`s (all-day band + scrollable timed canvas) with custom cairo
`set_draw_func` painting; overlapping same-day events are laid out via a greedy interval-
partitioning `assign_lanes` algorithm. Data-in/widget-out: `set_anchor`/`set_occurrences` are the
two inputs, both triggering a full `refresh`. Week start, the Work-week columns, the
business-hours band (painted on work days only) and the second time-zone gutter come from
`settings::CalendarPreferences` (item 0.6, passed to `build_main`); `apply_preferences` pushes a
changed set into the built views and re-renders, so Settings changes apply live (item 3.1).

**`calendar_tz.rs`** — the calendar's display time zone (item 3.1): every calendar surface (grids,
agenda, mini calendars, My Day, the event editor, reminders, the dashboard) shows times via
`calendar_tz::display_zone()` rather than `chrono::Local`, set process-wide from the "Time zone"
preference (empty = the system zone). All-day occurrences are encoded as **UTC midnight of their
dates** (the shape `dav/src/ical.rs` parses `VALUE=DATE` into, and `birthdays.rs` and the event
editor now produce too) and are read back as dates with no zone conversion, so a zone change never
moves them to another day.

**`compose.rs`** — plain (`gtk::TextView`) and rich (contenteditable `webkit::WebView`,
`hardware_acceleration_policy(Never)`) editors coexist, one live at a time; HTML mode sends
`multipart/alternative` with both. `text_to_html` converts a plain-text prefill (quoted replies
included) into simple HTML to seed the rich editor — notably the *plain-text* prefill is always
the seed, not the original message's HTML; leading blank lines in the prefill render as explicit
`<p><br></p>` paragraphs (tracked via a `seen_content` flag) rather than being dropped, so the
two-blank-line gap `build_reply_prefill`/`build_forward_prefill` leave above a quote actually
renders. Reply/forward composes place the caret at the top of that gap on open — an explicit
`place_cursor` to the buffer start for the plain `GtkTextView`, and a one-shot `load-changed`
JS snippet (`Range`/`Selection`, folded into the signature-insert script when a default signature
is also being appended, so the two don't race over the selection) collapsing the caret to
document-start for the rich WebView — both gated on the prefill actually carrying a non-empty
body. Draft autosave ticks every 30s and saves only when something changed since the last snapshot
(Close, Send and schedule send flush at once), appending via
`AccountCommand::SaveDraft` keyed by a stable per-session Message-ID; Send first issues
`DeleteDraft` (same command channel, so ordering holds) before sending.

**`format_toolbar.rs`** and **`compose_editor.js`** — the rich editor's formatting (C-01), shared by
the composer, signature and template editors. `format_toolbar::build` makes the controls; the
composer dresses them as three two-row ribbon groups, the dialogs use `FormatControls::strip`. The
script runs in its own world (`SCRIPT_WORLD`) and holds everything that touches the page: commands,
point sizes, block styles, change of case, the painter, paste cleaning and `read` (what
`read_content` sends, taken from a copy of the page). It posts the formatting at the cursor to
`FormatControls::show`, which must never apply anything: buttons act on `clicked`, the two dropdowns
are guarded by `Shared::syncing`. Edits WebKit has no command for go through `editBlocks`, which
borrows an alignment command so Undo and Redo keep working; don't set styles on the page directly.
The view's handlers hold the controls weakly, since the controls hold the view.

To/Cc/Bcc are removable-pill/`FlowBox` chip fields, each on one underlined line
(`RecipientEntry::new_inline`); the calendar event editor's attendee field and the meeting-forward
dialog use the stacked layout (`RecipientEntry::new`). A contact list picked from the
address book renders as one expandable list chip (P-05); removing a chip removes that recipient.
The separate `RecipientEntry::new_plain` single-line mode is retained for tests and compatibility,
but compose no longer uses it. A "To" button leads the row, doubling as the field's label, and
opens **`contact_picker::show_contact_picker`** — a modal, searchable checkbox multi-select over
every connected account's contacts (`ContactsAccountSnapshot::suggestions`, the same field
autocomplete already uses; that field and `contacts_view::dedupe_addresses` are `pub(crate)` so the
picker can reuse them), whose "Add" button inserts every checked address. Small **Cc** and **Bcc**
links at the right end of the To line reveal those lines, each led by its own picker button.

**`contacts_view.rs`** / **`contacts_editor.rs`** — contact account discovery + per-account
`sync_contacts_account` poll loop, a left category tree (`ContactsBucketKind`:
`AllContacts|Favourites|ContactLists|Deleted|Category(String)`) + right contact list, `.vcf`
import/export. The loop branches on the account's backend: CardDAV (RFC 6578 deltas via
`lookout-dav`) or, for a Microsoft 365 account, Microsoft Graph
(`lookout_graph::contacts::ContactsClient` — contact folders, per-folder `/delta`, CRUD, photos),
both writing the same `ContactsCache` and snapshot so the UI is unchanged. The editor dialog
starts from a clone of the existing card and only rewrites exposed fields, so unedited custom
properties (`X-` extensions, `KIND:group`, etc.) ride along untouched. Graph v1.0 has no
contact-group endpoint, so `KIND:group` lists remain a CardDAV-only feature.

**`contact_merge.rs`** in `lookout-core` is the pure duplicate matcher and field-aware merge
model (shared email/phone/UID, plus a name-only rule for cards with no email or phone); the
app's `contact_merge_view.rs` scans each account's snapshot, renders the two-page review dialog
and writes the keeper through the ordinary `ContactCommand` channel before deleting the other
copies. Matching is deliberately per account: a merge never deletes a copy from another
provider's address book.

**`event_editor.rs`** — the calendar's counterpart to `compose.rs` (a modal form, since Calendar
has no reading-pane slot). `EventEditorPrefill` carries the calendar list, suggested attendees,
the shared category list, the Scheduling Assistant context and the attachment-download callback;
`CalendarEvent.attachments` are saved through the owning calendar session, not directly over
HTTP. Recurrence UI lives in a separate `recurrence.rs` module
(`RecurrenceRule`/`Frequency`/`RecurrenceEnd`, with `parse_rrule_string`/`to_rrule_string`/
`describe` round-tripping and humanizing RFC 5545 RRULEs). Edit scope for a recurring series
(single instance vs. "this and future") is expressed by setting `recurrence_id`/
`recurrence_range` on the saved `CalendarEvent`.

**`lookout_view.rs`** — see §9 (AI assistant pipeline) for the chat rendering/tool-calling
architecture; `folder_tree.rs` — see the widget-tree note above (§8.4), data model is
`FolderNode { mailbox, children }` (parent/child linking kept as a UI-layer concern,
deliberately out of `lookout-core`) and `TreeItem`
(`Unified(u32)|Favorites|Account|Folder|Favorite|SearchFolders|SearchFolder` — `Favorite` is a
second, duplicate row for a starred mailbox; the two Search Folders variants are the saved-search
group and its leaf rows).

**`google_tasks.rs`** — Google's CalDAV is VEVENT-only, so VTODO tasks can't live there; this
talks to the separate Google Tasks REST API with its own OAuth2 scope via the same public-client
PKCE+loopback flow as `microsoft_oauth.rs` (GOA's Google accounts don't carry the Tasks scope).

**`microsoft_oauth.rs`** — GOA's Microsoft 365 provider only requests Graph scopes, which don't
authenticate to Exchange Online IMAP/SMTP (verified: a Graph-scoped token gets `NO AUTHENTICATE
failed`). Lookout runs its own public-client authcode+PKCE+loopback OAuth2 flow instead (the same
approach Thunderbird uses), persisting a refresh token under `$XDG_DATA_HOME/lookout/oauth/`.

**`graph_pin.rs`** — mirrors Lookout's IMAP-`\Flagged`-driven pin state to Outlook's own MAPI
`PR_RENEW_TIME` property via Microsoft Graph (write-only; reading real-Outlook-made pins back is
explicitly out of scope), since IMAP has no way to reach that property and EWS is being retired.

**`graph_mail.rs`** — syncs follow-up flags (item 1.16) with Outlook's own message `flag` on
Microsoft 365 through the `lookout-graph` `GraphClient`, once the account has granted Graph access
(Config's "Sync pins and flags with Outlook"). Writes follow the session's `FollowUpSet` event (so an
undo is mirrored too); reads are a snapshot of every flagged and recently completed message, taken on
connect, every 15 minutes and on F5, and handed to the session as
`ApplyRemoteMailProperties` (shared with categories, importance and Focused/Other). Due dates are
written as local midnight in the calendar's display zone.

**`follow_up.rs`** — the Flag menu's presets (Today, Tomorrow, This week, Next week, No date,
following the calendar's week start and work days), `FlagBucket` (the list's flag groups and the
Tasks view's order) and the due/banner/undo wording. The window wires it into the Flag ▾ split
button, the row's flag icon and due label, the "Follow up. Due by …" bar and Insert; the Tasks view's
"Flagged email" section (`tasks_view::set_flagged_mail`) lists open flags from `FlaggedMessages`.

**Smaller modules** (one line each): `ribbon.rs` — the shared ribbon component: `RibbonBand`/
`RibbonGroup`, icon+label dressing, Simplified/Classic layouts (`two_rows` for a grid of bare icons in Classic), `RibbonIcon` live glyphs and the
`RibbonOverflow` label-drop/More controller used by every module and the composer; `directory.rs` —
the shared `DirectoryBackend`/`DirectorySource` dispatcher (Graph GAL, LDAP and EDS) with query
debounce/prefix caching; `file_page.rs` — the File Backstage page and its embedded Options view;
`contact_picker.rs` — the compose "To" button's modal address-book picker (§8.5 above,
`compose.rs`), modeled on `identities.rs::show_manage_dialog`'s dialog skeleton; `reminders.rs` —
VALARM-driven desktop notifications, fire/snooze state in `ui_state_db`; `recipient_entry.rs` —
composer/attendee chip fields, with a plain-line mode retained for compatibility;
`attachment_preview/` — the in-app attachment preview (item 7.3), an `adw::Window` of its own:
`kind.rs` classifies a part, `dialog.rs` is the window, `poppler.rs` loads poppler-glib at runtime
(`dlopen`, so it is never a build dependency) and renders PDF pages on a thread per document, and
`office.rs` converts Office files to PDF with LibreOffice where it is installed and unsandboxed;
`signatures.rs`/`identities.rs`/`templates.rs` — Config editors writing through to `AppConfig`;
`categories.rs` — client-side category definitions (a `settings.json` list), applied server-side
as IMAP keywords and Graph `masterCategories`; `trusted_senders.rs` — remote-content trust dialog;
`task_editor.rs`/`tasks_view.rs` — VTODO editor, smart lists and grouped list;
`other_accounts.rs` — manual IMAP/SMTP account management, keyring-backed; `theme.rs` — bundled
named-color CSS theming, which also sets libadwaita's light/dark scheme (System, the default,
follows the desktop live); `background_image.rs` — window-background image persistence;
`shortcuts.rs` — keyboard shortcuts matched by physical keycode (layout-independent);
`context_menu.rs` — the shared context-menu builder (item 0.5): a declarative `MenuDescription`
compiled to a `gio::Menu` plus a `SimpleActionGroup` routed through one dispatch closure, used by
`folder_menu.rs`, `message_menu.rs` and `event_menu.rs`; `message_menu.rs` — the message context
menu (item 1.17): Outlook's entries and order, the enable rules (`message_menu_state`) and the
item → `MessageMenuAction` mapping, with `window/mail_actions.rs`'s
`open_message_menu`/`run_message_menu_action` running each action through the ribbon's helpers;
`conversation_view.rs` (+ `conversation_view.js`) — the reading pane's conversation view (item
1.7): a selected conversation header, or a message inside a conversation, shows every message as a
card in one WebView, beside the single-message "message" page. Each body is a sandboxed `srcdoc`
iframe carrying its sender's CSP; the only script is a trusted user script in its own world
(markup JavaScript stays off), which sizes the frames, toggles cards and posts clicks to
`window/conversation.rs`'s `handle_conversation_message`. `MessageListModel::reading_target` decides between the
two pages, and `Cache::conversation_members_in` adds the user's replies from Sent Items.
`window/undo.rs` works `UiState.undo_stack`, which holds the reversible-action
history (item 0.4): each destructive action records an `UndoEntry { id, description, inverse }`,
shows a bottom-left toast whose Undo button reverses exactly that entry, and is also undoable with
Ctrl+Z (`ACTION_UNDO`); entries expire with their toast and are capped by `MAX_UNDO_ENTRIES`.

### 8.6 Five persistence layers, deliberately kept separate

| Layer | File | Holds | Wiped by "Clear all caches"? |
|---|---|---|---|
| `lookout_mail::Cache` | `~/.cache/lookout/mail/<account>.sqlite3` | Synced IMAP/Graph data — mailboxes, envelopes, bodies, property overlays, FTS index, outbox, Graph Uidspace/cursors | Yes — disposable, re-fetchable |
| `lookout_dav::{CalendarCache,ContactsCache}` | `~/.cache/lookout/{calendar,contacts}/<account>.sqlite3` | Synced CalDAV/CardDAV data, tasks and the derived `event_search` index | Yes — disposable, re-fetchable |
| `ui_state_db.rs` | `~/.cache/lookout/ui-state.sqlite` | Starred contacts, reminder fire/snooze state, local tasks, trusted and blocked senders, ignored threads, folder expansion/preferences, recent folders/searches and the My Day pin set | **No** — UI-concern state, not re-fetchable from a server |
| `app_config.rs` | `~/.config/lookout/settings.json` | Structured config: identities, signatures and defaults, templates, rules, Quick Steps, saved searches, categories, automatic replies, folder-role overrides, webcal/other/shared accounts, shared calendars, calendar groups/hidden calendars, local task lists, directory opt-ins and LDAP directories, Graph-mail opt-in | No — user configuration |
| `settings.rs` | GSettings (`io.github.gavindi.Lookout` schema) | The schema's scalar/list preferences (91 keys at the time of writing): theme, layout, sort, prefetch tuning, ribbon, icon and feature toggles | No — user configuration |

This is the clearest architectural line in the app: a *cache* is disposable and always
re-derivable from a live server round trip; *state* (`ui_state_db`) and *config*
(`app_config`/GSettings) are not, and the "Clear all caches" action is scoped precisely to the
former. `ui_state_db`'s schema version bump wipes only `starred_contacts`; every other table
(reminders, local tasks, trust decisions, blocked senders, ignored threads, folder state,
recent items and My Day) is left untouched because none of it is recomputable.

Secrets never live in any of these files: GOA-account credentials come fresh from GOA per
connection; "other" accounts' and the AI assistant's API token live in the GNOME keyring via
Secret Service D-Bus; OAuth2 refresh tokens (Microsoft, Google Tasks) live in their own
`0600`-permissioned JSON files under `$XDG_DATA_HOME/lookout/oauth/`.

### 8.7 Notification / tray / launcher integration

`tray.rs` (StatusNotifierItem via `ksni`) and `launcher_entry.rs` (Unity/Ubuntu-dock
`LauncherEntry` badge) are both initialized in `main.rs` *before* the window exists, since they
need the worker's tokio reactor for their D-Bus registration. `mail_notifications.rs` registers
`app.raise-window`/`app.open-mailbox` GActions once, then fires/withdraws per-mailbox new-mail
notifications from inside the mail event loop. All three converge on one repaint choke point,
`refresh_unread_indicators`, called whenever folder/message state changes.

## 9. AI assistant pipeline ("Lookout" tab)

**Protocol**: OpenAI-compatible chat completions (`assistant.rs`). The API base URL is a GSettings
string; the API token lives in the GNOME keyring (never in dconf/settings.json). `chat_completions`
is one raw `POST {base}/chat/completions` round trip with a five-minute per-round-trip timeout — a
request may itself be an LLM-internal multi-step answer.

**Tool-calling** (`assistant_tools.rs`) is OpenAI-style function calling over the app's **own local
data only** — SQLite caches + FTS5 index per mail account, CardDAV/Graph contact snapshots, the
merged task set — no live IMAP/CalDAV/Graph traffic is ever triggered by a tool call, and nothing
leaves the machine beyond the request the prompt itself provokes. Six read-only tools are exposed:
`recent_emails`, `search_emails` (FTS over subject/sender/recipients/body), `top_contacts`,
`list_contacts`, `list_tasks`, `upcoming_events`. **No write/compose/send tool exists** — the
assistant cannot take action, only answer from local data.

The agentic loop (`chat_with_tools`) runs up to 8 turns: POST with `tools`/`tool_choice: "auto"`;
if the reply carries no `tool_calls`, its `content` is the final answer; otherwise each tool call
is executed (on the blocking pool) and fed back as a `{role: "tool", ...}` message — a **failed
tool call becomes a JSON error payload returned to the model**, not an aborted conversation, so it
can retry with narrower parameters. Exceeding the turn limit is an explicit error.

**Rendering** (`lookout_view.rs`): replies render through a hand-rolled markdown-to-HTML pass over
fully-escaped text (headings, bold/italic/code, fenced code blocks, links, images, lists), with one
deliberate passthrough — a fenced block tagged ` ```html ` is inserted verbatim, letting the
assistant embed inline SVG/tables that markdown can't express, still constrained by the reading
surface's CSP. Replies are split into visual "cards" on each top-level heading
(`chat_reply_cards_html`) and loaded into a `webkit::WebView` (`chat_output`) with JS disabled.

**Chat links** (`chat_links.rs`): a custom `lookout-action:` URI scheme lets a reply deep-link to
a message or event. Message links deliberately use a short `<uid>:<mailbox>` payload rather than
JSON — an LLM has to reproduce the URI byte-for-byte, and a long percent-encoded JSON blob is far
more likely to get mangled by the model than a short delimited pair.

## 10. Build, packaging, and CI

- **`build.sh`** (repo root) — thin wrapper: `cargo build --workspace` (release by default),
  optionally `cargo deb --no-build -p lookout-app` for a `.deb`, with `SOURCE_DATE_EPOCH` pinned to
  the last git commit's timestamp for reproducibility.
- **Packaging manifests** live alongside the crates: `source/Cargo.toml`'s `[package.metadata.deb]`
  and `[package.metadata.generate-rpm]` (both driven off `crates/app/Cargo.toml`), `source/
  snapcraft.yaml` (Snap), `source/flatpak/io.github.gavindi.Lookout.json` (Flatpak, built by CI).
  All four package the same runtime dependencies: GTK4 ≥4.14, libadwaita ≥1.5, WebKitGTK 6.0,
  GLib.
- **App metadata** under `source/data/`: the `.desktop` file, AppStream `metainfo.xml` (release
  history — the same one this repo's `CHANGELOG.md` entries get mirrored into), the GSettings
  schema (`gschema/io.github.gavindi.Lookout.gschema.xml`, defining every key `settings.rs`
  reads), icons, and the compiled GResource bundle (themes, bundled artwork) that `main.rs`
  registers at startup via `resources::register`.
- **`source/test-fixtures/`** — sample `.eml`/`.ics` files used by tests and the debug "Open .eml"
  viewer.
- **CI** (`.github/workflows/ci.yml`, `release.yml`) — builds, clippy (`-D warnings`), and tests
  the workspace with the crate's actual feature set (not `--all-features`, which would force-
  enable `async-imap`'s mutually-exclusive `runtime-tokio`/`runtime-async-std` features
  simultaneously); a `greenmail` job runs `lookout-mail`'s IMAP integration test against a real
  ephemeral IMAP/SMTP server in a container.

## 11. Where to look for common tasks

| Task | Start here |
|---|---|
| Add an IMAP command/event | `crates/mail/src/session.rs` — extend `AccountCommand`/`AccountEvent`, dispatch in `connect_and_run`'s `match`, handle in `window/connect.rs`'s account event loop |
| Add a CalDAV command/event | `crates/core/src/calendar_protocol.rs` (`CalendarCommand`/`CalendarSessionEvent`), then `crates/dav/src/session.rs` and `window/connect.rs` |
| Add a Graph command/event | `crates/graph/src/{calendar,contacts,todo,mail}/session.rs` (or the corresponding `*Client`), reusing `lookout_core` types and the actor's channel pair |
| Add a cached field to a message | `crates/core/src/email.rs` (`EmailSummary`/`EmailBody`, remember `#[serde(default)]`), bump `ENVELOPE_CACHE_VERSION`/`BODY_CACHE_VERSION` in `crates/mail/src/cache.rs` if the shape changes incompatibly |
| Add a cached field to an event/task | `crates/core/src/calendar.rs`, then bump `CALENDAR_CACHE_VERSION` in `crates/dav/src/cache.rs` if the stored JSON shape changes incompatibly |
| Add a Settings toggle | `crates/app/src/settings.rs` (GSettings key) + the app's `data/gschema/*.xml` + wire it into `config_view.rs`/`build_window` |
| Add a UI-persisted (non-cache) preference | `crates/app/src/ui_state_db.rs` if it's per-item state, `app_config.rs` if it's structured config |
| Add a ribbon control | `crates/app/src/ribbon.rs` (`RibbonBand`/`RibbonGroup`), then dress the already-wired widget in `window.rs` or `compose.rs`; keep the existing handler and let `RibbonOverflow` handle narrowing |
| Add a directory backend | `crates/app/src/directory.rs` (`DirectoryBackend`/`DirectorySource`) and wire it into the composer, picker and People search |
| Add an EDS source kind | `crates/eds/src/` and `crates/app/src/eds_directory.rs`; keep `Eds::connect` lazy and failures as "no hits" |
| Add an AI assistant tool | `crates/app/src/assistant_tools.rs` — `tool_definitions()` + a branch in `execute_tool()`, keep it read-only over local caches |
| Add a new pane/module to the shell | `crates/app/src/window.rs`'s `build_window` (`root_stack` + nav rail wiring), following the data-in/widget-out convention (`calendar_view.rs`/`folder_tree.rs`/`config_view.rs` are the cleanest examples) |
