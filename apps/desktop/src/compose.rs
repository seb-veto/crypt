//! Composing and sending: a reply, reply all, forward or new message as a draft that saves as
//! the person types, the ten-second hold after Send that Undo reverses exactly, and what the
//! conversation shows of a message on its way (held, sent, failed, not sure).
//!
//! `Outbox` is the seam: the one place compose actions become sending work. An account of the
//! person's own goes through the engine (docs/engine.md, "Compose, hold and submission"):
//!
//! | Outbox | Engine |
//! |---|---|
//! | `begin` | `BeginDraft { account, mode, parent: the original's entry id, from: None }` → `Draft`: recipients, subject, the quoted original and From filled in by the engine |
//! | `save` | `SaveDraftParts { id, revision, fields, quote, from }`, one at a time per draft: the person's text and the quoted original apart |
//! | `sync_accounts` | `ListDrafts(account)` → `DraftIds`, then `GetDraft(id)` for each |
//! | `discard` / `undo_discard` | `DiscardDraft { id, revision }`, then `UndoDiscardDraft { id, revision }` within ten seconds |
//! | `send` | `SendDraft { id, revision }` → `Submission(Outgoing)`: held until `due_ms` |
//! | `undo_send` | `UndoSend(id)` → the exact draft |
//! | `sync_accounts` / `changed` | `ListOutgoing(account)` once, then `Outgoing(id)` for each change `Engine::subscribe_outgoing()` reports: snapshots with the conversation, fields, sender, state, failure and hold deadline, so a message on its way shows after a restart too |
//! | `ask_people` | `People { account: None, query, limit }` → recipients to complete |
//! | `check_again` | `DriveOutgoing(id)`: looks for it in Sent |
//! | `send_again` | `RetrySend(id)`, offered only once Sent has no match (`unconfirmed`) |
//!
//! The demo's accounts can't send through the engine, so for them the same calls are answered
//! here: drafts kept in the profile (`compose-drafts.json`), and sends that complete once the hold
//! is over (a recipient at fail.example is turned down and one at unclear.example is unclear, so
//! those states can be shown).
//!
//! Kept beside an engine draft, in memory: the caret, whether Cc/Bcc and the original are open,
//! what's typed but not yet a token, and the original's entry id.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rune::time::Instant;

use inbox_api::{Answer, Command, ComposeMode, DraftFields, Fault, Key};
use rune::TextEdit;
use serde::{Deserialize, Serialize};

/// The hold between Send and the message leaving, during which Undo takes it back.
pub const HOLD_SECS: f64 = 10.0;
/// How long a message the engine sent stays drawn in its conversation waiting for the copy the
/// conversation will show (`Outbox::outgoing_for`).
pub const COPY_WAIT_MS: i64 = 10_000;
/// How long after its hold a message nobody has taken counts as waiting rather than sending.
const WAIT_GRACE_MS: i64 = 1500;

/// What an account that can't send says, without blaming anyone.
/// What one paste into a recipient field may add (4N6).
const PASTE_PEOPLE: usize = 500;
const PASTE_CHARS: usize = 50_000;

/// A token quoted in a line: its first 60 characters, then "…".
pub fn shortened(t: &str) -> String {
    if t.chars().count() <= 60 { t.to_owned() } else { format!("{}…", t.chars().take(60).collect::<String>()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn org_2111_continue_draft_keeps_saved_signature_only_reply() {
        let mut c = Composer::new(None);
        let signature = "\n\n-- \nObservatory desk";
        let saved = Draft {
            id: "observatory-draft".to_owned(),
            account: "observatory".to_owned(),
            server: inbox_api::DraftServer::Local,
            other: None,
            account_words: None,
            mode: Mode::Reply,
            thread: Some(("observatory".to_owned(), "booking".to_owned())),
            revision: 1,
            fields: Fields {
                body: signature.to_owned(),
                signature: signature.to_owned(),
                to: vec!["telescope@observatory.example".to_owned()],
                ..Fields::default()
            },
            engine: true,
            parent: Some("booking-request".to_owned()),
            begun_in: None,
        };
        assert!(saved.is_empty());
        c.outbox.drafts.push(saved.clone());
        c.load(saved.clone());
        assert!(!c.close());
        assert_eq!(c.outbox.draft(&saved.id), Some(&saved));
        assert!(c.outbox.take_queue().is_empty());

        c.outbox.discard(&saved.id, 0);
        assert!(matches!(c.outbox.take_queue().as_slice(), [(Command::DiscardDraft { id, .. }, _)] if *id == saved.id));
        assert!(c.outbox.undo_discard().is_none());
        assert!(matches!(c.outbox.take_queue().as_slice(), [(Command::UndoDiscardDraft { id, .. }, _)] if *id == saved.id));
    }
}

/// A forward's block over the original starts with this line.
pub const FORWARD_MARK: &str = "---------- Forwarded message ----------";
pub const CANT_SEND: &str = "No outgoing account is available.";
/// A refusal the server gave no reason for (7R6: a 404 was worded as the addresses' fault).
const REJECTED: &str = "The server didn't accept it and didn't say why, so nothing was sent. Try sending it again.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    New,
    Reply,
    ReplyAll,
    Forward,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::New => "New message",
            Mode::Reply => "Reply",
            Mode::ReplyAll => "Reply all",
            Mode::Forward => "Forward",
        }
    }
    fn engine(self) -> ComposeMode {
        match self {
            Mode::New => ComposeMode::New,
            Mode::Reply => ComposeMode::Reply,
            Mode::ReplyAll => ComposeMode::ReplyAll,
            Mode::Forward => ComposeMode::Forward,
        }
    }
    fn of(m: ComposeMode) -> Mode {
        match m {
            ComposeMode::New => Mode::New,
            ComposeMode::Reply => Mode::Reply,
            ComposeMode::ReplyAll => Mode::ReplyAll,
            ComposeMode::Forward => Mode::Forward,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Fields {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
    /// The original, quoted, below the body (replies and forwards); editable once opened.
    pub quote: String,
    /// What's typed in a recipient field but not yet a token.
    pub typing: [String; 3],
    /// The caret in the body, in bytes.
    pub caret: usize,
    pub show_cc: bool,
    /// Bcc shown too: the person asked for it (Cc Bcc, Bcc, ⌥⌘B), or it has someone. A reply
    /// all that brings a Cc shows Cc alone (round 12: an empty Bcc row asked to be filled).
    #[serde(default)]
    pub show_bcc: bool,
    pub show_quote: bool,
    pub from: String,
    /// The files going with it (Attached), in the order they were added.
    #[serde(default)]
    pub attachments: Vec<Attached>,
    /// The signature block put at the end of the body when it was begun (or From changed),
    /// as it was put: while the body still ends with it, the person hasn't touched it.
    #[serde(default)]
    pub signature: String,
    /// The subject as it was filled in ("Fwd: …"): spelling is marked in it only once the person
    /// has changed it, never in the original's words.
    #[serde(default)]
    pub given_subject: String,
}

/// A file going with a draft. One on this computer is named by its path and never copied (a
/// pasted picture has no file of its own, so it's written into the profile once); one of a
/// forwarded message's files is named by its part.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Attached {
    pub name: String,
    pub bytes: u64,
    #[serde(default)]
    pub mime: String,
    pub source: Source,
    /// The file's modification time when it was added (ms since the epoch): a later one means
    /// it changed since. Only the demo's files are read again at Send; an account's are the
    /// engine's copy (`engine`), taken when attached.
    #[serde(default)]
    pub modified_ms: Option<i64>,
    /// The engine's copy, for an account's draft: its id, how it stands, when it was taken.
    #[serde(default)]
    pub engine: Option<EngineFile>,
    /// Asked of the engine and not answered yet (the copy is being taken): the request's token.
    #[serde(default)]
    pub token: Option<u64>,
}

/// A file the engine holds for a draft (`inbox_api::DraftAttachment`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EngineFile {
    pub id: String,
    pub state: inbox_api::AttachState,
    pub taken_ms: i64,
}

/// A file operation on an account's draft, run one at a time between its saves (each makes a
/// new revision).
#[derive(Clone, Debug)]
pub enum FileOp {
    Path { token: u64, path: PathBuf, name: String, mime: String },
    Bytes { token: u64, name: String, mime: String, bytes: Vec<u8> },
    Part { token: u64, key: Key, message: String, part: String },
    Remove { id: String },
}

impl FileOp {
    fn token(&self) -> Option<u64> {
        match self {
            FileOp::Path { token, .. } | FileOp::Bytes { token, .. } | FileOp::Part { token, .. } => Some(*token),
            FileOp::Remove { .. } => None,
        }
    }
    fn command(&self, draft: &str) -> Command {
        let draft = draft.to_owned();
        match self.clone() {
            FileOp::Path { path, name, mime, .. } => Command::AttachFile { draft, path, name, mime: Some(mime) },
            FileOp::Bytes { name, mime, bytes, .. } => Command::AttachBytes { draft, name, mime, bytes, id: None },
            FileOp::Part { key, message, part, .. } => Command::AttachPart { draft, key, message, part },
            FileOp::Remove { id } => Command::RemoveAttachment { draft, id },
        }
    }
}

/// An account draft's files as the engine has them, keeping where each came from as the app knew
/// it (a file's path, a forwarded part); a request not answered yet (other than `answered`)
/// stays after them. A request in `done` was answered before: a copy of its row that comes back
/// (what was written, saved from before the answer) is not one still open.
pub fn merge_files(old: &[Attached], d: &inbox_api::Draft, answered: Option<u64>, done: &HashSet<u64>) -> Vec<Attached> {
    let mut out = Vec::new();
    let mut taken_by_answer = false;
    for a in &d.attachments {
        let prev = old.iter().find(|o| o.engine.as_ref().is_some_and(|e| e.id == a.id));
        let from_answer = (prev.is_none() && !taken_by_answer).then(|| answered.and_then(|t| old.iter().find(|o| o.token == Some(t)))).flatten();
        taken_by_answer |= from_answer.is_some();
        let source = prev.or(from_answer).map(|p| p.source.clone()).unwrap_or_else(|| match &a.source {
            Some((message, part)) => Source::Forwarded { account: d.account.clone(), thread: d.thread.clone().unwrap_or_default(), message: message.clone(), part: part.clone() },
            None => Source::Copied,
        });
        out.push(Attached { name: a.name.clone(), bytes: a.size, mime: a.mime.clone(), source, modified_ms: None, engine: Some(EngineFile { id: a.id.clone(), state: a.state.clone(), taken_ms: a.taken_ms }), token: None });
    }
    out.extend(old.iter().filter(|o| o.engine.is_none() && o.token.is_some_and(|t| Some(t) != answered && !done.contains(&t))).cloned());
    out
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Source {
    File(PathBuf),
    /// A picture pasted from the clipboard, written into the profile's compose-files folder.
    Pasted(PathBuf),
    /// One of the forwarded message's own files.
    Forwarded { account: String, thread: String, message: String, part: String },
    /// A copy only the engine holds (a continued draft's file, a pasted picture).
    Copied,
}

/// How a file on this computer stands now, against when it was added.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileNow {
    Here,
    Gone,
    /// Its size now.
    Changed(u64),
}

impl Attached {
    pub fn path(&self) -> Option<&Path> {
        match &self.source {
            Source::File(p) | Source::Pasted(p) => Some(p),
            Source::Forwarded { .. } | Source::Copied => None,
        }
    }
    pub fn now(&self) -> FileNow {
        // The engine's copy was taken when it was attached: moving or editing the file since
        // changes nothing sent.
        if self.engine.is_some() || self.token.is_some() {
            return FileNow::Here;
        }
        let Some(p) = self.path() else { return FileNow::Here };
        match std::fs::metadata(p) {
            Ok(m) if m.is_file() => {
                let at = modified_ms(&m);
                let moved_on = matches!((at, self.modified_ms), (Some(a), Some(b)) if a != b);
                if m.len() != self.bytes || moved_on { FileNow::Changed(m.len()) } else { FileNow::Here }
            }
            _ => FileNow::Gone,
        }
    }
    pub fn is_picture(&self) -> bool {
        self.mime.starts_with("image/")
    }
}

fn modified_ms(m: &std::fs::Metadata) -> Option<i64> {
    m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_millis() as i64)
}

/// A file's type from its name, for its row now and its MIME part once it can be sent.
pub fn mime_of(name: &str) -> String {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "tif" | "tiff" => "image/tiff",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "txt" | "md" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "ics" => "text/calendar",
        "eml" => "message/rfc822",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "key" => "application/vnd.apple.keynote",
        "pages" => "application/vnd.apple.pages",
        "numbers" => "application/vnd.apple.numbers",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        _ => "application/octet-stream",
    }
    .to_owned()
}

pub const MB: u64 = 1024 * 1024;

/// A file's name as it's shown and sent: direction marks and overrides (a right-to-left
/// override can make "...gnp.exe" read "...exe.png") and other control characters taken out.
pub fn shown_name(name: &str) -> String {
    let clean: String = name.chars().filter(|c| !c.is_control() && !matches!(*c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{061C}')).collect();
    if clean.trim().is_empty() { "Untitled".to_owned() } else { clean }
}


/// Words that mean a file is meant to go with the message, in the languages the app meets:
/// English, French, German, Spanish, Italian, Portuguese, Dutch, the Nordic languages, Polish,
/// Russian, Japanese, Chinese and Korean.
const ATTACH_WORDS: [&str; 31] = [
    "attach", "enclosed", "pièce jointe", "pièces jointes", "ci-joint", "en pièce", "anhang", "angehängt", "anbei", "im anhang", "adjunto", "adjunta", "adjuntos", "allegato", "allegati", "in allegato", "anexo", "anexado", "em anexo", "bijlage", "bijgevoegd", "bilaga", "bifogad", "vedlagt", "vedlegg", "załącznik", "вложени", "приложени", "添付", "附件", "첨부",
];

/// Whether what the person wrote (not a quoted line) speaks of a file.
pub fn mentions_attachment(body: &str) -> bool {
    let own: String = body.to_lowercase().lines().filter(|l| !l.trim_start().starts_with('>')).collect::<Vec<_>>().join("\n");
    ATTACH_WORDS.iter().any(|w| own.contains(w))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Draft {
    pub id: String,
    pub account: String,
    /// Where the account has it (the engine's Draft.server, round 8): from every answer and each
    /// DraftChange; never written to the demo's file.
    #[serde(skip)]
    pub server: inbox_api::DraftServer,
    /// On a conflict, the account's other version (the engine's DraftChange.other and
    /// Draft.other_version, round 11): Keep this one and Open the other use it.
    #[serde(skip)]
    pub other: Option<String>,
    /// What the account last had of these words (`words_key`): when the account has this
    /// revision, and when the draft is opened from the account. Words past it are only here.
    #[serde(skip)]
    pub account_words: Option<u64>,
    pub mode: Mode,
    /// The conversation it answers, as account and conversation id.
    pub thread: Option<(String, String)>,
    pub revision: i64,
    pub fields: Fields,
    /// Kept by the engine (an account of the person's own), not in the demo's file.
    #[serde(default)]
    pub engine: bool,
    /// The original's entry id (replies and forwards begun this run).
    #[serde(default)]
    pub parent: Option<String>,
    /// The conversation a reply was begun in when it has to go as a new message (its original
    /// wasn't on this computer): R there, and the reply box, continue this draft.
    #[serde(default)]
    pub begun_in: Option<(String, String)>,
}

/// Whether the account's server has this draft's latest words. Drafts are saved to the account
/// (6W9: begun on the Mac, there on the phone), but the engine keeps them on this Mac only until
/// its draft sync lands (run/ask-engine-draft-sync.md: `Draft.server` Saved at this revision).
/// Until then every draft says it's on this Mac, and that's the truth.
pub fn on_server(d: &Draft) -> bool {
    matches!(&d.server, inbox_api::DraftServer::Saved { revision, .. } if *revision == d.revision)
}

/// The account's other version of a draft changed elsewhere: its server draft (a Drafts row the
/// account has, not this app's) nearest the time the engine saw it change. The engine doesn't
/// name it yet (asked: DraftServer::Conflict to carry its entry).
pub fn other_version(rows: &[inbox_api::DraftRow], account: &str, at_ms: i64) -> Option<String> {
    rows.iter().filter(|r| !r.local && r.account == account).min_by_key(|r| (r.date - at_ms).abs()).map(|r| r.id.clone())
}

/// Sent from another device while it was open here (the engine ended the local draft): it can't
/// be sent again, and isn't saved again.
pub fn sent_elsewhere(d: &Draft) -> bool {
    d.server == inbox_api::DraftServer::SentElsewhere
}

impl Draft {
    pub fn thread_key(&self) -> Option<Key> {
        self.thread.as_ref().map(|(a, t)| Key::new(a.clone(), t.clone()))
    }
    /// Nothing the person wrote: a reply's recipients and subject are filled in for them.
    pub fn is_empty(&self) -> bool {
        let f = &self.fields;
        let added = !(f.to.is_empty() && f.cc.is_empty() && f.bcc.is_empty() && f.typing.iter().all(|t| t.trim().is_empty()));
        let written = f.body.strip_suffix(f.signature.as_str()).filter(|_| !f.signature.is_empty()).unwrap_or(&f.body);
        written.trim().is_empty() && f.attachments.is_empty() && match self.mode {
            Mode::Reply | Mode::ReplyAll => true,
            Mode::Forward => !added,
            Mode::New => !added && f.subject.trim().is_empty(),
        }
    }
    /// Begun, but the engine hasn't answered with its id yet.
    pub fn pending(&self) -> bool {
        self.id.starts_with("pending-")
    }
    /// A short name for menus: the subject, else the first recipient.
    pub fn label(&self) -> String {
        let f = &self.fields;
        if f.subject.trim().is_empty() { f.to.first().cloned().unwrap_or_else(|| "New message".to_owned()) } else { f.subject.clone() }
    }
}

/// The draft's own id, made here for a draft being begun as `local`: asked again with it (the
/// service went away, or another Mac answers now), it is the same draft. The same `local` gives the
/// same id in this run, and no other run's.
fn begin_id(local: &str) -> Option<String> {
    use std::hash::BuildHasher as _;
    static SEED: std::sync::OnceLock<std::collections::hash_map::RandomState> = std::sync::OnceLock::new();
    let seed = SEED.get_or_init(std::collections::hash_map::RandomState::new);
    // A browser's hash keys are the same on every page: this run's own random, drawn once here,
    // tells its ids from another run's.
    #[cfg(target_arch = "wasm32")]
    let page = {
        static PAGE: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
        *PAGE.get_or_init(|| (crate::web::random(), crate::web::random()))
    };
    #[cfg(target_arch = "wasm32")]
    let half = |n: u8| seed.hash_one((n, local, page));
    #[cfg(not(target_arch = "wasm32"))]
    let half = |n: u8| seed.hash_one((n, local));
    let (a, b) = (half(0), half(1));
    // Version 4, variant 1, as a UUID is.
    let a = (a & !0xF000) | 0x4000;
    let b = (b & !(0xC << 60)) | (0x8 << 60);
    Some(format!("{:08x}-{:04x}-{:04x}-{:04x}-{:012x}", a >> 32, (a >> 16) & 0xFFFF, a & 0xFFFF, b >> 48, b & 0xFFFF_FFFF_FFFF))
}

/// The fields the engine keeps, the person's own text apart from the quoted original.
fn engine_fields(f: &Fields) -> DraftFields {
    DraftFields { to: f.to.clone(), cc: f.cc.clone(), bcc: f.bcc.clone(), subject: f.subject.clone(), body: f.body.clone() }
}

/// What a draft says, to tell one version from another (its line ends and edges aside).
fn said(f: &Fields) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for list in [&f.to, &f.cc, &f.bcc] {
        list.iter().map(|a| address_of(a).to_lowercase()).collect::<Vec<_>>().hash(&mut h);
    }
    for text in [&f.subject, &f.body, &f.quote] {
        text.replace('\r', "").trim().hash(&mut h);
    }
    h.finish()
}

fn said_nothing(f: &Fields) -> bool {
    f.body.trim().is_empty() && f.subject.trim().is_empty()
}

/// The engine's draft, shown: its body apart from the quoted original, with what the app keeps
/// beside it carried over from `beside`.
fn from_engine(d: inbox_api::Draft, beside: Option<&Draft>) -> Draft {
    // The engine's files (copies it took, a forward's and a continued draft's own), with what the
    // app knew of where each came from; requests still open stay.
    let files = merge_files(beside.map_or(&[][..], |b| &b.fields.attachments), &d, None, &HashSet::new());
    // Mail's line endings (a version written on the phone comes as CRLF) as the field's own, and
    // without the line break mail ends on, so what's typed at the end goes on the last line.
    // Text written here never has CRLF and keeps exactly what was typed.
    let mail_text = |t: &str| if t.contains("\r\n") { t.strip_suffix("\r\n").unwrap_or(t).replace("\r\n", "\n") } else { t.to_owned() };
    let (body, quote) = (mail_text(d.authored_body()), d.quote.replace("\r\n", "\n"));
    let mut fields = Fields { to: d.fields.to, cc: d.fields.cc, bcc: d.fields.bcc, subject: d.fields.subject, body, quote, from: d.from.unwrap_or_default(), ..Fields::default() };
    fields.attachments = files;
    if let Some(b) = beside {
        fields.signature = b.fields.signature.clone();
        fields.given_subject = b.fields.given_subject.clone();
        fields.typing = b.fields.typing.clone();
        fields.caret = b.fields.caret;
        fields.show_cc = b.fields.show_cc;
        fields.show_bcc = b.fields.show_bcc;
        fields.show_quote = b.fields.show_quote;
    } else {
        fields.caret = fields.body.len();
    }
    fields.show_cc |= !fields.cc.is_empty() || !fields.bcc.is_empty();
    fields.show_bcc |= !fields.bcc.is_empty();
    let thread = d.thread.map(|t| (d.account.clone(), t)).or_else(|| beside.and_then(|b| b.thread.clone()));
    let saved_here = matches!(&d.server, inbox_api::DraftServer::Saved { revision, .. } if *revision == d.revision);
    let other = d.other_version.clone();
    let mut back = Draft { other, account_words: None, server: d.server, id: d.id, account: d.account, mode: Mode::of(d.mode), thread, revision: d.revision, fields, engine: true, parent: beside.and_then(|b| b.parent.clone()), begun_in: beside.and_then(|b| b.begun_in.clone()) };
    // The account has exactly these words: an edit past them is only on this Mac. Carried over
    // from the copy beside it otherwise.
    back.account_words = if saved_here { Some(words_key(&back.fields)) } else { beside.and_then(|b| b.account_words) };
    back
}

/// A scheduled message's state: its time, or the ordinary hold once it's ten seconds or less
/// away (Send now), where Undo takes it back.
fn scheduled(s: &inbox_api::Outgoing, now_ms: i64) -> SendState {
    let at_ms = s.scheduled_ms.unwrap_or(s.due_ms);
    if at_ms - now_ms <= (HOLD_SECS * 1000.0) as i64 + 1000 { SendState::Held { due_ms: at_ms } } else { SendState::Scheduled { at_ms } }
}

/// Send later's choices: tomorrow morning, and Monday morning when that's another day (8:00 AM).
pub fn later_choices(clock: &inbox_core::LocalClock) -> Vec<(&'static str, i64)> {
    let mut out = vec![("Tomorrow morning", clock.at(1, 8, 0))];
    let weekday = i64::from(clock.civil(clock.now_ms).weekday);
    let to_monday = (7 - weekday).rem_euclid(7);
    let to_monday = if to_monday == 0 { 7 } else { to_monday };
    if to_monday > 1 {
        out.push(("Monday morning", clock.at(to_monday, 8, 0)));
    }
    out
}

/// A message's size as it's sent (round 16, 7R6): each file in base64, 57 bytes in 78 with its
/// line breaks, and the text and headers; and what the account takes in one message as sent
/// (Gmail's 35 MB; an SMTP server's SIZE, from the files' limit the engine gives).
pub fn sent_size(files: u64, text: usize) -> u64 {
    files.div_ceil(57) * 78 + text as u64 + 8 * 1024
}
pub fn sent_limit(a: &inbox_api::Account) -> Option<u64> {
    if a.info.kind == "google" {
        return Some(35 * MB);
    }
    a.send_limit.map(|files| files / 57 * 78 + 64 * 1024)
}

/// A fingerprint of a draft's words and recipients: what was sent elsewhere, and what's here.
pub fn words_key(f: &Fields) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (&f.to, &f.cc, &f.bcc, f.subject.trim(), f.body.trim_end(), f.quote.trim_end()).hash(&mut h);
    h.finish()
}

/// Where the account has a draft, taken in: at this revision, the words it has are these.
pub fn note_server(d: &mut Draft, server: &inbox_api::DraftServer) {
    d.server = server.clone();
    if matches!(server, inbox_api::DraftServer::Saved { revision, .. } if *revision == d.revision) {
        d.account_words = Some(words_key(&d.fields));
    }
}

/// Whether a draft holds words the account never had (written here after its last save there,
/// or never saved there): those are kept when the account's copy was sent elsewhere (round 15).
pub fn own_words(d: &Draft) -> bool {
    !d.is_empty() && d.account_words != Some(words_key(&d.fields))
}

#[derive(Clone, Debug, PartialEq)]
pub enum SendState {
    /// In the hold until this time (ms), or being handed over ("Sending…").
    Held { due_ms: i64 },
    /// The hold is over but it can't go yet (offline, the account busy or signed out): it goes
    /// by itself when it can, and until it's handed over it can still be taken back to edit
    /// ("Waiting to send"). Not the same as sending.
    Waiting,
    Sent,
    /// The server turned it down: why, in a sentence.
    Failed(String),
    /// Handed over, but whether it arrived isn't known yet: Check again looks in Sent.
    Unclear,
    /// Looked for in Sent and not found: Send again is offered (it may arrive twice).
    NotFound,
    /// Send later (round 15): waits in the engine's outbox until this time (ms), sent then or
    /// when this Mac is next awake after it. Edit, Send now and Cancel.
    Scheduled { at_ms: i64 },
    /// Round 17: refused because a sent message looks like it (MaybeSentElsewhere): waits for the
    /// person, Send anyway (the engine's SendAnyway) or Edit (its words back as a draft).
    Maybe,
    /// Handed to the Mac that fetches its account, which sends it ("Sending from Mac Studio"): kept
    /// here until what happened there comes back through the feed. No Undo or Edit: it has left.
    Relayed { mac: String },
}

#[derive(Clone, Debug)]
pub struct Outgoing {
    pub id: u64,
    /// The engine's submission id, once it has one.
    pub engine: Option<i64>,
    pub draft: Draft,
    pub state: SendState,
    pub at_ms: i64,
    /// Send waits for a save in flight (or the engine's id for a draft just begun).
    waiting: bool,
    /// Undo asked for: the draft is on its way back.
    undo: bool,
    /// The engine is handing it over (`submitting`): no longer waiting, no longer takeable.
    claimed: bool,
    asking: bool,
    next_ms: i64,
    /// Past its hold and not gone: the engine's reason and next try (`Outgoing.waiting`), for
    /// `words::waiting`. None in the hold and for the demo.
    pub why: Option<(String, Option<i64>)>,
    /// A large send going up (bytes sent, of all): Undo then cancels it (`CancelSend`).
    pub progress: Option<(u64, u64)>,
    /// Send later: the time asked for, until the engine has it (`SendLater`, not `SendDraft`).
    later: Option<i64>,
    /// Cancel on a scheduled message: back to Drafts without opening it.
    quiet: bool,
    /// It's with another Mac than the one the app is on: it goes from there, and nothing here can
    /// change it meanwhile.
    pub away: Option<Away>,
}

/// The Mac that has a message on its way.
#[derive(Clone, Debug)]
pub struct Away {
    server: String,
    pub mac: String,
    /// Its id there; None when its Send went unanswered.
    engine: Option<i64>,
}

impl Outgoing {
    /// The engine's id, on whichever Mac has it.
    pub fn engine_id(&self) -> Option<i64> {
        self.engine.or(self.away.as_ref().and_then(|a| a.engine))
    }
    /// Undo was asked for: it's on its way back to a draft, not to the recipient.
    pub fn undoing(&self) -> bool {
        self.undo
    }
}

/// Whether an account can be written from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Can {
    Yes,
    /// A Google account that's read-only for now: offered, and the first try asks to allow
    /// changes.
    Allow,
    No,
}

