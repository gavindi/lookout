//! How the session behaves when a user action arrives while it is busy,
//! against a small in-process IMAP server. The server logs every command with
//! the folder that was SELECTed, and calls a hook as each one arrives and
//! before answering it - so a test can queue an action at an exact point of a
//! sync instead of racing it.

use super::*;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// What the hook wants done with the command it was shown.
enum Reply {
    Answer,
    /// Drop the connection instead, as a network that went away would.
    HangUp,
}

type Hook = Box<dyn FnMut(&str, &str) -> Reply + Send>;

#[derive(Default)]
struct Server {
    capabilities: &'static str,
    /// Folder → uid → whether it's read.
    folders: BTreeMap<&'static str, BTreeMap<u32, bool>>,
    /// `(selected folder, command)`, without the tag.
    log: Vec<(String, String)>,
    hook: Option<Hook>,
}

fn role_attribute(folder: &str) -> &'static str {
    match folder {
        "Trash" => "\\Trash",
        "Archive" => "\\Archive",
        _ => "\\HasNoChildren",
    }
}

/// The uids of `have` named by an IMAP set such as `1:5,9,12:*`.
fn in_set(set: &str, have: &[u32]) -> Vec<u32> {
    let bound = |s: &str| if s == "*" { u32::MAX } else { s.parse().unwrap() };
    let ranges: Vec<(u32, u32)> = set
        .split(',')
        .map(|part| part.split_once(':').map_or_else(|| (bound(part), bound(part)), |(a, b)| (bound(a), bound(b))))
        .collect();
    have.iter().copied().filter(|n| ranges.iter().any(|(a, b)| (a..=b).contains(&n))).collect()
}

fn fetch_line(seq: usize, uid: u32, seen: bool, items: &str) -> String {
    let mut out = format!("* {seq} FETCH (UID {uid} FLAGS ({}) MODSEQ (1)", if seen { "\\Seen" } else { "" });
    if items.contains("ENVELOPE") {
        out += &format!(
            " RFC822.SIZE 100 INTERNALDATE \"01-Jan-2026 00:00:00 +0000\" ENVELOPE (\"Thu, 1 Jan 2026 00:00:00 +0000\" \"m{uid}\" \
             ((\"A\" NIL \"a\" \"x.org\")) NIL NIL ((\"B\" NIL \"b\" \"x.org\")) NIL NIL NIL \"<{uid}@x.org>\")"
        );
    }
    if items.contains("BODYSTRUCTURE") {
        out += " BODYSTRUCTURE (\"TEXT\" \"PLAIN\" (\"CHARSET\" \"utf-8\") NIL NIL \"7BIT\" 5 1)";
    }
    let mut rest = items;
    while let Some(start) = rest.find("BODY.PEEK[") {
        rest = &rest[start + "BODY.PEEK[".len()..];
        let (section, after) = rest.split_once(']').unwrap();
        let content = if section.starts_with("HEADER") {
            "Subject: hello\r\n\r\n"
        } else if section.is_empty() {
            "Subject: hello\r\n\r\nhello"
        } else {
            "hello"
        };
        let origin = if after.starts_with('<') { "<0>" } else { "" };
        out += &format!(" BODY[{section}]{origin} {{{}}}\r\n{content}", content.len());
        rest = after;
    }
    out + ")\r\n"
}

impl Server {
    fn status(&self, folder: &str) -> String {
        let messages = &self.folders[folder];
        let unseen = messages.values().filter(|seen| !**seen).count();
        let next = messages.keys().max().copied().unwrap_or(0) + 1;
        format!("* STATUS \"{folder}\" (MESSAGES {} UNSEEN {unseen} UIDNEXT {next} UIDVALIDITY 1)\r\n", messages.len())
    }

