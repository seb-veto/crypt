//! The bridge to the embedded engine: where the profile lives, the engine's commands for the
//! mail model's requests, and what each outstanding request was for.

use std::path::PathBuf;

use inbox_api::{Command, Key, Target};

use crate::mail::Req;

/// What an outstanding engine request was for.
#[derive(Clone, Debug)]
pub enum ClientAsk {
    MicrosoftAgain,
    List,
    Add { whole: String },
    Rename,
    Remove(String),
}

pub enum Pending {
    Mail(Box<Req>),
    /// What an address is (Discover), for the add steps.
    Discover,
    /// What an address is, asked as it's typed (the same Discover), for the sheet to show whose
    /// mail it is before Continue.
    Peek,
    /// An IMAP account's new password (SetImapPassword).
    Password,
    /// Adding an IMAP account, step one: the engine tests it and keeps the result (PrepareImap).
    Prepare,
    /// A prepared account the person called off before it came back (DiscardPrepared).
    Discard,
    Add,
    /// The pasted address for a sign-in, or the empty one that calls it off.
    Redirect,
    Sync(String),
    Remove(String),
    /// Drafts and sending (`compose::Outbox`).
    Compose(crate::compose::Ask),
    /// An account's new name.
    Rename,
    /// The app's Mac side: the inbox watch for notifications, a check for new mail after a wake.
    Native,
    /// A saved draft opened by ID: GetDraft locally, ContinueDraft for an account's entry.
    Continue { account: String, entry: String, conversation: Option<String>, local: bool, at: [u64; 3] },
    /// A folder named for a role (SetMailboxRole).
    Role,
    /// A Gmail label made, renamed, deleted or taken back, or what deleting one would do.
    Label(crate::mail::LabelAct),
    /// DismissRepair, or DownloadAnyway: what they did is in the next directory page.
    Repair,
    /// The person's Google clients: listed, added (with the whole ID typed, kept to copy),
    /// renamed, removed (the client's engine id).
    Client(ClientAsk),
    /// An account's configuration-file client adopted now, prompts allowed (AdoptClientNow).
    Adopt(String),
    /// ConfigureImapWrites for an account.
    Writes(String),
    /// SetDefaultFrom: the directory brings the change.
    DefaultFrom,
    /// Settings › OpenCode: how it stands, or how a connect or a model change went.
    OpenCode,
    /// Settings › OpenCode's status: a local read, so a headless run waits for it.
    OpenCodeStatus,
    /// Remind me if no reply set or let go (FollowUp, Unfollow); then the list again.
    FollowUp,
    /// The engine's follow-ups (FollowUps): a local read.
    FollowUps,
    /// A mute or a block set or let go (Mute, Block); then the lists again.
    Quiet,
    /// Muted conversations and blocked senders (Quiet): a local read.
    QuietList,
    /// Conversations waiting in Reminders and when each comes back (Snoozes): a local read.
    Snoozes,
    /// Draft with OpenCode: the words for the open draft (write.rs).
    Write,
    /// Reply chips for the open conversation's newest message (mail/chips.rs).
    Chips,
    /// Autopilot rules: kept, run and dry-run on this Mac (mail/rules.rs).
    Rule(crate::mail::rules::Ask),
}

impl Pending {
    /// Answered from the profile on this computer, quickly: headless runs wait for these, never
    /// for the network.
    pub fn local(&self, remote: &dyn Fn(&Key) -> bool) -> bool {
        match self {
            Pending::Mail(r) if let Req::Hydrate { key, .. } = &**r => !remote(key),
            // A file fetched for the person is the network's; a quiet look-up is the cache's.
            Pending::Mail(r) if let Req::Attachment(a) = &**r => a.want == crate::mail::files::Want::Peek,
            // A written answer is the network's; the mail's own answer is a local read.
            Pending::Mail(r) if let Req::Know(k) = &**r => k.is_read(),
            Pending::Mail(_) => true,
            Pending::Compose(a) => a.local(),
            Pending::Continue { local, .. } => *local,
            Pending::OpenCodeStatus => true,
            Pending::FollowUps => true,
            Pending::QuietList => true,
            Pending::Snoozes => true,
            Pending::Rule(a) => a.local(),
            _ => false,
        }
    }
}