pub fn can_compose(dir: &crate::mail::dir::Dir, account: &str) -> Can {
    dir.account(account).map_or(Can::No, can_account)
}

/// Whether an account can send: the demo's always (here), the person's own when the engine says
/// `can_send`; a read-only Google account is offered and asks to allow changes first.
pub fn can_account(a: &inbox_api::Account) -> Can {
    if a.info.kind == "synthetic" || a.rights.can_send {
        Can::Yes
    } else if a.info.kind == "google" && a.write_rights.upgrade {
        Can::Allow
    } else {
        Can::No
    }
}

/// The addresses a draft can go from (account, address, label), grouped by account: the account
/// in view (`first`) first, then the rest in the sidebar's order; within one, its own address
/// first, then its default, then the others as the provider lists them (113). A reply stays with
/// its account.
pub fn senders(dir: &crate::mail::dir::Dir, d: &Draft, first: Option<&str>) -> Vec<(String, String, String)> {
    let shared = shared_names(dir);
    let mut accounts: Vec<_> = dir.accounts.iter().filter(|a| can_account(a) == Can::Yes && (d.mode == Mode::New || a.info.id == d.account)).collect();
    accounts.sort_by_key(|a| Some(a.info.id.as_str()) != first);
    let mut out = Vec::new();
    for a in accounts {
        if a.info.kind == "synthetic" {
            if let Some(addr) = &a.info.address {
                out.push((a.info.id.clone(), addr.clone(), addr.clone()));
            }
            continue;
        }
        let own = a.info.address.clone().unwrap_or_default();
        let mut ids: Vec<_> = a.identities.iter().filter(|i| i.verified && unusable(dir, &a.info.id, &i.address).is_none()).collect();
        ids.sort_by_key(|i| (!i.address.eq_ignore_ascii_case(&own), !i.default));
        for i in ids {
            out.push((a.info.id.clone(), i.address.clone(), sender_label(&shared, &i.address, &i.name)));
        }
    }
    out
}

/// The address a draft of `account`'s goes from until the engine names its From: the account's
/// default send-as address, else its own (as the engine picks for a new message).
pub fn default_sender(dir: &crate::mail::dir::Dir, account: &str) -> Option<String> {
    let a = dir.accounts.iter().find(|a| a.info.id == account)?;
    a.identities.iter().find(|i| i.default && i.verified).map(|i| i.address.clone()).or_else(|| a.info.address.clone()).filter(|x| !x.trim().is_empty())
}

/// Names two or more of the person's addresses share (lowercased): an address with one of
/// them is shown as the address alone, since the name can't say which.
fn shared_names(dir: &crate::mail::dir::Dir) -> HashSet<String> {
    let mut seen: Vec<(String, String)> = Vec::new();
    for a in &dir.accounts {
        for i in a.identities.iter().filter(|i| i.verified) {
            if !seen.iter().any(|(x, _)| x.eq_ignore_ascii_case(&i.address)) {
                seen.push((i.address.clone(), i.name.trim().to_lowercase()));
            }
        }
    }
    let mut shared = HashSet::new();
    for (k, (_, n)) in seen.iter().enumerate() {
        if !n.is_empty() && seen[k + 1..].iter().any(|(_, m)| m == n) {
            shared.insert(n.clone());
        }
    }
    shared
}

/// "Name <address>" when the name is the address's own among the person's, else the address.
fn sender_label(shared: &HashSet<String>, address: &str, name: &str) -> String {
    let n = name.trim();
    if n.is_empty() || shared.contains(&n.to_lowercase()) { address.to_owned() } else { format!("{n} <{address}>") }
}

/// What a notice names a message by: its subject, else who it's to.
pub fn named(d: &Draft) -> Option<String> {
    (!d.fields.subject.trim().is_empty()).then(|| d.fields.subject.clone()).or_else(|| {
        let all: Vec<String> = d.fields.to.iter().chain(&d.fields.cc).chain(&d.fields.bcc).map(|t| display_name(t).unwrap_or_else(|| address_of(t).to_owned())).collect();
        let first = all.first()?.clone();
        Some(if all.len() > 1 { format!("to {first} and {} more", all.len() - 1) } else { format!("to {first}") })
    })
}

/// An address of the person's, as the reader names it: "me" when it's `account`'s, "me · beta"
/// when it's another account's; None for anyone else.
pub fn own_name(dir: &crate::mail::dir::Dir, address: &str, account: &str) -> Option<String> {
    let mine = |a: &&inbox_api::Account| a.info.address.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(address)) || a.identities.iter().any(|i| i.address.eq_ignore_ascii_case(address));
    // This account first: an address that is also another account's send-as is this one's.
    let owner = dir.accounts.iter().find(|a| a.info.id == account).filter(mine).or_else(|| dir.accounts.iter().find(mine))?;
    Some(if owner.info.id == account { "me".to_owned() } else { format!("me · {}", account_name(dir, &owner.info.id)) })
}

/// A row of From's list: what tells this address from its account's others first. When the
/// account's addresses all share the part before the @, the domain
/// leads ("postbox.example") with the whole address after it; otherwise the label as it is.
/// (text, the whole address when it's not the text.)
pub fn list_label(dir: &crate::mail::dir::Dir, account: &str, address: &str, label: &str) -> (String, Option<String>) {
    let local = |a: &str| a.split('@').next().unwrap_or(a).to_lowercase();
    let mine = dir.account(account).map(|a| a.identities.iter().map(|i| i.address.clone()).collect::<Vec<_>>()).unwrap_or_default();
    let shared = mine.len() > 1 && mine.iter().all(|a| local(a) == local(address));
    match address.split_once('@') {
        Some((_, domain)) if shared => (domain.to_owned(), Some(address.to_owned())),
        _ => (label.to_owned(), None),
    }
}

/// Why an address of the person's can't be used in From (round 16): the engine's fact
/// (`Account.identity_facts` `unusable`, its round 12: "notVerified", "goneFromAccount"), else what
/// it lists ("notVerified" for an identity it marks unverified, "goneFromAccount" for an address a
/// draft has that the account no longer lists).
pub fn unusable(dir: &crate::mail::dir::Dir, account: &str, address: &str) -> Option<&'static str> {
    let a = dir.account(account)?;
    if a.info.kind != "google" || address.is_empty() {
        return None;
    }
    if let Some(f) = a.identity_facts.iter().find(|f| f.address.eq_ignore_ascii_case(address)) {
        return f.unusable;
    }
    if a.identities.is_empty() {
        return None;
    }
    match a.identities.iter().find(|i| i.address.eq_ignore_ascii_case(address)) {
        Some(i) if !i.verified => Some("notVerified"),
        Some(_) => None,
        None if a.info.address.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(address)) => None,
        None => Some("goneFromAccount"),
    }
}

/// The addresses From's list shows but can't take, with why (an account's, beside its usable ones).
pub fn unusable_senders(dir: &crate::mail::dir::Dir, d: &Draft) -> Vec<(String, String, &'static str)> {
    let mut out = Vec::new();
    for a in dir.accounts.iter().filter(|a| can_account(a) == Can::Yes && (d.mode == Mode::New || a.info.id == d.account)) {
        for i in a.identities.iter() {
            if let Some(why) = unusable(dir, &a.info.id, &i.address) {
                out.push((a.info.id.clone(), i.address.clone(), why));
            }
        }
    }
    out
}

/// An account's name where it heads its addresses in From's list.
pub fn account_name(dir: &crate::mail::dir::Dir, id: &str) -> String {
    dir.account(id).map(|a| if a.info.name.trim().is_empty() { a.info.address.clone().unwrap_or_default() } else { a.info.name.clone() }).unwrap_or_default()
}

/// Every send-as address the person can write from, across accounts: (account, address,
/// label), for Settings' signatures. The demo's accounts send from their one address.
pub fn identities(dir: &crate::mail::dir::Dir) -> Vec<(String, String, String)> {
    let shared = shared_names(dir);
    let mut out: Vec<(String, String, String)> = Vec::new();
    for a in &dir.accounts {
        if can_account(a) != Can::Yes {
            continue;
        }
        let mut push = |address: &str, name: &str| {
            if !out.iter().any(|(_, x, _)| x.eq_ignore_ascii_case(address)) {
                let label = sender_label(&shared, address, name);
                out.push((a.info.id.clone(), address.to_owned(), label));
            }
        };
        if a.info.kind == "synthetic" {
            if let Some(addr) = &a.info.address {
                push(addr, "");
            }
            continue;
        }
        for i in a.identities.iter().filter(|i| i.verified) {
            push(&i.address, &i.name);
        }
    }
    out
}

/// Every address that is the person's: each account's address and sign-in, and every send-as
/// identity (verified or not), lowercased. A reply never goes to these.
pub fn own_addresses(dir: &crate::mail::dir::Dir) -> Vec<String> {
    let mut out = Vec::new();
    for a in &dir.accounts {
        out.extend(a.info.address.iter().cloned());
        if a.info.owner.contains('@') {
            out.push(a.info.owner.clone());
        }
        out.extend(a.identities.iter().map(|i| i.address.clone()));
    }
    out.iter().map(|a| a.trim().to_lowercase()).collect()
}

/// The addresses of one account of the person's (its address, sign-in and send-as identities),
/// lowercased: what a reply from that account leaves out of its To and Cc. The person's other
/// accounts stay where the original had them (a Cc stays a Cc, never moved into To), so each
/// mailbox gets the reply once and its conversation reads whole, as Gmail and the engine's own
/// draft do (round 14: the app took every account's out, the engine only the sending one's).
pub fn own_addresses_of(dir: &crate::mail::dir::Dir, account: &str) -> Vec<String> {
    let mut out = Vec::new();
    for a in dir.accounts.iter().filter(|a| a.info.id == account) {
        out.extend(a.info.address.iter().cloned());
        if a.info.owner.contains('@') {
            out.push(a.info.owner.clone());
        }
        out.extend(a.identities.iter().map(|i| i.address.clone()));
    }
    out.iter().map(|a| a.trim().to_lowercase()).collect()
}

/// A reply's To and Cc without the person in them: their own addresses come out, Cc loses
/// what To has and repeats, and when nobody is left in To (a reply to their own message) it
/// goes to that message's own recipients (`original`), themselves only when there's no one else.
pub fn without_own(to: &mut Vec<String>, cc: &mut Vec<String>, own: &[String], original: &[String]) {
    let is_own = |t: &String| own.iter().any(|o| o.eq_ignore_ascii_case(address_of(t)));
    let first_own = to.iter().chain(cc.iter()).find(|t| is_own(t)).cloned();
    to.retain(|t| !is_own(t));
    if to.is_empty() {
        to.extend(original.iter().filter(|t| !is_own(t)).cloned());
    }
    if to.is_empty()
        && let Some(me) = first_own
    {
        to.push(me);
    }
    let mut seen: HashSet<String> = to.iter().map(|t| address_of(t).to_lowercase()).collect();
    cc.retain(|t| !is_own(t) && seen.insert(address_of(t).to_lowercase()));
}

/// A reply's subject with "Re: " in front, a forward's with "Fwd: ", unless it already starts
/// so (any case; "Fw:" counts). Other languages' prefixes ("AW:", "SV:", "回复:") are the
/// sender's and stay, after ours.
pub fn prefixed(mode: Mode, subject: &str) -> String {
    let s = subject.trim();
    let starts = |p: &str| s.get(..p.len()).is_some_and(|h| h.eq_ignore_ascii_case(p));
    match mode {
        Mode::Reply | Mode::ReplyAll if !starts("re:") => format!("Re: {s}"),
        Mode::Forward if !(starts("fwd:") || starts("fw:")) => format!("Fwd: {s}"),
        _ => s.to_owned(),
    }
}

/// A quote's first line when it's an attribution ("… wrote:").
fn attribution(quote: &str) -> Option<&str> {
    let line = quote.split('\n').next()?;
    line.trim_end().ends_with("wrote:").then_some(line)
}

/// Recipients are a set keyed by address (trimmed, any case): one token each across To, Cc and
/// Bcc, the first kept (To before Cc before Bcc, and in a field the earlier one, which is the one
/// with the name when the engine's list repeats a bare address).
pub fn one_each(to: &mut Vec<String>, cc: &mut Vec<String>, bcc: &mut Vec<String>) {
    let mut seen: HashSet<String> = HashSet::new();
    for list in [to, cc, bcc] {
        // Within a field the named form wins over a bare one, wherever it stands.
        let named: HashSet<String> = list.iter().filter(|t| display_name(t).is_some()).map(|t| address_of(t).trim().to_lowercase()).collect();
        list.retain(|t| {
            let key = address_of(t).trim().to_lowercase();
            if display_name(t).is_none() && named.contains(&key) {
                return false;
            }
            seen.insert(key)
        });
    }
}

/// An address as typed, checked: one @, something before it, a dotted domain after.
pub fn valid(address: &str) -> bool {
    let a = address.trim();
    let Some((local, domain)) = a.rsplit_once('@') else { return false };
    !local.is_empty() && !local.contains(char::is_whitespace) && !local.contains('@') && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.') && !domain.contains(char::is_whitespace)
}

/// The address in "Name <address>" or a bare address.
pub fn address_of(token: &str) -> &str {
    match (token.rfind('<'), token.rfind('>')) {
        (Some(a), Some(b)) if a < b => &token[a + 1..b],
        _ => token.trim(),
    }
}

/// Where a list of recipients splits: commas, semicolons and line ends outside quotes, angle
/// brackets and parentheses (`"Doe, Jo" <jo@x.com>` is one).
fn top_level_splits(text: &str) -> Vec<usize> {
    let (mut quoted, mut angle, mut paren) = (false, 0i32, 0i32);
    let mut out = Vec::new();
    let mut esc = false;
    for (i, c) in text.char_indices() {
        if std::mem::take(&mut esc) {
            continue;
        }
        match c {
            '\\' if quoted => esc = true,
            '"' => quoted = !quoted,
            '<' if !quoted => angle += 1,
            '>' if !quoted => angle = (angle - 1).max(0),
            '(' if !quoted => paren += 1,
            ')' if !quoted => paren = (paren - 1).max(0),
            ',' | ';' | '\n' | '\r' if !quoted && angle == 0 && paren == 0 => out.push(i),
            _ => {}
        }
    }
    out
}

/// An address with what people paste around it taken off: "mailto:", brackets, quotes, and
/// the full stop or comma of the sentence it came from.
fn bare(a: &str) -> String {
    let a = a.trim();
    let a = a.strip_prefix("mailto:").or_else(|| a.strip_prefix("MAILTO:")).unwrap_or(a);
    a.trim_matches(|c: char| matches!(c, '<' | '>' | '(' | ')' | '"' | '\'' | '[' | ']') || c.is_whitespace())
        .trim_end_matches(['.', ',', ';', ':'])
        .to_owned()
}

