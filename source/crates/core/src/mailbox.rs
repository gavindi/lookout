/// Copyright (C) <2026>  <Gavin Graham & Contributors>
/// Software released under the GPL3 license
use crate::ids::{AccountId, MailboxId, UidValidity};

/// The special-use role of a mailbox, derived from `LIST (SPECIAL-USE)` attributes
/// with a name-heuristic fallback when the server doesn't advertise RFC 6154.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MailboxRole {
    Inbox,
    Sent,
    Drafts,
    Trash,
    Junk,
    Archive,
    Custom,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Mailbox {
    pub id: MailboxId,
    pub account_id: AccountId,
    /// Display name (the final path segment, decoded from IMAP modified UTF-7).
    pub name: String,
    pub parent: Option<MailboxId>,
    /// The server's hierarchy delimiter for this mailbox (commonly `/` or `.`).
    pub delimiter: char,
    pub role: MailboxRole,
    pub uidvalidity: UidValidity,
    pub uidnext: u32,
    /// Present iff the server advertises CONDSTORE/QRESYNC; enables cheap
    /// incremental resync via `CHANGEDSINCE` instead of a full re-fetch.
    pub highest_modseq: Option<u64>,
    pub total: u32,
    pub unread: u32,
    /// Raw IMAP mailbox flags (e.g. `\Noselect`, `\HasChildren`).
    pub flags: Vec<String>,
    pub subscribed: bool,
}

/// The conventional display spelling for a mailbox name. IMAP canonicalizes
/// its special mailbox to "INBOX" (RFC 3501), but clients show it in title
/// case, so `"INBOX"` renders as `"Inbox"` while every other name passes
/// through untouched.
pub fn display_name(name: &str) -> String {
    if name.eq_ignore_ascii_case("INBOX") {
        "Inbox".to_string()
    } else {
        name.to_string()
    }
}

/// Outlook's spelling for a well-known folder role, used when the user hasn't
/// asked to see the server's own folder names (UX-03). `None` for a custom
/// folder, which always keeps its own name.
pub fn role_display_name(role: MailboxRole) -> Option<&'static str> {
    match role {
        MailboxRole::Inbox => Some("Inbox"),
        MailboxRole::Sent => Some("Sent Items"),
        MailboxRole::Drafts => Some("Drafts"),
        MailboxRole::Trash => Some("Deleted Items"),
        MailboxRole::Junk => Some("Junk Email"),
        MailboxRole::Archive => Some("Archive"),
        MailboxRole::Custom => None,
    }
}

/// The name to show for a mailbox: its role's well-known spelling unless
/// `use_server_names` is set, in which case the server's own name is shown
/// (with `INBOX` still title-cased). Custom folders always keep their name.
pub fn display_name_for(name: &str, role: MailboxRole, use_server_names: bool) -> String {
    if use_server_names {
        return display_name(name);
    }
    role_display_name(role).map(str::to_string).unwrap_or_else(|| display_name(name))
}

/// Guesses a [`MailboxRole`] from a folder's display name when the server
/// doesn't advertise `SPECIAL-USE` attributes. Case-insensitive, matches the
/// common names used by Gmail, Outlook/Exchange, Dovecot, and other major
/// IMAP servers - note providers disagree even on the base concept ("Trash"
/// vs Gmail's "Bin" vs Outlook's "Deleted Items"), so every spelling they use
/// needs an entry here.
///
/// This is only a fallback; the result should be user-overridable and the
/// override persisted (see the Folders settings tab in the roadmap).
pub fn guess_role_from_name(name: &str) -> MailboxRole {
    match name.to_ascii_lowercase().as_str() {
        "inbox" => MailboxRole::Inbox,
        "sent" | "sent items" | "sent mail" | "sent messages" => MailboxRole::Sent,
        "drafts" | "draft" => MailboxRole::Drafts,
        "trash" | "bin" | "recycle bin" | "deleted" | "deleted items" | "deleted messages" => MailboxRole::Trash,
        "junk" | "spam" | "junk e-mail" | "bulk mail" => MailboxRole::Junk,
        "archive" | "all mail" => MailboxRole::Archive,
        _ => MailboxRole::Custom,
    }
}