    /// The untagged part of the answer, plus the tagged OK's text.
    fn answer(&mut self, selected: &mut String, command: &str) -> (String, String) {
        let ok = |untagged: String| (untagged, "OK done".to_string());
        let folder_named = |text: &str, folders: &BTreeMap<&'static str, BTreeMap<u32, bool>>| *folders.keys().find(|f| text.contains(**f)).unwrap();
        let mut words = command.split(' ');
        match (words.next().unwrap(), command) {
            ("CAPABILITY", _) => ok(format!("* CAPABILITY {}\r\n", self.capabilities)),
            ("LIST", _) => ok(self.folders.keys().map(|f| format!("* LIST ({}) \"/\" \"{f}\"\r\n", role_attribute(f))).collect()),
            ("STATUS", _) => ok(self.status(folder_named(command, &self.folders))),
            ("SELECT", _) => {
                let folder = folder_named(command, &self.folders);
                *selected = folder.to_string();
                let messages = &self.folders[folder];
                let next = messages.keys().max().copied().unwrap_or(0) + 1;
                ok(format!(
                    "* {} EXISTS\r\n* OK [UIDVALIDITY 1] ok\r\n* OK [UIDNEXT {next}] ok\r\n* OK [HIGHESTMODSEQ 1] ok\r\n* OK [PERMANENTFLAGS (\\Seen \\*)] ok\r\n",
                    messages.len()
                ))
            }
            ("FETCH", _) => {
                let set = words.next().unwrap();
                let messages = &self.folders[selected.as_str()];
                let sequence: Vec<u32> = (1..=messages.len() as u32).collect();
                let wanted = in_set(set, &sequence);
                // Nothing here ever changes flags behind the client's back,
                // so a delta only has new messages to report - none.
                if command.contains("CHANGEDSINCE") {
                    return ok(String::new());
                }
                let rows: Vec<(u32, bool)> = messages.iter().map(|(uid, seen)| (*uid, *seen)).collect();
                ok(wanted
                    .into_iter()
                    .map(|n| fetch_line(n as usize, rows[n as usize - 1].0, rows[n as usize - 1].1, command))
                    .collect())
            }
            ("UID", _) => {
                let verb = words.next().unwrap();
                let set = words.next().unwrap_or_default().to_string();
                let uids: Vec<u32> = self.folders[selected.as_str()].keys().copied().collect();
                match verb {
                    "SEARCH" => ok(format!("* SEARCH {}\r\n", uids.iter().map(u32::to_string).collect::<Vec<_>>().join(" "))),
                    "FETCH" => {
                        let wanted: HashSet<u32> = in_set(&set, &uids).into_iter().collect();
                        let messages = &self.folders[selected.as_str()];
                        ok(messages
                            .iter()
                            .enumerate()
                            .filter(|(_, (uid, _))| wanted.contains(uid))
                            .map(|(i, (uid, seen))| fetch_line(i + 1, *uid, *seen, command))
                            .collect())
                    }
                    "STORE" => {
                        for uid in in_set(&set, &uids) {
                            self.folders.get_mut(selected.as_str()).unwrap().insert(uid, command.contains("+FLAGS"));
                        }
                        ok(String::new())
                    }
                    "MOVE" => {
                        let target = folder_named(command, &self.folders);
                        for uid in in_set(&set, &uids) {
                            let seen = self.folders.get_mut(selected.as_str()).unwrap().remove(&uid).unwrap();
                            let destination = self.folders.get_mut(target).unwrap();
                            let next = destination.keys().max().copied().unwrap_or(0) + 1;
                            destination.insert(next, seen);
                        }
                        ok(String::new())
                    }
                    other => panic!("the test server doesn't know UID {other}"),
                }
            }
            _ => ok(String::new()),
        }
    }
}

async fn serve(server: Arc<Mutex<Server>>, stream: tokio::net::TcpStream) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    reader.get_mut().write_all(b"* OK ready\r\n").await?;
    let mut selected = String::new();
    let mut idle_tag: Option<String> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        let line = line.trim_end();
        let (tag, command) = match idle_tag.take() {
            Some(tag) => (tag, line.to_string()),
            None => {
                let (tag, command) = line.split_once(' ').unwrap();
                (tag.to_string(), command.to_string())
            }
        };
        let reply = {
            let mut server = server.lock().unwrap();
            server.log.push((selected.clone(), command.clone()));
            let mut hook = server.hook.take();
            let wanted = hook.as_mut().map_or(Reply::Answer, |hook| hook(&selected, &command));
            server.hook = hook;
            match wanted {
                Reply::HangUp => return Ok(()),
                Reply::Answer if command == "IDLE" => {
                    idle_tag = Some(tag);
                    "+ idling\r\n".to_string()
                }
                Reply::Answer => {
                    let (untagged, status) = server.answer(&mut selected, &command);
                    format!("{untagged}{tag} {status}\r\n")
                }
            }
        };
        reader.get_mut().write_all(reply.as_bytes()).await?;
    }
}