pub fn command(req: &Req) -> Command {
    match req.clone() {
        Req::Directory => Command::Directory,
        Req::View { query, .. } | Req::WarmSplit { query, .. } => Command::View(query),
        // The page and the formatted bodies it opens with in one read (a cold open was two).
        Req::Reader { key, after } => Command::ReaderWithBodies { key, after, bodies: None, passive: false },
        Req::Ahead { key } => Command::ReaderWithBodies { key, after: None, bodies: None, passive: true },
        Req::Tail { key } => Command::ReaderTail { key },
        Req::Earlier { key, before, .. } => Command::ReaderEarlier { key, before },
        Req::FindIn { key, text } => Command::FindInConversation { key, text },
        Req::AheadBody { key, message } => Command::RichBody { key, message, passive: true },
        Req::Open { key, query, revision } => Command::Open { key, view: query, revision },
        Req::Hydrate { key, message } => Command::Hydrate { key, message },
        Req::Body { key, message } => Command::RichBody { key, message, passive: false },
        // The demo's mail changes on this computer; an account's goes to its server.
        Req::Act { target: Target::Thread(key), until: Some(crate::mail::WAKE), .. } => Command::Unsnooze(key),
        Req::Act { target: Target::Thread(key), until: Some(until_ms), .. } => Command::Snooze { key, until_ms },
        Req::Act { target: Target::Thread(key), revision, mail: Some((scope, action)), .. } => Command::SubmitMail { key, scope, revision, action },
        Req::Act { target, query, revision, edit, .. } => Command::Act { target, view: query, revision, edit },
        Req::ActAll { scope, revision, action, keys: Some(keys), .. } => Command::SubmitMailKeys { scope, revision, action, keys },
        Req::ActAll { scope, revision, action, except, .. } => Command::SubmitMailAll { scope, revision, action, except },
        Req::Probe { query, .. } => Command::View(query),
        Req::Months { scope, .. } => Command::MonthCounts { scope },
        Req::SignIns => Command::View(crate::mail::signin::query()),
        Req::Changes { scope, since, .. } => Command::ListChanges { scope, since, limit: 500 },
        Req::Undo { op, mail: true } => Command::UndoMail(op),
        Req::Undo { op, .. } => Command::Undo(op),
        Req::Receipt { op } => Command::MailReceipt(op),
        Req::Summary { op, parts: false } => Command::MailSummary(op),
        Req::Summary { op, parts: true } => Command::BulkParts(op),
        Req::SearchMail { text, scope, after } => Command::SearchMail { limit: if after.is_none() { crate::mail::FIND_FIRST } else { crate::mail::FIND_PAGE }, text, scope, after },
        Req::Person { address, to } => Command::SearchMail { text: if to { format!("to:{address}") } else { crate::mail::person::from_query(&address) }, scope: "@live".into(), limit: 16, after: None },
        Req::DraftRows { account } => Command::DraftRows { account, limit: 300 },
        Req::CloseReader => Command::CloseReader,
        Req::VisibleScope { account, scope } => Command::VisibleScope { account, scope },
        Req::RowsInView { account, conversations } => Command::RowsInView { account, conversations },
        // A Save dialog already asked before replacing a file, so saving overwrites.
        Req::Attachment(a) => match a.want {
            #[cfg(not(target_arch = "wasm32"))]
            crate::mail::files::Want::Save(to) => Command::SaveAttachment { key: a.key, message: a.at.message, part: a.at.part, to, overwrite: true },
            _ => Command::Attachment { key: a.key, message: a.at.message, part: a.at.part },
        },
        Req::CancelAttachment(request) => Command::CancelAttachment { request },
        Req::Unsubscribe { key, message, how } => Command::Unsubscribe { key, message, how },
        Req::Invitation { key, message } => Command::Invitation { key, message },
        Req::RespondInvitation { key, message, uid, answer } => {
            use crate::mail::invite::Partstat as P;
            use inbox_api::InvitationAnswer as A;
            let answer = match answer {
                P::Accepted => A::Accepted,
                P::Tentative => A::Tentative,
                _ => A::Declined,
            };
            Command::RespondInvitation { key, message, uid, answer }
        }
        Req::AllowImages { sender, account } => Command::AllowImages { sender, account, added_ms: None },
        Req::ForbidImages { sender } => Command::ForbidImages(sender),
        Req::SetAutoImages(on) => Command::SetAutoImages(on),
        Req::Know(k) => Command::Know(k),
        Req::SplitCount { text, scope, .. } => Command::SearchMail { text, scope: format!("{}{scope}", inbox_api::SPLIT_SCOPE), limit: 1, after: None },
        Req::Files(a) => match a.source {
            crate::mail::browse::Source::Search { text, scope } => Command::Files { text, scope, conversation: None, after: a.after, limit: a.limit },
            crate::mail::browse::Source::Conversation(key) => Command::Files { text: String::new(), scope: String::new(), conversation: Some(key), after: a.after, limit: a.limit },
        },
        Req::SenderGroups => Command::SenderGroups,
        Req::SenderChoice { account, sender, choice } => Command::SenderChoice { account, sender, choice },
        Req::ScreenedSenders => Command::ScreenedSenders,
        Req::Screener { on } => Command::Screener { on },
    }
}

/// Where the engine keeps the mail, and whether it's a throwaway one.
pub struct Profile {
    pub path: PathBuf,
    /// A fixture profile: it accepts a test certificate authority and keeps passwords in a file
    /// beside it instead of the keychain, for loopback servers only.
    pub fixture: bool,
    /// Deleted when the app is done with it.
    pub disposable: bool,
}