/// The role a mailbox's own `LIST` attributes give it, if any: the RFC 6154
/// special-use names (`\Sent`, `\Drafts`, `\Trash`, `\Junk`, `\Archive`,
/// `\All`) plus the older XLIST spellings some servers still send (`\Inbox`,
/// `\Spam`, `\AllMail`). Case-insensitive, since attribute names are atoms.
/// `\Flagged` and `\Important` are virtual views, not roles.
pub fn special_use_role(attrs: &[String]) -> Option<MailboxRole> {
    attrs.iter().find_map(|attr| match attr.to_ascii_lowercase().as_str() {
        "\\inbox" => Some(MailboxRole::Inbox),
        "\\sent" => Some(MailboxRole::Sent),
        "\\drafts" => Some(MailboxRole::Drafts),
        "\\trash" => Some(MailboxRole::Trash),
        "\\junk" | "\\spam" => Some(MailboxRole::Junk),
        "\\archive" | "\\all" | "\\allmail" => Some(MailboxRole::Archive),
        _ => None,
    })
}

/// Parses the `\SpecialUse` attribute names returned by `LIST (SPECIAL-USE)`
/// (RFC 6154) into a role, falling back to a name guess if none apply.
pub fn role_from_special_use(attrs: &[String], name: &str) -> MailboxRole {
    special_use_role(attrs).unwrap_or_else(|| guess_role_from_name(name))
}