struct Password;

#[async_trait::async_trait]
impl CredentialProvider for Password {
    async fn imap_credential(&self) -> std::result::Result<Credential, String> {
        Ok(Credential::Password("secret".into()))
    }
    async fn smtp_credential(&self) -> std::result::Result<Credential, String> {
        Ok(Credential::Password("secret".into()))
    }
}

struct Rig {
    server: Arc<Mutex<Server>>,
    account: AccountId,
    commands: CommandSender,
    events: async_channel::Receiver<AccountEvent>,
    seen: Vec<AccountEvent>,
    _offline: tokio::sync::watch::Sender<bool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.tasks.iter().for_each(tokio::task::JoinHandle::abort);
    }
}

impl Rig {
    /// Starts a session against a server holding `folders` (name → how many
    /// messages). `hook` gets the command sender to queue actions with.
    async fn start(capabilities: &'static str, folders: &[(&'static str, u32)], hook: impl FnOnce(CommandSender, AccountId) -> Option<Hook>) -> Self {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let account = AccountId(format!(
            "interrupt-test-{}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_micros(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let (background, background_rx) = async_channel::unbounded();
        let (interactive, interactive_rx) = async_channel::unbounded();
        let commands = CommandSender::new(background, interactive);
        let server = Arc::new(Mutex::new(Server {
            capabilities,
            folders: folders.iter().map(|(name, count)| (*name, (1..=*count).map(|uid| (uid, false)).collect())).collect(),
            log: Vec::new(),
            hook: hook(commands.clone(), account.clone()),
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = crate::EndpointConfig {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
            security: Security::Plain,
            username: "user".into(),
        };
        let accepting = tokio::spawn({
            let server = server.clone();
            async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let server = server.clone();
                    tokio::spawn(async move {
                        let _ = serve(server, stream).await;
                    });
                }
            }
        });
        let config = AccountConfig {
            account_id: account.clone(),
            display_name: "Test".into(),
            email: "b@x.org".into(),
            mention_addresses: Vec::new(),
            mention_names: Vec::new(),
            local_focus_enabled: false,
            local_focus_contacts: Vec::new(),
            imap: endpoint.clone(),
            smtp: endpoint,
        };
        let (events_tx, events) = async_channel::unbounded();
        let (offline, offline_rx) = tokio::sync::watch::channel(false);
        let session = tokio::spawn(run_account_session(config, Arc::new(Password), background_rx, interactive_rx, events_tx, offline_rx));
        Rig {
            server,
            account,
            commands,
            events,
            seen: Vec::new(),
            _offline: offline,
            tasks: vec![accepting, session],
        }
    }

    fn mailbox(&self, name: &str) -> MailboxId {
        MailboxId::new(&self.account, name)
    }

    /// Collects events until `done` holds for everything seen so far.
    async fn until(&mut self, what: &str, done: impl Fn(&[AccountEvent]) -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while !done(&self.seen) {
            match tokio::time::timeout_at(deadline, self.events.recv()).await {
                Ok(Ok(event)) => self.seen.push(event),
                _ => panic!("timed out waiting for {what}; server log: {:#?}", self.short_log()),
            }
        }
    }

    /// Waits until the session has had nothing to do for a moment.
    async fn settle(&mut self) {
        while let Ok(Ok(event)) = tokio::time::timeout(Duration::from_millis(1500), self.events.recv()).await {
            self.seen.push(event);
        }
    }

    fn short_log(&self) -> Vec<String> {
        let server = self.server.lock().unwrap();
        server
            .log
            .iter()
            .map(|(folder, command)| format!("[{folder}] {}", command.chars().take(90).collect::<String>()))
            .collect()
    }

    fn log(&self) -> Vec<(String, String)> {
        self.server.lock().unwrap().log.clone()
    }

    fn uids(&self, folder: &str) -> Vec<u32> {
        self.server.lock().unwrap().folders[folder].keys().copied().collect()
    }

    fn set_hook(&self, hook: Hook) {
        self.server.lock().unwrap().hook = Some(hook);
    }
}

fn delete(account: &AccountId, folder: &str, uid: u32) -> AccountCommand {
    AccountCommand::MoveMessages {
        mailbox: MailboxId::new(account, folder),
        uids: vec![Uid(uid)],
        role: MailboxRole::Trash,
    }
}

/// A hook that sends `actions` when the first command matching `at` arrives.
fn send_at(at: fn(&str, &str) -> bool, commands: CommandSender, actions: Vec<AccountCommand>) -> Hook {
    let mut actions = Some(actions);
    Box::new(move |selected, command| {
        if actions.is_some() && at(selected, command) {
            for action in actions.take().unwrap() {
                commands.send_blocking(action).unwrap();
            }
        }
        Reply::Answer
    })
}

fn is_envelope_fetch(selected: &str, command: &str) -> bool {
    selected == "INBOX" && command.starts_with("UID FETCH") && command.contains("ENVELOPE")
}

fn listed(events: &[AccountEvent], mailbox: &MailboxId, count: usize) -> bool {
    events
        .iter()
        .any(|e| matches!(e, AccountEvent::MessagesUpdated { mailbox: m, messages } if m == mailbox && messages.len() == count))
}

const PLAIN: &str = "IMAP4rev1 MOVE UIDPLUS";
const CONDSTORE: &str = "IMAP4rev1 MOVE UIDPLUS CONDSTORE ENABLE";

/// A delete during a big folder's first sync goes out between two of the
/// sync's requests. The sync then finishes with every other message, without
/// fetching anything twice, and without turning into a delta.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_interrupts_a_first_sync_which_then_finishes() {
    let mut rig = Rig::start(CONDSTORE, &[("INBOX", 1200), ("Trash", 0)], |commands, account| {
        let action = delete(&account, "INBOX", 1200);
        Some(send_at(is_envelope_fetch, commands, vec![action]))
    })
    .await;
    let inbox = rig.mailbox("INBOX");
    rig.until("the finished sync", |events| listed(events, &inbox, 1199)).await;

    let log = rig.log();
    let moved = log.iter().position(|(_, c)| c.starts_with("UID MOVE 1200 ")).expect("the delete was sent");
    let fetches: Vec<usize> = (0..log.len()).filter(|i| is_envelope_fetch(&log[*i].0, &log[*i].1)).collect();
    assert_eq!(fetches.len(), 3, "each chunk fetched once: {:#?}", rig.short_log());
    assert!(
        fetches[0] < moved && moved < fetches[1],
        "the delete went out after the chunk in flight: {:#?}",
        rig.short_log()
    );
    assert!(
        !log.iter().any(|(_, c)| c.contains("CHANGEDSINCE")),
        "a resumed full sync stays full: {:#?}",
        rig.short_log()
    );
    assert!(!rig.seen.iter().any(|e| matches!(e, AccountEvent::NewMailArrived { .. })), "a first sync isn't new mail");
}

/// The sync after an action can stop before it has SELECTed anything, leaving
/// the session on the action's folder. The next action must notice.
#[tokio::test(flavor = "multi_thread")]
async fn an_action_after_an_unstarted_sync_acts_on_its_own_folder() {
    let mut rig = Rig::start(PLAIN, &[("INBOX", 5), ("Archive", 5), ("Trash", 0)], |_, _| None).await;
    rig.settle().await;
    let second = delete(&rig.account, "INBOX", 3);
    rig.set_hook(send_at(|_, command| command == "DONE", rig.commands.clone(), vec![second]));
    rig.commands.send(delete(&rig.account, "Archive", 2)).await.unwrap();
    rig.settle().await;
    assert_eq!(rig.uids("Archive"), [1, 3, 4, 5], "{:#?}", rig.short_log());
    assert_eq!(rig.uids("INBOX"), [1, 2, 4, 5], "{:#?}", rig.short_log());
}

/// Rules and notifications run once per new message, however often the sync
/// that found it was interrupted.
#[tokio::test(flavor = "multi_thread")]
async fn new_mail_is_announced_once_across_interruptions() {
    let mut rig = Rig::start(PLAIN, &[("INBOX", 3), ("Trash", 0)], |_, _| None).await;
    rig.settle().await;
    rig.seen.clear();
    rig.server.lock().unwrap().folders.get_mut("INBOX").unwrap().extend((4..=1203).map(|uid| (uid, false)));
    // Mark a message read at every single envelope and body request.
    let (commands, inbox) = (rig.commands.clone(), rig.mailbox("INBOX"));
    let mut left = 6;
    rig.set_hook(Box::new(move |selected, command| {
        if selected == "INBOX" && command.starts_with("UID FETCH") && left > 0 {
            left -= 1;
            let action = AccountCommand::StoreFlags {
                mailbox: inbox.clone(),
                uid: Uid(1),
                add: vec![SystemFlagBit::Seen],
                remove: Vec::new(),
            };
            commands.send_blocking(action).unwrap();
        }
        Reply::Answer
    }));
    rig.commands.send(AccountCommand::Refresh).await.unwrap();
    let inbox = rig.mailbox("INBOX");
    rig.until("the new mail", |events| listed(events, &inbox, 1203)).await;
    rig.settle().await;

    let mut arrived: Vec<u32> = Vec::new();
    for event in &rig.seen {
        if let AccountEvent::NewMailArrived { messages, .. } = event {
            arrived.extend(messages.iter().map(|m| m.uid.0));
        }
    }
    assert_eq!(arrived, (4..=1203).collect::<Vec<u32>>());
    let stores = rig.log().iter().filter(|(_, c)| c.starts_with("UID STORE 1 ")).count();
    assert_eq!(stores, 6, "every action ran: {:#?}", rig.short_log());
    // The bodies fetched ahead survive the interruptions too.
    let bodies: HashSet<u32> = rig
        .seen
        .iter()
        .filter_map(|e| match e {
            AccountEvent::BodyFetched { uid, .. } => Some(uid.0),
            _ => None,
        })
        .collect();
    assert_eq!(bodies.len(), INLINE_BODY_FETCH_LIMIT, "{:#?}", rig.short_log());
}

/// Five deletes in a row are five moves and one resync, not five of each.
#[tokio::test(flavor = "multi_thread")]
async fn a_burst_of_deletes_resyncs_once() {
    let mut rig = Rig::start(PLAIN, &[("INBOX", 20), ("Trash", 0)], |_, _| None).await;
    rig.settle().await;
    rig.server.lock().unwrap().log.clear();
    let rest = (2..=5).map(|uid| delete(&rig.account, "INBOX", uid)).collect();
    rig.set_hook(send_at(|_, command| command == "DONE", rig.commands.clone(), rest));
    rig.commands.send(delete(&rig.account, "INBOX", 1)).await.unwrap();
    rig.settle().await;

    assert_eq!(rig.uids("INBOX"), (6..=20).collect::<Vec<u32>>());
    let log = rig.log();
    let moves: Vec<usize> = (0..log.len()).filter(|i| log[*i].1.starts_with("UID MOVE")).collect();
    assert_eq!(moves.len(), 5);
    // Each move checks that its message really left; nothing else gets in.
    let between = &log[moves[0]..moves[4]];
    assert!(
        between.iter().all(|(_, c)| c.starts_with("UID MOVE") || c.starts_with("UID SEARCH UID")),
        "only the moves themselves: {:#?}",
        rig.short_log()
    );
    let syncs = log.iter().filter(|(folder, c)| folder == "INBOX" && c.starts_with("FETCH") && c.contains("FLAGS")).count();
    assert_eq!(syncs, 1, "{:#?}", rig.short_log());
}

/// An idle connection that has silently died only shows it when a command
/// needs it. The command must survive to the reconnect.
#[tokio::test(flavor = "multi_thread")]
async fn an_action_that_finds_the_connection_dead_runs_after_the_reconnect() {
    let mut rig = Rig::start(PLAIN, &[("INBOX", 5), ("Trash", 0)], |_, _| None).await;
    rig.settle().await;
    // Down for the reconnect's first login as well.
    let mut failures = 2;
    rig.set_hook(Box::new(move |_, command| {
        if failures > 0 && (command == "DONE" || command.starts_with("LOGIN")) {
            failures -= 1;
            return Reply::HangUp;
        }
        Reply::Answer
    }));
    rig.commands.send(delete(&rig.account, "INBOX", 4)).await.unwrap();
    let inbox = rig.mailbox("INBOX");
    rig.until("the delete", |events| listed(events, &inbox, 4)).await;
    assert_eq!(rig.uids("INBOX"), [1, 2, 3, 5]);
}

/// Leaving a folder whose sync was interrupted tells the app, which otherwise
/// thinks the folder is still being synced and never asks again.
#[tokio::test(flavor = "multi_thread")]
async fn leaving_an_interrupted_folder_abandons_its_sync() {
    let mut rig = Rig::start(PLAIN, &[("INBOX", 1200), ("Archive", 5), ("Trash", 0)], |commands, account| {
        let open = AccountCommand::SyncMailbox(MailboxId::new(&account, "Archive"));
        Some(send_at(is_envelope_fetch, commands, vec![open]))
    })
    .await;
    let (inbox, archive) = (rig.mailbox("INBOX"), rig.mailbox("Archive"));
    rig.until("the other folder", |events| listed(events, &archive, 5)).await;
    assert!(rig.seen.iter().any(|e| matches!(e, AccountEvent::MailboxSyncAbandoned { mailbox } if *mailbox == inbox)));
    assert!(!listed(&rig.seen, &inbox, 1200));
    rig.commands.send(AccountCommand::SyncMailbox(inbox.clone())).await.unwrap();
    rig.until("the first folder again", |events| listed(events, &inbox, 1200)).await;
}

#[tokio::test]
async fn commands_are_routed_by_whether_the_user_is_waiting() {
    let (background, background_rx) = async_channel::unbounded();
    let (interactive, interactive_rx) = async_channel::unbounded();
    let sender = CommandSender::new(background, interactive);
    let account = AccountId("a".into());
    let inbox = MailboxId::new(&account, "INBOX");
    sender.send(AccountCommand::Refresh).await.unwrap();
    sender.send(delete(&account, "INBOX", 1)).await.unwrap();
    sender.send(AccountCommand::CancelOutbox { id: 1 }).await.unwrap();
    let undo = AccountCommand::RevertMove {
        moved_from: inbox.clone(),
        moved_to: MailboxId::new(&account, "Trash"),
        uids: vec![Uid(1)],
    };
    sender.send(undo).await.unwrap();
    assert!(matches!(interactive_rx.try_recv(), Ok(AccountCommand::MoveMessages { .. })));
    assert!(matches!(interactive_rx.try_recv(), Ok(AccountCommand::RevertMove { .. })), "an undo stays behind its move");
    assert!(interactive_rx.is_empty());
    assert!(matches!(background_rx.try_recv(), Ok(AccountCommand::Refresh)));
    assert!(matches!(background_rx.try_recv(), Ok(AccountCommand::CancelOutbox { .. })));
}

#[test]
fn sequence_ranges_cover_everything_once() {
    assert_eq!(sequence_ranges(1, 0, 10), ["1:*"]);
    assert_eq!(sequence_ranges(1, 10, 10), ["1:*"]);
    assert_eq!(sequence_ranges(1, 11, 10), ["1:10", "11:*"]);
    assert_eq!(sequence_ranges(5, 25, 10), ["5:14", "15:24", "25:*"]);
}