impl Profile {
    /// The real profile in the platform's data folder (`~/Library/Application Support/<id>/profile`
    /// on macOS, `%APPDATA%\\<id>\\profile` on Windows, `$XDG_DATA_HOME/<id>/profile` elsewhere), or
    /// under `RUNE_DIRS_ROOT` for an isolated run. Headless runs get a disposable one of their
    /// own unless `INBOX_PROFILE` names one, so tooling never touches the person's mail; `INBOX_PROFILE`
    /// names the profile for windowed runs too, and only the released app opens the real one
    /// without it (guard.rs).
    #[cfg(target_arch = "wasm32")]
    pub fn choose(_: &str, _: bool) -> Profile {
        // The service's; the page has no folder. The path only names it in what's kept.
        Profile { path: PathBuf::from("service"), fixture: false, disposable: false }
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub fn choose(app_id: &str, headless: bool) -> Profile {
        let isolated = std::env::var_os(rune::dirs::ROOT_ENV).is_some();
        // A profile named is the one used, windowed runs included (guard.rs counts it as given).
        // A build without the test mode (the release) never reaches here with INBOX_PROFILE,
        // RUNE_DIRS_ROOT or a headless option: guard.rs refuses them first. And never makes a test
        // profile (Mac round 16).
        let lab = crate::mailer::LAB;
        if let Some(path) = std::env::var_os("INBOX_PROFILE") {
            return Profile { path: PathBuf::from(path), fixture: lab, disposable: false };
        }
        if headless && !isolated && lab {
            sweep();
            let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
            let path = std::env::temp_dir().join(format!("{PREFIX}{}-{stamp}", std::process::id()));
            return Profile { path, fixture: true, disposable: true };
        }
        let base = rune::dirs::AppDirs::new(app_id).map_or_else(|| std::env::temp_dir().join(app_id), |d| d.data().to_path_buf());
        Profile { path: base.join("profile"), fixture: isolated && lab, disposable: false }
    }
}

#[cfg(not(target_arch = "wasm32"))]
const PREFIX: &str = "inbox-headless-";

#[cfg(not(target_arch = "wasm32"))]
/// Throwaway profiles a run left behind (a crash, a kill) more than an hour ago.
fn sweep() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else { return };
    let hour = std::time::Duration::from_secs(3600);
    for e in entries.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > hour);
        if old && e.file_name().to_string_lossy().starts_with(PREFIX) {
            let _removed = std::fs::remove_dir_all(e.path());
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// The engine's options for a profile, in the app or in the service (`serve`).
pub fn options(profile: &Profile, headless: bool) -> inbox_engine::Options {
    let mut options = inbox_engine::Options::new(&profile.path);
    options.fixture = profile.fixture;
    // No one else's mail for a new person: the demo is for tests and captures, by
    // INBOX_DEMO=1 or a headless script on the default profile (no INBOX_PROFILE).
    options.demo = inbox_api::lab_var_os!("INBOX_DEMO").is_some_and(|v| v != "0") || (headless && std::env::var_os("INBOX_PROFILE").is_none());
    // Measuring on a copy of a real profile (INBOX_PROFILE given): INBOX_TEST_OFFLINE=1 opens it
    // with no syncing, an offline path and file credentials, so nothing reaches the network or
    // the keychain (as the HTML batch reads real mail).
    if inbox_api::lab_var_os!("INBOX_TEST_OFFLINE").is_some_and(|v| v == "1") && std::env::var_os("INBOX_PROFILE").is_some() {
        options.automatic_sync = false;
        options.network_path = inbox_api::NetworkPath::Offline;
        options.fixture = true;
    }
    // A sign-in that failed on a profile with no account: never the demo, as if it were mail
    // (it hid a broken sign-in from three agents); the first run says it didn't finish.
    if options.demo && let facts = inbox_engine::profile_facts(&profile.path) && facts.accounts == 0 && facts.failed_sign_in.is_some() {
        eprintln!("inbox: a sign-in didn't finish on this profile: the demo stays off");
        options.demo = false;
    }
    // A fixture profile can check its server more often than a minute, so a test sees new
    // mail sooner; the real profile keeps the engine's interval.
    if let Some(secs) = inbox_api::lab_var!("INBOX_POLL_SECS").ok().and_then(|v| v.parse::<u64>().ok()).filter(|_| profile.fixture) {
        options.poll_interval = std::time::Duration::from_secs(secs.max(1));
    }
    // A fixture profile never watches the real network: a test says what kind it is (the
    // engine fetches ahead only on an unmetered one). The real profile's engine watches it.
    if profile.fixture {
        options.network_path = match inbox_api::lab_var!("INBOX_FIXTURE_NETWORK").as_deref() {
            Ok("unmetered") => inbox_api::NetworkPath::Unmetered,
            Ok("metered") => inbox_api::NetworkPath::Metered,
            Ok("constrained") => inbox_api::NetworkPath::Constrained,
            Ok("offline") => inbox_api::NetworkPath::Offline,
            _ => inbox_api::NetworkPath::Unknown,
        };
    }
    options
}