/// A display name as people mean it: surrounding quotes (double or single) off, backslash
/// escapes undone (`"Ivan \"The\" Terrible"` reads Ivan "The" Terrible).
pub fn unquote(name: &str) -> String {
    let n = name.trim();
    let n = n.strip_prefix('"').and_then(|x| x.strip_suffix('"')).or_else(|| n.strip_prefix('\'').and_then(|x| x.strip_suffix('\''))).unwrap_or(n);
    let mut out = String::with_capacity(n.len());
    let mut esc = false;
    for c in n.chars() {
        if esc {
            out.push(c);
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else {
            out.push(c);
        }
    }
    out.trim().to_owned()
}

/// The name a token shows: its display name, unquoted, or None for a bare address.
pub fn display_name(token: &str) -> Option<String> {
    let at = token.rfind('<')?;
    let n = unquote(&token[..at]);
    (!n.is_empty()).then_some(n)
}

/// "Name <address>", the name quoted (and its quotes escaped) when it holds a comma or another
/// character a header would read as structure.
fn mailbox(name: &str, address: &str) -> String {
    let name = unquote(name);
    if name.is_empty() || name.eq_ignore_ascii_case(address) {
        return address.to_owned();
    }
    if name.contains([',', ';', ':', '@', '<', '>', '(', ')', '[', ']', '"', '\\']) {
        format!("\"{}\" <{address}>", name.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        format!("{name} <{address}>")
    }
}

/// One piece of a recipient list as a token, or several when it's a run of bare addresses.
fn chunk_tokens(chunk: &str) -> Vec<String> {
    let c = chunk.trim();
    if c.is_empty() {
        return Vec::new();
    }
    // "Name <address>"
    if let (Some(a), Some(b)) = (c.rfind('<'), c.rfind('>'))
        && a < b
    {
        let address = bare(&c[a + 1..b]);
        return vec![mailbox(&c[..a], &address)];
    }
    // "address (Name)"
    if let (Some(a), Some(b)) = (c.find('('), c.rfind(')'))
        && a < b
        && valid(&bare(&c[..a]))
    {
        return vec![mailbox(&c[a + 1..b], &bare(&c[..a]))];
    }
    let words: Vec<&str> = c.split_whitespace().collect();
    let addresses: Vec<String> = words.iter().map(|w| bare(w)).collect();
    if words.len() > 1 && addresses.iter().all(|a| valid(a)) {
        return addresses;
    }
    // "Ana Ruiz ana@example.com": a name (capitalised words), then the address. A sentence
    // around an address ("Write to hal@example.com.") gives just the address.
    let named = |w: &&str| w.chars().next().is_some_and(|c| c.is_uppercase() || !c.is_ascii());
    if words.len() > 1 && valid(&addresses[words.len() - 1]) && words[..words.len() - 1].iter().all(named) && !addresses[..words.len() - 1].iter().any(|a| a.contains('@')) {
        return vec![mailbox(&words[..words.len() - 1].join(" "), &addresses[words.len() - 1])];
    }
    if let Some(at) = addresses.iter().rposition(|a| valid(a)) {
        return vec![addresses[at].clone()];
    }
    let one = bare(c);
    vec![if valid(&one) { one } else { c.to_owned() }]
}

/// Recipients in any form people type or paste them: "Name <a@b>", bare addresses, lists split
/// by commas, semicolons, line ends or spaces, "a@b (Name)", mailto: links, a column or two
/// copied from a spreadsheet (a name cell and an address cell on each line), quoted names with
/// commas in them. Each address once, the first spelling kept.
pub fn parse_recipients(text: &str) -> Vec<String> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out: Vec<String> = Vec::new();
    // Line by line: a line with tabs is a spreadsheet's row (a name and an address in their
    // cells, or several addresses), any other line a list.
    for line in text.split('\n') {
        if !line.contains('\t') {
            out.extend(parse_list(line));
            continue;
        }
        let cells: Vec<&str> = line.split('\t').map(str::trim).filter(|c| !c.is_empty()).collect();
        let (addr, names): (Vec<&str>, Vec<&str>) = cells.iter().partition(|c| valid(&bare(c)));
        if addr.len() == 1 && names.iter().all(|n| !n.contains(['@', ',', ';'])) {
            out.push(mailbox(&names.join(" "), &bare(addr[0])));
        } else if !cells.iter().any(|c| c.contains('@')) {
            // A header row ("Name", "Email"), or an empty one.
        } else {
            for c in cells {
                out.extend(parse_list(c));
            }
        }
    }
    let mut seen = HashSet::new();
    out.retain(|t| seen.insert(address_of(t).to_lowercase()));
    out
}

/// A list on one line: split on commas and semicolons outside quotes and brackets.
fn parse_list(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0;
    for at in top_level_splits(text).into_iter().chain(std::iter::once(text.len())) {
        out.extend(chunk_tokens(&text[start..at]));
        start = (at + 1).min(text.len());
    }
    out
}

/// Splits typed recipients into tokens (`parse_recipients`).
pub fn tokens(text: &str) -> Vec<String> {
    parse_recipients(text)
}

/// What's typed in a recipient field, as the tokens it already makes and what's still being
/// typed: everything before the last comma, semicolon or line end outside quotes, plus a last
/// piece that's plainly finished ("Name <a@b>").
pub fn split_typing(text: &str) -> (Vec<String>, String) {
    let splits = top_level_splits(text);
    let Some(&last) = splits.last() else {
        let t = text.trim();
        return if t.ends_with('>') && t.contains('<') && valid(address_of(t)) { (parse_recipients(t), String::new()) } else { (Vec::new(), text.to_owned()) };
    };
    (parse_recipients(&text[..last]), text[last + 1..].trim_start().to_owned())
}

/// Why sending (or starting a draft) didn't work, in a sentence.
fn why(f: &Fault) -> String {
    match f {
        Fault::Provider(p) if p.reason == "fromNotVerified" => "This From address isn't verified in Gmail, so it can't send yet. Choose another From.".to_owned(),
        // The engine's round 12: an address the account had in From that Gmail no longer lists.
        Fault::Provider(p) if p.reason == "fromGone" => "This From address is no longer an address of this account. Choose another From.".to_owned(),
        Fault::Provider(p) if p.reason == "smtpTestRequired" => CANT_SEND.to_owned(),
        // Over the account's send_limit (the line by the files said so before Send).
        Fault::Provider(p) if p.reason == "messageTooLarge" => "Its files are over what this account can send in one message. Remove some files, or send them in two messages.".to_owned(),
        Fault::Provider(p) if matches!(p.reason, "attachmentNotReady" | "attachmentsNotReady") => crate::words::FILE_NOT_READY.to_owned(),
        // The engine checks its own copy of each file (taken when it was attached) before sending
        // (round 5): the person's original isn't involved, and nothing was sent.
        Fault::Provider(p) if p.reason == "attachmentDamaged" => crate::words::FILE_COPY_DAMAGED.to_owned(),
        Fault::Provider(p) if p.reason == "attachmentMissing" => crate::words::FILE_COPY_MISSING.to_owned(),
        Fault::Invalid => "One of the addresses can't be used. Check the recipients.".to_owned(),
        f => crate::mail::dir::sentence(*f).to_owned(),
    }
}

/// What an engine request was for.
#[derive(Clone, Debug)]
pub enum Ask {
    Begin { local: String },
    Save { id: String },
    /// The engine's revision of a draft whose save went unanswered (the service went away) or
    /// came from an older one (it was edited on another device): then what's written is saved.
    Reread { id: String },
    /// Whether a draft that couldn't be read again is gone (its account's drafts).
    Gone { id: String },
    /// Whether a send that went unanswered began: what's on its way from its account.
    Unsure { out: u64 },
    Discard,
    Send { out: u64 },
    Undo { out: u64 },
    /// Round 18: an invitation's answer taken back (Undo, or a changed answer in its place):
    /// no draft comes of it. `replaced`: a later answer took its place.
    TakeBack { out: u64, replaced: bool },
    Poll { out: u64 },
    Drive { out: u64 },
    Retry { out: u64 },
    /// A rejected message: its draft, back in the engine as it was.
    Recover { out: u64 },
    List,
    Get,
    ListOut,
    /// A change the subscription reported for a message not followed yet.
    Adopt,
    UndoDiscard,
    People { query: String },
    /// The name the engine knows for an address committed bare (pasted, or typed then a comma).
    Name { address: String },
    /// The original of a reply begun as `local`, fetched so the engine can begin it again.
    Original { local: String },
    /// "Try now": the account checked at once. Nothing to do with the answer.
    Check,
    /// The image senders' list, asked for or changed.
    Images,
    /// A file operation on a draft (`FileOp`); the token of an attach.
    Files { id: String, token: Option<u64> },
    /// How much of an account's Sent is from each of its addresses (Settings' signature order).
    SentCounts,
    /// FlushDraft: nothing to do with the answer.
    Flush,
    /// "Keep this one": the other version kept as its own draft first (ContinueDraft), then this
    /// one saved over the account's copy (ResolveDraft): neither loses a word.
    KeepOther { id: String },
    /// ResolveDraft's answer.
    Resolve { id: String },
    /// The account's drafts, to find the other version of a draft changed elsewhere: kept as
    /// its own draft first ("Keep this one"), or opened ("Open the other").
    FindOther { id: String, account: String, at_ms: i64, open: bool },
    /// Stopping a large send going up.
    Cancel { out: u64 },
}

impl Ask {
    /// Answered from the profile on this computer (headless runs wait for these).
    pub fn local(&self) -> bool {
        !matches!(self, Ask::Drive { .. } | Ask::Retry { .. } | Ask::Original { .. } | Ask::Check | Ask::Files { .. } | Ask::Cancel { .. })
    }
}

/// What the app should show for an engine answer.
#[derive(Debug)]
pub enum Happened {
    /// The engine made the draft begun as `local`, filling in what it knows.
    Began { local: String, draft: Draft },
    /// The engine couldn't begin it.
    NotBegun { local: String, why: String },
    /// Undo returned the draft as it was before Send.
    Back(Draft),
    /// It didn't send: back as a draft, with why.
    Failed(Draft, String),
    /// Whether it arrived isn't known.
    Unclear(u64),
    /// Undo came too late: it's on its way.
    TooLate(u64),
    /// Sent again: a new hold of this many seconds.
    HeldAgain(u64, f64),
    /// Found on its way after a restart, still in its hold for this many seconds.
    Resumed(u64, f64),
    /// Round 18: an invitation's answer in its hold: what it is ("Accepted"), for this many
    /// seconds.
    Answered(u64, &'static str, f64),
    /// Round 18: an invitation's answer taken back by Undo (the engine's id): unanswered again.
    TakenBack(i64),
    /// It has gone: its subject.
    Gone(String),
    /// The hold is over and it's waiting to be able to go: its subject.
    Waiting(String),
    /// It can't go until its account is signed in again: the account, and its subject.
    NeedsSignIn { account: String, subject: String },
    /// One plain line for the notice.
    Note(String),
    /// One quiet line under the message being written.
    Line(String),
    /// An account draft's files as the engine now has them; `token` is the attach just answered.
    Files { id: String, token: Option<u64>, list: Vec<Attached> },
    /// A file couldn't be attached (or taken off).
    FileRefused { id: String, token: Option<u64>, fault: Fault },
    /// Where a draft is saved changed (the engine's DraftChange).
    Server(String, inbox_api::DraftServer),
    /// "Keep this one": the other version was kept as its own draft (its subject).
    KeptOther(String),
    /// Already sent from elsewhere: its conversation (account, id) and the sent message, and
    /// whether words only here were kept as a new draft.
    SentElsewhere { thread: Option<(String, String)>, entry: Option<String>, kept: bool },
    /// "Open the other": the account's version of a draft changed elsewhere, to continue.
    OpenOther { account: String, entry: String, conversation: Option<String> },
}

/// Why a file couldn't be attached to an account's draft, in a sentence with its name.
fn attach_refused(f: &Fault, name: &str) -> String {
    let template = match f {
        Fault::Provider(p) if p.reason == "attachmentTooLarge" => "“{name}” is over the 64 MB one file can be, so it isn't attached.",
        Fault::Provider(p) if p.reason == "tooManyAttachments" => "“{name}” isn't attached: a message can carry 100 files.",
        Fault::Provider(p) if p.reason == "diskFull" => concat!("There isn't room on ", mac!(), " to keep a copy of “{name}”, so it isn't attached."),
        Fault::Provider(p) if p.reason == "fileUnreadable" => "“{name}” couldn't be read, so it isn't attached.",
        Fault::Offline => "“{name}” couldn't be fetched: the server can't be reached. Try again when it can.",
        _ => "“{name}” couldn't be attached. Try attaching it again.",
    };
    crate::words::fill(template, &[("name", name)])
}

/// Why the server turned a message down, in the app's words. The server's own text is shown as
/// plain text, on one line.
fn failure_words(f: Option<&inbox_api::SendFailure>) -> String {
    use inbox_api::SendFailure as F;
    match f {
        Some(F::RecipientRefused) => "The server refused a recipient address.".to_owned(),
        Some(F::MessageTooLarge) => "The message is larger than the server allows.".to_owned(),
        Some(F::SignInNeeded) => "Sign in to this account again in Settings › Accounts, then send it again.".to_owned(),
        Some(F::SenderNotAllowed) => crate::words::SENDER_REFUSED.to_owned(),
        Some(F::SubmissionDisabled) => "The server refused the message because the organization disabled SMTP for this mailbox.".to_owned(),
        Some(F::RateLimited { retry_after }) => crate::words::plural(retry_after.map_or(1, |s| s.div_ceil(60).max(1) as usize), "The server asked Crypt to wait before sending more. Try again in a minute.", "The server asked Crypt to wait before sending more. Try again in {n} minutes."),
        Some(F::ServerSaidNo { text, .. }) if !text.trim().is_empty() => {
            // Its words, without the reply code ahead of them ("550 5.7.1").
            let words: Vec<&str> = text.split_whitespace().skip_while(|w| w.trim_end_matches('-').chars().all(|c| c.is_ascii_digit() || c == '.')).collect();
            let line: String = words.join(" ").chars().take(160).collect();
            if line.is_empty() { REJECTED.to_owned() } else { format!("The server refused the message: “{line}”.") }
        }
        _ => REJECTED.to_owned(),
    }
}

pub struct Outbox {
    /// Per account, the Mac that fetches it when that isn't this one: where a relayed message goes.
    pub relays: HashMap<String, String>,
    file: Option<PathBuf>,
    /// The profile: account drafts' files are kept in it (compose-attachments.json), pasted
    /// pictures in compose-files.
    dir: Option<PathBuf>,
    /// What this app keeps of an account draft that the engine doesn't, by draft id.
    files: HashMap<String, Local>,
    drafts: Vec<Draft>,
    pub outgoing: Vec<Outgoing>,
    /// Round 18: invitation answers on their way, by the engine's id: the invitation (its
    /// message) and what the answer is, in the hold's words. Undo takes one back; a changed
    /// answer takes the held one's place.
    answers: HashMap<i64, (String, &'static str)>,
    /// Round 18: conversations of messages sent with files, this session: their rows are marked
    /// from the first frame (Mail::set_sent_files).
    sent_files: Vec<Key>,
    /// The last draft discarded and when its Undo runs out (ms): the engine's is deleted then.
    discarded: Option<(Draft, i64)>,
    seq: u64,
    queue: Vec<(Command, Ask)>,
    /// The mail is the service's, which comes back when it goes away: a request it left
    /// unanswered is asked again where that's safe.
    pub comes_back: bool,
    /// Drafts the server the app is on may not have (it was on another one when they were written):
    /// the next save puts the whole of each there.
    carry: HashSet<String>,
    /// The server the app is on ("" for this Mac's own, until the first move names it).
    on: String,
    /// What each draft said when it was last saved on each server it went to: one with an older
    /// version is given the newest when the app is back on it.
    held: HashMap<String, HashMap<String, u64>>,
    /// What the save on its way said, until it's answered.
    sent_said: HashMap<String, u64>,
    /// Drafts whose revision was read again and whose save hasn't been answered since.
    reread: HashSet<String>,
    /// What this app knows each engine draft to have said (read from the engine, or saved to it),
    /// the last few: anything else it's found saying was written on another device.
    known: HashMap<String, std::collections::VecDeque<u64>>,
    saving: HashSet<String>,
    again: HashSet<String>,
    /// Drafts begun again whose fields are kept once the engine has made them.
    keep: HashSet<String>,
    /// Drafts dropped before the engine made them.
    drop: HashSet<String>,
    listed: HashSet<String>,
    /// Replies the engine couldn't begin once, waiting for their original.
    retried: HashSet<String>,
    happened: Vec<Happened>,
    /// People matching what's typed in a recipient field: (name, address), and the query.
    pub people: Vec<(String, String)>,
    pub people_query: String,
    /// Of `people`, the addresses the impostor guard would doubt (lowercased): ones with the name
    /// of someone the person writes to at another address, never written to themselves (W7).
    people_doubt: Vec<String>,
    /// Names found for addresses committed bare: (address, name), until applied.
    named: Vec<(String, String)>,
    /// The demo's drafts file couldn't be written the last time (a full disk, a read-only
    /// folder): closing a draft says so instead of "Draft saved".
    pub write_failed: std::cell::Cell<bool>,
    /// The engine's "always show images" senders (Settings › Images), once it has answered.
    pub image_senders: Option<Vec<inbox_api::ImageSender>>,
    /// The list changed since the app last took it (`take_images`).
    images_changed: bool,
    /// Drafts to save to the account at once once their last save is answered (the composer
    /// closed: FlushDraft after it, never before, so the account gets the last words).
    flush_wanted: HashSet<String>,
    /// The seconds a waiting message's line counts down from, as last drawn.
    countdown: Option<i64>,
    /// Messages in Sent from each send-as address (lowercased), as the engine counted them when
    /// Settings last opened: its signature rows go in order of use (round 12).
    pub sent_counts: std::collections::BTreeMap<String, usize>,
    /// File operations on account drafts not sent yet, by draft id, in order.
    file_ops: Vec<(String, FileOp)>,
    /// File requests taken back before they were answered: their files come off when they are.
    cancelled: HashSet<u64>,
    /// Messages whose account needs signing in again, said.
    told_sign_in: HashSet<u64>,
    /// File requests answered, taken or refused.
    files_done: HashSet<u64>,
    token: u64,
}

/// What this app keeps of account drafts that the engine doesn't, by draft id, in the profile.
const FILES_FILE: &str = "compose-local.json";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Local {
    #[serde(default)]
    attachments: Vec<Attached>,
    #[serde(default)]
    begun_in: Option<(String, String)>,
    #[serde(default)]
    signature: String,
    #[serde(default)]
    given_subject: String,
}
/// Where pasted pictures are written, in the profile.
pub const PASTED_DIR: &str = "compose-files";

/// Writes f whole or not at all: a .tmp beside it, synced, renamed over it. A full disk leaves
/// the last good file, never an empty one.
/// A debug build's record of saving, for the crash proof (INBOX_TEST_SAVE_LOG=FILE): one line
/// per change to the open draft ("edit" and the message's length), per save sent to the engine
/// ("send") and per save the store confirmed ("saved"), each after the wall clock in ms, written
/// and flushed at once so a kill leaves it whole up to the moment.
fn save_log(line: impl FnOnce() -> String) {
    if !cfg!(debug_assertions) {
        return;
    }
    thread_local! {
        static LOG: std::cell::RefCell<Option<Option<std::fs::File>>> = const { std::cell::RefCell::new(None) };
    }
    LOG.with_borrow_mut(|log| {
        let file = log.get_or_insert_with(|| inbox_api::lab_var_os!("INBOX_TEST_SAVE_LOG").and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok()));
        if let Some(f) = file {
            use std::io::Write as _;
            let ms = inbox_core::time::since_epoch().as_millis();
            let _written = writeln!(f, "{ms} {}", line());
        }
    });
}

fn write_whole(f: &Path, bytes: &[u8]) -> bool {
    let tmp = f.with_extension("tmp");
    let written = std::fs::File::create(&tmp).and_then(|mut file| {
        use std::io::Write as _;
        file.write_all(bytes)?;
        file.sync_all()
    });
    match written.and_then(|()| std::fs::rename(&tmp, f)) {
        Ok(()) => true,
        Err(_) => {
            let _removed = std::fs::remove_file(&tmp);
            false
        }
    }
}

/// Pasted pictures no draft names any more (sent, discarded, removed), a week after they were
/// written: the folder is the app's own, nothing else lives there.
fn tidy_pasted(dir: Option<&Path>, files: &HashMap<String, Local>, drafts: &[Draft]) {
    let Some(dir) = dir else { return };
    let Ok(entries) = std::fs::read_dir(dir.join(PASTED_DIR)) else { return };
    let named: HashSet<PathBuf> = files
        .values()
        .flat_map(|l| l.attachments.iter())
        .chain(drafts.iter().flat_map(|d| d.fields.attachments.iter()))
        .filter_map(|a| match &a.source {
            Source::Pasted(p) => Some(p.clone()),
            _ => None,
        })
        .collect();
    let week = std::time::Duration::from_secs(7 * 24 * 3600);
    for e in entries.flatten() {
        let p = e.path();
        let old = e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok()).is_some_and(|age| age > week);
        if old && !named.contains(&p) {
            let _removed = std::fs::remove_file(&p);
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Saved {
    drafts: Vec<Draft>,
}

const UNDO_MS: i64 = (crate::mail::NOTICE_SECS * 1000.0) as i64;

impl Outbox {
    /// The demo's drafts, kept in `profile`.
    pub fn open(profile: Option<&Path>) -> Outbox {
        let file = profile.map(|p| p.join("compose-drafts.json"));
        let drafts = file.as_ref().and_then(|f| std::fs::read(f).ok()).and_then(|b| serde_json::from_slice::<Saved>(&b).ok()).map(|s| s.drafts).unwrap_or_default();
        let dir = profile.map(Path::to_path_buf);
        let files: HashMap<String, Local> = dir.as_ref().and_then(|d| std::fs::read(d.join(FILES_FILE)).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        tidy_pasted(dir.as_deref(), &files, &drafts);
        Outbox { relays: HashMap::new(), file, dir, files, drafts, outgoing: Vec::new(), answers: HashMap::new(), sent_files: Vec::new(), discarded: None, seq: 0, queue: Vec::new(), comes_back: false, carry: HashSet::new(), on: String::new(), held: HashMap::new(), sent_said: HashMap::new(), reread: HashSet::new(), known: HashMap::new(), saving: HashSet::new(), again: HashSet::new(), keep: HashSet::new(), drop: HashSet::new(), listed: HashSet::new(), retried: HashSet::new(), happened: Vec::new(), people: Vec::new(), people_query: String::new(), people_doubt: Vec::new(), named: Vec::new(), write_failed: std::cell::Cell::new(false), image_senders: None, images_changed: false, sent_counts: std::collections::BTreeMap::new(), flush_wanted: HashSet::new(), countdown: None, file_ops: Vec::new(), cancelled: HashSet::new(), files_done: HashSet::new(), told_sign_in: HashSet::new(), token: 0 }
    }

    /// The profile folder, where pasted pictures go.
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// Keeps what the engine doesn't of an account draft (its files; the conversation a reply
    /// that has to go as new was begun in) beside the profile, so it comes back after a quit or
    /// a restart; writes only when it changed.
    fn keep_files(&mut self, d: &Draft) {
        if !d.engine {
            return;
        }
        let now = Local { attachments: d.fields.attachments.iter().filter(|a| a.engine.is_none() && a.token.is_none()).cloned().collect(), begun_in: d.begun_in.clone(), signature: d.fields.signature.clone(), given_subject: d.fields.given_subject.clone() };
        if self.files.get(&d.id).unwrap_or(&Local::default()) == &now {
            return;
        }
        if now == Local::default() {
            self.files.remove(&d.id);
        } else {
            self.files.insert(d.id.clone(), now);
        }
        self.write_files();
    }

    fn forget_files(&mut self, id: &str) {
        if self.files.remove(id).is_some() {
            self.write_files();
        }
    }

    fn write_files(&self) {
        let Some(dir) = &self.dir else { return };
        if let Ok(b) = serde_json::to_vec(&self.files) {
            let _kept = write_whole(&dir.join(FILES_FILE), &b);
        }
    }

    /// An engine draft as this app shows it: with the files kept for it.
    fn with_files(&self, mut d: Draft) -> Draft {
        if let Some(l) = self.files.get(&d.id) {
            if d.fields.attachments.is_empty() {
                d.fields.attachments = l.attachments.clone();
            }
            if d.thread.is_none() && d.begun_in.is_none() {
                d.begun_in = l.begun_in.clone();
            }
            if d.fields.signature.is_empty() {
                d.fields.signature = l.signature.clone();
            }
            if d.fields.given_subject.is_empty() {
                d.fields.given_subject = l.given_subject.clone();
            }
        }
        d
    }

    fn write(&self) {
        let Some(f) = &self.file else { return };
        let demo: Vec<Draft> = self.drafts.iter().filter(|d| !d.engine).cloned().collect();
        if let Ok(b) = serde_json::to_vec(&Saved { drafts: demo }) {
            self.write_failed.set(!write_whole(f, &b));
        }
    }

    /// The engine requests to submit, and what each is for.
    pub fn take_queue(&mut self) -> Vec<(Command, Ask)> {
        std::mem::take(&mut self.queue)
    }
    /// Requests that couldn't go yet, before the ones made since.
    pub fn put_back(&mut self, mut rest: Vec<(Command, Ask)>) {
        rest.append(&mut self.queue);
        self.queue = rest;
    }
    pub fn take_happened(&mut self) -> Vec<Happened> {
        std::mem::take(&mut self.happened)
    }

    /// A token for a file request.
    pub fn next_token(&mut self) -> u64 {
        self.token += 1;
        self.token
    }

    /// Runs a file operation on an account's draft: now, or after the save or file operation in
    /// flight (each makes a new revision), or once the draft is begun.
    pub fn file_op(&mut self, draft: &str, op: FileOp) {
        self.file_ops.push((draft.to_owned(), op));
        self.next_file_op(draft);
    }

    /// A file request taken back before it was answered: its file comes off when it is.
    pub fn cancel_file(&mut self, token: u64) {
        let before = self.file_ops.len();
        self.file_ops.retain(|(_, op)| op.token() != Some(token));
        if self.file_ops.len() == before {
            self.cancelled.insert(token);
        }
    }

    /// Sends the draft's next file operation when nothing else is in flight for it; true when one
    /// went.
    /// Reads an account draft's files again (`GetDraft` through `Ask::Files`): a forwarded or
    /// saved draft's part turns Ready or Failed in the engine without a new revision, so while
    /// one is Fetching the composer asks (`Composer::poll_files`). Not while a save or a file
    /// operation is under way for it.
    pub fn refresh_files(&mut self, id: &str) -> bool {
        if self.saving.contains(id) || id.starts_with("pending-") {
            return false;
        }
        self.saving.insert(id.to_owned());
        self.queue.push((Command::GetDraft(id.to_owned()), Ask::Files { id: id.to_owned(), token: None }));
        true
    }

    fn next_file_op(&mut self, id: &str) -> bool {
        if self.saving.contains(id) || id.starts_with("pending-") {
            return false;
        }
        let Some(at) = self.file_ops.iter().position(|(d, _)| d == id) else { return false };
        let (_, op) = self.file_ops.remove(at);
        self.queue.push((op.command(id), Ask::Files { id: id.to_owned(), token: op.token() }));
        self.saving.insert(id.to_owned());
        true
    }

    /// A save or file operation for `id` answered: its next file operation, else a save asked
    /// for meanwhile, else the sends waiting on it.
    fn settled(&mut self, id: &str) {
        if self.next_file_op(id) {
            return;
        }
        if self.again.remove(id) {
            self.queue_save(id);
            return;
        }
        for out in self.waiting_on(id) {
            self.try_send(out);
        }
    }

    /// Asks the engine about the senders whose images always show: `ImageSenders`,
    /// `AllowImages` or `ForbidImages`, each answered with the whole list.
    pub fn images(&mut self, c: Command) {
        self.queue.push((c, Ask::Images));
    }
    /// The image senders' list, when it changed since the last time.
    pub fn take_images(&mut self) -> Option<&[inbox_api::ImageSender]> {
        if !std::mem::take(&mut self.images_changed) {
            return None;
        }
        self.image_senders.as_deref()
    }

    /// Save to the account now (the composer closed or the draft was set aside), after the save
    /// in flight, if any.
    pub fn flush(&mut self, id: &str) {
        if !self.find_mut(id).is_some_and(|d| d.engine) {
            return;
        }
        if self.saving.contains(id) || self.again.contains(id) {
            self.flush_wanted.insert(id.to_owned());
        } else {
            self.queue.push((Command::FlushDraft { id: id.to_owned() }, Ask::Flush));
        }
    }

    /// A draft the engine ended (sent from another device): forgotten here, without a discard.
    pub fn forget(&mut self, id: &str) {
        self.drafts.retain(|x| x.id != id);
        self.write();
    }

    /// The account's drafts asked for, to find the other version of `id` (changed elsewhere at
    /// `at_ms`): kept as its own draft, or opened.
    pub fn find_other(&mut self, id: &str, account: &str, at_ms: i64, open: bool) {
        self.queue.push((Command::DraftRows { account: Some(account.to_owned()), limit: 100 }, Ask::FindOther { id: id.to_owned(), account: account.to_owned(), at_ms, open }));
    }

    /// A draft changed elsewhere: the account checked at once, so its other version is here by
    /// the time the person chooses.
    pub fn check_account(&mut self, account: &str) {
        self.queue.push((Command::CheckNow(Some(account.to_owned())), Ask::Check));
    }

    /// "Keep this one" with a conflict: the account's other version continued as its own draft,
    /// then this one saved over the account's copy (the KeepOther answer queues it).
    pub fn keep_other(&mut self, id: &str, account: &str, entry: &str) {
        self.queue.push((Command::ContinueDraft { account: account.to_owned(), entry: entry.to_owned() }, Ask::KeepOther { id: id.to_owned() }));
    }

    /// A draft opened from the account (continued): its words are the account's.
    pub fn from_account(&mut self, id: &str) {
        if let Some(x) = self.find_mut(id) {
            x.account_words = Some(words_key(&x.fields));
        }
    }

    /// The account's copy was sent elsewhere and the engine ended this draft: what was written
    /// here past the account's words is kept as a new draft (returned), the rest goes.
    pub fn ended_elsewhere(&mut self, d: Draft) -> Option<Draft> {
        // The engine already ended it: nothing to discard there.
        self.drafts.retain(|x| x.id != d.id);
        self.forget_files(&d.id);
        save_log(|| format!("ended-elsewhere kept={}", own_words(&d)));
        if !own_words(&d) {
            return None;
        }
        let from = (!d.fields.from.is_empty()).then(|| d.fields.from.clone());
        let mut kept = d;
        kept.server = inbox_api::DraftServer::Local;
        kept.account_words = None;
        kept.other = None;
        Some(self.again(kept, from))
    }

    /// "Keep it" (deleted elsewhere): saved to the account again, as a new copy.
    pub fn resolve(&mut self, id: &str) {
        self.queue.push((Command::ResolveDraft { id: id.to_owned(), keep: inbox_api::DraftKeep::Local }, Ask::Resolve { id: id.to_owned() }));
    }

    /// The engine's word on where a draft is saved (Engine::subscribe_drafts). Returns whether
    /// it's one of ours.
    pub fn draft_changed(&mut self, ch: inbox_api::DraftChange) -> bool {
        // Sent elsewhere while on its way here (Send's own save found it): it never comes back
        // to the composer with Send, whatever the send's answer says next.
        if ch.server == inbox_api::DraftServer::SentElsewhere
            && let Some(at) = self.outgoing.iter().position(|o| o.draft.id == ch.id && !matches!(o.state, SendState::Sent))
        {
            let o = self.outgoing.remove(at);
            let thread = o.draft.thread.clone();
            let kept = self.ended_elsewhere(o.draft).is_some();
            self.happened.push(Happened::SentElsewhere { thread, entry: None, kept });
            return true;
        }
        let Some(x) = self.find_mut(&ch.id) else { return false };
        if ch.other.is_some() {
            x.other.clone_from(&ch.other);
        }
        if x.server == ch.server {
            return false;
        }
        note_server(x, &ch.server);
        self.happened.push(Happened::Server(ch.id, ch.server));
        true
    }

    /// Asks each account how much of its Sent is from each address (Settings opening).
    pub fn ask_sent_counts(&mut self, accounts: impl Iterator<Item = String>) {
        for account in accounts {
            self.queue.push((Command::SentCounts { account }, Ask::SentCounts));
        }
    }

    /// Lists the drafts kept for accounts not asked about yet.
    /// The draft subscription fell behind: each account's drafts listed again (their places on
    /// the account come with them).
    pub fn relist_drafts(&mut self) {
        for a in self.listed.clone() {
            self.queue.push((Command::ListDrafts(a), Ask::List));
        }
    }

    pub fn sync_accounts(&mut self, accounts: impl Iterator<Item = String>) {
        for a in accounts {
            if self.listed.insert(a.clone()) {
                self.queue.push((Command::ListDrafts(a.clone()), Ask::List));
                // Ready before Settings opens, so its signature rows don't reorder as it does.
                self.queue.push((Command::SentCounts { account: a.clone() }, Ask::SentCounts));
                self.queue.push((Command::ListOutgoing(a), Ask::ListOut));
            }
        }
    }

    fn find_mut(&mut self, id: &str) -> Option<&mut Draft> {
        if let Some(at) = self.drafts.iter().position(|d| d.id == id) {
            return Some(&mut self.drafts[at]);
        }
        if let Some((d, _)) = self.discarded.as_mut().filter(|(d, _)| d.id == id) {
            return Some(d);
        }
        self.outgoing.iter_mut().map(|o| &mut o.draft).find(|d| d.id == id)
    }

    /// A new draft. The demo's is filled in from `fields`; the engine fills in an account's own
    /// from the original (`parent`, its entry id).
    pub fn begin(&mut self, account: &str, engine: bool, mode: Mode, thread: Option<&Key>, parent: Option<String>, fields: Fields) -> Draft {
        self.seq += 1;
        let id = if engine { format!("pending-{}", self.seq) } else { format!("d{}-{}", now_ms(), self.seq) };
        let d = Draft { other: None, account_words: None, server: inbox_api::DraftServer::Local, id: id.clone(), account: account.to_owned(), mode, thread: thread.map(|k| (k.account.clone(), k.id.clone())), revision: i64::from(!engine), fields, engine, parent: parent.clone(), begun_in: None };
        self.drafts.push(d.clone());
        if engine {
            self.queue.push((Command::BeginDraft { from: None, account: account.to_owned(), mode: mode.engine(), parent, id: begin_id(&id) }, Ask::Begin { local: id }));
        }
        d
    }

    /// `d` as a new engine draft that keeps its fields (sent as `from` when given): a rejected
    /// message coming back, a new message moved to another account. Without its original it
    /// can only come back as a new message.
    fn again(&mut self, mut d: Draft, from: Option<String>) -> Draft {
        self.seq += 1;
        d.id = format!("pending-{}", self.seq);
        if d.parent.is_none() {
            d.mode = Mode::New;
        }
        self.keep.insert(d.id.clone());
        self.drafts.push(d.clone());
        self.queue.push((Command::BeginDraft { from, account: d.account.clone(), mode: d.mode.engine(), parent: d.parent.clone(), id: begin_id(&d.id) }, Ask::Begin { local: d.id.clone() }));
        d
    }

    /// An account is being removed: what it hadn't sent (in the hold, waiting, or for later; not
    /// what was already being handed over) comes out of here, as its drafts, with the engine's ids
    /// of the sends to take back.
    pub fn take_unsent(&mut self, account: &str) -> (Vec<Draft>, Vec<i64>) {
        let unsent = |o: &Outgoing| {
            let waits = o.why.as_ref().is_some_and(|(r, _)| r == "signIn");
            o.draft.account == account && (!o.claimed || waits) && matches!(o.state, SendState::Held { .. } | SendState::Waiting | SendState::Scheduled { .. })
        };
        let (its, others): (Vec<Outgoing>, Vec<Outgoing>) = std::mem::take(&mut self.outgoing).into_iter().partition(unsent);
        self.outgoing = others;
        (its.iter().map(|o| o.draft.clone()).collect(), its.iter().filter_map(|o| o.engine).collect())
    }

    /// An account was removed, its drafts with it.
    pub fn account_left(&mut self, account: &str) {
        self.outgoing.retain(|o| o.draft.account != account);
        let ids: Vec<String> = self.drafts.iter().filter(|d| d.account == account).map(|d| d.id.clone()).collect();
        for id in ids {
            self.drop_local(&id);
        }
        self.listed.remove(account);
        if self.discarded.as_ref().is_some_and(|(d, _)| d.account == account) {
            self.discarded = None;
        }
    }

    /// A draft the engine no longer has: forgotten here, with nothing asked of the engine.
    pub fn drop_local(&mut self, id: &str) {
        self.drafts.retain(|d| d.id != id);
        self.forget_files(id);
        self.file_ops.retain(|(d, _)| d != id);
        self.again.remove(id);
        self.reread.remove(id);
        self.saving.remove(id);
    }

    /// What was being written from an account that's gone, as a new message of `account`'s: its
    /// words and recipients, and the files still on this computer.
    pub fn taken_on(&mut self, mut d: Draft, account: &str) -> Draft {
        d.account = account.to_owned();
        d.mode = Mode::New;
        d.parent = None;
        d.thread = None;
        d.begun_in = None;
        d.server = inbox_api::DraftServer::Local;
        d.account_words = None;
        d.other = None;
        d.fields.from = String::new();
        d.fields.attachments.retain(|a| a.path().is_some());
        for a in &mut d.fields.attachments {
            a.engine = None;
            a.token = None;
        }
        self.again(d, None)
    }

    /// A new message moved to another account (From changed): the old draft goes, a new one
    /// keeps what was written.
    pub fn moved(&mut self, mut d: Draft, account: &str, from: String) -> Draft {
        self.drop_draft(&d.id);
        d.account = account.to_owned();
        d.fields.from = from.clone();
        if d.engine {
            return self.again(d, Some(from));
        }
        self.drafts.push(d.clone());
        self.write();
        d
    }

    pub fn save(&mut self, d: &mut Draft) {
        if !d.engine {
            d.revision += 1;
            match self.drafts.iter_mut().find(|x| x.id == d.id) {
                Some(x) => *x = d.clone(),
                None => self.drafts.push(d.clone()),
            }
            self.write();
            return;
        }
        match self.drafts.iter_mut().find(|x| x.id == d.id) {
            Some(x) => {
                x.fields = d.fields.clone();
                d.revision = x.revision;
            }
            None => self.drafts.push(d.clone()),
        }
        // The outbox's own record: the composer's copy doesn't carry begun_in.
        if let Some(kept) = self.drafts.iter().find(|x| x.id == d.id).cloned() {
            self.keep_files(&kept);
        }
        if !d.pending() {
            self.queue_save(&d.id);
        }
    }

    fn queue_save(&mut self, id: &str) {
        if self.saving.contains(id) {
            self.again.insert(id.to_owned());
            return;
        }
        let Some(d) = self.find_mut(id) else { return };
        let from = (!d.fields.from.is_empty()).then(|| d.fields.from.clone());
        save_log(|| format!("send {}", d.fields.body.len()));
        let said = said(&d.fields);
        let (account, mode, parent, revision, fields, quote) = (d.account.clone(), d.mode.engine(), d.parent.clone(), d.revision, engine_fields(&d.fields), d.fields.quote.clone());
        let cmd = if self.carry.contains(id) {
            Command::PutDraft { id: id.to_owned(), account, mode, parent, from, revision, fields, quote }
        } else {
            Command::SaveDraftParts { id: id.to_owned(), revision, fields, quote, from }
        };
        self.knows(id, said);
        self.sent_said.insert(id.to_owned(), said);
        self.queue.push((cmd, Ask::Save { id: id.to_owned() }));
        self.saving.insert(id.to_owned());
    }

    fn knows(&mut self, id: &str, said: u64) {
        let list = self.known.entry(id.to_owned()).or_default();
        if !list.contains(&said) {
            list.push_back(said);
            if list.len() > 16 {
                list.pop_front();
            }
        }
    }

    /// The engine's version of a draft being saved here, when another device wrote it: kept as a
    /// draft of its own (a new message: its files stay with the first) before this one is saved
    /// over it.
    fn keep_theirs(&mut self, d: &inbox_api::Draft) {
        let mut theirs = from_engine(d.clone(), None);
        let now = said(&theirs.fields);
        if self.known.get(&d.id).is_none_or(|list| list.contains(&now)) {
            return;
        }
        self.knows(&d.id, now);
        let (f, ours) = (&theirs.fields, self.find_mut(&d.id).map(|x| x.fields.clone()).unwrap_or_default());
        if said_nothing(f) || said(&ours) == now {
            return;
        }
        theirs.parent = None;
        theirs.thread = None;
        theirs.fields.attachments.clear();
        theirs.server = inbox_api::DraftServer::Local;
        let from = (!theirs.fields.from.is_empty()).then(|| theirs.fields.from.clone());
        let subject = theirs.fields.subject.clone();
        self.again(theirs, from);
        self.happened.push(Happened::KeptOther(subject));
    }

    /// A draft whose save went unanswered: the engine's revision of it, then what's written.
    fn read_again(&mut self, id: &str) {
        self.reread.insert(id.to_owned());
        self.saving.insert(id.to_owned());
        self.queue.push((Command::GetDraft(id.to_owned()), Ask::Reread { id: id.to_owned() }));
    }

    /// Drops a draft at once, without Undo (an empty one left behind).
    pub fn drop_draft(&mut self, id: &str) {
        let Some(at) = self.drafts.iter().position(|d| d.id == id) else { return };
        let d = self.drafts.remove(at);
        self.forget_files(&d.id);
        if !d.engine {
            self.write();
        } else if d.pending() {
            self.drop.insert(d.id);
        } else {
            self.queue.push((Command::DiscardDraft { id: d.id, revision: d.revision }, Ask::Discard));
        }
    }

    /// Discard, which Undo can take back until `now_ms` plus the notice's time (the engine
    /// keeps a discarded draft ten seconds for it).
    pub fn discard(&mut self, id: &str, now_ms: i64) {
        self.flush_discarded();
        if let Some(at) = self.drafts.iter().position(|d| d.id == id) {
            let d = self.drafts.remove(at);
            if !d.engine {
                self.write();
            } else if !d.pending() && !self.saving.contains(&d.id) {
                self.queue.push((Command::DiscardDraft { id: d.id.clone(), revision: d.revision }, Ask::Discard));
            }
            // (A save in flight discards it once it has its revision.)
            self.discarded = Some((d, now_ms + UNDO_MS));
        }
    }

    fn flush_discarded(&mut self) {
        if let Some((d, _)) = self.discarded.take() {
            self.forget_files(&d.id);
        }
    }

    /// Undo a discard: the demo's at once; the engine's when it answers (`Happened::Back`).
    pub fn undo_discard(&mut self) -> Option<Draft> {
        let (d, _) = self.discarded.take()?;
        if d.engine && !d.pending() {
            self.queue.push((Command::UndoDiscardDraft { id: d.id.clone(), revision: d.revision }, Ask::UndoDiscard));
            self.discarded = Some((d, i64::MAX));
            return None;
        }
        self.drafts.push(d.clone());
        if !d.engine {
            self.write();
        }
        Some(d)
    }

    /// Asks who matches what's typed in a recipient field.
    /// Asks for the name of someone committed by address alone; it's applied when it comes
    /// (`Composer::apply_names`).
    pub fn ask_name(&mut self, address: &str) {
        self.queue.push((Command::People { account: None, query: address.to_owned(), limit: 6 }, Ask::Name { address: address.to_owned() }));
    }

    pub fn ask_people(&mut self, query: &str) {
        let q = query.trim().to_owned();
        if q == self.people_query {
            return;
        }
        self.people_query.clone_from(&q);
        if q.is_empty() {
            self.people.clear();
            return;
        }
        self.queue.push((Command::People { account: None, query: q.clone(), limit: 6 }, Ask::People { query: q }));
    }

    /// The engine reported a change to a message on its way: ask for its snapshot.
    /// Round 18: the engine's id `eid` is an answer to the invitation `message` (the reader's).
    /// An earlier answer to it still in its hold is taken back, so one answer is held, not two.
    /// Returns the ones taken back, for their Undo to be forgotten.
    pub fn mark_answer(&mut self, eid: i64, message: String, words: &'static str) -> Vec<u64> {
        let earlier: Vec<u64> = self
            .outgoing
            .iter()
            .filter(|o| o.engine.is_some_and(|e| e != eid && self.answers.get(&e).is_some_and(|(m, _)| *m == message)))
            .filter(|o| !o.claimed && matches!(o.state, SendState::Held { .. } | SendState::Waiting))
            .map(|o| o.id)
            .collect();
        self.answers.insert(eid, (message, words));
        for &out in &earlier {
            self.take_back(out, true);
        }
        earlier
    }

    /// Conversations of messages sent with files this session (their rows show files at once).
    pub fn sent_files(&self) -> &[Key] {
        &self.sent_files
    }

    /// Whether this message on its way is an invitation's answer.
    pub fn is_answer(&self, out: u64) -> bool {
        self.outgoing.iter().any(|o| o.id == out && o.engine.is_some_and(|e| self.answers.contains_key(&e)))
    }

    /// An answer taken back: gone, with no draft. Until the engine's own command for it is on
    /// main (its round 13), this is its Undo with the draft it returns discarded at once.
    fn take_back(&mut self, out: u64, replaced: bool) {
        let Some(o) = self.outgoing.iter_mut().find(|o| o.id == out) else { return };
        let Some(eid) = o.engine else { return };
        o.undo = true;
        o.asking = true;
        self.queue.push((Command::UndoSend(eid), Ask::TakeBack { out, replaced }));
    }

    pub fn changed(&mut self, id: i64) {
        match self.outgoing.iter_mut().find(|o| o.engine == Some(id)) {
            // A stop asked for while it went up (`CancelSend`) is followed too: "canceled" brings
            // the draft back (`moved_to`). The hold's Undo is answered by its own request.
            Some(o) if !o.undo || o.progress.is_some() => {
                o.asking = true;
                let out = o.id;
                self.queue.push((Command::Outgoing(id), Ask::Poll { out }));
            }
            Some(_) => {}
            None => self.queue.push((Command::Outgoing(id), Ask::Adopt)),
        }
    }

    /// The subscription fell behind: list again.
    pub fn relist(&mut self) {
        for a in self.listed.clone() {
            self.queue.push((Command::ListOutgoing(a), Ask::ListOut));
        }
    }

    /// Follows a snapshot found by listing or a change: one on its way, or not sure.
    fn adopt(&mut self, s: &inbox_api::Outgoing, now_ms: i64) {
        if self.outgoing.iter().any(|o| o.engine == Some(s.id)) || !(matches!(s.state.as_str(), "held" | "submitting" | "uncertain" | "unconfirmed" | "scheduled" | "relayed") || (s.state == "rejected" && matches!(s.failure, Some(inbox_api::SendFailure::MaybeSentElsewhere { .. })))) || s.check_to.is_some() {
            return;
        }
        let mut draft = from_engine(s.draft.clone(), None);
        if let Some(c) = &s.conversation {
            draft.thread = Some((s.account.clone(), c.clone()));
        }
        draft.fields.from.clone_from(&s.sender);
        self.seq += 1;
        let state = match s.state.as_str() {
            "scheduled" => scheduled(s, now_ms),
            "relayed" => SendState::Relayed { mac: self.relay_mac(&s.account) },
            "rejected" => SendState::Maybe,
            "uncertain" => SendState::Unclear,
            "unconfirmed" => SendState::NotFound,
            "held" if s.due_ms + WAIT_GRACE_MS <= now_ms => SendState::Waiting,
            _ => SendState::Held { due_ms: s.due_ms },
        };
        if let SendState::Held { due_ms } = state
            && due_ms > now_ms
        {
            let secs = (due_ms - now_ms) as f64 / 1000.0;
            self.happened.push(match self.answers.get(&s.id) {
                Some((_, words)) => Happened::Answered(self.seq, words, secs),
                None => Happened::Resumed(self.seq, secs),
            });
        }
        let claimed = matches!(s.state.as_str(), "submitting" | "relayed");
        let why = s.waiting.as_ref().filter(|w| w.reason != "held").map(|w| (w.reason.to_owned(), w.next_try_ms));
        self.outgoing.push(Outgoing { id: self.seq, engine: Some(s.id), draft, state, at_ms: now_ms, waiting: false, undo: false, claimed, asking: false, next_ms: 0, why, progress: s.progress, later: None, quiet: false, away: None });
    }

    /// The conversation's draft, if it has one.    /// The conversation's draft, if it has one.
    pub fn draft_for(&self, thread: &Key) -> Option<&Draft> {
        let here = |t: &Option<(String, String)>| t.as_ref().is_some_and(|(a, c)| *a == thread.account && *c == thread.id);
        self.drafts.iter().rev().find(|d| here(&d.thread) || here(&d.begun_in))
    }
    pub fn draft(&self, id: &str) -> Option<&Draft> {
        self.drafts.iter().find(|d| d.id == id)
    }
    /// New messages not sent yet, newest first.
    pub fn new_drafts(&self) -> impl Iterator<Item = &Draft> {
        self.drafts.iter().rev().filter(|d| d.thread.is_none())
    }
    /// Conversations with a draft, as list row keys.
    pub fn threads(&self) -> Vec<Key> {
        self.drafts.iter().filter_map(Draft::thread_key).collect()
    }
    /// Messages whose sending isn't known: (id, label, Send again offered).
    pub fn unclear(&self) -> Vec<(u64, String, bool)> {
        self.outgoing.iter().filter_map(|o| match o.state {
            SendState::NotFound => Some((o.id, o.draft.label(), true)),
            SendState::Unclear => Some((o.id, o.draft.label(), !o.draft.engine)),
            _ => None,
        }).collect()
    }

    /// Send: the draft leaves the drafts for the hold at once; the engine's is sent once any
    /// save in flight has its revision.
    pub fn send(&mut self, id: &str, now_ms: i64) -> Option<u64> {
        let at = self.drafts.iter().position(|d| d.id == id)?;
        let draft = self.drafts.remove(at);
        if !draft.engine {
            self.write();
        }
        self.seq += 1;
        let engine = draft.engine;
        let due_ms = now_ms + (HOLD_SECS * 1000.0) as i64;
        self.outgoing.push(Outgoing { id: self.seq, engine: None, draft, state: SendState::Held { due_ms }, at_ms: now_ms, waiting: engine, undo: false, claimed: false, asking: false, next_ms: 0, why: None, progress: None, later: None, quiet: false, away: None });
        if engine {
            self.try_send(self.seq);
        }
        Some(self.seq)
    }

    /// Send later: as Send, but the engine holds it until `at_ms` (`SendLater`). Only the
    /// engine's drafts (the demo has no outbox to keep it in).
    pub fn send_later(&mut self, id: &str, at_ms: i64, now_ms: i64) -> Option<u64> {
        let at = self.drafts.iter().position(|d| d.id == id && d.engine)?;
        let draft = self.drafts.remove(at);
        self.seq += 1;
        self.outgoing.push(Outgoing { id: self.seq, engine: None, draft, state: SendState::Scheduled { at_ms }, at_ms: now_ms, waiting: true, undo: false, claimed: false, asking: false, next_ms: 0, why: None, progress: None, later: Some(at_ms), quiet: false, away: None });
        self.try_send(self.seq);
        Some(self.seq)
    }

    /// Send now, on a scheduled message: it goes in ten seconds, with the ordinary hold's Undo
    /// (the engine's `Reschedule` takes a time at least 10 s ahead).
    /// Send anyway, on one refused as maybe sent: the engine holds it again, its resemblance
    /// check off, and it goes through the ordinary hold.
    pub fn send_anyway(&mut self, id: u64, now_ms: i64) -> Option<u64> {
        let o = self.outgoing.iter_mut().find(|o| o.id == id && o.state == SendState::Maybe)?;
        let op = o.engine?;
        o.state = SendState::Held { due_ms: now_ms + (HOLD_SECS * 1000.0) as i64 };
        o.asking = true;
        self.queue.push((Command::SendAnyway(op), Ask::Retry { out: id }));
        Some(id)
    }

    pub fn send_now(&mut self, id: u64, now_ms: i64) -> Option<u64> {
        let o = self.outgoing.iter_mut().find(|o| o.id == id && matches!(o.state, SendState::Scheduled { .. }))?;
        let op = o.engine?;
        let due_ms = now_ms + (HOLD_SECS * 1000.0) as i64 + 500;
        o.state = SendState::Held { due_ms };
        o.asking = true;
        self.queue.push((Command::Reschedule { op, at_ms: due_ms }, Ask::Retry { out: id }));
        Some(id)
    }

    /// Cancel, on a scheduled message: it isn't sent, and its words go back to Drafts.
    pub fn unschedule(&mut self, id: u64, now_ms: i64) {
        if let Some(o) = self.outgoing.iter_mut().find(|o| o.id == id && matches!(o.state, SendState::Scheduled { .. })) {
            o.quiet = true;
        }
        if let Some(d) = self.undo_send(id, now_ms) {
            // Taken back here at once (not yet the engine's): to Drafts, as the engine's answer does.
            self.happened.push(Happened::Note(crate::words::UNSCHEDULED.to_owned()));
            let _ = d;
        }
    }

    fn try_send(&mut self, out: u64) {
        let Some(o) = self.outgoing.iter_mut().find(|o| o.id == out) else { return };
        if !o.waiting || o.draft.pending() || self.saving.contains(&o.draft.id) {
            return;
        }
        // This server has to have it first.
        if self.carry.contains(&o.draft.id) {
            let id = o.draft.id.clone();
            return self.queue_save(&id);
        }
        o.waiting = false;
        o.asking = true;
        let cmd = match o.later {
            Some(at_ms) => Command::SendLater { id: o.draft.id.clone(), revision: o.draft.revision, at_ms },
            None => Command::SendDraft { id: o.draft.id.clone(), revision: o.draft.revision },
        };
        self.queue.push((cmd, Ask::Send { out }));
    }

    /// The app is on another Mac's server than before: what's on its way stays with the one that has
    /// it, drafts go along, and what this one has is listed. Nothing is sent again by this.
    pub fn changed_server(&mut self, from: Option<&str>, mac: &str, to: &str) {
        if let Some(from) = from
            && self.on.is_empty()
        {
            for m in self.held.values_mut() {
                if let Some(said) = m.remove("") {
                    m.insert(from.to_owned(), said);
                }
            }
        }
        to.clone_into(&mut self.on);
        let mut look = Vec::new();
        for o in self.outgoing.iter_mut().filter(|o| o.draft.engine) {
            match (o.away.take(), o.engine.take()) {
                (Some(a), _) if a.server == to => {
                    o.asking = false;
                    o.engine = a.engine;
                    if a.engine.is_none() {
                        o.asking = true;
                        o.away = Some(a);
                        look.push((o.draft.account.clone(), o.id));
                    }
                }
                (Some(a), _) => o.away = Some(a),
                (None, Some(id)) if from.is_some() => {
                    o.away = Some(Away { server: from.unwrap_or_default().to_owned(), mac: mac.to_owned(), engine: Some(id) });
                    o.asking = false;
                    o.undo = false;
                    o.progress = None;
                    o.why = None;
                    if matches!(o.state, SendState::Held { .. }) {
                        o.state = SendState::Waiting;
                    }
                }
                (None, id) => o.engine = id,
            }
        }
        for (account, out) in look {
            self.queue.push((Command::ListOutgoing(account), Ask::Unsure { out }));
        }
        self.carry = self.drafts.iter().chain(self.outgoing.iter().filter(|o| o.waiting).map(|o| &o.draft)).filter(|d| d.engine && !d.pending()).map(|d| d.id.clone()).collect();
        // One this server has an older version of (written here, then on another Mac) is given the
        // newest, with the same id, before anything else is asked of it.
        let mut held = std::mem::take(&mut self.held);
        held.retain(|id, _| self.find_mut(id).is_some());
        let behind: Vec<String> = held.iter().filter(|(id, m)| self.carry.contains(*id) && m.get(to).is_some_and(|s| self.drafts.iter().chain(self.outgoing.iter().map(|o| &o.draft)).find(|d| d.id == **id).is_some_and(|d| said(&d.fields) != *s))).map(|(id, _)| id.clone()).collect();
        self.held = held;
        for id in behind {
            let before = self.queue.len();
            self.queue_save(&id);
            if self.queue.len() > before
                && let Some(put) = self.queue.pop()
            {
                self.queue.insert(0, put);
            }
        }
        self.relist();
        self.relist_drafts();
    }

    /// What was asked of a server only it can answer, and that went with it: said as it is, never
    /// asked of another.
    pub fn parted(&mut self, ask: Ask, from: Option<&str>, mac: &str, now_ms: i64) {
        match ask {
            Ask::Send { out } | Ask::Unsure { out } => {
                let Some(o) = self.outgoing.iter_mut().find(|o| o.id == out) else { return };
                o.asking = false;
                o.state = SendState::Unclear;
                o.at_ms = now_ms;
                o.away = Some(Away { server: from.unwrap_or_default().to_owned(), mac: mac.to_owned(), engine: None });
                self.happened.push(Happened::Unclear(out));
            }
            Ask::Undo { out } | Ask::TakeBack { out, .. } | Ask::Cancel { out } => {
                if let Some(o) = self.outgoing.iter_mut().find(|o| o.id == out) {
                    o.undo = false;
                    o.asking = false;
                }
                self.happened.push(Happened::Note(crate::words::message_elsewhere(mac)));
            }
            Ask::Save { id } | Ask::Reread { id } | Ask::Gone { id } => {
                self.saving.remove(&id);
                self.reread.remove(&id);
                self.queue_save(&id);
            }
            other => self.answer(other, Err(Fault::Stale), now_ms),
        }
    }

    /// Whether nothing here is on its way to the server: a moment the app may move to another.
    pub fn quiet(&self) -> bool {
        self.queue.is_empty() && self.saving.is_empty() && self.file_ops.is_empty() && !self.outgoing.iter().any(|o| o.draft.engine && (o.asking || o.waiting || o.undo || (o.away.is_none() && matches!(o.state, SendState::Held { .. }))))
    }

    /// A draft put on this server goes on with the files that can follow it: those still on this Mac
    /// are attached again, and the others are said to have stayed.
    fn carried(&mut self, id: &str, here: &inbox_api::Draft) {
        if !self.carry.remove(id) {
            return;
        }
        let Some(x) = self.find_mut(id) else { return };
        let lost = |a: &Attached| a.engine.as_ref().is_some_and(|e| !here.attachments.iter().any(|h| h.id == e.id));
        let gone: Vec<Attached> = x.fields.attachments.iter().filter(|a| lost(a)).cloned().collect();
        if gone.is_empty() {
            return;
        }
        x.fields.attachments.retain(|a| !lost(a));
        let mut stayed = Vec::new();
        for mut a in gone {
            match a.path().map(Path::to_path_buf).filter(|p| p.is_file()) {
                Some(path) => {
                    let token = self.next_token();
                    self.file_ops.push((id.to_owned(), FileOp::Path { token, path, name: a.name.clone(), mime: a.mime.clone() }));
                    (a.engine, a.token) = (None, Some(token));
                    if let Some(x) = self.find_mut(id) {
                        x.fields.attachments.push(a);
                    }
                }
                None => stayed.push(a.name),
            }
        }
        let list = self.find_mut(id).map(|x| x.fields.attachments.clone()).unwrap_or_default();
        self.happened.push(Happened::Files { id: id.to_owned(), token: None, list });
        if !stayed.is_empty() {
            let names: Vec<&str> = stayed.iter().map(String::as_str).collect();
            self.happened.push(Happened::Line(crate::words::files_stayed(&crate::words::list_and(&names), names.len())));
            // A message that was to go with them waits for the person.
            for out in self.waiting_on(id) {
                self.fail(out, crate::words::files_stayed(&crate::words::list_and(&names), names.len()));
            }
        }
    }

    fn waiting_on(&self, id: &str) -> Vec<u64> {
        self.outgoing.iter().filter(|o| o.waiting && o.draft.id == id).map(|o| o.id).collect()
    }

    /// Undo within the hold: the draft as it was, now (the demo's, or one not handed to the
    /// engine yet) or once the engine returns it (`Happened::Back`).
    pub fn undo_send(&mut self, id: u64, now_ms: i64) -> Option<Draft> {
        if self.elsewhere(id) {
            return None;
        }
        // An invitation's answer is taken back, not opened to edit (round 18).
        if self.is_answer(id) && self.outgoing.iter().any(|o| o.id == id && !o.claimed && matches!(o.state, SendState::Held { .. } | SendState::Waiting)) {
            self.take_back(id, false);
            return None;
        }
        // Edit on one refused as maybe sent: its words come back as a draft of their own (the
        // engine keeps the refused one, which nothing sends now).
        if let Some(at) = self.outgoing.iter().position(|o| o.id == id && o.state == SendState::Maybe) {
            let o = self.outgoing.remove(at);
            let from = (!o.draft.fields.from.is_empty()).then(|| o.draft.fields.from.clone());
            let mut d = o.draft;
            d.server = inbox_api::DraftServer::Local;
            d.account_words = None;
            return Some(self.again(d, from));
        }
        // Going up (a large message in chunks): Undo stops it, and the draft comes back when the
        // engine says it's canceled (`moved_to`).
        if let Some(o) = self.outgoing.iter_mut().find(|o| o.id == id && o.claimed && o.progress.is_some_and(|(s, t)| s < t)) {
            if let Some(eid) = o.engine {
                o.undo = true;
                o.asking = true;
                self.queue.push((Command::CancelSend(eid), Ask::Cancel { out: id }));
            }
            return None;
        }
        // In the hold, or waiting after it and not yet handed over.
        let at = self.outgoing.iter().position(|o| o.id == id && (matches!(o.state, SendState::Held { due_ms } if due_ms > now_ms) || matches!(o.state, SendState::Scheduled { .. }) || o.state == SendState::Waiting && !o.claimed))?;
        let o = &mut self.outgoing[at];
        if !o.draft.engine || o.waiting {
            let o = self.outgoing.remove(at);
            self.drafts.push(o.draft.clone());
            if !o.draft.engine {
                self.write();
            }
            return Some(o.draft);
        }
        o.undo = true;
        if let Some(eid) = o.engine {
            o.asking = true;
            self.queue.push((Command::UndoSend(eid), Ask::Undo { out: id }));
        }
        None
    }

    /// Moves sends on. The demo's complete here once the hold is over; the engine's are asked
    /// about while they're on their way. A discarded draft's Undo running out deletes it.
    /// Returns whether anything changed.
    pub fn tick(&mut self, now_ms: i64) -> bool {
        let mut changed = false;
        // A countdown shown ("trying again in 20 s"): drawn again as its second changes.
        let shown = self.outgoing.iter().filter(|o| o.state == SendState::Waiting).filter_map(|o| o.why.as_ref().and_then(|(_, n)| *n)).filter(|n| *n > now_ms && *n - now_ms <= 90_000).map(|n| (n - now_ms + 999) / 1000).min();
        if shown != self.countdown {
            self.countdown = shown;
            changed = true;
        }
        if self.discarded.as_ref().is_some_and(|(_, until)| *until <= now_ms) {
            self.flush_discarded();
        }
        let mut done = Vec::new();
        for o in &mut self.outgoing {
            // The engine's messages move on their own; its subscription says when. One whose
            // hold ended a moment ago and that nobody has taken is waiting to be able to go.
            if o.draft.engine {
                if let SendState::Held { due_ms } = o.state
                    && !o.claimed
                    && due_ms + WAIT_GRACE_MS <= now_ms
                {
                    o.state = SendState::Waiting;
                    o.at_ms = now_ms;
                    self.happened.push(Happened::Waiting(o.draft.fields.subject.clone()));
                    // Why it waits and when it's tried (`Outgoing.waiting`): the last snapshot was
                    // taken in the hold.
                    if let Some(eid) = o.engine {
                        self.queue.push((Command::Outgoing(eid), Ask::Poll { out: o.id }));
                    }
                    changed = true;
                }
                continue;
            }
            if let SendState::Held { due_ms } = o.state
                && due_ms <= now_ms
            {
                let all: Vec<&String> = o.draft.fields.to.iter().chain(&o.draft.fields.cc).chain(&o.draft.fields.bcc).collect();
                // The demo's stand-in for being offline: a recipient at wait.example waits.
                if all.iter().any(|a| address_of(a).ends_with("@wait.example")) {
                    o.state = SendState::Waiting;
                    o.at_ms = now_ms;
                    self.happened.push(Happened::Waiting(o.draft.fields.subject.clone()));
                    changed = true;
                    continue;
                }
                if all.iter().any(|a| address_of(a).ends_with("@fail.example")) {
                    done.push(o.id);
                } else if all.iter().any(|a| address_of(a).ends_with("@unclear.example")) {
                    o.state = SendState::Unclear;
                    self.happened.push(Happened::Unclear(o.id));
                } else {
                    o.state = SendState::Sent;
                    self.happened.push(Happened::Gone(o.draft.fields.subject.clone()));
                }
                o.at_ms = now_ms;
                changed = true;
            }
        }
        for id in done {
            if let Some(at) = self.outgoing.iter().position(|o| o.id == id) {
                let o = self.outgoing.remove(at);
                self.drafts.push(o.draft.clone());
                self.write();
                self.happened.push(Happened::Failed(o.draft, "The server refused a recipient address.".to_owned()));
            }
        }
        changed
    }

    /// A message another Mac has: nothing here can change it, which is said.
    fn elsewhere(&mut self, id: u64) -> bool {
        let Some(mac) = self.outgoing.iter().find(|o| o.id == id).and_then(|o| o.away.as_ref()).map(|a| a.mac.clone()) else { return false };
        self.happened.push(Happened::Note(crate::words::message_elsewhere(&mac)));
        true
    }

    /// "Check again" on a message whose sending isn't known: looks for it in Sent (the demo's
    /// was sent).
    pub fn check_again(&mut self, id: u64) {
        if self.elsewhere(id) {
            return;
        }
        let Some(o) = self.outgoing.iter_mut().find(|o| o.id == id && matches!(o.state, SendState::Unclear | SendState::NotFound)) else { return };
        match (o.draft.engine, o.engine) {
            (false, _) => o.state = SendState::Sent,
            (true, Some(eid)) => {
                o.asking = true;
                self.queue.push((Command::DriveOutgoing(eid), Ask::Drive { out: id }));
            }
            _ => {}
        }
    }

    /// "Try now" on a message waiting to send: the engine checks the account at once (its
    /// backoff cleared) and tries the message.
    pub fn try_now(&mut self, id: u64) {
        if self.elsewhere(id) {
            return;
        }
        let Some(o) = self.outgoing.iter_mut().find(|o| o.id == id && o.state == SendState::Waiting) else { return };
        if let Some(eid) = o.engine {
            o.asking = true;
            let account = o.draft.account.clone();
            self.queue.push((Command::CheckNow(Some(account)), Ask::Check));
            self.queue.push((Command::DriveOutgoing(eid), Ask::Drive { out: id }));
        }
    }

    /// "Send again": a new hold. The demo's at once (its unclear address resolves the second
    /// time); the engine's only once Sent has no match, when it answers (`Happened::HeldAgain`).
    pub fn send_again(&mut self, id: u64, now_ms: i64) -> Option<u64> {
        if self.elsewhere(id) {
            return None;
        }
        if self.outgoing.iter().any(|o| o.id == id && o.state == SendState::Maybe) {
            return self.send_anyway(id, now_ms);
        }
        let at = self.outgoing.iter().position(|o| o.id == id && matches!(o.state, SendState::Unclear | SendState::NotFound))?;
        if self.outgoing[at].draft.engine {
            let o = &mut self.outgoing[at];
            if let (SendState::NotFound, Some(eid)) = (&o.state, o.engine) {
                o.asking = true;
                self.queue.push((Command::RetrySend(eid), Ask::Retry { out: id }));
            }
            return None;
        }
        let mut o = self.outgoing.remove(at);
        for t in o.draft.fields.to.iter_mut().chain(o.draft.fields.cc.iter_mut()) {
            *t = t.replace("@unclear.example", "@example.test");
        }
        self.seq += 1;
        o.id = self.seq;
        o.state = SendState::Held { due_ms: now_ms + (HOLD_SECS * 1000.0) as i64 };
        self.outgoing.push(o);
        Some(self.seq)
    }

    /// When (wall-clock ms) the outbox next has something to do by itself: a demo message's
    /// hold running out, an engine message to ask about, a discarded draft's Undo running out.
    pub fn next_due_ms(&self) -> Option<i64> {
        let sends = self.outgoing.iter().filter_map(|o| match (o.draft.engine, &o.state) {
            (false, SendState::Held { due_ms }) => Some(*due_ms),
            _ => None,
        });
        sends.chain(self.discarded.as_ref().map(|(_, until)| *until)).min()
    }

    /// When (wall-clock ms) a message in its hold next shows a second less (N1: its card and row
    /// count down with its notice, even once another notice has taken that one's place).
    pub fn next_count_ms(&self, now_ms: i64) -> Option<i64> {
        self.outgoing
            .iter()
            .filter_map(|o| match o.state {
                SendState::Held { due_ms } if o.progress.is_none() && due_ms > now_ms => Some(due_ms - ((due_ms - now_ms) as u64).div_ceil(1000).saturating_sub(1) as i64 * 1000),
                _ => None,
            })
            .min()
    }

    /// What a conversation shows of its messages on their way. Once the engine has accepted
    /// one, the conversation has the message itself: it stays until the conversation shows that
    /// copy (`thread_view`; W5: for a frame between them the reply under it moved up into its
    /// place), at most `COPY_WAIT_MS`. One Undo is taking back stays until its draft is back,
    /// which takes its place in that frame (the words travel from it, `Tx::launch`).
    pub fn outgoing_for(&self, thread: &Key, now_ms: i64) -> impl Iterator<Item = &Outgoing> {
        let t = (thread.account.clone(), thread.id.clone());
        self.outgoing.iter().filter(move |o| o.draft.thread.as_ref() == Some(&t) && !matches!(o.state, SendState::Failed(_)) && !(o.draft.engine && o.state == SendState::Sent && now_ms - o.at_ms > COPY_WAIT_MS))
    }

    /// The engine answered `ask`.
    pub fn answer(&mut self, ask: Ask, result: Result<Answer, Fault>, now_ms: i64) {
        match &result {
            Ok(Answer::Draft(d)) if !matches!(ask, Ask::Reread { .. }) => self.knows(&d.id, said(&from_engine(d.clone(), None).fields)),
            _ => {}
        }
        match (ask, result) {
            // The service went away with these on their way: whether they took is asked first, or
            // they are asked again, so nothing written is lost and nothing is sent twice.
            (Ask::Begin { local }, Err(Fault::Closed)) if self.comes_back => {
                if let Some(d) = self.drafts.iter().find(|d| d.id == local) {
                    let from = (d.parent.is_none() && !d.fields.from.is_empty()).then(|| d.fields.from.clone());
                    let cmd = Command::BeginDraft { from, account: d.account.clone(), mode: d.mode.engine(), parent: d.parent.clone(), id: begin_id(&local) };
                    self.queue.push((cmd, Ask::Begin { local }));
                }
            }
            (Ask::Save { id } | Ask::Reread { id }, Err(Fault::Closed)) if self.comes_back => self.read_again(&id),
            // (A draft that's gone answers as a storage fault.)
            (Ask::Save { id }, Err(Fault::Stale | Fault::Storage | Fault::Invalid)) if self.comes_back && !self.reread.contains(&id) => self.read_again(&id),
            (Ask::Files { id, token }, Err(Fault::Closed)) if self.comes_back => {
                self.files_done.extend(token);
                if let Some(x) = self.find_mut(&id) {
                    x.fields.attachments.retain(|a| token.is_none() || a.token != token);
                }
                self.happened.push(Happened::FileRefused { id: id.clone(), token, fault: Fault::Closed });
                self.read_again(&id);
            }
            (Ask::Reread { id }, result) => {
                self.saving.remove(&id);
                if let Ok(Answer::Draft(d)) = &result {
                    self.keep_theirs(d);
                    if let Some(x) = self.find_mut(&id) {
                        x.revision = d.revision;
                    }
                }
                if result.is_ok() && self.find_mut(&id).is_some() {
                    self.again.remove(&id);
                    self.queue_save(&id);
                } else if result.is_err()
                    && let Some(account) = self.drafts.iter().find(|x| x.id == id).map(|x| x.account.clone())
                {
                    // It may be gone: discarded on another device while it's written here.
                    self.queue.push((Command::ListDrafts(account), Ask::Gone { id }));
                } else {
                    self.reread.remove(&id);
                    self.settled(&id);
                }
            }
            (Ask::Gone { id }, result) => {
                self.reread.remove(&id);
                let gone = matches!(&result, Ok(Answer::DraftIds(ids)) if !ids.contains(&id));
                let at = self.drafts.iter().position(|x| x.id == id);
                match at.filter(|at| gone && !said_nothing(&self.drafts[*at].fields)) {
                    // What's written here goes on as a new draft, its files with the old one.
                    Some(at) => {
                        self.again.remove(&id);
                        let mut d = self.drafts.remove(at);
                        self.forget_files(&id);
                        d.fields.attachments.clear();
                        d.server = inbox_api::DraftServer::Local;
                        d.account_words = None;
                        d.other = None;
                        let from = (!d.fields.from.is_empty()).then(|| d.fields.from.clone());
                        let draft = self.again(d, from);
                        self.happened.push(Happened::Began { local: id, draft });
                    }
                    None => self.settled(&id),
                }
            }
            (Ask::Send { out }, Err(Fault::Closed)) | (Ask::Unsure { out }, Err(Fault::Closed)) if self.comes_back => {
                if let Some(o) = self.outgoing.iter().find(|o| o.id == out) {
                    self.queue.push((Command::ListOutgoing(o.draft.account.clone()), Ask::Unsure { out }));
                }
            }
            (Ask::Unsure { out }, Ok(Answer::OutgoingList(list))) => {
                let Some(o) = self.outgoing.iter_mut().find(|o| o.id == out) else { return };
                let draft = o.draft.id.clone();
                o.asking = false;
                // Asked again only now, the Mac it was sent through being back: the person has been
                // told since, so it's never sent by itself.
                let parted = o.away.take().is_some();
                match list.iter().filter(|s| s.draft.id == draft).max_by_key(|s| s.id) {
                    // It began: followed from here, as if it had been answered.
                    Some(s) => {
                        o.engine = Some(s.id);
                        self.moved_to(out, s, now_ms);
                    }
                    None if parted => self.fail(out, "Couldn't send. It's in Drafts.".to_owned()),
                    // The engine never had it: sent now.
                    None => {
                        o.waiting = true;
                        self.try_send(out);
                    }
                }
            }
            (Ask::Unsure { out }, result) => {
                let f = result.err().unwrap_or(Fault::Invalid);
                self.fail(out, why(&f));
            }
            (Ask::Undo { out }, Err(Fault::Closed)) if self.comes_back => {
                if let Some(e) = self.outgoing.iter().find(|o| o.id == out).and_then(|o| o.engine) {
                    self.queue.push((Command::UndoSend(e), Ask::Undo { out }));
                }
            }
            (Ask::Begin { local }, Ok(Answer::Draft(d))) => {
                let keep = self.keep.remove(&local);
                let drop = self.drop.remove(&local);
                let Some(old) = self.find_mut(&local) else {
                    self.queue.push((Command::DiscardDraft { id: d.id, revision: d.revision }, Ask::Discard));
                    return;
                };
                let mut new = from_engine(d, Some(old));
                if keep {
                    let from = std::mem::take(&mut new.fields.from);
                    new.fields = old.fields.clone();
                    if new.fields.from.is_empty() {
                        new.fields.from = from;
                    }
                    new.thread = old.thread.clone();
                }
                *old = new.clone();
                // Its files follow it to the engine's id.
                self.forget_files(&local);
                self.keep_files(&new);
                for (d, _) in self.file_ops.iter_mut().filter(|(d, _)| *d == local) {
                    d.clone_from(&new.id);
                }
                if drop {
                    self.file_ops.retain(|(d, _)| *d != new.id);
                    self.drafts.retain(|x| x.id != new.id);
                    self.queue.push((Command::DiscardDraft { id: new.id, revision: new.revision }, Ask::Discard));
                    return;
                }
                // Files attached while it was being begun go now.
                self.next_file_op(&new.id);
                if keep {
                    self.queue_save(&new.id);
                }
                for out in self.waiting_on(&new.id) {
                    self.try_send(out);
                }
                self.happened.push(Happened::Began { local, draft: new });
            }
            (Ask::Begin { local }, result) => {
                // A reply or forward the engine can't begin from its original (its text isn't
                // on this computer yet): the person keeps writing while the original is fetched
                // and the engine tries again; failing that, it goes as a new message.
                let reply = self.drafts.iter().find(|d| d.id == local).filter(|d| d.mode != Mode::New && d.parent.is_some()).map(|d| (d.thread_key(), d.parent.clone(), d.account.clone(), d.fields.from.clone()));
                let refused = matches!(&result, Err(Fault::Invalid | Fault::Offline | Fault::Stale) | Err(Fault::Provider(_)));
                if let Some((thread, Some(parent), account, from)) = reply.filter(|_| refused && !self.drop.contains(&local)) {
                    if !self.retried.contains(&local)
                        && let Some(key) = thread
                    {
                        self.retried.insert(local.clone());
                        self.queue.push((Command::Hydrate { key, message: parent }, Ask::Original { local }));
                        return;
                    }
                    self.retried.remove(&local);
                    if let Some(d) = self.drafts.iter_mut().find(|d| d.id == local) {
                        d.mode = Mode::New;
                        d.parent = None;
                        d.begun_in = d.thread.take();
                    }
                    self.keep.insert(local.clone());
                    // From the address the message was sent to, as the reply would have been.
                    let from = (!from.is_empty()).then_some(from);
                    self.queue.push((Command::BeginDraft { from, account, mode: ComposeMode::New, parent: None, id: begin_id(&local) }, Ask::Begin { local }));
                    self.happened.push(Happened::Line(concat!("The original isn't on ", mac!(), " yet, so this will go as a new message.").to_owned()));
                    return;
                }
                self.keep.remove(&local);
                self.drop.remove(&local);
                self.retried.remove(&local);
                self.drafts.retain(|d| d.id != local);
                // Not about any address the person wrote (none yet): an Invalid here is the engine
                // unable to make the draft, never "one of the addresses can't be used" (round 18).
                let why = match result {
                    Err(Fault::Invalid) | Ok(_) => crate::words::NOT_BEGUN.to_owned(),
                    Err(f) => why(&f),
                };
                self.happened.push(Happened::NotBegun { local, why });
            }
            (Ask::Original { local }, _) => {
                // Fetched or not, the engine tries again; a second refusal sends it as new.
                if let Some(d) = self.drafts.iter().find(|d| d.id == local) {
                    let cmd = Command::BeginDraft { from: None, account: d.account.clone(), mode: d.mode.engine(), parent: d.parent.clone(), id: begin_id(&local) };
                    self.queue.push((cmd, Ask::Begin { local }));
                }
            }
            (Ask::Save { id }, result) => {
                self.saving.remove(&id);
                self.reread.remove(&id);
                match result {
                    Ok(Answer::Draft(d)) => {
                        save_log(|| format!("saved {}", d.fields.body.len()));
                        if let Some(said) = self.sent_said.remove(&id) {
                            self.held.entry(id.clone()).or_default().insert(self.on.clone(), said);
                        }
                        self.carried(&id, &d);
                        if let Some(x) = self.find_mut(&id) {
                            x.revision = d.revision;
                            note_server(x, &d.server);
                            if let Some(f) = d.from {
                                x.fields.from = f;
                            }
                        }
                        if self.discarded.as_ref().is_some_and(|(x, until)| x.id == id && *until != i64::MAX) {
                            self.again.remove(&id);
                            self.queue.push((Command::DiscardDraft { id: id.clone(), revision: d.revision }, Ask::Discard));
                            return;
                        }
                        self.settled(&id);
                        if !self.again.contains(&id) && self.flush_wanted.remove(&id) {
                            self.queue.push((Command::FlushDraft { id: id.clone() }, Ask::Flush));
                        }
                    }
                    Err(f) => {
                        self.sent_said.remove(&id);
                        self.again.remove(&id);
                        self.flush_wanted.remove(&id);
                        for out in self.waiting_on(&id) {
                            self.fail(out, why(&f));
                        }
                        self.next_file_op(&id);
                    }
                    Ok(_) => {}
                }
            }
            (Ask::ListOut, Ok(Answer::OutgoingList(list))) => {
                for o in &list {
                    match self.outgoing.iter().find(|x| x.engine == Some(o.id)).map(|x| x.id) {
                        Some(out) => self.moved_to(out, o, now_ms),
                        None => self.adopt(o, now_ms),
                    }
                }
            }
            (Ask::Adopt, Ok(Answer::Submission(o))) => self.adopt(&o, now_ms),
            (Ask::ListOut | Ask::Adopt, _) => {}
            (Ask::UndoDiscard, Ok(Answer::Draft(d))) => {
                let old = self.discarded.take().map(|(d, _)| d);
                let back = from_engine(d, old.as_ref());
                self.keep_files(&back);
                self.drafts.push(back.clone());
                self.happened.push(Happened::Back(back));
            }
            (Ask::UndoDiscard, _) => {
                self.flush_discarded();
                self.happened.push(Happened::Note("The draft couldn't be brought back: it was discarded too long ago.".to_owned()));
            }
            (Ask::People { query }, Ok(Answer::People(hits))) => {
                if query == self.people_query {
                    let name = |n: &str| n.trim().to_lowercase();
                    self.people_doubt = hits.iter().filter(|h| !h.written_to && !name(&h.name).is_empty() && hits.iter().any(|o| o.written_to && name(&o.name) == name(&h.name) && !o.address.eq_ignore_ascii_case(&h.address))).map(|h| h.address.to_ascii_lowercase()).collect();
                    self.people = hits.into_iter().map(|h| (h.name, h.address)).collect();
                }
            }
            (Ask::People { .. }, _) => {}
            (Ask::Name { address }, Ok(Answer::People(hits))) => {
                if let Some(h) = hits.into_iter().find(|h| h.address.eq_ignore_ascii_case(&address) && !h.name.trim().is_empty() && !h.name.eq_ignore_ascii_case(&h.address)) {
                    self.named.push((address, h.name));
                }
            }
            (Ask::Name { .. }, _) => {}
            (Ask::Check, _) => {}
            (Ask::Images, Ok(Answer::ImageSenders(list))) => {
                self.image_senders = Some(list);
                self.images_changed = true;
            }
            (Ask::Images, _) => {}
            (Ask::SentCounts, Ok(Answer::SentCounts(list))) => {
                for (address, n) in list {
                    self.sent_counts.insert(address.to_lowercase(), n);
                }
                // Drawn again with the next answer's frame, as the image senders are.
                self.images_changed = true;
            }
            (Ask::SentCounts, _) => {}
            (Ask::Flush, _) => {}
            (Ask::KeepOther { id }, Ok(Answer::Draft(other))) => {
                let other = from_engine(other, None);
                let subject = other.fields.subject.clone();
                if !self.drafts.iter().any(|x| x.id == other.id) {
                    self.drafts.push(other);
                }
                self.happened.push(Happened::KeptOther(subject));
                self.queue.push((Command::ResolveDraft { id: id.clone(), keep: inbox_api::DraftKeep::Local }, Ask::Resolve { id }));
            }
            (Ask::KeepOther { .. }, Err(f)) => self.happened.push(Happened::Line(format!("The other version couldn't be kept, so this one wasn't saved over it. {}", why(&f)))),
            (Ask::KeepOther { .. }, _) => {}
            (Ask::Resolve { .. }, Err(f)) => self.happened.push(Happened::Line(format!("This version couldn't be saved to the account. {}", why(&f)))),
            (Ask::Resolve { .. }, _) => {}
            (Ask::FindOther { id, account, at_ms, open }, Ok(Answer::DraftRows(rows))) => match other_version(&rows, &account, at_ms) {
                Some(entry) if open => {
                    let conversation = rows.iter().find(|r| !r.local && r.id == entry).and_then(|r| r.conversation.clone());
                    self.happened.push(Happened::OpenOther { account, entry, conversation });
                }
                Some(entry) => self.keep_other(&id, &account, &entry),
                None => self.happened.push(Happened::Line(crate::words::DRAFT_OTHER_MISSING.to_owned())),
            },
            (Ask::FindOther { .. }, _) => self.happened.push(Happened::Line(crate::words::DRAFT_OTHER_MISSING.to_owned())),
            (Ask::Cancel { out }, result) => {
                if let Some(o) = self.outgoing.iter_mut().find(|o| o.id == out) {
                    o.asking = false;
                    if result.is_err() {
                        o.undo = false;
                        self.happened.push(Happened::TooLate(out));
                    }
                }
            }
            (Ask::Files { id, token }, result) => {
                self.saving.remove(&id);
                self.files_done.extend(token);
                let done = self.files_done.clone();
                match result {
                    Ok(Answer::Attached { draft, .. } | Answer::Draft(draft)) => {
                        let list = match self.find_mut(&id) {
                            Some(x) => {
                                x.revision = draft.revision;
                                x.fields.attachments = merge_files(&x.fields.attachments, &draft, token, &done);
                                x.fields.attachments.clone()
                            }
                            None => merge_files(&[], &draft, token, &done),
                        };
                        // Taken off while it was being attached: off it comes now.
                        if let Some(t) = token
                            && self.cancelled.remove(&t)
                            && let Some(newest) = draft.attachments.iter().max_by_key(|a| a.taken_ms)
                        {
                            self.file_ops.insert(0, (id.clone(), FileOp::Remove { id: newest.id.clone() }));
                        }
                        let x = self.find_mut(&id).cloned();
                        if let Some(x) = x {
                            self.keep_files(&x);
                        }
                        self.happened.push(Happened::Files { id: id.clone(), token, list });
                    }
                    Err(f) => {
                        if let Some(x) = self.find_mut(&id) {
                            x.fields.attachments.retain(|a| token.is_none() || a.token != token);
                        }
                        self.happened.push(Happened::FileRefused { id: id.clone(), token, fault: f });
                    }
                    Ok(_) => {}
                }
                self.settled(&id);
            }
            (Ask::Discard | Ask::List | Ask::Get, Ok(Answer::DraftIds(ids))) => {
                for id in ids {
                    if self.find_mut(&id).is_none() {
                        self.queue.push((Command::GetDraft(id), Ask::Get));
                    }
                }
            }
            (Ask::Get, Ok(Answer::Draft(d))) => {
                if self.find_mut(&d.id).is_none() {
                    let d = self.with_files(from_engine(d, None));
                    self.drafts.push(d);
                }
            }
            (Ask::Discard | Ask::List | Ask::Get, _) => {}
            (Ask::Send { out }, Ok(Answer::Submission(s))) => {
                let Some(o) = self.outgoing.iter_mut().find(|o| o.id == out) else { return };
                o.engine = Some(s.id);
                o.asking = false;
                if o.undo {
                    o.asking = true;
                    self.queue.push((Command::UndoSend(s.id), Ask::Undo { out }));
                } else {
                    self.moved_to(out, &s, now_ms);
                }
            }
            (Ask::Send { out }, result) => {
                let f = result.err().unwrap_or(Fault::Invalid);
                self.fail(out, why(&f));
            }
            (Ask::TakeBack { out, replaced }, Ok(Answer::Draft(d))) => {
                if let Some(at) = self.outgoing.iter().position(|o| o.id == out) {
                    let o = self.outgoing.remove(at);
                    if let Some(e) = o.engine {
                        self.answers.remove(&e);
                        if !replaced {
                            self.happened.push(Happened::TakenBack(e));
                        }
                    }
                }
                save_log(|| "answer-taken-back".to_owned());
                self.queue.push((Command::DiscardDraft { id: d.id, revision: d.revision }, Ask::Discard));
            }
            // A later answer took its place and the engine had already ended it, or it's no
            // longer in its hold: what it is now is asked (canceled goes quietly; gone is sent).
            (Ask::TakeBack { out, replaced: true }, _) => {
                if let Some(o) = self.outgoing.iter_mut().find(|o| o.id == out) {
                    o.next_ms = 0;
                    if let Some(e) = o.engine {
                        self.queue.push((Command::Outgoing(e), Ask::Poll { out }));
                    }
                }
            }
            (Ask::TakeBack { out, replaced: false }, _) => {
                if let Some(o) = self.outgoing.iter_mut().find(|o| o.id == out) {
                    o.undo = false;
                    o.asking = false;
                    o.next_ms = 0;
                }
                self.happened.push(Happened::TooLate(out));
            }
            (Ask::Undo { out }, Ok(Answer::Draft(d))) => {
                let Some(at) = self.outgoing.iter().position(|o| o.id == out) else { return };
                let o = self.outgoing.remove(at);
                let back = from_engine(d, Some(&o.draft));
                self.drafts.push(back.clone());
                if o.quiet {
                    self.happened.push(Happened::Note(crate::words::UNSCHEDULED.to_owned()));
                } else {
                    self.happened.push(Happened::Back(back));
                }
            }
            (Ask::Undo { out }, _) => {
                if let Some(o) = self.outgoing.iter_mut().find(|o| o.id == out) {
                    o.undo = false;
                    o.asking = false;
                    o.next_ms = 0;
                }
                self.happened.push(Happened::TooLate(out));
            }
            (Ask::Poll { out } | Ask::Drive { out } | Ask::Retry { out }, Ok(Answer::Submission(s))) => {
                if let Some(o) = self.outgoing.iter_mut().find(|o| o.id == out) {
                    o.asking = false;
                }
                self.moved_to(out, &s, now_ms);
            }
            (Ask::Poll { out } | Ask::Drive { out } | Ask::Retry { out }, _) => {
                if let Some(o) = self.outgoing.iter_mut().find(|o| o.id == out) {
                    o.asking = false;
                    o.next_ms = 0;
                }
            }
            (Ask::Recover { out }, result) => {
                let Some(at) = self.outgoing.iter().position(|o| o.id == out) else { return };
                let o = self.outgoing.remove(at);
                let why = match &o.state {
                    SendState::Failed(w) => w.clone(),
                    _ => REJECTED.to_owned(),
                };
                let back = match result {
                    Ok(Answer::Draft(d)) => {
                        let back = from_engine(d, Some(&o.draft));
                        self.drafts.push(back.clone());
                        back
                    }
                    _ => {
                        let from = (!o.draft.fields.from.is_empty()).then(|| o.draft.fields.from.clone());
                        self.again(o.draft, from)
                    }
                };
                save_log(|| format!("send-failed {why}"));
                self.happened.push(Happened::Failed(back, why));
            }
        }
    }

    /// A send that didn't start: the engine kept the draft, which comes back as it was.
    fn fail(&mut self, out: u64, why: String) {
        let Some(at) = self.outgoing.iter().position(|o| o.id == out) else { return };
        let o = self.outgoing.remove(at);
        save_log(|| format!("send-failed {why}"));
        self.drafts.push(o.draft.clone());
        self.happened.push(Happened::Failed(o.draft, why));
    }

    /// The engine's word on a message on its way.
    /// The Mac a relayed message of this account went to, by the last view.
    fn relay_mac(&self, account: &str) -> String {
        self.relays.get(account).cloned().unwrap_or_else(|| crate::words::OTHER_MAC.to_owned())
    }

    fn moved_to(&mut self, out: u64, s: &inbox_api::Outgoing, now_ms: i64) {
        let relay = (s.state == "relayed").then(|| self.relay_mac(&s.account));
        let Some(o) = self.outgoing.iter_mut().find(|o| o.id == out) else { return };
        let before = o.state.clone();
        // Relayed: handed to the Mac that sends it, whose word on it comes later; never back here.
        o.claimed = matches!(s.state.as_str(), "submitting" | "relayed");
        o.why = s.waiting.as_ref().filter(|w| w.reason != "held").map(|w| (w.reason.to_owned(), w.next_try_ms));
        o.progress = s.progress;
        o.state = match s.state.as_str() {
            "held" if s.due_ms + WAIT_GRACE_MS <= now_ms => SendState::Waiting,
            "held" | "submitting" => SendState::Held { due_ms: s.due_ms },
            "scheduled" => scheduled(s, now_ms),
            "accepted" => SendState::Sent,
            "uncertain" => SendState::Unclear,
            "unconfirmed" => SendState::NotFound,
            // Gone to the Mac that sends it: never the draft again here, whatever Undo was pressed
            // meanwhile (that Mac sends it), until its outcome comes back.
            "relayed" => {
                o.undo = false;
                o.asking = false;
                SendState::Relayed { mac: relay.unwrap_or_default() }
            }
            "rejected" if matches!(s.failure, Some(inbox_api::SendFailure::MaybeSentElsewhere { .. })) => {
                if o.state != SendState::Maybe {
                    save_log(|| "maybe-sent".to_owned());
                    o.state = SendState::Maybe;
                    o.at_ms = now_ms;
                    o.asking = false;
                    self.happened.push(Happened::Note(crate::words::MAYBE_SENT.to_owned()));
                }
                return;
            }
            "rejected" if matches!(s.failure, Some(inbox_api::SendFailure::SentElsewhere { .. })) => {
                // Already sent from elsewhere (the engine refused a second send and ended the
                // draft): never back in the composer with Send; what was only here is kept.
                let entry = match &s.failure { Some(inbox_api::SendFailure::SentElsewhere { entry }) => entry.clone(), _ => None };
                let at = self.outgoing.iter().position(|o| o.id == out).unwrap_or(0);
                let o = self.outgoing.remove(at);
                let thread = o.draft.thread.clone();
                let kept = self.ended_elsewhere(o.draft).is_some();
                self.happened.push(Happened::SentElsewhere { thread, entry, kept });
                return;
            }
            "rejected" => {
                if matches!(o.state, SendState::Failed(_)) { return; }
                o.asking = true;
                o.state = SendState::Failed(failure_words(s.failure.as_ref()));
                let id = o.draft.id.clone();
                self.queue.push((Command::GetDraft(id), Ask::Recover { out }));
                return;
            }
            _ => {
                // Canceled: stopped by Undo while going up, it's the draft again here; otherwise
                // it went back to the drafts some other way.
                let answer = self.outgoing.iter().find(|o| o.id == out).and_then(|o| o.engine).and_then(|e| self.answers.remove(&e));
                if answer.is_some() {
                    self.outgoing.retain(|o| o.id != out);
                } else if let Some(at) = self.outgoing.iter().position(|o| o.id == out && o.undo) {
                    let o = self.outgoing.remove(at);
                    self.drafts.push(o.draft.clone());
                    self.happened.push(Happened::Back(o.draft));
                } else {
                    self.outgoing.retain(|o| o.id != out);
                }
                return;
            }
        };
        if o.state == SendState::Sent && before != SendState::Sent && !o.draft.fields.attachments.is_empty() {
            let key = s.conversation.as_ref().map(|c| Key::new(s.account.clone(), c.clone())).or_else(|| o.draft.thread_key());
            if let Some(k) = key.filter(|k| !self.sent_files.contains(k)) {
                self.sent_files.push(k);
            }
        }
        let Some(o) = self.outgoing.iter_mut().find(|o| o.id == out) else { return };
        // Said once: otherwise a new message with nowhere on screen just seems to vanish.
        if o.state == SendState::Waiting && o.why.as_ref().is_some_and(|(r, _)| r == "signIn") {
            if self.told_sign_in.insert(out) {
                self.happened.push(Happened::NeedsSignIn { account: o.draft.account.clone(), subject: o.draft.fields.subject.clone() });
            }
        } else {
            self.told_sign_in.remove(&out);
        }
        if o.state != before {
            o.at_ms = now_ms;
            match (&before, &o.state) {
                (_, SendState::Sent) => self.happened.push(Happened::Gone(o.draft.fields.subject.clone())),
                (SendState::Held { .. }, SendState::Waiting) => self.happened.push(Happened::Waiting(o.draft.fields.subject.clone())),
                (SendState::Held { .. } | SendState::Waiting, SendState::Unclear | SendState::NotFound) => self.happened.push(Happened::Unclear(out)),
                (SendState::NotFound, SendState::Held { due_ms }) => self.happened.push(Happened::HeldAgain(out, ((due_ms - now_ms) as f64 / 1000.0).clamp(1.0, HOLD_SECS))),
                _ => {}
            }
        }
    }
}

pub fn now_ms() -> i64 {
    inbox_core::time::since_epoch().as_millis() as i64
}

/// The composer's fields, in tab order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Field {
    To,
    Cc,
    Bcc,
    Subject,
    Body,
    Quote,
}

impl Field {
    pub const RECIPIENTS: [Field; 3] = [Field::To, Field::Cc, Field::Bcc];
}

/// Saving: after a pause in typing this long, and never later than `SAVE_WITHIN` after the first
/// change not saved yet, however steadily the person types. A crash or a power cut then loses
/// under a quarter second of typing: `SAVE_WITHIN` plus the store's write (16 ms median, 31 ms
/// worst on the Studio). Round 16: 200 ms, from 250, which with the write let the kill proof's
/// worst reach 0.266 s; it costs five saves a second instead of four while typing steadily (round
/// 12: it was everything since the last pause of 0.6 s). The store's write is cheap (the draft's
/// text, one row); the crash file stays as the last line of defence.
const SAVE_PAUSE: Duration = Duration::from_millis(150);
const SAVE_WITHIN: Duration = Duration::from_millis(200);

/// The message being written and everything on its way: the open draft's fields as the person
/// edits them, the quiet line under it, and the outbox.
pub struct Composer {
    pub draft: Option<Draft>,
    /// The Mac the app reads through when it isn't this one: "Saved on Mac Studio".
    pub saved_on: Option<String>,
    pub to: TextEdit,
    pub cc: TextEdit,
    pub bcc: TextEdit,
    pub subject: TextEdit,
    pub body: TextEdit,
    pub quote: TextEdit,
    /// One plain line beside Send: why it didn't send, that attachments can't go yet. (text, a
    /// problem)
    pub line: Option<(String, bool)>,
    /// Why it can't be sent, under the field to fix (Send was pressed).
    pub note: Option<(Field, String)>,
    /// Words for a screen reader once the frame is done: "Sent", "Waiting to send".
    pub said: Option<String>,
    /// The message text of drafts left this run, with their undo history, so Undo still works
    /// after leaving a draft and coming back (a few, newest last).
    kept: Vec<(String, TextEdit)>,
    /// The To, Cc and Bcc filled in from the screen while the engine makes the draft: the
    /// engine's own lists replace them when it answers.
    pub prefill: Option<[Vec<String>; 3]>,
    /// The answered message's own To, for a reply to the person's own message.
    pub original: Vec<String>,
    /// The composer moved the keys to one of its own controls, frames begun since: until focus
    /// lands there (the next frame), keys in between are still the composer's (`app::keys_settle`).
    pub moving: Option<u8>,
    /// Send was pressed on a message with no subject and asked once; the next Send sends it.
    pub asked_no_subject: bool,
    /// Where the composer was last drawn, in window points.
    pub drawn: rune::Live<[f32; 4]>,
    /// How each attached file on this computer stands (checked on opening, every two seconds
    /// while writing, and before Send), in the draft's order.
    pub files_now: Vec<FileNow>,
    files_checked: Option<Instant>,
    /// When the open draft's files were last read again from the engine (`poll_files`).
    files_polled: Option<Instant>,
    /// Every file row shown, past the first few.
    pub files_all: bool,
    /// Send was pressed on a message that speaks of a file with none attached, and asked once.
    pub asked_no_file: bool,
    /// The account it was written from was removed: what Send says once, with the From it has now.
    pub asked_from: Option<String>,
    /// A letter typed on one of the composer's controls (Send, Discard…) was sent on to the
    /// message and the keys haven't landed there yet: a Space or Return meanwhile is typing too.
    pub typed: bool,
    /// The tenth of a large send's upload the notice last said, by outgoing id.
    pub shown_progress: HashMap<u64, u64>,
    /// A forward begun before its message's parts were known waits for them here: the
    /// conversation, and the message when it was known (`App::forward_files`).
    pub files_wait: Option<(inbox_api::Key, Option<String>)>,
    /// Every address that is the person's (own_addresses), kept out of suggestions.
    pub own: Vec<String>,
    /// The person's send-as addresses by account (account, address, label): another account of
    /// theirs is offered in To (writing from one account to the other; the engine leaves own
    /// addresses out of its people).
    pub own_ids: Vec<(String, String, String)>,
    /// Settings' signature fields, by send-as address (lowercased), as they're typed.
    pub signatures: std::collections::BTreeMap<String, TextEdit>,
    /// The address whose signature is open for editing in Settings (97).
    pub signature_open: Option<String>,
    /// The From choices are showing.
    pub from_open: bool,
    /// Letters typed in From's open list, and when the last came (they move to the address whose
    /// distinguishing part starts so; a pause of a second starts again).
    pub from_typed: String,
    pub from_typed_at: Option<Instant>,
    /// Send later's choices shown beside Send (round 15), its typed time, and the time a Send
    /// under way was asked for.
    pub later_open: bool,
    /// Words in its time field Return couldn't read.
    pub later_unread: Option<String>,
    pub later: TextEdit,
    pub later_at: Option<i64>,
    /// The writing area just opened: the view scrolls it into sight once.
    pub reveal: bool,
    /// A reply's To, Cc and Bcc shown as their rows (a press on its one-line summary, ⇧⌘O, a
    /// key into one of them); until then a reply shows who it goes to on one line.
    pub recipients_open: bool,
    /// Files are being dragged over the writing area.
    pub drop_over: bool,
    /// A reply just opened at its conversation's end: the next frame (its card laid out) glides the
    /// conversation to show it (`App::reveal_composer`).
    pub glide_end: bool,
    /// Until when (frame clock) that glide runs: nothing holds the reply where it shows meanwhile.
    pub gliding_until: f64,
    /// When that glide was asked for: while it runs the card's foot rides with the card instead
    /// of holding to the pane's foot (it showed there alone, the card still under the fold).
    pub glide_began: Option<Instant>,
    /// Undo asked for a sent reply (its outgoing id): when its draft comes back, its words travel
    /// from the message on its way back into the card (`App::reveal_composer`).
    pub undoing: Option<u64>,
    /// The highlighted suggestion under a recipient field, and whether Escape put them away.
    pub pick_at: usize,
    pub people_hidden: bool,
    dirty: Option<Instant>,
    /// The first change since the last save (`SAVE_WITHIN` counts from it).
    dirty_first: Option<Instant>,
    /// Only a new, never-saved draft can be dropped for being empty.
    fresh: bool,
    /// An existing draft opened with no edits: don't settle or rewrite its saved fields.
    untouched_saved: bool,
    /// Drafts already told they're over the account's 4 MB and kept on this Mac (said once).
    pub told_large: HashSet<String>,
    pub outbox: Outbox,
    /// Bumped whenever what the composer or the outbox shows changes.
    pub revision: u64,
    /// "Remind me if no reply" chosen while writing: the draft it's for, and when it comes back
    /// if it went now (a Send later moves it on by as much).
    pub followup: Option<(String, i64)>,
    /// Draft with OpenCode's change line and its request (write.rs).
    pub writer: crate::write::Writer,
    /// Settings › Snippets' open one, and the message's snippet offer (snippets.rs).
    pub snippets: crate::parts::snippets::Editor,
    pub snippet_pick: crate::snippets::Pick,
}

impl Composer {
    /// The forwarded message's files and block, once its parts are known (4W4): added to the
    /// forward begun before them, without doubling any already there. The quote becomes the
    /// forwarded-message block unless it already is one. Returns how many files were added.
    pub fn add_forwarded(&mut self, files: Vec<Attached>, block: Option<String>) -> usize {
        let Some(d) = self.draft.as_mut() else { return 0 };
        let before = d.fields.attachments.len();
        for f in files {
            if !d.fields.attachments.iter().any(|a| a.source == f.source) {
                d.fields.attachments.push(f);
            }
        }
        if let Some(b) = block
            && !d.fields.quote.starts_with(FORWARD_MARK)
        {
            d.fields.quote = b.clone();
            self.quote.replace_text(b);
        }
        let added = d.fields.attachments.len() - before;
        self.files_wait = None;
        self.touch();
        self.revision += 1;
        added
    }

    /// The message holds words of the person's, besides an untouched signature.
    pub fn has_words(&self) -> bool {
        let sig = self.draft.as_ref().map_or("", |d| d.fields.signature.as_str());
        let text = self.body.text.as_str();
        !text.strip_suffix(sig).filter(|_| !sig.is_empty()).unwrap_or(text).trim().is_empty()
    }

    pub fn new(profile: Option<&Path>) -> Composer {
        Composer {
            saved_on: None,
            draft: None,
            to: TextEdit::new(""),
            cc: TextEdit::new(""),
            bcc: TextEdit::new(""),
            subject: TextEdit::new(""),
            body: TextEdit::new(""),
            quote: TextEdit::new(""),
            line: None,
            note: None,
            said: None,
            kept: Vec::new(),
            prefill: None,
            original: Vec::new(),
            moving: None,
            asked_no_subject: false,
            drawn: rune::Live::new([0.0; 4]),
            files_now: Vec::new(),
            files_checked: None,
            files_polled: None,
            files_all: false,
            asked_no_file: false,
            asked_from: None,
            signatures: std::collections::BTreeMap::new(),
            signature_open: None,
            own: Vec::new(),
            own_ids: Vec::new(),
            files_wait: None,
            shown_progress: HashMap::new(),
            typed: false,
            from_open: false,
            from_typed: String::new(),
            from_typed_at: None,
            later_open: false,
            later_unread: None,
            later: TextEdit::new(""),
            later_at: None,
            reveal: false,
            recipients_open: false,
            drop_over: false,
            undoing: None,
            glide_end: false,
            gliding_until: 0.0,
            glide_began: None,
            pick_at: 0,
            people_hidden: false,
            dirty: None,
            dirty_first: None,
            fresh: false,
            untouched_saved: false,
            told_large: HashSet::new(),
            outbox: Outbox::open(profile),
            revision: 0,
            followup: None,
            writer: crate::write::Writer::default(),
            snippets: crate::parts::snippets::Editor::default(),
            snippet_pick: crate::snippets::Pick::default(),
        }
    }

    pub fn edit(&mut self, f: Field) -> &mut TextEdit {
        match f {
            Field::To => &mut self.to,
            Field::Cc => &mut self.cc,
            Field::Bcc => &mut self.bcc,
            Field::Subject => &mut self.subject,
            Field::Body => &mut self.body,
            Field::Quote => &mut self.quote,
        }
    }
    pub fn edit_ref(&self, f: Field) -> &TextEdit {
        match f {
            Field::To => &self.to,
            Field::Cc => &self.cc,
            Field::Bcc => &self.bcc,
            Field::Subject => &self.subject,
            Field::Body => &self.body,
            Field::Quote => &self.quote,
        }
    }
    pub fn tokens(&self, f: Field) -> &[String] {
        let Some(d) = &self.draft else { return &[] };
        match f {
            Field::To => &d.fields.to,
            Field::Cc => &d.fields.cc,
            Field::Bcc => &d.fields.bcc,
            _ => &[],
        }
    }
    fn tokens_mut(&mut self, f: Field) -> Option<&mut Vec<String>> {
        let d = self.draft.as_mut()?;
        Some(match f {
            Field::To => &mut d.fields.to,
            Field::Cc => &mut d.fields.cc,
            Field::Bcc => &mut d.fields.bcc,
            _ => return None,
        })
    }

    /// The conversation is gliding to a reply just opened (`glide_began`, for about its spring).
    pub fn gliding(&self) -> bool {
        self.glide_began.is_some_and(|at| at.elapsed() < Duration::from_millis(450))
    }

    /// Shows a saved draft in the fields, without normalizing its saved recipients.
    pub fn load(&mut self, d: Draft) {
        self.load_fields(d, false);
    }

    /// Opens a newly begun draft. An empty one may still be dropped when left.
    pub fn load_new(&mut self, mut d: Draft) {
        let f = &mut d.fields;
        one_each(&mut f.to, &mut f.cc, &mut f.bcc);
        self.load_fields(d, true);
    }

    fn load_fields(&mut self, d: Draft, fresh: bool) {
        self.later_open = false;
        self.recipients_open = false;
        self.drop_over = false;
        self.later = TextEdit::new("");
        if !fresh {
            self.prefill = None;
            self.original.clear();
            self.files_wait = None;
        }
        self.asked_no_subject = false;
        self.asked_no_file = false;
        self.asked_from = None;
        self.files_all = false;
        self.files_checked = None;
        let f = &d.fields;
        self.to = TextEdit::new(f.typing[0].clone());
        self.cc = TextEdit::new(f.typing[1].clone());
        self.bcc = TextEdit::new(f.typing[2].clone());
        self.subject = TextEdit::new(f.subject.clone());
        self.quote = TextEdit::new(f.quote.clone());
        // The same draft's text as it was left, history and all, when nothing changed it since.
        match self.kept.iter().position(|(id, e)| *id == d.id && e.text == f.body) {
            Some(at) => {
                self.body = self.kept.remove(at).1;
                self.body.focused = false;
            }
            None => {
                self.body = TextEdit::new(f.body.clone());
                let caret = f.caret.min(f.body.len());
                let caret = (0..=caret).rev().find(|&i| f.body.is_char_boundary(i)).unwrap_or(0);
                self.body.set_selection(caret, caret);
            }
        }
        self.draft = Some(d);
        self.fresh = fresh;
        self.untouched_saved = !fresh;
        self.dirty = None;
        self.dirty_first = None;
        self.hand_over_files();
        self.check_files(true);
        self.revision += 1;
    }

    /// The engine made the draft begun as `local`: it takes the engine's id, recipients,
    /// subject, From and quoted original, keeping whatever the person added meanwhile (not what
    /// was filled in from the screen while it waited: the engine's lists replace that, Reply-To
    /// and all). The person's own addresses (`own`) never stay in a reply's To or Cc; when that
    /// empties To, it goes to the answered message's recipients (`original`).
    pub fn adopt(&mut self, local: &str, d: &Draft, own: &[String], original: &[String]) {
        let prefill = std::mem::take(&mut self.prefill);
        let Some(cur) = self.draft.as_mut().filter(|c| c.id == local) else { return };
        cur.id = d.id.clone();
        cur.revision = d.revision;
        cur.mode = d.mode;
        cur.thread = d.thread.clone().or(cur.thread.take());
        let f = &d.fields;
        for (n, (mine, theirs)) in [(&mut cur.fields.to, &f.to), (&mut cur.fields.cc, &f.cc), (&mut cur.fields.bcc, &f.bcc)].into_iter().enumerate() {
            let now = std::mem::take(mine);
            let filled = prefill.as_ref().map_or(&[][..], |p| &p[n][..]);
            *mine = theirs.clone();
            let has = |m: &Vec<String>, t: &String| m.iter().any(|x| address_of(x).eq_ignore_ascii_case(address_of(t)));
            for t in now {
                if !filled.contains(&t) && !has(mine, &t) {
                    mine.push(t);
                }
            }
        }
        if matches!(cur.mode, Mode::Reply | Mode::ReplyAll) {
            without_own(&mut cur.fields.to, &mut cur.fields.cc, own, original);
            cur.fields.show_cc |= !cur.fields.cc.is_empty();
        }
        one_each(&mut cur.fields.to, &mut cur.fields.cc, &mut cur.fields.bcc);
        cur.fields.show_cc |= f.show_cc;
        cur.fields.show_bcc |= f.show_bcc;
        cur.fields.from = f.from.clone();
        // The engine's subject and quote where it has them; what was filled in from the screen
        // where it doesn't.
        if !f.subject.trim().is_empty() {
            // A reply says Re:, a forward Fwd:, once (the engine keeps the original's subject).
            let subject = prefixed(cur.mode, &f.subject);
            cur.fields.subject = subject.clone();
            cur.fields.given_subject = subject.clone();
            self.subject.replace_text(subject);
        }
        // A forward keeps the screen's forwarded-message block (From, Date, Subject, then the
        // text, unquoted): the engine's is a reply's "… wrote:" and "> " lines.
        let forward_kept = cur.mode == Mode::Forward && cur.fields.quote.starts_with(FORWARD_MARK);
        if !f.quote.trim().is_empty() && !forward_kept {
            // The engine's quoted text, under the screen's attribution where there is one: it
            // names the person ("On 24 Nov, Alex Kim wrote:"), the engine's the bare header.
            let quote = match (attribution(&cur.fields.quote), attribution(&f.quote)) {
                (Some(ours), Some(theirs)) => format!("{ours}{}", &f.quote[theirs.len()..]),
                _ => f.quote.clone(),
            };
            cur.fields.quote = quote.clone();
            self.quote.replace_text(quote);
        }
        if !self.body.text.trim().is_empty() {
            self.touch();
        }
        self.revision += 1;
    }

    /// Who to suggest under recipient field `f` for what's typed there: the engine's people
    /// (written to first, then recent), or for the demo's accounts the people in conversations
    /// read this run. Those already in the field are left out.
    /// Why the impostor guard doubts a suggested address (W7), in a few words: a sign on a message
    /// from it read this run (`doubtful`, Mail's), or it has the name of someone the person writes
    /// to at another address and was never written to.
    pub fn doubt(&self, address: &str, doubtful: &[(String, String)]) -> Option<String> {
        let a = address.to_ascii_lowercase();
        doubtful.iter().find(|(x, _)| *x == a).map(|(_, why)| why.clone()).or_else(|| self.outbox.people_doubt.contains(&a).then(|| crate::words::NOT_USUAL_ADDRESS.to_owned()))
    }

    pub fn suggestions(&self, f: Field, seen: &[(String, String)], doubtful: &[(String, String)]) -> Vec<(String, String)> {
        let edit = self.edit_ref(f);
        let typed = edit.text.trim().to_lowercase();
        if typed.is_empty() || !edit.focused || self.people_hidden || !Field::RECIPIENTS.contains(&f) {
            return Vec::new();
        }
        let taken = |a: &str| self.tokens(f).iter().any(|t| address_of(t).eq_ignore_ascii_case(a));
        let from_engine = self.outbox.people_query.to_lowercase() == typed && !self.outbox.people.is_empty();
        let list: Vec<(String, String)> = if from_engine {
            self.outbox.people.clone()
        } else if self.draft.is_some() {
            // The people seen in conversations this run, at once, until the engine answers.
            seen.iter().filter(|(n, a)| n.to_lowercase().split_whitespace().any(|w| w.starts_with(&typed)) || a.to_lowercase().starts_with(&typed)).cloned().collect()
        } else {
            Vec::new()
        };
        // The person's other accounts first (never the one it's written from).
        let from_account = self.draft.as_ref().map(|d| d.account.clone()).unwrap_or_default();
        let mine: Vec<(String, String)> = self
            .own_ids
            .iter()
            // Every address of the person's but the one it's written from: another account's, and
            // this account's own other send-as addresses (round 16: jordan@fieldnote.example to
            // jordan@postbox.example).
            .filter(|(acc, addr, _)| !(*acc == from_account && self.draft.as_ref().is_some_and(|d| d.fields.from.eq_ignore_ascii_case(addr))))
            .filter(|(_, addr, label)| addr.to_lowercase().starts_with(&typed) || label.to_lowercase().split_whitespace().any(|w| w.trim_start_matches('<').starts_with(&typed)))
            .map(|(_, addr, label)| (display_name(label).unwrap_or_else(|| addr.clone()), addr.clone()))
            .collect();
        // The engine ranks and filters (accents folded, how often, own addresses and list senders
        // out: round 4); the app only leaves out who's already in the field.
        let mut seen_addr: Vec<String> = Vec::new();
        let mut found: Vec<(String, String)> = mine
            .into_iter()
            .chain(list)
            .filter(|(_, a)| !taken(a))
            .filter(|(_, a)| {
                let a = a.to_lowercase();
                let new = !seen_addr.contains(&a);
                seen_addr.push(a);
                new
            })
            .collect();
        // An address the impostor guard doubts comes after the rest, marked (W7: "Ana Ruiz" at
        // the impostor's address was offered as an equal of the real one).
        found.sort_by_key(|(_, a)| self.doubt(a, doubtful).is_some());
        found.truncate(6);
        found
    }

    /// The token a suggestion becomes.
    pub fn token_of((n, a): &(String, String)) -> String {
        if n.trim().is_empty() || n == a { a.clone() } else { format!("{n} <{a}>") }
    }

    /// The fields as edited, into the draft.
    pub fn collect(&mut self) {
        let typing = [self.to.text.clone(), self.cc.text.clone(), self.bcc.text.clone()];
        let (subject, body, quote, caret) = (self.subject.text.clone(), self.body.text.clone(), self.quote.text.clone(), self.body.focus);
        let Some(d) = self.draft.as_mut() else { return };
        d.fields.typing = typing;
        d.fields.subject = subject;
        d.fields.body = body;
        d.fields.quote = quote;
        d.fields.caret = caret;
    }

    /// A field changed: a recipient field turns what's typed before a comma into a token;
    /// saving waits for a pause.
    pub fn edited(&mut self, f: Field) {
        if Field::RECIPIENTS.contains(&f) {
            let text = self.edit_ref(f).text.clone();
            let (new, rest) = split_typing(&text);
            if !new.is_empty() {
                self.add_tokens(f, new);
                self.edit(f).replace_text(rest);
            } else if text.starts_with(char::is_whitespace) {
                // A space after a comma starts nothing: the next name begins at the field's start.
                let rest = text.trim_start().to_owned();
                let end = rest.len();
                self.edit(f).replace_text(rest);
                self.edit(f).set_selection(end, end);
            }
        }
        self.touch();
        // Writing again: the question about a missing subject is asked again next time.
        self.asked_no_subject = false;
        if self.note.as_ref().is_some_and(|(n, _)| *n == f || Field::RECIPIENTS.contains(&f) && Field::RECIPIENTS.contains(n)) {
            self.note = None;
        }
        self.line = None;
        self.pick_at = 0;
        self.people_hidden = false;
        self.revision += 1;
    }

    /// Whatever's typed in the recipient fields becomes tokens (on Enter, on leaving, before
    /// sending).
    pub fn settle(&mut self) {
        for f in Field::RECIPIENTS {
            let text = std::mem::take(&mut self.edit(f).text);
            let new = tokens(&text);
            self.edit(f).replace_text(String::new());
            self.add_tokens(f, new);
        }
        self.revision += 1;
    }

    /// Adds tokens to a recipient field, leaving out addresses it already has.
    fn add_tokens(&mut self, f: Field, new: Vec<String>) {
        let mut bare = Vec::new();
        if let Some(t) = self.tokens_mut(f) {
            for n in new {
                if !t.iter().any(|x| address_of(x).eq_ignore_ascii_case(address_of(&n))) {
                    if display_name(&n).is_none() && valid(address_of(&n)) {
                        bare.push(address_of(&n).to_owned());
                    }
                    t.push(n);
                }
            }
        }
        // Someone the mail knows, committed by address alone, takes their name when it's found.
        for a in bare {
            self.outbox.ask_name(&a);
        }
    }

    /// Puts the names found for bare addresses on their tokens. Returns whether any changed.
    pub fn apply_names(&mut self) -> bool {
        let named = std::mem::take(&mut self.outbox.named);
        let Some(d) = self.draft.as_mut() else { return false };
        let mut changed = false;
        for (address, name) in named {
            for list in [&mut d.fields.to, &mut d.fields.cc, &mut d.fields.bcc] {
                for t in list.iter_mut() {
                    if display_name(t).is_none() && address_of(t).eq_ignore_ascii_case(&address) {
                        *t = mailbox(&name, address_of(t));
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.touch();
            self.revision += 1;
        }
        changed
    }

    /// Text pasted into a recipient field: every recipient in it becomes a token at once, in
    /// whatever form it came; what was typed before stays with it.
    pub fn paste_recipients(&mut self, f: Field, text: &str) {
        let typed = self.edit_ref(f).text.clone();
        // A paste adds at most PASTE_PEOPLE recipients from its first PASTE_CHARS characters
        // (4N6); the line by Send says what was left.
        let cut = text.chars().count() > PASTE_CHARS;
        let text: String = text.chars().take(PASTE_CHARS).collect();
        let mut all = parse_recipients(&format!("{typed}\n{text}"));
        let more = all.len() > PASTE_PEOPLE;
        all.truncate(PASTE_PEOPLE);
        if cut || more {
            self.line = Some((crate::words::plural(all.len(), "Only the first recipient pasted was added.", "Only the first {n} recipients pasted were added."), false));
        }
        self.add_tokens(f, all);
        self.edit(f).replace_text(String::new());
        self.touch();
        self.note = None;
        self.revision += 1;
    }

    /// The tokens in `f` that aren't complete addresses.
    pub fn incomplete(&self, f: Field) -> Vec<&String> {
        self.tokens(f).iter().filter(|t| !valid(address_of(t))).collect()
    }

    /// Why it can't be sent yet, and the field to fix.
    pub fn problem_at(&self) -> Option<(Field, String)> {
        let d = self.draft.as_ref()?;
        if d.fields.to.is_empty() && d.fields.cc.is_empty() && d.fields.bcc.is_empty() {
            return Some((Field::To, "Add someone to send it to.".to_owned()));
        }
        for f in Field::RECIPIENTS {
            if let Some(t) = self.incomplete(f).first() {
                return Some((f, crate::words::not_an_address(&shortened(address_of(t)))));
            }
        }
        None
    }

    /// Puts the keyboard in `f` and nowhere else in the composer.
    pub fn focus(&mut self, f: Field) {
        for g in [Field::To, Field::Cc, Field::Bcc, Field::Subject, Field::Body, Field::Quote] {
            self.edit(g).focused = g == f;
        }
        if Field::RECIPIENTS.contains(&f) {
            self.recipients_open = true;
        }
        self.revision += 1;
    }

    pub fn pick(&mut self, f: Field, token: String) {
        self.add_tokens(f, vec![token]);
        self.edit(f).replace_text(String::new());
        self.touch();
        self.revision += 1;
    }

    pub fn remove_token(&mut self, f: Field, at: usize) {
        if let Some(t) = self.tokens_mut(f)
            && at < t.len()
        {
            t.remove(at);
        }
        self.touch();
        self.revision += 1;
    }

    /// Superhuman's "move to Bcc" for an introduction (⇧⌘I): who the reply was to (the
    /// introducer) goes to Bcc and the people copied (the ones introduced) become its To. Nothing
    /// changes, and false comes back, when no one is copied.
    pub fn move_to_bcc(&mut self) -> bool {
        let Some(d) = self.draft.as_mut() else { return false };
        if d.fields.cc.is_empty() {
            return false;
        }
        let to = std::mem::replace(&mut d.fields.to, std::mem::take(&mut d.fields.cc));
        d.fields.show_cc = true;
        d.fields.show_bcc = true;
        self.add_tokens(Field::Bcc, to);
        self.recipients_open = true;
        self.touch();
        self.revision += 1;
        true
    }

    /// Bcc shown, beside a Cc that came with a reply all.
    pub fn show_bcc(&mut self) {
        if let Some(d) = self.draft.as_mut() {
            d.fields.show_cc = true;
            d.fields.show_bcc = true;
        }
        self.touch();
        self.revision += 1;
    }

    pub fn toggle(&mut self, cc: bool) {
        if let Some(d) = self.draft.as_mut() {
            if cc {
                // Opened by the person: both copy fields, as in Mail.
                d.fields.show_cc = !d.fields.show_cc;
                d.fields.show_bcc = d.fields.show_cc;
            } else {
                d.fields.show_quote = !d.fields.show_quote;
            }
        }
        self.touch();
        self.revision += 1;
    }

    /// A change to the open draft: saved after a pause, or within `SAVE_WITHIN` at most.
    fn touch(&mut self) {
        self.untouched_saved = false;
        let now = Instant::now();
        self.dirty = Some(now);
        self.dirty_first.get_or_insert(now);
        save_log(|| format!("edit {}", self.body.text.len()));
    }

    /// Saves once the person has paused, or once a change has waited `SAVE_WITHIN`. Returns
    /// whether it saved.
    pub fn autosave(&mut self) -> bool {
        let paused = self.dirty.is_some_and(|t| t.elapsed() >= SAVE_PAUSE);
        let overdue = self.dirty_first.is_some_and(|t| t.elapsed() >= SAVE_WITHIN);
        if !(paused || overdue) {
            return false;
        }
        self.save_now();
        true
    }

    /// Saves at once if anything's waiting: the keys left the composer, the window went to the
    /// back, or something long is about to happen (the Attach dialog, a file copied in).
    pub fn save_if_dirty(&mut self) -> bool {
        if self.dirty.is_none() {
            return false;
        }
        self.save_now();
        true
    }

    /// The open draft's place on the account, as the outbox last heard it (with the revision it
    /// speaks of). Returns whether it changed.
    pub fn refresh_server(&mut self) -> bool {
        let Some(d) = self.draft.as_mut() else { return false };
        let Some(x) = self.outbox.drafts.iter().find(|x| x.id == d.id) else { return false };
        if x.server == d.server && x.revision == d.revision && x.other == d.other {
            return false;
        }
        d.revision = d.revision.max(x.revision);
        d.other.clone_from(&x.other);
        let server = x.server.clone();
        note_server(d, &server);
        self.revision += 1;
        true
    }

    pub fn save_now(&mut self) {
        self.untouched_saved = false;
        self.dirty = None;
        self.dirty_first = None;
        // Sent from another device: the engine ended the draft; saving would bring it back.
        if self.draft.as_ref().is_some_and(sent_elsewhere) {
            return;
        }
        self.collect();
        if let Some(mut d) = self.draft.take() {
            self.fresh &= d.is_empty();
            self.outbox.save(&mut d);
            self.draft = Some(d);
        }
    }

    /// Why it can't be sent yet, in a sentence.
    pub fn problem(&self) -> Option<&'static str> {
        let d = self.draft.as_ref()?;
        let all: Vec<&String> = d.fields.to.iter().chain(&d.fields.cc).chain(&d.fields.bcc).collect();
        if all.is_empty() {
            return Some("Add someone to send it to.");
        }
        if all.iter().any(|t| !valid(address_of(t))) {
            return Some("One address isn't complete. Fix it or remove it.");
        }
        None
    }

    /// Keeps the open draft's message text, with its undo history, for when it comes back.
    pub fn keep_body(&mut self) {
        let Some(id) = self.draft.as_ref().map(|d| d.id.clone()) else { return };
        let body = std::mem::replace(&mut self.body, TextEdit::new(""));
        self.kept.retain(|(k, _)| *k != id);
        self.kept.push((id, body));
        if self.kept.len() > 8 {
            self.kept.remove(0);
        }
    }

    /// Where the person's words end in the message: before the signature while it's untouched,
    /// else the end. Typing sent into the message from elsewhere goes here.
    pub fn words_end(&self) -> usize {
        let text = &self.body.text;
        let sig = self.draft.as_ref().map(|d| d.fields.signature.as_str()).filter(|s| !s.is_empty() && text.ends_with(*s)).map_or(0, str::len);
        let end = text.len() - sig;
        // Before the blank line that leads into the signature, when the words are empty.
        text[..end].trim_end_matches('\n').len().min(end)
    }

    /// Puts `block` (a signature, or nothing) where the draft's signature is: replacing the one
    /// it was begun with while the body still ends with it untouched, or under the words when it
    /// had none. One the person edited stays as it is. Returns whether the body changed.
    pub fn swap_signature(&mut self, block: &str) -> bool {
        let Some(d) = self.draft.as_mut() else { return false };
        let old = d.fields.signature.clone();
        if old == block {
            return false;
        }
        let body = self.body.text.clone();
        let base = match body.strip_suffix(old.as_str()) {
            Some(base) if !old.is_empty() => base.to_owned(),
            _ if old.is_empty() => body.trim_end().to_owned(),
            // Edited: the person's now.
            _ => return false,
        };
        let text = format!("{base}{block}");
        let caret = self.body.focus.min(base.len());
        self.body.replace_text(text.clone());
        self.body.set_selection(caret, caret);
        d.fields.signature = block.to_owned();
        d.fields.body = text;
        self.touch();
        self.revision += 1;
        true
    }

    /// Adds files from this computer to the open draft (a drop, a paste, the Attach dialog).
    /// Returns what to say aloud, and a line for beside Send when one couldn't be added.
    pub fn attach(&mut self, paths: &[PathBuf]) -> (Option<String>, Option<String>) {
        // Copying a large file in takes a moment: what's written is kept first.
        self.save_if_dirty();
        let Some(d) = self.draft.as_mut() else { return (None, None) };
        let mut added: Vec<String> = Vec::new();
        let mut why: Option<String> = None;
        for p in paths {
            let name = shown_name(&p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string()));
            match std::fs::metadata(p) {
                // A folder isn't one file; zipping it would be a guess about what the person wants.
                Ok(m) if m.is_dir() => why = Some(format!("“{name}” is a folder, and folders can't be attached. Compress it in Finder (Compress “{name}”) and attach the .zip.")),
                Ok(m) => {
                    // The same file twice, by any path to it, is one attachment.
                    let real = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
                    if d.fields.attachments.iter().any(|a| a.path().is_some_and(|q| std::fs::canonicalize(q).unwrap_or_else(|_| q.to_path_buf()) == real)) {
                        why = Some(format!("“{name}” is already attached."));
                        continue;
                    }
                    // An account's draft: the engine takes its copy now (the request's token marks
                    // it until it answers); the demo's keeps the path.
                    let token = d.engine.then(|| self.outbox.next_token());
                    if let Some(token) = token {
                        self.outbox.file_op(&d.id, FileOp::Path { token, path: real.clone(), name: name.clone(), mime: mime_of(&name) });
                    }
                    d.fields.attachments.push(Attached { name: name.clone(), bytes: m.len(), mime: mime_of(&name), source: Source::File(real), modified_ms: modified_ms(&m), engine: None, token });
                    added.push(name);
                }
                Err(_) => why = Some(format!("“{name}” couldn't be read, so it isn't attached.")),
            }
        }
        let said = match added.len() {
            0 => None,
            1 => Some(format!("Attached {}", added[0])),
            n => Some(crate::words::plural(n, "Attached {n} file", "Attached {n} files")),
        };
        if !added.is_empty() {
            self.edited_files();
        }
        (said, why)
    }

    /// A file given as its bytes (a browser has no paths): the engine keeps them. As `attach`
    /// answers. One frame of the service's socket carries it, so it has a size of its own to keep to.
    #[cfg(target_arch = "wasm32")]
    pub fn attach_bytes(&mut self, name: String, mime: String, bytes: Vec<u8>) -> (Option<String>, Option<String>) {
        const MAX: usize = 22 * 1024 * 1024;
        self.save_if_dirty();
        let name = shown_name(&name);
        if bytes.len() > MAX {
            return (None, Some(format!("“{name}” is over 22 MB, too large to attach from a browser.")));
        }
        let token = self.outbox.next_token();
        let Some(d) = self.draft.as_mut() else { return (None, None) };
        if !d.engine {
            return (None, Some(format!("“{name}” couldn't be attached to this draft.")));
        }
        let mime = if mime.is_empty() { mime_of(&name) } else { mime };
        d.fields.attachments.push(Attached { name: name.clone(), bytes: bytes.len() as u64, mime: mime.clone(), source: Source::Copied, modified_ms: None, engine: None, token: Some(token) });
        self.outbox.file_op(&d.id, FileOp::Bytes { token, name: name.clone(), mime, bytes });
        self.edited_files();
        (Some(format!("Attached {name}")), None)
    }

    /// A picture pasted from the clipboard: it has no file, so it's written into the profile
    /// once and attached as "Pasted picture.png".
    pub fn attach_picture(&mut self, png: &[u8]) -> Option<String> {
        // An account's draft: the engine keeps the picture's bytes; nothing is written here.
        if self.draft.as_ref().is_some_and(|d| d.engine) {
            let token = self.outbox.next_token();
            let d = self.draft.as_mut()?;
            let taken = |n: &str| d.fields.attachments.iter().any(|a| a.name == n);
            let name = (1..).map(|n| if n == 1 { "Pasted picture.png".to_owned() } else { format!("Pasted picture {n}.png") }).find(|n| !taken(n))?;
            self.outbox.file_op(&d.id, FileOp::Bytes { token, name: name.clone(), mime: "image/png".to_owned(), bytes: png.to_vec() });
            d.fields.attachments.push(Attached { name: name.clone(), bytes: png.len() as u64, mime: "image/png".to_owned(), source: Source::Copied, modified_ms: None, engine: None, token: Some(token) });
            self.edited_files();
            return Some(format!("Attached {name}"));
        }
        let dir = self.outbox.dir()?.join(PASTED_DIR);
        std::fs::create_dir_all(&dir).ok()?;
        let d = self.draft.as_mut()?;
        let taken = |n: &str| d.fields.attachments.iter().any(|a| a.name == n);
        let name = (1..).map(|n| if n == 1 { "Pasted picture.png".to_owned() } else { format!("Pasted picture {n}.png") }).find(|n| !taken(n))?;
        let path = dir.join(format!("{}-{}.png", now_ms(), d.fields.attachments.len()));
        if !write_whole(&path, png) {
            return None;
        }
        let m = std::fs::metadata(&path).ok()?;
        d.fields.attachments.push(Attached { name: name.clone(), bytes: m.len(), mime: "image/png".to_owned(), source: Source::Pasted(path), modified_ms: modified_ms(&m), engine: None, token: None });
        self.edited_files();
        Some(format!("Attached {name}"))
    }

    /// Takes a file off the draft (a pasted picture's own copy goes too). Returns its name.
    pub fn unattach(&mut self, at: usize) -> Option<String> {
        let d = self.draft.as_mut()?;
        if at >= d.fields.attachments.len() {
            return None;
        }
        let a = d.fields.attachments.remove(at);
        if let Source::Pasted(p) = &a.source {
            let _removed = std::fs::remove_file(p);
        }
        // The engine's copy comes off with it (or, still being taken, once it is).
        match (&a.engine, a.token) {
            (Some(e), _) => self.outbox.file_op(&d.id, FileOp::Remove { id: e.id.clone() }),
            (None, Some(token)) => self.outbox.cancel_file(token),
            _ => {}
        }
        self.edited_files();
        Some(a.name)
    }

    /// Why an account draft's files can't go yet: one couldn't be fetched, or some are still
    /// being attached or fetched. None when they're all the engine's copies.
    pub fn files_not_ready(&self) -> Option<String> {
        use inbox_api::AttachState;
        let d = self.draft.as_ref().filter(|d| d.engine)?;
        if let Some(a) = d.fields.attachments.iter().find(|a| matches!(a.engine.as_ref().map(|e| &e.state), Some(AttachState::Failed { .. }))) {
            return Some(crate::words::fill("“{name}” couldn't be fetched from the original message. Remove it to send the rest.", &[("name", &a.name)]));
        }
        let open = d.fields.attachments.iter().filter(|a| a.token.is_some() || matches!(a.engine.as_ref().map(|e| &e.state), Some(AttachState::Fetching { .. }))).count();
        (open > 0).then(|| crate::words::plural(open, "One file is still being attached. Send again when it's listed.", "{n} files are still being attached. Send again when they're listed."))
    }

    /// The engine's answer about the open draft's files (`Happened::Files`): its list, keeping
    /// where an answered file came from and the requests still open here.
    pub fn apply_files(&mut self, id: &str, token: Option<u64>, list: Vec<Attached>) {
        let Some(d) = self.draft.as_mut().filter(|d| d.id == id) else { return };
        let mine = std::mem::take(&mut d.fields.attachments);
        let mut out = Vec::new();
        for mut a in list {
            if matches!(a.source, Source::Copied)
                && let Some(t) = token
                && let Some(p) = mine.iter().find(|m| m.token == Some(t))
            {
                a.source = p.source.clone();
            }
            out.push(a);
        }
        let open: Vec<Attached> = mine.into_iter().filter(|m| m.engine.is_none() && m.token.is_some_and(|t| Some(t) != token && !self.outbox.files_done.contains(&t)) && !out.iter().any(|o| o.token == m.token)).collect();
        out.extend(open);
        d.fields.attachments = out;
        self.revision += 1;
        // A line by Send that asked to wait for files ("… Send again when they're listed.") is
        // done with once they all are (5N1).
        if self.line.as_ref().is_some_and(|(l, _)| l.ends_with("listed.")) && self.files_not_ready().is_none() && self.files_wait.is_none() {
            self.line = None;
        }
    }

    /// A file the engine couldn't take: off the list, with why beside Send.
    pub fn file_refused(&mut self, id: &str, token: Option<u64>, fault: &Fault) -> Option<String> {
        let d = self.draft.as_mut().filter(|d| d.id == id)?;
        let name = token.and_then(|t| d.fields.attachments.iter().find(|a| a.token == Some(t))).map(|a| a.name.clone())?;
        d.fields.attachments.retain(|a| a.token != token);
        let words = attach_refused(fault, &name);
        self.line = Some((words.clone(), true));
        self.revision += 1;
        Some(words)
    }

    /// An account draft's files the engine doesn't have yet (kept beside the draft before the
    /// engine took copies): handed to it once, when the draft opens.
    fn hand_over_files(&mut self) {
        let Some(d) = self.draft.as_mut().filter(|d| d.engine) else { return };
        for a in d.fields.attachments.iter_mut().filter(|a| a.engine.is_none() && a.token.is_none()) {
            let Some(path) = a.path().map(Path::to_path_buf) else { continue };
            let token = self.outbox.next_token();
            self.outbox.file_op(&d.id, FileOp::Path { token, path, name: a.name.clone(), mime: a.mime.clone() });
            a.token = Some(token);
        }
    }

    fn edited_files(&mut self) {
        self.asked_no_file = false;
        self.touch();
        self.line = None;
        self.check_files(true);
        self.revision += 1;
    }

    /// Looks again at the attached files on this computer (gone, changed); \`now\` asks at once,
    /// otherwise at most every two seconds. Returns whether any stands differently.
    pub fn check_files(&mut self, now: bool) -> bool {
        if !now && self.files_checked.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
            return false;
        }
        self.files_checked = Some(Instant::now());
        let states: Vec<FileNow> = self.draft.as_ref().map(|d| d.fields.attachments.iter().map(Attached::now).collect()).unwrap_or_default();
        let changed = states != self.files_now;
        self.files_now = states;
        if changed {
            self.revision += 1;
        }
        changed
    }

    /// An account draft whose files the engine is still fetching (a forward's, a saved draft's)
    /// is read again every second until they're Ready or Failed, so each row turns from "Getting
    /// it…" to its size, and Send's line goes, without the person doing anything (5N1).
    pub fn poll_files(&mut self) -> bool {
        use inbox_api::AttachState;
        let Some(d) = self.draft.as_ref().filter(|d| d.engine) else { return false };
        let ours = d.fields.attachments.iter().any(|a| matches!(a.engine.as_ref().map(|e| &e.state), Some(AttachState::Fetching { .. })));
        let theirs = self.outbox.drafts.iter().find(|x| x.id == d.id).is_some_and(|x| x.fields.attachments.iter().any(|a| matches!(a.engine.as_ref().map(|e| &e.state), Some(AttachState::Fetching { .. }))));
        if !(ours || theirs) || self.files_polled.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            return false;
        }
        self.files_polled = Some(Instant::now());
        let id = d.id.clone();
        self.outbox.refresh_files(&id)
    }

    /// The attached files' size together, as they are now.
    pub fn files_bytes(&self) -> u64 {
        let Some(d) = self.draft.as_ref() else { return 0 };
        d.fields.attachments.iter().enumerate().map(|(n, a)| match self.files_now.get(n) {
            Some(FileNow::Changed(b)) => *b,
            Some(FileNow::Gone) => 0,
            _ => a.bytes,
        }).sum()
    }

    /// The open draft, as written now, taken out without saving: the engine ended it (sent
    /// elsewhere), so a save would bring it back.
    pub fn take_ended(&mut self) -> Option<Draft> {
        self.settle();
        self.collect();
        self.keep_body();
        let d = self.draft.take()?;
        self.dirty = None;
        self.dirty_first = None;
        self.line = None;
        self.revision += 1;
        Some(d)
    }

    /// Sets the draft aside. Only an empty placeholder begun in this composer may be dropped.
    /// Returns whether a save was needed.
    pub fn close(&mut self) -> bool {
        self.later_open = false;
        self.later = TextEdit::new("");
        if !self.untouched_saved {
            self.settle();
            self.collect();
        }
        self.keep_body();
        let Some(mut d) = self.draft.take() else { return false };
        self.dirty = None;
        self.dirty_first = None;
        self.line = None;
        self.revision += 1;
        if sent_elsewhere(&d) {
            // Gone already (the engine ended it when it was sent elsewhere): nothing to keep.
            self.outbox.drafts.retain(|x| x.id != d.id);
            return false;
        }
        if self.untouched_saved {
            return false;
        }
        if self.fresh && d.is_empty() {
            self.outbox.drop_draft(&d.id);
            return false;
        }
        self.outbox.save(&mut d);
        // Closed: to the account now, not after its quiet (FlushDraft, after this save).
        self.outbox.flush(&d.id);
        true
    }
}