/// Settles one account's listed roles so a name guess never doubles up a
/// role. `attributed[i]` says whether `mailboxes[i]`'s role came from the
/// server's own attributes; those always stand, as does the `INBOX` path
/// for Inbox. A role guessed from a folder's name is dropped (the folder
/// becomes [`MailboxRole::Custom`] and keeps its own name) when an
/// attributed folder already holds it, or when another guess got there
/// first - the shallowest path, then the earliest in `LIST` order.
///
/// Without this, a Gmail label called "Sent" or "Trash" was given the same
/// role as `[Gmail]/Sent Mail` or `[Gmail]/Trash`, both were shown as "Sent
/// Items" / "Deleted Items", and whichever was listed first became the
/// target for sent copies and deletes.
pub fn settle_roles(mailboxes: &mut [Mailbox], attributed: &[bool]) {
    debug_assert_eq!(mailboxes.len(), attributed.len());
    let path = |m: &Mailbox| -> String {
        let prefix = format!("{}:", m.account_id.0);
        m.id.0.strip_prefix(&prefix).unwrap_or(&m.id.0).to_string()
    };
    let authoritative = |i: usize, m: &Mailbox| -> bool { attributed.get(i).copied().unwrap_or(false) || (m.role == MailboxRole::Inbox && path(m).eq_ignore_ascii_case("INBOX")) };
    let mut claimed: Vec<MailboxRole> = Vec::new();
    let mut guessed: Vec<(usize, usize)> = Vec::new();
    for (i, m) in mailboxes.iter().enumerate() {
        if m.role == MailboxRole::Custom {
            continue;
        }
        if authoritative(i, m) {
            if !claimed.contains(&m.role) {
                claimed.push(m.role);
            }
        } else {
            guessed.push((path(m).matches(m.delimiter).count(), i));
        }
    }
    guessed.sort();
    for (_, i) in guessed {
        let role = mailboxes[i].role;
        if claimed.contains(&role) {
            mailboxes[i].role = MailboxRole::Custom;
        } else {
            claimed.push(role);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guesses_common_role_names_case_insensitively() {
        assert_eq!(guess_role_from_name("INBOX"), MailboxRole::Inbox);
        assert_eq!(guess_role_from_name("Sent Items"), MailboxRole::Sent);
        assert_eq!(guess_role_from_name("Junk E-mail"), MailboxRole::Junk);
        assert_eq!(guess_role_from_name("Deleted Items"), MailboxRole::Trash);
        assert_eq!(guess_role_from_name("Projects"), MailboxRole::Custom);
    }

    #[test]
    fn displays_inbox_in_title_case() {
        assert_eq!(display_name("INBOX"), "Inbox");
        assert_eq!(display_name("inbox"), "Inbox");
        assert_eq!(display_name("Inbox"), "Inbox");
        assert_eq!(display_name("Archive"), "Archive");
        assert_eq!(display_name("Projects"), "Projects");
    }

    #[test]
    fn roles_get_outlooks_names_unless_server_names_are_requested() {
        assert_eq!(display_name_for("Junk Mail", MailboxRole::Junk, false), "Junk Email");
        assert_eq!(display_name_for("Bin", MailboxRole::Trash, false), "Deleted Items");
        assert_eq!(display_name_for("Sent", MailboxRole::Sent, false), "Sent Items");
        assert_eq!(display_name_for("INBOX", MailboxRole::Inbox, false), "Inbox");
        assert_eq!(display_name_for("My Projects", MailboxRole::Custom, false), "My Projects");
    }

    #[test]
    fn server_folder_names_keep_the_providers_spelling() {
        assert_eq!(display_name_for("Junk Mail", MailboxRole::Junk, true), "Junk Mail");
        assert_eq!(display_name_for("Bin", MailboxRole::Trash, true), "Bin");
        assert_eq!(display_name_for("INBOX", MailboxRole::Inbox, true), "Inbox");
    }

    #[test]
    fn recognizes_providers_own_trash_spellings() {
        // Gmail names its trash "Bin" (en-GB) / "Trash" (en-US); Outlook
        // uses "Deleted Items", some servers just "Deleted".
        assert_eq!(guess_role_from_name("Bin"), MailboxRole::Trash);
        assert_eq!(guess_role_from_name("TRASH"), MailboxRole::Trash);
        assert_eq!(guess_role_from_name("Deleted"), MailboxRole::Trash);
        assert_eq!(guess_role_from_name("Deleted Messages"), MailboxRole::Trash);
        assert_eq!(guess_role_from_name("Recycle Bin"), MailboxRole::Trash);
    }

    #[test]
    fn special_use_attr_wins_over_name_guess() {
        let attrs = vec!["\\HasChildren".to_string(), "\\Junk".to_string()];
        assert_eq!(role_from_special_use(&attrs, "Some Weird Name"), MailboxRole::Junk);
    }

    #[test]
    fn falls_back_to_name_guess_when_no_special_use_attrs() {
        let attrs: Vec<String> = vec![];
        assert_eq!(role_from_special_use(&attrs, "Trash"), MailboxRole::Trash);
    }

    #[test]
    fn special_use_role_reads_rfc_6154_and_xlist_names_in_any_case() {
        let role = |attr: &str| special_use_role(&[attr.to_string()]);
        assert_eq!(role("\\Sent"), Some(MailboxRole::Sent));
        assert_eq!(role("\\TRASH"), Some(MailboxRole::Trash));
        assert_eq!(role("\\drafts"), Some(MailboxRole::Drafts));
        assert_eq!(role("\\Junk"), Some(MailboxRole::Junk));
        assert_eq!(role("\\Spam"), Some(MailboxRole::Junk));
        assert_eq!(role("\\All"), Some(MailboxRole::Archive));
        assert_eq!(role("\\AllMail"), Some(MailboxRole::Archive));
        assert_eq!(role("\\Archive"), Some(MailboxRole::Archive));
        assert_eq!(role("\\Inbox"), Some(MailboxRole::Inbox));
        assert_eq!(role("\\Flagged"), None);
        assert_eq!(role("\\Important"), None);
        assert_eq!(role("\\HasNoChildren"), None);
        // A special-use attribute wins over a misleading name.
        assert_eq!(role_from_special_use(&["\\Trash".to_string()], "Sent"), MailboxRole::Trash);
    }

    fn listed(path: &str, role: MailboxRole) -> Mailbox {
        let account = AccountId("acc".into());
        Mailbox {
            id: MailboxId::new(&account, path),
            account_id: account,
            name: path.rsplit('/').next().unwrap().to_string(),
            parent: None,
            delimiter: '/',
            role,
            uidvalidity: UidValidity(0),
            uidnext: 0,
            highest_modseq: None,
            total: 0,
            unread: 0,
            flags: Vec::new(),
            subscribed: true,
        }
    }

    fn roles(mailboxes: &[Mailbox]) -> Vec<(&str, MailboxRole)> {
        mailboxes.iter().map(|m| (m.id.0.strip_prefix("acc:").unwrap(), m.role)).collect()
    }

    #[test]
    fn a_gmail_label_named_like_a_role_yields_to_the_special_use_folder() {
        // Issue #6: user labels guessed as Sent/Trash were shown as a second
        // "Sent Items" and "Deleted Items" next to Gmail's own folders.
        let mut mailboxes = vec![
            listed("INBOX", MailboxRole::Inbox),
            listed("Deleted Items", MailboxRole::Trash),
            listed("Sent", MailboxRole::Sent),
            listed("Archive", MailboxRole::Archive),
            listed("[Gmail]/All Mail", MailboxRole::Archive),
            listed("[Gmail]/Sent Mail", MailboxRole::Sent),
            listed("[Gmail]/Trash", MailboxRole::Trash),
        ];
        settle_roles(&mut mailboxes, &[false, false, false, false, true, true, true]);
        assert_eq!(
            roles(&mailboxes),
            vec![
                ("INBOX", MailboxRole::Inbox),
                ("Deleted Items", MailboxRole::Custom),
                ("Sent", MailboxRole::Custom),
                ("Archive", MailboxRole::Custom),
                ("[Gmail]/All Mail", MailboxRole::Archive),
                ("[Gmail]/Sent Mail", MailboxRole::Sent),
                ("[Gmail]/Trash", MailboxRole::Trash),
            ]
        );
        // The demoted labels keep their own names in the folder list.
        assert_eq!(display_name_for(&mailboxes[2].name, mailboxes[2].role, false), "Sent");
        assert_eq!(display_name_for(&mailboxes[1].name, mailboxes[1].role, false), "Deleted Items");
    }

    #[test]
    fn without_attributes_the_shallowest_guess_keeps_each_role() {
        let mut mailboxes = vec![
            listed("Work/Sent", MailboxRole::Sent),
            listed("INBOX", MailboxRole::Inbox),
            listed("Projects/Inbox", MailboxRole::Inbox),
            listed("Sent Items", MailboxRole::Sent),
            listed("Trash", MailboxRole::Trash),
            listed("Deleted", MailboxRole::Trash),
        ];
        settle_roles(&mut mailboxes, &[false; 6]);
        assert_eq!(
            roles(&mailboxes),
            vec![
                ("Work/Sent", MailboxRole::Custom),
                ("INBOX", MailboxRole::Inbox),
                ("Projects/Inbox", MailboxRole::Custom),
                ("Sent Items", MailboxRole::Sent),
                ("Trash", MailboxRole::Trash),
                ("Deleted", MailboxRole::Custom),
            ]
        );
    }

    #[test]
    fn two_folders_the_server_flags_for_one_role_both_keep_it() {
        let mut mailboxes = vec![
            listed("Archive", MailboxRole::Archive),
            listed("Archives/2024", MailboxRole::Archive),
            listed("Old", MailboxRole::Custom),
        ];
        settle_roles(&mut mailboxes, &[true, true, false]);
        assert_eq!(
            roles(&mailboxes),
            vec![("Archive", MailboxRole::Archive), ("Archives/2024", MailboxRole::Archive), ("Old", MailboxRole::Custom)]
        );
    }
}
