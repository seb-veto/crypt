//! The mail on screen and the transition that changes it. The engine owns the mail: this holds
//! the directory, the pages of the current list and the open conversation's reader page it
//! projected, and the person's place in them (the cursor and the open conversation by
//! conversation key, overlays, the undo notice, the reply box). Every change goes through
//! [`Mail::step`] (what the person did) or [`Mail::answer`] and [`Mail::notice`] (what the
//! engine said); [`Mail::pump`] says which requests to send next. Nothing here waits.

pub mod find;
pub mod commands;
pub mod dir;
pub mod machine;
pub mod files;
pub mod invite;
pub mod quote;
pub mod shield;
pub mod person;
pub mod pick;
pub mod strip;
mod followup;
pub mod quiet;
pub mod know;
pub mod natural;
mod chips;
mod snippets;
pub mod rules;
pub mod splits;
pub mod glance;
pub mod smart;
pub mod signin;
pub mod trackers;
pub mod links;
pub mod browse;
pub mod unsub;
pub mod clean;
pub mod screen;
pub mod faces;

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::sync::Arc;

use inbox_core::model as m;
use inbox_core::views::{Presentation, SectionKind};
use inbox_core::{Accent, Appearance, Density, LocalClock, MailScope, PresetId, ReaderPosition, Route, Settings, Tab, TextSize, ThemeId, View};
use inbox_api::{Answer, ContentState, FailureKind, MailAction, MailReceipt, Count, Delta, Edit, Fault, Key, ListPage, ReaderMessage, ReaderPage, Row, Section, Summary, SyncState, Target, ViewQuery};

use self::commands::Command;
use self::dir::{Dir, Rights};

/// Seconds the undo notice stays.
pub const NOTICE_SECS: f64 = 5.0;
/// How long a notice whose Undo the engine keeps stays (Done, Remind me, a move, a label):
/// Superhuman's toasts stay about 9 s. A message in its hold and a discarded draft keep
/// NOTICE_SECS: their undo lives only as long as the hold.
pub const UNDO_SECS: f64 = 9.0;
/// How long a notice with nothing to undo stays (Anomaly's rule: about four seconds, the bar
/// emptying linearly, standing still under the pointer or the keys).
pub const PLAIN_SECS: f64 = 4.0;
/// How long a problem that lasts is said (its account's line keeps it after).
pub const TROUBLE_SECS: f64 = 6.0;
/// How long a message's text may take before the reader says it's coming (loading lines under
/// its start): a body from this computer comes in a frame or two, and lines would flicker.
const WAIT_SAYS: f64 = 0.5;
/// Rows the first page of a list asks for, then each later page.
const FIRST_PAGE: usize = 64;
const PAGE: usize = 100;
/// Rows kept loaded past the end of what's visible at rest, so scrolling rarely meets an empty row.
const AHEAD: usize = 64;
/// Read-ahead once the list has scrolled past its top: far enough ahead of Rune's 2-viewport
/// overscan that fast wheeling stays off placeholder rows, buffered in batches before bumping
/// `version` so Rune doesn't rebuild every virtual row key on every 100-row page.
const SCROLL_AHEAD: usize = 600;
const PUBLISH_AHEAD: usize = 100;
const PUBLISH_BATCH: usize = 600;
/// Rows held beyond the view on either side before they're let go (scale): wide enough to hold
/// `SCROLL_AHEAD` plus incoming pages without evicting rows just fetched.
const KEEP: usize = 900;
/// Reloads for changes during a sync come at most this often (the engine's ask).
const RELOAD_GAP: f64 = 0.5;
/// How long an empty list gathers a first download's first rows before it reads them (first_gather),
/// unless the download ends sooner.
const FIRST_GATHER: f64 = 1.5;
/// The most rows a refresh reloads before it replaces what's on screen; rows past it page in
/// Seconds the cursor rests on a conversation before its preview fetches what isn't here.
const PREVIEW_REST: f64 = 0.35;
/// How long a conversation's messages wait for their text before showing as they are.
const READER_HOLD: f64 = 0.35;
/// How long an open from the list holds the list in view while the conversation's local page
/// and formatting finish, so it appears whole in one frame instead of flashing a placeholder.
const OPEN_HOLD: f64 = 0.15;
/// The key of the current find match's highlight, and where the reader puts it.
pub const FIND_CURRENT: &str = "find-current";
pub const FIND_AT: f32 = 160.0;
/// A run of this many folded messages or more shows its first, "N more messages" and its last
/// two (`parts::thread`).
pub const LONG_RUN: usize = 6;
/// How long they wait for the formatting of mail that's already here.
const READER_HOLD_LOCAL: f64 = 1.2;
/// Message bodies fetched at once.
const HYDRATING: usize = 4;
/// How long G waits for its second key.
const GO_SECS: f64 = 1.6;
/// The label or folder the engine keeps reminders in.
const REMINDERS: &str = inbox_api::SNOOZE_LABEL;
/// A reminder's time that has come: back to the inbox now (the engine's Unsnooze).
pub const WAKE: i64 = 0;
/// Conversations longer than this open on their window (`Reader::windowed`).
const WINDOW_AFTER: usize = 64;

/// Where keyboard commands go while a conversation is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Focus {
    List,
    Reader,
}

/// What a row of the list is, for the cursor and actions.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Item {
    Thread(Key),
    Stack(&'static str),
    More(&'static str),
}

/// The list's cursor and the open conversation.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Selection {
    Empty,
    Cursor(Item),
    Reading { thread: Key, focus: Focus },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Overlay {
    None,
    Commands { query: String, active: usize },
    Settings,
    /// The mailbox switcher, its highlighted row an index of [`Mail::switcher_entries`].
    /// The folders' drawer.
    Switcher { active: usize },
    /// The add account form, from Settings or the command menu.
    AddAccount { from_settings: bool },
    /// "Delete label?": what deleting it does (the engine's LabelImpact, once it has said).
    /// `stale`: the count was asked while changes to this label were still on their way (the
    /// engine counts what's stored), so it isn't said; asked again once they're done.
    DeleteLabel { account: String, label: String, name: String, impact: Option<(usize, usize, usize)>, stale: bool },
    /// The rule sheet (`rules::Sheet`), from Settings (Escape goes back there) or the command menu.
    Rule { from_settings: bool },
    /// The keyboard shortcuts sheet (?), read from the commands table.
    Shortcuts,
}

/// A Gmail label change for the engine (round 5), run by the app.
#[derive(Clone, Debug, PartialEq)]
pub enum LabelAct {
    Create { account: String, name: String },
    Rename { account: String, label: String, name: String, from: String },
    Delete { account: String, label: String, name: String },
    Impact { account: String, label: String },
    /// Undo by the engine's id, with what the notice says once it's taken back.
    Undo { undo: i64, said: String },
}

/// A split of the inbox in the band: its name, whether it's the one on screen, and its counts.
#[derive(Clone, Debug, PartialEq)]
pub struct Split {
    pub id: &'static str,
    pub name: &'static str,
    pub active: bool,
    pub count: Count,
}

/// The verb "New label…" puts before the command menu's field.
pub const NEW_LABEL_VERB: &str = "New label ";

/// A place to go: a row of the sidebar and of the mailbox switcher.
/// "Go to date…" under way: the rows `lo..hi` it's narrowed to, and whether a read is out.
#[derive(Clone, Debug)]
pub struct Probe {
    before_ms: i64,
    label: String,
    lo: usize,
    hi: usize,
    busy: bool,
    /// The list was read again under it: it waits for a list at a revision other than this.
    parked: Option<u64>,
}

/// A row of search's results: a heading, or the hit at that index of `found_hits()`.
#[derive(Clone, Debug, PartialEq)]
pub enum FoundRow {
    Heading(String),
    Hit(usize),
}

/// Rows being dragged: one conversation (`one`, acted on alone, the picks left as they are) or
/// every pick; where the pointer is, and the sidebar entry it's over.
#[derive(Clone, Debug, PartialEq)]
pub struct RowDrag {
    /// The row the drag started from.
    pub from: Key,
    pub one: Option<Key>,
    pub count: usize,
    pub subject: String,
    pub at: [f32; 2],
    pub over: Option<usize>,
}

/// The sidebar's labels as the person left them (appearance 4, "dense beside empty"): up to
/// eight in use show, the rest behind "More labels"; a label with labels under it is closed
/// until opened, and stays as left.
#[derive(Clone, Debug, Default, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
pub struct LabelFold {
    /// Mailbox ids of the labels opened to show the labels under them.
    #[serde(default)]
    pub open: Vec<String>,
    /// Every label shows (More labels was chosen).
    #[serde(default)]
    pub all: bool,
    /// Labels pinned to the tabs, in the order they were.
    #[serde(default)]
    pub pinned: Vec<String>,
    /// Labels gone to lately, newest first (at most sixteen).
    #[serde(default)]
    pub visits: Vec<String>,
    /// The person's own splits (saved searches as tabs), in the order made.
    #[serde(default)]
    pub splits: Vec<splits::Saved>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SwitchEntry {
    pub scope: MailScope,
    /// A label's mailbox id, its listed parent's, and whether labels sit under it.
    pub id: Option<String>,
    pub parent: Option<String>,
    pub kids: bool,
    pub label: String,
    pub account: Option<String>,
    pub role: Option<dir::Role>,
    /// The count beside it: unread conversations, or the drafts waiting.
    pub unread: usize,
    /// Whether it has unread mail, by what the engine knows even while the number isn't shown
    /// (the provider's figure during a first pass, else its own count): which labels show in the
    /// sidebar follows this, not the number withheld (the lead's round-18 finding).
    pub has_unread: bool,
    /// The count is unread mail (heavier), rather than a plain number.
    pub strong: bool,
    pub group_start: bool,
    pub read_only: bool,
    /// A label or folder nested under another, by how deep.
    pub depth: u8,
    /// The name of the group it opens ("Labels", an account), shown above it in the sidebar.
    pub group: Option<String>,
    /// What its glyph shows.
    pub glyph: Glyph,
}

/// A navigation row's glyph.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Glyph {
    Inbox,
    Starred,
    Drafts,
    Sent,
    Archive,
    Spam,
    Trash,
    Label,
    Folder,
    /// An account's inbox: its mark.
    Account,
    /// The Scheduled place.
    Scheduled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NoticeKind {
    Archived,
    Deleted,
    /// Out of the inbox until a reminder brings it back.
    Reminded,
    /// Moved to a folder (or a label, on Gmail).
    Moved,
    /// A label added or taken off.
    Labeled,
    /// A message on its way, or a draft kept.
    Sent,
    /// Something didn't happen.
    Failed,
    /// Z took something back.
    Undone,
    /// Something changed on another device.
    Elsewhere,
    /// Starred or its star taken off.
    Starred,
    /// Marked read or unread.
    Marked,
    /// Something worth knowing, nothing to undo (a long download starting).
    Info,
    /// A problem that lasts: an account's mail isn't coming in, or it must be signed in again, or
    /// the Mac is offline. Said once as it starts and again when something needs that account;
    /// the account's own line (the drawer, the right column, Settings) says it while it lasts.
    Trouble,
}

/// Which notices take each other's place: a newer one replaces one of its own class; one of
/// another class waits for its turn (one each), and the notice up counts them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeClass {
    /// What the person just did, its undo, or why it didn't happen.
    Own,
    /// What came back later or from elsewhere: a late refusal, "changed elsewhere", news.
    Later,
    /// A problem that lasts (`NoticeKind::Trouble`).
    Trouble,
}

/// How the notice's Undo reaches the engine: the action it reverses, once the engine has
/// numbered it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UndoRef {
    None,
    /// Sent; the engine hasn't answered yet.
    Pending(u64),
    Ready(i64),
    /// Done through another Mac than the one the app is on: undone there, once it's back.
    Elsewhere { server: String, mac: String, op: i64, label: bool },
    /// No undo: the account is read-only, and the notice offers to allow changes.
    Allow(String),
    /// A message in its hold.
    Send(u64),
    /// A discarded draft.
    Discard,
    /// A draft deleted from the Drafts list: Undo brings it back to the list, closed.
    DiscardQuiet,
    /// An account about to be removed: Undo keeps it.
    Removal,
    /// No undo: the notice's button goes on to this conversation (the open one left the
    /// mailbox elsewhere).
    GoOn(Item),
    /// A label made, renamed or deleted: the engine's UndoLabel id.
    Label(i64),
    /// One of the person's own splits removed: Undo puts it back (mail/splits.rs).
    Split(u64),
    /// No undo: the notice's button tries the account (its id) again.
    Retry(String),
    /// No undo: the notice's button signs the account (its id) in again.
    SignIn(String),
}

/// A mail action the session can still take back: Z undoes the newest first, whichever
/// mailbox it was done in (the engine keeps an action's undo for a day).
#[derive(Clone, Debug)]
struct Undoable {
    undo: UndoRef,
    /// The action itself, so Redo can do it again (None for what can't be redone).
    again: Option<Act>,
    /// A rule made with it, a mute or a block (mail/quiet.rs): Redo makes it with the move.
    quiet: Option<quiet::QuietAct>,
    /// Whether it showed in the list at once (an edit), rather than only on its server.
    local: bool,
    /// What its notice said ("Archived"), and the conversation's subject.
    text: String,
    subject: Option<String>,
    /// Where the cursor was, and in which mailbox, so it comes back there when undone there.
    selection: Selection,
    scope: MailScope,
    /// A bulk action's other changes, taken back with it.
    group: Vec<UndoRef>,
    /// A bulk action, to do again (Redo) on the same conversations.
    bulk: Option<(pick::Bulk, Vec<Key>)>,
    /// The act it was made for (its UndoRef::Pending before the engine numbered it).
    act: Option<u64>,
    /// An undo that lived only in its notice (a message in its hold, a discarded draft), moved
    /// here when another notice took the notice's place: good until then.
    until: Option<f64>,
}

/// A notice waiting for its turn (`Mail::raise`): what it says and how long it stays.
#[derive(Clone, Debug)]
struct Waiting {
    kind: NoticeKind,
    text: String,
    subject: Option<String>,
    undo: UndoRef,
    secs: f64,
    /// For an undo that lives only in its notice (a hold): when it ends, whenever it shows.
    until: Option<f64>,
    /// The person's own (it doesn't wait behind an Undo).
    own: bool,
}

impl Waiting {
    /// Its class, given whether it came late (`Mail::present`).
    fn class(&self, late: bool) -> NoticeClass {
        if self.kind == NoticeKind::Trouble {
            NoticeClass::Trouble
        } else if late {
            NoticeClass::Later
        } else {
            NoticeClass::Own
        }
    }
}

/// A change refused, or that failed, for want of disk space.
pub const DISK_REFUSED: &str = "The disk is full, so this wasn't changed. Free some space, then try again.";

/// How many of the session's actions Z can take back.
const UNDO_DEPTH: usize = 100;

#[derive(Clone, Debug, PartialEq)]
pub enum Notice {
    None,
    Shown { id: u64, kind: NoticeKind, text: String, subject: Option<String>, undo: UndoRef, selection: Selection, due: f64, secs: f64 },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Reply {
    Closed,
    /// Writing at the foot of a conversation: a reply, reply all or forward.
    Open { thread: Key },
    /// Writing a new message, where the layout shows a conversation.
    New,
}

/// What the person did to the message they're writing; the app's composer carries it out.
#[derive(Clone, Debug, PartialEq)]
pub enum ComposeAct {
    /// Send, then archive the conversation it answers.
    SendDone,
    Open { mode: crate::compose::Mode, thread: Option<Key> },
    /// Leave it, saved.
    Close,
    Send,
    Discard,
    UndoSend(u64),
    UndoDiscard,
    CheckAgain(u64),
    SendAgain(u64),
    OpenDraft(String),
    /// A message waiting to send: try it now.
    TryNow(u64),
    /// Send later (round 15).
    SendLater(i64),
    SendNow(u64),
    Unschedule(u64),
    /// Remind me if no reply at this time, or not anymore: the message being written's, else the
    /// cursor's conversation (app/followup.rs).
    FollowUp(Option<i64>),
    /// Draft with OpenCode (write.rs).
    Write(crate::write::Act),
    /// A reply chip's words, in the reply just opened (chips.rs).
    Chip(String),
    /// Snippets (parts/snippets.rs).
    Snippet(crate::parts::snippets::Act),
}

/// Bumped when the part of the state they name changes, for views to version what they build.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Revisions {
    pub dir: u64,
    pub list: u64,
    pub selection: u64,
    pub settings: u64,
    pub overlay: u64,
    pub notice: u64,
    pub reply: u64,
    pub reader: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusTarget {
    List,
    /// The open conversation's find field.
    ThreadFind,
    /// The list's search field.
    Find,
    Reader,
    Reply,
    Commands,
}

/// Where an open conversation's page goes as the reader first draws it (`Mail::opening`): a
/// message's top at the reader's focus line (`thread::FOCUS_AT`), or a scroll offset.
#[derive(Clone, Debug, PartialEq)]
pub enum Opening {
    Message(String),
    At(f32),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    Save,
    /// The themes folder in the Finder (themes.rs).
    ThemesFolder,
    /// A new theme file from the starter, then picked (themes.rs).
    NewTheme,
    /// The store repair's notice was read (or there was nothing to say): DismissRepair.
    DismissRepair,
    /// Older mail on a metered or Low Data Mode path anyway, this session, or not.
    DownloadAnyway(bool),
    /// The account about to be removed isn't.
    KeepAccount,
    /// A label change for the engine (create, rename, delete, its impact, undo).
    Label(LabelAct),
    /// The frame's own state changed (the sidebar shown or hidden): keep it with the panes.
    SavePanes,
    WakeAt(f64),
    /// Scroll the list row with this key into view (a result's, while searching).
    Reveal(String),
    /// The search field's words selected: typing starts another search.
    SelectFind,
    /// Scroll the drawer's row into view.
    RevealNav(usize),
    /// Scroll the tabs row so the tab with this key shows whole.
    RevealTab(String),
    /// A fresh search's results start at their top.
    FindTop,
    /// Scroll the reader to this message.
    RevealMessage(String),
    /// Put this text on the clipboard.
    Copy(String),
    /// Give the keys to this message in the reader: its heading, or its row when folded.
    FocusMessage(String),
    /// Give the keys to the reader's element with this key once it shows.
    FocusKey(String),
    /// Scroll the reader so this element (a find match) sits this far below its top.
    RevealKey(String, f32),
    /// Scroll the reader to where the person was reading it.
    ScrollReader(f32),
    /// Print the open conversation: a page for the system's browser and its print dialog.
    Print,
    /// A new message to the Crypt team, prefilled (native::feedback).
    SendFeedback,
    /// A new GitHub issue, prefilled, in the browser (native::report_issue).
    ReportIssue,
    /// Make match `.1` in formatted message `.0` the current one and bring it into view.
    RevealMatch(String, usize),
    /// Ask before unsubscribing from message `.0`'s list, saying how it will be done.
    ConfirmUnsubscribe(String, UnsubWay),
    /// Open an address in the browser (a list's unsubscribe page).
    OpenUrl(String),
    /// Open a message's link as a click on it does (the reader's foot asks first when its words
    /// name another address).
    OpenMessageLink(String),
    /// An unsubscribe message went to the engine's sending: the composer follows it (its
    /// notice, Undo).
    FollowOutgoing(i64),
    /// Hand this fetched attachment to the system's app for it (a copy under its own name).
    OpenFile { path: std::path::PathBuf, name: String, detected: Option<String> },
    /// Quick Look over a message's files that are on this computer, in their order (each its
    /// path, its own name and type), starting at `at`; `part` is the one pressed, for its
    /// row's rectangle.
    QuickLook { files: Vec<(std::path::PathBuf, String, Option<String>)>, at: usize, part: String },
    /// N or P moved to another message while Quick Look is up: it shows this message's files
    /// instead (as the Finder's panel follows the selection), only if it's up.
    QuickLookFollow { files: Vec<(std::path::PathBuf, String, Option<String>)>, at: usize, part: String },
    /// Quick Look closes if it's up: the keys went to a message with no files here, or another
    /// conversation.
    QuickLookClose,
    /// Ask where to save this attachment (a Save dialog), then `Event::SaveFileTo`.
    SaveDialog { message: String, part: String, name: String },
    /// Keep this message where it shows while messages arrive above it.
    KeepMessage(String),
    /// A conversation landed with sender HTML to show at once: prepare it before the frame.
    HtmlLanded,
    /// Open this message's HTML, made safe, in the browser.
    /// "Open in browser" for this message (its id): the app exports it (`Html::export`).
    OpenHtml(String),
    /// Ask the Google account for permission to change its mail.
    AllowChanges(String),
    Compose(ComposeAct),
    /// A stored draft, from the Drafts list.
    Draft(DraftAct),
    Focus(FocusTarget),
    ClearReply,
    ClearQuery,
    /// The command menu's search line holds these words.
    SetQuery(String),
    /// The list's search field holds these words.
    SetFind(String),
    /// Ask every account for new mail now.
    CheckMail,
    /// The open draft's Cc and Bcc shown, the keys in Cc.
    ShowCc,
    /// A pane's width changed by keys or the command menu.
    /// Open a saved draft, by local draft ID or by provider entry ID on its account.
    ContinueDraft { account: String, entry: String, conversation: Option<String>, local: bool },
    /// A mute or a block for the engine (mail/quiet.rs).
    Quiet(quiet::QuietAct),
    /// A contributed command (contributed.rs) on these conversations: the app runs it.
    Contributed(String, Vec<Key>),
    /// The new message just opened takes this original as an attached file (native/forward_attachment.rs).
    ForwardAttachment(crate::native::forward_attachment::Target),
}

/// What to do with a stored draft (from the Drafts list).
#[derive(Clone, Debug, PartialEq)]
pub enum DraftAct {
    Discard(String),
    UndoDiscard,
}

pub type Effects = Vec<Effect>;

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Move(i32),
    Activate(Item),
    OpenCursor,
    Back,
    Archive,
    /// A menu's choice, for the conversation the menu was opened on.
    Bound(Key, Box<Event>),
    /// A key that does nothing where the cursor's conversation is (Trash, Spam): said.
    HeldHere,
    /// A conversation in the right column: Back goes to the row it was opened from.
    ActivateBeside(Key),
    ArchiveItem(Item),
    Delete,
    ToggleStar,
    ToggleRead,
    Undo,
    DismissNotice,
    /// The pointer came onto the notice (true) or left it: its time stands still meanwhile.
    NoticeHover(bool),
    /// The keys came to the notice's button (true) or left it: its time stands still meanwhile.
    NoticeFocus(bool),
    Tick,
    SetPreset(PresetId),
    SetDensity(Density),
    SetReader(ReaderPosition),
    SetNavigator(bool),
    SetAppearance(Appearance),
    /// A theme (a built-in or a person's file), and the accent it comes with.
    SetTheme(ThemeId),
    /// Settings › Appearance: the themes folder in the Finder.
    ThemesFolder,
    /// Settings › Appearance: a new theme file extending Slate, picked.
    NewTheme,
    SetAccent(Accent),
    SetTextSize(TextSize),
    SetSpellcheck(bool),
    /// Settings › Inbox: the morning brief's line over the inbox, on or off (off by default).
    SetMorningBrief(bool),
    /// Settings › Inbox › Conversations: turns or classic.
    SetReaderStyle(inbox_core::settings::ReaderStyle),
    /// Settings › Appearance › Opening a conversation: instant or crossfade.
    SetOpenMotion(inbox_core::settings::OpenMotion),
    /// Settings › Pictures: from Contacts (macOS asks once), from Gravatar.
    SetContactPictures(bool),
    SetGravatar(bool),
    /// Turns: a message as it came, or back to its turn (O, "Show original").
    TurnOriginal(String),
    /// Turns: a long turn whole ("Show more").
    TurnMore(String),
    /// Load remote images in formatted mail automatically (trackers, Spam and suspicious mail
    /// stay blocked).
    SetAutoImages(bool),
    SetSignature(String, inbox_core::Signature),
    /// Pictures from this sender show without asking (true), or ask again (false).
    TrustSender(String, bool),
    /// Settings › OpenCode: the address and password rows shown, for a server that isn't this
    /// Mac's.
    OpenCodeRemote,
    /// Connect, and sort new mail with one of its models: this Mac's own server, or the address
    /// and password typed there.
    OpenCodeConnect,
    /// Stop sorting new mail with OpenCode, and drop the verdicts kept.
    OpenCodeDisconnect,
    /// Sort new mail with this model, one the server offered.
    OpenCodeModel { provider: String, id: String },
    ResetAppearance,
    ResetPreset,
    SetTab(&'static str),
    StepTab(i32),
    /// Tab is held down: the tabs step on, and the list waits for the key to stop (TAB_HOLD).
    HoldTabs,
    /// A label pinned to the tabs, or no longer.
    TogglePin(String),
    SetAll(bool),
    SetScope(MailScope),
    ToggleCommands,
    OpenSettings,
    /// Settings, at one section (its heading's key).
    OpenSettingsAt(&'static str),
    /// Check for new mail (⌘⇧N): every account, now.
    CheckMail,
    /// "Add Cc and Bcc" for the message being written.
    ShowCc,
    /// A pane's width by keys or the command menu (3N5).
    /// A draft of the app's own, now in the composer's outbox, opened where it belongs (a reply
    /// in its conversation, a new message in the pane).
    OpenOwnDraft { id: String, account: String, conversation: Option<String> },
    /// The exact saved provider entry represented by a card in this reader.
    ContinueDraftCard { thread: Key, entry: String },
    CloseOverlay,
    CommandQuery(String),
    CommandMove(i32),
    CommandRun,
    CommandPick(usize),
    OpenReply,
    CloseReply,
    ToggleMessage(String),
    ToggleQuoted(String),
    /// The keyboard focus is inside message `.0` (a file row, a link in it).
    KeysIn(String),
    /// "Show all N lines" under a message's long run of code: it shows whole.
    ShowCode(String),
    /// "Show original" on a message that couldn't be shown: its text as it came, nothing of the
    /// reader's done to it.
    ShowOriginal(String),
    /// Round 19: answer message id's invitation (Accepted, Tentative, Declined). Until the
    /// engine's RespondInvitation lands this only records the answer (a stub: nothing is sent,
    /// and only a debug build's sample facts offer it).
    AnswerInvitation(String, invite::Partstat),
    /// The keys' answer (Y, M, D): to the open conversation's newest invitation that can be
    /// answered.
    AnswerInvitationAt(invite::Partstat),
    /// Offer the answers again after one was given.
    ChangeInvitationAnswer(String),
    /// Show or fold an invitation's own page (its HTML or text) under the block.
    ToggleInvitationOriginal(String),
    /// The question before opening an attached web page: Open (this file from now on) or Cancel.
    FileAskOpen,
    FileAskCancel,
    FocusReader,
    FocusList,
    Point(Item),
    ToggleSwitcher,
    /// G: the next letter says where to go.
    GoNext,
    Go(char),
    /// Back into the inbox ("not done").
    Unarchive,
    Spam(bool),
    /// Out of the inbox until then (the engine's Snooze).
    Remind(i64),
    /// Send the reply, then archive its conversation.
    SendAndDone,
    SwitcherMove(i32),
    SwitcherRun,
    SwitcherPick(usize),
    ToggleStack(&'static str),
    ToggleStarOf(Key),
    ToggleReadOf(Key),
    /// Fetch a message's text again after it failed.
    Retry(Key, String),
    /// Show the reader's current HTML message as plain text, or formatted again.
    TogglePlain,
    /// Open the reader's current HTML message in the browser.
    OpenInBrowser,
    /// Load this message's remote images.
    ShowImages(String),
    /// Start allowing a read-only Google account to change its mail.
    AllowChanges(String),
    /// Reply, reply all, forward (the open conversation or the cursor's) or a new message.
    Compose(crate::compose::Mode),
    SendMessage,
    DiscardDraft,
    CheckAgain(u64),
    SendAgain(u64),
    OpenDraft(String),
    /// A message waiting to send: try it now (the account checked, the message driven).
    TrySend(u64),
    /// Add or remove a Gmail label on the cursor's conversation.
    Label { collection: String, apply: bool },
    /// Move the cursor's conversation to an IMAP folder.
    MoveTo(String),
    /// Open the add account form.
    AddAccount,
    /// Move the reader's message cursor to the next (1) or previous (-1) message.
    MessageStep(i32),
    /// Unfold or fold the message under the cursor.
    ToggleAt,
    /// Show or hide the details of the message under the cursor (else the newest).
    DetailsAt,
    /// Show or hide the quoted text of the message under the cursor (else the newest).
    QuoteAt,
    /// Copy the address of the sender of the message under the cursor (else the newest).
    CopySender,
    /// ⌘F: find in the open conversation when the reader has the keys, else search.
    FindHere,
    /// What's typed in the conversation's find field.
    ThreadFindQuery(String),
    /// Quick Look for a message's file (message, part): Space on its row, a press on its preview.
    QuickLook(String, String),
    /// Print the conversation with every message whole, folded ones too.
    PrintAll,
    /// Cancel on a print still gathering its messages: nothing prints.
    PrintCancel,
    /// The next (1) or previous (-1) match.
    ThreadFindStep(i32),
    ThreadFindClose,
    /// The first message new to the person, and the newest.
    FirstNew,
    Newest,
    /// Copy this message's sender's address.
    CopySenderOf(String),
    /// Read a long conversation's earlier messages too.
    EarlierMessages,
    /// Open a conversation at its newest message (a notification's click).
    ActivateNewest(Key),
    /// Print the open conversation (File > Print…).
    Print,
    /// Unsubscribe from the list a message came from (asked to confirm first, in the view).
    Unsubscribe(String),
    /// Open the whole text of a message the reader shows only the start of (`text_cut`).
    OpenWholeText(String),
    /// Unsubscribe now: the confirmation's yes.
    UnsubscribeNow(String),
    /// Always show (true) or stop always showing (false) images from message `.0`'s sender.
    AllowImages(String, bool),
    /// Open a message's attachment (message, part): fetch it first when it isn't here.
    OpenFile(String, String),
    /// Ask where to save a message's attachment.
    SaveFile(String, String),
    /// Save a message's attachment here.
    SaveFileTo(String, String, std::path::PathBuf),
    /// Stop fetching a message's attachment.
    CancelFile(String, String),
    /// Show every one of a message's many files, or only the first few again.
    AllFiles(String),
    /// Open the command menu with these words already typed ("Label as ", "Move to ").
    CommandsWith(String),
    /// Backspace in an empty command field with a verb before it ("Label as"): the verb goes,
    /// as one, back to the whole menu.
    CommandVerbOff,
    /// Bundles in the default layout's inbox, on or off.
    SetBundles(bool),
    /// Search in the list pane: open it, what's typed, this mailbox or everywhere, a recent
    /// search picked, and back to where the person was.
    FindOpen,
    FindQuery(String),
    FindScope(bool),
    FindRecent(String),
    FindClose,
    /// The Drafts list's row at this index: open it where it belongs, or delete it.
    OpenDraftRow(usize),
    /// X: the cursor's conversation picked, or let go.
    TogglePick,
    /// Cmd-click: a row picked or let go.
    TogglePickOf(Key),
    /// Shift-J/K: the cursor moves and the picks run to it.
    ExtendPick(i32),
    /// Shift-click: the picks run to this row.
    PickTo(Key),
    /// Cmd-A: every conversation in view.
    PickAll,
    /// "Select all 3,214 in Inbox".
    PickEverything,
    /// Go to the newest conversation before `before_ms` (the start of the month after the one
    /// asked for): "Go to date…" in the command menu.
    GoToDate { before_ms: i64, label: String },
    /// Rows dragged past the threshold, the pointer at `at` (window points), over sidebar entry
    /// `over` (its index in switcher_entries) or none.
    DragRows { key: Key, at: [f32; 2], over: Option<usize> },
    /// The drag ended: dropped where it was (unless `cancelled`: Escape, or the pointer lost).
    DropRows { cancelled: bool },
    /// A row was pressed (the start of a click or a drag).
    RowPress,
    /// OK on what a store repair couldn't keep.
    DismissRepair,
    DownloadAnyway(bool),
    /// New label…: the command menu asks for its name, in this account.
    LabelNew(String),
    /// New Label… from where the person is (the Mac menu): the account in view, or the one
    /// Gmail account; with several (a place that spans them), the command menu asks which.
    LabelNewHere,
    /// Rename…: the command menu asks for the new name of this label.
    LabelRenameAsk { account: String, label: String, name: String },
    /// Delete…: what it would do, then the question.
    LabelDeleteAsk { account: String, label: String, name: String },
    LabelCreate { account: String, name: String },
    LabelRename { account: String, label: String, name: String, from: String },
    /// "Delete label" in the question.
    LabelDeleteConfirm,
    /// The engine's LabelImpact, for the question.
    LabelImpactIs { label: String, impact: (usize, usize, usize) },
    /// A label change made: its notice, with Undo (none for an undo), what saying it was taken
    /// back would be, and a label made (account, id).
    LabelDone { text: String, undo: Option<i64>, undone: String, made: Option<(String, String)> },
    /// A label change refused: why.
    LabelFailed(String),
    /// An action on one conversation alone while others are picked (a right-click on a row
    /// that isn't picked): the picks and the cursor stay as they were.
    Alone(Key, Box<Event>),
    /// Mark every conversation in a mailbox read (the sidebar's Mark All as Read).
    MarkAllRead(MailScope),
    /// Every conversation of the inbox's split on screen.
    MarkSplitRead,
    /// Open or close a label's nested labels in the sidebar (by its mailbox id).
    ToggleLabel(String),
    /// Show every label in the sidebar, or only those in use.
    ToggleAllLabels,
    /// Escape, or "Clear": nothing picked.
    ClearPicks,
    /// A conversation by its account and ID, read (a server draft that couldn't be continued).
    OpenConversation { account: String, conversation: String },
    DeleteDraftRow(usize),
    /// Take back a message in its hold (from Sent's Sending strip).
    UndoSend(u64),
    /// Send later (round 15): the open message at this time; a scheduled one now, or not at all.
    SendLater(i64),
    SendNow(u64),
    Unschedule(u64),
    /// A Scheduled row pressed: its message opened.
    OpenScheduled(usize),
    /// The pointer moved onto a row, at this point in the window: the row takes the cursor, as a
    /// key's move would. Only a new point counts, so a row sliding under a still pointer doesn't.
    Hover(Item, [f32; 2]),
    /// The pointer left the list: the row it put the cursor on shows no fill (the keys' cursor
    /// stays as it is).
    Unhover,
    /// Shift-Z: do again what Z took back.
    Redo,
    /// The person is at the list's top: nothing new waits above.
    SeenTop,
    /// Search for these words (the command menu's "Search for …").
    FindWith(String),
    /// Search's next page, as the person nears the end of the results.
    FindMore,
    /// The keys from the search field into the results (Down, Tab), or back (Up from the
    /// first result, "/").
    FindToResults,
    /// Escape with search's suggestions open: they close, the words stay.
    FindHush,
    FindToField,
    /// The results again, after mail changed under them.
    FindRefresh,
    /// A filter chip: its filter in or out of the words.
    FindToggle(String),
    /// A suggestion for the token being typed: move the highlight, or take one.
    FindSuggest(i32),
    FindPick(usize),
    /// The highlight among the entities over the results (Down and Up in the field): by this
    /// much; off the last one the keys go to the results, off the first back to none.
    FindEntityStep(i32),
    /// The entity at this index chosen (Enter or Tab on it, or a click): the search scoped to it.
    FindEntity(usize),
    // The reader's own (ui/reader-craft).
    /// Show or hide a message's sender, recipients and exact date in full.
    ToggleDetails(String),
    /// Show every message of a long run of folded ones (named by the run's first message).
    ShowRun(String),
    /// Reply, reply all or forward this message rather than the newest.
    ReplyTo(String, crate::compose::Mode),
    /// Show this HTML message as plain text, or formatted again.
    TogglePlainOf(String),
    /// Open this message's HTML in the browser.
    OpenInBrowserOf(String),
    /// "Remind me if no reply" at this time: the message being written, else the cursor's
    /// conversation (ComposeAct::FollowUp; the mail model keeps what the engine answers).
    FollowUp(i64),
    /// Not anymore (the same).
    Unfollow,
    /// Mute the cursor's conversation, or Unmute it (mail/quiet.rs).
    Mute(bool),
    /// Block the cursor's conversation's sender, or Unblock them.
    Block(bool),
    /// Settings' Unblock, by address.
    Unblock(String),
    /// Knowing the mail (know.rs): a question asked in the command menu.
    Know(know::KnowEvent),
    /// Draft with OpenCode (write.rs): ⌘J, and the change line's own keys.
    Write(crate::write::Act),
    /// Reply with the open conversation's nth reply chip (chips.rs): 1, 2, 3 or a press.
    Chip(usize),
    /// A snippet put in the message, or Settings › Snippets changed (parts/snippets.rs).
    Snippet(crate::parts::snippets::Act),
    /// Autopilot rules: Settings › Rules and the rule sheet (mail/rules.rs).
    Rule(rules::Act),
    /// One of the person's own splits (mail/splits.rs).
    Split(splits::Act),
    /// A smart card's button, a row's Copy code, the command menu's (mail/smart.rs).
    Glance(smart::Act),
    /// A message's link copied or opened from its menu or the command menu (mail/links.rs).
    Link(links::Act),
    /// A contributed command (contributed.rs) by its id, on the picks, else the conversation in
    /// question.
    Contributed(String),
    /// The attachment browser (browse.rs).
    Files(browse::Act),
    /// The keyboard shortcuts sheet (?), opened or closed.
    ToggleShortcuts,
    /// A message to the Crypt team with the build, the system and the log's summary
    /// (Help › Send Feedback…, ⌘K).
    SendFeedback,
    /// A new GitHub issue with the same facts, in the browser (Help, ⌘K, Settings, a message
    /// that couldn't be shown).
    ReportIssue,
    /// A new message with the original attached, as Save Original… would save it.
    ForwardAttachment,
    /// Open the list's unsubscribe page in the browser rather than have OpenCode finish it.
    UnsubscribePage(String),
    /// Cleanup's own (`clean`).
    Clean(clean::Act),
    /// The screener's own (`screen`).
    Screen(screen::Act),
    /// Superhuman's filters (⇧U, ⇧S): search's own filter ("is:unread") on the place in view.
    Filter(&'static str),
    /// ⇧O: every message of the open conversation shown, or all but the newest folded.
    ToggleAll,
    /// ⌘O from the command menu: the message's one file opened, or the keys on its first row.
    OpenFiles,
}

/// What the reader's attachment events need of a file.
struct FileFacts {
    name: String,
    mime: String,
    downloadable: bool,
}

/// How often an action the engine called stale goes again before it's given up.
const STALE_TRIES: u8 = 4;
/// How often a bulk action's parts still on their way to another account's server are looked
/// at again (besides whenever the account changes).
const PARTS_AGAIN_SECS: f64 = 2.0;

/// A request for the engine, in the terms the app asked it.
#[derive(Clone, Debug)]
pub enum Req {
    Directory,
    View { round: u64, query: ViewQuery },
    Reader { key: Key, after: Option<String> },
    /// A long conversation from its end: the newest 50 (ReaderTail).
    Tail { key: Key },
    /// The 200 messages before `before` (ReaderEarlier), put above what's shown; or, `refresh`,
    /// read again in place (messages downloaded since they came).
    Earlier { key: Key, before: String, refresh: bool },
    /// Find in the whole conversation (FindInConversation).
    FindIn { key: Key, text: String },
    Open { key: Key, query: ViewQuery, revision: u64 },
    Hydrate { key: Key, message: String },
    Body { key: Key, message: String },
    /// The latest conversations with a person (the right column): from them, or to them.
    Person { address: String, to: bool },
    Act { id: u64, target: Target, query: ViewQuery, revision: u64, edit: Edit, mail: Option<(String, MailAction)>, until: Option<i64> },
    Undo { op: i64, mail: bool },
    /// "Go to date…": the list read from a day (ViewQuery.after "date:…"), where it lands.
    Probe { round: u64, at: usize, query: ViewQuery },
    /// Conversations per month in the mailbox in view, for the date bubble (MonthCounts).
    Months { scope: String, revision: u64 },
    /// What changed in the mailbox in view since the list's revision (ListChanges), asked
    /// before reloading for a change.
    Changes { round: u64, scope: String, since: u64 },
    /// Every conversation in a mailbox, less `except`, as one action (SubmitMailAll).
    /// One engine action: on a whole mailbox less `except` (SubmitMailAll), or on exactly
    /// `keys` (SubmitMailKeys).
    ActAll { id: u64, scope: String, revision: u64, action: MailAction, except: Vec<Key>, keys: Option<Vec<Key>> },
    /// How an account's change fared on its server.
    Receipt { op: i64 },
    /// How a finished action went, over all its accounts (MailSummary), or by account
    /// (BulkParts).
    Summary { op: i64, parts: bool },
    /// A page of mail search: the words, the scope ("@live" for everywhere), where it starts.
    SearchMail { text: String, scope: String, after: Option<String> },
    /// The person closed the conversation: the engine stops fetching it ahead.
    CloseReader,
    /// The scope on screen for an account, which the engine fetches ahead from.
    VisibleScope { account: String, scope: String },
    /// An IMAP account's conversations on screen and the next screenful: the engine reads their
    /// list previews first (on an expensive or constrained network, only theirs).
    RowsInView { account: String, conversations: Vec<String> },
    /// The Drafts list: one account's, or every account's.
    DraftRows { account: Option<String> },
    /// First page of a sibling inbox split warmed passively so tab switches swap in 0 ms.
    WarmSplit { scope: MailScope, tab: &'static str, query: ViewQuery },
    /// A conversation's page read ahead of the cursor (no side effects: a local read).
    Ahead { key: Key },
    /// The HTML body of a message in a page read ahead.
    AheadBody { key: Key, message: String },
    /// An attachment's bytes, to open or save (`files`).
    Attachment(files::Ask),
    /// Stop fetching an attachment, by the engine's request ID.
    CancelAttachment(u64),
    Unsubscribe { key: Key, message: String, how: inbox_api::UnsubscribeHow },
    /// Round 19: the invitations message carries (the engine reads its original bytes).
    Invitation { key: Key, message: String },
    /// Round 19: answer one (an iMIP REPLY through the normal send: held, with Undo).
    RespondInvitation { key: Key, message: String, uid: String, answer: invite::Partstat },
    AllowImages { sender: String, account: Option<String> },
    ForbidImages { sender: String },
    SetAutoImages(bool),
    /// Knowing the mail (know.rs): a question asked of it.
    Know(inbox_api::know::Know),
    /// How many conversations in a scope match one of the person's splits and are unread.
    SplitCount { id: String, scope: String, text: String },
    /// A page of every file in some mail, or the right column's count (browse.rs).
    Files(browse::Ask),
    /// Cleanup's groups (`clean`).
    SenderGroups,
    /// Cleanup's keep, and taking it back; the screener's yes and no.
    SenderChoice { account: String, sender: String, choice: Option<inbox_api::SenderChoiceKind> },
    /// The screener: how it stands, and on or off (`screen`).
    ScreenedSenders,
    Screener { on: bool },
    /// The inboxes' newest conversations, every split: where fresh sign-ins are looked for
    /// (signin.rs).
    SignIns,
}

/// What the engine told the app about its mail.
pub struct Changed {
    pub revision: u64,
    pub accounts: Vec<String>,
    pub threads: Vec<Key>,
    pub directory: bool,
    pub list: bool,
    pub reader: bool,
    pub whole_account: bool,
}

/// A message's HTML as the engine hands it over (UTF-8), with the pictures it carries itself
/// (by Content-ID), which show even while remote images are hidden.
#[derive(Debug)]
pub struct Body {
    /// What the reader lays out: the sender's HTML, its quoted history cut off where its mail
    /// program marked it and the message's text agrees (`quote::trim_html`).
    pub html: Vec<u8>,
    pub inline: Arc<Vec<inbox_html::InlinePart>>,
    /// The whole HTML when `html` was cut, for Open in browser.
    pub full: Option<Vec<u8>>,
    /// `html` with its long runs of code folded (`machine::fold_html`), and the address of its
    /// "Show all N lines" link: computed lazily on the HTML worker only for machine mail.
    folded: std::sync::OnceLock<Option<(Vec<u8>, String)>>,
}

impl Body {
    /// Wraps raw HTML and inline parts without quote trimming (used by offline batch checks).
    pub(crate) fn raw(html: Vec<u8>, inline: Arc<Vec<inbox_html::InlinePart>>) -> Body {
        Body { html, inline, full: None, folded: std::sync::OnceLock::new() }
    }
    /// Cuts the quoted history from a reply's HTML where `text`, the same message's text, has it.
    pub(crate) fn read(html: Vec<u8>, inline: Arc<Vec<inbox_html::InlinePart>>, text: Option<&str>) -> Body {
        // The reader's own work on it (strikes, the quote cut) can fail on a hostile
        // message without taking anything else down: it shows as sent, uncut (shield).
        let worked = shield::once("prepare", &html, || {
            shield::inject_bytes("prepare", &html);
            // A strike that never closes is the sender's text ("<s>" in a help dump), not markup.
            let fixed = match quote::literal_strikes(&html, text) {
                std::borrow::Cow::Owned(fixed) => Some(fixed),
                std::borrow::Cow::Borrowed(_) => None,
            };
            let cut = quote::trim_html(fixed.as_deref().unwrap_or(&html), text.map(quote::split).as_ref());
            (fixed, cut)
        });
        let (fixed, cut) = worked.unwrap_or((None, None));
        let html = fixed.unwrap_or(html);
        let (shown, full) = match cut {
            Some(cut) => (cut, Some(html)),
            None => (html, None),
        };
        Body { html: shown, inline, full, folded: std::sync::OnceLock::new() }
    }
    /// The HTML with its long code folded, where it has any (computed lazily, off the UI thread).
    pub fn folded(&self) -> &[u8] {
        self.folded
            .get_or_init(|| shield::once("prepare-fold", &self.html, || crate::mail::machine::fold_html(&self.html)).flatten())
            .as_ref()
            .map_or(&self.html, |(h, _)| h)
    }
    /// The "Show all N lines" link href if long code was folded for this message.
    pub fn folded_href(&self) -> Option<&str> {
        self.folded.get().and_then(|o| o.as_ref()).map(|(_, h)| h.as_str())
    }
    /// The HTML as the sender sent it.
    pub fn whole(&self) -> &[u8] {
        self.full.as_deref().unwrap_or(&self.html)
    }
    pub fn trimmed(&self) -> bool {
        self.full.is_some()
    }
}

/// A subject that answers or passes on another message: "Re:", "AW:", "SV:", "Fwd:", "WG:",
/// "TR:", "RV:", "回复:" and the like at its start.
fn reply_like(subject: &str) -> bool {
    let s = subject.trim_start().trim_start_matches('[');
    let Some((head, _)) = s.split_once([':', '：']) else { return false };
    let w = head.trim().to_lowercase();
    let w = w.split(['[', '(']).next().unwrap_or("").trim();
    ["re", "aw", "sv", "vs", "antw", "odp", "ris", "rif", "r", "res", "ynt", "atb", "fw", "fwd", "wg", "tr", "rv", "enc", "doorst", "vb", "vl", "pd", "回复", "答复", "转发", "返信", "転送"].contains(&w)
}

/// A conversation's key as one string: the list's row key and the reveal target.
pub fn key_str(k: &Key) -> String {
    format!("{}:{}", k.account, k.id).replace('/', "%2F")
}

pub fn row_item(r: &Row) -> Option<Item> {
    match r {
        Row::Thread(s) | Row::Member { row: s, .. } => Some(Item::Thread(s.key.clone())),
        Row::Stack(s) => Some(Item::Stack(s.id)),
        Row::More { section, .. } => Some(Item::More(section)),
        Row::Heading { .. } => None,
    }
}

pub fn row_key(r: &Row) -> String {
    match r {
        Row::Thread(s) | Row::Member { row: s, .. } => key_str(&s.key),
        other => other.key(),
    }
}

pub fn item_key(item: &Item) -> String {
    match item {
        Item::Thread(k) => key_str(k),
        Item::Stack(id) => format!("stack:{id}"),
        Item::More(id) => format!("more:{id}"),
    }
}

/// One page or more of the list the engine projected, with every row it hasn't sent yet held
/// as None so the list knows its whole length.
#[derive(Clone, Debug, Default)]
pub struct List {
    pub revision: u64,
    pub epoch: u64,
    pub title: String,
    pub count: Count,
    /// How many rows the place has (headings included), as this list has them: the engine's
    /// count less what the person took out here. The virtual list is this long, so the scroll
    /// bar is honest about the whole mailbox.
    total: usize,
    /// The rows held: `held[0]` is row `lo`. Only rows around the view and its read-ahead are
    /// held; the rest are gaps the view shows as placeholders until they're asked for (scale:
    /// nothing here grows with the mailbox).
    lo: usize,
    held: Vec<Row>,
    /// The engine's cursor for the page after the held rows, when it gave one.
    pub next: Option<String>,
    pub tabs: Vec<Tab>,
    pub active_tab: Option<&'static str>,
    pub sections: Vec<Section>,
    /// Bumped whenever rows or their keys change, for the virtual list's version.
    pub version: u64,
    index: HashMap<Key, usize>,
    /// A bulk action under way: the conversations it takes out, removed together at its end
    /// (one pass, not one per row).
    batch: Option<std::collections::HashSet<Key>>,
    /// How many rows the engine's list has: what a page is checked against.
    engine_rows: usize,
    /// Rows the person took out here that the engine's list still has (all inside the held
    /// rows): a row after the held ones is this many further on in the engine's list.
    removed: std::collections::HashSet<Key>,
    /// What those and the rows read here change in the engine's counts, until it counts them:
    /// (conversations gone, fewer unread); below zero for rows Undo put back first.
    gone: (isize, isize),
    /// Each held row's place among the conversations (1-based; 0 for a heading), for "3 of
    /// 401" (appearance 67), from `base` (the conversations before `lo`, when known).
    ordinals: Vec<u32>,
    base: Option<u32>,
    /// The held rows' keys in the virtual list; gaps borrow "pending:N" from a shared table.
    vkeys: Vec<String>,
    /// One past the last row whose key has been published via `version` to the virtual list.
    published_end: usize,
    /// Whether two held slots ever shared a conversation key (forces full `reindex` on `evict`).
    has_dups: bool,
    /// Headings whose first row the person took out here, by the row now under each: the key the
    /// heading keeps over it, and its words (row -> (key, label)). A heading named by its first
    /// row (or by its newest day, which the engine moves when that row goes) would otherwise come
    /// back as a new row below the one leaving and slide up after it (acceptance W4).
    kept_headings: HashMap<String, (String, String)>,
    /// Headings (by key) that keep the air above them though they've come to the top: the person
    /// took out every row of the heading that was first, so the engine's list drops it, and the
    /// one after it stays where it is rather than rising before the leaving row's room closes.
    aired: std::collections::HashSet<String>,
    /// Rows the person took out here: where they were (the row that was after each, and its
    /// place) and what they were. Undo puts one back at once, before the engine's list has it
    /// (acceptance S3).
    taken: HashMap<Key, Taken>,
}

/// A bulk action's changes still unanswered: what it said, how many conversations, the changes
/// waiting (each with its conversation), the conversations that failed, the last reason, and
/// the act its Undo was made for (each bulk action keeps its own, two in a row included).
type BulkRun = (String, usize, Vec<(u64, Key)>, Vec<Key>, Option<Fault>, u64);

thread_local! {
    /// "pending:N" for every N a list has had a gap at, made once and shared (the virtual list
    /// asks every row's key when its version changes).
    static PENDING: std::cell::RefCell<Vec<&'static str>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A gap's key in the virtual list.
pub fn pending_key(i: usize) -> &'static str {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        while p.len() <= i {
            let n = p.len();
            p.push(Box::leak(format!("pending:{n}").into_boxed_str()));
        }
        p[i]
    })
}

/// What a bare heading's key ends with (List::reindex).
const BARE: &str = "~bare";

/// A row the person took out of the list, for Undo to put back (List::put_back); and the day's
/// heading over it when it was the last row under it, which went with it (acceptance N5).
/// `before` is the row that was after it, past any heading (a heading's key moves with the
/// engine's lists), and `across` whether a heading was between them.
#[derive(Clone, Debug)]
struct Taken {
    at: usize,
    before: Option<String>,
    across: bool,
    row: Row,
    heading: Option<Row>,
}

/// The first row from held row `j` on that isn't a heading, and whether a heading came first.
fn row_after(held: &[Row], j: usize) -> (Option<String>, bool) {
    let n = held.iter().skip(j).take_while(|r| matches!(r, Row::Heading { .. })).count();
    (held.get(j + n).map(row_key), n > 0)
}

/// A held row's key in the virtual list. A day's heading is named with the conversation under
/// it, so when new mail lands under "Today" the heading counts as a new row and the list holds
/// on to a conversation in view instead (3R6); after the person takes its first row out, it
/// keeps the name it had (`kept`), so it stays where it is as the row leaves.
fn vkey(held: &[Row], at: usize, kept: &HashMap<String, (String, String)>) -> String {
    match &held[at] {
        r @ Row::Heading { label, .. } => match held.get(at + 1).map(row_key) {
            Some(next) => match kept.get(&next) {
                Some((key, was)) if was == label => key.clone(),
                _ => format!("{}>{next}", row_key(r)),
            },
            None => row_key(r),
        },
        r => row_key(r),
    }
}

impl List {
    fn from_page(p: ListPage) -> List {
        Self::from_page_at(p, 0)
    }

    /// A list whose first held rows are this page, at row `start`.
    fn from_page_at(p: ListPage, start: usize) -> List {
        let total = p.rows_total;
        let mut l = List {
            revision: p.revision,
            epoch: p.epoch,
            title: p.title,
            count: p.count,
            total,
            lo: start.min(total),
            held: p.rows,
            next: p.next,
            tabs: p.tabs,
            active_tab: p.active_tab,
            sections: p.sections,
            version: 0,
            index: HashMap::new(),
            batch: None,
            engine_rows: total,
            removed: std::collections::HashSet::new(),
            gone: (0, 0),
            ordinals: Vec::new(),
            base: Some(p.first_conversation as u32),
            vkeys: Vec::new(),
            published_end: 0,
            has_dups: false,
            kept_headings: HashMap::new(),
            aired: Default::default(),
            taken: HashMap::new(),
        };
        l.held.truncate(total - l.lo);
        l.reindex();
        l
    }

    /// Rows came or went below the ones held (the engine's change feed): the place is that much
    /// longer or shorter, as the engine counts it too.
    fn grow(&mut self, by: isize) {
        self.total = self.total.saturating_add_signed(by).max(self.end());
        self.engine_rows = self.engine_rows.saturating_add_signed(by);
        self.count.total = self.count.total.saturating_add_signed(by);
    }

    /// The rows the place has, headings included.
    pub fn total(&self) -> usize {
        self.total
    }

    pub fn is_empty(&self) -> bool {
        // Day headings left by rows taken out here aren't mail.
        self.total == 0 || (self.lo == 0 && self.end() == self.total && self.held.iter().all(|r| matches!(r, Row::Heading { .. })))
    }

    /// A day's heading whose rows were all taken out here: it goes with them, ahead of the
    /// engine's next list.
    pub fn bare_heading(&self, i: usize) -> bool {
        let heading = |i: usize| matches!(self.row(i), Some(Row::Heading { .. }));
        heading(i) && !self.removed.is_empty() && (heading(i + 1) || i + 1 == self.total)
    }

    /// A count of the engine's for the mail on screen, less what was done here since.
    fn less(&self, c: &Count) -> Count {
        let total = c.total.saturating_add_signed(-self.gone.0);
        Count { total, unread: c.unread.saturating_add_signed(-self.gone.1).min(total) }
    }

    /// Row `i`, if it's held.
    pub fn row(&self, i: usize) -> Option<&Row> {
        i.checked_sub(self.lo).and_then(|j| self.held.get(j))
    }

    /// The first held row and one past the last.
    pub fn lo(&self) -> usize {
        self.lo
    }

    pub fn end(&self) -> usize {
        self.lo + self.held.len()
    }

    /// The held rows, in order (row `lo` first).
    pub fn held(&self) -> &[Row] {
        &self.held
    }

    /// Where row `i` (here) is in the engine's list: rows after the held ones are `removed`
    /// further on.
    fn engine_index(&self, i: usize) -> usize {
        if i >= self.end() { i + self.removed.len() } else { i }
    }

    /// The row here for the engine's row `e`.
    fn local_index(&self, e: usize) -> usize {
        let removed = self.removed.len();
        if e >= self.end() + removed { e - removed } else { e.min(self.end()) }
    }

    /// The cursor for the engine's page starting at row `i` here.
    fn cursor_at(&self, i: usize) -> String {
        format!("page:{}:{}:{}", self.revision, self.epoch, self.engine_index(i))
    }

    /// Starts collecting removals (a bulk action).
    fn begin_batch(&mut self) {
        self.batch = Some(std::collections::HashSet::new());
    }

    /// Takes out every row the batch removed, in one pass.
    fn end_batch(&mut self) {
        let Some(gone) = self.batch.take() else { return };
        if gone.is_empty() {
            return;
        }
        // Each row it takes out is kept for Undo, and a heading over the first of them keeps its
        // key, as remove() does for one (acceptance S3: a bulk Undo puts every row back at once).
        let is_gone = |r: &Row| matches!(r, Row::Thread(s) | Row::Member { row: s, .. } if gone.contains(&s.key));
        let mut out = 0;
        for j in 0..self.held.len() {
            let (Row::Thread(s) | Row::Member { row: s, .. }) = &self.held[j] else { continue };
            if !gone.contains(&s.key) {
                continue;
            }
            let mut heading = None;
            if j > 0
                && let Row::Heading { label, .. } = &self.held[j - 1]
            {
                let next = (j + 1..self.held.len()).find(|&n| !is_gone(&self.held[n]));
                if let Some(n) = next {
                    self.kept_headings.insert(row_key(&self.held[n]), (self.vkeys[j - 1].clone(), label.clone()));
                }
                if next.map_or(self.end() == self.total, |n| matches!(self.held[n], Row::Heading { .. })) {
                    heading = Some(self.held[j - 1].clone());
                    if let Some(n) = next.filter(|_| self.lo == 0 && j == 1) {
                        self.aired.insert(self.vkeys[n].clone());
                    }
                }
            }
            let (before, across) = row_after(&self.held, j + 1);
            self.taken.insert(s.key.clone(), Taken { at: self.lo + j - out, before, across, row: self.held[j].clone(), heading });
            out += 1;
        }
        let before = self.held.len();
        let mut taken = std::collections::HashSet::new();
        self.held.retain(|r| match r {
            Row::Thread(s) | Row::Member { row: s, .. } if gone.contains(&s.key) => {
                taken.insert((s.key.clone(), s.facts.unread));
                false
            }
            _ => true,
        });
        let n = before - self.held.len();
        self.total -= n;
        // Only what was held counts as taken out here (an evicted pick wasn't).
        self.gone.0 += taken.len() as isize;
        self.gone.1 += taken.iter().filter(|t| t.1).count() as isize;
        self.removed.extend(taken.into_iter().map(|t| t.0));
        self.reindex();
    }

    /// Puts a page's rows at row `start`: after the held ones, before them, over them, or, away
    /// from them, in their place (a jump: the old ones go). Returns whether it took the fast
    /// incremental append path (keys not yet published via `version`).
    fn place(&mut self, start: usize, rows: Vec<Row>, next: Option<String>) -> bool {
        let n = rows.len();
        let end = self.end();
        if start == end && self.removed.is_empty() && self.kept_headings.is_empty() {
            // Appending a page after the held rows only adds new keys and ordinals at the tail
            // (and refreshes a trailing heading's key); the caller publishes `version` in batches.
            let old_len = self.held.len();
            self.held.extend(rows);
            self.next = next;
            let room = self.total - self.lo.min(self.total);
            self.held.truncate(room);
            let mut can_buffer = true;
            if old_len > 0 && old_len < self.held.len() && matches!(self.held[old_len - 1], Row::Heading { .. }) {
                let updated = vkey(&self.held, old_len - 1, &self.kept_headings);
                if self.vkeys[old_len - 1] != updated {
                    self.vkeys[old_len - 1] = updated;
                    if self.lo + old_len - 1 < self.published_end {
                        can_buffer = false;
                    }
                }
            }
            let mut ord = self.ordinals.iter().rev().copied().find(|&x| x > 0).unwrap_or_else(|| self.base.unwrap_or(0));
            let added = self.held.len().saturating_sub(old_len);
            self.vkeys.reserve(added);
            self.ordinals.reserve(added);
            for j in old_len..self.held.len() {
                self.vkeys.push(vkey(&self.held, j, &self.kept_headings));
                if let Row::Thread(s) | Row::Member { row: s, .. } = &self.held[j] {
                    if self.index.insert(s.key.clone(), self.lo + j).is_some() {
                        self.has_dups = true;
                    }
                    ord += 1;
                    self.ordinals.push(ord);
                } else {
                    self.ordinals.push(0);
                }
            }
            return can_buffer;
        }
        if start == end {
            self.held.extend(rows);
            self.next = next;
        } else if start + n == self.lo {
            self.held.splice(0..0, rows);
            self.lo = start;
            if let Some(b) = &mut self.base {
                let threads = self.held[..n].iter().filter(|r| matches!(r, Row::Thread(_) | Row::Member { .. })).count() as u32;
                *b = b.saturating_sub(threads);
            }
            if self.lo == 0 {
                self.base = Some(0);
            }
        } else if start >= self.lo && start < end {
            // Over some of the held rows (a fresher copy): replace them, keep the rest.
            let from = start - self.lo;
            let to = (from + n).min(self.held.len());
            self.held.splice(from..to, rows);
            if start + n >= end {
                self.next = next;
            }
        } else {
            self.held = rows;
            self.lo = start;
            self.next = next;
            self.base = (start == 0).then_some(0);
        }
        let room = self.total - self.lo.min(self.total);
        self.held.truncate(room);
        self.reindex();
        false
    }

    /// Lets go of held rows outside `keep` (the view, its read-ahead and the cursor's
    /// neighbours), so what's held stays the same size whatever the mailbox (scale).
    /// The caller calls `publish_keys` immediately after.
    fn evict(&mut self, keep: Range<usize>) {
        let end = self.end();
        // Clamped to what's held: a keep range wholly beyond the held rows lets them all go.
        let lo = keep.start.clamp(self.lo, end);
        let hi = keep.end.clamp(lo, end);
        if lo == self.lo && hi == end {
            return;
        }
        if self.has_dups || !self.removed.is_empty() || !self.kept_headings.is_empty() {
            if lo > self.lo {
                let gone = lo - self.lo;
                if let Some(b) = &mut self.base {
                    *b += self.held[..gone].iter().filter(|r| matches!(r, Row::Thread(_) | Row::Member { .. })).count() as u32;
                }
                self.held.drain(..gone);
                self.lo = lo;
            }
            if hi < self.end() {
                self.held.truncate(hi - self.lo);
                self.next = None;
            }
            self.reindex();
            return;
        }
        // Every held thread key is proven unique in `index`, so drop only the evicted ends rather
        // than rebuilding every remaining held row's key string and map entry.
        if lo > self.lo {
            let gone = lo - self.lo;
            let mut threads = 0u32;
            for (j, r) in self.held[..gone].iter().enumerate() {
                if let Row::Thread(s) | Row::Member { row: s, .. } = r {
                    threads += 1;
                    if self.index.get(&s.key) == Some(&(self.lo + j)) {
                        self.index.remove(&s.key);
                    }
                }
            }
            if let Some(b) = &mut self.base {
                *b += threads;
            }
            self.held.drain(..gone);
            self.vkeys.drain(..gone);
            self.ordinals.drain(..gone);
            self.lo = lo;
        }
        if hi < self.end() {
            let keep_len = hi - self.lo;
            for (j, r) in self.held[keep_len..].iter().enumerate() {
                if let Row::Thread(s) | Row::Member { row: s, .. } = r
                    && self.index.get(&s.key) == Some(&(self.lo + keep_len + j))
                {
                    self.index.remove(&s.key);
                }
            }
            self.held.truncate(keep_len);
            self.vkeys.truncate(keep_len);
            self.ordinals.truncate(keep_len);
            if keep_len > 0 && matches!(self.held[keep_len - 1], Row::Heading { .. }) {
                self.vkeys[keep_len - 1] = vkey(&self.held, keep_len - 1, &self.kept_headings);
            }
            self.next = None;
        }
        self.published_end = self.published_end.clamp(self.lo, self.end());
    }

    /// One past the last row whose key has been published to the virtual list.
    pub fn published_end(&self) -> usize {
        self.published_end
    }

    /// Publishes buffered appended rows so the virtual list picks up their keys in one pass.
    fn publish_keys(&mut self) {
        self.published_end = self.end();
        self.version = self.version.wrapping_add(1);
    }

    /// Whether appended pages are held past what `version` last published to the virtual list.
    fn has_unpublished(&self) -> bool {
        self.end() > self.published_end
    }

    /// Whether the heading with key `key` keeps the air above it at the top of the list.
    pub fn keeps_air(&self, key: &str) -> bool {
        self.aired.contains(key)
    }

    /// Row `i`'s key in the virtual list.
    pub fn vkey(&self, i: usize) -> &str {
        if i >= self.published_end {
            return pending_key(i);
        }
        match i.checked_sub(self.lo).and_then(|j| self.vkeys.get(j)) {
            Some(k) => k.as_str(),
            None => pending_key(i),
        }
    }

    fn reindex(&mut self) {
        self.index.clear();
        self.ordinals.clear();
        self.has_dups = false;
        self.vkeys = (0..self.held.len()).map(|j| vkey(&self.held, j, &self.kept_headings)).collect();
        // A heading left with nothing under it (bare_heading) is drawn as nothing under a key of
        // its own: the heading goes as its last row does, its room held and closed with the row's,
        // instead of shutting at once and pulling the rows below up under the leaving one.
        if !self.removed.is_empty() {
            for j in 0..self.held.len() {
                let bare = matches!(self.held[j], Row::Heading { .. }) && (matches!(self.held.get(j + 1), Some(Row::Heading { .. })) || self.lo + j + 1 == self.total);
                if bare {
                    self.vkeys[j].push_str(BARE);
                }
            }
        }
        let mut n = self.base.unwrap_or(0);
        for (j, r) in self.held.iter().enumerate() {
            if let Row::Thread(s) | Row::Member { row: s, .. } = r {
                if self.index.insert(s.key.clone(), self.lo + j).is_some() {
                    self.has_dups = true;
                }
                n += 1;
                self.ordinals.push(n);
            } else {
                self.ordinals.push(0);
            }
        }
        self.published_end = self.end();
        self.version = self.version.wrapping_add(1);
    }

    /// Row `i`'s place among the conversations (1-based), if it's one and that's known.
    pub fn ordinal(&self, i: usize) -> Option<usize> {
        self.base?;
        i.checked_sub(self.lo).and_then(|j| self.ordinals.get(j)).copied().filter(|n| *n > 0).map(|n| n as usize)
    }

    pub fn summary(&self, key: &Key) -> Option<&Summary> {
        match self.index.get(key).and_then(|&i| self.row(i)) {
            Some(Row::Thread(s) | Row::Member { row: s, .. }) => Some(s),
            _ => None,
        }
    }

    fn summary_mut(&mut self, key: &Key) -> Option<&mut Summary> {
        let i = *self.index.get(key)?;
        match self.held.get_mut(i - self.lo) {
            Some(Row::Thread(s) | Row::Member { row: s, .. }) => Some(s),
            _ => None,
        }
    }

    pub fn position(&self, item: &Item) -> Option<usize> {
        match item {
            Item::Thread(k) => self.index.get(k).copied(),
            other => self.held.iter().position(|r| row_item(r).as_ref() == Some(other)).map(|j| self.lo + j),
        }
    }

    /// The selectable rows held, in order.
    pub fn items(&self) -> Vec<Item> {
        self.held.iter().filter_map(row_item).collect()
    }

    pub fn stack(&self, id: &str) -> Option<&inbox_api::Stack> {
        self.held.iter().find_map(|r| match r {
            Row::Stack(s) if s.id == id => Some(s),
            _ => None,
        })
    }

    /// Removes a row the person archived or deleted, ahead of the engine's word.
    fn remove(&mut self, item: &Item) {
        if let (Some(batch), Item::Thread(k)) = (&mut self.batch, item) {
            batch.insert(k.clone());
            return;
        }
        if let Some(i) = self.position(item) {
            let j = i - self.lo;
            // The first row under a heading: the heading keeps its key, and so its place.
            if j > 0
                && let Row::Heading { label, .. } = &self.held[j - 1]
                && let Some(under) = self.held.get(j + 1).map(row_key)
            {
                self.kept_headings.insert(under, (self.vkeys[j - 1].clone(), label.clone()));
            }
            // The only row under the list's first heading: the heading after it keeps its air.
            if self.lo == 0 && j == 1 && matches!(self.held[0], Row::Heading { .. }) && matches!(self.held.get(2), Some(Row::Heading { .. })) {
                self.aired.insert(self.vkeys[2].clone());
            }
            // The last row under its heading: the heading goes with it, and comes back with it.
            let bare = j > 0 && matches!(self.held[j - 1], Row::Heading { .. }) && self.held.get(j + 1).map_or(self.end() == self.total, |r| matches!(r, Row::Heading { .. }));
            let heading = bare.then(|| self.held[j - 1].clone());
            let row = self.held.remove(j);
            self.total -= 1;
            if let Item::Thread(k) = item {
                self.gone.0 += 1;
                self.gone.1 += isize::from(matches!(&row, Row::Thread(s) | Row::Member { row: s, .. } if s.facts.unread));
                self.removed.insert(k.clone());
                let (before, across) = row_after(&self.held, j);
                self.taken.insert(k.clone(), Taken { at: i, before, across, row, heading });
            }
            self.reindex();
        }
    }

    /// A row the person took out here, put back where it was (Undo, at once): over the row that
    /// was after it, or at its place: whether it was.
    fn put_back(&mut self, k: &Key, t: &Taken) -> bool {
        // Over the row that was after it, or over that row's heading when one was between them.
        let at = t.before.as_ref().and_then(|b| self.held.iter().position(|r| row_key(r) == *b)).map(|j| if t.across && j > 0 && matches!(self.held[j - 1], Row::Heading { .. }) { j - 1 } else { j }).map(|j| self.lo + j).unwrap_or(t.at);
        if self.index.contains_key(k) || at < self.lo || at > self.end() {
            return false;
        }
        let row = t.row.clone();
        let unread = matches!(&row, Row::Thread(s) | Row::Member { row: s, .. } if s.facts.unread);
        let mut j = at - self.lo;
        let over = if j > 0 { Some(&self.held[j - 1]) } else { None };
        // Back under its heading: the heading keeps the key it has, and so its place.
        if let Some(Row::Heading { label, .. }) = over
            && t.heading.as_ref().is_none_or(|h| matches!(h, Row::Heading { label: was, .. } if was == label))
        {
            self.kept_headings.insert(row_key(&row), (self.vkeys[j - 1].trim_end_matches(BARE).to_owned(), label.clone()));
        } else if let Some(h) = t.heading.as_ref().filter(|_| j > 0 || self.lo == 0) {
            // Its heading went with it and the engine's list has dropped it: back with the row,
            // in the same frame (acceptance N5). Not at the top of held rows further down the
            // list, where the heading may be held just above them.
            self.held.insert(j, h.clone());
            self.total += 1;
            j += 1;
        }
        self.held.insert(j, row);
        self.total += 1;
        // It counts again at once, whether or not the engine's count has it gone yet.
        self.removed.remove(k);
        self.gone.0 -= 1;
        self.gone.1 -= isize::from(unread);
        self.taken.remove(k);
        self.reindex();
        true
    }

    fn apply(&mut self, e: &LocalEdit) {
        match (&e.target, e.edit) {
            (Target::Thread(_), Edit::Archive) if e.stays => {}
            (Target::Thread(k), Edit::Archive | Edit::Trash) => self.remove(&Item::Thread(k.clone())),
            (Target::Stack(id), Edit::Archive | Edit::Trash) => self.remove(&Item::Stack(id)),
            (Target::Thread(k), Edit::Star(v)) => {
                if let Some(s) = self.summary_mut(k) {
                    s.facts.starred = v;
                    self.version = self.version.wrapping_add(1);
                }
            }
            (Target::Thread(k), Edit::Read(v)) => {
                if let Some(s) = self.summary_mut(k) {
                    let was = s.facts.unread;
                    s.facts.unread = !v;
                    self.gone.1 += isize::from(was) - isize::from(!v);
                    self.version = self.version.wrapping_add(1);
                }
            }
            _ => {}
        }
    }
}

/// The open conversation's messages as the engine projected them.
#[derive(Clone, Debug, Default)]
pub struct Reader {
    /// Print… is waiting for every message's text (since when): it prints once they're in.
    pub printing: Option<f64>,
    /// Print All Messages…: when it last got further (more messages in, or bodies), for its
    /// wait, and how far it had got (messages ready to print).
    print_progress: Option<(f64, usize)>,
    /// How far a waiting print has got: messages ready to print, of how many (the reader's foot
    /// says so, with Cancel).
    print_count: Option<(usize, usize)>,
    /// What a waiting print asked the engine for (downloads, formatted bodies, the earlier
    /// messages): Cancel takes back whatever hasn't been sent.
    print_asked: Vec<(Key, String)>,
    print_bodies: Vec<String>,
    print_asked_earlier: bool,
    /// "Print all messages": folded ones print whole too.
    print_all: bool,
    /// The find's marks in formatted messages, by message (`set_formatted_marks`).
    pub marks: HashMap<String, usize>,
    /// Earlier messages landed above what was being read: the page keeps a window's height of
    /// room below it, so the reading can stay where it was drawn.
    pub keep_room: bool,
    /// The conversation the reader shows (the open one, or Shelf's preview of the cursor's).
    pub key: Option<Key>,
    /// Every message's header, oldest first, as the engine last had them all.
    pub page: Option<ReaderPage>,
    /// The page couldn't be read.
    pub failed: Option<Fault>,
    /// The message the engine reads first and the reader shows in full: the newest unread, else
    /// the newest.
    pub focus: Option<String>,
    /// A fresher copy of the page, gathered a page of headers at a time and shown once it's
    /// whole, so a long conversation never shrinks back to its first sixteen messages.
    incoming: Option<ReaderPage>,
    /// The first page, whole, waiting for the HTML of the messages it shows in full, so a
    /// conversation that's here opens with its mail already formatted.
    held: Option<ReaderPage>,
    /// Each message's HTML body as the engine has it (None: it has none, or it couldn't be read).
    bodies: HashMap<String, Option<Arc<Body>>>,
    want_body: Vec<String>,
    asking_body: Vec<String>,
    /// This open has already marked the conversation read.
    read_marked: bool,
    /// Stepped onto by the keys (J, K, the arrows, Space at a conversation's end): a preview, read
    /// only once the keys have rested on it for `LAND_SECS`, never as a held key passes.
    held_open: bool,
    /// Messages that were unread while this conversation has been open: they stay open and
    /// marked new after opening marks them read.
    was_unread: Vec<String>,
    /// While set, the reader holds its messages back until their local text and formatting are
    /// in, so they appear together instead of loading lines and bodies popping in; past this
    /// time it shows whatever is there.
    hold_until: Option<f64>,
    /// The hold has started for this conversation (it starts once, whichever way it arrived).
    hold_started: bool,
    /// Mail already on this computer that's only being formatted waits longer than mail still
    /// to be downloaded: it's coming, so loading lines would only flash.
    hold_local_until: Option<f64>,
    /// Short hold when opening from the list so the reader mounts atomically once formatted.
    hold_open_until: Option<f64>,
    /// The message the keys are on (N and P move it): what Enter folds, I details, Q quotes,
    /// Reply answers and ⇧C copies the address of. None until the person moves it.
    at: Option<String>,
    /// A page read ahead, landing at the end of this step (`Mail::step`).
    from_ahead: Option<ReaderPage>,
    /// A long conversation shows its window, from the message read first to the newest; its
    /// earlier messages come when the person asks (`whole`).
    windowed: bool,
    whole: bool,
    /// The window is the conversation's end (ReaderTail): `earlier` is the cursor for the
    /// messages above it (ReaderEarlier), None once they're all here.
    tail: bool,
    earlier: Option<String>,
    asking_earlier: bool,
    want_earlier: Option<(Key, String)>,
    /// A message above the conversation's end was downloaded: the earlier page up to it (the id
    /// of the message after it) is read again, as the end's reload doesn't reach it.
    refresh_before: Option<String>,
    /// That read is on its way (apart from `asking_earlier`, so "N earlier messages" isn't held up).
    refreshing: bool,
    /// The first message of the conversation's end as last read (ReaderTail): the messages above
    /// it are the ones its reload doesn't bring.
    tail_first: Option<String>,
    /// Downloaded, waiting for that read to bring their text: not downloaded again meanwhile.
    downloaded: std::collections::HashSet<String>,
    /// A refresh that found some of them still on their way: read again on the next tick.
    refresh_again: Option<String>,
    /// When a print's wait was last looked at from the clock (once a second).
    print_tick: f64,
    want_find: Option<(Key, String)>,
    /// The end's page is being put in place (not a new open to window).
    tail_landing: bool,
    /// Where the window starts (the engine's `reader.start`): refreshes read from there too.
    window_start: Option<String>,
    /// The conversation's list row as last seen, for when it leaves the list while open.
    summary: Option<Summary>,
    /// The cursor came here from another conversation (not a first open): what isn't ready
    /// shows its quiet loading state at once rather than waiting unseen.
    stepped: bool,
    /// Whether this reader session is currently open (Reading), cleared on Back to the list so
    /// opening another conversation from the list is never misclassified as stepping.
    was_open: bool,
    /// Finding in this conversation (⌘F with the reader's keys): what's typed and which match
    /// is the current one.
    find: Option<ThreadFind>,
    /// Where this open should land, when not where the person last read it: the newest (from a
    /// notification) or the message matching a search.
    arrive: Option<Arrive>,
    /// A reply was sent here: the page settles on it when it lands (the messages there before).
    settle_sent: Option<Vec<String>>,
}

/// How a message can be unsubscribed from here (its List-Unsubscribe header, as the engine
/// reads it, and whether the account sends).
#[derive(Clone, Debug, PartialEq)]
pub enum UnsubWay {
    /// RFC 8058 one-click: the engine POSTs once.
    OneClick,
    /// A message to the list's address, sent like any message (held, undoable).
    Mail,
    /// Only a page: opened in the browser, where the person finishes it.
    Page(String),
    /// Only a page, and OpenCode is connected: its agent opens it in a browser and finishes it.
    Agent(String),
}

/// Where unsubscribing from a message's list stands this session. Only the engine's answer
/// makes it Done.
#[derive(Clone, Debug, PartialEq)]
pub enum UnsubState {
    Sending,
    /// The unsubscribe message is on its way (the engine's outgoing id): its notice has Undo.
    Mailing(i64),
    Done,
    /// It didn't go, and why, in the person's words.
    Failed(String),
}

/// The message's own text part, for where its HTML's quoted history starts (`Body::read`). An
/// HTML-only message's text is the engine's rendering of that same HTML, which can't confirm
/// anything about it (6W4: an Outlook reply's inline edit folded away on its say-so): none.
/// Parts not known: the text as given.
fn sent_text(m: &ReaderMessage) -> Option<String> {
    let parts = &m.header.parts;
    let own = parts.is_empty() || parts.iter().any(|p| !p.attachment && p.mime.eq_ignore_ascii_case("text/plain"));
    own.then(|| m.header.text.clone()).flatten()
}

/// A page's formatted bodies as `ReaderWithBodies` answered them, made ready for the reader.
fn read_bodies(page: &ReaderPage, bodies: Vec<(String, Option<inbox_api::HtmlBody>)>) -> Vec<(String, Option<Arc<Body>>)> {
    bodies
        .into_iter()
        .map(|(id, b)| {
            let text = page.messages.iter().find(|m| m.header.id == id).and_then(sent_text);
            let body = b.map(|b| {
                let inline = b.inline_images.into_iter().map(|i| inbox_html::InlinePart { content_id: i.content_id, mime: i.mime, bytes: i.bytes }).collect();
                Arc::new(Body::read(b.html.into_bytes(), Arc::new(inline), text.as_deref()))
            });
            (id, body)
        })
        .collect()
}

/// Why unsubscribing didn't happen, in the person's words.
fn unsub_failure(f: &Fault, how: inbox_api::UnsubscribeHow) -> String {
    match f {
        Fault::Provider(p) if p.reason == "smtpTestRequired" => "This account has no outgoing server for an unsubscribe message.".to_owned(),
        Fault::Provider(p) if p.reason == "unsubscribeRefused" => "The list didn't accept the unsubscribe. Nothing changed.".to_owned(),
        Fault::Provider(p) if let Some(why) = unsub::agent_failure(p.reason) => why.to_owned(),
        Fault::Busy if how == inbox_api::UnsubscribeHow::Agent => unsub::AGENT_BUSY.to_owned(),
        Fault::Offline => "Couldn't unsubscribe: you're offline. Nothing was sent.".to_owned(),
        _ if how == inbox_api::UnsubscribeHow::Mail => format!("Couldn't send the unsubscribe message. {}", dir::sentence(f.clone())),
        _ => format!("Couldn't unsubscribe. {}", dir::sentence(f.clone())),
    }
}

/// Where a conversation opens instead of where the person last read it.
#[derive(Clone, Debug, PartialEq)]
pub enum Arrive {
    Newest,
    Matching(String),
    /// This message (the attachment browser's O).
    Message(String),
}

/// Why mail can't be downloaded now (`Mail::account_trouble`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    Offline,
    SignIn,
    /// The server asked the app to wait (rate limited).
    Paused,
    /// Syncing fails for another reason; it retries by itself.
    Server,
}

/// Finding words in the open conversation.
#[derive(Clone, Debug, Default)]
pub struct ThreadFind {
    /// The field, as typed.
    pub edit: rune::TextEdit,
    pub query: String,
    /// The current match, an index into `Mail::thread_matches`.
    pub at: usize,
    /// The engine's find in the whole conversation (FindInConversation) for `.0`: the messages
    /// that match, whether shown, folded, not downloaded or not brought in yet.
    pub engine: Option<(String, Vec<String>)>,
    /// The current match by message and its place in it, so it stays the current one when the
    /// list of matches grows (earlier messages brought in, a folded message laid out).
    pub anchor: Option<(String, usize)>,
}

/// One match of the conversation's find, in the order the reader draws them: message by
/// message, its shown text, then its folded quote; `nth` counts within the message.
#[derive(Clone, Debug, PartialEq)]
pub struct ThreadHit {
    pub message: String,
    pub nth: usize,
    /// In the message's folded quote (it opens to show it).
    pub quoted: bool,
    /// In formatted mail, counted in its text: the reader brings the message into view but
    /// can't mark the words yet.
    pub formatted: bool,
    /// A message that has the words but can't be marked where it is (folded formatted mail,
    /// text not downloaded): one step for it, which unfolds it; its own marks replace it once
    /// it's laid out.
    pub pending: bool,
}

/// Whether message `m` has `query`, where the reader can tell: its text, or a preview that's the
/// whole of a short message. None: only the engine knows (its text isn't here).
fn local_match(m: &ReaderMessage, query: &str) -> Option<bool> {
    match m.header.text.as_deref() {
        Some(text) => Some(!find_in(text, query).is_empty()),
        None if m.header.preview.chars().count() < 290 => Some(!find_in(&m.header.preview, query).is_empty()),
        None => None,
    }
}

/// Where `query` occurs in `text`, ignoring case and the invisible marks that keep tokens
/// whole: byte ranges of `text`.
pub fn find_in(text: &str, query: &str) -> Vec<std::ops::Range<usize>> {
    let q: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    if q.is_empty() {
        return Vec::new();
    }
    let chars: Vec<(usize, char)> = text.char_indices().filter(|(_, c)| *c != '\u{2060}' && *c != '\u{200b}').collect();
    let lower: Vec<char> = chars.iter().map(|(_, c)| c.to_lowercase().next().unwrap_or(*c)).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i + q.len() <= lower.len() {
        if lower[i..i + q.len()] == q[..] {
            let start = chars[i].0;
            let last = chars[i + q.len() - 1];
            out.push(start..last.0 + last.1.len_utf8());
            i += q.len();
        } else {
            i += 1;
        }
    }
    out
}

/// Conversations read ahead of the cursor (the next two in the direction it travels, one
/// behind) and the last few shown: their pages and HTML bodies, so the cursor arriving on one
/// shows it whole in the same frame.
#[derive(Default)]
struct Ahead {
    /// Newest use first, at most `AHEAD_KEEP`.
    pages: std::collections::VecDeque<ReaderPage>,
    bodies: HashMap<String, Option<Arc<Body>>>,
    /// The conversations to read ahead, nearest first, as the cursor last left them.
    order: Vec<Key>,
    asking: Option<Key>,
    want_body: Vec<(Key, String)>,
    asking_body: Vec<(Key, String)>,
    /// The next conversation whose missing text was last asked for (once per time it's next).
    hydrated_next: Option<Key>,
}

/// Pages kept read ahead or recently shown (a page and its HTML bodies: going back to one of
/// the last few reads nothing again; their documents are Html's to keep or not).
const AHEAD_KEEP: usize = 24;
/// Conversations whose formatted mail is prepared ahead, in the direction of travel. (Their
/// pages are read for one more, behind.) INBOX_READ_AHEAD overrides it, to measure.
const HTML_AHEAD: usize = 4;
/// Formatted messages prepared ahead per conversation: those it opens unfolded, the newest
/// first, at most this many (a long unread thread ahead doesn't prepare all of them).
const HTML_AHEAD_EACH: usize = 4;
/// Maximum immutable HTML bodies retained in the read-ahead cache across page invalidations.
const AHEAD_BODIES_MAX: usize = 96;

impl Ahead {
    fn forget(&mut self, key: &Key) {
        // Drop the stale page metadata (flags/messages may have changed), but keep immutable
        // HTML bodies bounded in self.bodies so re-opening after mark-read skips re-decoding.
        if let Some(i) = self.pages.iter().position(|p| p.key == *key) {
            self.pages.remove(i);
        }
        if self.bodies.len() > AHEAD_BODIES_MAX {
            let live: std::collections::HashSet<&str> = self.pages.iter().flat_map(|p| p.messages.iter().map(|m| m.header.id.as_str())).collect();
            self.bodies.retain(|id, _| live.contains(id.as_str()));
        }
    }
    fn page(&self, key: &Key) -> Option<&ReaderPage> {
        self.pages.iter().find(|p| p.key == *key)
    }
    fn keep(&mut self, page: ReaderPage) {
        self.pages.retain(|p| p.key != page.key);
        self.pages.push_front(page);
        while self.pages.len() > AHEAD_KEEP {
            if let Some(gone) = self.pages.pop_back() {
                for m in &gone.messages {
                    self.bodies.remove(&m.header.id);
                }
            }
        }
    }
}

/// The messages a page shows in full when it first opens: the newest, the one read first and
/// every unread one.
/// How long the keys must rest on a conversation a held key reached before it's read.
const LAND_SECS: f64 = 1.0;

fn opens_in_full(page: &ReaderPage) -> impl Iterator<Item = &ReaderMessage> {
    let n = page.messages.len();
    page.messages.iter().enumerate().filter(move |(i, m)| (page.total == n && i + 1 == n) || page.focus.as_deref() == Some(m.header.id.as_str()) || m.header.unread).map(|(_, m)| m)
}

/// The demo's edit as an account's server change.
fn edit_action(edit: Edit) -> MailAction {
    match edit {
        Edit::Read(r) => MailAction::Read(r),
        Edit::Star(s) => MailAction::Star(s),
        Edit::Archive => MailAction::Archive,
        Edit::Trash => MailAction::Trash,
    }
}

/// A change in a few words, for "Couldn't …".
fn verb(m: &MailAction) -> &'static str {
    match m {
        MailAction::Read(true) => "mark it read",
        MailAction::Read(false) => "mark it unread",
        MailAction::Star(true) => "star it",
        MailAction::Star(false) => "unstar it",
        MailAction::Archive => "mark it done",
        MailAction::Trash => "delete it",
        MailAction::Spam(true) => "mark it as spam",
        MailAction::Spam(false) => "mark it as not spam",
        MailAction::Label { apply: true, .. } => "label it",
        MailAction::Label { .. } => "remove the label",
        MailAction::Move { .. } => "move it",
    }
}

/// Whether a message has an HTML body the engine has fetched.
pub fn has_html(m: &ReaderMessage) -> bool {
    m.header.parts.iter().any(|p| p.cached && !p.attachment && p.mime.eq_ignore_ascii_case("text/html"))
}

/// Search as a place: the list pane lists the conversations that match what's typed, the
/// cursor's previewing beside it, until Escape puts the person back where they were.
#[derive(Clone, Debug)]
pub struct Finder {
    /// As typed.
    pub query: String,
    /// Every mailbox, rather than the one in view.
    pub everywhere: bool,
    /// The engine's matches for `answered`, page by page as the person scrolls, kept on screen
    /// until newer ones land, so the list doesn't jump while the person types.
    pub hits: Vec<inbox_api::SearchHit>,
    pub answered: String,
    /// How many conversations match (counted up to 1,000), and whether more than that.
    pub total: usize,
    pub more: bool,
    /// Where the next page starts.
    pub next: Option<String>,
    /// Messages the engine hasn't indexed yet: results may be incomplete.
    pub indexing: usize,
    /// Mail changed since these results: they hold still, and Refresh brings them up to date.
    pub stale: bool,
    /// The suggestion highlighted under the field.
    pub pick: usize,
    /// The field has the keys (typing goes there); else the results do, where action keys act.
    pub in_field: bool,
    /// Where the results shown were looked for.
    everywhere_answered: bool,
    /// Each fresh set of results is a list of its own (no scroll anchor carried from the last).
    pub generation: u64,
    /// Conversations this search changed itself (read on preview, starred, archived): the
    /// engine's word that they changed is no news, and the results already show it.
    pub touched: std::collections::HashSet<Key>,
    /// Escape closed the suggestions for these words; they come back when the words change.
    pub hushed: Option<String>,
    paging: bool,
    /// Where the person was: the cursor (or open conversation) to put back on Escape.
    before: Selection,
    /// Matches an action here took out of the results, with where they were, for Undo.
    gone: Vec<(usize, inbox_api::SearchHit)>,
    /// The first page's top results (kept by key: one taken out doesn't promote another).
    top: Vec<Key>,
    /// One of the person's own splits, shown in the list's place (mail/splits.rs).
    pub split: Option<String>,
    /// Who the answered words name (people and organisations, at most three), shown above the
    /// conversations; kept with `hits` until newer ones land.
    pub entities: Vec<inbox_api::EntityHit>,
    /// The hits are best first (the engine's order, kept): no day headings among them.
    pub ranked: bool,
    /// The entity highlighted from the field (Down onto it): Enter or Tab scopes the search to it.
    pub entity_pick: Option<usize>,
    /// Rows the entities take: as many as there are, or as many as there were while the words only
    /// grew, so the results hold still as typing narrows three people to one.
    pub entity_room: usize,
}

impl Finder {
    fn new(query: String, before: Selection) -> Finder {
        Finder { query, everywhere: false, hits: Vec::new(), answered: String::new(), total: 0, more: false, next: None, indexing: 0, stale: false, pick: 0, in_field: true, everywhere_answered: false, generation: 0, touched: Default::default(), hushed: None, paging: false, before, gone: Vec::new(), top: Vec::new(), split: None, entities: Vec::new(), ranked: false, entity_pick: None, entity_room: 0 }
    }
}

/// The Scheduled place's scope: the app's own (the engine has no such mailbox and is never
/// asked for its list). It's in the sidebar only while something is scheduled.
pub const SCHEDULED_PLACE: &str = "@scheduled";

/// A message on its way, as the list and the Sent mailbox show it.
#[derive(Clone, Debug, PartialEq)]
pub struct Sending {
    /// The outbox's id, for Undo, Check again and Send again.
    pub id: u64,
    pub thread: Option<Key>,
    pub to: String,
    pub subject: String,
    pub state: SendingState,
    /// Waiting, an account's message: why and when it's tried again (`words::waiting`), and
    /// Try now offered.
    pub waiting: Option<String>,
    /// Scheduled: when it goes (the Scheduled place's rows and their order).
    pub at_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SendingState {
    /// In its hold or being handed over: "Sending…".
    Holding,
    /// The hold is over but it can't go yet (offline, the account busy): "Waiting to send". It
    /// goes by itself; until it's handed over, Edit takes it back to the composer (no Undo).
    Waiting,
    /// Handed over, arrival unknown: "Not sure it was sent", Check again.
    Unsure,
    /// Looked for in Sent and not found: Send again offered.
    NotFound,
    /// Send later (round 15): waiting for its time; Edit, Send now, Cancel.
    Scheduled,
    /// Refused because a sent message looks like it (round 17): Send anyway, Edit.
    MaybeSent,
}

/// Where the person is, as one small serialisable value: what a window restored after a
/// relaunch comes back to (the Mac app keeps it with the window's state). Read it with
/// `App::place` and hand it back with `App::restore_place`; every field but the mailbox may
/// be left out, and a place whose mailbox or conversation is gone falls back quietly.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Place {
    /// The mailbox in view: "@inboxes", "@starred", or a mailbox's scope ID ("@sent", an
    /// account's label).
    pub mailbox: String,
    /// The conversation open (read, or being written in), if one is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open: Option<PlaceKey>,
    /// The list's cursor, when no conversation is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<PlaceKey>,
    /// The keys are in the conversation rather than the list.
    #[serde(default)]
    pub reading: bool,
    /// The list's scroll offset in points.
    #[serde(default)]
    pub scroll: f32,
    /// A draft open for writing: its ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<String>,
}

/// A conversation in a `Place`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlaceKey {
    pub account: String,
    pub conversation: String,
}

impl PlaceKey {
    fn of(k: &Key) -> PlaceKey {
        PlaceKey { account: k.account.clone(), conversation: k.id.clone() }
    }
    pub fn key(&self) -> Key {
        Key::new(self.account.clone(), self.conversation.clone())
    }
}

/// A page of search results.
pub const FIND_PAGE: usize = 60;
/// A search's first page: a screen's rows and a little more, so it lands within a frame of the
/// keystroke (half the rows to read and mark); the list asks for the next as it draws them.
pub const FIND_FIRST: usize = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoadKind {
    /// A new place: show its first page as soon as it lands.
    Replace,
    /// The same place, fresher: keep what's on screen until enough has reloaded.
    Buffer,
}

#[derive(Clone, Copy, Debug)]
struct Load {
    kind: LoadKind,
    round: u64,
}

/// What to do with the cursor once the next list lands.
#[derive(Clone, Debug)]
enum Landing {
    /// On this row, scrolled into view.
    On(Item),
    /// On the selectable row at or after this index.
    At(usize),
    /// On the first selectable row.
    First,
    /// The conversation a layout switch carried, opened again where it was open.
    Carry(Key, Option<Focus>),
}

/// An action sent ahead of the list that reflects it: applied to every list that lands until
/// one from after the engine took it does.
#[derive(Clone, Debug)]
struct LocalEdit {
    act: u64,
    target: Target,
    edit: Edit,
    /// The list's revision when it was sent.
    revision: u64,
    answered: bool,
    /// The app's clock when the engine answered it (keeps).
    answered_at: f64,
    /// The engine's change for it, once answered: Z on that change lets the row back at once.
    op: Option<i64>,
    /// An archive that leaves the conversation in this list (Starred, All mail, a Gmail
    /// label): its row stays.
    stays: bool,
}

/// How long a removal the engine has answered still hides its row from a newer list that shows
/// it (LocalEdit::keeps).
const SETTLE_SECS: f64 = 2.0;
/// How long after Tab's last repeat its tab's list is read (a key held down repeats quicker).
const TAB_HOLD: f64 = 0.12;
/// How long the drawer stays up after ↩ for the chosen place's list before it goes anyway (N8).
const DRAWER_WAIT: f64 = 1.0;

impl LocalEdit {
    /// Whether it still goes over a list of `revision` (`holds`: that list shows its row): until a
    /// list from after the engine took it lands. A removal the engine answered stays over a newer
    /// list that still shows its row for SETTLE_SECS more: the engine can answer before its list
    /// has the change (a first reminder on an IMAP account waits for its folder to be made, and a
    /// list read in between brought the row back for half a second).
    fn keeps(&self, revision: u64, holds: impl Fn(&Key) -> bool, now: f64) -> bool {
        if !self.answered || revision <= self.revision {
            return true;
        }
        let removes = matches!(self.edit, Edit::Archive | Edit::Trash) && !self.stays;
        removes && matches!(&self.target, Target::Thread(k) if holds(k)) && now - self.answered_at < SETTLE_SECS
    }
}

/// Changes one server numbered, kept while the app is on another.
#[derive(Default)]
struct Ops {
    mail_ops: Vec<MailOp>,
    ids: Vec<i64>,
    bulk: std::collections::HashSet<i64>,
    labels: Vec<(i64, String)>,
    /// A label change's undo is that server's engine's (label_undone).
    label_undone: Vec<LabelUndone>,
}

/// A label change the engine can take back: its undo, what it says once undone, and the label it
/// made (account, label), if it made one.
type LabelUndone = (i64, String, Option<(String, String)>);

#[derive(Clone, Debug)]
struct Act {
    id: u64,
    target: Target,
    edit: Edit,
    /// An account's change for its server, in the scope it was made in.
    mail: Option<(String, MailAction)>,
    /// A reminder: the conversation comes back then.
    until: Option<i64>,
    /// The conversation's subject as it was when the change was made (the row may be gone).
    subject: Option<String>,
    /// How many times the engine said Stale to it (it goes again up to STALE_TRIES: under load
    /// the demo's own read-on-open moves the revision twice in a row, and one retry lost one of
    /// three archives: "Archived: 2 of 3").
    retried: u8,
}

/// A change sent to an account's server, watched until the server has it.
#[derive(Clone, Debug)]
struct MailOp {
    op: i64,
    account: String,
    /// What it did, for the line that says it didn't work: "archive", "star"...
    verb: &'static str,
    subject: Option<String>,
    /// The label it adds or takes off, for a label action (the delete question's count waits
    /// for it).
    label: Option<String>,
    /// Per account, its conversations not yet on the server, as the last receipt said (a
    /// whole mailbox's action: "Sending 2,400 changes to Gmail"). Empty until a receipt.
    waiting: HashMap<String, usize>,
    /// Summarised by the engine when it's all on the server (round 7), instead of by its first
    /// failed message: an undo of a bulk action (MailSummary), or a bulk action (BulkParts).
    sum: Option<Sum>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sum {
    /// The undo of a bulk action: "Undone for 253; 17 had changed elsewhere".
    Undo,
    /// A bulk action of `all` conversations: what didn't happen, by account.
    Bulk { all: usize },
}

/// A repair of the mail store in this session, as the engine says it (subscribe_repair).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RepairNow {
    #[default]
    Done,
    Repairing,
    Refused,
}

/// Settings › OpenCode: the engine's last answer, and what the person typed for another
/// server (never the password kept: that one is the engine's).
#[derive(Debug)]
pub struct OpenCodeState {
    pub status: Option<inbox_api::OpenCode>,
    /// "Use another server…" was pressed: the address and password rows.
    pub remote: bool,
    pub address: rune::TextEdit,
    pub password: rune::TextEdit,
    /// A connect is on its way.
    pub busy: bool,
}
impl Default for OpenCodeState {
    fn default() -> Self {
        Self { status: None, remote: false, address: rune::TextEdit::default(), password: rune::TextEdit::default(), busy: false }
    }
}

pub struct Mail {
    /// The engine's image senders once it has answered (`set_image_senders`).
    image_senders: Option<Vec<String>>,
    /// Settings › OpenCode's own state (`opencode`).
    opencode: OpenCodeState,
    /// The reader's attachments: fetching, ready, saved, failed.
    files: files::Files,
    /// Conversations read ahead of the cursor.
    ahead: Ahead,
    /// Where the person was reading each conversation this session (the reader's scroll).
    places: HashMap<String, f32>,
    /// The conversation the person left, read ahead at launch (`prepare_at_launch`) until it is.
    launch_read: Option<Key>,
    /// Messages whose download failed, and why, until the person tries again.
    hydrate_failed: HashMap<String, Fault>,
    /// How often Show was pressed for each sender's pictures this session (addresses, lower
    /// case): twice, and "Always" is offered beside it.
    shown_from: HashMap<String, u32>,
    /// What each message says about unsubscribing (a stub until the engine says), and the
    /// messages unsubscribed from here.
    /// Unsubscribe messages seen in the outbox, and whether they were being undone.
    unsub_seen: HashMap<i64, bool>,
    /// Unsubscribe and image-sender requests waiting to go to the engine.
    unsub_asks: Vec<Req>,
    /// Unsubscribing, by message, this session (the engine doesn't keep it yet).
    unsub: HashMap<String, UnsubState>,
    /// Senders whose images were allowed this session, before the engine's page says so.
    allowed_now: std::collections::HashSet<String>,
    /// Which way the cursor last moved (1 down, -1 up).
    travel: i32,
    clock: LocalClock,
    dir: Dir,
    list: List,
    incoming: Option<List>,
    reader: Reader,
    settings: Settings,
    view: View,
    route: Route,
    selection: Selection,
    overlay: Overlay,
    notice: Notice,
    reply: Reply,
    expanded: Vec<String>,
    /// Messages the person folded by key (Enter or O on an open one).
    folded: Vec<String>,
    quoted: Vec<String>,
    /// Turns: messages shown as they came (O, "Show original"), not as their turn.
    turn_originals: Vec<String>,
    /// Turns: long turns shown whole ("Show more").
    turn_more: Vec<String>,
    /// Turns: the whole conversation, nothing gathered under "So far" or cut (Shift O).
    turns_whole: bool,
    /// Messages whose long code the person unfolded ("Show all N lines").
    code_open: Vec<String>,
    /// `quote_holds`'s answers, by message, with what the earlier messages held when asked.
    quote_checked: std::cell::RefCell<HashMap<String, (usize, bool)>>,
    /// Messages that couldn't be shown whose original the person asked to see.
    originals: Vec<String>,
    /// Round 19: invitations answered here (message id: answer), those whose answers are offered
    /// again, and those whose own page is shown under the block.
    invite_answers: HashMap<String, invite::Partstat>,
    invite_changing: Vec<String>,
    invite_original: Vec<String>,
    /// The engine's invitations per message (empty: it carries none it could read), those asked
    /// for, and the outgoing reply each answer is (followed through the outbox: undone, the
    /// answer is taken back).
    invite_facts: HashMap<String, Vec<invite::Facts>>,
    invite_asked: Vec<String>,
    invite_retry: Vec<String>,
    invite_taken_back: Vec<String>,
    /// Answers asked for and not yet answered by the engine (no outgoing yet).
    invite_pending: Vec<String>,
    /// Accounts whose downloads failed this session while they couldn't sync (cleared by one
    /// that comes): their missing text is said at once (text_wont_come).
    failing_fetch: Vec<String>,
    /// Outgoings the outbox hasn't listed yet, and for how many looks.
    invite_unseen: HashMap<i64, f64>,
    invite_mail: HashMap<String, i64>,
    /// Round 18 (composing): conversations whose message just sent carries files. Their rows say
    /// so from the first frame: the engine's local Sent copy lists no files until the provider's
    /// own copy is matched, and the row mustn't change in front of the person.
    sent_files: Vec<Key>,
    invite_seen: HashMap<i64, bool>,
    /// Space on a web attachment's row (message, part): the row says it opens in the browser.
    file_note: Option<(String, String)>,
    /// An attached web page waiting for the person's yes before it opens (message, part).
    file_ask: Option<(String, String)>,
    /// Attached web pages the person said to open: asked once per file.
    file_trusted: std::collections::HashSet<(String, String)>,
    /// Messages showing their sender, recipients and date in full.
    details: Vec<String>,
    /// Long runs of folded messages shown whole, by the run's first message.
    runs: Vec<String>,
    /// The message a reply, reply all or forward answers, when it isn't the newest.
    reply_to: Option<String>,
    /// Changes sent to accounts' servers that the server hasn't confirmed.
    mail_ops: Vec<MailOp>,
    /// Every operation id that is an account's change (its undo is the account's).
    mail_op_ids: Vec<i64>,
    /// The list was asked of another server after a move and hasn't landed yet.
    moved_list: bool,
    /// For a refusal by a copy that is behind: each account's Mac that fetches it, where that isn't
    /// the server answering, and that server's name when it isn't this Mac's (App::macs_tick).
    pub catching_up: (Vec<(String, String)>, Option<String>),
    /// The same of other Macs' servers the app has been on this session, by server.
    ops_elsewhere: HashMap<String, Ops>,
    receipt_busy: bool,
    want_receipts: bool,
    /// Finished operations to ask the engine about: (op, whether it's a bulk's parts) and what
    /// for; one at a time.
    want_sums: Vec<(i64, Sum)>,
    sum_busy: bool,
    /// Ops of bulk actions: their undo is summarised.
    bulk_ops: std::collections::HashSet<i64>,
    sum_verbs: HashMap<i64, &'static str>,
    sum_fallback: HashMap<i64, String>,
    /// A hand-picked bulk action's conversations, by op: put back in search's results, last
    /// out first, when the server refuses it.
    op_keys: HashMap<i64, Vec<Key>>,
    /// Ops whose other half was taken back because the server refused this one (a Gmail move's
    /// label or its taking off), and the undos sent for that, which say nothing of their own.
    halved: std::collections::HashSet<i64>,
    quiet_undos: std::collections::HashSet<i64>,
    /// Bundles over several accounts whose first account's part has its answer while another's
    /// may not (7W8: the receipt is the first account's alone): followed again, by their parts,
    /// until every account's has. When to look again.
    parts_wait: std::collections::HashSet<i64>,
    parts_due: Option<f64>,
    /// How often each has been looked at again on the clock: it backs off (2, 4, 8 … 60 s) and
    /// after eight goes is looked at only when an account changes.
    parts_tries: HashMap<i64, u32>,
    /// What a bulk action did, by op ("Archived", "Labeled Projects"), and where what an
    /// account's server didn't take is now: the words when only some of it happened.
    op_done: HashMap<i64, (String, crate::words::Left)>,
    /// Conversations with a draft, and new-message drafts as (id, label).
    drafts: Vec<Key>,
    new_drafts: Vec<(String, String)>,
    unclear: Vec<(u64, String, bool)>,
    /// Names and addresses seen in conversations read this run.
    people: Vec<(String, String)>,
    /// Addresses the impostor guard doubted on a message read this run (lowercased), and why in
    /// a few words: offered as a recipient, they come last and say so (W7).
    doubtful: Vec<(String, String)>,
    /// HTML messages the person asked to see as plain text.
    plain: Vec<String>,
    /// HTML messages whose remote images the person asked for.
    remote: Vec<String>,
    seq: u64,
    revs: Revisions,

    ready: bool,
    epoch: u64,
    round: u64,
    load: Option<Load>,
    list_busy: Option<u64>,
    want_more: bool,
    visible: Range<usize>,
    latest: u64,
    landing: Option<Landing>,
    want_dir: bool,
    dir_busy: bool,
    /// The last directory read failed (the store couldn't be read): the Mac's launch holds on
    /// "Checking your mail…" rather than look empty (native/launch.rs).
    dir_failed: bool,
    repair_now: RepairNow,
    want_reader: Option<(Key, bool, Option<String>)>,
    reader_busy: bool,
    /// Writer-worker side-effect for opening a conversation (pinning, eager hydrate, demo read
    /// mark, open_request), dispatched in parallel so the fast WAL reader never waits on it.
    want_open: Option<Key>,
    open_busy: bool,
    hydrate: Vec<(Key, String)>,
    /// Messages the reader shows in full whose text is still on its way: since when, and whether
    /// that has been long enough (`WAIT_SAYS`) for the reader to say it's coming.
    text_waits: HashMap<String, (f64, bool)>,
    /// The same for the earlier messages of a long conversation being fetched.
    earlier_wait: Option<(f64, bool)>,
    hydrating: Vec<(Key, String)>,
    acts: VecDeque<Act>,
    act_busy: bool,
    act_seq: u64,
    undos: VecDeque<i64>,
    undo_busy: bool,
    /// Actions whose Undo was pressed before the engine numbered them.
    undo_after: Vec<u64>,
    local: Vec<LocalEdit>,
    /// Conversations an Open marked read in the engine that no list has yet: with the list
    /// revision it was marked at, so a page read before the engine's own read keeps them read.
    open_reads: Vec<(Key, u64)>,
    /// A search page to ask for: the words, the scope, where it starts.
    want_find: Option<(String, String, Option<String>)>,
    find_busy: bool,
    /// The conversation closed; tell the engine.
    want_close: bool,
    /// Scopes to tell the engine are on screen, per account, and what it was last told.
    want_scopes: Vec<(String, String)>,
    scopes_sent: HashMap<String, String>,
    /// The rows last said to be in view (RowsInView), each IMAP account's, and the list rows
    /// they were read from: said again once the view leaves them or they change.
    rows_sent: HashMap<String, Vec<String>>,
    rows_window: Range<usize>,
    /// The right column, hidden by the person (it also hides in a narrow window).
    nav_hidden: bool,
    /// While the cursor moves, a preview shows what's on this computer and fetches nothing;
    /// once it has rested here (seconds on the frame clock), the preview fetches what's missing.
    preview_rests_at: Option<f64>,
    /// The default layout collects bundled mail into rows in its inbox (off by default).
    bundles: bool,
    finder: Option<Finder>,
    /// Searches the person opened a result from, newest first.
    recent: Vec<String>,
    /// "Go to date…": the binary search over the list's rows by offset (no index by month from
    /// the engine yet), and the row to show once it's found and held.
    probe: Option<Probe>,
    reveal_at: Option<usize>,
    /// The date bubble beside the scroll bar shows until then (a long jump through the list).
    bubble_until: f64,
    /// The engine's conversations per month (newest first) for a scope at a revision, and
    /// whether they're being asked for: the bubble names a month before its rows are here.
    months: Option<(String, u64, Vec<(i32, u8, usize)>)>,
    months_busy: bool,
    /// A whole-mailbox action waiting for the engine: the notice's words once it's recorded
    /// ("Archived 3,000"), and the verb for a failure line.
    all_done: HashMap<u64, String>,
    /// A hand-picked subset's one action: the list revision its except list was read at. It's
    /// sent at exactly that revision and never retried at a newer one (mail that arrived since
    /// isn't in its except list, so it would be acted on too).
    all_fixed: HashMap<u64, u64>,
    all_words: HashMap<u64, (String, &'static str)>,
    /// Changes taken from the engine's feed without reloading the list (for the scale table).
    patched: u64,
    /// An action on everything picked in the demo, waiting for every row to be held.
    /// New label… or Rename…: the account (and the label being renamed, with its name) the
    /// command menu's words are for.
    label_for: Option<(String, Option<(String, String)>)>,
    /// What each label change's Undo says once done, by the engine's undo id, and for a label
    /// made, its account and id (Undo leaves it first when it's in view).
    label_undone: Vec<(i64, String, Option<(String, String)>)>,
    /// Rows being dragged toward the sidebar.
    row_drag: Option<RowDrag>,
    /// This press became a drag: its release isn't also a click on the row.
    dragged: bool,
    /// The conversation a Label… or Move to… from a right-click on an unpicked row is for, while
    /// the command menu it opened is up.
    alone_target: Option<Key>,
    /// What the cursor was on when the command menu opened.
    command_target: Option<String>,
    /// Conversations the app itself is taking out of the list (a draft sent or discarded): their
    /// going is never "elsewhere".
    own_leaving: HashMap<Key, f64>,
    /// Every search result is being picked, page by page ("Select all 617 results").
    find_pick_all: bool,
    /// Every row of the mailbox is held for a picked subset's one action (its except list).
    hold_all: bool,
    /// (And whether nothing stays picked after it: the sidebar's Mark All as Read.)
    bulk_when_held: Option<(pick::Bulk, bool)>,
    /// The sidebar's labels: which nested ones are open, whether every label shows, and the
    /// labels the person went to lately (newest first), kept between runs.
    labels: LabelFold,
    /// The Drafts list, as the engine last listed it.
    draft_rows: Vec<inbox_api::DraftRow>,
    /// Account drafts (account, entry) continued here and then discarded: their cards stay
    /// hidden until the account's copy is deleted, so a discarded draft doesn't come back.
    set_aside: std::collections::HashSet<(String, String)>,
    want_draft_rows: bool,
    draft_rows_busy: bool,
    /// Messages on their way, from the outbox.
    sending: Vec<Sending>,
    /// Drafts that came back from a send that didn't go, and why.
    failed: Vec<(String, String)>,
    /// Drafts deleted from the list, kept out of it while the engine catches up (and Undo can
    /// still bring them back).
    deleted: Vec<String>,
    /// The session's mail actions Z can take back, oldest first.
    history: Vec<Undoable>,
    /// What Z took back, newest last, for Redo; a new action clears it.
    redone: Vec<Undoable>,
    redoing: bool,
    /// The keys are moving the cursor: rows show no hover until the pointer moves again.
    keys_driving: bool,
    /// The point the pointer last moved to over a row: a row that slides under a still pointer
    /// doesn't take the cursor.
    hover_at: Option<[f32; 2]>,
    /// The pointer put the cursor where it is and still rests over the list: its row shows the
    /// cursor's fill, as the keys' cursor does (one highlight, never two).
    pointed: bool,
    /// When the keys last stepped to a conversation, and when the window last had a key.
    stepped_at: f64,
    /// The right column's person.
    who: person::Person,
    /// The attachment browser (browse.rs).
    browse: browse::Browse,
    /// The inbox last on screen: where a split's tab goes from a pinned label.
    home: MailScope,
    /// The first recipient of the message being written.
    writing_to: Option<(String, String)>,
    /// Where the cursor was when a conversation the list doesn't hold was opened (from the
    /// right column): back goes there.
    opened_from: Option<(Item, Key)>,
    /// The conversation being opened was chosen in the right column.
    beside: bool,
    /// The reply sent with the last send and mark done, and until when it's held.
    sent_done: Option<(u64, f64)>,
    /// What arrived pushed the cursor's row out of sight: the list goes to it.
    follow: bool,
    /// When the cursor last moved here.
    placed_at: f64,
    /// Steps asked for while the row an undo brings back was on its way.
    land_step: i32,
    /// Rows an Undo put back here at once, until the engine's list has them again (land).
    put_back: Vec<(Key, Taken)>,
    /// Tab held down: until when the list waits, and whether a tab's list is waiting for it.
    tab_hold: f64,
    tab_due: bool,
    /// Cached first page per (scope, inbox split tab) so split switches swap rows atomically on frame 0.
    split_cache: HashMap<(MailScope, &'static str), ListPage>,
    /// Sibling split currently being passively pre-warmed.
    warm_split_asking: Option<(MailScope, &'static str)>,
    /// True while processing Event::Hover so pointer sweeps don't hijack self.reader or thrash ahead.
    hovering: bool,
    /// The list's page on screen (strip.rs).
    page: String,
    /// The drawer lists every account's labels (G L with no account in view).
    all_labels: bool,
    /// When G was pressed (the first of its pair of keys).
    going_at: f64,
    key_at: f64,
    /// An open by the keys' step is being made: it shows and downloads, and reads nothing yet.
    stepping: bool,
    /// The Drafts list's cursor (its row index).
    draft_at: usize,
    /// The Scheduled place's cursor row, and whether its message is open (the keys in it).
    sched_at: usize,
    /// The scheduled message under the cursor, by its outbox id: kept when the order changes.
    sched_id: Option<u64>,
    /// Microsoft accounts (by account id) this app added: their sending is switched on by the same
    /// check as Google's (the engine calls them IMAP).
    microsoft: Vec<String>,
    sched_open: bool,
    /// How many were scheduled when last settled: one going closes the open one.
    sched_seen: usize,
    /// Conversations that arrived above what the person was looking at: "2 new".
    arrived: usize,
    /// The revision the act in flight was sent at.
    act_rev: u64,
    /// A reload for a change, waiting its turn (RELOAD_GAP); when the last one started.
    reload_due: Option<f64>,
    last_reload: f64,
    /// Until when an empty list gathers a first download's first rows (first_gather); whether it
    /// has (once a run).
    first_wait: Option<f64>,
    gathered: bool,
    /// An account whose first download just ended while the list here was still empty: the
    /// list says it's syncing (not Inbox zero) until it has been read again.
    first_coming: Option<String>,
    /// Messages a first download has brought so far: the rounds over, and the one running.
    first_count: (usize, usize),
    /// The list on screen landed while a first download ran: the next one keeps the cursor on
    /// the newest row as that download did, even if the download has ended by then.
    first_rows: bool,
    /// A refresh from the view was Stale: the next reads from the top.
    buffer_from_top: bool,
    /// After a move, the next refresh reads from here ("date:…", the first row in view by its
    /// date): rows' places are the other server's, so the view's place in this one's means nothing.
    move_anchor: Option<i64>,
    /// Lab output: the row a move's list was read from.
    pub moved_from: Option<usize>,
    /// When the last account change was answered (committed or Stale), for pump's wait.
    act_answered_at: f64,
    /// The whole-mailbox action in front was Stale once and goes again.
    all_stale: u8,
    /// New mail landed while the list was at its top: it stays there (App::poll scrolls).
    stick_top: bool,
    /// The verb before the command field ("Label as ", "Move to "), when L or V opened it.
    command_verb: String,
    /// The reader's links as the command menu opened (mail/links.rs).
    links: links::Here,
    /// A bulk action's changes still unanswered: (what it said, all, the ones waiting, how many
    /// failed, the last reason). When some fail, the notice says how many did and didn't.
    bulk_run: Vec<BulkRun>,
    /// Notices waiting for their turn (`present`), oldest first: one of each class.
    waiting: Vec<(NoticeClass, Waiting)>,
    /// The class of the notice up.
    notice_class: NoticeClass,
    /// The pointer is over the notice, or the keys are on its button: its time stands still.
    notice_hovered: bool,
    notice_focused: bool,
    /// Since when its time has stood still (None: running).
    notice_paused: Option<f64>,
    /// Accounts the person's actions needed since the app last asked (`take_used_accounts`).
    used_accounts: Vec<String>,
    /// The notice being raised is a late answer (`show_late_notice`).
    notice_late: bool,
    /// The notice whose held undo went into the history (`retire_held`).
    retired: Option<u64>,
    /// The notice being raised is the person's own (`compose_own_notice`).
    notice_own: bool,
    /// The label each labeling op added or took off, so its undo is followed as a change to it.
    op_labels: Vec<(i64, String)>,
    /// The person has done something in this place (a key, a click) since its list landed: a
    /// first download no longer moves the list to its newest.
    touched: bool,
    /// The open conversation left the list elsewhere: the row that took its place, which shows
    /// as the list's cursor and where J and K go from (2W2).
    gap: Option<Item>,
    /// Archives whose notice waits for the engine: where the row stays (Sent, Drafts, Starred,
    /// a Gmail label) the conversation may not be in the inbox at all, and the engine's
    /// NoChange means nothing happened, so nothing is said (W2). (act, kind, text, subject,
    /// selection before.)
    deferred: Vec<(u64, NoticeKind, String, Option<String>, Selection)>,
    /// Conversations picked to act on together (pick.rs), where picking began, whether the
    /// whole mailbox is being picked as its pages load, and a revision for the rows.
    picked: Vec<Key>,
    /// With everything picked, the ones let go (X).
    pick_except: Vec<Key>,
    /// Whole-mailbox actions waiting to go: (id, scope, action, except).
    /// Engine actions on many waiting to go: (id, scope, action, except, keys): the mailbox less
    /// except, or exactly keys.
    all_acts: VecDeque<(u64, String, MailAction, Vec<Key>, Option<Vec<Key>>)>,
    /// is_picked's set: (pick_rev, how many, the keys).
    picked_set: std::cell::RefCell<Option<(u64, usize, std::collections::HashSet<Key>)>>,
    /// The conversation the cursor was on when bundles came on (it may be inside a bundle
    /// now): where it goes back to when they go off.
    bundle_return: Option<Item>,
    pick_anchor: Option<Key>,
    /// The picks a Shift-J/K or Shift-click range is added to (those made before it, one by one).
    pick_base: Vec<Key>,
    pick_all: bool,
    pick_rev: u64,
    /// The clock as of the last step, for notices raised as a list lands.
    last_now: f64,
    /// "Remind me if no reply": the engine's, waiting and back (mail/followup.rs).
    followups: Vec<inbox_api::followup::FollowUp>,
    /// The band's words for the place whose list is still on screen while a new place's list is on
    /// its way (its title, tabs and scope): the band changes with the list, not a frame before it.
    held: Option<(String, Vec<strip::Tabbed>, MailScope)>,
    /// A place picked in the drawer whose list is the engine's answer: the drawer stays over the
    /// last place's rows until it lands (or until this time) and goes in that frame (N8).
    drawer_until: Option<f64>,
    /// Whether the place in `held` was a split inbox (the brief is over its list while it shows).
    held_splits: bool,
    /// Conversations waiting in Reminders, as the engine has them (app/reminders.rs).
    snoozes: Vec<inbox_api::Snooze>,
    snooze_rev: u64,
    /// Muted conversations and blocked senders: the engine's (mail/quiet.rs).
    quiet: inbox_api::quiet::Quiet,
    /// A question asked in the command menu, and its answer (know.rs).
    know: know::Know,
    /// Fresh sign-in mail across the inboxes, and what's been used of it (signin.rs).
    signins: signin::SignIns,
    /// Reply chips for the open conversation's newest message (chips.rs).
    chips: chips::Chips,
    /// Settings › Rules and the rule sheet (`rules`).
    rules: rules::Rules,
    /// The person's own splits' counts and undos (mail/splits.rs).
    own: splits::Own,
    /// Unsubscribing's ladder beyond each message's state (`unsub`).
    ladder: unsub::Ladder,
    /// Cleanup, on the list's place (`clean`).
    clean: clean::Clean,
    /// The screener (`screen`).
    screen: screen::Screen,
}

impl Mail {
    /// `synced`: when each account last finished a sync, as kept from earlier runs.
    pub fn new(settings: Settings, clock: LocalClock, synced: &HashMap<String, i64>) -> Mail {
        let view = settings.view();
        Mail {
            image_senders: None,
            opencode: OpenCodeState::default(),
            clock,
            dir: Dir::seeded(synced),
            list: List::default(),
            incoming: None,
            reader: Reader::default(),
            files: files::Files::default(),
            ahead: Ahead::default(),
            places: HashMap::new(),
            hydrate_failed: HashMap::new(),
            launch_read: None,
            shown_from: HashMap::new(),
            unsub: HashMap::new(),
            unsub_asks: Vec::new(),
            unsub_seen: HashMap::new(),
            allowed_now: Default::default(),
            travel: 1,
            settings,
            view,
            route: Route::default(),
            selection: Selection::Empty,
            overlay: Overlay::None,
            notice: Notice::None,
            reply: Reply::Closed,
            expanded: Vec::new(),
            folded: Vec::new(),
            quoted: Vec::new(),
            turn_originals: Vec::new(),
            turn_more: Vec::new(),
            turns_whole: false,
            code_open: Vec::new(),
            quote_checked: std::cell::RefCell::new(HashMap::new()),
            originals: Vec::new(),
            invite_answers: HashMap::new(),
            invite_changing: Vec::new(),
            invite_original: Vec::new(),
            invite_facts: HashMap::new(),
            invite_asked: Vec::new(),
            invite_retry: Vec::new(),
            invite_taken_back: Vec::new(),
            invite_pending: Vec::new(),
            failing_fetch: Vec::new(),
            invite_unseen: HashMap::new(),
            invite_mail: HashMap::new(),
            sent_files: Vec::new(),
            invite_seen: HashMap::new(),
            file_note: None,
            file_ask: None,
            file_trusted: std::collections::HashSet::new(),
            details: Vec::new(),
            runs: Vec::new(),
            reply_to: None,
            mail_ops: Vec::new(),
            mail_op_ids: Vec::new(),
            ops_elsewhere: HashMap::new(),
            moved_list: false,
            catching_up: (Vec::new(), None),
            receipt_busy: false,
            want_receipts: false,
            drafts: Vec::new(),
            new_drafts: Vec::new(),
            unclear: Vec::new(),
            people: Vec::new(),
            doubtful: Vec::new(),
            plain: Vec::new(),
            remote: Vec::new(),
            seq: 0,
            revs: Revisions::default(),
            ready: false,
            epoch: 1,
            round: 0,
            load: None,
            list_busy: None,
            want_more: false,
            visible: 0..0,
            latest: 0,
            landing: None,
            want_dir: false,
            dir_busy: false,
            dir_failed: false,
            repair_now: RepairNow::Done,
            want_reader: None,
            reader_busy: false,
            want_open: None,
            open_busy: false,
            hydrate: Vec::new(),
            text_waits: HashMap::new(),
            earlier_wait: None,
            hydrating: Vec::new(),
            acts: VecDeque::new(),
            act_busy: false,
            act_seq: 0,
            undos: VecDeque::new(),
            undo_busy: false,
            undo_after: Vec::new(),
            local: Vec::new(),
            open_reads: Vec::new(),
            want_find: None,
            find_busy: false,
            want_close: false,
            want_scopes: Vec::new(),
            scopes_sent: HashMap::new(),
            rows_sent: HashMap::new(),
            rows_window: 0..0,
            nav_hidden: false,
            preview_rests_at: None,
            bundles: false,
            finder: None,
            recent: Vec::new(),
            bulk_when_held: None,
            hold_all: false,
            find_pick_all: false,
            own_leaving: HashMap::new(),
            alone_target: None,
            command_target: None,
            row_drag: None,
            label_for: None,
            label_undone: Vec::new(),
            dragged: false,
            patched: 0,
            probe: None,
            all_done: HashMap::new(),
            all_fixed: HashMap::new(),
            want_sums: Vec::new(),
            sum_busy: false,
            bulk_ops: Default::default(),
            sum_verbs: HashMap::new(),
            sum_fallback: HashMap::new(),
            op_keys: HashMap::new(),
            halved: Default::default(),
            quiet_undos: Default::default(),
            parts_wait: Default::default(),
            parts_due: None,
            parts_tries: HashMap::new(),
            op_done: HashMap::new(),
            all_words: HashMap::new(),
            reveal_at: None,
            bubble_until: 0.0,
            months: None,
            months_busy: false,
            labels: LabelFold::default(),
            draft_rows: Vec::new(),
            set_aside: std::collections::HashSet::new(),
            want_draft_rows: false,
            draft_rows_busy: false,
            sending: Vec::new(),
            failed: Vec::new(),
            deleted: Vec::new(),
            history: Vec::new(),
            redone: Vec::new(),
            redoing: false,
            keys_driving: false,
            hover_at: None,
            pointed: false,
            stepped_at: f64::NEG_INFINITY,
            who: person::Person::default(),
            browse: browse::Browse::default(),
            home: MailScope::Inboxes,
            writing_to: None,
            opened_from: None,
            beside: false,
            sent_done: None,
            all_labels: false,
            put_back: Vec::new(),
            tab_hold: f64::NEG_INFINITY,
            tab_due: false,
            split_cache: HashMap::new(),
            warm_split_asking: None,
            hovering: false,
            page: String::new(),
            land_step: 0,
            placed_at: f64::NEG_INFINITY,
            follow: false,
            going_at: f64::NEG_INFINITY,
            key_at: f64::NEG_INFINITY,
            stepping: false,
            draft_at: 0,
            sched_at: 0,
            sched_id: None,
            microsoft: Vec::new(),
            sched_open: false,
            sched_seen: 0,
            arrived: 0,
            act_rev: 0,
            reload_due: None,
            first_wait: None,
            gathered: false,
            first_coming: None,
            first_count: (0, 0),
            first_rows: false,
            last_reload: f64::NEG_INFINITY,
            buffer_from_top: false,
            move_anchor: None,
            moved_from: None,
            act_answered_at: f64::NEG_INFINITY,
            all_stale: 0,
            stick_top: false,
            command_verb: String::new(),
            links: links::Here::default(),
            bulk_run: Vec::new(),
            waiting: Vec::new(),
            notice_class: NoticeClass::Own,
            notice_hovered: false,
            notice_focused: false,
            notice_paused: None,
            used_accounts: Vec::new(),
            notice_late: false,
            retired: None,
            notice_own: false,
            op_labels: Vec::new(),
            touched: false,
            gap: None,
            deferred: Vec::new(),
            picked: Vec::new(),
            pick_except: Vec::new(),
            all_acts: VecDeque::new(),
            picked_set: std::cell::RefCell::new(None),
            bundle_return: None,
            pick_anchor: None,
            pick_base: Vec::new(),
            pick_all: false,
            pick_rev: 0,
            last_now: 0.0,
            followups: Vec::new(),
            snoozes: Vec::new(),
            snooze_rev: 0,
            held: None,
            drawer_until: None,
            held_splits: false,
            quiet: inbox_api::quiet::Quiet::default(),
            know: know::Know::default(),
            signins: signin::SignIns::default(),
            chips: chips::Chips::default(),
            rules: rules::Rules::default(),
            own: Default::default(),
            ladder: unsub::Ladder::default(),
            clean: clean::Clean::default(),
            screen: screen::Screen::default(),
        }
        .homed()
    }

    /// The route a new place starts with: the default layout lists every conversation, newest
    /// first by day, with no sections, bundles or cut-off.
    fn homed(mut self) -> Mail {
        self.route.all = self.plain();
        self
    }

    /// The default layout's list is the mailbox itself: every conversation, newest first.
    pub fn plain(&self) -> bool {
        self.view.spec.id == PresetId::Column
    }

    /// The default layout previews the cursor's conversation where the window has room beside
    /// the list (as Shelf does); moving the cursor doesn't open or mark anything.
    fn previews(&self) -> bool {
        self.shelved() || self.plain()
    }

    /// When the moving preview will have rested, for a wake.
    pub fn preview_due(&self) -> Option<f64> {
        self.preview_rests_at
    }
    /// Message `id`'s text has been on its way long enough to say so (its loading lines).
    pub fn waiting_long(&self, id: &str) -> bool {
        self.text_waits.get(id).is_some_and(|(_, long)| *long)
    }
    /// When a message waiting for its text will have waited long enough to say so, for a wake.
    pub fn waiting_due(&self) -> Option<f64> {
        self.text_waits.values().chain(self.earlier_wait.iter()).filter(|(_, long)| !long).map(|(t, _)| t + WAIT_SAYS).reduce(f64::min)
    }
    /// The messages above a long conversation's end are on their way ("N earlier messages").
    /// Said only once it has taken a moment (a local read lands in a frame or two).
    pub fn earlier_fetching(&self) -> bool {
        self.earlier_wait.is_some_and(|(_, long)| long)
    }
    fn earlier_asked(&self) -> bool {
        self.reader.asking_earlier || (self.reader.whole && (self.reader_busy || self.want_reader.is_some()))
    }
    /// Notes which shown messages wait for their text, and since when (from the tick).
    fn note_waiting(&mut self, now: f64) {
        let asked = self.earlier_asked();
        let was = self.earlier_wait;
        self.earlier_wait = match (asked, self.earlier_wait) {
            (false, _) => None,
            (true, None) => Some((now, false)),
            (true, Some((since, _))) => Some((since, now - since >= WAIT_SAYS)),
        };
        if was.map(|w| w.1) != self.earlier_wait.map(|w| w.1) {
            self.revs.reader += 1;
        }
        let Some(page) = self.reader.page.as_ref() else {
            self.text_waits.clear();
            return;
        };
        let account = page.key.account.clone();
        let unreachable = self.unreachable(&account);
        let now_waiting: Vec<String> = (0..page.messages.len())
            .filter(|&i| self.shows_in_full(page, i))
            .map(|i| &page.messages[i])
            .filter(|m| matches!(m.content, ContentState::NotLoaded | ContentState::Loading) && m.header.fetchable && !unreachable && self.download_failed(&m.header.id).is_none())
            .map(|m| m.header.id.clone())
            .collect();
        let before = self.text_waits.len();
        self.text_waits.retain(|id, _| now_waiting.contains(id));
        let mut changed = before != self.text_waits.len();
        for id in now_waiting {
            self.text_waits.entry(id).or_insert((now, false));
        }
        for (since, long) in self.text_waits.values_mut() {
            if !*long && now - *since >= WAIT_SAYS {
                *long = true;
                changed = true;
            }
        }
        if changed {
            self.revs.reader += 1;
        }
    }

    /// A new place's list is on its way: what's on screen is the last place's.
    pub fn arriving(&self) -> bool {
        matches!(self.load, Some(Load { kind: LoadKind::Replace, .. }))
    }

    /// The last place's band (title, tabs, scope) while its list is still the one on screen.
    fn held_band(&self) -> Option<&(String, Vec<strip::Tabbed>, MailScope)> {
        self.held.as_ref().filter(|_| self.arriving())
    }

    /// The scope the band speaks for: the place whose list is on screen.
    pub fn band_scope(&self) -> &MailScope {
        self.held_band().map_or(&self.route.scope, |(.., scope)| scope)
    }

    /// The unread count beside the band's place name: none for Sent and Drafts.
    pub fn band_unread(&self) -> usize {
        // A first inbox on its way: its count comes with its rows, in the same frame.
        if self.list.total() == 0 && (self.first_coming.is_some() || (self.downloading() && self.inbox_here())) {
            return 0;
        }
        let scope = self.band_scope();
        let quiet = matches!(scope, MailScope::Mailbox(id) if self.dir.mailbox(id).is_some_and(|b| matches!(dir::Role::of(&b.role), dir::Role::Sent | dir::Role::Drafts)));
        if quiet { 0 } else { self.dir.shown_unread(scope) }
    }

    /// Search in the list pane, while it's open.
    pub fn finder(&self) -> Option<&Finder> {
        self.finder.as_ref()
    }
    pub fn recent(&self) -> &[String] {
        &self.recent
    }
    pub fn set_recent(&mut self, recent: Vec<String>) {
        self.recent = recent;
    }
    pub fn labels(&self) -> &LabelFold {
        &self.labels
    }
    pub fn set_labels(&mut self, labels: LabelFold) {
        if self.labels != labels {
            self.labels = labels;
            self.revs.list += 1;
        }
    }

    /// Where the open conversation sits, where the mailbox's list can't say: among search's
    /// results while search is open (1-based, how many match), or, once it left the list
    /// elsewhere, at the row that took its place.
    pub fn search_position(&self) -> Option<(usize, usize)> {
        if let Some(gap) = &self.gap
            && let Some(at) = self.list.items().iter().position(|x| x == gap)
        {
            // Counted as the band counts the list: the engine's count once it has one, else the
            // loaded conversations and the rows still to page in.
            let n = self.list.items().iter().filter(|i| matches!(i, Item::Thread(_))).count();
            let rest = n + self.list.total() - self.list.end();
            let total = if self.list.count.total >= n { self.list.count.total } else { rest };
            return Some((at + 1, total));
        }
        let f = self.finder.as_ref()?;
        let open = self.open_key()?;
        let at = self.found_hits().iter().position(|h| h.row.key == *open)?;
        Some((at + 1, f.total.max(f.hits.len())))
    }

    /// Search is open with words: its results are the list.
    pub fn searching(&self) -> bool {
        self.finder.as_ref().is_some_and(|f| !f.query.trim().is_empty())
    }

    /// The key of the results' rows' list: stable across search-as-you-type refinements so
    /// Rune reconciles matching rows in place (Effect::FindTop resets scroll to 0).
    pub fn found_key(&self) -> String {
        match self.finder.as_ref().and_then(|f| f.split.as_deref()) {
            Some(split) => format!("find-rows-split-{split}"),
            None => "find-rows-search".to_owned(),
        }
    }

    /// The row that took the open conversation's place when it left the list elsewhere.
    pub fn gap(&self) -> Option<&Item> {
        self.gap.as_ref()
    }

    /// Search's field has the keys (the results' cursor shows no keys bar).
    pub fn typing_search(&self) -> bool {
        self.finder.as_ref().is_some_and(|f| f.in_field)
    }

    /// The row "Go to date…" found: read there (a jump: nothing between is loaded), then the
    /// cursor goes to it.
    fn go_to_row(&mut self, at: usize, fx: &mut Effects) {
        self.reveal_at = Some(at);
        if self.list.row(at).is_some() {
            self.reveal_found(fx);
        } else {
            self.visible = at..at + 1;
            self.want_more = true;
        }
        self.bubble_until = self.last_now + 1.0;
    }

    fn reveal_found(&mut self, fx: &mut Effects) {
        let Some(at) = self.reveal_at else { return };
        let item = (at..self.list.end().max(at)).find_map(|i| self.list.row(i).and_then(row_item));
        if let Some(item) = item {
            self.reveal_at = None;
            fx.push(Effect::Reveal(item_key(&item)));
            self.set_selection(Selection::Cursor(item));
            fx.push(Effect::Focus(FocusTarget::List));
        }
    }

    /// "Go to date…" is looking (for the command menu's status).
    pub fn going_to(&self) -> Option<&str> {
        self.probe.as_ref().map(|p| p.label.as_str())
    }

    /// The date bubble's words and where it sits (0 at the list's top, 1 at its end), while
    /// it shows: the month of the first conversation in view, or of the nearest one held.
    pub fn date_bubble(&self) -> Option<(String, f32)> {
        if self.last_now >= self.bubble_until || self.finder.is_some() {
            return None;
        }
        let total = self.list.total().max(1);
        let at = self.visible.start;
        let date = (at..self.list.end().max(at)).chain((self.list.lo()..at).rev()).find_map(|i| match self.list.row(i) {
            Some(Row::Thread(s)) => Some(s.facts.date),
            _ => None,
        });
        // Not held yet: the month from the engine's counts per month at that place (rows and
        // conversations differ by the day headings: close enough for a bubble).
        let words = date.map(|d| self.clock.month_heading(d)).or_else(|| self.month_at(at)).unwrap_or_else(|| "…".to_owned());
        Some((words, at as f32 / total as f32))
    }

    /// The month of the conversation about `at` rows down, from MonthCounts.
    fn month_at(&self, at: usize) -> Option<String> {
        let (scope, _, months) = self.months.as_ref()?;
        if *scope != self.scope_id() {
            return None;
        }
        let mut seen = 0;
        let &(y, mo, _) = months.iter().find(|(_, _, n)| {
            seen += n;
            seen > at
        }).or(months.last())?;
        let ms = jiff::civil::Date::new(y as i16, mo as i8, 15).ok()?.to_zoned(inbox_core::time::zone()).ok()?.timestamp().as_millisecond();
        Some(self.clock.month_heading(ms))
    }

    /// The mailbox in view as the engine names it.
    fn scope_id(&self) -> String {
        self.route.scope.mailbox_id().to_owned()
    }

    /// When the date bubble is next to go (for the app's wake).
    pub fn bubble_wake(&self) -> Option<f64> {
        (self.bubble_until > self.last_now).then_some(self.bubble_until)
    }

    /// New label… or Rename…: the account and the label the command menu's words are for.
    pub fn label_for(&self) -> Option<&(String, Option<(String, String)>)> {
        self.label_for.as_ref()
    }

    /// The one conversation a Label… or Move to… from a right-click is for, while its menu is up.
    pub fn alone_target(&self) -> Option<&Key> {
        self.alone_target.as_ref()
    }

    /// Close whatever sheet or menu is open, back to the mail (not to Settings under it).
    pub fn close_overlays(&mut self) {
        self.set_overlay(Overlay::None);
    }

    /// The time of the last step (the app's clock), for what the app starts outside a frame.
    pub fn last_now(&self) -> f64 {
        self.last_now
    }

    /// Rows being dragged, if any.
    pub fn row_drag(&self) -> Option<&RowDrag> {
        self.row_drag.as_ref()
    }

    /// What dropping `drag` on sidebar entry `n` does, or None where it can't go: a label or
    /// folder of the conversations' own account (Move to it), an account's inbox (back to it),
    /// Archive or All mail (archive), Trash (delete). Never the mailbox in view.
    pub fn drop_event(&self, drag: &RowDrag, n: usize) -> Option<Event> {
        use dir::Role;
        let entries = self.switcher_entries();
        let e = entries.get(n)?;
        if e.scope == self.route.scope {
            return None;
        }
        let keys: Vec<Key> = match &drag.one {
            Some(k) => vec![k.clone()],
            None => self.picked.clone(),
        };
        let one_account = |acct: &str| !keys.is_empty() && keys.iter().all(|k| k.account == acct);
        let moves = keys.iter().all(|k| { let r = self.rights(k); r.label || r.move_to });
        match e.role? {
            Role::Trash => keys.iter().any(|k| self.rights(k).trash).then_some(Event::Delete),
            Role::Archive | Role::All => keys.iter().any(|k| self.rights(k).archive).then_some(Event::Archive),
            Role::Other | Role::Inbox => {
                let id = match &e.scope {
                    MailScope::Mailbox(id) => id.as_str().to_owned(),
                    _ => return None,
                };
                let b = self.dir.mailbox(&m::MailboxId::new(id.clone()))?;
                let a = self.dir.account(&b.account)?;
                let can = moves && one_account(&b.account) && (a.write_rights.labels.contains(&id) || a.write_rights.folders.contains(&id));
                can.then_some(Event::MoveTo(id))
            }
            _ => None,
        }
    }

    /// Whether every change in `feed` falls below the rows held: dated before the oldest of them
    /// (now and before), and none of them a conversation held here. Then nothing on screen or in
    /// read-ahead moves.
    fn beyond_held(&self, feed: &inbox_api::ChangeFeed) -> bool {
        let oldest = self.list.held().iter().rev().find_map(|r| match r {
            Row::Thread(s) => Some(s.facts.date),
            _ => None,
        });
        let Some(oldest) = oldest else { return false };
        // A conversation taken out here and not yet answered: the reload settles the count.
        if feed.changes.iter().any(|c| self.list.removed.contains(&c.key)) {
            return false;
        }
        feed.changes.iter().all(|c| {
            c.date_ms.is_none_or(|d| d < oldest) && c.old_date_ms.is_none_or(|d| d < oldest) && (c.date_ms.is_some() || c.old_date_ms.is_some()) && self.list.position(&Item::Thread(c.key.clone())).is_none()
        })
    }

    /// Whether every change in `feed` can be taken without reading the list again: a row held
    /// that changed where it is (its new row in the feed), or a change below the rows held.
    /// Not the app's own row on its way out, nor anything that moves among the rows held.
    fn patchable(&self, feed: &inbox_api::ChangeFeed) -> bool {
        let oldest = self.list.held().iter().rev().find_map(|r| match r {
            Row::Thread(s) => Some(s.facts.date),
            _ => None,
        });
        let Some(oldest) = oldest else { return false };
        feed.changes.iter().all(|c| {
            if self.list.removed.contains(&c.key) {
                return false;
            }
            let held = self.list.position(&Item::Thread(c.key.clone())).is_some();
            match c.kind {
                inbox_api::RowChangeKind::Changed if held => feed.rows.iter().any(|r| r.key == c.key),
                _ if held => false,
                _ => c.date_ms.is_none_or(|d| d < oldest) && c.old_date_ms.is_none_or(|d| d < oldest) && (c.date_ms.is_some() || c.old_date_ms.is_some()),
            }
        })
    }

    /// The held rows that changed in place take their new facts from the feed; the app's own
    /// changes still on their way stay shown over them. How many were patched.
    fn patch_rows(&mut self, feed: &inbox_api::ChangeFeed) -> usize {
        let mut n = 0;
        // The app's own changes the feed already has (answered, older than it) go, as a reload
        // would drop them: re-applied, they'd hide what changed elsewhere since.
        let now = self.last_now;
        self.local.retain(|e| e.keeps(feed.revision, |k| feed.rows.iter().any(|r| r.key == *k), now));
        if self.local.iter().any(|e| e.answered && feed.revision > e.revision) {
            self.schedule_reload();
        }
        self.list.begin_batch();
        for c in feed.changes.iter().filter(|c| c.kind == inbox_api::RowChangeKind::Changed) {
            let Some(row) = feed.rows.iter().find(|r| r.key == c.key) else { continue };
            if let Some(s) = self.list.summary_mut(&c.key) {
                *s = row.clone();
                n += 1;
            }
            let mine: Vec<LocalEdit> = self.local.iter().filter(|e| matches!(&e.target, Target::Thread(k) if *k == c.key)).cloned().collect();
            for e in &mine {
                self.list.apply(e);
            }
        }
        self.list.end_batch();
        self.list.version = self.list.version.wrapping_add(1);
        self.revs.list += 1;
        n
    }

    /// How many change notices were taken without reloading the list.
    pub fn patched(&self) -> u64 {
        self.patched
    }

    /// The engine's name for the mailbox in view.
    fn scope_string(&self) -> String {
        self.route.scope.mailbox_id().to_owned()
    }

    /// Where search looks: the mailbox in view, or everywhere but Spam and Trash.
    fn find_scope(&self) -> String {
        // Scheduled has no mail of the engine's to look in: search there looks everywhere.
        if self.finder.as_ref().is_some_and(|f| f.split.is_some()) {
            format!("{}{}", inbox_api::SPLIT_SCOPE, self.scope_string())
        } else if self.finder.as_ref().is_some_and(|f| f.everywhere) || self.in_scheduled() {
            "@live".to_owned()
        } else {
            self.scope_string()
        }
    }

    /// The labels in: takes, as the sidebar names them.
    pub fn label_names(&self) -> Vec<String> {
        let mut out: Vec<String> = self.dir.boxes.iter().filter(|b| !b.hidden && dir::Role::of(&b.role) == dir::Role::Other).map(|b| b.name.clone()).collect();
        out.sort_by_key(|n| n.to_lowercase());
        out.dedup();
        out
    }

    /// What the token being typed in search could become (see `find::suggestions`).
    pub fn find_suggestions(&self) -> Option<find::Suggestions> {
        let f = self.finder.as_ref()?;
        if f.hushed.as_deref() == Some(f.query.as_str()) {
            return None;
        }
        find::suggestions(&f.query, &self.people, &self.label_names()).or_else(|| self.natural_suggestion(&f.query))
    }

    /// Who the words name (people and organisations), shown above the results: none while a
    /// suggestion for the token being typed is open (it takes that room).
    pub fn find_entities(&self) -> &[inbox_api::EntityHit] {
        let Some(f) = &self.finder else { return &[] };
        if f.split.is_some() || f.query.trim().is_empty() || f.answered.is_empty() || self.find_suggestions().is_some() {
            return &[];
        }
        &f.entities
    }

    /// The entity highlighted from the field, while the entities show.
    pub fn find_entity_pick(&self) -> Option<usize> {
        if self.find_entities().is_empty() {
            return None;
        }
        self.finder.as_ref().and_then(|f| f.entity_pick)
    }

    /// The search words the engine would quietly ignore, and why.
    pub fn find_problems(&self) -> find::Problems {
        let Some(f) = &self.finder else { return Vec::new() };
        let labels: Vec<String> = self.label_names().iter().map(|l| l.to_lowercase()).collect();
        find::problems(&f.query, &labels)
    }

    /// Whether a match belongs to the mailbox in view (search's "this mailbox").
    #[allow(dead_code)]
    fn in_scope(&self, s: &Summary) -> bool {
        let role_of = |id: &str| self.dir.boxes.iter().find(|b| b.id == id).map(|b| dir::Role::of(&b.role));
        match &self.route.scope {
            MailScope::Inboxes => s.mailboxes.iter().any(|b| role_of(b) == Some(dir::Role::Inbox)),
            MailScope::Starred => s.facts.starred,
            MailScope::Mailbox(id) => match self.dir.mailbox(id) {
                // A cross-account place: any account's mailbox with its role.
                Some(b) if b.account.is_empty() => {
                    let role = dir::Role::of(&b.role);
                    s.mailboxes.iter().any(|x| role_of(x) == Some(role))
                }
                _ => s.mailboxes.iter().any(|x| x == id.as_str()),
            },
        }
    }

    /// The matches the list pane shows: everywhere's, or this mailbox's.
    pub fn found(&self) -> Vec<&Summary> {
        self.found_hits().iter().map(|h| &h.row).collect()
    }
    /// The matches with where they matched.
    /// Search's rows as drawn: "Top results" over the first few, then the rest under their
    /// day headings (Today, Yesterday, then by month); `Hit(i)` is `found_hits()[i]`. Ranked
    /// results (best first, the engine's order) are under one heading, "Best matches".
    pub fn found_rows(&self) -> Vec<FoundRow> {
        let hits = self.found_hits();
        // Best first: the engine's order, under one heading where newest-first results have their
        // first day's, so the first row holds its place as typing turns one into the other.
        if self.finder.as_ref().is_some_and(|f| f.ranked) {
            return std::iter::once(FoundRow::Heading("Best matches".to_owned())).chain((0..hits.len()).map(FoundRow::Hit)).collect();
        }
        // The top results are the leading hits that were the first page's top ones.
        let top = self.finder.as_ref().map_or(0, |f| hits.iter().take_while(|h| f.top.contains(&h.row.key)).count());
        let mut out = Vec::with_capacity(hits.len() + 16);
        if top > 0 {
            out.push(FoundRow::Heading("Top results".to_owned()));
            out.extend((0..top).map(FoundRow::Hit));
        }
        let mut last: Option<String> = None;
        for (i, h) in hits.iter().enumerate().skip(top) {
            let words = self.day_heading(h.row.facts.date);
            if last.as_deref() != Some(words.as_str()) {
                out.push(FoundRow::Heading(words.clone()));
                last = Some(words);
            }
            out.push(FoundRow::Hit(i));
        }
        out
    }

    /// The heading a date falls under in search's results.
    fn day_heading(&self, ms: i64) -> String {
        let c = &self.clock;
        let today = c.start_of_day(c.now_ms);
        match c.start_of_day(ms) {
            d if d >= today => "Today".to_owned(),
            d if d >= c.day_start(c.now_ms, -1) => "Yesterday".to_owned(),
            _ => c.month_heading(ms),
        }
    }

    pub fn found_hits(&self) -> &[inbox_api::SearchHit] {
        match &self.finder {
            Some(f) if !f.query.trim().is_empty() => &f.hits,
            _ => &[],
        }
    }

    /// The rows the cursor steps through: the matches while searching, else the list's.
    fn cursor_items(&self) -> Vec<Item> {
        if self.finder.as_ref().is_some_and(|f| !f.query.trim().is_empty()) {
            return self.found().into_iter().map(|s| Item::Thread(s.key.clone())).collect();
        }
        self.list.items()
    }

    /// Bundled mail collects into rows in the default layout's inbox.
    pub fn bundles(&self) -> bool {
        self.bundles
    }
    pub fn set_bundles(&mut self, on: bool) {
        self.bundles = on;
        self.route.open = self.bundle_route_open();
    }

    /// Bundles that open by themselves: Newsletters isn't bundled yet (on Ryan's mail only 10
    /// of 16 it filed there were newsletters), so its rows always show in the list, after the
    /// day's other mail.
    fn bundle_route_open(&self) -> Vec<&'static str> {
        if self.bundles { vec!["newsletters"] } else { Vec::new() }
    }

    /// G was pressed a moment ago: the next letter says where to go.
    pub fn going(&self) -> bool {
        self.key_at - self.going_at < GO_SECS
    }

    /// The places G goes to, with their letters: the cross-account place where there is one,
    /// else the account's own; and the reminders, where an account keeps some.
    pub fn go_places(&self) -> Vec<(char, SwitchEntry)> {
        let mut out: Vec<(char, SwitchEntry)> = Vec::new();
        for e in self.switcher_entries() {
            if let Some(c) = e.role.and_then(commands::place_key)
                && !out.iter().any(|(k, _)| *k == c)
            {
                out.push((c, e));
            }
        }
        // The reminders' own label or folder, which the engine makes.
        if let Some(b) = self.dir.boxes.iter().find(|b| b.name == REMINDERS) {
            let e = out.first().map(|(_, e)| SwitchEntry { scope: MailScope::Mailbox(m::MailboxId::new(b.id.clone())), label: crate::words::REMINDERS.to_owned(), role: Some(dir::Role::Other), ..e.clone() });
            out.extend(e.map(|e| ('h', e)));
        }
        out
    }

    /// A conversation in its account's Spam.
    pub fn in_spam(&self, key: &Key) -> bool {
        let junk = |id: &str| self.dir.boxes.iter().any(|b| b.id == id && b.account == key.account && dir::Role::of(&b.role) == dir::Role::Junk);
        let here = matches!(&self.route.scope, MailScope::Mailbox(id) if self.finder.is_none() && self.dir.mailbox(id).is_some_and(|b| dir::Role::of(&b.role) == dir::Role::Junk));
        here || self.summary(key).is_some_and(|s| s.mailboxes.iter().any(|id| junk(id)))
    }

    /// A conversation in Trash, as listed there. (One with a deleted message among others is
    /// still wherever the others are.)
    pub fn in_trash(&self, key: &Key) -> bool {
        let here = matches!(&self.route.scope, MailScope::Mailbox(id) if self.dir.mailbox(id).is_some_and(|b| dir::Role::of(&b.role) == dir::Role::Trash));
        here && self.finder.as_ref().is_none_or(|f| !f.everywhere) && {
            let trash = |id: &str| self.dir.boxes.iter().any(|b| b.id == id && dir::Role::of(&b.role) == dir::Role::Trash);
            self.summary(key).is_none_or(|s| s.mailboxes.is_empty() || s.mailboxes.iter().any(|id| trash(id)))
        }
    }

    /// A conversation waiting in its account's Reminders, out of the inbox.
    pub fn in_reminders(&self, key: &Key) -> bool {
        let Some(id) = self.dir.boxes.iter().find(|b| b.account == key.account && b.name == REMINDERS).map(|b| &b.id) else { return false };
        self.summary(key).is_some_and(|s| s.mailboxes.contains(id) && !self.inbox_box(&key.account).is_some_and(|i| s.mailboxes.contains(&i)))
    }

    /// The engine's waiting reminders, for when each row's conversation comes back.
    pub fn set_snoozes(&mut self, all: Vec<inbox_api::Snooze>) {
        if self.snoozes != all {
            self.snoozes = all;
            self.snooze_rev += 1;
        }
    }

    /// Bumped whenever the waiting reminders change (for the rows' cache).
    pub fn snooze_rev(&self) -> u64 {
        self.snooze_rev
    }

    /// When a conversation waiting in Reminders comes back, while it waits.
    pub fn back_at(&self, key: &Key) -> Option<i64> {
        self.snoozes.iter().find(|z| z.a == key.account && z.conversation == key.id).map(|z| z.until_ms)
    }

    /// Reminders is the place on screen.
    fn reminders_here(&self) -> bool {
        matches!(&self.route.scope, MailScope::Mailbox(id) if self.dir.mailbox(id).is_some_and(|b| b.name == REMINDERS))
    }

    /// What a menu offers: marking it as spam (true), taking it back out (false), or neither.
    pub fn can_spam(&self, key: &Key) -> Option<bool> {
        let spam = !self.in_spam(key);
        self.spam_action(key, spam).map(|_| spam)
    }

    /// Marking a conversation as spam, or as not: the engine's own action, where its account can
    /// (Gmail's labels; a folder account's one Spam folder, and its inbox on the way back).
    fn spam_action(&self, key: &Key, spam: bool) -> Option<MailAction> {
        let a = self.dir.account(&key.account)?;
        let to = if spam { dir::Role::Junk } else { dir::Role::Inbox };
        let can = match a.info.kind.as_str() {
            "synthetic" => false,
            "google" => a.write_rights.archive.is_some(),
            _ => {
                let mut of = self.dir.boxes.iter().filter(|b| b.account == key.account && dir::Role::of(&b.role) == to);
                matches!((of.next(), of.next()), (Some(b), None) if a.write_rights.folders.contains(&b.id))
            }
        };
        can.then_some(MailAction::Spam(spam))
    }

    fn inbox_box(&self, account: &str) -> Option<String> {
        self.dir.boxes.iter().find(|b| b.account == account && dir::Role::of(&b.role) == dir::Role::Inbox).map(|b| b.id.clone())
    }

    /// A conversation out of the inbox that can go back in.
    pub fn can_unarchive(&self, key: &Key) -> bool {
        let Some(inbox) = self.inbox_box(&key.account) else { return false };
        let Some(s) = self.summary(key) else { return false };
        let r = self.rights(key);
        if self.in_reminders(key) {
            return r.archive;
        }
        if self.in_trash(key) && !self.dir.folders(&key.account) {
            return self.dir.rights(&key.account).archive;
        }
        !s.mailboxes.contains(&inbox) && !matches!(self.route.scope, MailScope::Inboxes) && if self.dir.folders(&key.account) { r.move_to } else { r.archive }
    }

    /// Reminders need an account that can change its mail, and a conversation in its inbox.
    pub fn can_remind(&self, key: &Key) -> bool {
        let Some(inbox) = self.inbox_box(&key.account) else { return false };
        !self.is_demo(&key.account) && self.rights(key).archive && (self.in_reminders(key) || self.summary(key).is_some_and(|s| s.mailboxes.contains(&inbox)))
    }

    /// Where Z's history has this conversation's own Done (in Trash, its delete), alone.
    fn taken_out(&self, key: &Key) -> Option<usize> {
        let trash = self.in_trash(key);
        self.history.iter().rposition(|u| matches!(&u.again, Some(Act { target: Target::Thread(k), edit: e, .. }) if k == key && (if trash { matches!(e, Edit::Trash) } else { matches!(e, Edit::Archive) })) && u.group.is_empty() && matches!(u.undo, UndoRef::Ready(_)))
    }

    /// The default layout's inbox with bundles on: the engine's day-by-day list with bundle rows
    /// (Shelf's), every other mailbox stays the plain list.
    fn bundled_here(&self) -> bool {
        self.plain() && self.bundles && self.route.stack.is_none() && match &self.route.scope {
            MailScope::Inboxes => true,
            MailScope::Mailbox(id) => self.dir.mailbox(id).is_some_and(|b| dir::Role::of(&b.role) == dir::Role::Inbox),
            MailScope::Starred => false,
        }
    }

    /// The list on screen is an inbox in its splits (Important, Other), one at a time.
    pub fn splits_here(&self) -> bool {
        self.plain() && !self.bundles && self.route.stack.is_none() && match &self.route.scope {
            MailScope::Inboxes => true,
            MailScope::Mailbox(id) => self.dir.mailbox(id).is_some_and(|b| dir::Role::of(&b.role) == dir::Role::Inbox),
            MailScope::Starred => false,
        }
    }

    /// Whether the list on screen is a split inbox's: the last place's while its list is still
    /// the one shown (Mail::held), so the brief over it goes and comes with the list (N8).
    fn splits_on_screen(&self) -> bool {
        if self.held_band().is_some() { self.held_splits } else { self.splits_here() }
    }

    /// The splits in sight, in order: those that hold anything, and the one on screen, with the
    /// engine's counts.
    pub fn splits(&self) -> Vec<Split> {
        if !self.splits_here() {
            return Vec::new();
        }
        let active = self.list.active_tab;
        let shown = |s: &&Section| s.count.total > 0 || Some(s.id) == active;
        let of = |s: &Section| Split { id: s.id, name: s.name, active: Some(s.id) == active, count: if Some(s.id) == active { self.list.less(&s.count) } else { s.count.clone() } };
        // An inbox with nothing in it is a place, not a split.
        if active.is_none() || self.list.sections.iter().all(|s| s.count.total == 0) { Vec::new() } else { self.list.sections.iter().filter(shown).map(of).collect() }
    }

    /// The name of the list on screen: the split's, or the place's.
    pub fn list_name(&self) -> String {
        if let Some(s) = self.split_shown() {
            return s.name.clone();
        }
        match self.splits().into_iter().find(|s| s.active) {
            Some(s) => s.name.to_owned(),
            None => self.title(),
        }
    }

    /// The Drafts mailbox is on screen: the list is the drafts themselves (DraftRows).
    pub fn in_drafts(&self) -> bool {
        self.plain() && matches!(&self.route.scope, MailScope::Mailbox(id) if self.dir.mailbox(id).is_some_and(|b| dir::Role::of(&b.role) == dir::Role::Drafts))
    }
    /// The Sent mailbox (one account's or every account's) is on screen.
    pub fn in_sent(&self) -> bool {
        matches!(&self.route.scope, MailScope::Mailbox(id) if self.dir.mailbox(id).is_some_and(|b| dir::Role::of(&b.role) == dir::Role::Sent))
    }
    /// The Scheduled place is on screen: the app's own, shown only while something is scheduled.
    pub fn in_scheduled(&self) -> bool {
        matches!(&self.route.scope, MailScope::Mailbox(id) if id.as_str() == SCHEDULED_PLACE)
    }
    /// Messages waiting for their time, soonest first.
    pub fn scheduled(&self) -> Vec<&Sending> {
        let mut out: Vec<&Sending> = self.sending.iter().filter(|s| s.state == SendingState::Scheduled).collect();
        out.sort_by_key(|s| (s.at_ms.unwrap_or(i64::MAX), s.id));
        out
    }
    /// The Scheduled place's cursor row.
    pub fn sched_at(&self) -> usize {
        let list = self.scheduled();
        if let Some(id) = self.sched_id
            && let Some(at) = list.iter().position(|s| s.id == id)
        {
            return at;
        }
        self.sched_at.min(list.len().saturating_sub(1))
    }
    /// The Microsoft accounts this app added (by account id).
    pub fn set_microsoft(&mut self, ids: Vec<String>) {
        self.microsoft = ids;
    }
    /// A Microsoft account this app added (the engine calls it IMAP).
    pub fn is_microsoft(&self, id: &str) -> bool {
        self.microsoft.iter().any(|x| x == id)
    }
    /// The cursor's scheduled message is open, the keys in it.
    pub fn sched_open(&self) -> bool {
        self.sched_open && self.in_scheduled()
    }
    /// After the messages on their way change: the Scheduled place goes once nothing is
    /// scheduled (the person in it lands in the inbox, unless they're writing), and a message
    /// open there that went or came back closes.
    pub fn settle_scheduled(&mut self) -> Effects {
        let mut fx = Vec::new();
        if !self.in_scheduled() {
            return fx;
        }
        // "Today" and "Tomorrow" by the clock now: Scheduled lands no list page to move it on.
        self.clock.now_ms = crate::compose::now_ms();
        let n = self.scheduled().len();
        let writing = self.composing_new() || self.reply != Reply::Closed || matches!(self.selection, Selection::Reading { .. });
        if n == 0 && !writing {
            self.set_route(Route { scope: MailScope::Inboxes, stack: None, all: self.plain(), more: false, ..self.route.clone() }, &mut fx);
        } else if self.sched_seen > n && self.sched_open {
            self.sched_open = false;
            fx.push(Effect::Focus(FocusTarget::List));
        }
        if self.sched_seen != n {
            self.sched_seen = n;
            self.revs.list += 1;
        }
        fx
    }
    pub fn draft_rows(&self) -> &[inbox_api::DraftRow] {
        &self.draft_rows
    }
    /// Hides (or, on Undo, shows again) the card of an account draft whose continuation was
    /// discarded here.
    pub fn set_draft_aside(&mut self, account: &str, entry: &str, aside: bool) {
        let k = (account.to_owned(), entry.to_owned());
        if aside {
            self.set_aside.insert(k);
        } else {
            self.set_aside.remove(&k);
        }
    }
    /// Whether this account draft was discarded here (its card stays hidden).
    pub fn draft_set_aside(&self, account: &str, entry: &str) -> bool {
        self.set_aside.contains(&(account.to_owned(), entry.to_owned()))
    }
    /// The Drafts list's cursor row.
    /// The row of the conversation open from Drafts: the cursor's, else the first that's its.
    pub fn draft_open_at(&self) -> Option<usize> {
        let open = self.open_key()?;
        let its = |d: &inbox_api::DraftRow| d.account == open.account && d.conversation.as_deref() == Some(open.id.as_str());
        let at = self.draft_at();
        if self.draft_rows.get(at).is_some_and(its) { Some(at) } else { self.draft_rows.iter().position(its) }
    }
    pub fn draft_at(&self) -> usize {
        self.draft_at.min(self.draft_rows.len().saturating_sub(1))
    }
    /// Messages on their way.
    pub fn sending(&self) -> &[Sending] {
        &self.sending
    }
    /// A conversation's message on its way, if one is.
    pub fn sending_in(&self, key: &Key) -> Option<SendingState> {
        // A message that may not have gone outranks one on its way; a scheduled one is the least.
        self.sending.iter().filter(|s| s.thread.as_ref() == Some(key)).map(|s| s.state).max_by_key(|s| if *s == SendingState::Scheduled { 0 } else { *s as u8 + 1 })
    }
    /// Why a draft came back from sending, if it did.
    pub fn draft_failure(&self, id: &str) -> Option<&str> {
        self.failed.iter().find(|(d, _)| d == id).map(|(_, w)| w.as_str())
    }
    pub fn set_sending(&mut self, sending: Vec<Sending>) {
        if sending != self.sending {
            self.sending = sending;
            self.revs.list += 1;
        }
    }
    /// A send that didn't go came back as draft `id`.
    pub fn send_failed(&mut self, id: String, why: String) {
        self.failed.retain(|(d, _)| *d != id);
        self.failed.push((id, why));
        self.want_draft_rows = true;
        self.revs.list += 1;
    }

    /// The person hid the right column.
    pub fn nav_hidden(&self) -> bool {
        self.nav_hidden
    }

    /// The sidebar's state as kept between runs.
    pub fn set_nav_hidden(&mut self, hidden: bool) {
        self.nav_hidden = hidden;
    }

    /// The list's name: the mailbox's own ("Inbox", "Sent", a label), or a stack's.
    pub fn title(&self) -> String {
        if let Some((title, ..)) = self.held_band() {
            return title.clone();
        }
        if self.route.stack.is_some() || !self.plain() {
            return self.list.title.clone();
        }
        let dir = &self.dir;
        match &self.route.scope {
            MailScope::Inboxes if dir.accounts.len() > 1 => "All inboxes".into(),
            MailScope::Mailbox(id) if id.as_str() == SCHEDULED_PLACE => crate::words::SCHEDULED.into(),
            MailScope::Mailbox(id) => match dir.mailbox(id) {
                // An account's inbox by the account's name alone, as the sidebar names it ("jordan@…
                // inbox" crowded out its own unread count).
                Some(b) if dir::Role::of(&b.role) == dir::Role::Inbox && dir.accounts.len() > 1 => dir.account(&b.account).map_or("Inbox", |a| a.info.name.as_str()).to_owned(),
                // A nested label by its own name, as the sidebar shows it, not its raw path (W13).
                Some(b) if dir::Role::of(&b.role) == dir::Role::Other && b.name != REMINDERS && !b.leaf.trim().is_empty() => b.leaf.clone(),
                Some(b) => nav_name(b).to_owned(),
                None => "Inbox".into(),
            },
            other => dir.scope_title(other),
        }
    }

    // Reading the state.

    pub fn clock(&self) -> &LocalClock {
        &self.clock
    }
    pub fn directory(&self) -> &Dir {
        &self.dir
    }
    /// The last directory read failed.
    pub fn set_repair_now(&mut self, now: RepairNow) {
        if self.repair_now != now {
            self.repair_now = now;
            self.revs.dir += 1;
            // Repaired: the directory is read again (it says what was done).
            if now == RepairNow::Done {
                self.want_dir = true;
            }
        }
    }

    pub fn repair_now(&self) -> RepairNow {
        if self.dir.repairing { RepairNow::Repairing } else { self.repair_now }
    }

    pub fn directory_failed(&self) -> bool {
        self.dir_failed
    }
    pub fn list(&self) -> &List {
        &self.list
    }
    pub fn reader(&self) -> &Reader {
        &self.reader
    }
    pub fn settings(&self) -> &Settings {
        &self.settings
    }
    pub fn view(&self) -> &View {
        &self.view
    }
    pub fn route(&self) -> &Route {
        &self.route
    }
    pub fn selection(&self) -> &Selection {
        &self.selection
    }
    pub fn overlay(&self) -> &Overlay {
        &self.overlay
    }
    pub fn notice(&self) -> &Notice {
        &self.notice
    }
    pub fn reply(&self) -> &Reply {
        &self.reply
    }
    pub fn revisions(&self) -> Revisions {
        self.revs
    }
    /// The engine is ready and its first list has landed.
    pub fn ready(&self) -> bool {
        self.ready && self.list.revision > 0
    }
    /// Nothing is waiting on the engine.
    pub fn idle(&self) -> bool {
        self.load.is_none()
            && self.list_busy.is_none()
            && !self.want_dir
            && !self.dir_busy
            && self.want_reader.is_none()
            && !self.reader_busy
            && self.want_open.is_none()
            && !self.open_busy
            && self.acts.is_empty()
            && !self.act_busy
            && self.undos.is_empty()
            && !self.undo_busy
            && self.want_find.is_none()
            && !self.find_busy
            && !self.want_more
            && !self.want_close
            && self.want_scopes.is_empty()
    }

    /// A conversation's row, wherever the app has it: the list, the menu's search or the
    /// reader.
    pub fn summary(&self, key: &Key) -> Option<&Summary> {
        self.list
            .summary(key)
            .or_else(|| self.finder.as_ref().and_then(|f| f.hits.iter().map(|h| &h.row).find(|s| s.key == *key)))
            // The open conversation moved out of the list elsewhere (archived on the server): the
            // reader keeps what it last knew, so its title and actions stay.
            .or_else(|| self.reader.summary.as_ref().filter(|s| s.key == *key))
            .or_else(|| self.person_summary(key))
            .or_else(|| self.know_summary(key))
    }

    /// A name for an address that came without one: the same address with its name elsewhere in
    /// this conversation, else in mail read before.
    pub fn name_for(&self, address: &str) -> Option<String> {
        if let Some(page) = &self.reader.page {
            for m in page.messages.iter().rev() {
                let h = &m.header;
                if let Some(p) = std::iter::once(&h.from).chain(&h.to).chain(&h.cc).find(|p| p.address.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(address)) && !p.name.trim().is_empty() && !p.name.eq_ignore_ascii_case(address)) {
                    return Some(p.name.clone());
                }
            }
        }
        self.people.iter().find(|(n, a)| a.eq_ignore_ascii_case(address) && !n.trim().is_empty() && !n.eq_ignore_ascii_case(address)).map(|(n, _)| n.clone())
    }

    /// One of the person's own addresses (an account's address, or its sign-in name).
    /// The person's account an address belongs to: its own address, owner or a send-as address.
    pub fn own_account(&self, address: &str) -> Option<&inbox_api::Account> {
        self.dir.accounts.iter().find(|a| {
            a.info.address.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(address)) || a.info.owner.eq_ignore_ascii_case(address) || a.identities.iter().any(|i| i.address.eq_ignore_ascii_case(address))
        })
    }
    /// Whether one of the person's own addresses (an account's, a send-as identity's) is on this
    /// registrable domain ("ryan.ceo").
    pub fn owns_domain(&self, domain: &str, registrable: impl Fn(&str) -> String) -> bool {
        let on = |a: &str| a.rsplit_once('@').is_some_and(|(_, d)| registrable(d) == domain);
        self.dir.accounts.iter().any(|a| a.info.address.as_deref().is_some_and(on) || on(&a.info.owner) || a.identities.iter().any(|i| on(&i.address)))
    }
    /// The person's account an address is, seen from `account`'s conversation: that account
    /// whenever it owns the address in any form (its address, its sign-in name, a send-as
    /// identity); else an account whose own address or sign-in name it is before one that only
    /// sends as it.
    pub fn own_account_for(&self, address: &str, account: &str) -> Option<&inbox_api::Account> {
        let owns = |a: &inbox_api::Account| a.info.address.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(address)) || a.info.owner.eq_ignore_ascii_case(address);
        let sends = |a: &inbox_api::Account| a.identities.iter().any(|i| i.address.eq_ignore_ascii_case(address));
        let accts = &self.dir.accounts;
        accts.iter().find(|a| a.info.id == account && (owns(a) || sends(a))).or_else(|| accts.iter().find(|a| owns(a))).or_else(|| accts.iter().find(|a| sends(a)))
    }
    pub fn is_mine(&self, address: &str) -> bool {
        self.dir.accounts.iter().any(|a| a.info.address.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(address)) || a.info.owner.eq_ignore_ascii_case(address))
    }

    /// What may be done to a conversation's mail.
    pub fn rights(&self, key: &Key) -> Rights {
        let mut r = self.dir.rights(&key.account);
        // Where it is says what's true of it there (the engine refuses the rest): mail in Trash is
        // deleted already, and on Gmail neither Trash nor Spam is let go of by Done (a folder
        // account's moves to its Archive from anywhere).
        let trash = self.in_trash(key);
        if trash || self.in_spam(key) {
            r.archive &= self.dir.folders(&key.account);
            r.trash &= !trash;
        }
        r
    }

    /// The one folder a folder account's conversation is in (round 18): its mailboxes but Sent
    /// and Drafts, where its copies of the person's own messages sit, so a reply sent from the
    /// inbox doesn't make it look filed twice; Sent only when that's all there is. None where
    /// it's in several (which holds the newest received message isn't a row fact yet) or for a
    /// Gmail conversation, which has labels.
    pub fn folder_of(&self, key: &Key) -> Option<String> {
        if !self.dir.folders(&key.account) {
            return None;
        }
        let s = self.summary(key)?;
        let role = |id: &str| self.dir.boxes.iter().find(|b| b.id == id).map_or(dir::Role::Other, |b| dir::Role::of(&b.role));
        let filed: Vec<&String> = s.mailboxes.iter().filter(|b| !matches!(role(b), dir::Role::Sent | dir::Role::Drafts | dir::Role::Starred)).collect();
        match filed.as_slice() {
            [one] => Some((*one).clone()),
            [] => s.mailboxes.iter().find(|b| role(b) == dir::Role::Sent).cloned(),
            _ => None,
        }
    }

    /// The conversation open in the reader.
    pub fn open_key(&self) -> Option<&Key> {
        match &self.selection {
            Selection::Reading { thread, .. } => Some(thread),
            _ => None,
        }
    }

    pub fn open_summary(&self) -> Option<&Summary> {
        self.open_key().and_then(|k| self.summary(k))
    }

    pub fn cursor(&self) -> Option<Item> {
        match &self.selection {
            Selection::Empty => None,
            Selection::Cursor(item) => Some(item.clone()),
            Selection::Reading { thread, .. } => Some(Item::Thread(thread.clone())),
        }
    }

    pub fn list_shown(&self) -> bool {
        !(matches!(self.selection, Selection::Reading { .. }) || self.reply == Reply::New)
    }

    pub fn list_focused(&self) -> bool {
        !matches!(self.selection, Selection::Reading { .. })
    }

    /// Whether message `index` prints whole: as the reader shows it, or every one when the
    /// person chose "Print all messages".
    /// A print still gathering its messages: how many are ready, of how many, and whether it's
    /// Print All.
    pub fn print_status(&self) -> Option<(usize, usize, bool)> {
        self.reader.printing?;
        self.reader.print_count.map(|(r, n)| (r, n, self.reader.print_all))
    }
    /// Print All Messages… is what's printing.
    pub fn printing_all(&self) -> bool {
        self.reader.print_all
    }

    pub fn prints_in_full(&self, page: &ReaderPage, index: usize) -> bool {
        self.reader.print_all || self.shows_in_full(page, index)
    }

    /// Quick Look for file `part` of message `message` when it's on this computer: the
    /// message's files that are here (attachments, in their order), so the panel's arrows step
    /// between them. None when the pressed one isn't here yet.
    fn quick_look(&self, message: &str, part: &str) -> Option<Effect> {
        let page = self.reader.page.as_ref()?;
        let m = page.messages.iter().find(|m| m.header.id == message)?;
        let mut parts: Vec<_> = m.header.attachments.iter().filter(|a| !a.inline).collect();
        parts.sort_by_cached_key(|a| files::part_order(&a.id));
        // What the pressed file's panel is: the system's, which draws the kinds it draws, or
        // Inbox's own for the rest (files::hand).
        let panel = m.header.attachments.iter().filter(|a| a.id == part).any(|a| match self.files.state(message, &a.id) {
            Some(files::State::Ready { path, detected, .. }) => files::hand(&a.name, &a.mime, detected.as_deref(), Some(path), true, false) == files::Hand::Look,
            _ => false,
        });
        let mut out = Vec::new();
        let mut at = None;
        for a in parts {
            if let Some(files::State::Ready { path, detected, .. }) = self.files.state(message, &a.id) {
                // Only what Quick Look may hold (files::hand): never web content, a shortcut or
                // Outlook's wrapper; the panel draws what it can, Inbox's own the rest.
                match files::hand(&a.name, &a.mime, detected.as_deref(), Some(path), true, false) {
                    files::Hand::Look => {}
                    files::Hand::Show if !panel => {}
                    _ => continue,
                }
                if a.id == part {
                    at = Some(out.len());
                }
                out.push((path.clone(), a.name.clone(), detected.clone().or(Some(a.mime.clone()))));
            }
        }
        // `part` as the reader keys where its row was drawn: "<message>/<part>".
        Some(Effect::QuickLook { files: out, at: at?, part: format!("{message}/{part}") })
    }

    pub fn is_expanded(&self, id: &str) -> bool {
        self.expanded.iter().any(|x| x == id)
    }

    /// Whether the reader shows a message in full rather than folded to a line: the newest once
    /// every header is in, the one the engine reads first, and any the person unfolded.
    pub fn shows_in_full(&self, page: &ReaderPage, index: usize) -> bool {
        let n = page.messages.len();
        let id = &page.messages[index].header.id;
        // The newest, the one read first, every unread one, and what the person unfolded.
        // What the person folded stays folded, whatever else would open it.
        !self.folded.contains(id) && (((page.total == n || self.reader.windowed) && index + 1 == n) || self.reader.focus.as_deref() == Some(id.as_str()) || self.was_unread(&page.messages[index]) || self.is_expanded(id))
    }
    /// The invitation message m carries, as far as it's known (mail/invite.rs): the engine's
    /// facts for a debug build's samples, else main's few (a title, a time, a place).
    pub fn invitation(&self, m: &ReaderMessage) -> Option<invite::Facts> {
        let file = m.header.attachments.iter().find(|a| invite::calendar_file(&a.mime, &a.name)).map(|a| a.name.as_str());
        // A calendar file someone only attached (no METHOD: nothing asked) is a file like any other.
        let asked = |f: &invite::Facts| !(f.kind == invite::Kind::Other && f.method.is_none());
        let engine = self.invite_facts.get(&m.header.id).and_then(|v| v.first().cloned());
        engine.or_else(|| file.and_then(invite::fixture)).filter(asked).or_else(|| m.header.invite.as_ref().map(|i| invite::Facts::from_header(&i.title, i.start, i.end, &i.location)))
    }
    /// The invitations for the same event in the open conversation's other messages, with
    /// whether each comes after m: the same UID, and the same occurrence (RECURRENCE-ID) or the
    /// whole series (a series-wide cancellation covers every occurrence).
    fn same_event(&self, m: &ReaderMessage, f: &invite::Facts) -> Vec<(bool, invite::Facts, bool)> {
        let Some(page) = self.reader.page.as_ref() else { return Vec::new() };
        if f.uid.is_empty() {
            return Vec::new();
        }
        let occurrence = |w: &Option<invite::When>| w.as_ref().map(|w| (w.utc_ms, w.wall.clone()));
        let at = page.messages.iter().position(|x| x.header.id == m.header.id).unwrap_or(0);
        page.messages
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != at)
            .filter_map(|(i, x)| {
                self.invitation(x)
                    .filter(|g| g.uid == f.uid && (occurrence(&g.recurrence_id) == occurrence(&f.recurrence_id) || (g.recurrence_id.is_none() && g.kind == invite::Kind::Cancellation)))
                    .map(|g| (i > at, g, x.from_me))
            })
            .collect()
    }
    /// What became of m's invitation later in the conversation, by the last message that changes
    /// it: cancelled, or changed (a newer request, or one at the same sequence that differs) —
    /// its answers go with the newer message.
    pub fn invitation_since(&self, m: &ReaderMessage, f: &invite::Facts) -> Option<invite::Kind> {
        let differs = |g: &invite::Facts| {
            let at = |x: &invite::Facts| (x.start.as_ref().map(|w| w.utc_ms), x.end.as_ref().map(|w| w.utc_ms), x.location.clone(), x.summary.clone(), x.all_day);
            at(g) != at(f) || g.kind != f.kind
        };
        self.same_event(m, f)
            .into_iter()
            .filter(|(later, g, _)| *later && g.kind != invite::Kind::Reply)
            .filter_map(|(_, g, _)| match g.kind {
                invite::Kind::Cancellation if g.sequence >= f.sequence || f.kind != invite::Kind::Cancellation => Some(invite::Kind::Cancellation),
                invite::Kind::New | invite::Kind::Update if g.sequence > f.sequence || (g.sequence == f.sequence && differs(&g)) => Some(invite::Kind::Update),
                _ => None,
            })
            .last()
    }
    /// The invitation m's update changed: the newest earlier request for the same occurrence with
    /// a lower sequence.
    pub fn invitation_before(&self, m: &ReaderMessage, f: &invite::Facts) -> Option<invite::Facts> {
        self.same_event(m, f).into_iter().filter(|(later, g, _)| !*later && matches!(g.kind, invite::Kind::New | invite::Kind::Update) && g.sequence < f.sequence).map(|(_, g, _)| g).last()
    }
    /// The person's answer to an earlier version of m's event (given here to an earlier message,
    /// or a reply of theirs before it), with the sequence it answered.
    pub fn invitation_answered_before(&self, m: &ReaderMessage, f: &invite::Facts) -> Option<(invite::Partstat, i64)> {
        let answer = |p: &invite::Partstat| matches!(p, invite::Partstat::Accepted | invite::Partstat::Tentative | invite::Partstat::Declined);
        let page = self.reader.page.as_ref()?;
        let at = page.messages.iter().position(|x| x.header.id == m.header.id)?;
        let earlier: Vec<&ReaderMessage> = page.messages[..at].iter().collect();
        let same = self.same_event(m, f);
        earlier.iter().rev().find_map(|x| {
            let g = self.invitation(x).filter(|g| same.iter().any(|(later, s, _)| !*later && s == g))?;
            if let Some(p) = self.invite_answers.get(&x.header.id).filter(|p| answer(p)) {
                return Some((p.clone(), g.sequence));
            }
            (x.from_me && g.kind == invite::Kind::Reply).then(|| g.attendees.first().filter(|a| answer(&a.partstat)).map(|a| (a.partstat.clone(), g.sequence))).flatten()
        })
    }
    /// Whether an answer to m's invitation was taken back (undone, turned down): the block says
    /// "Not answered" again.
    pub fn invitation_taken_back(&self, id: &str) -> bool {
        self.invite_taken_back.iter().any(|x| x == id)
    }
    /// Whether m's answer is still on its way (asked, or its REPLY held): Change answer waits
    /// until it's gone, so a second answer can't race the first.
    pub fn invitation_held(&self, id: &str) -> bool {
        self.invite_mail.contains_key(id) || self.invite_pending.iter().any(|x| x == id)
    }
    /// The person's answer to message m's invitation, with where it comes from.
    pub fn my_invitation_answer(&self, m: &ReaderMessage, f: &invite::Facts, mine: &dyn Fn(&str) -> bool) -> Option<invite::Partstat> {
        self.my_invitation_answer_from(m, f, mine).map(|(p, _)| p)
    }
    /// The person's answer to message m's invitation: given here, else their own reply further
    /// on in the conversation (a message from them answering the same event), else the one the
    /// file carries for them, else an earlier version's at the same sequence (it stands); none
    /// while it's being changed. The engine's own kept answer goes first here when it lands
    /// (asked for: an answer kept as a fact on the invitation).
    pub fn my_invitation_answer_from(&self, m: &ReaderMessage, f: &invite::Facts, mine: &dyn Fn(&str) -> bool) -> Option<(invite::Partstat, invite::AnswerFrom)> {
        use invite::AnswerFrom as From;
        let answer = |p: &invite::Partstat| matches!(p, invite::Partstat::Accepted | invite::Partstat::Tentative | invite::Partstat::Declined);
        let id = &m.header.id;
        if self.invitation_changing(id) {
            return None;
        }
        if let Some(p) = self.invite_answers.get(id) {
            return Some((p.clone(), From::Here));
        }
        let same = self.same_event(m, f);
        let replied = self.reader.page.as_ref().and_then(|page| {
            page.messages.iter().rev().filter(|x| x.from_me && x.header.date >= m.header.date && x.header.id != *id).find_map(|x| {
                let r = self.invite_facts.get(&x.header.id)?.iter().find(|r| r.kind == invite::Kind::Reply && same.iter().any(|(_, s, _)| s == *r))?;
                r.attendees.first().map(|a| a.partstat.clone()).filter(answer)
            })
        });
        if let Some(p) = replied {
            return Some((p, From::Replied));
        }
        if let Some(p) = f.my_answer(mine) {
            return Some((p, From::File));
        }
        self.invitation_answered_before(m, f).filter(|(_, s)| *s >= f.sequence).map(|(p, _)| (p, From::Earlier))
    }
    /// Asks the engine for the invitations of the shown messages that carry a calendar part.
    fn want_invitations(&mut self) {
        let Some(page) = &self.reader.page else { return };
        let calendar = |m: &ReaderMessage| m.header.parts.iter().any(|p| invite::calendar_file(&p.mime, "")) || m.header.attachments.iter().any(|a| invite::calendar_file(&a.mime, &a.name));
        // The shown ones, and the person's own (folded too): an answer they sent is how an
        // answered invitation knows it (my_invitation_answer).
        let asks: Vec<String> = (0..page.messages.len())
            .filter(|&i| self.shows_in_full(page, i) || page.messages[i].from_me)
            .map(|i| &page.messages[i])
            .filter(|m| calendar(m))
            .map(|m| m.header.id.clone())
            .filter(|id| !self.invite_asked.contains(id) || (self.invite_retry.contains(id) && !self.invite_facts.contains_key(id)))
            .collect();
        let key = page.key.clone();
        for id in asks {
            self.invite_retry.retain(|x| *x != id);
            self.invite_asked.push(id.clone());
            self.unsub_asks.push(Req::Invitation { key: key.clone(), message: id });
        }
    }
    /// Whether address is this account's own or one of its send-as addresses: the ones it can
    /// answer an invitation from (the engine refuses others, "notInvited").
    pub fn is_own_address(&self, address: &str, account: &str) -> bool {
        self.dir.accounts.iter().filter(|a| a.info.id == account).any(|a| {
            a.info.address.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(address)) || a.info.owner.eq_ignore_ascii_case(address) || a.identities.iter().any(|i| i.address.eq_ignore_ascii_case(address))
        })
    }
    /// The answer given here to message id's invitation, unless it's being changed.
    pub fn invitation_answer(&self, id: &str) -> Option<&invite::Partstat> {
        self.invite_answers.get(id).filter(|_| !self.invite_changing.iter().any(|x| x == id))
    }
    /// Whether the answers are offered again for message id's invitation.
    pub fn invitation_changing(&self, id: &str) -> bool {
        self.invite_changing.iter().any(|x| x == id)
    }
    pub fn is_invitation_original_open(&self, id: &str) -> bool {
        self.invite_original.iter().any(|x| x == id)
    }
    /// The message Y, M and D answer: the open conversation's newest invitation the person can
    /// answer.
    pub fn invitation_target(&self) -> Option<String> {
        let page = self.reader.page.as_ref()?;
        let account = self.reader.key.as_ref()?.account.clone();
        let mine = |a: &str| self.is_own_address(a, &account);
        // Answers on show: answerable, and not answered (here or in the file) unless being
        // changed. An answered invitation takes Change answer first, never a stray key.
        let open = |m: &ReaderMessage| self.invitation(m).is_some_and(|f| f.answerable(&mine) && self.invitation_since(m, &f).is_none() && self.my_invitation_answer(m, &f, &mine).is_none());
        // The invitation under the cursor, only it (an answered one takes Change answer); else the
        // newest with answers on show among the messages shown in full (a folded one's block
        // isn't drawn, so an answer there would go unseen).
        let at = self.reader.at.as_deref().and_then(|id| page.messages.iter().find(|m| m.header.id == id));
        if let Some(m) = at.filter(|m| self.invitation(m).is_some()) {
            return open(m).then(|| m.header.id.clone());
        }
        (0..page.messages.len()).rev().find(|&i| self.shows_in_full(page, i) && open(&page.messages[i])).map(|i| page.messages[i].header.id.clone())
    }
    pub fn is_quoted_open(&self, id: &str) -> bool {
        self.quoted.iter().any(|x| x == id)
    }
    /// Whether message `id`'s quoted history may fold: what the fold would hide is in the
    /// conversation's earlier messages (`quote::history_in`), or they aren't here to tell. A line
    /// that isn't (an answer typed between the quoted lines, the person's own words under a block
    /// that looks like a header) keeps the message whole.
    pub fn quote_holds(&self, id: &str) -> bool {
        let Some(page) = self.reader.page.as_ref() else { return true };
        let Some(idx) = page.messages.iter().position(|m| m.header.id == id) else { return true };
        // The nearest earlier messages that are here, up to six and 800 KB: a reply's history is
        // theirs (each holds what came before it), a reply to one further back too, and the
        // check stays bounded on a long thread.
        let mut size = 0usize;
        let earlier_msgs: Vec<&ReaderMessage> = page.messages[..idx]
            .iter()
            .rev()
            .take(12)
            .filter(|e| e.header.text.is_some() || self.html_body(&e.header.id).is_some())
            .take(6)
            .take_while(|e| {
                let n = e.header.text.as_ref().map_or(0, String::len) + self.html_body(&e.header.id).map_or(0, |b| b.whole().len());
                // At most 800 KB together (the nearest one always, cut to 400 KB below).
                let room = size == 0 || size + n <= 800_000;
                if room {
                    size += n;
                }
                room
            })
            .collect();
        if earlier_msgs.is_empty() {
            // The conversation's first message, and not a reply or a forward: it quotes no
            // history, so a block in it that looks like a header (a letter pasted in, its
            // "Datum: / Von: <address> / An: / Betreff:") is the person's own.
            // The summary's subject is the newest message's: only a conversation of this one
            // message says what its first message's subject was.
            let first = idx == 0 && page.messages.len() == 1 && page.total <= 1 && self.earlier_hidden().is_none();
            if first && !self.summary(&page.key).is_some_and(|s| reply_like(&s.facts.subject)) {
                return false;
            }
            // Not here: the rules alone decide, and it's asked again when they come.
            return true;
        }
        let sig = earlier_msgs.iter().map(|e| e.header.text.as_ref().map_or(0, String::len) + self.html_body(&e.header.id).map_or(0, |b| b.whole().len()) * 3).sum::<usize>()
            + self.html_body(id).map_or(0, |b| b.html.len()) * 7
            + page.messages[idx].header.text.as_ref().map_or(0, String::len) * 13;
        if let Some(&(s, ok)) = self.quote_checked.borrow().get(id)
            && s == sig
        {
            return ok;
        }
        const MOST: usize = 400_000;
        let mut earlier = String::new();
        for e in &earlier_msgs {
            if let Some(t) = &e.header.text {
                earlier.push_str(&t[..t.floor_char_boundary(MOST)]);
                earlier.push('\n');
            }
            if let Some(b) = self.html_body(&e.header.id) {
                let t = quote::html_text_lines(b.whole());
                earlier.push_str(&t[..t.floor_char_boundary(MOST)]);
                earlier.push('\n');
            }
        }
        let known = quote::Known::new(&earlier);
        let m = &page.messages[idx];
        let split = m.header.text.as_deref().map(quote::split);
        let text_ok = match &split {
            // The history alone: a signature folded over it is the person's own.
            Some(s) if s.fold == Some(quote::Fold::Quote) => quote::history_in(&s.folded[s.history_at.min(s.folded.len())..], &known),
            Some(s) if s.fold.is_none() => m.header.quoted.as_ref().is_none_or(|(_, q)| quote::history_in(&quote::split(q).shown, &known)),
            _ => true,
        };
        let html_ok = self.html_body(id).filter(|b| b.trimmed()).is_none_or(|b| quote::cut_history_in(b.whole(), &b.html, &known));
        let ok = text_ok && html_ok;
        self.quote_checked.borrow_mut().insert(id.to_owned(), (sig, ok));
        ok
    }
    /// The person asked to see this unshowable message's original.
    pub fn original_shown(&self, id: &str) -> bool {
        self.originals.iter().any(|o| o == id)
    }
    /// Space on this file's row said where it would open.
    pub fn file_note(&self) -> Option<&(String, String)> {
        self.file_note.as_ref()
    }
    /// The attached web page waiting for the person's yes, with its name.
    pub fn file_ask(&self) -> Option<(String, String, String)> {
        let (m, p) = self.file_ask.clone()?;
        let name = self.file_info(&m, &p).map(|(_, f)| f.name).unwrap_or_default();
        Some((m, p, name))
    }
    /// Message `id`'s long code shows whole: the person chose "Show all N lines", or a find is
    /// open (its matches may be in what folds).
    pub fn is_code_open(&self, id: &str) -> bool {
        self.code_open.iter().any(|x| x == id) || self.reader.find.as_ref().is_some_and(|f| !f.query.trim().is_empty())
    }
    /// The message the reader's keys are on, once N or P has moved them.
    pub fn reader_at(&self) -> Option<&str> {
        self.reader.at.as_deref()
    }
    /// The message the reader's keys act on: the one under the cursor, else the one the reader
    /// opened at (the message read first), else the newest (acceptance O12), so N, P and O count
    /// from the message opened at.
    fn message_at(&self) -> Option<&ReaderMessage> {
        let page = self.reader.page.as_ref()?;
        let find = |id: &str| page.messages.iter().find(|m| m.header.id == id);
        self.reader.at.as_deref().and_then(find).or_else(|| self.reader.focus.as_deref().and_then(find)).or(page.messages.last())
    }
    /// The id of `message_at`: the message the reader's keys act on.
    pub fn reader_keyed(&self) -> Option<&str> {
        self.message_at().map(|m| m.header.id.as_str())
    }
    /// How message `id` in the reader can be unsubscribed from here, if it can: one-click or a
    /// message only where the account sends (the engine's sending switch), else the list's page
    /// when it has one.
    pub fn unsubscribe_of(&self, id: &str) -> Option<UnsubWay> {
        let page = self.reader.page.as_ref()?;
        let m = page.messages.iter().find(|m| m.header.id == id)?;
        self.unsub_way(&page.key.account, id, m.header.unsubscribe.as_ref()?)
    }
    /// The ladder for message `id` of `account` with these List-Unsubscribe facts (the reader's,
    /// and Cleanup's rows).
    pub fn unsub_way(&self, account: &str, id: &str, u: &inbox_api::Unsubscribe) -> Option<UnsubWay> {
        let sends = self.dir.account(account).is_some_and(|a| a.info.kind != "synthetic" && crate::compose::can_account(a) == crate::compose::Can::Yes);
        // A way that didn't work this session isn't offered again: the ones below it are.
        let below = |rank: u8| self.ladder.stepped.get(id).is_none_or(|failed| rank > *failed);
        if u.one_click && !u.https.is_empty() && below(0) {
            Some(UnsubWay::OneClick)
        } else if sends && !u.mailto.is_empty() && below(1) {
            Some(UnsubWay::Mail)
        } else if self.agent_connected() && below(2)
            && let Some(h) = u.https.first()
        {
            Some(UnsubWay::Agent(h.clone()))
        } else {
            u.https.first().map(|h| UnsubWay::Page(h.clone()))
        }
    }
    /// OpenCode is connected on the server (Settings › OpenCode): its agent can unsubscribe.
    pub fn agent_connected(&self) -> bool {
        self.opencode.status.as_ref().is_some_and(|s| s.on)
    }
    /// The person said yes to OpenCode's agent unsubscribing once (kept with the frame).
    pub fn agent_unsub_ok(&self) -> bool {
        self.ladder.agent_ok
    }
    pub fn set_agent_unsub_ok(&mut self, on: bool) {
        self.ladder.agent_ok = on;
    }
    /// Where unsubscribing from message `id`'s list stands: this session's, else Done when the
    /// engine remembers a finished unsubscribe from the list (across relaunches).
    pub fn unsub_state(&self, id: &str) -> Option<&UnsubState> {
        static DONE: UnsubState = UnsubState::Done;
        self.unsub.get(id).or_else(|| self.unsub_done_at(id).map(|_| &DONE))
    }
    /// When the engine says the person unsubscribed from message `id`'s list (UTC ms).
    pub fn unsub_done_at(&self, id: &str) -> Option<i64> {
        let page = self.reader.page.as_ref()?;
        page.messages.iter().find(|m| m.header.id == id)?.header.unsubscribe.as_ref()?.done_ms
    }
    /// The account's server can't be reached and the Mac isn't known to be offline: the engine's
    /// "serverUnreachable", or the account paused as down (its prefetch path reads Offline,
    /// which nothing else sets on a real profile: no one reports the Mac's own path).
    pub fn server_unreachable(&self, account: &str) -> bool {
        !self.offline(account)
            && self.dir.account(account).is_some_and(|a| {
                a.trouble.is_some_and(|t| t.reason == Some("serverUnreachable"))
                    || a.prefetch.path == inbox_api::NetworkPath::Offline
                    || matches!(a.sync, inbox_api::SyncState::Retry { cause: inbox_api::Fault::Offline, .. })
            })
    }
    /// Nothing can come down for the account now: the Mac is offline or its server can't be
    /// reached.
    pub fn unreachable(&self, account: &str) -> bool {
        self.offline(account) || self.server_unreachable(account)
    }
    /// Whether a message's missing text can't come now, so the reader says so at once instead of
    /// loading lines: offline, signed out or paused; or the account can't sync and its downloads
    /// have failed this session (one that comes clears it). A sync failing for another reason
    /// alone isn't enough: downloads often still work then.
    pub fn text_wont_come(&self, account: &str) -> bool {
        self.unreachable(account)
            || match self.account_trouble(account) {
                Some(Trouble::Offline | Trouble::SignIn | Trouble::Paused) => true,
                Some(Trouble::Server) => self.failing_fetch.iter().any(|a| a == account),
                None => false,
            }
    }
    /// Follows an unsubscribe message through the composer's outbox: `seen(id)` is the outgoing's
    /// (sent, being undone) while it's there. Sent, or gone after being handed over, is done;
    /// gone while being undone is as if never asked.
    /// Follows each invitation answer's REPLY through the composer's outbox: sent, it stays;
    /// turned down, or gone while being undone (back to edit), the answer is taken back and the
    /// answers are offered again.
    /// Round 18 (composing): the invitation and answer a message on its way carries, if it's one.
    pub fn invite_answer_of(&self, o: i64) -> Option<(String, invite::Partstat)> {
        let (id, _) = self.invite_mail.iter().find(|(_, x)| **x == o)?;
        Some((id.clone(), self.invite_answers.get(id)?.clone()))
    }

    /// Round 18 (composing): an answer's REPLY taken back by Undo: the invitation is unanswered
    /// again (no frame may come between the Undo and its end for note_invite_mail to see it).
    pub fn invite_taken_back(&mut self, o: i64) {
        let Some(id) = self.invite_mail.iter().find(|(_, x)| **x == o).map(|(id, _)| id.clone()) else { return };
        self.invite_mail.remove(&id);
        self.invite_seen.remove(&o);
        self.invite_unseen.remove(&o);
        self.invite_answers.remove(&id);
        // As note_invite_mail's own taken-back path (the reader's round 20): the block says so.
        if !self.invite_taken_back.contains(&id) {
            self.invite_taken_back.push(id);
        }
        self.revs.reader += 1;
    }

    /// Round 18 (composing): a held send taken back by the app itself; Z doesn't reach it.
    pub fn forget_send(&mut self, out: u64) {
        self.history.retain(|u| u.undo != UndoRef::Send(out));
    }

    pub fn note_invite_mail(&mut self, seen: impl Fn(i64) -> Option<invite::Fate>) {
        let mut back = Vec::new();
        let mut done = Vec::new();
        for (id, &o) in &self.invite_mail {
            match (seen(o), self.invite_seen.get(&o).copied()) {
                (Some(invite::Fate::Held { undoing }), _) => {
                    self.invite_seen.insert(o, undoing);
                }
                (Some(invite::Fate::Sent), _) | (None, Some(false)) => done.push(id.clone()),
                (Some(invite::Fate::Failed), _) | (None, Some(true)) => back.push(id.clone()),
                // Never listed by the outbox (handed straight over, or not followed): a minute
                // after it was first looked for (longer than any hold), it's let go, so Change
                // answer comes back.
                (None, None) => {
                    let since = *self.invite_unseen.entry(o).or_insert(self.last_now);
                    if self.last_now - since > 60.0 {
                        done.push(id.clone());
                    }
                }
            }
        }
        for id in done.iter().chain(&back) {
            if let Some(o) = self.invite_mail.remove(id) {
                self.invite_seen.remove(&o);
                self.invite_unseen.remove(&o);
            }
        }
        if !done.is_empty() {
            self.revs.reader += 1;
        }
        for id in back {
            self.invite_answers.remove(&id);
            if !self.invite_taken_back.contains(&id) {
                self.invite_taken_back.push(id);
            }
            self.revs.reader += 1;
        }
    }

    pub fn note_unsub_mail(&mut self, seen: impl Fn(i64) -> Option<(bool, bool)>) {
        let mut changed = false;
        let mut forget = Vec::new();
        for (id, st) in &mut self.unsub {
            let UnsubState::Mailing(o) = *st else { continue };
            match (seen(o), self.unsub_seen.get(&o).copied()) {
                (Some((true, _)), _) => *st = UnsubState::Done,
                (Some((false, undo)), _) => {
                    self.unsub_seen.insert(o, undo);
                    continue;
                }
                (None, None) => continue,
                (None, Some(true)) => forget.push(id.clone()),
                (None, Some(false)) => *st = UnsubState::Done,
            }
            changed = true;
        }
        for id in forget {
            self.unsub.remove(&id);
        }
        if changed {
            self.revs.reader += 1;
        }
    }
    /// Images from this message's sender show without asking: the engine's list says so, or
    /// the person allowed them this session.
    pub fn images_allowed(&self, id: &str) -> bool {
        self.reader.page.as_ref().and_then(|p| p.messages.iter().find(|m| m.header.id == id)).is_some_and(|m| {
            m.header.images_allowed || m.header.from.address.as_deref().is_some_and(|a| self.allowed_now.contains(&a.trim().to_ascii_lowercase()))
        })
    }
    pub fn thread_find(&self) -> Option<&ThreadFind> {
        self.reader.find.as_ref()
    }
    /// The find field's edit (a spare one when find isn't open).
    pub fn thread_find_edit(&mut self) -> &mut rune::TextEdit {
        &mut self.reader.find.get_or_insert_with(ThreadFind::default).edit
    }

    /// The text a message reads as, in the reader's order: its shown blocks, then its folded
    /// quote; each paragraph as a piece. (Formatted mail: its whole text as one piece.)
    pub fn find_pieces(&self, m: &ReaderMessage) -> (Vec<String>, Vec<String>) {
        let text = m.header.text.clone().unwrap_or_else(|| m.header.preview.clone());
        let mut split = quote::split(&text);
        // As the reader reads it (`parts::thread::read_text`): history the conversation hasn't
        // seen is shown, not folded; the engine's own quote when the text has none.
        let holds = self.quote_holds(&m.header.id);
        if split.fold == Some(quote::Fold::Quote) && !holds {
            let folded = std::mem::take(&mut split.folded);
            split.shown.extend(folded);
            split.fold = None;
        } else if split.fold.is_none()
            && holds
            && let Some((attribution, quoted)) = &m.header.quoted
        {
            let mut folded = vec![quote::Block { level: 1, kind: quote::Kind::Attribution, text: attribution.clone() }];
            folded.extend(quote::split(quoted).shown);
            split.folded = folded;
        }
        // As drawn: machine mail and Markdown with their structure (an item's words without its
        // marker, which carries no mark; continuation lines joined).
        if let Some(key) = self.reader.key.clone() {
            let (machine, md) = crate::parts::thread::machine_text(self, &key, m);
            split.shown = machine::structure(std::mem::take(&mut split.shown), md, machine);
        }
        let pieces = |blocks: &[quote::Block]| -> Vec<String> {
            blocks
                .iter()
                .flat_map(|b| match b.kind {
                    quote::Kind::Text => b.text.split("\n\n").map(str::to_owned).collect::<Vec<_>>(),
                    quote::Kind::Item => vec![b.text.split_once('\u{0}').map_or(b.text.clone(), |(_, w)| w.to_owned())],
                    quote::Kind::DriveFile => vec![b.text.split('\u{0}').next().unwrap_or(&b.text).to_owned()],
                    _ => vec![b.text.clone()],
                })
                .collect()
        };
        (pieces(&split.shown), pieces(&split.folded))
    }

    /// Every match of the conversation's find, in the reader's order.
    /// The renderer's marks for the conversation's find in each formatted message it has laid
    /// out (the app asks `Html::find`): only these are counted and stepped to.
    pub fn set_formatted_marks(&mut self, marks: HashMap<String, usize>) {
        if self.reader.marks != marks {
            self.reader.marks = marks;
            self.revs.reader += 1;
            self.reanchor();
        }
    }

    /// Formatted messages whose text has a match but that aren't laid out to be marked (folded):
    /// how many, for the find bar to say they're there without counting their matches.
    pub fn thread_unmarked(&self) -> usize {
        // Folded formatted messages are steps of their own now (`ThreadHit::pending`).
        if self.reader.find.is_some() {
            return 0;
        }
        let (Some(find), Some(page)) = (self.reader.find.as_ref(), self.reader.page.as_ref()) else { return 0 };
        if find.query.trim().is_empty() {
            return 0;
        }
        page.messages
            .iter()
            .filter(|m| has_html(m) && !self.is_plain(&m.header.id) && !self.reader.marks.contains_key(&m.header.id))
            .filter(|m| !find_in(m.header.text.as_deref().unwrap_or(&m.header.preview), &find.query).is_empty())
            .count()
    }

    /// Where the find is in formatted mail now: the message and the match to make current, for
    /// the app to hand to the renderer (None: no formatted match is current).
    pub fn formatted_current(&self) -> Option<(String, usize)> {
        let f = self.reader.find.as_ref()?;
        self.thread_matches().get(f.at).filter(|h| h.formatted).map(|h| (h.message.clone(), h.nth))
    }

    pub fn thread_matches(&self) -> Vec<ThreadHit> {
        let (Some(find), Some(page)) = (self.reader.find.as_ref(), self.reader.page.as_ref()) else { return Vec::new() };
        if find.query.trim().is_empty() {
            return Vec::new();
        }
        let engine: &[String] = find.engine.as_ref().filter(|(q, _)| *q == find.query).map_or(&[], |(_, ids)| ids.as_slice());
        let mut out = Vec::new();
        for m in &page.messages {
            // A message whose text can't be searched (or shown) is passed over, never the find.
            if shield::failed(&m.header.id).is_none() {
                out.extend(shield::run(&m.header.id, "find", || self.message_matches(m, find, engine)).unwrap_or_default());
            }
        }
        out
    }

    fn message_matches(&self, m: &ReaderMessage, find: &ThreadFind, engine: &[String]) -> Vec<ThreadHit> {
        let mut out = Vec::new();
        {
            let id = &m.header.id;
            shield::inject("find", &m.header.preview);
            let formatted = m.content == ContentState::Loaded && has_html(m) && !self.is_plain(id);
            let matched = local_match(m, &find.query).unwrap_or_else(|| engine.contains(id));
            if formatted {
                // What the renderer marked; a message it hasn't laid out (folded) is one step.
                match self.reader.marks.get(id).copied() {
                    Some(n) => {
                        for nth in 0..n {
                            out.push(ThreadHit { message: id.clone(), nth, quoted: false, formatted: true, pending: false });
                        }
                    }
                    None if matched => out.push(ThreadHit { message: id.clone(), nth: 0, quoted: false, formatted: true, pending: true }),
                    None => {}
                }
                return out;
            }
            let (shown, folded) = self.find_pieces(m);
            let mut nth = 0;
            for (pieces, quoted) in [(shown, false), (folded, true)] {
                for p in pieces {
                    for _ in find_in(&p, &find.query) {
                        out.push(ThreadHit { message: id.clone(), nth, quoted, formatted: false, pending: false });
                        nth += 1;
                    }
                }
            }
            // Matched by the engine but its text isn't here: a step that brings it.
            if nth == 0 && local_match(m, &find.query).is_none() && engine.contains(id) {
                out.push(ThreadHit { message: id.clone(), nth: 0, quoted: false, formatted: false, pending: true });
            }
        }
        out
    }

    /// Brings the current match into view: its message unfolded, its quote open, the reader
    /// scrolled to it.
    fn go_to_match(&mut self, fx: &mut Effects) {
        let hits = self.thread_matches();
        let Some(f) = self.reader.find.as_mut() else { return };
        if hits.is_empty() {
            f.at = 0;
            self.revs.reader += 1;
            return;
        }
        f.at = f.at.min(hits.len() - 1);
        let hit = hits[f.at].clone();
        f.anchor = Some((hit.message.clone(), hit.nth));
        let Some(page) = self.reader.page.as_ref() else { return };
        if let Some(i) = page.messages.iter().position(|m| m.header.id == hit.message)
            && !self.shows_in_full(page, i)
        {
            self.expanded.push(hit.message.clone());
            self.want_bodies();
        }
        if hit.quoted && !self.quoted.contains(&hit.message) {
            self.quoted.push(hit.message.clone());
        }
        self.revs.reader += 1;
        if hit.pending {
            // Unfolded (above); its marks come once it's laid out or its text is here.
            if let Some(key) = self.reader.key.clone()
                && !self.hydrate.iter().any(|(_, m)| *m == hit.message)
            {
                self.hydrate.push((key, hit.message.clone()));
            }
            fx.push(Effect::RevealMessage(hit.message));
        } else if hit.formatted {
            fx.push(Effect::RevealMatch(hit.message, hit.nth));
        } else {
            fx.push(Effect::RevealKey(FIND_CURRENT.to_owned(), FIND_AT));
        }
    }

    /// Machine mail (`machine::automated`, or mostly code-like text), for message `id` in the
    /// reader or a page read ahead: its formatted body's unstyled text is set a step smaller, as
    /// its plain text is. Never the person's own, never one shown as plain text.
    pub fn is_machine(&self, id: &str) -> bool {
        let pages = self.reader.page.iter().chain(self.ahead.pages.iter());
        for p in pages {
            if let Some(m) = p.messages.iter().find(|m| m.header.id == id) {
                if m.from_me || self.is_plain(id) {
                    return false;
                }
                let category = self.summary(&p.key).map(|s| s.facts.category.as_str()).unwrap_or("");
                return m.header.automated.is_some() || machine::automated(category, m.header.from.address.as_deref()) || m.header.text.as_deref().is_some_and(|t| machine::code_share(t) > 0.3);
            }
        }
        false
    }

    /// The address message `id` in the reader came from, lower case.
    pub fn sender_address(&self, id: &str) -> Option<String> {
        let page = self.reader.page.as_ref()?;
        let m = page.messages.iter().find(|m| m.header.id == id)?;
        m.header.from.address.as_deref().map(|a| a.trim().to_ascii_lowercase()).filter(|a| !a.is_empty())
    }

    /// Whether pictures from `address` always show: the engine's list (Settings › Images; an
    /// address or a whole "@domain"), the settings file's until the engine has answered.
    pub fn trusts_sender(&self, address: &str) -> bool {
        let a = address.trim().to_ascii_lowercase();
        // Allowed a moment ago from the reader, or the engine's header says so, or its list.
        self.allowed_now.contains(&a)
            || self.reader.page.as_ref().is_some_and(|p| p.messages.iter().any(|m| m.header.images_allowed && m.header.from.address.as_deref().is_some_and(|x| x.trim().eq_ignore_ascii_case(&a))))
            || match &self.image_senders {
                Some(list) => list.contains(&a) || a.rsplit_once('@').is_some_and(|(_, d)| list.contains(&format!("@{d}"))),
                None => self.settings.trusted_senders.contains(&a),
            }
    }
    /// The engine's "always show images" senders, as it answered (`ImageSenders`).
    pub fn set_image_senders(&mut self, senders: Vec<String>) {
        self.image_senders = Some(senders);
        self.revs.reader += 1;
    }
    /// Settings › OpenCode, and what the person typed there.
    pub fn opencode(&self) -> &OpenCodeState {
        &self.opencode
    }
    pub fn opencode_mut(&mut self) -> &mut OpenCodeState {
        &mut self.opencode
    }
    /// The engine's answer (asked as Settings opens, on every connect, and on model change).
    pub fn set_opencode(&mut self, status: inbox_api::OpenCode) {
        self.opencode.busy = false;
        if status.on {
            // Connected: the typed address and password have done their work and go.
            self.opencode.remote = false;
            self.opencode.address = rune::TextEdit::default();
            self.opencode.password = rune::TextEdit::default();
        } else if let Some(address) = &status.address {
            // A server this person named was refused: its address stays, for Connect again.
            self.opencode.remote = true;
            if self.opencode.address.text.trim().is_empty() {
                self.opencode.address = rune::TextEdit::new(address.clone());
            }
        }
        self.opencode.status = Some(status);
    }

    /// The sender to offer "Always show images" for beside Show: one whose pictures the person
    /// has shown twice or more this session.
    pub fn offer_always(&self, id: &str) -> Option<String> {
        self.sender_address(id).filter(|a| self.shown_from.get(a).is_some_and(|n| *n >= 2) && !self.trusts_sender(a))
    }

    /// Whether the text of the next conversation ahead may be downloaded for an account: it's
    /// reachable and its network isn't metered, constrained or offline (the engine's path; once
    /// it reports the system's own, this is "unmetered only").
    fn fetch_ahead(&self, account: &str) -> bool {
        if std::env::var_os("INBOX_READ_AHEAD_OFF").is_some() {
            return false;
        }
        let reach = self.dir.reach(account) == dir::Reach::Ok;
        let path = self.dir.account(account).map(|a| a.prefetch.path);
        reach && !matches!(path, Some(inbox_api::NetworkPath::Metered | inbox_api::NetworkPath::Constrained | inbox_api::NetworkPath::Offline))
    }

    /// At launch, before the first list: the conversation the person left (open, or under the
    /// list's cursor) is read ahead at once, so the reader's first frame has it.
    pub fn prepare_at_launch(&mut self, key: Key) {
        if std::env::var_os("INBOX_READ_AHEAD_OFF").is_some() {
            return;
        }
        // Its own slot: the plan for the cursor is made again when the first list lands (on its
        // first row, before the place comes back) and mustn't drop it.
        self.launch_read = Some(key);
    }

    /// Why this message's download failed, while it stands (until Try again).
    pub fn download_failed(&self, id: &str) -> Option<Fault> {
        self.hydrate_failed.get(id).cloned()
    }

    /// Where the reader is scrolled in conversation `key` (its `key_str`), as the view reports it.
    pub fn note_place(&mut self, key: &str, y: f32) {
        if self.reader.key.as_ref().is_some_and(|k| key_str(k) == key) && self.reader.page.is_some() {
            if y > 1.0 {
                self.places.insert(key.to_owned(), y);
            } else {
                self.places.remove(key);
            }
        }
    }

    /// The message an open lands on, for where it came from: the newest, or the newest that
    /// matches a search's words.
    fn arrival_target(&self, page: &ReaderPage, a: &Arrive) -> Option<String> {
        match a {
            Arrive::Newest => page.messages.last().map(|m| m.header.id.clone()),
            Arrive::Message(id) => page.messages.iter().any(|m| m.header.id == *id).then(|| id.clone()),
            Arrive::Matching(q) => {
                // Words are found in the text and the sender; "from:" only in the sender (the
                // engine's per-operator marks, round 5).
                let words: Vec<&str> = q.split_whitespace().filter(|w| !w.contains(':') && w.len() > 1).map(|w| w.trim_matches('"')).collect();
                let from: Vec<&str> = q.split_whitespace().filter_map(|w| w.strip_prefix("from:")).map(|w| w.trim_matches('"')).filter(|w| !w.is_empty()).collect();
                if words.is_empty() && from.is_empty() {
                    return None;
                }
                page.messages
                    .iter()
                    .rev()
                    .find(|m| {
                        let sender = format!("{} {}", m.header.from.name, m.header.from.address.as_deref().unwrap_or(""));
                        let text = format!("{} {sender}", m.header.text.as_deref().unwrap_or(&m.header.preview));
                        words.iter().all(|w| !find_in(&text, w).is_empty()) && from.iter().all(|w| !find_in(&sender, w).is_empty())
                    })
                    .map(|m| m.header.id.clone())
            }
        }
    }

    /// A long conversation showing its window: how many earlier messages aren't shown.
    pub fn earlier_hidden(&self) -> Option<usize> {
        let page = self.reader.page.as_ref()?;
        // While the whole of a windowed conversation is being read, the row stays and says so.
        ((self.reader.windowed || self.earlier_asked()) && page.total > page.messages.len()).then(|| page.total - page.messages.len())
    }
    /// The cursor came to this conversation from another one.
    pub fn reader_stepped(&self) -> bool {
        self.reader.stepped
    }
    /// The reader may still hold its messages back for their text (`Reader::hold_until`).
    pub fn reader_holding(&self) -> bool {
        self.reader.hold_until.is_some()
    }
    /// The reader may still wait for the formatting of mail that's on this computer.
    pub fn reader_holding_local(&self) -> bool {
        self.reader.hold_local_until.is_some()
    }
    /// Short hold while an open from the list waits for its local page + formatting so it mounts
    /// atomically without flashing a placeholder header or blank body.
    pub fn reader_holding_open(&self) -> bool {
        self.reader.hold_open_until.is_some()
    }
    /// Whether a message is new to the person: unread now, or when this conversation opened.
    pub fn was_unread(&self, m: &ReaderMessage) -> bool {
        m.header.unread || self.reader.was_unread.contains(&m.header.id)
    }
    pub fn shows_details(&self, id: &str) -> bool {
        self.details.iter().any(|x| x == id)
    }
    /// Whether a run of folded messages starting at this one shows whole.
    pub fn run_shown(&self, first: &str) -> bool {
        self.runs.iter().any(|x| x == first)
    }
    /// Whether the open conversation reads as turns (parts/thread/turns.rs): Settings ›
    /// Conversations is Turns, it has two messages or more besides drafts, and every one is from a
    /// person (no list, bulk or automated mail, nothing filed as a program's). Campaigns,
    /// newsletters, notifications and single messages read as they always have.
    pub fn turns(&self) -> bool {
        if self.settings.reader != inbox_core::settings::ReaderStyle::Turns {
            return false;
        }
        let Some(page) = self.reader.page.as_ref() else { return false };
        let category = self.summary(&page.key).map(|s| s.facts.category.clone()).unwrap_or_default();
        let msgs: Vec<&ReaderMessage> = page.messages.iter().filter(|m| !crate::parts::thread::is_draft(self, m)).collect();
        msgs.len() >= 2 && msgs.iter().all(|m| m.header.automated.is_none() && !machine::automated(&category, m.header.from.address.as_deref()))
    }
    /// Turns: whether a message shows as it came (O, "Show original").
    pub fn turn_original(&self, id: &str) -> bool {
        self.turn_originals.iter().any(|x| x == id)
    }
    /// Turns: whether a long turn shows whole.
    pub fn turn_more(&self, id: &str) -> bool {
        self.turn_more.iter().any(|x| x == id)
    }
    /// Turns: the whole conversation shown (Shift O).
    pub fn turns_whole(&self) -> bool {
        self.turns_whole
    }
    /// The message the reply being started answers, when the person picked one.
    pub fn reply_parent(&self) -> Option<&str> {
        self.reply_to.as_deref()
    }
    /// A message's HTML once the engine has handed it over.
    pub fn html_body(&self, id: &str) -> Option<&Arc<Body>> {
        self.reader.bodies.get(id).and_then(Option::as_ref)
    }
    /// A loaded message whose HTML hasn't been read yet: its text shouldn't show only to be
    /// replaced a moment later.
    pub fn html_pending(&self, m: &ReaderMessage) -> bool {
        m.content == ContentState::Loaded && has_html(m) && !self.reader.bodies.contains_key(&m.header.id)
    }
    pub fn is_plain(&self, id: &str) -> bool {
        self.plain.iter().any(|x| x == id)
    }
    /// The person pressed Show on message `id`'s pictures.
    pub fn showed_images(&self, id: &str) -> bool {
        self.remote.iter().any(|x| x == id)
    }
    pub fn allows_remote(&self, id: &str) -> bool {
        self.remote.iter().any(|x| x == id) || self.images_allowed(id)
    }
    /// Whether remote images load automatically for ordinary mail (Settings › Images).
    pub fn auto_images(&self) -> bool {
        self.settings.auto_images
    }
    /// Spam and messages flagged as suspicious by the impostor guard keep remote images off
    /// until the person explicitly asks to show them on that message.
    pub fn images_guarded(&self, key: &Key, m: &ReaderMessage) -> bool {
        self.in_spam(key) || m.impostor.is_some()
    }
    /// Whether message `m` in conversation `key` should load remote images (trackers always
    /// stay blocked regardless). `trusted_fallback` is `html.trusts(sender)`.
    pub fn wants_remote_images(&self, key: &Key, m: &ReaderMessage, trusted_fallback: bool) -> bool {
        let id = &m.header.id;
        if self.showed_images(id) {
            return true;
        }
        if self.images_guarded(key, m) {
            return false;
        }
        if self.settings.auto_images {
            return true;
        }
        self.images_allowed(id) || trusted_fallback
    }
    /// The HTML message the reader's commands act on: the one the engine reads first when it has
    /// HTML, else the newest shown in full that does.
    pub fn html_target(&self) -> Option<String> {
        let page = self.reader.page.as_ref()?;
        let has = |id: &str| self.html_body(id).is_some();
        if let Some(a) = self.reader.at.as_deref().filter(|a| has(a) && (0..page.messages.len()).any(|i| page.messages[i].header.id == *a && self.shows_in_full(page, i))) {
            return Some(a.to_owned());
        }
        if let Some(f) = self.reader.focus.as_deref().filter(|f| has(f)) {
            return Some(f.to_owned());
        }
        (0..page.messages.len()).rev().filter(|&i| self.shows_in_full(page, i)).map(|i| page.messages[i].header.id.clone()).find(|id| has(id))
    }

    pub fn commands(&self) -> Vec<Command> {
        commands::build(self)
    }

    pub fn filtered_commands(&self) -> Vec<Command> {
        let query = self.command_query();
        if let Some(found) = commands::date_matches(self, query) {
            return found;
        }
        // Before Remind me's: its verb starts the same.
        if let Some(found) = commands::followup_matches(self, query) {
            return found;
        }
        if let Some(found) = commands::remind_matches(self, query) {
            return found;
        }
        if let Some(found) = commands::later_matches(self, query) {
            return found;
        }
        if let Some(found) = commands::label_matches(self, query) {
            return found;
        }
        if let Some(found) = self.split_rename_matches(query) {
            return found;
        }
        if let Some(found) = links::matches(self, query) {
            return found;
        }
        // The commands first, whatever is typed, so they hold their place from one letter to the
        // next (Superhuman's palette); then the rows that come with the words (search, a split);
        // last the mail under a name, which the engine answers a frame or more later: it joins
        // at the bottom and moves nothing already shown.
        let mut out = commands::filter(self.commands(), query);
        out.extend(commands::mail_matches(self, query));
        out.extend(self.new_split_row(query));
        out.extend(self.named_mail());
        self.know_commands(query, &mut out);
        // Words that read as a rule: "New rule: …" first (mail/rules.rs). A question that doesn't
        // read as a whole rule ("when is the party?") keeps asking first (know.rs), the rule last.
        let reading = inbox_api::rules::read(query.trim());
        let at = if know::is_question(query) && (reading.when.is_empty() || reading.then.is_empty()) { out.len() } else { 0 };
        out.splice(at..at, rules::typed(query));
        out
    }

    /// The verb standing before the command field, if any ("Label as ").
    pub fn command_verb(&self) -> &str {
        &self.command_verb
    }

    pub fn command_query(&self) -> &str {
        match &self.overlay {
            Overlay::Commands { query, .. } => query.as_str(),
            _ => "",
        }
    }

    pub fn can_go_back(&self) -> bool {
        // Searching: Escape goes back to where the person was.
        self.finder.is_some()
            || self.browse.place.is_some()
            || self.sched_open()
            || matches!(self.selection, Selection::Reading { focus: Focus::Reader, .. })
            || matches!(self.selection, Selection::Reading { .. })
            || self.route.stack.is_some()
            || (self.route.all && !self.plain())
            || (self.plain() && matches!(self.selection, Selection::Reading { .. }))
            // The keys' cursor shown in the list: Escape puts its fill away (back).
            || (self.cursor_shown() && self.list_shown())
            || (self.shelved()
                && match self.cursor() {
                    Some(Item::Thread(t)) => self.bundle_of(&t).is_some(),
                    Some(Item::Stack(s)) => self.route.open.contains(&s),
                    _ => false,
                })
    }

    /// Every place the person can go, in the order the sidebar and the switcher show them, from
    /// the engine's directory: the cross-account places first (Inbox, Starred, Drafts, Sent,
    /// All mail, Spam, Trash, for the roles some account has); with several accounts, each
    /// account's inbox, the one in view opened to its own places; then the labels or folders of
    /// the account in view (every account's when there's one), nested as the engine nests them.
    /// Gmail's categories, Unread, Important and Chat (`hidden`) stay out.
    pub fn switcher_entries(&self) -> Vec<SwitchEntry> {
        use dir::Role;
        let dir = &self.dir;
        let many = dir.accounts.len() > 1;
        let entry = |scope, label: String, glyph| SwitchEntry { scope, label, id: None, parent: None, kids: false, account: None, role: None, unread: 0, has_unread: false, strong: false, group_start: false, read_only: false, depth: 0, group: None, glyph };
        let scope_of = |b: &inbox_api::BoxInfo| match b.id.as_str() {
            "@inboxes" => MailScope::Inboxes,
            "@starred" => MailScope::Starred,
            id => MailScope::Mailbox(m::MailboxId::new(id.to_owned())),
        };
        let glyph_of = |role: Role, labels: bool| match role {
            Role::Inbox => Glyph::Inbox,
            Role::Starred => Glyph::Starred,
            Role::Drafts => Glyph::Drafts,
            Role::Sent => Glyph::Sent,
            Role::All | Role::Archive => Glyph::Archive,
            Role::Junk => Glyph::Spam,
            Role::Trash => Glyph::Trash,
            Role::Other if labels => Glyph::Label,
            Role::Other => Glyph::Folder,
        };
        let mut out = Vec::new();
        // Scheduled, only while something is: under Sent, its count a plain number as Drafts'.
        let waiting = self.scheduled().len();
        let mut scheduled = (waiting > 0).then(|| SwitchEntry { unread: waiting, ..entry(MailScope::Mailbox(m::MailboxId::new(SCHEDULED_PLACE.to_owned())), crate::words::SCHEDULED.to_owned(), Glyph::Scheduled) });
        // The cross-account places; a directory from before them falls back to inbox and starred.
        if dir.unified.is_empty() {
            out.push(SwitchEntry { unread: dir.shown_unread(&MailScope::Inboxes), strong: true, ..entry(MailScope::Inboxes, if many { "All inboxes".into() } else { "Inbox".into() }, Glyph::Inbox) });
            out.push(entry(MailScope::Starred, "Starred".into(), Glyph::Starred));
        }
        for (n, b) in dir.unified.iter().enumerate() {
            let role = Role::of(&b.role);
            // "All mail" is Gmail's place: with no Gmail account it isn't listed. One folder
            // account shows its own Archive folder there instead (round 18: the special folders
            // under their plain names); with several, each has its Archive among its own places.
            if role == Role::All && !dir.any_labels() {
                if !many
                    && let Some(archive) = dir.accounts.first().and_then(|a| dir.boxes_of(&a.info.id).find(|x| !x.hidden && Role::of(&x.role) == Role::Archive))
                {
                    out.push(SwitchEntry { account: Some(archive.account.clone()), role: Some(Role::Archive), ..entry(scope_of(archive), nav_name(archive).to_owned(), Glyph::Archive) });
                }
                continue;
            }
            let label = match role {
                Role::Inbox if many => "All inboxes".to_owned(),
                _ => nav_name(b).to_owned(),
            };
            let (unread, strong) = match role {
                Role::Inbox => (dir.shown_unread(&scope_of(b)), true),
                Role::Drafts => (b.count.total, false),
                _ => (0, false),
            };
            out.push(SwitchEntry { role: Some(role), unread, strong, group_start: n == 2, ..entry(scope_of(b), label, glyph_of(role, false)) });
            if role == Role::Sent {
                out.extend(scheduled.take());
            }
        }
        // No cross-account Sent to sit under: after the cross-account places.
        out.extend(scheduled.take());
        let current = dir.account_of(&self.route.scope).map(|a| a.info.id.clone());
        let mut labels_of: Vec<SwitchEntry> = Vec::new();
        for (i, a) in dir.accounts.iter().enumerate() {
            let read_only = Rights::of(a).read_only();
            let id = a.info.id.clone();
            let labels = !dir::folders(a);
            let visible: Vec<&inbox_api::BoxInfo> = dir.boxes_of(&id).filter(|b| !b.hidden).collect();
            if many {
                if let Some(inbox) = visible.iter().find(|b| Role::of(&b.role) == Role::Inbox) {
                    out.push(SwitchEntry { account: Some(id.clone()), role: Some(Role::Inbox), unread: dir.shown_unread(&scope_of(inbox)), strong: true, group_start: i == 0, read_only, ..entry(scope_of(inbox), a.info.name.clone(), Glyph::Account) });
                }
                let open = current.as_deref() == Some(id.as_str());
                if !open && !self.all_labels {
                    continue;
                }
                // The account in view opens to its own places, under its inbox.
                for b in visible.iter().filter(|b| open && !matches!(Role::of(&b.role), Role::Inbox | Role::Other)) {
                    let role = Role::of(&b.role);
                    let unread = if role == Role::Drafts { b.count.total } else { 0 };
                    out.push(SwitchEntry { account: Some(id.clone()), role: Some(role), unread, read_only, depth: 1, ..entry(scope_of(b), nav_name(b).to_owned(), glyph_of(role, labels)) });
                }
            }
            // Gmail's are labels, every other account's folders (the glossary; round 18).
            let mut first = true;
            let others: Vec<_> = visible.iter().filter(|b| Role::of(&b.role) == Role::Other).collect();
            // How deep each one shows, so a child steps in one from its parent as drawn.
            let mut shown_depth: std::collections::HashMap<&str, u8> = std::collections::HashMap::new();
            for b in others.iter().copied() {
                // Nested only under a parent that's listed here; one that isn't (hidden, or
                // missing from the directory) shows at the top with its whole path, rather than
                // under whatever label sorts above it (W5). A folder the server keeps under a
                // special one ("INBOX/Projects") names it by its plain name: "Inbox / Projects".
                let parent_depth = b.parent.as_deref().and_then(|p| others.iter().any(|x| x.id == p).then(|| shown_depth.get(p).copied()).flatten());
                let parent_listed = parent_depth.is_some();
                let (leaf, depth) = if let Some(d) = parent_depth {
                    (if b.leaf.trim().is_empty() { b.name.clone() } else { b.leaf.clone() }, (d + 1).min(4))
                } else if b.depth == 0 {
                    (if b.leaf.trim().is_empty() { b.name.clone() } else { b.leaf.clone() }, 0)
                } else {
                    let special = b.parent.as_deref().and_then(|p| visible.iter().find(|x| x.id == p)).filter(|x| Role::of(&x.role) != Role::Other);
                    // What's below the special folder: the path after its name ("INBOX/" in any
                    // case), else the leaf of a direct child.
                    let rest = special.and_then(|s| {
                        let n = s.name.len();
                        let under = b.name.get(..n).is_some_and(|h| h.eq_ignore_ascii_case(&s.name)) && b.name[n..].starts_with('/');
                        if under { Some(b.name[n + 1..].to_owned()) } else { (b.depth == s.depth + 1 && !b.leaf.trim().is_empty()).then(|| b.leaf.clone()) }
                    });
                    match (special, rest) {
                        (Some(s), Some(rest)) => (format!("{} / {}", nav_name(s), rest.replace('/', " / ")), 0),
                        _ => (b.name.replace('/', " / "), 0),
                    }
                };
                shown_depth.insert(b.id.as_str(), depth);
                // After every account: an account below would read as one of them.
                labels_of.push(SwitchEntry {
                    id: Some(b.id.clone()),
                    parent: b.parent.clone().filter(|_| parent_listed),
                    kids: others.iter().any(|x| x.parent.as_deref() == Some(b.id.as_str())),
                    account: Some(id.clone()),
                    role: Some(Role::Other),
                    unread: dir.shown_unread(&scope_of(b)),
                    has_unread: b.provider.as_ref().map_or(b.count.unread > 0, |p| p.unread > 0),
                    group_start: first,
                    read_only,
                    depth,
                    group: first.then(|| crate::words::mailboxes_group(!labels, many.then_some(a.info.name.as_str()))),
                    ..entry(scope_of(b), if b.name == REMINDERS { nav_name(b).to_owned() } else { leaf }, glyph_of(Role::Other, labels))
                });
                first = false;
            }
        }
        out.extend(labels_of);
        out
    }

    /// More than one tab is in sight.
    pub fn has_tabs(&self) -> bool {
        self.live_tabs().len() > 1
    }

    pub fn has_switcher(&self) -> bool {
        self.view.spec.scope == inbox_core::views::Scope::Navigator && !self.view.navigator
    }

    /// The open bundle a conversation shows under, if any.
    pub fn bundle_of(&self, key: &Key) -> Option<&'static str> {
        let i = self.list.index.get(key)?;
        match self.list.row(*i) {
            Some(Row::Member { stack, .. }) => Some(stack),
            _ => None,
        }
    }

    /// The visible rows, as the list reports them, so pages load ahead of them.
    /// A row in the middle of what's in sight that can be chosen (the range has rows past both edges).
    pub fn middle_in_sight(&self) -> Option<Item> {
        (usize::midpoint(self.visible.start, self.visible.end)..self.visible.end).find_map(|i| self.list.row(i).and_then(row_item))
    }
    pub fn hover_at(&self) -> Option<[f32; 2]> {
        self.hover_at
    }

    /// The rows in sight, as the list last reported them.
    pub fn visible(&self) -> Range<usize> {
        self.visible.clone()
    }

    pub fn set_visible(&mut self, range: Range<usize>) {
        // A jump of more than two screens at once (the scroll bar dragged, a fling, End): the
        // date bubble shows while it goes on, and a second after.
        let screens = (self.visible.end - self.visible.start).max(1) * 2;
        if self.list.total() > 200 && range.start.abs_diff(self.visible.start) > screens {
            self.bubble_until = self.last_now + 1.0;
        }
        let moved = self.visible != range;
        self.visible = range;
        if self.list.has_unpublished() && self.list.published_end() < self.visible.end + PUBLISH_AHEAD {
            self.evict_and_publish();
        }
        if self.missing().is_some() {
            self.want_more = true;
        }
        if moved && self.open_key().is_none() {
            self.plan_ahead();
        }
    }

    /// The rows the view and its read-ahead need that aren't held: where to ask from, and how
    /// many. After the held rows, before them, or (a jump: the end, a dragged scroll bar)
    /// away from them, without the middle.
    fn missing(&self) -> Option<(usize, usize)> {
        let total = self.list.total();
        // The demo can't act on a whole mailbox in one engine action, so picking everything
        // there holds every row (a few hundred) for the action to go through one by one.
        if (self.pick_all && !self.one_action()) || self.hold_all {
            let (lo, end) = (self.list.lo(), self.list.end());
            return if end < total { Some((end, 2 * PAGE)) } else if lo > 0 { let s = lo.saturating_sub(2 * PAGE); Some((s, lo - s)) } else { None };
        }
        if total == 0 {
            return None;
        }
        let ahead = if self.visible.start > 0 { SCROLL_AHEAD } else { AHEAD };
        let need = self.visible.start.saturating_sub(ahead)..(self.visible.end + ahead).min(total);
        if need.start >= need.end {
            return None;
        }
        let (lo, end) = (self.list.lo(), self.list.end());
        if need.start >= lo && need.end <= end {
            return None;
        }
        if need.end > end && need.start <= end {
            return Some((end, PAGE));
        }
        if need.start < lo && need.end >= lo {
            let start = lo.saturating_sub(PAGE);
            return Some((start, lo - start));
        }
        Some((need.start, (need.end - need.start).clamp(1, 2 * PAGE)))
    }

    /// Lets go of rows far from the view (not while every page is being picked) and publishes
    /// the current held rows to the virtual list in a single `version` bump.
    fn evict_and_publish(&mut self) {
        if !((self.pick_all && !self.one_action()) || self.hold_all || self.list.total() == 0) {
            let mut keep = self.visible.start.saturating_sub(KEEP)..self.visible.end + KEEP;
            if let Some(at) = self.cursor().and_then(|c| self.list.position(&c)) {
                keep = keep.start.min(at.saturating_sub(32))..keep.end.max(at + 32);
            }
            let had = (self.list.lo(), self.list.end());
            self.list.evict(keep);
            // Rows taken out here and not yet answered are counted against the held range; once
            // that range moves they'd skew the offsets, so the window is read again (review 11).
            if had != (self.list.lo(), self.list.end()) && !self.list.removed.is_empty() {
                self.schedule_reload();
            }
        }
        self.list.publish_keys();
        self.revs.list += 1;
    }

    /// Whether "everything in this mailbox" can be one engine action: an account's (not the
    /// demo's) mailbox, every account in it able to change mail. Else it goes row by row, with
    /// every row held first.
    /// Never in a split: the engine's whole-mailbox action is the whole inbox.
    pub(super) fn one_action(&self) -> bool {
        !self.splits_here() && self.one_action_in(&self.route.scope)
    }

    /// The same for any mailbox (the sidebar's Mark All as Read).
    pub fn one_action_in(&self, scope: &MailScope) -> bool {
        if self.dir.demo() {
            return false;
        }
        let writable = |a: &inbox_api::Account| !Rights::of(a).read_only();
        match scope {
            MailScope::Mailbox(id) => self.dir.mailbox(id).and_then(|b| self.dir.account(&b.account)).is_none_or(writable),
            _ => self.dir.accounts.iter().all(writable),
        }
    }

    // The engine.

    /// The engine opened the profile.
    pub fn engine_ready(&mut self) {
        self.ready = true;
        self.want_dir = true;
        self.unsub_asks.push(Req::SetAutoImages(self.settings.auto_images));
        self.start_load(LoadKind::Replace);
    }

    /// The requests to send now, for what's wanted and not already asked.
    pub fn pump(&mut self) -> Vec<Req> {
        let mut out = Vec::new();
        // In Scheduled the clock moves on with time ("Today" and "Tomorrow"): no list page lands there.
        if self.in_scheduled() {
            self.clock.now_ms = crate::compose::now_ms();
        }
        if !self.ready {
            return out;
        }
        if self.want_dir && !self.dir_busy {
            self.want_dir = false;
            self.dir_busy = true;
            out.push(Req::Directory);
        }
        // The Scheduled place is the app's own: the engine has no list for it. Whatever would
        // read one lands an empty list instead (its rows are `scheduled()`).
        if self.in_scheduled() {
            self.reload_due = None;
            self.want_more = false;
            self.probe = None;
            if self.load.take().is_some() {
                self.held = None;
                self.list = List { revision: self.list.revision.max(1), epoch: self.epoch, title: crate::words::SCHEDULED.to_owned(), version: self.list.version + 1, base: Some(0), ..List::default() };
                self.revs.list += 1;
            }
        }
        // The date bubble's months: asked once per mailbox and revision while it shows.
        if !self.months_busy
            && self.last_now < self.bubble_until
            && self.finder.is_none()
            && !self.in_scheduled()
            && self.months.as_ref().is_none_or(|(s, r, _)| *s != self.scope_id() || *r != self.list.revision)
        {
            self.months_busy = true;
            out.push(Req::Months { scope: self.scope_id(), revision: self.list.revision });
        }
        // Fresh sign-ins across the inboxes: read again whenever the directory moves on.
        out.extend(self.signin_request());
        // "Go to date…": the next row to read.
        // Parked after a stale read: it starts again once the list has been read again.
        let (rev, total) = (self.list.revision, self.list.total());
        if let Some(p) = &mut self.probe
            && p.parked.is_some_and(|r| r != rev)
        {
            p.parked = None;
            p.lo = 0;
            p.hi = total;
        }
        if let Some(p) = &mut self.probe
            && !p.busy
            && p.parked.is_none()
            && self.load.is_none()
        {
            p.busy = true;
            // One read (round 6): the engine lands on the month's last day, its heading or
            // first conversation (or the next older), and says where (first_ordinal). Was a
            // halving over row offsets, sixteen reads at 50,000.
            let last_day = jiff::Timestamp::from_millisecond(p.before_ms)
                .ok()
                .map(|t| t.to_zoned(inbox_core::time::zone()))
                .and_then(|z| z.checked_sub(jiff::Span::new().days(1)).ok())
                .and_then(|z| z.start_of_day().ok())
                .map_or(p.before_ms - 86_400_000, |z| z.timestamp().as_millisecond());
            out.push(Req::Probe { round: self.round, at: 0, query: self.query(Some(format!("date:{last_day}")), Some(self.list.revision), 3) });
        }
        // A change's reload, when it's due (at most every RELOAD_GAP during a sync).
        // Not while a whole-mailbox action is on its way: the rows it took out here would come
        // back for a moment (review 6). Its answer reads the list again.
        if self.load.is_none() && self.list_busy.is_none() && self.all_acts.is_empty() && self.reload_due.is_some_and(|t| self.last_now >= t) && !self.first_gather() {
            self.reload_due = None;
            self.last_reload = self.last_now;
            // First what changed (ListChanges): changes all below the rows held (older mail
            // downloading) leave the window as it is; anything else reloads it.
            if self.finder.is_none() && !self.bundled_here() && !self.splits_here() && self.route.stack.is_none() && self.list.revision > 0 && self.list.held().iter().any(|r| matches!(r, Row::Thread(_))) {
                self.list_busy = Some(self.round);
                out.push(Req::Changes { round: self.round, scope: self.scope_string(), since: self.list.revision });
            } else {
                self.start_load(LoadKind::Buffer);
            }
        }
        let replace_ready = matches!(self.load, Some(Load { kind: LoadKind::Replace, round }) if self.list_busy != Some(round));
        if self.list_busy.is_none() || replace_ready {
            if let Some(load) = self.load {
                let (after, at, limit) = match &self.incoming {
                    Some(inc) => (inc.next.clone().or_else(|| Some(inc.cursor_at(inc.end()))), Some(inc.revision), PAGE),
                    // A refresh reads from the view's read-ahead down, at the revision the
                    // engine said (a wrong one is Stale, and it reads from the top).
                    // After a move: from the first row in view, found by its date in this server's list.
                    None if load.kind == LoadKind::Buffer && self.move_anchor.is_some() => {
                        let day = self.move_anchor.take().unwrap_or_default();
                        (Some(format!("date:{day}")), None, self.refresh_target(None).saturating_sub(self.visible.start).clamp(FIRST_PAGE, PAGE))
                    }
                    None if load.kind == LoadKind::Buffer && self.refresh_start() > 0 => {
                        let start_idx = self.list.engine_index(self.refresh_start());
                        (Some(format!("offset:{start_idx}")), None, PAGE)
                    }
                    None => (None, None, if load.kind == LoadKind::Buffer { self.refresh_target(None).clamp(FIRST_PAGE, PAGE) } else { FIRST_PAGE }),
                };
                self.list_busy = Some(load.round);
                out.push(Req::View { round: load.round, query: self.query(after, at, limit) });
            } else if self.want_more {
                self.want_more = false;
                if let Some((start, limit)) = self.missing() {
                    self.list_busy = Some(self.round);
                    let after = self.list.cursor_at(start);
                    out.push(Req::View { round: self.round, query: self.query(Some(after), Some(self.list.revision), limit) });
                }
            }
        }
        // Fast WAL reader path: always runs on the independent reader thread with bodies bundled
        // in one round-trip, never blocked behind list reloads or writer-worker sync/writes.
        let list_settled = self.load.is_none() && self.list_busy.is_none();
        if !self.reader_busy
            && let Some((key, _open, after)) = self.want_reader.clone()
        {
            self.want_reader = None;
            self.reader_busy = true;
            // A windowed conversation reads again from its window, never all of it.
            let tail = after.is_none() && self.reader.tail && self.reader.key.as_ref() == Some(&key);
            let after = after.or_else(|| self.reader.window_start.clone().filter(|_| !tail && self.reader.windowed && self.reader.key.as_ref() == Some(&key)));
            out.push(if tail {
                Req::Tail { key }
            } else {
                Req::Reader { key, after }
            });
        }
        // Writer-worker side-effect for opening (Google pin/eager hydrate, open_request, demo
        // read-mark) runs in parallel without blocking the reader's first frame.
        if !self.open_busy
            && let Some(key) = self.want_open.clone()
            && (list_settled || !self.marks_on_open(&key))
        {
            self.want_open = None;
            self.open_busy = true;
            out.push(Req::Open { key, query: self.query(None, None, FIRST_PAGE), revision: self.list.revision });
        }
        if let Some((key, before)) = self.reader.want_earlier.take() {
            out.push(Req::Earlier { key, before, refresh: false });
        }
        if !self.reader.refreshing
            && let (Some(key), Some(before)) = (self.reader.key.clone(), self.reader.refresh_before.take())
        {
            self.reader.refreshing = true;
            out.push(Req::Earlier { key, before, refresh: true });
        }
        if let Some((key, text)) = self.reader.want_find.take() {
            out.push(Req::FindIn { key, text });
        }
        while self.hydrating.len() < HYDRATING && !self.hydrate.is_empty() {
            let (key, message) = self.hydrate.remove(0);
            self.hydrating.push((key.clone(), message.clone()));
            out.push(Req::Hydrate { key, message });
        }
        if let Some(key) = self.reader.key.clone() {
            while self.reader.asking_body.len() < HYDRATING && !self.reader.want_body.is_empty() {
                let message = self.reader.want_body.remove(0);
                self.reader.asking_body.push(message.clone());
                out.push(Req::Body { key: key.clone(), message });
            }
        }
        // The next conversation's missing text, when its page was read while it was further off
        // (its page came while another was next, so nothing was downloaded for it then): asked
        // for once it's next, as a page arriving then would have it. Without this, a step onto a
        // conversation read two steps ahead waited for its unread message's download (the real
        // copy's "first sixty" miss, one step in sixty for eight rounds).
        if let Some(next) = self.ahead.order.first().cloned()
            && self.ahead.hydrated_next.as_ref() != Some(&next)
            && self.reader.key.as_ref() != Some(&next)
            && let Some(page) = self.ahead.page(&next)
        {
            // An account that can't sync but hasn't failed a download this session is tried too
            // (once per conversation), not on a metered or constrained network: downloads often
            // still work then, and a failure is known a step early (text_wont_come), so the step
            // shows why at once instead of loading lines.
            let path = self.dir.account(&next.account).map(|a| a.prefetch.path);
            let probe = self.account_trouble(&next.account) == Some(Trouble::Server)
                && !self.failing_fetch.contains(&next.account)
                && !matches!(path, Some(inbox_api::NetworkPath::Metered | inbox_api::NetworkPath::Constrained | inbox_api::NetworkPath::Offline))
                && std::env::var_os("INBOX_READ_AHEAD_OFF").is_none();
            let allowed = self.is_demo(&next.account) || self.fetch_ahead(&next.account) || probe;
            // A probe asks for one message; the rest come on landing, as before.
            let most = if probe && !self.fetch_ahead(&next.account) && !self.is_demo(&next.account) { 1 } else { usize::MAX };
            let wants: Vec<(Key, String)> = if allowed {
                opens_in_full(page).filter(|m| m.content == ContentState::NotLoaded && m.header.fetchable).take(most).map(|m| (next.clone(), m.header.id.clone())).collect()
            } else {
                Vec::new()
            };
            // Marked only once asked: an account that can't fetch now is asked again once it can.
            if allowed {
                self.ahead.hydrated_next = Some(next);
            }
            for want in wants {
                if !self.hydrate.contains(&want) && !self.hydrating.contains(&want) {
                    self.hydrate.push(want);
                }
            }
        }
        // Passively warm sibling inbox splits' first pages (routed to inbox-queries-bg) so
        // clicking or Tabbing to any split swaps rows synchronously on Frame 0.
        if self.splits_here()
            && self.ready()
            && self.load.is_none()
            && self.list_busy.is_none()
            && self.warm_split_asking.is_none()
            && !self.in_drafts()
            && !self.in_scheduled()
            && self.route.stack.is_none()
            && !self.route.more
        {
            let scope = self.route.scope.clone();
            if let Some(tab) = self
                .list
                .sections
                .iter()
                .filter(|s| s.count.total > 0)
                .map(|s| s.id)
                .find(|&id| Some(id) != self.list.active_tab && !self.split_cache.contains_key(&(scope.clone(), id)))
            {
                let mut q = self.query(None, None, FIRST_PAGE);
                q.route.tab = Some(tab);
                q.passive = true;
                self.warm_split_asking = Some((scope.clone(), tab));
                out.push(Req::WarmSplit { scope, tab, query: q });
            }
        }
        // Reading ahead waits for the reader's own requests and any tab/place navigation: one page and two bodies at a time.
        if !self.reader_busy && self.want_reader.is_none() && self.reader.want_body.is_empty() && self.reader.asking_body.is_empty() && !matches!(self.load, Some(Load { kind: LoadKind::Replace, .. })) {
            if self.ahead.asking.is_none()
                && let Some(key) = self.launch_read.clone().filter(|k| self.ahead.page(k).is_none() && self.reader.key.as_ref() != Some(k)).or_else(|| self.ahead.order.iter().find(|k| self.ahead.page(k).is_none() && self.reader.key.as_ref() != Some(*k)).cloned())
            {
                self.ahead.asking = Some(key.clone());
                out.push(Req::Ahead { key });
            }
            while self.ahead.asking_body.len() < 2 && !self.ahead.want_body.is_empty() {
                let (key, message) = self.ahead.want_body.remove(0);
                self.ahead.asking_body.push((key.clone(), message.clone()));
                out.push(Req::AheadBody { key, message });
            }
        }
        // An account's change goes at the newest revision heard of, so it needn't wait for the
        // list to be read again (a bulk action's 160 archives each waited on a reload: 4B1); the
        // demo's changes are made against the list's revision and wait for it.
        // After an account's change commits (or comes back Stale), the next goes once the engine
        // has said its new revision (a change event), or after 150 ms at one past the last.
        let heard = self.list.revision.max(self.latest);
        let waiting = self.act_rev > 0 && heard <= self.act_rev && self.last_now - self.act_answered_at < 0.15;
        if !self.act_busy
            && self.acts.is_empty()
            && !waiting
            && let Some((id, scope, action, except, keys)) = self.all_acts.front()
        {
            self.act_busy = true;
            let revision = match self.all_fixed.get(id) {
                Some(r) => *r,
                None if self.act_rev > 0 && heard <= self.act_rev => self.act_rev + 1,
                None => heard,
            };
            self.act_rev = revision;
            out.push(Req::ActAll { id: *id, scope: scope.clone(), revision, action: action.clone(), except: except.clone(), keys: keys.clone() });
        }
        if !self.act_busy
            && let Some(a) = self.acts.front()
            && (list_settled || a.mail.is_some())
            && !(a.mail.is_some() && waiting)
        {
            self.act_busy = true;
            // At the newest revision heard of: each archive of a bulk one moves the engine on, and
            // the list needn't be read again between them (4B1).
            let revision = if a.mail.is_some() && self.act_rev > 0 && heard <= self.act_rev { self.act_rev + 1 } else { heard };
            self.act_rev = revision;
            out.push(Req::Act { id: a.id, target: a.target.clone(), query: self.query(None, None, FIRST_PAGE), revision, edit: a.edit, mail: a.mail.clone(), until: a.until });
        }
        if !self.undo_busy
            && let Some(op) = self.undos.pop_front()
        {
            self.undo_busy = true;
            // Undone before every account's part answered: nothing more is said of it.
            self.forget_parts(op);
            out.push(Req::Undo { op, mail: self.mail_op_ids.contains(&op) });
        }
        if !self.sum_busy
            && !self.want_sums.is_empty()
        {
            let (op, sum) = self.want_sums[0];
            self.sum_busy = true;
            out.push(Req::Summary { op, parts: matches!(sum, Sum::Bulk { .. }) });
        }
        if !self.receipt_busy
            && self.want_receipts
            && let Some(op) = self.mail_ops.first().map(|m| m.op)
        {
            self.want_receipts = false;
            self.receipt_busy = true;
            out.push(Req::Receipt { op });
        }
        if !self.find_busy
            && let Some((text, scope, after)) = self.want_find.take()
        {
            self.find_busy = true;
            out.push(Req::SearchMail { text, scope, after });
        }
        out.extend(self.person_request());
        out.extend(self.know_request());
        out.extend(self.browse_requests());
        if std::mem::take(&mut self.want_close) {
            out.push(Req::CloseReader);
        }
        if self.want_draft_rows && !self.draft_rows_busy && self.in_drafts() {
            self.want_draft_rows = false;
            self.draft_rows_busy = true;
            let account = match &self.route.scope {
                MailScope::Mailbox(id) => self.dir.mailbox(id).map(|b| b.account.clone()).filter(|a| !a.is_empty()),
                _ => None,
            };
            out.push(Req::DraftRows { account });
        }
        for (account, scope) in self.want_scopes.drain(..) {
            out.push(Req::VisibleScope { account, scope });
        }
        self.rows_in_view(&mut out);
        // Files already on this computer, in the messages shown in full: where they are, for
        // their pictures and for dragging them out.
        // Small forwarded messages and invitations are fetched to say what they are.
        if let Some(page) = self.reader.page.as_ref() {
            let mut peeks = Vec::new();
            let online = !self.unreachable(&page.key.account) && !self.is_demo(&page.key.account);
            // Turns show the photos people send as photos: fetched by themselves where the app
            // already fetches ahead (not on a metered connection), and the demo's from its own
            // source.
            let turns = self.turns();
            let photos = turns && (self.is_demo(&page.key.account) || (online && self.fetch_ahead(&page.key.account)));
            for (n, m) in page.messages.iter().enumerate() {
                if self.shows_in_full(page, n) {
                    let worth = |a: &inbox_api::Header| a.attachments.iter().filter(|a| !a.inline && (a.cached || (online && a.downloadable && a.size <= files::FACTS_MAX && files::special(&a.mime, &a.name) != files::Special::Other))).map(|a| (m.header.id.clone(), a.id.clone())).collect::<Vec<_>>();
                    peeks.extend(worth(&m.header));
                }
                if turns {
                    peeks.extend(crate::parts::thread::turns::photos(m).into_iter().filter(|a| a.cached || (photos && a.downloadable && a.size <= files::PHOTO_MAX)).map(|a| (m.header.id.clone(), a.id.clone())));
                }
                if (turns || self.shows_in_full(page, n)) && m.header.text.as_deref().is_some_and(quote::has_image_placeholder) {
                    peeks.extend(
                        m.header
                            .attachments
                            .iter()
                            .filter(|a| a.mime.starts_with("image/") && (a.cached || ((photos || (online && self.fetch_ahead(&page.key.account))) && a.downloadable && a.size <= files::PHOTO_MAX)))
                            .map(|a| (m.header.id.clone(), a.id.clone())),
                    );
                }
            }
            let key = page.key.clone();
            for (m, a) in peeks {
                self.files.peek(&key, &m, &a);
            }
        }
        let (asks, cancels) = self.files.take();
        out.extend(asks.into_iter().map(Req::Attachment));
        out.extend(cancels.into_iter().map(Req::CancelAttachment));
        out.append(&mut self.unsub_asks);
        out.extend(self.split_asks());
        out
    }

    /// Demo mail: its files are facts with no bytes behind them.
    pub fn is_demo(&self, account: &str) -> bool {
        self.dir.account(account).is_some_and(|a| a.info.kind == "synthetic")
    }
    pub fn files(&self) -> &files::Files {
        &self.files
    }
    pub fn files_mut(&mut self) -> &mut files::Files {
        &mut self.files
    }
    /// The engine took this attachment request as `request`.
    pub fn file_sent(&mut self, a: &files::Ask, request: u64) {
        self.files.sent(a, request);
    }
    /// How far an attachment's fetch has got.
    pub fn transfer(&mut self, p: &inbox_api::TransferProgress) {
        if self.files.progress(p) {
            self.revs.reader += 1;
        }
    }
    /// The open conversation's message `message`'s file `part`: the conversation's key, the
    /// file's name and whether it can be fetched.
    fn file_info(&self, message: &str, part: &str) -> Option<(Key, FileFacts)> {
        let page = self.reader.page.as_ref()?;
        let m = page.messages.iter().find(|m| m.header.id == message)?;
        let f = m.header.attachments.iter().find(|a| a.id == part)?;
        Some((page.key.clone(), FileFacts { name: f.name.clone(), mime: f.mime.clone(), downloadable: f.downloadable }))
    }

    /// Opening this conversation marks it read in the engine (the demo's mail).
    fn marks_on_open(&self, key: &Key) -> bool {
        self.dir.account(&key.account).is_none_or(|a| a.info.kind == "synthetic")
    }

    /// A request the engine didn't take (it was full or stopping): ask again later.
    pub fn unsent(&mut self, req: Req) {
        match req {
            Req::Directory => {
                self.dir_busy = false;
                self.want_dir = true;
            }
            Req::View { round, query } => {
                if self.list_busy == Some(round) {
                    self.list_busy = None;
                }
                if query.after.is_some() && self.load.is_none() {
                    self.want_more = true;
                }
            }
            Req::Changes { round, .. } => {
                if self.list_busy == Some(round) {
                    self.list_busy = None;
                }
                self.schedule_reload();
            }
            Req::Probe { .. } => {
                if let Some(p) = &mut self.probe {
                    p.busy = false;
                }
            }
            Req::Months { .. } => self.months_busy = false,
            Req::SignIns => self.signin_unsent(),
            Req::Reader { key, after } => {
                self.reader_busy = false;
                self.want_reader.get_or_insert((key, false, after));
            }
            Req::Tail { key } => {
                self.reader_busy = false;
                self.want_reader.get_or_insert((key, false, None));
            }
            Req::Earlier { before, refresh, .. } => {
                if refresh {
                    self.reader.refreshing = false;
                    self.reader.refresh_before.get_or_insert(before);
                } else {
                    self.reader.asking_earlier = false;
                }
            }
            Req::FindIn { .. } => {}
            Req::Open { key, .. } => {
                self.open_busy = false;
                self.want_open.get_or_insert(key);
            }
            Req::Hydrate { key, message } => {
                self.hydrating.retain(|(k, m)| !(*k == key && *m == message));
                self.hydrate.push((key, message));
            }
            Req::Body { key, message } => {
                if self.reader.key.as_ref() == Some(&key) {
                    self.reader.asking_body.retain(|m| *m != message);
                    self.reader.want_body.push(message);
                }
            }
            Req::Act { .. } | Req::ActAll { .. } => self.act_busy = false,
            Req::Undo { op, .. } => {
                self.undo_busy = false;
                self.undos.push_front(op);
            }
            Req::Receipt { .. } => {
                self.receipt_busy = false;
                self.want_receipts = true;
            }
            // Still in want_sums: asked again.
            Req::Summary { .. } => self.sum_busy = false,
            Req::SearchMail { text, scope, after } => {
                self.find_busy = false;
                self.want_find.get_or_insert((text, scope, after));
            }
            Req::CloseReader => self.want_close = true,
            Req::Person { address, to } => self.person_answer(address, to, None),
            Req::Know(k) => self.know_unsent(k),
            Req::DraftRows { .. } => {
                self.draft_rows_busy = false;
                self.want_draft_rows = true;
            }
            Req::Attachment(a) => self.files.unsent(a),
            Req::CancelAttachment(_) => {}
            Req::Files(a) => self.browse_unsent(a),
            r @ (Req::Unsubscribe { .. } | Req::AllowImages { .. } | Req::ForbidImages { .. } | Req::SetAutoImages(_) | Req::Invitation { .. } | Req::RespondInvitation { .. } | Req::SenderGroups | Req::SenderChoice { .. } | Req::ScreenedSenders | Req::Screener { .. }) => self.unsub_asks.push(r),
            Req::WarmSplit { .. } => self.warm_split_asking = None,
            Req::Ahead { .. } => self.ahead.asking = None,
            Req::AheadBody { key, message } => {
                self.ahead.asking_body.retain(|(k, m)| !(*k == key && *m == message));
                self.ahead.want_body.push((key, message));
            }
            Req::VisibleScope { account, scope } => {
                self.scopes_sent.remove(&account);
                self.want_scopes.push((account, scope));
            }
            Req::RowsInView { account, .. } => {
                self.rows_sent.remove(&account);
            }
            Req::SplitCount { id, scope, .. } => self.split_unsent(id, scope),
        }
    }

    /// What's on screen, said again: an engine that started afresh hasn't heard it.
    pub fn say_scopes_again(&mut self) {
        self.want_scopes.extend(self.scopes_sent.iter().map(|(a, s)| (a.clone(), s.clone())));
        self.rows_sent.clear();
    }

    /// Each IMAP account's conversations on screen and the next screenful, when they change
    /// (a screenful of scrolling, rows arriving, another place): the engine reads their list
    /// previews first, and on an expensive or constrained network only theirs (Gmail's rows
    /// carry their own).
    fn rows_in_view(&mut self, out: &mut Vec<Req>) {
        let (start, end) = (self.visible.start, self.visible.end);
        // A screenful, no more than the rows read ahead (so the window's rows all arrive).
        let screen = end.saturating_sub(start).clamp(1, AHEAD);
        if !(self.rows_window.start <= start && end <= self.rows_window.end) {
            // The next screenful the way the list goes (below going down, above going up): a
            // screenful of scrolling either way says it again, not every row.
            self.rows_window = if start < self.rows_window.start { start.saturating_sub(screen)..end } else { start..end + screen };
        }
        // Not while rows in it are still on their way: a half-read window isn't what's in view.
        if (self.rows_window.start..self.rows_window.end.min(self.list.total())).any(|i| self.list.row(i).is_none()) {
            return;
        }
        let mut now: HashMap<String, Vec<String>> = HashMap::new();
        for i in self.rows_window.clone() {
            if let Some(Row::Thread(s) | Row::Member { row: s, .. }) = self.list.row(i)
                && s.facts.preview.is_empty()
                && self.dir.account(&s.key.account).is_some_and(|a| !matches!(a.info.kind.as_str(), "google" | "synthetic"))
            {
                let ids = now.entry(s.key.account.clone()).or_default();
                if ids.len() < 200 && !ids.contains(&s.key.id) {
                    ids.push(s.key.id.clone());
                }
            }
        }
        let mut accounts: Vec<String> = now.keys().chain(self.rows_sent.keys()).cloned().collect();
        accounts.sort();
        accounts.dedup();
        for account in accounts {
            let conversations = now.remove(&account).unwrap_or_default();
            if self.rows_sent.get(&account).is_none_or(|was| *was != conversations) && (!conversations.is_empty() || self.rows_sent.contains_key(&account)) {
                self.rows_sent.insert(account.clone(), conversations.clone());
                out.push(Req::RowsInView { account, conversations });
            }
        }
    }

    /// The engine's notice that mail changed.
    pub fn changed(&mut self, c: Changed) {
        self.splits_changed(&c);
        self.latest = self.latest.max(c.revision);
        // Cleanup's groups and the screener's senders follow the list (clean.rs, screen.rs).
        self.clean_changed(c.list || c.whole_account);
        self.screen_changed(c.list || c.whole_account);
        // Search's results hold still while mail arrives or changes; Refresh catches up.
        if let Some(f) = &mut self.finder
            && !f.answered.is_empty()
            && !f.stale
            // News for the results: a conversation this search didn't change itself (a result read
            // as it's previewed is its own), a whole account, or the list with no conversation
            // named. Counts and names alone (the directory) aren't, nor is a message's text coming
            // down as it's read ahead (it moves no count).
            && (c.whole_account || (c.list && c.directory && c.threads.iter().any(|k| !f.touched.contains(k))) || (c.threads.is_empty() && c.list))
        {
            // The person is still at the field (not working in the results): the results just
            // catch up, quietly. Only once they're in the results do they hold still and say
            // "Mail changed · Refresh" (3R4: the launch sync landing isn't news).
            if f.in_field || f.split.is_some() {
                f.stale = true;
                self.ask_find(None);
                if let Some(f) = &mut self.finder {
                    f.stale = false;
                }
            } else {
                f.stale = true;
            }
            self.revs.list += 1;
        }
        if self.in_drafts() {
            self.want_draft_rows = true;
        }
        if c.directory {
            self.want_dir = true;
        }
        // A change on its way may have reached the server, or been turned down.
        if !self.mail_ops.is_empty() && (c.list || c.reader) {
            self.want_receipts = true;
        }
        if c.list && c.revision > self.list.revision {
            self.schedule_reload();
        }
        if c.reader
            && let Some(key) = self.reader.key.clone()
            && (c.whole_account && c.accounts.contains(&key.account) || c.threads.contains(&key) || c.accounts.is_empty() && c.threads.is_empty())
        {
            self.want_reader.get_or_insert((key, false, None));
        }
        // A page read ahead that changed is read again when it's next wanted.
        if c.reader {
            let gone: Vec<Key> = self.ahead.pages.iter().map(|p| p.key.clone()).filter(|k| c.whole_account && c.accounts.contains(&k.account) || c.threads.contains(k) || c.accounts.is_empty() && c.threads.is_empty()).collect();
            for k in gone {
                self.ahead.forget(&k);
            }
        }
    }

    /// Read the list again for a change: at once after a quiet spell, else RELOAD_GAP after
    /// the last (a sync's changes come in bursts).
    fn schedule_reload(&mut self) {
        // The first rows of a first download, into the empty inbox: gathered (first_gather).
        if !self.gathered && self.list.total() == 0 && self.inbox_here() && self.downloading() {
            self.gathered = true;
            self.first_wait = Some(self.last_now + FIRST_GATHER);
        }
        let at = (self.last_reload + RELOAD_GAP).max(self.last_now);
        self.reload_due = Some(self.reload_due.map_or(at, |t| t.min(at)));
    }

    /// An Undo or Redo reloads the list at once: what it changed is wanted now, not RELOAD_GAP
    /// after the last reload (a sync's throttle).
    fn reload_now(&mut self) {
        self.last_reload = f64::NEG_INFINITY;
        if self.reload_due.is_some() {
            self.reload_due = Some(self.last_now);
        }
    }

    /// The engine lost notices: ask again for everything on screen.
    pub fn refresh_all(&mut self) {
        self.want_dir = true;
        if self.load.is_none() {
            self.start_load(LoadKind::Buffer);
        }
        if let Some(key) = self.reader.key.clone() {
            self.want_reader.get_or_insert((key, false, None));
        }
    }

    /// The first account of the person's own has finished its first check for new mail: new mail
    /// from here on could notify, so this is when to ask for notifications (never at launch).
    /// The Mac agent's prompt reads it.
    pub fn ready_to_notify(&self) -> bool {
        self.dir.accounts.iter().any(|a| a.info.kind != "synthetic" && (a.last_checked_ms.is_some() || self.dir.progress(&a.info.id).checked_ms.is_some()))
    }

    /// Ask the engine for the directory again (a write failed: the disk may be full).
    pub fn want_directory(&mut self) {
        self.want_dir = true;
    }

    /// An account's sync moved on.
    pub fn sync(&mut self, account: &str, state: SyncState, delta: &Delta) {
        // Removed, or a sync that couldn't save (the disk may be full: the directory says so,
        // and the engine sends no directory change for a write that failed), or the first
        // clean round after one (the disk has room again).
        let stored = |s: &SyncState| matches!(s, SyncState::Retry { cause: Fault::Storage, .. });
        let was = self.dir.account(account).is_some_and(|a| stored(&a.sync));
        // A first download's last page may change nothing but that it's over: no directory change
        // comes for that either, and the counts wait for it.
        let over = state == SyncState::Idle && self.dir.account(account).is_some_and(dir::Dir::climbing);
        if over || state == SyncState::Removed || stored(&state) || (self.dir.disk_full && state == SyncState::Idle) || (was && !stored(&state)) {
            self.want_dir = true;
        }
        // A first download (or a sync that brought mail) over with nothing listed here yet: the
        // list reads what it brought (when a gather for the first rows is over: a first round can
        // end before the download proper, with one message or none) and says it's syncing until
        // then (the counts may arrive first; Inbox zero isn't true yet). A routine check of an
        // empty inbox leaves Inbox zero alone.
        let ended = self.dir.account(account).is_some_and(|a| matches!(a.sync, SyncState::Syncing { .. })) && state == SyncState::Idle;
        let first = self.dir.account(account).is_some_and(|a| self.dir.never_synced(a) || dir::Dir::climbing(a));
        if self.list.total() == 0 && first {
            // How many have come over every round of it so far, for the line.
            let done = if ended { self.first_count.0 + delta.added } else { self.first_count.0 };
            self.first_count = (done, if ended { 0 } else { delta.added });
        }
        if ended && (first || delta.added > 0) && self.list.total() == 0 && self.inbox_here() {
            self.first_coming = Some(account.to_owned());
            self.schedule_reload();
            self.reload_now();
        }
        self.dir.set_sync(account, state, delta, now_ms());
        self.revs.dir += 1;
    }

    /// The inbox (every account's, or the starred) is the list here, not a mailbox or a search.
    fn inbox_here(&self) -> bool {
        self.finder.is_none() && !matches!(self.route.scope, MailScope::Mailbox(_))
    }

    /// An account of the person's own is in its first download.
    fn downloading(&self) -> bool {
        self.dir.accounts.iter().any(|a| a.info.kind != "synthetic" && (a.last_checked_ms.is_none() || matches!(a.backfill, inbox_api::BackfillState::NotStarted | inbox_api::BackfillState::Partial)))
    }

    /// The empty inbox gathering a first download's first rows: read as they came, they showed a
    /// row at a time, newer ones arriving above the one the cursor was on. The list reads them
    /// once, FIRST_GATHER after the first came (or when the sync ends), so the first inbox lands
    /// whole, newest first.
    fn first_gather(&self) -> bool {
        self.list.total() == 0 && self.first_wait.is_some_and(|t| self.last_now < t)
    }

    /// The empty inbox's line while a first inbox is on its way (a first download runs, or has
    /// ended and the list hasn't read it yet): "Syncing <account>, N messages so far…", the count
    /// over all its rounds, so it never steps back, and never Inbox zero in between.
    pub fn first_coming_note(&self) -> Option<String> {
        if self.list.total() != 0 || !self.inbox_here() {
            return None;
        }
        let downloading = |a: &&inbox_api::Account| a.info.kind != "synthetic" && (a.last_checked_ms.is_none() || matches!(a.backfill, inbox_api::BackfillState::NotStarted | inbox_api::BackfillState::Partial));
        let a = self.first_coming.as_deref().and_then(|id| self.dir.account(id)).or_else(|| self.dir.accounts.iter().find(downloading))?;
        let (done, now) = self.first_count;
        Some(dir::syncing_so_far(dir::line_name(a), done + now))
    }

    /// For a capture: the demo's accounts, as if they were the person's own.
    pub fn sample_own(&mut self, keep: usize) {
        self.dir.accounts.truncate(keep);
        for a in &mut self.dir.accounts {
            a.info.kind = "google".to_owned();
        }
        self.revs.dir += 1;
    }

    /// The app reads through another Mac's server: revisions, cursors and change numbers are that
    /// one's. The mail on screen stays until it's been read again (its keys are the same there); what
    /// was done keeps its undo for the Mac it was done through.
    pub fn moved(&mut self, from: Option<&str>, mac: &str, to: &str, now: f64) -> Effects {
        let mut fx = Effects::new();
        self.latest = 0;
        self.act_rev = 0;
        self.months = None;
        self.split_cache.clear();
        self.warm_split_asking = None;
        self.list.revision = self.list.revision.min(1);
        for e in &mut self.local {
            e.revision = 0;
        }
        self.open_reads.clear();
        let from = from.unwrap_or_default();
        let keep = |u: &UndoRef| match u {
            UndoRef::Ready(op) => UndoRef::Elsewhere { server: from.to_owned(), mac: mac.to_owned(), op: *op, label: false },
            UndoRef::Label(op) => UndoRef::Elsewhere { server: from.to_owned(), mac: mac.to_owned(), op: *op, label: true },
            UndoRef::Elsewhere { server, op, label: false, .. } if server == to => UndoRef::Ready(*op),
            UndoRef::Elsewhere { server, op, label: true, .. } if server == to => UndoRef::Label(*op),
            other => other.clone(),
        };
        for u in self.history.iter_mut() {
            u.undo = keep(&u.undo);
            u.group = u.group.iter().map(keep).collect();
        }
        if let Notice::Shown { undo, .. } = &mut self.notice
            && matches!(undo, UndoRef::Ready(_) | UndoRef::Label(_))
        {
            self.set_notice(Notice::None);
        }
        let was = Ops { mail_ops: std::mem::take(&mut self.mail_ops), ids: std::mem::take(&mut self.mail_op_ids), bulk: std::mem::take(&mut self.bulk_ops), labels: std::mem::take(&mut self.op_labels), label_undone: std::mem::take(&mut self.label_undone) };
        self.ops_elsewhere.insert(from.to_owned(), was);
        if let Some(o) = self.ops_elsewhere.remove(to) {
            (self.mail_ops, self.mail_op_ids, self.bulk_ops, self.op_labels, self.label_undone) = (o.mail_ops, o.ids, o.bulk, o.labels, o.label_undone);
        }
        self.want_receipts = !self.mail_ops.is_empty();
        self.want_sums.clear();
        self.sum_verbs.clear();
        self.op_keys.clear();
        self.op_done.clear();
        // An undo that hadn't gone yet.
        if !self.undos.is_empty() {
            self.undos.clear();
            self.show_late_notice(NoticeKind::Failed, crate::words::undo_elsewhere(mac), None, now, &mut fx);
        }
        self.want_dir = true;
        // Read again from where the person is (the cursor's neighbourhood), not from the top.
        let dated = |r: &Row| match r {
            Row::Thread(s) | Row::Member { row: s, .. } => Some(s.facts.date),
            Row::Stack(b) => Some(b.newest),
            _ => None,
        };
        let top = self.visible.start;
        self.move_anchor = (top > 0).then(|| (top..self.visible.end.max(top + 1)).find_map(|i| self.list.row(i).and_then(dated))).flatten().map(|date| date - 86_400_000 + 1);
        self.buffer_from_top = self.move_anchor.is_none();
        self.start_load(LoadKind::Buffer);
        self.moved_list = true;
        self.list_busy = None;
        if let Some(key) = self.reader.key.clone() {
            self.want_reader.get_or_insert((key, false, None));
        }
        fx
    }

    /// An account was removed: what was open, picked or undoable of its mail goes with it, without
    /// a word of its own (the app says the account went).
    pub fn account_left(&mut self, account: &str) -> Effects {
        let mut fx = Effects::new();
        if self.picking() && (self.pick_all || self.picked.iter().any(|k| k.account == account)) {
            self.picked.retain(|k| k.account != account);
            if self.picked.is_empty() || self.pick_all {
                self.clear_picks();
            } else {
                self.picks_changed();
            }
        }
        let its = |s: &Selection| matches!(s, Selection::Cursor(Item::Thread(k)) | Selection::Reading { thread: k, .. } if k.account == account);
        let of = |u: &Undoable| match (&u.again, &u.bulk) {
            (Some(Act { target: Target::Thread(k), .. }), _) => k.account == account,
            (_, Some((_, keys))) => !keys.is_empty() && keys.iter().all(|k| k.account == account),
            _ => its(&u.selection),
        };
        self.split_cache.clear();
        self.warm_split_asking = None;
        self.history.retain(|u| !of(u));
        self.redone.retain(|u| !of(u));
        if matches!(&self.selection, Selection::Reading { .. }) && its(&self.selection) {
            self.back(&mut fx);
        }
        if its(&self.selection) {
            self.set_selection(Selection::Empty);
        }
        self.gap = None;
        // A notice about its mail, with an Undo that can't be taken any more.
        if let Notice::Shown { undo: UndoRef::Pending(_) | UndoRef::Ready(_) | UndoRef::Label(_) | UndoRef::GoOn(_), selection, .. } = &self.notice
            && its(selection)
        {
            self.set_notice(Notice::None);
        }
        fx
    }

    /// The removal was taken back, or has happened: its notice with Undo goes.
    pub fn removal_over(&mut self) {
        self.history.retain(|u| u.undo != UndoRef::Removal);
        if self.waiting.iter().any(|(_, w)| w.undo == UndoRef::Removal) {
            self.waiting.retain(|(_, w)| w.undo != UndoRef::Removal);
        }
        if matches!(&self.notice, Notice::Shown { undo: UndoRef::Removal, .. }) {
            self.set_notice(Notice::None);
        }
    }

    /// The engine's answer to a request.
    pub fn answer(&mut self, req: Req, result: Result<Answer, Fault>, now: f64) -> Effects {
        let previewed = self.reader.key.clone();
        let mut fx = self.answer_inner(req, result, now);
        // An answer that moved the cursor (search results, the list changing) lands a page read
        // ahead now, as a key would.
        if let Some(page) = self.reader.from_ahead.take() {
            self.land_reader(page, true, &mut fx);
        }
        // Search results land in pages and reorder as they do: what's ahead of the cursor is
        // planned again from them, not only when the cursor moves.
        if self.reader.key != previewed || self.finder.as_ref().is_some_and(|f| !f.query.trim().is_empty()) {
            self.plan_ahead();
        }
        self.print_when_ready(now, &mut fx);
        self.recheck_label_impact(&mut fx);
        fx
    }

    /// Changes to this label (added or taken off) the app has made and the server hasn't taken
    /// yet: unsent, sent and unanswered, or with receipts still on their way.
    pub fn label_settling(&self, label: &str) -> bool {
        let is = |a: &MailAction| matches!(a, MailAction::Label { collection, .. } if collection == label);
        let op_is = |op: &i64| self.op_labels.iter().any(|(o, l)| o == op && l == label);
        self.acts.iter().any(|a| a.mail.as_ref().is_some_and(|(_, m)| is(m)))
            || self.all_acts.iter().any(|(_, _, a, _, _)| is(a))
            || self.mail_ops.iter().any(|m| m.label.as_deref() == Some(label))
            // An undo of a change to it, asked or on its way.
            || self.undos.iter().any(op_is)
    }

    /// Which label a labeling op changed (its undo is then followed as a change to it).
    fn note_op_label(&mut self, op: i64, label: &str) {
        self.op_labels.push((op, label.to_owned()));
        if self.op_labels.len() > 4 * UNDO_DEPTH {
            self.op_labels.remove(0);
        }
    }

    /// "Delete label?" whose count was asked while changes to the label were on their way: once
    /// they're done, asked again (until then the question says no number).
    fn recheck_label_impact(&mut self, fx: &mut Effects) {
        let Overlay::DeleteLabel { account, label, stale: true, .. } = &self.overlay else { return };
        if self.label_settling(label) {
            return;
        }
        let (account, label) = (account.clone(), label.clone());
        if let Overlay::DeleteLabel { impact, stale, .. } = &mut self.overlay {
            *impact = None;
            *stale = false;
        }
        self.revs.overlay += 1;
        fx.push(Effect::Label(LabelAct::Impact { account, label }));
    }

    fn answer_inner(&mut self, req: Req, result: Result<Answer, Fault>, now: f64) -> Effects {
        let mut fx = Effects::new();
        match req {
            Req::Directory => {
                self.dir_busy = false;
                match result {
                    Ok(Answer::Directory(page)) => {
                        self.dir_failed = false;
                        // The mailbox in view as it was named, in case it goes.
                        let was = match &self.route.scope {
                            MailScope::Mailbox(id) => self.dir.mailbox(id).map(|b| (dir::Role::of(&b.role), if b.leaf.trim().is_empty() { b.name.clone() } else { b.leaf.clone() }, b.account.clone())),
                            _ => None,
                        };
                        self.dir.replace(page);
                        self.revs.dir += 1;
                        // from:me and to:me in search are the person's own addresses (find.rs).
                        find::set_me(self.dir.accounts.iter().flat_map(|a| a.info.address.iter().cloned().chain(a.identities.iter().map(|i| i.address.clone()))).collect());
                        // A mailbox that's gone leaves for every inbox; a label deleted on another
                        // device says so (an account removed here needs no word).
                        // (Scheduled is the app's own: the directory never has it.)
                        if let MailScope::Mailbox(id) = &self.route.scope
                            && self.dir.mailbox(id).is_none()
                            && id.as_str() != SCHEDULED_PLACE
                        {
                            self.set_route(Route { scope: MailScope::Inboxes, ..Route::default() }, &mut fx);
                            if let Some((dir::Role::Other, name, account)) = was
                                && self.dir.account(&account).is_some()
                            {
                                self.show_notice_for(NoticeKind::Elsewhere, format!("“{name}” was deleted elsewhere"), None, UndoRef::None, NOTICE_SECS * 2.0, now, &mut fx);
                            }
                        }
                    }
                    Err(Fault::Full) => self.want_dir = true,
                    // The store couldn't be read (a damaged page): said, not drawn as a profile
                    // with no accounts (6B1); the launch holds on it too (directory_failed).
                    Err(Fault::Storage) => {
                        self.dir_failed = true;
                        if !self.dir.unreadable {
                            self.dir.unreadable = true;
                            self.revs.dir += 1;
                        }
                    }
                    Err(other) => {
                        self.dir_failed = true;
                        if std::env::var_os("INBOX_METRICS").is_some() {
                            eprintln!("inbox: directory read failed: {other:?}");
                        }
                    }
                    _ => {}
                }
            }
            Req::SignIns => self.signin_answer(result),
            Req::Months { scope, revision } => {
                self.months_busy = false;
                // Kept even when it failed (empty): asked again at the next revision, not every
                // frame.
                let months = match result {
                    Ok(Answer::MonthCounts(v)) => v,
                    _ => Vec::new(),
                };
                self.months = Some((scope, revision, months));
                self.revs.list += 1;
            }
            Req::Probe { round, at, .. } => {
                let Some(mut p) = self.probe.take() else { return fx };
                if round != self.round {
                    return fx;
                }
                p.busy = false;
                match result {
                    Ok(Answer::View(page)) => {
                        let _ = at;
                        // Nothing that old: the engine lands on the oldest it has, newer than
                        // the month asked. The cursor stays, and that's said (6W3).
                        // A landing's date from any dated row (a conversation, a bundle's member
                        // or the bundle); none dated is a landing too (a section's More).
                        // In Column a bundle is where its older mail reaches the day, whatever
                        // its newest: a landing as it is.
                        let column = self.settings.preset == PresetId::Column;
                        let landed = page.rows.iter().find_map(|r| match r {
                            Row::Thread(s) | Row::Member { row: s, .. } => Some(s.facts.date),
                            Row::Stack(_) if column => Some(i64::MIN),
                            Row::Stack(st) => Some(st.newest),
                            _ => None,
                        });
                        // Nothing reaches the date: the engine lands on the list's last row (a
                        // More row in Column, undated).
                        let at_end = landed.is_none() && page.rows_total > 0 && page.first_ordinal + 1 >= page.rows_total;
                        if landed.is_some_and(|d| d >= p.before_ms) || at_end {
                            // The month asked for, as it was typed ("March 2019").
                            let words = crate::words::fill("No mail from {month} or before.", &[("month", &p.label)]);
                            self.show_notice_for(NoticeKind::Info, words, None, UndoRef::None, NOTICE_SECS, now, &mut fx);
                            return fx;
                        }
                        // Where the engine landed: the row the cursor goes to (a heading's first
                        // conversation). A newer list is read again around it.
                        if page.revision != self.list.revision {
                            self.schedule_reload();
                        }
                        self.go_to_row(page.first_ordinal.min(self.list.total().saturating_sub(1)), &mut fx);
                    }
                    // The list moved on meanwhile: it waits for the list to be read again, then
                    // starts over on it (not a request a frame while nothing changes).
                    Ok(_) | Err(Fault::Stale) => {
                        p.parked = Some(self.list.revision);
                        self.probe = Some(p);
                        self.schedule_reload();
                    }
                    Err(_) => {}
                }
            }
            Req::Changes { round, .. } => {
                if self.list_busy == Some(round) {
                    self.list_busy = None;
                }
                if round != self.round || self.load.is_some() {
                    return fx;
                }
                match result {
                    // Rows held that changed in place (read, starred, labelled on another
                    // device) with their new rows in the feed (round 6), the rest below what's
                    // held: patched where they are, no reload.
                    Ok(Answer::Changes(Some(feed))) if !self.beyond_held(&feed) && self.patchable(&feed) => {
                        let n = self.patch_rows(&feed);
                        self.list.revision = feed.revision.max(self.list.revision);
                        let came = feed.changes.iter().filter(|c| c.kind == inbox_api::RowChangeKind::Appeared).count();
                        let went = feed.changes.iter().filter(|c| c.kind == inbox_api::RowChangeKind::Left).count();
                        self.list.grow(came as isize - went as isize);
                        if self.missing().is_some() {
                            self.want_more = true;
                        }
                        self.patched += 1;
                        if std::env::var_os("INBOX_METRICS").is_some() {
                            eprintln!("inbox: {n} rows patched in place, {} changes, no reload ({} so far)", feed.changes.len(), self.patched);
                        }
                        if self.list.revision < self.latest {
                            self.schedule_reload();
                        }
                    }
                    Ok(Answer::Changes(Some(feed))) if self.beyond_held(&feed) => {
                        // The rows held stand where they were at the new revision; what's below
                        // them is read when it's scrolled to (its page's size tells the list).
                        self.list.revision = feed.revision.max(self.list.revision);
                        // The list grows (or shrinks) below what's held by the conversations that
                        // came or went there, so the view asks for them when it reaches them (a
                        // short list at once: the Gmail look-alike kept 9 rows on screen while
                        // 190 more downloaded under them). A day heading among them makes the
                        // engine's size differ: that page's answer reloads, as any mismatch does.
                        let came = feed.changes.iter().filter(|c| c.kind == inbox_api::RowChangeKind::Appeared).count();
                        let went = feed.changes.iter().filter(|c| c.kind == inbox_api::RowChangeKind::Left).count();
                        self.list.grow(came as isize - went as isize);
                        if self.missing().is_some() {
                            self.want_more = true;
                        }
                        self.patched += 1;
                        if std::env::var_os("INBOX_METRICS").is_some() {
                            eprintln!("inbox: {} changes below the rows held, no reload ({} so far)", feed.changes.len(), self.patched);
                        }
                        if self.list.revision < self.latest {
                            self.schedule_reload();
                        }
                    }
                    other => {
                        if std::env::var_os("INBOX_METRICS").is_some() {
                            let why = match &other { Ok(Answer::Changes(None)) => "the feed can't say".to_owned(), Ok(Answer::Changes(Some(f))) => format!("{} changes, some at or above the rows held", f.changes.len()), Err(f) => format!("{f:?}"), _ => "?".into() };
                            eprintln!("inbox: reload ({why})");
                        }
                        self.start_load(LoadKind::Buffer);
                    }
                }
            }
            Req::View { round, query } => {
                if self.list_busy == Some(round) {
                    self.list_busy = None;
                }
                if round != self.round {
                    return fx;
                }
                match result {
                    Ok(Answer::View(page)) => {
                        self.accept_page(query, page, &mut fx);
                        self.reveal_found(&mut fx);
                        self.pick_page();
                        if (self.pick_all || self.hold_all) && self.missing().is_some() {
                            self.want_more = true;
                        }
                        self.bulk_if_held(now, &mut fx);
                    }
                    Err(Fault::Stale) => {
                        if query.after.as_deref().is_some_and(|a| a.starts_with("offset:")) {
                            self.buffer_from_top = true;
                        }
                        self.start_load(LoadKind::Buffer);
                    }
                    Err(Fault::Full) => {
                        if self.load.is_none() {
                            self.want_more = true;
                        }
                    }
                    _ => self.load = None,
                }
            }
            Req::Reader { key, after } => self.answer_reader(key, false, after.is_some(), result, &mut fx),
            Req::Tail { key } => self.answer_tail(key, result, &mut fx),
            Req::Earlier { key, refresh: false, .. } => self.answer_earlier(key, result),
            Req::Earlier { key, before, refresh: true } => self.answer_refreshed(key, before, result),
            Req::FindIn { key, text } => self.answer_find(key, text, result),
            Req::Open { key, .. } => self.answer_open(key, result, &mut fx),
            Req::Hydrate { key, message } => {
                self.hydrating.retain(|(k, m)| !(*k == key && *m == message));
                // The attachment browser lists the files that came with it (browse.rs).
                self.browse_hydrated(&message);
                // A download that failed says so where the text would be, until Try again: the
                // start from the list alone would read as the whole message.
                match result {
                    Err(f) if !matches!(f, Fault::Full) => {
                        // Only a failure about the account (not one message: gone, too large,
                        // unreadable), while it can't sync, says its downloads are failing.
                        let about_message = matches!(&f, Fault::Invalid) || matches!(&f, Fault::Provider(p) if p.reason == "responseLimit" || p.reason == "unreadablePart" || p.kind == inbox_api::FailureKind::InvalidResponse);
                        if !about_message && self.account_trouble(&key.account) == Some(Trouble::Server) && !self.failing_fetch.contains(&key.account) {
                            self.failing_fetch.push(key.account.clone());
                        }
                        self.hydrate_failed.insert(message, f);
                        self.revs.reader += 1;
                    }
                    _ => {
                        if result.is_ok() {
                            self.failing_fetch.retain(|a| *a != key.account);
                        }
                        if self.hydrate_failed.remove(&message).is_some() {
                            self.revs.reader += 1;
                        }
                        // Above a long conversation's end, the end's reload doesn't bring its text
                        // (6N2: Print All printed "Only the start" of messages downloaded meanwhile):
                        // read its page again, the newest such message's.
                        if result.is_ok()
                            && self.reader.tail
                            && self.reader.key.as_ref() == Some(&key)
                            && let Some(page) = self.reader.page.as_ref()
                            && let Some(at) = page.messages.iter().position(|m| m.header.id == message)
                            && let Some(end) = self.reader.tail_first.as_ref().and_then(|f| page.messages.iter().position(|m| m.header.id == *f))
                            && at < end
                            && let Some(next) = page.messages.get(at + 1)
                        {
                            self.reader.downloaded.insert(message.clone());
                            let newer = self.reader.refresh_before.as_ref().and_then(|b| page.messages.iter().position(|m| m.header.id == *b)).is_none_or(|b| at + 1 > b);
                            if newer {
                                self.reader.refresh_before = Some(next.header.id.clone());
                            }
                        }
                    }
                }
            }
            Req::Body { key, message } => {
                if self.reader.key.as_ref() == Some(&key) {
                    self.reader.asking_body.retain(|m| *m != message);
                    // The message's text says where its quoted history starts.
                    let text = [&self.reader.page, &self.reader.held, &self.reader.incoming]
                        .into_iter()
                        .flatten()
                        .flat_map(|p| p.messages.iter())
                        .find(|m| m.header.id == message)
                        .and_then(sent_text);
                    let body = match result {
                        Ok(Answer::RichBody(b)) => b.map(|b| {
                            let inline = b.inline_images.into_iter().map(|i| inbox_html::InlinePart { content_id: i.content_id, mime: i.mime, bytes: i.bytes }).collect();
                            Arc::new(Body::read(b.html.into_bytes(), Arc::new(inline), text.as_deref()))
                        }),
                        Ok(Answer::Body(b)) => b.map(|html| Arc::new(Body::read(html, Arc::new(Vec::new()), text.as_deref()))),
                        _ => None,
                    };
                    self.reader.bodies.insert(message, body);
                    self.revs.reader += 1;
                    if let Some(held) = self.reader.held.take() {
                        if self.bodies_needed(&held).is_empty() {
                            self.land_reader(held, true, &mut fx);
                        } else {
                            self.reader.held = Some(held);
                        }
                    }
                }
            }
            Req::Act { id, .. } => {
                self.act_busy = false;
                let act = self.acts.pop_front();
                self.answer_act(id, act, result, now, &mut fx);
            }
            Req::ActAll { id, .. } => {
                self.act_busy = false;
                self.answer_act_all(id, result, now, &mut fx);
            }
            Req::Undo { mail, op: undone } => {
                self.undo_busy = false;
                // The change this undo brings reloads the list at once, not RELOAD_GAP later
                // (the rows it brings back are wanted now).
                self.reload_now();
                // A list read asked for before the undo answered can land after it without
                // the row it brought back: it's read again, not landed without it.
                if let Some(load) = self.load {
                    self.start_load(load.kind);
                }
                match result {
                    Err(f) => self.show_late_notice(NoticeKind::Failed, format!("Couldn't undo. {}", dir::sentence(f)), None, now, &mut fx),
                    // An account's undo is a change of its own, watched like the first (and,
                    // undoing a label's change, as a change to that label).
                    // Taking back the other half of a refused one: the refusal's line says it.
                    Ok(Answer::Action(new)) if mail && self.quiet_undos.remove(&undone) => self.mail_op_ids.push(new),
                    Ok(Answer::Action(new)) if mail => {
                        self.mail_op_ids.push(new);
                        let label = self.op_labels.iter().find(|(o, _)| *o == undone).map(|(_, l)| l.clone());
                        // A bulk action's undo is followed to its end and summarised: how many
                        // came back, how many had changed elsewhere since.
                        let bulk = self.bulk_ops.contains(&undone);
                        if label.is_some() || bulk {
                            self.mail_ops.push(MailOp { op: new, account: String::new(), verb: "undo", subject: None, label, waiting: HashMap::new(), sum: bulk.then_some(Sum::Undo) });
                            self.want_receipts = true;
                        }
                    }
                    Ok(_) => {}
                }
            }
            Req::Summary { op, .. } => {
                self.sum_busy = false;
                let Some(at) = self.want_sums.iter().position(|(o, _)| *o == op) else { return fx };
                let (_, sum) = self.want_sums.remove(at);
                let verb = self.sum_verbs.remove(&op).unwrap_or("change");
                let halved = self.halved.remove(&op);
                let fallback = self.sum_fallback.remove(&op);
                // A part still on its way to its account's server: followed again until it has
                // its answer, and only then said (7W8).
                if let (Sum::Bulk { .. }, Ok(Answer::BulkParts(parts))) = (sum, &result)
                    && parts.iter().any(|p| p.summary.pending > 0)
                {
                    let label = self.op_labels.iter().find(|(o, _)| *o == op).map(|(_, l)| l.clone());
                    self.mail_ops.push(MailOp { op, account: String::new(), verb, subject: None, label, waiting: HashMap::new(), sum: Some(sum) });
                    self.parts_wait.insert(op);
                    if halved {
                        self.halved.insert(op);
                    }
                    if let Some(t) = fallback {
                        self.sum_fallback.insert(op, t);
                    }
                    let tries = self.parts_tries.entry(op).or_insert(0);
                    *tries += 1;
                    if *tries <= 8 {
                        let wait = (PARTS_AGAIN_SECS * 2f64.powi(*tries as i32 - 1)).min(60.0);
                        let due = now + wait;
                        self.parts_due = Some(self.parts_due.map_or(due, |d| d.min(due)));
                        fx.push(Effect::WakeAt(due));
                    }
                    return fx;
                }
                // Over several accounts, an account whose server took none of it: its
                // conversations back in search's results.
                if let (Sum::Bulk { .. }, Ok(Answer::BulkParts(parts))) = (sum, &result)
                    && parts.len() > 1
                    && let Some(keys) = self.op_keys.get(&op)
                {
                    let c = |p: &inbox_api::BulkPart| p.summary.conversations;
                    let back: Vec<Key> = keys.iter().filter(|k| parts.iter().any(|p| p.account == k.account && c(p).done == 0 && c(p).refused + c(p).gone + c(p).changed_elsewhere > 0)).cloned().collect();
                    if !back.is_empty() {
                        self.found_back(&back);
                    }
                }
                let did = self.op_done.remove(&op);
                let words = match (sum, result) {
                    (Sum::Undo, Ok(Answer::ActionSummary(s))) => undo_summary(&s),
                    (Sum::Bulk { all }, Ok(Answer::BulkParts(parts))) => bulk_summary(verb, all, halved, &parts, did.as_ref(), |a| self.dir.account(a).map(|x| x.info.name.clone())),
                    _ => None,
                }
                // No summary to be had (or nothing in it): what happened is still said.
                .or_else(|| halved.then(|| (NoticeKind::Failed, "Couldn't move them. The server didn't accept part of it, so they're back as they were.".to_owned())))
                .or_else(|| fallback.map(|t| (NoticeKind::Failed, t)));
                // What part of it happened can still be taken back: Undo with it (7W8's sentence).
                if let Some((kind, text)) = words {
                    // Only when part of it happened: "Couldn't …" changed nothing to undo.
                    let about = (sum != Sum::Undo && !text.starts_with("Couldn't")).then_some(op);
                    self.show_late_notice_about(kind, text, None, about, now, &mut fx);
                }
            }
            Req::Receipt { op } => {
                self.receipt_busy = false;
                match result {
                    Ok(Answer::MailReceipt(jobs)) => self.receipt(op, &jobs, now, &mut fx),
                    // The engine doesn't know it (its account removed, or the id from another
                    // profile): it isn't followed any more, so the others' receipts aren't starved.
                    Err(_) => {
                        if let Some(at) = self.mail_ops.iter().position(|m| m.op == op) {
                            let m = self.mail_ops.remove(at);
                            if m.account.is_empty() {
                                fx.push(Effect::SavePanes);
                            }
                        }
                        self.want_receipts = !self.mail_ops.is_empty();
                    }
                    Ok(_) => {}
                }
            }
            Req::CloseReader | Req::VisibleScope { .. } | Req::RowsInView { .. } | Req::CancelAttachment(_) => {}
            Req::Invitation { message, .. } => {
                // Read once: none it could read is remembered as none (the file row stays).
                // A failed read (offline, the bytes not to be had yet) is asked again later, up to
                // three times in all.
                match result {
                    Ok(Answer::Invitations(v)) => {
                        let facts = v.iter().filter_map(|f| serde_json::to_value(&f.invitation).ok().and_then(|j| serde_json::from_value::<invite::Facts>(j).ok())).collect();
                        self.invite_facts.insert(message, facts);
                        self.revs.reader += 1;
                    }
                    Ok(_) => {
                        self.invite_facts.insert(message, Vec::new());
                    }
                    Err(_) => {
                        let tries = self.invite_asked.iter().filter(|x| **x == message).count();
                        if tries < 3 {
                            self.invite_retry.push(message);
                        }
                    }
                }
            }
            Req::RespondInvitation { message, answer, .. } => {
                if let Some(at) = self.invite_pending.iter().position(|x| *x == message) {
                    self.invite_pending.remove(at);
                }
                match result {
                    Ok(Answer::Submission(o)) => {
                        fx.push(Effect::FollowOutgoing(o.id));
                        self.invite_mail.insert(message, o.id);
                    }
                    Ok(_) => {}
                    Err(f) => {
                        // Not sent: the answers are offered again, and why is said (unless a later
                        // answer has taken its place).
                        if self.invite_answers.get(&message) == Some(&answer) {
                            self.invite_answers.remove(&message);
                            if !self.invite_taken_back.contains(&message) {
                                self.invite_taken_back.push(message.clone());
                            }
                        }
                        self.show_notice(NoticeKind::Failed, format!("Couldn't send your answer. {}", dir::sentence(f)), None, UndoRef::None, now, &mut fx);
                    }
                }
                self.revs.reader += 1;
            }
            Req::Unsubscribe { message, how, .. } => {
                let st = match result {
                    // A message to the list: it goes like any send, held with Undo; done once sent.
                    Ok(Answer::Submission(o)) => {
                        fx.push(Effect::FollowOutgoing(o.id));
                        UnsubState::Mailing(o.id)
                    }
                    Ok(_) => UnsubState::Done,
                    Err(f) => {
                        // The next press offers the ways below this one (the same list busy
                        // elsewhere is no reason to).
                        if f != Fault::Busy {
                            let failed = match how {
                                inbox_api::UnsubscribeHow::OneClick => 0,
                                inbox_api::UnsubscribeHow::Mail => 1,
                                inbox_api::UnsubscribeHow::Agent => 2,
                            };
                            self.ladder.stepped.insert(message.clone(), failed);
                        }
                        UnsubState::Failed(unsub_failure(&f, how))
                    }
                };
                if let UnsubState::Failed(why) = &st {
                    self.show_notice(NoticeKind::Failed, why.clone(), None, UndoRef::None, now, &mut fx);
                }
                // OpenCode's agent takes a while: when it's done the person may be elsewhere.
                if how == inbox_api::UnsubscribeHow::Agent && st == UnsubState::Done {
                    let who = self.reader.page.as_ref().and_then(|p| p.messages.iter().find(|m| m.header.id == message)).map(|m| m.header.from.name.clone()).filter(|n| !n.trim().is_empty());
                    let said = who.map_or_else(|| "Unsubscribed from the list.".to_owned(), |who| format!("Unsubscribed from {who}."));
                    self.show_notice(NoticeKind::Info, said, None, UndoRef::None, now, &mut fx);
                }
                self.unsub.insert(message, st);
                self.revs.reader += 1;
            }
            Req::SenderGroups => match result {
                Ok(Answer::SenderGroups(groups)) => fx.extend(self.clean_answered(Some(groups), now)),
                _ => fx.extend(self.clean_answered(None, now)),
            },
            Req::SenderChoice { choice, .. } => {
                if let Err(f) = result {
                    let what = if choice == Some(inbox_api::SenderChoiceKind::Keep) || choice.is_none() { "keep that sender" } else { "answer for that sender" };
                    self.show_notice(NoticeKind::Failed, format!("Couldn't {what}. {}", dir::sentence(f)), None, UndoRef::None, now, &mut fx);
                }
            }
            Req::ScreenedSenders => match result {
                Ok(Answer::Screened { on, senders }) => self.screen_answered(Some((on, senders))),
                _ => self.screen_answered(None),
            },
            Req::Screener { .. } => {
                if let Err(f) = result {
                    self.show_notice(NoticeKind::Failed, format!("Couldn't change the screener. {}", dir::sentence(f)), None, UndoRef::None, now, &mut fx);
                }
                self.screen_refresh();
            }
            // The engine's list changed: the reader's page says who's allowed when read again.
            Req::SetAutoImages(_) => {}
            Req::AllowImages { .. } | Req::ForbidImages { .. } => {
                if let Err(f) = result {
                    self.show_notice(NoticeKind::Failed, format!("Couldn't change which senders' images show. {}", dir::sentence(f)), None, UndoRef::None, now, &mut fx);
                }
                if let Some(key) = self.reader.key.clone() {
                    self.want_reader.get_or_insert((key, false, None));
                }
            }
            Req::WarmSplit { scope, tab, .. } => {
                if self.warm_split_asking.as_ref() == Some(&(scope.clone(), tab)) {
                    self.warm_split_asking = None;
                }
                if let Ok(Answer::View(mut page)) = result
                    && page.active_tab == Some(tab)
                {
                    mark_sent_files(&mut page.rows, &self.sent_files);
                    if self.split_cache.len() >= 12 && !self.split_cache.contains_key(&(scope.clone(), tab)) {
                        self.split_cache.retain(|(s, _), _| *s == self.route.scope);
                    }
                    self.split_cache.insert((scope, tab), page);
                }
            }
            Req::Ahead { key } => {
                self.ahead.asking = None;
                if self.launch_read.as_ref() == Some(&key) {
                    self.launch_read = None;
                }
                // A whole page (a long conversation read in parts is read when it's reached), and
                // its formatted bodies when it came with them.
                let result = match result {
                    Ok(Answer::ReaderWithBodies { page, bodies }) => {
                        for (id, b) in read_bodies(&page, bodies) {
                            self.ahead.bodies.insert(id, b);
                        }
                        Ok(Answer::Reader(page))
                    }
                    other => other,
                };
                if let Ok(Answer::Reader(page)) = result
                    && page.next.is_none()
                    && page.start.is_none()
                    && self.reader.key.as_ref() != Some(&key)
                {
                    let wants: Vec<(Key, String)> = opens_in_full(&page)
                        .filter(|m| m.content == ContentState::Loaded && has_html(m) && !self.ahead.bodies.contains_key(&m.header.id))
                        .map(|m| (key.clone(), m.header.id.clone()))
                        .collect();
                    for w in wants {
                        if !self.ahead.want_body.contains(&w) && !self.ahead.asking_body.contains(&w) {
                            self.ahead.want_body.push(w);
                        }
                    }
                    // The demo's text is made on this computer when it's read: make it now, and
                    // the page is read again once it's there. An account's is downloaded for
                    // the next conversation in the direction of travel only, and only where the
                    // network allows (`fetch_ahead`).
                    let next = self.ahead.order.first() == Some(&key);
                    if self.is_demo(&key.account) || (next && self.fetch_ahead(&key.account)) {
                        // Reached through a search, it opens on the matching message too.
                        let matching = self.finder.as_ref().map(|f| f.query.trim().to_owned()).filter(|q| !q.is_empty()).and_then(|q| self.arrival_target(&page, &Arrive::Matching(q)));
                        let full: Vec<&str> = opens_in_full(&page).map(|m| m.header.id.as_str()).collect();
                        for m in page.messages.iter().filter(|m| full.contains(&m.header.id.as_str()) || matching.as_deref() == Some(m.header.id.as_str())).filter(|m| m.content == ContentState::NotLoaded && m.header.fetchable) {
                            let want = (key.clone(), m.header.id.clone());
                            if !self.hydrate.contains(&want) && !self.hydrating.contains(&want) {
                                self.hydrate.push(want);
                            }
                        }
                    }
                    self.ahead.keep(page);
                }
                // The reader came to it while it was being read ahead (the conversation the
                // person left, read at launch): it lands now, as a key's would.
                if self.reader.key.as_ref() == Some(&key)
                    && self.reader.page.is_none()
                    && self.reader.from_ahead.is_none()
                    && self.reader.held.is_none()
                    && let Some(page) = self.ahead.page(&key).cloned()
                {
                    if self.bodies_needed(&page).is_empty() {
                        self.reader.from_ahead = Some(page);
                    } else {
                        for id in self.bodies_needed(&page) {
                            if !self.reader.want_body.contains(&id) {
                                self.reader.want_body.push(id);
                            }
                        }
                        self.reader.held = Some(page);
                    }
                }
            }
            Req::AheadBody { key, message } => {
                self.ahead.asking_body.retain(|(k, m)| !(*k == key && *m == message));
                let text = self.ahead.page(&key).and_then(|p| p.messages.iter().find(|m| m.header.id == message)).and_then(sent_text);
                let body = match result {
                    Ok(Answer::RichBody(b)) => b.map(|b| {
                        let inline = b.inline_images.into_iter().map(|i| inbox_html::InlinePart { content_id: i.content_id, mime: i.mime, bytes: i.bytes }).collect();
                        Arc::new(Body::read(b.html.into_bytes(), Arc::new(inline), text.as_deref()))
                    }),
                    Ok(Answer::Body(b)) => b.map(|html| Arc::new(Body::read(html, Arc::new(Vec::new()), text.as_deref()))),
                    _ => None,
                };
                // The cursor got there first: the reader takes it.
                if self.reader.key.as_ref() == Some(&key) && !self.reader.bodies.contains_key(&message) {
                    self.reader.bodies.insert(message.clone(), body.clone());
                    self.reader.want_body.retain(|m| *m != message);
                    self.revs.reader += 1;
                    if let Some(held) = self.reader.held.take() {
                        if self.bodies_needed(&held).is_empty() {
                            self.land_reader(held, true, &mut fx);
                        } else {
                            self.reader.held = Some(held);
                        }
                    }
                }
                // Kept only while its page is (bodies go with their page, `Ahead::forget`).
                if self.ahead.page(&key).is_some() || self.reader.key.as_ref() == Some(&key) {
                    self.ahead.bodies.insert(message, body);
                }
                // The worker prepares it next sync.
                self.revs.reader += 1;
            }
            Req::Attachment(a) => {
                let at = a.at.clone();
                // A forwarded message or an invitation now here: the engine says what it is
                // (FileInfo.message, .calendar) when its page is read again.
                let key = a.key.clone();
                let facts = result.is_ok()
                    && self.file_info(&at.message, &at.part).is_some_and(|(_, f)| files::special(&f.mime, &f.name) != files::Special::Other)
                    && self.reader.key.as_ref() == Some(&key);
                if facts {
                    self.want_reader.get_or_insert((key, false, None));
                }
                if let Some((path, detected, look)) = self.files.answer(a, result) {
                    // The whole text of a message shown only in part has no file name of its own.
                    let name = self.file_info(&at.message, &at.part).map(|(_, f)| f.name).unwrap_or_else(|| "message.txt".to_owned());
                    // The reader's one decision (files::hand), judged on the answer's own facts
                    // too (its bytes, the name its copy gets), so it holds when the person has
                    // gone on to another conversation; and a file whose conversation isn't open
                    // any more opens nothing at all.
                    let info = self.file_info(&at.message, &at.part).map(|(_, f)| f);
                    let trusted = self.file_trusted.contains(&(at.message.clone(), at.part.clone()));
                    let hand = info.as_ref().map(|f| files::hand(&f.name, &f.mime, detected.as_deref(), Some(&path), look, trusted));
                    // Gone on (the file's conversation isn't the reader's any more): nothing opens
                    // behind the person's back. The whole text of a message is no attachment.
                    let here = self.reader.page.as_ref().is_some_and(|p| p.messages.iter().any(|m| m.header.id == at.message));
                    if !here {
                        // One the attachment browser asked for (browse.rs).
                        fx.extend(self.browse_landed(&at, path, detected, look, now));
                    } else if cfg!(target_arch = "wasm32") {
                        fx.push(Effect::OpenFile { path, name, detected });
                    } else {
                        match hand {
                            // Web content and shortcuts open nothing from Space (the row says
                            // where it would open).
                            Some(files::Hand::Nothing) => self.file_note = Some((at.message.clone(), at.part.clone())),
                            // Quick Look: the panel's, or Inbox's own preview for a kind it
                            // wouldn't draw.
                            Some(files::Hand::Look) | Some(files::Hand::Show) => {
                                if let Some(e) = self.quick_look(&at.message, &at.part) {
                                    fx.push(e);
                                }
                            }
                            // A shortcut (or Outlook's wrapper) is saved, never opened.
                            Some(files::Hand::Save) => fx.push(Effect::SaveDialog { message: at.message.clone(), part: at.part.clone(), name: files::safe_file_name(&name) }),
                            // A page asks first, once per file.
                            Some(files::Hand::Ask) => self.file_ask = Some((at.message.clone(), at.part.clone())),
                            _ => fx.push(Effect::OpenFile { path, name, detected }),
                        }
                    }
                }
                self.revs.reader += 1;
            }
            Req::Files(a) => self.browse_answer(a, result),
            Req::DraftRows { .. } => {
                self.draft_rows_busy = false;
                if let Ok(Answer::DraftRows(mut rows)) = result {
                    rows.retain(|r| !self.deleted.contains(&r.id));
                    // The cursor stays on its draft as the rows change places.
                    let on = self.draft_rows.get(self.draft_at()).map(|d| d.id.clone());
                    if let Some(at) = on.and_then(|id| rows.iter().position(|r| r.id == id)) {
                        self.draft_at = at;
                    }
                    self.draft_rows = rows;
                    self.revs.list += 1;
                }
            }
            Req::Know(k) => self.know_answer(k, result),
            Req::Person { address, to } => {
                let page = match result {
                    Ok(Answer::SearchPage(p)) => Some(p),
                    _ => None,
                };
                self.person_answer(address, to, page);
            }
            Req::SearchMail { text, scope, after } => {
                self.find_busy = false;
                if let Some(f) = &mut self.finder {
                    f.paging = false;
                }
                // Only the answer to what's typed now, where it's looking now.
                let current = self.finder.as_ref().is_some_and(|f| find::engine_text(&f.query) == text) && self.find_scope() == scope;
                // A page that didn't come: the picking of every result stops (an action waiting
                // on it would wait for ever).
                if current && result.is_err() && self.find_pick_all {
                    self.find_pick_all = false;
                    self.bulk_when_held = None;
                }
                if current && let Ok(Answer::SearchPage(page)) = result {
                    let page = self.split_page(page);
                    self.found_landed(text, after.is_some(), page, &mut fx);
                    // "Select all 617 results": each page's results join the picks, and the next
                    // is asked for until there are none (5R3); a waiting action then goes.
                    if self.find_pick_all {
                        self.picked = self.thread_keys();
                        self.picks_changed();
                        let next = self.finder.as_ref().and_then(|f| f.next.clone());
                        match next {
                            Some(next) => {
                                if let Some(f) = &mut self.finder {
                                    f.paging = true;
                                }
                                self.ask_find(Some(next));
                            }
                            None => {
                                self.find_pick_all = false;
                                if let Some((what, _)) = self.bulk_when_held.take() {
                                    self.bulk(what, now, &mut fx);
                                }
                            }
                        }
                    }
                }
            }
            Req::SplitCount { id, scope, .. } => self.split_counted(id, scope, result),
        }
        fx
    }

    fn answer_open(&mut self, key: Key, result: Result<Answer, Fault>, fx: &mut Effects) {
        self.open_busy = false;
        match result {
            Ok(Answer::Opened { reader: page, .. }) => {
                if self.reader.key.as_ref() != Some(&page.key) {
                    return;
                }
                // If the fast WAL ReaderWithBodies already landed this conversation with at least
                // as fresh a revision and no newly-loaded message content, skip re-landing it so
                // we never trigger a redundant Req::Body round-trip or re-render.
                if let Some(shown) = self.reader.page.as_ref()
                    && shown.key == page.key
                    && shown.messages.len() == page.messages.len()
                    && shown.messages.iter().zip(page.messages.iter()).all(|(a, b)| a.header.id == b.header.id && a.content == b.content)
                {
                    if self.reader.focus.is_none() && page.focus.is_some() {
                        self.reader.focus = page.focus;
                    }
                    return;
                }
                self.accept_reader(page, false, fx);
            }
            Err(Fault::Stale) => {
                self.want_open.get_or_insert(key);
                if self.load.is_none() {
                    self.start_load(LoadKind::Buffer);
                }
            }
            Err(Fault::Full) => {
                self.want_open.get_or_insert(key);
            }
            Err(f) if self.reader.key.as_ref() == Some(&key) && self.reader.page.is_none() && !self.reader_busy && self.want_reader.is_none() => {
                self.reader.failed = Some(f);
                self.revs.reader += 1;
            }
            _ => {}
        }
    }

    fn answer_reader(&mut self, key: Key, open: bool, continues: bool, result: Result<Answer, Fault>, fx: &mut Effects) {
        self.reader_busy = false;
        match result {
            Ok(Answer::Reader(page) | Answer::Opened { reader: page, .. }) => self.accept_reader(page, continues, fx),
            // The page and its formatted bodies in one read: the bodies are in before it lands.
            Ok(Answer::ReaderWithBodies { page, bodies }) => {
                if self.reader.key.as_ref() == Some(&page.key) {
                    for (id, b) in read_bodies(&page, bodies) {
                        self.reader.bodies.insert(id, b);
                    }
                }
                self.accept_reader(page, continues, fx);
            }
            Err(Fault::Stale) => {
                // As it was asked: an open retried as a page read never marks it read.
                self.want_reader.get_or_insert((key, open, None));
                if self.load.is_none() {
                    self.start_load(LoadKind::Buffer);
                }
            }
            Err(Fault::Full) => {
                self.want_reader.get_or_insert((key, open, None));
            }
            Err(f) if self.reader.key.as_ref() == Some(&key) => {
                self.reader.failed = Some(f);
                self.revs.reader += 1;
            }
            _ => {}
        }
    }

    /// A long conversation's end landed (ReaderTail). Refreshing, the messages above it that
    /// were already shown stay; the first time, it's the page.
    fn answer_tail(&mut self, key: Key, result: Result<Answer, Fault>, fx: &mut Effects) {
        self.reader_busy = false;
        let Ok(Answer::Reader(mut page)) = result else {
            return self.answer_reader(key, false, false, result, fx);
        };
        if self.reader.key.as_ref() != Some(&page.key) {
            return;
        }
        let first = self.reader.page.as_ref().is_none_or(|p| p.key != page.key);
        self.reader.tail_first = page.messages.first().map(|m| m.header.id.clone());
        // The message read first must be in it, else the window from that message.
        if first && let Some(f) = self.reader.focus.clone() && !page.messages.iter().any(|m| m.header.id == f) {
            self.reader.tail = false;
            self.reader.window_start = self.reader.window_start.clone().or(Some(f));
            self.want_reader.get_or_insert((key, false, None));
            return;
        }
        if !first && let Some(shown) = self.reader.page.as_ref() {
            match page.messages.first().and_then(|m0| shown.messages.iter().position(|m| m.header.id == m0.header.id)) {
                Some(at) => {
                    let mut kept: Vec<ReaderMessage> = shown.messages[..at].to_vec();
                    kept.append(&mut page.messages);
                    page.messages = kept;
                    // Back on a conversation already shown, its cursor may be gone (the reader
                    // was rebuilt): the oldest message shown is where the earlier ones end.
                    page.earlier = self.reader.earlier.clone().or_else(|| (page.messages.len() < page.total).then(|| page.messages.first().map(|m| m.header.id.clone())).flatten());
                    self.reader.earlier = page.earlier.clone();
                }
                // More came than the end holds: the end as it is now.
                None => self.reader.earlier = page.earlier.clone(),
            }
        } else {
            self.reader.earlier = page.earlier.clone();
        }
        page.start = None;
        page.next = None;
        self.reader.tail_landing = true;
        self.accept_reader(page, false, fx);
        self.reader.tail_landing = false;
    }

    /// The engine's find in the whole conversation: the matching messages become steps; any not
    /// brought in yet (above a long conversation's end) are brought in.
    fn answer_find(&mut self, key: Key, text: String, result: Result<Answer, Fault>) {
        let Ok(Answer::ConversationMatches(found)) = result else { return };
        if self.reader.key.as_ref() != Some(&key) {
            return;
        }
        let Some(f) = self.reader.find.as_mut().filter(|f| format!("\"{}\"", f.query.replace('"', " ").trim()) == text) else { return };
        f.engine = Some((f.query.clone(), found.into_iter().map(|m| m.message).collect()));
        self.revs.reader += 1;
        self.bring_found();
        self.reanchor();
    }

    /// Matches above what's shown of a long conversation: the earlier messages come until all
    /// of them are here.
    fn bring_found(&mut self) {
        let (Some(f), Some(page)) = (self.reader.find.as_ref(), self.reader.page.as_ref()) else { return };
        let Some((_, ids)) = f.engine.as_ref() else { return };
        let missing = ids.iter().any(|id| !page.messages.iter().any(|m| &m.header.id == id));
        if missing
            && !self.reader.asking_earlier
            && let (Some(key), Some(before)) = (self.reader.key.clone(), self.reader.earlier.clone())
        {
            self.reader.asking_earlier = true;
            self.reader.want_earlier = Some((key, before));
        }
    }

    /// The current match where it was, after the list of matches changed: the same message and
    /// place, else the first match in that message.
    fn reanchor(&mut self) {
        let Some((id, nth)) = self.reader.find.as_ref().and_then(|f| f.anchor.clone()) else { return };
        let hits = self.thread_matches();
        let at = hits.iter().position(|h| h.message == id && h.nth == nth).or_else(|| hits.iter().position(|h| h.message == id));
        if let (Some(at), Some(f)) = (at, self.reader.find.as_mut())
            && f.at != at
        {
            f.at = at;
            self.revs.reader += 1;
        }
    }

    /// The earlier page read again (`Reader::refresh_before`): each message already shown takes
    /// its new copy (its text downloaded since); none are added, and where the earlier ones end
    /// stays.
    fn answer_refreshed(&mut self, key: Key, before: String, result: Result<Answer, Fault>) {
        self.reader.refreshing = false;
        let Ok(Answer::Reader(page)) = result else { return };
        if self.reader.key.as_ref() != Some(&key) {
            return;
        }
        let Some(shown) = self.reader.page.as_mut() else { return };
        let mut changed = false;
        for m in page.messages {
            if let Some(old) = shown.messages.iter_mut().find(|x| x.header.id == m.header.id) {
                if !matches!(m.content, ContentState::NotLoaded | ContentState::Loading) {
                    self.reader.downloaded.remove(&m.header.id);
                }
                if old.content != m.content {
                    *old = m;
                    changed = true;
                }
            }
        }
        if changed {
            self.revs.reader += 1;
            self.want_bodies();
            self.bring_found();
        }
        if !self.reader.downloaded.is_empty() {
            self.reader.refresh_again = Some(before);
        }
    }

    /// The messages above a long conversation's end (ReaderEarlier), put above what's shown:
    /// the reader's anchor keeps what's being read where it is.
    fn answer_earlier(&mut self, key: Key, result: Result<Answer, Fault>) {
        self.reader.asking_earlier = false;
        let Ok(Answer::Reader(page)) = result else { return };
        if self.reader.key.as_ref() != Some(&key) {
            return;
        }
        let Some(shown) = self.reader.page.as_mut() else { return };
        let mut messages: Vec<ReaderMessage> = page.messages.into_iter().filter(|m| !shown.messages.iter().any(|x| x.header.id == m.header.id)).collect();
        messages.append(&mut shown.messages);
        shown.messages = messages;
        shown.total = shown.total.max(page.total);
        self.reader.earlier = page.earlier;
        self.revs.reader += 1;
        self.want_bodies();
        self.bring_found();
        self.reanchor();
    }

    /// A whole-mailbox action's answer: its op takes the notice's and the stack's Undo
    /// (UndoMail undoes it all); then the list is read again.
    fn answer_act_all(&mut self, id: u64, result: Result<Answer, Fault>, now: f64, fx: &mut Effects) {
        match result {
            // The engine moved on: it goes again once the engine says its revision. Once for a
            // whole mailbox (what's in it changed); hand-picked conversations are named, so a
            // newer revision changes nothing about what they are, and they go again as single
            // actions do: a busy mailbox (a download, the move's own first half) isn't a refusal.
            Err(Fault::Stale)
                if self.all_acts.front().is_some_and(|a| a.0 == id)
                    && !self.all_fixed.contains_key(&id)
                    && (self.all_stale == 0 || (self.all_acts.front().is_some_and(|a| a.4.is_some()) && self.all_stale < STALE_TRIES)) =>
            {
                self.all_stale += 1;
                self.act_answered_at = now;
                fx.push(Effect::WakeAt(now + 0.16));
                return;
            }
            _ => {}
        }
        self.all_stale = 0;
        let popped = self.all_acts.pop_front();
        let label = match &popped {
            Some((_, _, MailAction::Label { collection, .. }, _, _)) => Some(collection.clone()),
            _ => None,
        };
        let did = popped.as_ref().map(|p| self.done_words(&p.2));
        // Picked conversations' changes shown at once (SubmitMailKeys): kept until the list has
        // them, or taken back if it didn't happen.
        let keys = popped.and_then(|p| p.4);
        self.all_fixed.remove(&id);
        match result {
            Ok(Answer::Bulk { op, conversations }) => {
                self.act_answered_at = now;
                self.mail_op_ids.push(op);
                // Its receipts say how much is still on its way to the server (the foot's
                // "Sending 2,400 changes to Gmail"), and when it's all there.
                let verb = match self.all_words.remove(&id) { Some((_, v)) => v, None => "change" };
                if let Some(l) = &label {
                    self.note_op_label(op, l);
                }
                self.bulk_ops.insert(op);
                if let Some(d) = did {
                    self.op_done.insert(op, d);
                }
                if let Some(k) = &keys {
                    self.op_keys.insert(op, k.clone());
                }
                self.mail_ops.push(MailOp { op, account: String::new(), verb, subject: None, label, waiting: HashMap::new(), sum: Some(Sum::Bulk { all: conversations }) });
                self.want_receipts = true;
                // Kept with the window's state: after a quit the engine carries on sending it, and
                // the relaunched app follows its receipts again (the foot's count).
                fx.push(Effect::SavePanes);
                let done = self.all_done.remove(&id);
                // Its rows' changes are the engine's now (kept until the list has them).
                self.answered(id);
                for e in self.local.iter_mut().filter(|e| e.act == id) {
                    e.op = Some(op);
                }
                for u in self.history.iter_mut() {
                    if u.undo == UndoRef::Pending(id) {
                        u.undo = UndoRef::Ready(op);
                        // What Undo will say it undid: the action as done, not as under way.
                        if let Some(d) = &done {
                            u.text.clone_from(d);
                        }
                    }
                    // The second of a move on labels (its taking off), under the same Undo.
                    for g in u.group.iter_mut().filter(|g| **g == UndoRef::Pending(id)) {
                        *g = UndoRef::Ready(op);
                    }
                }
                if let Notice::Shown { undo, text, .. } = &mut self.notice
                    && *undo == UndoRef::Pending(id)
                {
                    *undo = UndoRef::Ready(op);
                    // Recorded whole now (the engine's Bulk is durable): "Archiving 3,000…"
                    // becomes "Archived 3,000", with the engine's count where it's the action's.
                    if let Some(done) = &done {
                        text.clone_from(done);
                    }
                    if (text.starts_with(crate::words::MARKED_DONE) || !text.starts_with("Marked")) && !text.contains("tarred") && !text.contains(" · ")
                        && let Some((verb, _)) = text.rsplit_once(' ')
                    {
                        *text = format!("{verb} {}", dir::grouped(conversations));
                    }
                    self.revs.notice += 1;
                }
                if let Some(i) = self.undo_after.iter().position(|a| *a == id) {
                    self.undo_after.remove(i);
                    self.undos.push_back(op);
                }
            }
            Ok(_) => {
                self.answered(id);
                self.drop_undo(id);
            }
            Err(f) => {
                // The other halves of the same action (a Gmail move's label and its taking off):
                // the queued one isn't sent, and the rows shown changed come back.
                let entry = self.history.iter().find(|u| u.undo == UndoRef::Pending(id) || u.group.contains(&UndoRef::Pending(id)));
                let partial = entry.is_some_and(|u| u.undo != UndoRef::Pending(id));
                let halves: Vec<u64> = entry.map(|u| std::iter::once(&u.undo).chain(u.group.iter()).filter_map(|g| match g {
                    UndoRef::Pending(x) if *x != id => Some(*x),
                    _ => None,
                }).collect()).unwrap_or_default();
                let first = entry.and_then(|u| u.act);
                for h in &halves {
                    self.all_acts.retain(|a| a.0 != *h);
                    self.local.retain(|e| e.act != *h);
                    self.drop_undo(*h);
                }
                if let Some(first) = first {
                    self.local.retain(|e| e.act != first);
                }
                self.drop_undo(id);
                self.local.retain(|e| e.act != id);
                // Back where each was: the last taken out goes back first.
                for k in keys.iter().flatten().rev() {
                    self.unedit_found(k);
                }
                let words = if f == Fault::Storage {
                    DISK_REFUSED.to_owned()
                } else if matches!(&f, Fault::Provider(p) if p.reason == "notInStep") {
                    // Which account held it back isn't said: the Mac of the first in the view's order.
                    let (leads, on) = &self.catching_up;
                    let lead = leads.first().map_or(crate::words::OTHER_MAC, |(_, mac)| mac.as_str());
                    crate::words::catching_up(on.as_deref(), lead)
                } else if partial {
                    crate::words::fill("Only part of that was done. {why}", &[("why", dir::sentence(f))])
                } else {
                    crate::words::fill("Nothing was changed. {why}", &[("why", dir::sentence(f))])
                };
                // The refusal of the action whose notice is up takes its place; of an earlier one, it's
                // news that waits behind the Undo up now.
                if matches!(&self.notice, Notice::Shown { undo: UndoRef::Pending(x), .. } if *x == id) {
                    self.show_notice(NoticeKind::Failed, words, None, UndoRef::None, now, fx);
                } else {
                    self.show_late_notice(NoticeKind::Failed, words, None, now, fx);
                }
            }
        }
        self.schedule_reload();
    }

    fn answer_act(&mut self, id: u64, act: Option<Act>, result: Result<Answer, Fault>, now: f64, fx: &mut Effects) {
        let stale_retry = matches!(result, Err(Fault::Stale)) && act.as_ref().is_some_and(|a| a.retried < STALE_TRIES);
        self.answer_act_inner(id, act, result, now, fx);
        if !stale_retry {
            self.bulk_answered(id, now, fx);
        }
    }

    fn answer_act_inner(&mut self, id: u64, act: Option<Act>, result: Result<Answer, Fault>, now: f64, fx: &mut Effects) {
        // Nothing was recorded, so the engine's revision didn't move on as the next change would
        // expect of it (each after a failure said "The mailbox changed").
        if result.is_err() {
            self.act_rev = 0;
        }
        match result {
            // Not an action for where it is, which the app hadn't seen it was: said, its row back.
            Err(Fault::Provider(p)) if matches!(p.reason, "archiveInTrash" | "archiveInSpam" | "alreadyInTrash") => {
                self.local.retain(|e| e.act != id);
                self.drop_undo(id);
                self.revs.list += 1;
                self.revs.reader += 1;
                let words = if p.reason == "archiveInSpam" { crate::words::IN_SPAM } else { crate::words::IN_TRASH };
                self.show_notice_for(NoticeKind::Info, words.to_owned(), None, UndoRef::None, 4.0, now, fx);
                self.schedule_reload();
            }
            // A folder account keeps reminders in a folder of its own, which it doesn't have.
            Err(Fault::Provider(p)) if p.reason == "snoozeFolderMissing" => {
                self.local.retain(|e| e.act != id);
                self.drop_undo(id);
                self.revs.list += 1;
                self.revs.reader += 1;
                self.show_notice_for(NoticeKind::Failed, crate::words::NO_REMINDERS_FOLDER.to_owned(), None, UndoRef::None, NOTICE_SECS * 2.0, now, fx);
                self.schedule_reload();
            }
            Ok(Answer::Action(op)) => {
                self.answered(id);
                for e in self.local.iter_mut().filter(|e| e.act == id) {
                    e.op = Some(op);
                }
                // The next of a bulk action waits for the engine's word of its new revision
                // (pump), not for the list to be read again.
                self.act_answered_at = now;
                fx.push(Effect::WakeAt(now + 0.16));
                // A notice that waited for the engine: something did change.
                if let Some(i) = self.deferred.iter().position(|d| d.0 == id) {
                    let (_, kind, text, subject, before) = self.deferred.remove(i);
                    self.show_notice(kind, text, subject, UndoRef::Pending(id), now, fx);
                    if let Some(u) = self.history.last_mut() {
                        u.again = act.clone();
                    }
                    if let Notice::Shown { selection, .. } = &mut self.notice {
                        *selection = before.clone();
                    }
                    if let Some(u) = self.history.last_mut() {
                        u.selection = before;
                    }
                }
                if let Some(a) = act.as_ref().filter(|a| a.mail.is_some())
                    && let Target::Thread(key) = &a.target
                {
                    self.mail_op_ids.push(op);
                    let subject = a.subject.clone();
                    let verb = a.mail.as_ref().map_or("change", |(_, m)| verb(m));
                    let label = match a.mail.as_ref() {
                        Some((_, MailAction::Label { collection, .. })) => Some(collection.clone()),
                        _ => None,
                    };
                    if let Some(l) = &label {
                        self.note_op_label(op, l);
                    }
                    self.mail_ops.push(MailOp { op, account: key.account.clone(), verb, subject, label, waiting: HashMap::new(), sum: None });
                }
                for u in self.history.iter_mut() {
                    if u.undo == UndoRef::Pending(id) {
                        u.undo = UndoRef::Ready(op);
                    }
                    for g in u.group.iter_mut().filter(|g| **g == UndoRef::Pending(id)) {
                        *g = UndoRef::Ready(op);
                    }
                }
                if let Some(i) = self.undo_after.iter().position(|a| *a == id) {
                    self.undo_after.remove(i);
                    self.undos.push_back(op);
                } else if let Notice::Shown { undo, .. } = &mut self.notice
                    && *undo == UndoRef::Pending(id)
                {
                    *undo = UndoRef::Ready(op);
                    self.revs.notice += 1;
                }
            }
            Ok(_) => {
                self.answered(id);
                // Back from Reminders: several changes of the engine's own, so its revision is
                // heard again before the next.
                if act.as_ref().is_some_and(|a| a.until == Some(WAKE)) {
                    self.act_rev = 0;
                }
                // What was shown for it goes back: the row is where it was.
                self.local.retain(|e| e.act != id);
                self.schedule_reload();
                // Nothing changed (archiving a draft, or a conversation in Sent that isn't in the
                // inbox): nothing is said and nothing goes on the stack (W2). A notice already up
                // for it goes.
                if let Notice::Shown { undo, .. } = &self.notice
                    && *undo == UndoRef::Pending(id)
                {
                    self.set_notice(Notice::None);
                }
                self.drop_undo(id);
            }
            Err(Fault::Stale) if act.as_ref().is_some_and(|a| a.retried < STALE_TRIES) => {
                // The engine moved on under it. An account's change goes again once the engine
                // says its revision (pump waits for it), with no reload of the list; the demo's
                // once the list is fresh.
                let account = act.as_ref().is_some_and(|a| a.mail.is_some());
                if let Some(mut a) = act {
                    a.retried += 1;
                    self.acts.push_front(a);
                }
                if account {
                    self.act_answered_at = now;
                    fx.push(Effect::WakeAt(now + 0.16));
                } else if self.load.is_none() {
                    self.start_load(LoadKind::Buffer);
                }
            }
            // A Google account that's read-only for now: the change goes back, and the notice
            // offers to allow changes (the person tries again after).
            Err(Fault::Provider(p)) if p.kind == FailureKind::Permission && p.reason == "modifyScopeRequired" => {
                self.local.retain(|e| e.act != id);
                self.drop_undo(id);
                self.revs.list += 1;
                self.revs.reader += 1;
                let account = act.and_then(|a| match a.target {
                    Target::Thread(k) => Some(k.account),
                    Target::Stack(_) => None,
                });
                let undo = account.map_or(UndoRef::None, UndoRef::Allow);
                self.show_notice(NoticeKind::Failed, crate::words::READ_ONLY.to_owned(), None, undo, now, fx);
            }
            Err(f) if self.bulk_run.iter().any(|b| b.2.iter().any(|(x, _)| *x == id)) => {
                // One of a bulk action's: counted, said once at its end (bulk_answered).
                self.local.retain(|e| e.act != id);
                self.drop_undo(id);
                if let Some(b) = self.bulk_run.iter_mut().find(|b| b.2.iter().any(|(x, _)| *x == id))
                    && let Some((_, key)) = b.2.iter().find(|(x, _)| *x == id)
                {
                    if !b.3.contains(key) {
                        b.3.push(key.clone());
                    }
                    b.4 = Some(f);
                }
                if self.load.is_none() {
                    self.start_load(LoadKind::Buffer);
                }
            }
            Err(f) => {
                self.local.retain(|e| e.act != id);
                self.drop_undo(id);
                // A write that couldn't be saved may be a full disk: say so, and ask the
                // directory, which knows (3W5).
                let words = if f == Fault::Storage {
                    self.want_dir = true;
                    DISK_REFUSED.to_owned()
                } else {
                    dir::sentence(f).to_owned()
                };
                // The refusal of the action whose notice is up takes its place; of an earlier one, it's
                // news that waits behind the Undo up now.
                if matches!(&self.notice, Notice::Shown { undo: UndoRef::Pending(x), .. } if *x == id) {
                    self.show_notice(NoticeKind::Failed, words, None, UndoRef::None, now, fx);
                } else {
                    self.show_late_notice(NoticeKind::Failed, words, None, now, fx);
                }
                if self.load.is_none() {
                    self.start_load(LoadKind::Buffer);
                }
            }
        }
    }

    /// A bulk action's change was answered: at the last, if any failed, the notice says how many
    /// changed and how many didn't.
    fn bulk_answered(&mut self, id: u64, now: f64, fx: &mut Effects) {
        let Some(at) = self.bulk_run.iter().position(|b| b.2.iter().any(|(x, _)| *x == id)) else { return };
        self.bulk_run[at].2.retain(|(x, _)| *x != id);
        if !self.bulk_run[at].2.is_empty() {
            return;
        }
        let (said, all, _, failed, why, first) = self.bulk_run.remove(at);
        let failed = failed.len();
        if failed == 0 {
            return;
        }
        let done = all - failed;
        let why = why.map_or(String::new(), |f| format!(" {}", dir::sentence(f)));
        let text = if done == 0 { format!("Nothing changed: {failed} couldn't be.{why}") } else { format!("{said}: {done} of {all}. {failed} couldn't be.{why}") };
        // Its own Undo (what did change), not the newest action's; not a second history entry.
        // Undo here only while that action is still Z's newest (Undo and Z take the newest);
        // otherwise it's news about an earlier action, waiting behind any Undo.
        let newest = self.history.last().is_some_and(|u| u.act == Some(first));
        let undo = if newest { self.history.last().map_or(UndoRef::None, |u| u.undo.clone()) } else { UndoRef::None };
        self.present(Waiting { kind: NoticeKind::Failed, text, subject: None, undo, secs: NOTICE_SECS, until: None, own: newest }, !newest, now, fx);
    }

    fn answered(&mut self, act: u64) {
        let now = self.last_now;
        for e in &mut self.local {
            if e.act == act {
                e.answered = true;
                e.answered_at = now;
            }
        }
    }

    fn drop_undo(&mut self, act: u64) {
        self.undo_after.retain(|a| *a != act);
        self.deferred.retain(|d| d.0 != act);
        // Nothing changed, or it failed: nothing to take back (of a bulk action, that one
        // conversation; the next takes its place at the head of the group).
        for u in self.history.iter_mut() {
            u.group.retain(|g| *g != UndoRef::Pending(act));
            if u.undo == UndoRef::Pending(act)
                && !u.group.is_empty()
            {
                u.undo = u.group.remove(0);
            }
        }
        self.history.retain(|u| u.undo != UndoRef::Pending(act));
        if let Notice::Shown { undo, .. } = &mut self.notice
            && *undo == UndoRef::Pending(act)
        {
            *undo = UndoRef::None;
            self.revs.notice += 1;
        }
    }

    fn query(&self, after: Option<String>, at: Option<u64>, limit: usize) -> ViewQuery {
        let bundled = self.bundled_here();
        let splits = self.splits_here();
        let mut q = ViewQuery::new(if bundled { PresetId::Shelf } else if splits { PresetId::Splits } else { self.settings.preset });
        q.route = self.route.clone();
        if bundled || splits {
            q.route.all = false;
        }
        q.epoch = self.epoch;
        q.after = after;
        q.at_revision = at;
        q.limit = limit;
        q
    }

    fn start_load(&mut self, kind: LoadKind) {
        self.round += 1;
        self.incoming = None;
        self.want_more = false;
        // A new place has nothing to do with where a move left the person.
        if matches!(kind, LoadKind::Replace) {
            self.move_anchor = None;
            self.reload_due = None;
        }
        self.load = Some(Load { kind, round: self.round });
    }

    /// How many rows a refresh reloads before it replaces the list on screen.
    fn refresh_target(&self, total: Option<usize>) -> usize {
        // What's in view and its read-ahead; when scrolled, keep within one PAGE of refresh_start()
        // so refreshes complete in a single round-trip even under continuous background writes.
        let want = if self.refresh_start() > 0 {
            let start = self.refresh_start();
            (self.visible.end + 48).max(start + FIRST_PAGE).min(start + PAGE)
        } else {
            (self.visible.end + AHEAD).max(FIRST_PAGE)
        };
        total.map_or(want, |t| want.min(t))
    }

    /// Where a refresh starts: just above the viewport when scrolled so one PAGE covers the
    /// viewport plus read-ahead below.
    fn refresh_start(&self) -> usize {
        if self.buffer_from_top { 0 } else { self.visible.start.saturating_sub(16).min(self.list.total()) }
    }

    /// When the list is next read again for a change (reloads during a sync come at most every
    /// RELOAD_GAP).
    pub fn reload_wake(&self) -> Option<f64> {
        // Gathering a first download's rows: not before that's over (the sync's end wakes it
        // sooner).
        let wait = self.first_wait.filter(|_| self.first_gather());
        self.reload_due.map(|t| wait.map_or(t, |w| t.max(w)))
    }

    /// Round 18 (composing): the conversations with a message just sent with files (the outbox's).
    pub fn set_sent_files(&mut self, keys: Vec<Key>) {
        if keys != self.sent_files {
            self.sent_files = keys;
            mark_sent_files(&mut self.list.held, &self.sent_files);
            if let Some(inc) = &mut self.incoming {
                mark_sent_files(&mut inc.held, &self.sent_files);
            }
            self.revs.list += 1;
        }
    }

    /// The list from the server moved to has landed since the move (once).
    pub fn take_moved_list(&mut self) -> bool {
        let landed = self.moved_list && self.load.is_none();
        if landed {
            self.moved_list = false;
        }
        landed
    }

    fn accept_page(&mut self, query: ViewQuery, mut page: ListPage, fx: &mut Effects) {
        mark_sent_files(&mut page.rows, &self.sent_files);
        // The engine's row the page starts at (its cursor is "page:revision:epoch:row").
        // A page found by date says where it starts.
        let at = match query.after.as_deref() {
            Some(a) if a.starts_with("date:") => {
                self.moved_from = Some(page.first_ordinal);
                page.first_ordinal
            }
            Some(a) if a.starts_with("offset:") => page.first_ordinal,
            a => a.and_then(|a| a.rsplit(':').next()).and_then(|n| n.parse::<usize>().ok()).unwrap_or(0),
        };
        let first = query.after.is_none() || (self.incoming.is_none() && matches!(self.load, Some(Load { kind: LoadKind::Buffer, .. })));
        if query.after.is_none()
            && at == 0
            && self.splits_here()
            && self.route.stack.is_none()
            && !self.route.more
            && let Some(tab) = page.active_tab
        {
            let key = (self.route.scope.clone(), tab);
            if self.split_cache.len() >= 12 && !self.split_cache.contains_key(&key) {
                self.split_cache.retain(|(s, _), _| *s == self.route.scope);
            }
            self.split_cache.insert(key, page.clone());
        }
        match self.load {
            Some(Load { kind: LoadKind::Replace, .. }) if first => {
                self.clock = page.clock;
                let list = List::from_page(page);
                self.land(list, false, fx);
            }
            Some(Load { kind: LoadKind::Buffer, .. }) => {
                if first {
                    self.clock = page.clock;
                    self.incoming = Some(List::from_page_at(page, at));
                } else if let Some(inc) = &mut self.incoming {
                    if page.revision != inc.revision || page.rows_total != inc.total() {
                        self.start_load(LoadKind::Buffer);
                        return;
                    }
                    let start = inc.end();
                    inc.place(start, page.rows, page.next);
                }
                let done = self.incoming.as_ref().is_some_and(|inc| inc.end() >= self.refresh_target(Some(inc.total())) || inc.next.is_none());
                if done && let Some(inc) = self.incoming.take() {
                    self.land(inc, true, fx);
                }
            }
            Some(_) => {}
            None => {
                if first {
                    return;
                }
                // A next page fits the list the engine sent, not the rows left here after the
                // person's archives (4B1: comparing with those restarted the load for ever, and
                // the queued archives waited on it).
                if page.revision != self.list.revision || page.rows_total != self.list.engine_rows {
                    self.start_load(LoadKind::Buffer);
                    return;
                }
                let start = self.list.local_index(at);
                let buffered = self.list.place(start, page.rows, page.next);
                // What the person changed here and the engine hasn't answered yet holds on the
                // new rows too.
                for e in &self.local {
                    self.list.apply(e);
                }
                // So does a read an Open made in the engine, from a page read before it.
                mark_open_reads(&mut self.list, page.revision, &self.open_reads, &self.local);
                // Buffer appended pages fetched well ahead of the viewport so Rune doesn't rebuild
                // every virtual row key on each 100-row page; flush before overscan reaches them.
                let flush = !buffered
                    || self.pick_all
                    || self.hold_all
                    || self.list.published_end() < self.visible.end + PUBLISH_AHEAD
                    || self.list.end() >= self.list.total()
                    || self.list.end().saturating_sub(self.list.published_end()) >= PUBLISH_BATCH;
                if flush {
                    self.evict_and_publish();
                }
                if self.missing().is_some() {
                    self.want_more = true;
                }
            }
        }
    }

    /// A list replaces the one on screen: the edits still in flight laid over it, the cursor
    /// kept on its conversation (or where it was, if that's gone), and what was waiting for
    /// it done.
    fn land(&mut self, mut list: List, same_place: bool, fx: &mut Effects) {
        self.held = None;
        if self.drawer_until.is_some() {
            self.drawer_closes(fx);
        }
        let revision = list.revision;
        let now = self.last_now;
        // The settling hold is for this place's own list read again, never another place's (G H
        // just after H: Reminders holds the conversation, rightly).
        self.local.retain(|e| e.keeps(revision, |k| same_place && list.position(&Item::Thread(k.clone())).is_some(), now));
        // One kept only by the hold: the list is read again until it has the change or the hold ends.
        if self.local.iter().any(|e| e.answered && revision > e.revision) {
            self.schedule_reload();
        }
        // In the same place, the headings that keep their key and the rows Undo can put back go
        // on to the new list (acceptance W4, S3); another place's have nothing to do with it.
        if same_place {
            list.kept_headings = std::mem::take(&mut self.list.kept_headings);
            list.aired = std::mem::take(&mut self.list.aired);
            list.taken = std::mem::take(&mut self.list.taken);
            list.reindex();
        }
        for e in &self.local {
            list.apply(e);
        }
        // Rows an Undo put back stay while the engine is still taking the change back (a list read
        // before it doesn't have them yet); one it has them in, or none in flight, lets them go.
        let undoing = self.undo_busy || !self.undos.is_empty() || !self.undo_after.is_empty() || revision < self.latest;
        if !same_place || !undoing {
            self.put_back.clear();
        }
        for (k, t) in &self.put_back {
            list.put_back(k, t);
        }
        // An open still waiting to go again (the engine said Stale) has no read in any list
        // yet: its row stays read on this one.
        if let Some(waiting) = &self.want_open
            && let Some((_, at)) = self.open_reads.iter_mut().find(|(k, _)| *k == *waiting)
        {
            *at = revision;
        }
        // A read an Open made in the engine, which a list read before the engine's own read
        // would show unread again: kept on this one until a list read after it lands.
        self.open_reads.retain(|(_, at)| revision <= *at);
        mark_open_reads(&mut list, revision, &self.open_reads, &self.local);
        let old_at = self.cursor().and_then(|c| self.list.position(&c));
        let old_total = self.list.total();
        let old_items: Vec<Item> = if same_place { self.list.items() } else { Vec::new() };
        // What arrived above the rows the person had: counted for "N new" while the list is
        // scrolled away from its top (the list itself holds what's on screen in place).
        // An account's first download, the cursor still on the first row where it landed and
        // nothing open: what arrives above is newer mail of the same download, not news, so
        // the list stays on its newest (no "N new" for mail the person hasn't had yet).
        let downloading = self.downloading();
        // The list before this one landed during it, and it ended since (a small mailbox ends
        // between two reads): still the same first inbox.
        let first_download = downloading || (same_place && self.first_rows);
        self.first_rows = downloading;
        // A read begun before the download ended, still empty, isn't the one that has its mail.
        if list.total() > 0 || revision >= self.latest {
            self.first_coming = None;
        }
        if list.total() > 0 {
            self.first_wait = None;
        }
        let unplaced = !self.touched && (matches!(self.selection, Selection::Empty) || (old_at == Some(0) && matches!(self.selection, Selection::Cursor(_))));
        let to_top = same_place && first_download && unplaced && !self.picking() && self.finder.is_none();
        // At exactly the list's top, what arrives shows there (the list stays at its top); off
        // it by any amount, what's on screen holds and "N new" counts what's above (3R6).
        let at_top = crate::parts::list::scrolled() < 1.0;
        if same_place && !to_top && let Some(first) = old_items.first() {
            let had: std::collections::HashSet<&Item> = old_items.iter().collect();
            let new_items = list.items();
            let above = new_items.iter().take_while(|i| *i != first).filter(|i| !had.contains(i) && matches!(i, Item::Thread(_))).count();
            // Rows read again from higher up than were held aren't news: only what moved the row
            // down from where it was is, and nothing is where that row isn't in what was read.
            let above = match (self.list.position(first), list.position(first)) {
                (Some(was), Some(now)) => above.min(now.saturating_sub(was)),
                _ => 0,
            };
            // Unless what arrives would push the cursor's row out of sight: then what's on screen
            // holds, the cursor's row with it, and "N new" counts what's above.
            // (Past what's read yet, it's out of sight too.)
            let was = self.cursor().and_then(|c| self.list.position(&c));
            let seen = self.list_shown() && was.is_some_and(|was| self.visible.contains(&was));
            let pushed = match (was, self.cursor().and_then(|c| list.position(&c))) {
                (Some(was), Some(now)) => self.pushed_from_sight(&list, at_top, was, now),
                (Some(_), None) => list.total() > old_total,
                _ => false,
            };
            let kept = !seen || !pushed;
            self.follow |= !kept;
            if above > 0 && at_top && kept {
                self.stick_top = true;
            } else if above > 0 {
                self.arrived += above;
            }
        }
        // A row counts as gone only where the new list covers its old place: a reload reads the
        // view's window, so a row held away from it (the cursor's, the open one) isn't in it
        // and hasn't gone anywhere (review: "Moved out … elsewhere" after scrolling away).
        let (new_lo, new_end) = (list.lo(), list.end());
        let covered = |item: &Item| self.list.position(item).is_some_and(|i| i >= new_lo && i < new_end);
        let gone_open = match &self.selection {
            // Drafts are its own rows, not this list's.
            Selection::Reading { thread, .. } if same_place && self.finder.is_none() && !self.in_drafts() => {
                let item = Item::Thread(thread.clone());
                // In the list a moment ago, not taken out by the person here, and not now.
                (old_items.contains(&item) && covered(&item) && !self.own_leaving.get(thread).is_some_and(|t| self.last_now - t < 30.0) && list.position(&item).is_none() && !self.local.iter().any(|e| matches!(&e.target, Target::Thread(k) if k == thread))).then(|| (thread.clone(), self.summary(thread).map(|s| s.facts.subject.clone())))
            }
            _ => None,
        };
        // Its conversation's date changed: it passed the row that was above it.
        let moved_up = self.cursor().filter(|_| same_place && self.finder.is_none() && self.list_shown()).filter(|c| {
            let above = old_items.iter().position(|i| i == c).and_then(|i| i.checked_sub(1)).map(|i| &old_items[i]);
            matches!((above.and_then(|a| list.position(a)), list.position(c)), (Some(a), Some(c)) if c < a)
        });
        list.published_end = list.end();
        list.version = self.list.version.wrapping_add(1);
        self.list = list;
        self.turn_page();
        // The split the engine opened on is the place from here on: emptying it stays in it.
        if self.splits_here() {
            self.home = self.route.scope.clone();
            if self.route.tab.is_none() {
                self.route.tab = self.list.active_tab;
            }
        }
        if !same_place {
            self.touched = false;
            // A selection belongs to the list it was made in (4W1).
            self.clear_picks();
        }
        // The open conversation left this mailbox on another device: it stays readable here,
        // the notice says so, and its button goes on to the conversation after it.
        if let Some((_, subject)) = gone_open {
            let next = self.items_from(old_at.unwrap_or(0));
            self.gap = next.clone();
            let words = format!("Moved out of {} elsewhere", self.title());
            let now = self.last_now;
            self.show_notice_for(NoticeKind::Elsewhere, words, subject, next.map_or(UndoRef::None, UndoRef::GoOn), NOTICE_SECS * 2.0, now, fx);
        }
        self.load = None;
        self.revs.list += 1;
        self.buffer_from_top = false;
        if self.list.revision < self.latest {
            self.schedule_reload();
        }
        if self.missing().is_some() {
            self.want_more = true;
        }
        // What an undo brings back isn't in a list read before the engine had taken it back: the
        // cursor goes on waiting for it.
        let undoing = self.undo_busy || !self.undos.is_empty() || !self.undo_after.is_empty() || self.list.revision < self.latest;
        let awaited = matches!(&self.landing, Some(Landing::On(item)) if undoing && self.list.position(item).is_none());
        if std::mem::take(&mut self.follow) && self.list_shown() && self.finder.is_none() && let Some(c) = self.cursor() {
            match self.list.position(&c) {
                Some(_) => fx.push(Effect::Reveal(item_key(&c))),
                // Its page is on its way.
                None => self.follow = self.missing().is_some(),
            }
        }
        if awaited {
        } else if let Some(landing) = self.landing.take() {
            self.apply_landing(landing, fx);
            match std::mem::take(&mut self.land_step) {
                0 => {}
                n if matches!(self.selection, Selection::Cursor(_)) => self.move_cursor(n, fx),
                _ => {}
            }
        } else if let Some(item) = moved_up {
            // The cursor's row went up the list (a reply in it): the list follows it.
            fx.push(Effect::Reveal(item_key(&item)));
        } else if to_top {
            if let Some(first) = self.list.items().into_iter().next()
                && self.cursor().as_ref() != Some(&first)
            {
                fx.push(Effect::Reveal(item_key(&first)));
                if matches!(self.selection, Selection::Cursor(_)) {
                    self.set_selection(Selection::Cursor(first));
                }
            }
        } else if self.finder.as_ref().is_some_and(|f| !f.query.trim().is_empty()) {
            // While searching the cursor stands on a result, which needn't be in the mailbox's
            // list underneath: a refresh of that list leaves it alone.
        } else if !same_place
            && let Selection::Cursor(item) = &self.selection
            && self.list.position(item).is_none()
        {
            // A new place's list: a cursor left from the last place has nothing to stand on.
            self.set_selection(Selection::Empty);
        } else if same_place
            && self.cursor().is_some_and(|c| self.list.position(&c).is_none())
            && self.list.total() > old_total
            && self.missing().is_some()
        {
            // The list grew (mail arrived) and pushed the cursor's row past what's loaded: it's
            // still there, further down. The cursor (and the conversation beside it) stays on
            // it while the rows above it load.
            self.want_more = true;
        } else if same_place
            && let Selection::Cursor(item) = &self.selection
            && self.list.position(item).is_none()
            && !self.list.held().is_empty()
            && old_at.is_some_and(|i| i >= self.list.lo() && i < self.list.end())
        {
            // The cursor's row went (elsewhere): the cursor stays where it was in the list.
            let next = self.items_from(old_at.unwrap_or(0));
            self.set_selection(next.map_or(Selection::Empty, Selection::Cursor));
        }
        if self.open_key().is_none() {
            self.plan_ahead();
        }
    }

    /// Whether the list landing (`next`) moves the cursor's row, at `was` in the list on screen
    /// and `now` in the new one, down past the last row in sight. Measured from what stays put on
    /// screen: at the very top the list's top (rows arriving above show there and push the rest
    /// down), off it the first row in sight (the virtual list keeps that one where it was). A row
    /// this list doesn't move down never counts, wherever it is: the last rows in sight, under a
    /// resting pointer, were taken for pushed by every refresh, revealed with the list's margin,
    /// and the list stepped a row at a time under the pointer.
    fn pushed_from_sight(&self, next: &List, at_top: bool, was: usize, now: usize) -> bool {
        let (top_was, top_now) = if at_top {
            (0, 0)
        } else {
            (self.visible.start..self.list.end())
                .find_map(|i| self.list.row(i).and_then(row_item).and_then(|item| next.position(&item)).map(|n| (i, n)))
                .unwrap_or((self.visible.start, self.visible.start))
        };
        let before = was as isize - top_was as isize;
        let after = now as isize - top_now as isize;
        let last = self.visible.end.saturating_sub(1) as isize - top_was as isize;
        after > before && after >= last
    }

    fn items_from(&self, at: usize) -> Option<Item> {
        let rows = self.list.held();
        let at = at.saturating_sub(self.list.lo()).min(rows.len());
        rows[at..].iter().chain(rows[..at].iter().rev()).find_map(row_item)
    }

    fn apply_landing(&mut self, landing: Landing, fx: &mut Effects) {
        let item = match landing {
            Landing::On(item) => self.list.position(&item).map(|_| item),
            Landing::At(i) => self.items_from(i),
            Landing::First => self.list.items().into_iter().next(),
            Landing::Carry(key, focus) => {
                let item = Item::Thread(key.clone());
                let found = self.list.position(&item).is_some();
                match focus {
                    Some(focus) => {
                        self.set_selection(Selection::Reading { thread: key.clone(), focus });
                        self.open_reader(key, false);
                    }
                    None if found => self.set_selection(Selection::Cursor(item.clone())),
                    None => self.set_selection(Selection::Empty),
                }
                if found {
                    fx.push(Effect::Reveal(item_key(&item)));
                }
                return;
            }
        };
        if let Some(item) = &item {
            fx.push(Effect::Reveal(item_key(item)));
        }
        self.set_selection(item.map_or(Selection::Empty, Selection::Cursor));
    }

    /// A reader page landed. Pages gather oldest first until every header is in, then replace
    /// what the reader shows, so later pages never shift it. An open's page names the message
    /// the engine reads first; if it's a window in the middle of a long conversation, the
    /// reader asks for the whole from the start (local reads, a few milliseconds).
    fn accept_reader(&mut self, page: ReaderPage, continues: bool, fx: &mut Effects) {
        if self.reader.key.as_ref() != Some(&page.key) {
            return;
        }
        let key = page.key.clone();
        if let Some(focus) = &page.focus {
            self.reader.focus = Some(focus.clone());
        }
        // A long conversation (a window from the message read first, or more than a page from
        // its start): its end first.
        let long = page.start.is_some() || (page.next.is_some() && page.total > WINDOW_AFTER);
        if !continues && long && !std::mem::take(&mut self.reader.tail_landing) {
            self.reader.incoming = None;
            // A long conversation reads its window first (from the message the engine reads first
            // to the newest), the earlier ones when asked: thousands of messages never wait on
            // being read sixteen at a time before anything shows.
            let window = page.total > WINDOW_AFTER && !self.reader.whole;
            self.reader.windowed = window;
            // The conversation's end first (the newest 50 in one read, ReaderTail); if the
            // message read first isn't among them, the window from that message as before.
            self.reader.tail = window;
            // A new open of what's shown keeps the earlier messages already brought in.
            if self.reader.page.as_ref().is_none_or(|p| p.key != key) {
                self.reader.earlier = None;
            }
            if window {
                self.reader.window_start = page.start.clone();
            }
            self.want_reader.get_or_insert((key, false, None));
            return;
        }
        let gathered = match self.reader.incoming.take() {
            Some(mut inc) if continues && inc.key == page.key => {
                inc.messages.extend(page.messages);
                inc.next = page.next;
                inc.revision = page.revision;
                inc.total = page.total;
                inc.ready = page.ready;
                inc.failure = page.failure;
                inc
            }
            _ => page,
        };
        if let Some(after) = gathered.next.clone() {
            self.reader.incoming = Some(gathered);
            self.want_reader.get_or_insert((key, false, Some(after)));
            return;
        }
        let first = self.reader.page.is_none();
        if first {
            // Its HTML is a local read away: wait for it, so the first frame shows it formatted.
            let needed = self.bodies_needed(&gathered);
            if !needed.is_empty() {
                for id in needed {
                    if !self.reader.want_body.contains(&id) && !self.reader.asking_body.contains(&id) {
                        self.reader.want_body.push(id);
                    }
                }
                self.reader.held = Some(gathered);
                return;
            }
        }
        self.reader.held = None;
        self.land_reader(gathered, first, fx);
    }

    /// The HTML messages a page shows in full whose bodies the reader hasn't read yet.
    /// Print… waits for every message's text and formatted body, folded ones too, then prints;
    /// after 15 seconds it prints what's here (a message not downloaded prints its start).
    fn print_when_ready(&mut self, now: f64, fx: &mut Effects) {
        let (Some(since), Some(page)) = (self.reader.printing, &self.reader.page) else { return };
        let key = page.key.clone();
        // Print All Messages… on a long conversation shown from its end: every earlier message
        // comes in first, 200 at a time (6N2: it printed the newest 50 of 259).
        let gathering = self.reader.print_all && ((self.reader.tail && self.reader.earlier.is_some()) || self.reader.windowed || (self.reader.whole && (self.want_reader.is_some() || self.reader_busy)));
        // Only what prints whole is waited for (a folded message prints its start).
        let (waiting, missing, html, shown, total, on_way) = {
            let whole: Vec<&ReaderMessage> = page.messages.iter().enumerate().filter(|(i, _)| self.prints_in_full(page, *i)).map(|(_, m)| m).collect();
            let waiting = whole.iter().any(|m| m.content == ContentState::Loading && m.header.fetchable);
            let missing: Vec<String> = whole.iter().filter(|m| m.content == ContentState::NotLoaded && m.header.fetchable && !self.hydrate_failed.contains_key(&m.header.id)).map(|m| m.header.id.clone()).collect();
            let html: Vec<String> = whole.iter().filter(|m| self.html_pending(m)).map(|m| m.header.id.clone()).collect();
            // Messages on their way (loading, or downloaded and not yet read back): not ready.
            let on_way = whole.iter().filter(|m| (m.content == ContentState::Loading && m.header.fetchable) || (m.content == ContentState::NotLoaded && self.reader.downloaded.contains(&m.header.id))).count();
            let waiting = waiting || missing.iter().any(|id| self.reader.downloaded.contains(id));
            let missing: Vec<String> = missing.into_iter().filter(|id| !self.reader.downloaded.contains(id)).collect();
            (waiting, missing, html, page.messages.len(), page.total.max(page.messages.len()), on_way)
        };
        let ready = shown.saturating_sub(missing.len() + html.len());
        // The reader's foot says how far it's got (with Cancel), every print that waits: of every
        // message for Print All, of the page's for Print… (it prints only those).
        let of = if self.reader.print_all { total } else { shown };
        let counted = (shown.saturating_sub(missing.len() + html.len() + on_way)).min(of);
        if self.reader.print_count != Some((counted, of)) {
            self.reader.print_count = Some((counted, of));
            self.revs.reader += 1;
        }
        // Print… waits 15 s at most; Print All for as long as it keeps getting further, with its
        // own progress (a long thread's bodies take a while), and 15 s once it stops.
        let stuck = if self.reader.print_all {
            let (at, got) = self.reader.print_progress.unwrap_or((since, usize::MAX));
            if got != ready {
                self.reader.print_progress = Some((now, ready));
            }
            // While downloads are still on their way the engine is getting there (a long thread's
            // bodies can queue behind the account's own downloads): a minute without one landing;
            // with none on the way, 15 s; ten minutes in all.
            let quiet = now - if got != ready { now } else { at };
            let fetching = !self.hydrating.is_empty() || !self.reader.asking_body.is_empty();
            quiet > if fetching { 60.0 } else { 15.0 } || now - since > 600.0
        } else {
            now - since > 15.0
        };
        if (!gathering && !waiting && missing.is_empty() && html.is_empty()) || stuck {
            self.reader.printing = None;
            self.reader.print_progress = None;
            self.reader.print_count = None;
            self.reader.print_asked.clear();
            self.reader.print_bodies.clear();
            self.reader.print_asked_earlier = false;
            self.revs.reader += 1;
            if self.reader.print_all && total > HTML_AHEAD_EACH * 10 {
                self.print_notice(format!("Printing {} messages", crate::parts::thread::thousands(shown)), now, fx);
            }
            fx.push(Effect::Print);
            return;
        }
        // Downloads asked for messages that have since come in go (they'd only be downloaded again).
        if let Some(page) = self.reader.page.as_ref() {
            self.hydrate.retain(|(k, id)| *k != key || page.messages.iter().find(|m| m.header.id == *id).is_none_or(|m| m.content == ContentState::NotLoaded));
        }
        if gathering && !self.reader.asking_earlier && let Some(before) = self.reader.earlier.clone() {
            self.reader.asking_earlier = true;
            self.reader.want_earlier = Some((key.clone(), before));
            self.reader.print_asked_earlier = true;
        }
        // What the print asks for is remembered, so Cancel takes back what hasn't gone yet.
        for id in missing {
            let want = (key.clone(), id);
            if !self.hydrate.contains(&want) && !self.hydrating.contains(&want) {
                self.hydrate.push(want.clone());
                self.reader.print_asked.push(want);
            }
        }
        for id in html {
            if !self.reader.want_body.contains(&id) && !self.reader.asking_body.contains(&id) {
                self.reader.want_body.push(id.clone());
                self.reader.print_bodies.push(id);
            }
        }
    }

    /// Print All's progress, one notice changing in place (no Undo: nothing to take back).
    fn print_notice(&mut self, text: String, now: f64, fx: &mut Effects) {
        if let Notice::Shown { text: shown, kind: NoticeKind::Info, due, secs, .. } = &mut self.notice
            && (shown.starts_with("Getting every message to print") || shown.starts_with("Printing "))
        {
            *shown = text;
            *due = now + *secs;
            self.revs.notice += 1;
            return;
        }
        self.show_notice_for(NoticeKind::Info, text, None, UndoRef::None, 20.0, now, fx);
    }

    fn bodies_needed(&self, page: &ReaderPage) -> Vec<String> {
        let turns_mode = self.settings.reader == inbox_core::settings::ReaderStyle::Turns && page.messages.len() >= 2;
        (0..page.messages.len())
            .filter(|&i| {
                self.shows_in_full(page, i)
                    || (turns_mode && {
                        let m = &page.messages[i];
                        m.header.attachments.iter().any(|a| a.inline && a.mime.starts_with("image/"))
                            || m.header.text.as_deref().is_some_and(quote::has_image_placeholder)
                    })
            })
            .map(|i| &page.messages[i])
            .filter(|m| self.html_pending(m))
            .map(|m| m.header.id.clone())
            .collect()
    }

    /// The reader shows `page`, whole.
    fn land_reader(&mut self, page: ReaderPage, first: bool, fx: &mut Effects) {
        // Earlier messages of a conversation still being indexed arrive above the ones shown,
        // and at the top of the reader no scroll anchor holds: keep what was first in place.
        let kept = self
            .reader
            .page
            .as_ref()
            .and_then(|p| p.messages.first())
            .map(|m| m.header.id.clone())
            .filter(|id| page.messages.first().is_some_and(|m| m.header.id != *id) && page.messages.iter().any(|m| m.header.id == *id));
        for m in page.messages.iter().filter(|m| m.header.unread) {
            if !self.reader.was_unread.contains(&m.header.id) {
                self.reader.was_unread.push(m.header.id.clone());
            }
        }
        self.reader.page = Some(page);
        self.reader.failed = None;
        self.revs.reader += 1;
        // Where it opens: where it came from asks (a notification: the newest; search: the
        // message that matches), else where the person last read it this session, else on its
        // first new message, else its newest (`opens_on`).
        let arrive = self.reader.arrive.clone().and_then(|a| self.reader.page.as_ref().and_then(|p| self.arrival_target(p, &a)));
        let place = self.reader.key.as_ref().and_then(|k| self.places.get(&key_str(k)).copied());
        // A reply sent here: the page settles on it once it's in.
        let sent = self.reader.settle_sent.as_ref().and_then(|before| {
            self.reader.page.as_ref().and_then(|p| p.messages.iter().rev().find(|m| m.from_me && !before.contains(&m.header.id)).map(|m| m.header.id.clone()))
        });
        if let Some(id) = sent {
            self.reader.settle_sent = None;
            // Kept in sight, not scrolled to the focus line: its copy takes the place its card had
            // on screen, so a short window's page doesn't jump as it lands (N1/W5).
            fx.push(Effect::KeepMessage(id));
        } else if first && let Some(id) = arrive {
            self.reader.arrive = None;
            // The message it came for shows in full.
            if !self.expanded.contains(&id) {
                self.expanded.push(id.clone());
            }
            self.want_bodies();
            // The first message: the page at its top, its title in view, not a sliver of it under
            // the band (99). Any later one is scrolled to.
            let at = self.reader.page.as_ref().and_then(|p| p.messages.iter().position(|m| m.header.id == id));
            fx.push(if at == Some(0) { Effect::ScrollReader(0.0) } else { Effect::RevealMessage(id) });
        } else if first && let Some(y) = place {
            fx.push(Effect::ScrollReader(y));
        } else if first {
            // At its top where it opens there: the reader keeps its offset from one conversation
            // to the next (J and K), so a short one would open part way down otherwise.
            fx.push(self.opens_on().map_or(Effect::ScrollReader(0.0), Effect::RevealMessage));
        }
        if let Some(id) = kept {
            // Room below for the page to scroll into, so what was being read can stay put.
            self.reader.keep_room = true;
            fx.push(Effect::KeepMessage(id));
        }
        // Everyone in it, for completing recipients.
        if let Some(page) = &self.reader.page {
            for m in &page.messages {
                let h = &m.header;
                for p in std::iter::once(&h.from).chain(&h.to).chain(&h.cc) {
                    if let Some(a) = &p.address
                        && !self.people.iter().any(|(_, x)| x.eq_ignore_ascii_case(a))
                    {
                        self.people.push((p.name.clone(), a.clone()));
                    }
                }
                if let (Some(sign), Some(a)) = (&m.impostor, h.from.address.as_deref().map(str::to_ascii_lowercase))
                    && !self.doubtful.iter().any(|(x, _)| *x == a)
                {
                    self.doubtful.push((a, crate::parts::impostor::short_words(sign)));
                }
            }
        }
        if first && !self.reader.bodies.values().all(Option::is_none) {
            fx.push(Effect::HtmlLanded);
        }
        if first {
            self.read_on_open();
        }
        self.want_bodies();
    }

    /// Asks for the text of the messages the reader shows in full that don't have it yet: the
    /// newest, and any the person unfolded.
    fn want_bodies(&mut self) {
        let Some(page) = &self.reader.page else { return };
        // Turns show every message's own words: the last thirty's text comes.
        let every = self.turns();
        let wanted: Vec<(Key, String)> = (0..page.messages.len())
            .filter(|&i| self.shows_in_full(page, i) || (every && i + 30 >= page.messages.len()))
            .map(|i| &page.messages[i])
            .filter(|m| m.content == ContentState::NotLoaded && m.header.fetchable && !self.hydrate_failed.contains_key(&m.header.id))
            .map(|m| (page.key.clone(), m.header.id.clone()))
            .collect();
        // A preview the cursor is passing through takes only what's on this computer (the
        // demo's mail is made here); an account's mail waits for the cursor to rest.
        let passing = self.preview_rests_at.is_some() && self.open_key().is_none() && !self.marks_on_open(&page.key);
        let wanted = if passing { Vec::new() } else { wanted };
        for want in wanted {
            if !self.hydrate.contains(&want) && !self.hydrating.contains(&want) {
                self.hydrate.push(want);
            }
        }
        let html = self.reader.page.as_ref().map(|p| self.bodies_needed(p)).unwrap_or_default();
        for id in html {
            if !self.reader.want_body.contains(&id) && !self.reader.asking_body.contains(&id) {
                self.reader.want_body.push(id);
            }
        }
        if !passing {
            self.want_invitations();
        }
    }

    /// The message a reply answers when the keys are on one that isn't the newest.
    fn cursor_parent(&self) -> Option<String> {
        let page = self.reader.page.as_ref()?;
        let at = self.reader.at.as_deref()?;
        (page.messages.last().map(|m| m.header.id.as_str()) != Some(at) && page.messages.iter().any(|m| m.header.id == at)).then(|| at.to_owned())
    }

    /// The message a conversation opens on when nothing else asks for one: its first new message,
    /// else its newest, its header just under the band with the end of the one before it above
    /// (`thread::FOCUS_AT`). None for one at its first message, which opens at its title, and for
    /// a conversation of one message. Ryan (2026-12-03, a six-message conversation that opened on
    /// its first): "it should bring me to the bottom, right here, rather than the top." It used
    /// to open on the engine's focus only with six or more messages before it, and on the first
    /// new one only after two read ones.
    fn opens_on(&self) -> Option<String> {
        let page = self.reader.page.as_ref().filter(|p| Some(&p.key) == self.open_key())?;
        let n = page.messages.len();
        let i = page.messages.iter().position(|m| self.was_unread(m)).unwrap_or(n.saturating_sub(1));
        (n > 1 && i > 0).then(|| page.messages[i].header.id.clone())
    }

    /// Where the open conversation's page goes the first frame it's on screen, when nothing it
    /// came from asked for a place: where the person left it this session, else its first new or
    /// newest message (`opens_on`), else its top (the reader keeps its offset from the last
    /// conversation). Its page is often here before it opens (read ahead under the cursor), when
    /// there's no reader to place: so the app asks this as the reader first draws it
    /// (App::place_reader), not only as the page lands. None while its page isn't here: it's placed
    /// as it lands (`land_reader`).
    pub fn opening(&self) -> Option<Opening> {
        let key = self.open_key()?;
        if let Some(y) = self.places.get(&key_str(key)) {
            return Some(Opening::At(*y));
        }
        self.reader.page.as_ref().filter(|p| p.key == *key)?;
        Some(self.opens_on().map_or(Opening::At(0.0), Opening::Message))
    }

    /// The first message new to the person after one they've read: where "New" sits.
    pub fn first_new(&self) -> Option<usize> {
        let page = self.reader.page.as_ref()?;
        let i = page.messages.iter().position(|m| self.was_unread(m))?;
        (i > 0).then_some(i)
    }

    /// The keys moved to message `id`: Quick Look, if it's up, follows to its first file here,
    /// else closes (as the Finder's panel follows the selection).
    fn quick_look_follows(&self, id: &str, fx: &mut Effects) {
        let Some(m) = self.reader.page.as_ref().and_then(|p| p.messages.iter().find(|m| m.header.id == id)) else { return };
        let first = m.header.attachments.iter().filter(|a| !a.inline).filter(|a| match self.files.state(id, &a.id) {
            Some(files::State::Ready { path, detected, .. }) => files::quick_look_ok(&a.name, &a.mime, detected.as_deref(), Some(path)),
            _ => false,
        }).min_by_key(|a| files::part_order(&a.id)).map(|a| a.id.clone());
        match first.and_then(|p| self.quick_look(id, &p)) {
            Some(Effect::QuickLook { files, at, part }) => fx.push(Effect::QuickLookFollow { files, at, part }),
            _ => fx.push(Effect::QuickLookClose),
        }
    }

    /// Moves the reader's message cursor to message `to` (its run unfolded), into view, with
    /// the keys.
    fn message_to(&mut self, to: Option<usize>, fx: &mut Effects) {
        let Some(page) = self.reader.page.as_ref() else { return };
        let Some(to) = to.filter(|&t| t < page.messages.len()) else { return };
        let n = page.messages.len();
        let (mut start, mut end) = (to, to);
        while start > 0 && !self.shows_in_full(page, start - 1) {
            start -= 1;
        }
        while end + 1 < n && !self.shows_in_full(page, end + 1) {
            end += 1;
        }
        if !self.shows_in_full(page, to) && end + 1 - start >= LONG_RUN && to > start && to + 2 <= end {
            let first = page.messages[start + 1].header.id.clone();
            if !self.runs.contains(&first) {
                self.runs.push(first);
            }
        }
        let id = page.messages[to].header.id.clone();
        self.reader.at = Some(id.clone());
        self.revs.reader += 1;
        fx.push(Effect::RevealMessage(id.clone()));
        self.quick_look_follows(&id, fx);
        if matches!(self.selection, Selection::Reading { .. }) {
            self.set_focus(Focus::Reader);
            fx.push(Effect::FocusMessage(id));
        }
    }

    /// Moves the reader's message cursor by `by` messages (from the message the engine reads
    /// first when it hasn't moved yet), unfolds a long run it lands in, brings it into view and
    /// gives the reader the keys.
    fn step_message(&mut self, by: i32, fx: &mut Effects) {
        let Some(page) = self.reader.page.as_ref().filter(|p| !p.messages.is_empty()) else { return };
        let n = page.messages.len();
        // From the message the keys act on (the message read first until N or P move it), one
        // step either way.
        let from = self.message_at().map(|m| m.header.id.clone()).and_then(|id| page.messages.iter().position(|m| m.header.id == id));
        let to = match from {
            Some(i) => (i as i32 + by).clamp(0, n as i32 - 1) as usize,
            None => if by < 0 { n - 1 } else { 0 },
        };
        // A message hidden in a long folded run shows its whole run.
        let mut start = to;
        while start > 0 && !self.shows_in_full(page, start - 1) {
            start -= 1;
        }
        let mut end = to;
        while end + 1 < n && !self.shows_in_full(page, end + 1) {
            end += 1;
        }
        let run_len = end + 1 - start;
        let hidden = !self.shows_in_full(page, to) && run_len >= LONG_RUN && to > start && to + 2 <= end;
        let id = page.messages[to].header.id.clone();
        if hidden {
            let first = page.messages[start + 1].header.id.clone();
            if !self.runs.contains(&first) {
                self.runs.push(first);
            }
        }
        self.reader.at = Some(id.clone());
        self.revs.reader += 1;
        fx.push(Effect::RevealMessage(id.clone()));
        self.quick_look_follows(&id, fx);
        if matches!(self.selection, Selection::Reading { .. }) {
            self.set_focus(Focus::Reader);
            // The keys, and VoiceOver, land on the message's heading (a folded one's row).
            fx.push(Effect::FocusMessage(id));
        }
    }

    /// The conversations to read ahead of the cursor: the next two in the direction it last
    /// moved, then one behind it.
    fn plan_ahead(&mut self) {
        // A diagnostic: nothing read ahead, to measure a conversation opened cold.
        if std::env::var_os("INBOX_READ_AHEAD_OFF").is_some() {
            return;
        }
        let n = std::env::var("INBOX_READ_AHEAD").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(HTML_AHEAD);
        let mut order = Vec::new();
        if self.open_key().is_none() && self.finder.is_none() {
            // While browsing the list (full-width layout), pre-warm the cursor row and the top
            // visible rows so clicking an inbox conversation opens in 0 ms with zero flicker.
            let page_n = n.max(16);
            if let Some(Item::Thread(k)) = self.cursor() {
                order.push(k);
            }
            let start = self.visible.start.max(self.list.lo());
            let end = if self.visible.end > start {
                self.visible.end.min(self.list.end())
            } else {
                (start + 16).min(self.list.end())
            };
            for i in start..end {
                if order.len() >= page_n {
                    break;
                }
                if let Some(Row::Thread(t) | Row::Member { row: t, .. }) = self.list.row(i)
                    && !order.contains(&t.key)
                {
                    order.push(t.key.clone());
                }
            }
            self.ahead.order = order;
        } else {
            let items = self.cursor_items();
            let Some(at) = self.reader.key.as_ref().and_then(|k| items.iter().position(|i| matches!(i, Item::Thread(t) if t == k))) else {
                self.ahead.order.clear();
                return;
            };
            let t = self.travel as i64;
            let n_i = n as i64;
            for step in (1..=n_i).map(|k| k * t).chain([-t]) {
                let j = at as i64 + step;
                if j >= 0
                    && let Some(Item::Thread(k)) = items.get(j as usize)
                {
                    order.push(k.clone());
                }
            }
            self.ahead.order = order;
        }
        // The next conversation's page may already be here (read when it was further ahead):
        // its text is downloaded now that it's next, where the network allows.
        if let Some(k) = self.ahead.order.first().cloned()
            && !self.is_demo(&k.account)
            && self.fetch_ahead(&k.account)
            && let Some(p) = self.ahead.page(&k)
        {
            let wants: Vec<(Key, String)> = opens_in_full(p).filter(|m| m.content == ContentState::NotLoaded && m.header.fetchable && !self.hydrate_failed.contains_key(&m.header.id)).map(|m| (k.clone(), m.header.id.clone())).collect();
            for want in wants {
                if !self.hydrate.contains(&want) && !self.hydrating.contains(&want) {
                    self.hydrate.push(want);
                }
            }
        }
    }

    pub(super) fn cache_drop_key(&mut self, key: &Key) {
        for page in self.split_cache.values_mut() {
            let before = page.rows.len();
            page.rows.retain(|r| !matches!(r, Row::Thread(s) | Row::Member { row: s, .. } if s.key == *key));
            let dropped = before - page.rows.len();
            if dropped > 0 {
                page.rows_total = page.rows_total.saturating_sub(dropped);
                page.count.total = page.count.total.saturating_sub(dropped);
            }
        }
    }

    /// HTML bodies of the conversations read ahead, nearest first, for the HTML worker to
    /// prepare after the open conversation's.
    pub fn html_ahead(&self) -> Vec<(String, Arc<Body>, bool)> {
        let base = std::env::var("INBOX_READ_AHEAD").ok().and_then(|v| v.parse().ok()).unwrap_or(HTML_AHEAD);
        // While browsing the list, prepare all top visible rows fetched by plan_ahead (16+) so
        // clicking any visible row opens with its HTML already prepared on Frame 1.
        let n = if self.open_key().is_none() && self.finder.is_none() { base.max(16) } else { base };
        let mut out = Vec::new();
        // When browsing the list (no conversation open), the cursor row's page & bodies live in
        // self.reader (excluded from self.ahead), so include them first in html_ahead so Enter on
        // the cursor row never cold-prepares HTML on demand.
        if self.open_key().is_none()
            && let Some(page) = self.reader.page.as_ref()
        {
            let ms: Vec<&ReaderMessage> = opens_in_full(page).collect();
            for m in ms.iter().rev().take(HTML_AHEAD_EACH) {
                if let Some(Some(b)) = self.reader.bodies.get(&m.header.id) {
                    let wants = self.wants_remote_images(&page.key, m, false);
                    out.push((m.header.id.clone(), b.clone(), wants));
                }
            }
        }
        for key in self.ahead.order.iter().take(n) {
            let Some(page) = self.ahead.page(key) else { continue };
            let ms: Vec<&ReaderMessage> = opens_in_full(page).collect();
            for m in ms.iter().rev().take(HTML_AHEAD_EACH) {
                if let Some(Some(b)) = self.ahead.bodies.get(&m.header.id) {
                    let wants = self.wants_remote_images(key, m, false);
                    out.push((m.header.id.clone(), b.clone(), wants));
                }
            }
        }
        out
    }

    /// The reader shows this conversation. `open`: the person opened it, which the engine
    /// treats as reading it now (fetching its text first, and marking it read where the account
    /// allows); otherwise it's a preview (Shelf's cursor), which only reads what's there.
    fn open_reader(&mut self, key: Key, open: bool) {
        // Opening a result reads it: the engine's word that it changed is this search's own.
        if let Some(f) = &mut self.finder {
            f.touched.insert(key.clone());
        }
        if self.reader.key.as_ref() != Some(&key) {
            // A Print All gathering this conversation ends with it: its progress goes too.
            if self.reader.printing.is_some()
                && let Notice::Shown { text, kind: NoticeKind::Info, .. } = &self.notice
                && text.starts_with("Getting every message to print")
            {
                self.set_notice(Notice::None);
            }
            // The page left keeps a while (going back shows it at once), with its bodies.
            let left = std::mem::take(&mut self.reader);
            // Stepped is true only when moving directly between two open conversations, never
            // when opening a conversation from the list after pressing Back.
            let stepped = left.key.is_some() && left.was_open;
            if let Some(page) = left.page.filter(|p| p.next.is_none()) {
                for (id, b) in left.bodies {
                    self.ahead.bodies.insert(id, b);
                }
                self.ahead.keep(page);
            }
            self.reader = Reader {
                key: Some(key.clone()),
                stepped,
                was_open: open || matches!(self.selection, Selection::Reading { .. }),
                held_open: self.stepping,
                ..Reader::default()
            };
            self.revs.reader += 1;
            // Reached through a search: it opens on the message that matches.
            if let Some(q) = self.finder.as_ref().map(|f| f.query.trim().to_owned()).filter(|q| !q.is_empty()) {
                self.reader.arrive = Some(Arrive::Matching(q));
            }
            // Read ahead: its page lands in this step; the bodies it shows in full come with it,
            // or it waits for the missing ones as a page read now does.
            if let Some(page) = self.ahead.page(&key).cloned() {
                self.reader.focus = page.focus.clone();
                let ids: Vec<String> = opens_in_full(&page).map(|m| m.header.id.clone()).collect();
                for id in ids {
                    if let Some(b) = self.ahead.bodies.get(&id) {
                        self.reader.bodies.insert(id, b.clone());
                    }
                }
                if self.bodies_needed(&page).is_empty() {
                    self.reader.from_ahead = Some(page);
                } else {
                    for id in self.bodies_needed(&page) {
                        self.reader.want_body.push(id);
                    }
                    self.reader.held = Some(page);
                }
            }
        }
        // The demo's Open marks it read in the engine; an account's is read once it shows.
        let mark = open && !self.stepping && self.summary(&key).is_some_and(|s| s.facts.unread) && self.marks_on_open(&key);
        if mark && let Some(s) = self.list.summary_mut(&key) {
            // Read at once; the engine's reply confirms it. A page read before that reply lands
            // would show it unread: open_reads keeps it read on those.
            s.facts.unread = false;
            self.open_reads.retain(|(k, _)| *k != key);
            self.open_reads.push((key.clone(), self.list.revision));
            self.list.version = self.list.version.wrapping_add(1);
            self.revs.list += 1;
        }
        // A search result opened is read in the results too, in place (appearance 63).
        let mut in_split = None;
        if mark && let Some(f) = &mut self.finder && let Some(h) = f.hits.iter_mut().find(|h| h.row.key == key) {
            h.row.facts.unread = false;
            h.row.facts.unread_count = 0;
            in_split = f.split.clone();
            self.revs.list += 1;
        }
        // A split's tab counts the unread that match it: one read is one less in this frame.
        if let Some(id) = in_split {
            self.split_count_moved(&id, -1);
        }
        if open {
            self.reader.was_open = true;
        }
        // Only issue a WAL ReaderWithBodies read when the page isn't already landed or in
        // from_ahead/held; writer-side open effects (pin, eager hydrate, demo mark-read) run
        // in parallel via want_open so the reader never waits on the writer worker.
        let have_page = self.reader.from_ahead.as_ref().is_some_and(|p| p.key == key)
            || self.reader.held.as_ref().is_some_and(|p| p.key == key)
            || self.reader.page.as_ref().is_some_and(|p| p.key == key);
        if !have_page {
            self.want_reader = Some((key.clone(), false, None));
        }
        if open {
            self.want_open = Some(key);
        }
        // Opened deliberately (Enter, a click) after the keys stepped onto it: read now.
        if open && !self.stepping {
            self.reader.held_open = false;
        }
        // A conversation previewed before it was opened has its page already: reading it now
        // is this open's.
        if open && self.reader.page.is_some() {
            self.read_on_open();
        }
    }

    // Changing the state.

    pub fn step(&mut self, event: Event, now: f64) -> Effects {
        self.last_now = now;
        let previewed = self.reader.key.clone();
        let was_open = self.open_key().is_some();
        let sheet = |o: &Overlay| matches!(o, Overlay::Settings | Overlay::AddAccount { .. } | Overlay::DeleteLabel { .. } | Overlay::Rule { .. } | Overlay::Shortcuts);
        let was_sheet = sheet(&self.overlay);
        let mut fx = self.step_inner(event, now);
        if let Some(page) = self.reader.from_ahead.take() {
            self.land_reader(page, true, &mut fx);
        }
        if self.reader.key != previewed {
            self.plan_ahead();
        }
        if let Some(due) = self.person_moved(now) {
            fx.push(Effect::WakeAt(due));
        }
        // A sheet that closed lets a waiting notice up.
        if was_sheet && !sheet(&self.overlay) {
            self.flush_waiting(true, now, &mut fx);
        }
        if let Some(key) = self.reader.key.clone()
            && let Some(s) = self.list.summary(&key).or_else(|| self.finder.as_ref().and_then(|f| f.hits.iter().map(|h| &h.row).find(|s| s.key == key)))
        {
            self.reader.summary = Some(s.clone());
        }
        // Another conversation in the reader (by a key, or a list landing): its messages wait a
        // moment for their text.
        if self.reader.key.is_some() && !self.reader.hold_started {
            self.reader.hold_started = true;
            let rest = if self.open_key().is_none() { PREVIEW_REST } else { 0.0 };
            let due = now + rest + READER_HOLD;
            self.reader.hold_until = Some(due);
            fx.push(Effect::WakeAt(due));
            let local = now + rest + READER_HOLD_LOCAL;
            self.reader.hold_local_until = Some(local);
            fx.push(Effect::WakeAt(local));
        }
        if self.open_key().is_some() && !was_open && !self.reader.stepped {
            let open_due = now + OPEN_HOLD;
            self.reader.hold_open_until = Some(open_due);
            fx.push(Effect::WakeAt(open_due));
            if self.reader.hold_local_until.is_none() {
                let local = now + READER_HOLD_LOCAL;
                self.reader.hold_local_until = Some(local);
                fx.push(Effect::WakeAt(local));
            }
        }
        if let Some(due) = self.reader.hold_open_until
            && now >= due
        {
            self.reader.hold_open_until = None;
            self.revs.reader += 1;
        }
        if let Some(due) = self.reader.hold_local_until
            && now >= due
        {
            self.reader.hold_local_until = None;
            self.revs.reader += 1;
        }
        if let Some(due) = self.reader.hold_until
            && now >= due
        {
            self.reader.hold_until = None;
            self.revs.reader += 1;
        }
        // A preview that just moved waits for the cursor to rest before it fetches.
        if self.reader.key != previewed && self.open_key().is_none() && self.reader.key.is_some() {
            let due = now + PREVIEW_REST;
            self.preview_rests_at = Some(due);
            fx.push(Effect::WakeAt(due));
        }
        if let Some(due) = self.preview_rests_at
            && (now >= due || self.open_key().is_some())
        {
            self.preview_rests_at = None;
            self.want_bodies();
        }
        fx
    }

    fn step_inner(&mut self, event: Event, now: f64) -> Effects {
        let event = match event {
            Event::Glance(act) => return self.glance_step(act, now),
            Event::Link(act) => return self.link_step(act, now),
            e => e,
        };
        let mut fx = Effects::new();
        self.splits_before(&event, &mut fx);
        // The person placed the cursor (a sheet opening or closing doesn't count).
        if matches!(event, Event::Move(_) | Event::Activate(_) | Event::OpenCursor | Event::TogglePick) {
            self.touched = true;
            self.placed_at = now;
            self.follow = false;
            // J or K while an undo's row is still on its way: from that row, once it's here.
            if let (Event::Move(delta), Some(Landing::On(item)), Selection::Cursor(at)) = (&event, &self.landing, &self.selection)
                && item == at
                && self.finder.is_none()
                && self.list.position(item).is_none()
            {
                self.land_step += delta;
                return fx;
            }
            // Placed by the person now: it waits for nothing an undo brings back.
            if matches!(self.landing, Some(Landing::On(_))) {
                self.landing = None;
            }
        }
        // The disk is full: a change to mail can't be saved, so it isn't shown as made and then
        // taken back; it's refused at once, saying why (3W5).
        if self.dir.disk_full
            && matches!(event, Event::Archive | Event::ArchiveItem(_) | Event::Delete | Event::ToggleStar | Event::ToggleStarOf(_) | Event::ToggleRead | Event::ToggleReadOf(_) | Event::Label { .. } | Event::MoveTo(_))
        {
            self.show_notice(NoticeKind::Failed, DISK_REFUSED.to_owned(), None, UndoRef::None, now, &mut fx);
            return fx;
        }
        // The release of a drag isn't also a click on its row (Rune presses on release inside).
        if self.dragged && matches!(event, Event::Activate(_) | Event::PickTo(_) | Event::TogglePickOf(_)) {
            self.dragged = false;
            return fx;
        }
        if matches!(event, Event::SetScope(_)) {
            self.row_drag = None;
        }
        // A new search (words, scope, a filter, a suggestion) isn't the one whose results were
        // being picked page by page: that picking, and an action waiting on it, end.
        if self.find_pick_all && matches!(event, Event::FindQuery(_) | Event::FindRecent(_) | Event::FindScope(_) | Event::FindToggle(_) | Event::FindPick(_) | Event::FindEntity(_) | Event::FindWith(_) | Event::FindClose) {
            self.find_pick_all = false;
            self.bulk_when_held = None;
        }
        // One conversation alone, the picks left as they are (a right-click on an unpicked row).
        if let Event::Alone(key, inner) = event {
            if !self.cursor_items().contains(&Item::Thread(key.clone())) && self.open_key() != Some(&key) {
                return self.target_gone(now);
            }
            return self.alone(key, *inner, now);
        }
        // A menu's choice is for the conversation it was opened on: the cursor on it, or nothing.
        if let Event::Bound(key, inner) = event {
            let item = Item::Thread(key);
            if self.cursor().as_ref() != Some(&item) {
                if !self.list_shown() || !self.cursor_items().contains(&item) {
                    return self.target_gone(now);
                }
                self.set_selection(Selection::Cursor(item));
            }
            return self.step_inner(*inner, now);
        }
        // With conversations picked, an action acts on all of them (pick.rs). Not while the
        // attachment browser covers the list: its Escape leaves it, it doesn't clear them.
        if self.picking() && self.overlay == Overlay::None && !self.browsing() {
            let bulk = match &event {
                Event::ToggleStar => Some(self.bulk_toggle(true)),
                Event::ToggleRead => Some(self.bulk_toggle(false)),
                // Out of Trash, all of them: on Gmail the engine's Not spam takes off both, a
                // folder account's move to its inbox.
                Event::Unarchive => match self.cursor() {
                    Some(Item::Thread(k)) if self.in_trash(&k) => Some(match self.inbox_box(&k.account) {
                        Some(inbox) if self.dir.folders(&k.account) => pick::Bulk::Move(inbox),
                        _ => pick::Bulk::Spam(false),
                    }),
                    _ => None,
                },
                e => Self::bulk_of(e),
            };
            if let Some(b) = bulk {
                self.bulk(b, now, &mut fx);
                return fx;
            }
            // In the list Back lets them go; reading a conversation, it goes to the list and keeps them.
            if matches!(event, Event::Back) && !matches!(self.selection, Selection::Reading { .. }) {
                self.let_picks_go();
                return fx;
            }
        }
        match &event {
            Event::TogglePick => {
                if let Some(Item::Thread(k)) = self.cursor() {
                    // X acts on the cursor's row, so the keys are driving it from here: the next J
                    // or K moves on from that row. Hidden (after Esc, or never shown), the first J
                    // would only show it there, and the X after it would let the same row go.
                    if !self.keys_driving {
                        self.keys_driving = true;
                        self.revs.list += 1;
                    }
                    self.toggle_pick(k);
                }
                return fx;
            }
            Event::TogglePickOf(k) => {
                // A click (or Cmd-click) picks or lets go: the pointer acted, so the cursor's fill
                // goes as it does when the pointer moves (hover); J shows it again where it is.
                if self.keys_driving {
                    self.keys_driving = false;
                    self.revs.list += 1;
                }
                self.toggle_pick(k.clone());
                return fx;
            }
            Event::ExtendPick(d) => {
                self.extend_pick(*d, &mut fx);
                return fx;
            }
            Event::PickTo(k) => {
                self.pick_to(k.clone(), &mut fx);
                return fx;
            }
            // Cmd-A: every conversation in the mailbox (not only the rows held); in search's
            // results, the results.
            // Scheduled holds messages on their way, not conversations: nothing to pick.
            Event::PickAll | Event::PickEverything if self.in_scheduled() && self.finder.is_none() => return fx,
            Event::PickAll => {
                // In search's results, every result, as Cmd-A in a mailbox picks all of it, not
                // the 60 loaded (5R3); an empty search's place holds no results to pick.
                if self.finder.as_ref().is_some_and(|f| !f.query.trim().is_empty()) {
                    return self.step_inner(Event::PickEverything, now);
                } else if self.finder.is_some() {
                    self.pick_all_loaded();
                } else {
                    self.pick_everything();
                }
                if std::env::var_os("INBOX_METRICS").is_some() {
                    eprintln!("inbox: pick all: picking {} all {} count {} of {} (rows {}..{} held, selection {:?})", self.picking(), self.pick_all, self.picked_count(), self.list.count.total, self.list.lo(), self.list.end(), self.selection);
                }
                return fx;
            }
            Event::PickEverything => {
                // In search's results: every result, page by page (they go one at a time).
                if self.finder.as_ref().is_some_and(|f| !f.query.trim().is_empty()) {
                    self.find_pick_all = true;
                    self.picked = self.thread_keys();
                    self.picks_changed();
                    fx.extend(self.step_inner(Event::FindMore, now));
                    if self.finder.as_ref().is_some_and(|f| f.next.is_none()) {
                        self.find_pick_all = false;
                    }
                    return fx;
                }
                self.pick_everything();
                return fx;
            }
            Event::ClearPicks => {
                self.let_picks_go();
                return fx;
            }
            _ => {}
        }
        // A read-only Google account offers its changes, and the first try asks to allow them;
        // nothing changes on screen meanwhile.
        let target = match &event {
            Event::Archive | Event::Delete | Event::Spam(_) | Event::ToggleStar | Event::ToggleRead | Event::Label { .. } | Event::MoveTo(_) => match self.cursor() {
                Some(Item::Thread(k)) => Some(k),
                _ => None,
            },
            Event::ArchiveItem(Item::Thread(k)) | Event::ToggleStarOf(k) | Event::ToggleReadOf(k) => Some(k.clone()),
            _ => None,
        };
        if let Some(key) = target.clone()
            && self.rights(&key).upgrade
        {
            self.show_notice(NoticeKind::Failed, crate::words::READ_ONLY.to_owned(), None, UndoRef::Allow(key.account), now, &mut fx);
            return fx;
        }
        // Any other read-only account (IMAP and Microsoft until the engine's writes): the change
        // isn't made and that's said, once and plainly, never a key that does nothing (round 17).
        if let Some(key) = target {
            let r = self.rights(&key);
            // In Trash or Spam: why, where its account could elsewhere.
            let there = self.dir.rights(&key.account);
            let words = if self.in_trash(&key) { crate::words::IN_TRASH } else { crate::words::IN_SPAM };
            let held = match &event {
                Event::Archive | Event::ArchiveItem(_) => there.archive && !r.archive,
                Event::Delete => there.trash && !r.trash,
                _ => false,
            };
            if held {
                self.show_notice_for(NoticeKind::Info, words.to_owned(), None, UndoRef::None, 4.0, now, &mut fx);
                return fx;
            }
            let refused = match &event {
                Event::Archive | Event::ArchiveItem(_) => !r.archive,
                Event::Delete => !r.trash,
                Event::ToggleStar | Event::ToggleStarOf(_) => !r.star,
                Event::ToggleRead | Event::ToggleReadOf(_) => !r.read,
                Event::Label { .. } => !r.label,
                Event::MoveTo(_) => !r.move_to && !r.label,
                Event::Spam(_) => r.read_only(),
                _ => false,
            };
            if refused {
                // With Allow changes (the step that lets Inbox change its mail on the server). An
                // account that changes mail but has no Archive folder says that instead; its step
                // asks for the folder.
                let undo = if self.dir.account(&key.account).is_some_and(|a| a.info.kind != "synthetic") { UndoRef::Allow(key.account.clone()) } else { UndoRef::None };
                let writes = r.archive || r.trash || r.star || r.read;
                let words = match &event {
                    // Changing flags only: the server can't move mail (no MOVE); nothing to choose.
                    Event::Archive | Event::ArchiveItem(_) | Event::Delete | Event::MoveTo(_) if writes && !r.move_to => crate::words::NO_MOVE_SERVER,
                    Event::Archive | Event::ArchiveItem(_) if writes => crate::words::NO_ARCHIVE_FOLDER,
                    Event::Delete if writes => crate::words::NO_TRASH_FOLDER,
                    _ => crate::words::READ_ONLY,
                };
                let undo = if words == crate::words::NO_MOVE_SERVER { UndoRef::None } else { undo };
                self.show_notice(NoticeKind::Failed, words.to_owned(), None, undo, now, &mut fx);
                return fx;
            }
        }
        match event {
            Event::Move(delta) => {
                self.stepped_at = now;
                let shown = self.cursor_shown();
                if !self.keys_driving {
                    self.keys_driving = true;
                    self.revs.list += 1;
                    // The cursor wasn't shown (list.rs state_of): the first J or K shows it where
                    // it is in the list, rather than one row past a row never seen filled. One the
                    // pointer showed is seen: J goes on from the row under it.
                    if !shown && self.list_shown() && matches!(self.selection, Selection::Cursor(_)) && delta.abs() == 1 && self.gap.is_none() {
                        return fx;
                    }
                }
                self.move_cursor(delta, &mut fx);
            }
            Event::Hover(item, at) => self.hover(item, at, now),
            Event::Unhover => {
                if self.pointed {
                    self.pointed = false;
                    self.revs.list += 1;
                }
                self.hover_at = None;
            }
            Event::Activate(item) => self.activate(item, Focus::List, &mut fx),
            Event::ActivateBeside(key) => {
                self.beside = true;
                self.activate(Item::Thread(key), Focus::List, &mut fx);
            }
            // Scheduled: Return opens the cursor's message, the keys in it (Edit, Send now, Cancel).
            Event::OpenCursor if self.in_scheduled() && self.finder.is_none() => {
                if !self.scheduled().is_empty() {
                    self.sched_open = true;
                    self.revs.list += 1;
                    fx.push(Effect::Focus(FocusTarget::Reader));
                }
            }
            Event::OpenScheduled(n) => {
                if self.in_scheduled() && n < self.scheduled().len() {
                    self.sched_at = n;
                    self.sched_id = self.scheduled().get(n).map(|s| s.id);
                    self.sched_open = true;
                    self.revs.list += 1;
                    fx.push(Effect::Focus(FocusTarget::Reader));
                }
            }
            Event::OpenCursor if self.in_drafts() && self.finder.is_none() && self.list_shown() => {
                let at = self.draft_at();
                fx.extend(self.step_inner(Event::OpenDraftRow(at), now));
            }
            Event::Delete if self.in_drafts() && self.finder.is_none() && self.list_shown() => {
                let at = self.draft_at();
                fx.extend(self.step_inner(Event::DeleteDraftRow(at), now));
            }
            Event::OpenCursor => {
                // Enter opens the row drawn as current, never another: in search's results, only
                // a result (6W1).
                let shown = self.finder.as_ref().is_some_and(|f| !f.query.trim().is_empty());
                if let Some(item) = self.cursor()
                    && (!shown || self.cursor_items().contains(&item))
                {
                    self.activate(item, Focus::Reader, &mut fx);
                }
            }
            Event::Back => self.back(&mut fx),
            Event::Archive => self.archive(now, &mut fx),
            Event::ArchiveItem(item) => {
                if self.cursor().as_ref() == Some(&item) {
                    self.archive(now, &mut fx);
                } else {
                    match item {
                        Item::Thread(key) => self.remove_thread(key, Edit::Archive, now, &mut fx),
                        Item::Stack(id) => self.archive_stack(id, now, &mut fx),
                        Item::More(_) => {}
                    }
                }
            }
            Event::Delete => {
                if let Some(Item::Thread(key)) = self.cursor() {
                    self.remove_thread(key, Edit::Trash, now, &mut fx);
                }
            }
            Event::ToggleStar => {
                if let Some(Item::Thread(key)) = self.cursor() {
                    self.toggle_star(key, now, &mut fx);
                }
            }
            Event::ToggleRead => self.toggle_read(now, &mut fx),
            Event::Undo => self.undo(now, &mut fx),
            Event::Redo => self.redo(now, &mut fx),
            Event::SeenTop => self.seen_top(),
            Event::DismissNotice => self.dismiss_notice(now, &mut fx),
            Event::NoticeHover(on) => fx.extend(self.hold_notice(Some(on), None, now)),
            Event::NoticeFocus(on) => fx.extend(self.hold_notice(None, Some(on), now)),
            Event::Tick => {
                self.note_waiting(now);
                // The held Tab stopped: its tab's list is read now.
                if self.tab_due && now >= self.tab_hold {
                    self.tab_due = false;
                    self.start_load(LoadKind::Replace);
                }
                // The drawer waited long enough for the place picked in it: it goes now.
                if self.drawer_until.is_some_and(|t| now >= t || !self.arriving()) {
                    self.drawer_closes(&mut fx);
                }
                // A bundle's other parts, looked at again (7W8).
                if self.parts_due.is_some_and(|t| now >= t) {
                    self.parts_due = None;
                    self.want_receipts = !self.mail_ops.is_empty();
                }
                // A print waiting is looked at once a second, not only as answers come: its
                // limits run out with nothing arriving, and a refresh that found messages still
                // downloading reads again.
                if self.reader.printing.is_some() && now - self.reader.print_tick >= 1.0 {
                    self.reader.print_tick = now;
                    if !self.reader.refreshing && self.reader.refresh_before.is_none() {
                        self.reader.refresh_before = self.reader.refresh_again.take();
                    }
                    self.print_when_ready(now, &mut fx);
                    if self.reader.printing.is_some() {
                        fx.push(Effect::WakeAt(now + 1.0));
                    }
                }
                // Where a held key stopped: read now, as an open would have.
                if self.reader.held_open
                    && now - self.stepped_at.max(self.key_at) >= LAND_SECS
                    && let Some(k) = self.reader.key.clone()
                    && matches!(&self.selection, Selection::Reading { thread, .. } if *thread == k)
                {
                    self.reader.held_open = false;
                    self.open_reader(k, true);
                }
                // Its time stands still under the pointer or the keys (`hold_notice`).
                if let Notice::Shown { due, .. } = self.notice
                    && now >= due
                    && self.notice_paused.is_none()
                {
                    self.notice_gone();
                }
                // Holds that ended aren't Z's any more (Edit › Undo and "n more" count true).
                self.history.retain(|u| u.until.is_none_or(|t| now < t));
                self.flush_waiting(false, now, &mut fx);
            }
            Event::SetPreset(id) => {
                if self.settings.preset != id {
                    let carried = match &self.selection {
                        Selection::Cursor(Item::Thread(k)) => Some((k.clone(), None)),
                        Selection::Reading { thread, focus } => Some((thread.clone(), Some(*focus))),
                        _ => None,
                    };
                    self.split_cache.clear();
                    self.warm_split_asking = None;
                    self.settings.preset = id;
                    self.view = self.settings.view();
                    let mut route = Route { scope: self.route.scope.clone(), all: id == PresetId::Column, ..Route::default() };
                    if let Some((k, _)) = &carried
                        && let Some(s) = self.summary(k)
                    {
                        reveal_in_route(&mut route, s, &self.view);
                    }
                    self.route = route;
                    self.revs.settings += 1;
                    fx.push(Effect::Save);
                    self.navigate();
                    if let Some((k, focus)) = carried {
                        self.landing = Some(Landing::Carry(k, focus));
                    }
                }
            }
            Event::SetDensity(d) => {
                self.settings.set_density(d);
                self.view_changed(&mut fx);
            }
            Event::SetReader(r) => {
                self.settings.set_reader(r);
                self.view_changed(&mut fx);
            }
            Event::SetNavigator(on) if self.plain() => {
                self.nav_hidden = !on;
                self.revs.settings += 1;
                fx.push(Effect::SavePanes);
            }
            Event::SetNavigator(on) => {
                self.settings.set_navigator(on);
                self.view_changed(&mut fx);
            }
            Event::SetAppearance(a) => {
                self.settings.appearance = a;
                self.look_changed(&mut fx);
            }
            Event::SetTheme(t) => {
                let accent = crate::themes::accent_of(&t);
                self.settings.set_theme(t, accent);
                self.look_changed(&mut fx);
            }
            Event::ThemesFolder => fx.push(Effect::ThemesFolder),
            Event::NewTheme => fx.push(Effect::NewTheme),
            Event::SetAccent(a) => {
                self.settings.accent = a;
                self.look_changed(&mut fx);
            }
            Event::SetTextSize(t) => {
                self.settings.text_size = t;
                self.look_changed(&mut fx);
            }
            Event::SetSpellcheck(on) => {
                self.settings.spellcheck = on;
                self.look_changed(&mut fx);
            }
            Event::SetOpenMotion(motion) => {
                self.settings.open_motion = motion;
                self.look_changed(&mut fx);
            }
            Event::SetReaderStyle(style) => {
                self.settings.reader = style;
                self.revs.reader += 1;
                self.want_bodies();
                self.look_changed(&mut fx);
            }
            Event::SetContactPictures(on) => {
                self.settings.contact_pictures = on;
                if on {
                    faces::ask_contacts();
                }
                self.revs.reader += 1;
                self.look_changed(&mut fx);
            }
            Event::SetGravatar(on) => {
                self.settings.gravatar = on;
                self.revs.reader += 1;
                self.look_changed(&mut fx);
            }
            Event::TurnOriginal(id) => {
                toggle(&mut self.turn_originals, id.clone());
                self.revs.reader += 1;
                self.want_bodies();
                fx.push(Effect::FocusMessage(id));
            }
            Event::TurnMore(id) => {
                if !self.turn_more.contains(&id) {
                    self.turn_more.push(id);
                    self.revs.reader += 1;
                }
            }
            Event::SetMorningBrief(on) => {
                self.settings.morning_brief = on;
                self.revs.list += 1;
                self.look_changed(&mut fx);
            }
            Event::SetAutoImages(on) => {
                self.settings.auto_images = on;
                self.unsub_asks.push(Req::SetAutoImages(on));
                self.revs.reader += 1;
                self.look_changed(&mut fx);
            }
            Event::SetSignature(address, sig) => {
                self.settings.set_signature(&address, sig);
                self.look_changed(&mut fx);
            }
            Event::TrustSender(address, on) => {
                let a = address.trim().to_lowercase();
                if on && !a.is_empty() {
                    self.settings.trusted_senders.insert(a);
                } else {
                    self.settings.trusted_senders.remove(&a);
                }
                self.look_changed(&mut fx);
            }
            Event::ResetAppearance => {
                self.settings.reset_appearance();
                self.view_changed(&mut fx);
            }
            Event::ResetPreset => {
                self.settings.reset_preset();
                self.view_changed(&mut fx);
            }
            Event::SetTab(tab) => {
                let scope = if self.splits_here() { self.route.scope.clone() } else { self.home.clone() };
                // A split opens at its top, its cursor on its first row (Ryan, 2026-12-03: "when I
                // go to a new tab, it should scroll all the way up and show me the top"). Each split
                // used to come back to the row and scroll it was left at (tab_places, turn's
                // SCROLLS). The scroll is the app's (shell/turn.rs tend, App::send).
                let target = Route { scope, stack: None, tab: Some(tab), all: self.plain(), more: false, ..self.route.clone() };
                if target != self.route {
                    self.landing = Some(Landing::First);
                    self.set_route(target, &mut fx);
                }
                fx.push(Effect::RevealTab(format!("split-{tab}")));
            }
            Event::TogglePin(id) => self.toggle_pin(id, &mut fx),
            Event::StepTab(delta) => self.step_tab(delta, now, &mut fx),
            Event::HoldTabs => self.tab_hold = now + TAB_HOLD,
            Event::SetAll(all) => {
                let all = all || self.plain();
                self.set_route(Route { all, stack: None, ..self.route.clone() }, &mut fx);
            }
            Event::ToggleLabel(id) => {
                if self.labels.open.contains(&id) {
                    self.labels.open.retain(|x| *x != id);
                } else {
                    self.labels.open.push(id);
                }
                fx.push(Effect::SavePanes);
            }
            // Taken at the top of step_inner.
            Event::Alone(..) | Event::Bound(..) => {}
            Event::DismissRepair => fx.push(Effect::DismissRepair),
            Event::DownloadAnyway(on) => fx.push(Effect::DownloadAnyway(on)),
            Event::LabelNewHere => {
                let here: Vec<String> = self.commands().into_iter().filter_map(|c| match c.event {
                    Event::LabelNew(a) => Some(a),
                    _ => None,
                }).collect();
                match here.as_slice() {
                    [one] => fx.extend(self.step_inner(Event::LabelNew(one.clone()), now)),
                    [] => {}
                    _ => fx.extend(self.step_inner(Event::CommandsWith("New label in ".into()), now)),
                }
            }
            Event::LabelNew(account) => {
                fx.extend(self.step_inner(Event::CommandsWith(NEW_LABEL_VERB.into()), now));
                self.label_for = Some((account, None));
            }
            Event::LabelRenameAsk { account, label, name } => {
                fx.extend(self.step_inner(Event::CommandsWith(format!("Rename “{name}” to ")), now));
                self.label_for = Some((account, Some((label, name))));
            }
            Event::LabelDeleteAsk { account, label, name } => {
                let stale = self.label_settling(&label);
                self.set_overlay(Overlay::DeleteLabel { account: account.clone(), label: label.clone(), name, impact: None, stale });
                fx.push(Effect::Label(LabelAct::Impact { account, label }));
            }
            Event::LabelCreate { account, name } => fx.push(Effect::Label(LabelAct::Create { account, name })),
            Event::LabelRename { account, label, name, from } => fx.push(Effect::Label(LabelAct::Rename { account, label, name, from })),
            Event::LabelDeleteConfirm => {
                if let Overlay::DeleteLabel { account, label, name, .. } = self.overlay.clone() {
                    self.set_overlay(Overlay::None);
                    // Out of the label before it goes (its list would be of nothing).
                    if matches!(&self.route.scope, MailScope::Mailbox(id) if id.as_str() == label) {
                        let inbox = self.dir.inbox_of(&account).map(|b| MailScope::Mailbox(m::MailboxId::new(b.id.clone())));
                        if let Some(scope) = inbox {
                            fx.extend(self.step_inner(Event::SetScope(scope), now));
                        }
                    }
                    fx.push(Effect::Label(LabelAct::Delete { account, label, name }));
                }
            }
            Event::LabelImpactIs { label, impact } => {
                if let Overlay::DeleteLabel { label: l, impact: i, .. } = &mut self.overlay
                    && *l == label
                {
                    *i = Some(impact);
                    self.revs.overlay += 1;
                }
            }
            Event::LabelDone { text, undo, undone, made } => {
                self.want_dir = true;
                let undo = match undo {
                    Some(u) => {
                        self.label_undone.push((u, undone, made));
                        // As many as the history can hold (older ones can't be undone anyway).
                        if self.label_undone.len() > UNDO_DEPTH {
                            self.label_undone.remove(0);
                        }
                        UndoRef::Label(u)
                    }
                    None => UndoRef::None,
                };
                self.show_notice(NoticeKind::Archived, text, None, undo, now, &mut fx);
            }
            Event::LabelFailed(text) => {
                self.want_dir = true;
                self.show_notice(NoticeKind::Failed, text, None, UndoRef::None, now, &mut fx);
            }
            Event::GoToDate { before_ms, label } => {
                let total = self.list.total();
                if total > 0 && self.finder.is_none() {
                    self.probe = Some(Probe { before_ms, label, lo: 0, hi: total, busy: false, parked: None });
                }
            }
            Event::DragRows { key, at, over } => {
                // A drag left over from a row that went mid-drag (no Up came) is forgotten.
                if self.row_drag.as_ref().is_some_and(|d| d.from != key) {
                    self.row_drag = None;
                }
                self.dragged = true;
                if self.row_drag.is_none() {
                    let picks = self.picking() && self.is_picked(&key);
                    self.row_drag = Some(RowDrag {
                        from: key.clone(),
                        one: (!picks).then(|| key.clone()),
                        count: if picks { self.picked_count() } else { 1 },
                        subject: self.summary(&key).map(|s| s.facts.subject.clone()).unwrap_or_default(),
                        at,
                        over: None,
                    });
                }
                if let Some(d) = &mut self.row_drag {
                    d.at = at;
                    d.over = over;
                }
                self.revs.list += 1;
            }
            // A press on a row: what the last drag left is gone, and this one isn't a drag yet.
            Event::RowPress => {
                self.row_drag = None;
                self.dragged = false;
            }
            Event::DropRows { cancelled } => {
                if let Some(d) = self.row_drag.take() {
                    self.revs.list += 1;
                    if !cancelled && let Some(e) = d.over.and_then(|n| self.drop_event(&d, n)) {
                        // The same as Move, Archive or Delete by the keys: the same notice, the
                        // same Undo. One row acts alone; picks act together.
                        let e = match d.one { Some(k) => Event::Alone(k, Box::new(e)), None => e };
                        fx.extend(self.step_inner(e, now));
                    }
                }
            }
            // The split on screen, not the rest of the inbox: its rows, once they're all held.
            Event::MarkSplitRead => {
                self.pick_everything();
                self.bulk_when_held = Some((pick::Bulk::Read(true), true));
                self.bulk_if_held(now, &mut fx);
            }
            Event::MarkAllRead(scope) => {
                self.mark_all_read(scope, now, &mut fx);
            }
            Event::ToggleAllLabels => {
                self.labels.all = !self.labels.all;
                fx.push(Effect::SavePanes);
            }
            Event::SetScope(scope) => {
                // A label gone to is one in use: it keeps its place in the folded sidebar.
                if let MailScope::Mailbox(id) = &scope
                    && self.dir.boxes.iter().any(|b| b.id == id.as_str() && dir::Role::of(&b.role) == dir::Role::Other)
                {
                    let id = id.as_str().to_owned();
                    self.labels.visits.retain(|v| *v != id);
                    self.labels.visits.insert(0, id);
                    self.labels.visits.truncate(16);
                    fx.push(Effect::SavePanes);
                }
                // Scheduled with nothing in it (its sidebar row a moment late): the inbox.
                let scope = if matches!(&scope, MailScope::Mailbox(id) if id.as_str() == SCHEDULED_PLACE) && self.scheduled().is_empty() { MailScope::Inboxes } else { scope };
                let all = self.plain();
                self.set_route(Route { scope, stack: None, tab: None, all, more: false, ..self.route.clone() }, &mut fx);
            }
            Event::ToggleCommands => match self.overlay {
                Overlay::Commands { .. } => self.set_overlay(Overlay::None),
                _ => {
                    self.command_verb.clear();
                    self.set_overlay(Overlay::Commands { query: String::new(), active: 0 });
                    fx.push(Effect::ClearQuery);
                    fx.push(Effect::Focus(FocusTarget::Commands));
                }
            },
            Event::SetBundles(on) => {
                if self.bundles != on {
                    self.split_cache.clear();
                    self.warm_split_asking = None;
                    // The cursor (and the conversation previewed beside it) stays on the same
                    // conversation through the change: the new list lands on it (it was emptied).
                    let keep = self.selection.clone();
                    let mut item = match &keep {
                        Selection::Cursor(item) => Some(item.clone()),
                        Selection::Reading { thread, .. } => Some(Item::Thread(thread.clone())),
                        Selection::Empty => None,
                    };
                    let mut keep = keep;
                    if on {
                        self.bundle_return = item.clone().filter(|i| matches!(i, Item::Thread(_)));
                    } else if let Some(back) = self.bundle_return.take()
                        && !matches!(&item, Some(Item::Thread(_)))
                    {
                        // Back to the conversation it was on before bundles hid it in one (the
                        // cursor is on the bundle, or nowhere); a conversation the person went to
                        // since, or one still open beside the list, stays (compose's finding:
                        // off, on, off emptied the reader).
                        keep = match &keep {
                            Selection::Reading { focus, .. } => match &back {
                                Item::Thread(k) => Selection::Reading { thread: k.clone(), focus: *focus },
                                _ => Selection::Cursor(back.clone()),
                            },
                            _ => Selection::Cursor(back.clone()),
                        };
                        item = Some(back);
                    }
                    self.set_bundles(on);
                    self.navigate();
                    match item {
                        Some(item) => {
                            self.landing = Some(Landing::On(item.clone()));
                            fx.push(Effect::Reveal(item_key(&item)));
                            self.set_selection(keep);
                        }
                        None => self.set_selection(Selection::Empty),
                    }
                    fx.push(Effect::SavePanes);
                }
            }
            Event::FindOpen => {
                self.browse_leave();
                if self.finder.is_none() {
                    self.finder = Some(Finder::new(String::new(), self.selection.clone()));
                    self.keys_to_list();
                    fx.push(Effect::SetFind(String::new()));
                    // Picks belong to the list they were made in (4W1).
                    self.clear_picks();
                }
                if let Some(f) = &mut self.finder {
                    f.in_field = true;
                }
                // From a conversation opened from the results: back over them, where the field is.
                if let Selection::Reading { thread, .. } = self.selection.clone() {
                    self.set_selection(Selection::Cursor(Item::Thread(thread)));
                    fx.push(Effect::SelectFind);
                }
                self.set_overlay(Overlay::None);
                self.revs.list += 1;
                fx.push(Effect::Focus(FocusTarget::Find));
            }
            Event::FindQuery(text) => {
                if let Some(f) = &mut self.finder {
                    f.in_field = true;
                    // Another search, another list: its picks go (4W1).
                    if f.query.trim() != text.trim() {
                        self.clear_picks();
                    }
                }
                self.find(text, &mut fx);
            }
            Event::FindRecent(text) => {
                fx.push(Effect::SetFind(text.clone()));
                self.find(text, &mut fx);
                fx.push(Effect::Focus(FocusTarget::Find));
            }
            Event::FindScope(everywhere) => {
                if let Some(f) = &mut self.finder
                    && f.everywhere != everywhere
                {
                    f.everywhere = everywhere;
                    self.ask_find(None);
                    self.revs.list += 1;
                }
            }
            Event::FindMore => {
                if let Some(f) = &mut self.finder
                    && !f.paging
                    && let Some(next) = f.next.clone()
                {
                    f.paging = true;
                    self.ask_find(Some(next));
                }
            }
            Event::FindRefresh => self.ask_find(None),
            Event::FindToResults => {
                let found = self.cursor_items();
                if let Some(f) = &mut self.finder
                    && !found.is_empty()
                {
                    f.in_field = false;
                    if !self.cursor().is_some_and(|c| found.contains(&c)) {
                        // A reply being written on a conversation that isn't among the results is
                        // put away as opening another row puts it away: saved, and said.
                        if matches!(&self.reply, Reply::Open { thread } if !found.contains(&Item::Thread(thread.clone()))) {
                            fx.push(Effect::Compose(ComposeAct::Close));
                        }
                        self.set_selection(Selection::Cursor(found[0].clone()));
                    }
                    self.revs.list += 1;
                    fx.push(Effect::Focus(FocusTarget::List));
                }
            }
            Event::FindToField => {
                if let Some(f) = &mut self.finder {
                    f.in_field = true;
                    self.revs.list += 1;
                    fx.push(Effect::Focus(FocusTarget::Find));
                }
            }
            Event::FindToggle(filter) => {
                if let Some(f) = &self.finder {
                    let text = find::toggle(&f.query, &filter);
                    fx.push(Effect::SetFind(text.clone()));
                    self.find(text, &mut fx);
                    fx.push(Effect::Focus(FocusTarget::Find));
                }
            }
            Event::FindSuggest(by) => {
                let n = self.find_suggestions().map_or(0, |(_, c)| c.len());
                if let Some(f) = &mut self.finder
                    && n > 0
                {
                    f.pick = (f.pick as i32 + by).rem_euclid(n as i32) as usize;
                    self.revs.list += 1;
                }
            }
            Event::FindPick(i) => {
                if let (Some((range, choices)), Some(f)) = (self.find_suggestions(), &self.finder)
                    && let Some((_, insert)) = choices.get(i)
                {
                    let text = find::replace(&f.query, range, insert);
                    fx.push(Effect::SetFind(text.clone()));
                    self.find(text, &mut fx);
                    fx.push(Effect::Focus(FocusTarget::Find));
                }
            }
            Event::FindEntityStep(by) => {
                let n = self.find_entities().len();
                if n == 0 {
                    // Nothing to step onto: down from the field goes to the results.
                    if by > 0 {
                        fx.extend(self.step_inner(Event::FindToResults, now));
                    }
                } else {
                    let was = self.finder.as_ref().and_then(|f| f.entity_pick);
                    let next = was.map_or(-1, |i| i as i32) + by;
                    let pick = if next < 0 || next >= n as i32 { None } else { Some(next as usize) };
                    if pick != was {
                        if let Some(f) = &mut self.finder {
                            f.entity_pick = pick;
                        }
                        self.revs.list += 1;
                    }
                    // Off the last one: the keys go on to the results.
                    if next >= n as i32 {
                        fx.extend(self.step_inner(Event::FindToResults, now));
                    }
                }
            }
            Event::FindEntity(i) => {
                if let Some(f) = &self.finder
                    && let Some(entity) = self.find_entities().get(i)
                {
                    let text = find::scope_to(&f.query, &entity.address);
                    fx.push(Effect::SetFind(text.clone()));
                    self.find(text, &mut fx);
                    fx.push(Effect::Focus(FocusTarget::Find));
                    if let Some(f) = &mut self.finder {
                        f.entity_pick = None;
                    }
                }
            }
            Event::FindClose => self.close_finder(&mut fx),
            // Escape closes the innermost thing: the suggestions, keeping the words (3W1).
            Event::FindHush => {
                if let Some(f) = &mut self.finder {
                    f.hushed = Some(f.query.clone());
                    self.revs.list += 1;
                }
            }
            // ⇧U and ⇧S: the filter in search's words on the place in view, the keys on the results
            // as they land; again with nothing else typed, back to the list.
            Event::Filter(filter) => match &self.finder {
                Some(f) if f.query.trim().eq_ignore_ascii_case(filter) => self.close_finder(&mut fx),
                Some(f) => {
                    let text = find::toggle(&f.query, filter);
                    fx.push(Effect::SetFind(text.clone()));
                    self.find(text, &mut fx);
                }
                None => {
                    fx.extend(self.step_inner(Event::FindOpen, now));
                    let text = format!("{filter} ");
                    fx.push(Effect::SetFind(text.clone()));
                    self.find(text, &mut fx);
                    if let Some(f) = &mut self.finder {
                        f.in_field = false;
                    }
                    fx.push(Effect::Focus(FocusTarget::List));
                }
            },
            Event::FindWith(text) => {
                self.browse_leave();
                // One search: the command menu's words go to search's place, everywhere.
                if self.finder.is_none() {
                    self.finder = Some(Finder::new(String::new(), self.selection.clone()));
                    self.keys_to_list();
                }
                if let Some(f) = &mut self.finder {
                    f.everywhere = true;
                    f.in_field = true;
                }
                // The results show, not the conversation read till now (the cursor goes to them).
                if matches!(self.selection, Selection::Reading { .. }) {
                    self.set_selection(Selection::Empty);
                }
                self.clear_picks();
                self.set_overlay(Overlay::None);
                let text = format!("{} ", text.trim());
                fx.push(Effect::SetFind(text.clone()));
                self.find(text, &mut fx);
                fx.push(Effect::Focus(FocusTarget::Find));
            }
            Event::OpenDraftRow(i) => {
                let Some(row) = self.draft_rows.get(i).cloned() else { return fx };
                self.draft_at = i;
                fx.push(Effect::ContinueDraft { account: row.account, entry: row.id, conversation: row.conversation, local: row.local });
            }
            Event::ContinueDraftCard { thread, entry } => {
                // A queued press from a card that has gone away must not act on the new reader.
                if self.reply == Reply::Closed
                    && !self.draft_set_aside(&thread.account, &entry)
                    && self.reader.key.as_ref() == Some(&thread)
                    && self.reader.page.as_ref().filter(|p| p.key == thread).is_some_and(|p| {
                        p.messages.iter().any(|m| m.header.id == entry && crate::parts::thread::is_draft(self, m))
                    })
                {
                    fx.push(Effect::ContinueDraft { account: thread.account, entry, conversation: Some(thread.id), local: false });
                }
            }
            Event::UndoSend(id) => fx.push(Effect::Compose(ComposeAct::UndoSend(id))),
            Event::SendLater(at) => fx.push(Effect::Compose(ComposeAct::SendLater(at))),
            Event::SendNow(id) => fx.push(Effect::Compose(ComposeAct::SendNow(id))),
            Event::Unschedule(id) => fx.push(Effect::Compose(ComposeAct::Unschedule(id))),
            Event::DeleteDraftRow(i) => {
                let Some(row) = self.draft_rows.get(i).cloned().filter(|r| r.local) else { return fx };
                self.draft_rows.remove(i);
                self.draft_at = i.min(self.draft_rows.len().saturating_sub(1));
                self.deleted.push(row.id.clone());
                self.revs.list += 1;
                fx.push(Effect::Draft(DraftAct::Discard(row.id)));
                let subject = (!row.subject.trim().is_empty()).then(|| row.subject.clone());
                self.show_notice_for(NoticeKind::Deleted, "Draft deleted".to_owned(), subject, UndoRef::DiscardQuiet, NOTICE_SECS, now, &mut fx);
            }
            // L and V: the verb stands before the field, not in it, so ⌘A, Backspace and ⌘Z
            // only ever touch the label's name being typed (4R3).
            Event::CommandsWith(text) => {
                self.set_overlay(Overlay::Commands { query: text.clone(), active: 0 });
                self.command_verb = text;
                fx.push(Effect::SetQuery(String::new()));
                fx.push(Effect::Focus(FocusTarget::Commands));
            }
            Event::CommandVerbOff => {
                // Out of New label or Rename too: the words are a search again.
                self.label_for = None;
                if !self.command_verb.is_empty() {
                    self.command_verb.clear();
                    self.set_overlay(Overlay::Commands { query: String::new(), active: 0 });
                    self.revs.overlay += 1;
                }
            }
            Event::OpenSettings => self.set_overlay(Overlay::Settings),
            // ⌘K's "Settings: Appearance" and the like: the sheet, scrolled to that section's
            // heading (round 17).
            Event::OpenSettingsAt(heading) => {
                self.set_overlay(Overlay::Settings);
                fx.push(Effect::RevealKey(heading.to_owned(), 0.0));
            }
            Event::CheckMail => fx.push(Effect::CheckMail),
            Event::ShowCc => fx.push(Effect::ShowCc),
            // Handled before this match (pick.rs).
            Event::TogglePick | Event::TogglePickOf(_) | Event::ExtendPick(_) | Event::PickTo(_) | Event::PickAll | Event::PickEverything | Event::ClearPicks => {}
            Event::OpenOwnDraft { id, account, conversation } => match conversation {
                Some(c) => {
                    let key = Key::new(account, c);
                    if self.open_key() != Some(&key) {
                        self.set_selection(Selection::Reading { thread: key.clone(), focus: Focus::Reader });
                        self.open_reader(key.clone(), true);
                    }
                    self.set_reply(Reply::Open { thread: key });
                    fx.push(Effect::Compose(ComposeAct::OpenDraft(id)));
                }
                None => fx.extend(self.step_inner(Event::OpenDraft(id), now)),
            },
            Event::OpenConversation { account, conversation } => {
                let key = Key::new(account, conversation);
                self.set_selection(Selection::Reading { thread: key.clone(), focus: Focus::Reader });
                self.open_reader(key, true);
                fx.push(Effect::Focus(FocusTarget::Reader));
            }
            Event::AddAccount => {
                let from_settings = self.overlay == Overlay::Settings;
                self.set_overlay(Overlay::AddAccount { from_settings });
            }
            Event::CloseOverlay => match self.overlay {
                // The form returns to Settings when Settings opened it.
                Overlay::AddAccount { from_settings: true } => self.set_overlay(Overlay::Settings),
                Overlay::Rule { .. } => self.rule_sheet_closes(&mut fx),
                // The drawer waiting for the place picked in it: the keys go to that place's list.
                Overlay::Switcher { .. } if self.drawer_until.is_some() => self.drawer_closes(&mut fx),
                _ => self.set_overlay(Overlay::None),
            },
            Event::CommandQuery(text) => {
                // Words that find Cleanup fetch its groups now, so it opens with them (clean.rs).
                self.clean_prefetch(&text);
                let text = format!("{}{text}", self.command_verb);
                if let Overlay::Commands { query, .. } = &self.overlay
                    && *query != text
                {
                    self.set_overlay(Overlay::Commands { query: text, active: 0 });
                }
            }
            Event::CommandMove(delta) => {
                let n = self.filtered_commands().len();
                if let Overlay::Commands { query, active } = &self.overlay
                    && n > 0
                {
                    let next = (*active as i32 + delta).rem_euclid(n as i32) as usize;
                    self.set_overlay(Overlay::Commands { query: query.clone(), active: next });
                }
            }
            Event::CommandRun => {
                if let Overlay::Commands { active, .. } = self.overlay {
                    fx.extend(self.step(Event::CommandPick(active), now));
                }
            }
            Event::CommandPick(index) => {
                if let Some(command) = self.filtered_commands().into_iter().nth(index) {
                    // Asking the mail keeps the menu open: the answer comes into it.
                    if let Event::Know(e) = command.event {
                        fx.extend(self.know_event(e, now));
                        return fx;
                    }
                    let alone = self.alone_target.take();
                    // For the conversation the menu was opened on: if another has the cursor now
                    // (that one left meanwhile), nothing.
                    let moved = alone.is_none() && !self.picking() && on_cursor(&command.event) && self.command_target != self.cursor_target();
                    self.set_overlay(Overlay::None);
                    if moved {
                        return self.target_gone(now);
                    }
                    match alone {
                        // The label or folder chosen for the one conversation the menu was for.
                        Some(key) if matches!(command.event, Event::Label { .. } | Event::MoveTo(_)) => fx.extend(self.step(Event::Alone(key, Box::new(command.event)), now)),
                        _ => fx.extend(self.step(command.event, now)),
                    }
                }
            }
            Event::OpenReply => {
                self.reply_to = self.cursor_parent();
                self.compose(crate::compose::Mode::Reply, now, &mut fx);
            }
            Event::Compose(mode) => {
                self.reply_to = if mode == crate::compose::Mode::New { None } else { self.cursor_parent() };
                self.compose(mode, now, &mut fx);
            }
            Event::SendMessage => {
                if let Reply::Open { thread } = &self.reply
                    && self.reader.key.as_ref() == Some(thread)
                {
                    self.reader.settle_sent = Some(self.reader.page.as_ref().map(|p| p.messages.iter().map(|m| m.header.id.clone()).collect()).unwrap_or_default());
                }
                fx.push(Effect::Compose(ComposeAct::Send))
            }
            Event::DiscardDraft => fx.push(Effect::Compose(ComposeAct::Discard)),
            Event::CheckAgain(id) => fx.push(Effect::Compose(ComposeAct::CheckAgain(id))),
            Event::TrySend(id) => fx.push(Effect::Compose(ComposeAct::TryNow(id))),
            Event::SendAgain(id) => fx.push(Effect::Compose(ComposeAct::SendAgain(id))),
            Event::OpenDraft(id) => {
                self.set_reply(Reply::New);
                fx.push(Effect::Compose(ComposeAct::OpenDraft(id)));
            }
            Event::CloseReply => {
                if self.reply != Reply::Closed {
                    fx.push(Effect::Compose(ComposeAct::Close));
                    let was_new = self.reply == Reply::New;
                    self.set_reply(Reply::Closed);
                    fx.push(Effect::Focus(if was_new { FocusTarget::List } else { FocusTarget::Reader }));
                }
            }
            Event::ToggleMessage(id) => {
                if self.folded.contains(&id) {
                    self.folded.retain(|x| *x != id);
                    if !self.expanded.contains(&id) {
                        self.expanded.push(id.clone());
                    }
                } else {
                    toggle(&mut self.expanded, id);
                }
                self.revs.reader += 1;
                self.want_bodies();
            }
            Event::ToggleQuoted(id) => {
                toggle(&mut self.quoted, id);
                self.revs.reader += 1;
            }
            // An answer already given (and not being changed) isn't sent again: a second press
            // before the buttons go would send a second REPLY.
            Event::AnswerInvitation(id, _) if self.invite_answers.contains_key(&id) && !self.invitation_changing(&id) => {}
            Event::AnswerInvitation(id, answer) => {
                // The engine's facts: the REPLY goes through the normal send (held, with Undo).
                // A debug build's sample facts (no engine invitation behind them) only record it.
                let uid = self.invite_facts.get(&id).and_then(|v| v.first()).map(|f| f.uid.clone());
                match (uid, self.reader.key.clone()) {
                    (Some(uid), Some(key)) => {
                        self.invite_pending.push(id.clone());
                        self.unsub_asks.push(Req::RespondInvitation { key, message: id.clone(), uid, answer: answer.clone() });
                    }
                    _ => {
                        #[cfg(debug_assertions)]
                        eprintln!("inbox: invitation answer {id} {answer:?}");
                    }
                }
                self.invite_answers.insert(id.clone(), answer);
                self.invite_taken_back.retain(|x| *x != id);
                self.invite_changing.retain(|x| *x != id);
                self.revs.reader += 1;
                // The keys to Change answer, which takes the answers' place.
                fx.push(Effect::FocusKey(format!("invite-change-{id}")));
            }
            Event::AnswerInvitationAt(answer) => {
                if let Some(id) = self.invitation_target() {
                    fx.extend(self.step_inner(Event::AnswerInvitation(id, answer), now));
                }
            }
            Event::ChangeInvitationAnswer(id) => {
                if !self.invite_changing.contains(&id) {
                    fx.push(Effect::FocusKey(format!("invite-accept-{id}")));
                    self.invite_changing.push(id);
                    self.revs.reader += 1;
                }
            }
            Event::ToggleInvitationOriginal(id) => {
                toggle(&mut self.invite_original, id);
                self.revs.reader += 1;
            }
            Event::ShowOriginal(id) => {
                if !self.originals.contains(&id) {
                    self.originals.push(id);
                    self.revs.reader += 1;
                }
            }
            Event::ShowCode(id) => {
                if !self.code_open.contains(&id) {
                    self.code_open.push(id);
                    self.revs.reader += 1;
                }
            }
            Event::ToggleDetails(id) => {
                toggle(&mut self.details, id);
                self.revs.reader += 1;
            }
            Event::MessageStep(by) => self.step_message(by, &mut fx),
            // The keys are inside a message (one of its files, a link): N and P count from it.
            Event::KeysIn(id) => {
                if self.reader.page.as_ref().is_some_and(|p| p.messages.iter().any(|m| m.header.id == id)) {
                    self.reader.at = Some(id);
                }
            }
            // Turns: O shows the message the keys are on as it came, or back as its turn.
            Event::ToggleAt if self.turns() => {
                if let Some(id) = self.message_at().map(|m| m.header.id.clone()) {
                    toggle(&mut self.turn_originals, id.clone());
                    self.revs.reader += 1;
                    self.want_bodies();
                    fx.push(Effect::FocusMessage(id));
                }
            }
            // Turns: Shift O shows the whole conversation, nothing under "So far" or cut.
            Event::ToggleAll if self.turns() => {
                self.set_overlay(Overlay::None);
                self.turns_whole = !self.turns_whole;
                self.revs.reader += 1;
                self.want_bodies();
            }
            Event::ToggleAt => {
                if let Some(id) = self.message_at().map(|m| m.header.id.clone()) {
                    // An open message folds (even the newest or an unread one); a folded one opens.
                    let open = self.reader.page.as_ref().and_then(|p| p.messages.iter().position(|m| m.header.id == id).map(|i| self.shows_in_full(p, i))).unwrap_or(false);
                    if open {
                        self.expanded.retain(|x| *x != id);
                        if !self.folded.contains(&id) {
                            self.folded.push(id.clone());
                        }
                    } else {
                        self.folded.retain(|x| *x != id);
                        if !self.expanded.contains(&id) {
                            self.expanded.push(id.clone());
                        }
                    }
                    self.revs.reader += 1;
                    self.want_bodies();
                    // The keys stay on it, folded or open.
                    fx.push(Effect::FocusMessage(id));
                }
            }
            Event::ToggleAll => {
                self.set_overlay(Overlay::None);
                if let (Some(open), Some(page)) = (self.all_messages_open(), self.reader.page.as_ref()) {
                    let ids: Vec<String> = page.messages.iter().map(|m| m.header.id.clone()).collect();
                    let newest = ids.last().cloned();
                    for id in ids {
                        if open && Some(&id) != newest.as_ref() {
                            self.expanded.retain(|x| *x != id);
                            if !self.folded.contains(&id) {
                                self.folded.push(id);
                            }
                        } else if !open {
                            self.folded.retain(|x| *x != id);
                            if !self.expanded.contains(&id) {
                                self.expanded.push(id);
                            }
                        }
                    }
                    self.revs.reader += 1;
                    self.want_bodies();
                }
            }
            Event::OpenFiles => {
                self.set_overlay(Overlay::None);
                if let Some((id, parts)) = self.files_to_open() {
                    if let [only] = parts.as_slice() {
                        fx.extend(self.step(Event::OpenFile(id, only.clone()), now));
                    } else {
                        fx.push(Effect::FocusKey(format!("file-{}", parts[0])));
                    }
                }
            }
            Event::DetailsAt => {
                if let Some(id) = self.message_at().map(|m| m.header.id.clone()) {
                    toggle(&mut self.details, id);
                    self.revs.reader += 1;
                }
            }
            Event::QuoteAt => {
                if let Some(id) = self.message_at().map(|m| m.header.id.clone()) {
                    toggle(&mut self.quoted, id);
                    self.revs.reader += 1;
                }
            }
            Event::FindHere => {
                let reading = self.reader.page.is_some() && matches!(self.selection, Selection::Reading { focus: Focus::Reader, .. });
                if reading {
                    self.reader.find.get_or_insert_with(ThreadFind::default);
                    self.revs.reader += 1;
                    fx.push(Effect::Focus(FocusTarget::ThreadFind));
                } else {
                    return self.step_inner(Event::FindOpen, now);
                }
            }
            Event::ThreadFindQuery(q) => {
                if let Some(f) = self.reader.find.as_mut() {
                    f.query = q.clone();
                    f.at = 0;
                    // The whole conversation, folded and not-yet-here messages too.
                    if !q.trim().is_empty()
                        && let Some(key) = self.reader.key.clone()
                    {
                        // As one phrase, as the reader finds it.
                        self.reader.want_find = Some((key, format!("\"{}\"", q.replace('"', " ").trim())));
                    }
                    self.go_to_match(&mut fx);
                }
            }
            Event::ThreadFindStep(by) => {
                let n = self.thread_matches().len();
                if let Some(f) = self.reader.find.as_mut()
                    && n > 0
                {
                    f.at = ((f.at as i64 + i64::from(by)).rem_euclid(n as i64)) as usize;
                    self.go_to_match(&mut fx);
                }
            }
            Event::ThreadFindClose => {
                if self.reader.find.take().is_some() {
                    self.revs.reader += 1;
                    fx.push(Effect::Focus(FocusTarget::Reader));
                }
            }
            Event::ActivateNewest(key) => {
                fx = self.step_inner(Event::Activate(Item::Thread(key.clone())), now);
                self.reader.arrive = Some(Arrive::Newest);
                // Already here (previewed): go to it now.
                if let Some(id) = self.reader.page.as_ref().filter(|p| p.key == key).and_then(|p| p.messages.last()).map(|m| m.header.id.clone()) {
                    self.reader.arrive = None;
                    fx.push(Effect::RevealMessage(id));
                }
            }
            Event::PrintCancel => {
                if self.reader.printing.take().is_some() {
                    self.reader.print_progress = None;
                    self.reader.print_count = None;
                    self.reader.print_all = false;
                    // Its downloads that haven't gone yet go; the one under way finishes.
                    // What the reader shows in full keeps its downloads, whoever asked first.
                    let showing: Vec<String> = self.reader.page.as_ref().map(|p| (0..p.messages.len()).filter(|&i| self.shows_in_full(p, i)).map(|i| p.messages[i].header.id.clone()).collect()).unwrap_or_default();
                    let asked = std::mem::take(&mut self.reader.print_asked);
                    self.hydrate.retain(|w| !asked.contains(w) || showing.contains(&w.1));
                    let bodies = std::mem::take(&mut self.reader.print_bodies);
                    self.reader.want_body.retain(|id| !bodies.contains(id) || showing.contains(id));
                    if std::mem::take(&mut self.reader.print_asked_earlier) && self.reader.want_earlier.take().is_some() {
                        self.reader.asking_earlier = false;
                    }
                    self.revs.reader += 1;
                    if let Notice::Shown { text, kind: NoticeKind::Info, .. } = &self.notice
                        && (text.starts_with("Getting every message to print") || text.starts_with("Printing "))
                    {
                        self.set_notice(Notice::None);
                    }
                }
            }
            Event::Print | Event::PrintAll => {
                self.reader.print_all = matches!(event, Event::PrintAll);
                self.reader.print_asked.clear();
                self.reader.print_bodies.clear();
                self.reader.print_asked_earlier = false;
                self.reader.print_progress = None;
                // A long conversation shown as a window around a message: the whole of it first,
                // as "N earlier messages" does.
                if self.reader.print_all
                    && self.reader.windowed
                    && let Some(key) = self.reader.key.clone()
                {
                    self.reader.whole = true;
                    self.reader.windowed = false;
                    self.reader.window_start = None;
                    self.reader.incoming = None;
                    self.want_reader.get_or_insert((key, false, None));
                }
                if self.reader.page.is_some() {
                    self.reader.printing = Some(now);
                    self.reader.print_tick = now;
                    self.print_when_ready(now, &mut fx);
                    if self.reader.printing.is_some() {
                        fx.push(Effect::WakeAt(now + 1.0));
                    }
                }
            }
            Event::EarlierMessages if self.reader.tail => {
                if let Some(key) = self.reader.key.clone()
                    && let Some(before) = self.reader.earlier.clone()
                    && !self.reader.asking_earlier
                {
                    self.reader.asking_earlier = true;
                    self.reader.want_earlier = Some((key, before));
                }
            }
            Event::EarlierMessages => {
                if let Some(key) = self.reader.key.clone()
                    && self.reader.windowed
                {
                    self.reader.whole = true;
                    self.reader.windowed = false;
                    self.reader.window_start = None;
                    self.reader.incoming = None;
                    self.want_reader.get_or_insert((key, false, None));
                }
            }
            Event::CopySenderOf(id) => {
                if let Some(a) = self.reader.page.as_ref().and_then(|p| p.messages.iter().find(|m| m.header.id == id)).and_then(|m| m.header.from.address.clone()) {
                    fx.push(Effect::Copy(a));
                }
            }
            Event::Clean(act) => fx.extend(self.clean_step(act, now)),
            Event::Screen(act) => fx.extend(self.screen_step(act, now)),
            // A Cleanup row's question answered (clean.rs): unsubscribe, and mark theirs done.
            Event::UnsubscribeNow(id) if self.clean_has(&id) => fx.extend(self.clean_unsubscribe_now(&id, false, now)),
            Event::UnsubscribePage(id) if self.clean_has(&id) => fx.extend(self.clean_unsubscribe_now(&id, true, now)),
            // Every way in (the header's link, the message's More, the command menu, the menu
            // bar) asks the same question first.
            Event::Unsubscribe(id) => {
                if let Some(way) = self.unsubscribe_of(&id)
                    && !matches!(self.unsub.get(&id), Some(UnsubState::Sending | UnsubState::Mailing(_) | UnsubState::Done))
                {
                    // The question opens at the message's own link: it's unfolded and in view.
                    if !self.expanded.contains(&id) {
                        self.expanded.push(id.clone());
                        self.revs.reader += 1;
                    }
                    fx.push(Effect::RevealMessage(id.clone()));
                    fx.push(Effect::ConfirmUnsubscribe(id, way));
                }
            }
            Event::OpenWholeText(id) => {
                let cut = self.reader.page.as_ref().and_then(|p| p.messages.iter().find(|m| m.header.id == id).and_then(|m| m.text_cut.as_ref().map(|c| (p.key.clone(), c.part.clone()))));
                if let Some((key, part)) = cut {
                    self.files.want(&key, files::Part { message: id, part }, files::Want::Open);
                    self.revs.reader += 1;
                }
            }
            Event::UnsubscribeNow(id) => {
                if let (Some(key), Some(way)) = (self.reader.key.clone(), self.unsubscribe_of(&id)) {
                    match way {
                        UnsubWay::Page(url) => fx.push(Effect::OpenUrl(url)),
                        UnsubWay::Agent(_) => {
                            // Yes once is yes from then on: its first question isn't asked again.
                            if !self.ladder.agent_ok {
                                self.ladder.agent_ok = true;
                                fx.push(Effect::SavePanes);
                            }
                            self.unsub.insert(id.clone(), UnsubState::Sending);
                            self.unsub_asks.push(Req::Unsubscribe { key, message: id, how: inbox_api::UnsubscribeHow::Agent });
                            self.revs.reader += 1;
                        }
                        UnsubWay::OneClick | UnsubWay::Mail => {
                            let how = if way == UnsubWay::OneClick { inbox_api::UnsubscribeHow::OneClick } else { inbox_api::UnsubscribeHow::Mail };
                            self.unsub.insert(id.clone(), UnsubState::Sending);
                            self.unsub_asks.push(Req::Unsubscribe { key, message: id, how });
                            self.revs.reader += 1;
                        }
                    }
                }
            }
            Event::UnsubscribePage(id) => {
                if let Some(UnsubWay::Agent(url) | UnsubWay::Page(url)) = self.unsubscribe_of(&id) {
                    fx.push(Effect::OpenUrl(url));
                }
            }
            Event::AllowImages(id, on) => {
                let found = self.reader.page.as_ref().and_then(|p| p.messages.iter().find(|m| m.header.id == id).and_then(|m| m.header.from.address.clone().map(|a| (p.key.account.clone(), a))));
                if let Some((account, address)) = found {
                    let a = address.trim().to_ascii_lowercase();
                    if on {
                        self.allowed_now.insert(a.clone());
                        self.unsub_asks.push(Req::AllowImages { sender: a, account: Some(account) });
                    } else {
                        self.allowed_now.remove(&a);
                        self.remote.retain(|x| *x != id);
                        self.unsub_asks.push(Req::ForbidImages { sender: a });
                    }
                    self.revs.reader += 1;
                }
            }
            Event::FirstNew => self.message_to(self.first_new(), &mut fx),
            Event::Newest => {
                let last = self.reader.page.as_ref().and_then(|p| p.messages.len().checked_sub(1));
                self.message_to(last, &mut fx);
            }
            Event::FileAskOpen => {
                if let Some((message, part)) = self.file_ask.take() {
                    self.file_trusted.insert((message.clone(), part.clone()));
                    self.revs.reader += 1;
                    fx.extend(self.step(Event::OpenFile(message, part), now));
                    return fx;
                }
            }
            Event::FileAskCancel => {
                if self.file_ask.take().is_some() {
                    self.revs.reader += 1;
                }
            }
            // A browser saves a file, whichever way it was asked for; it opens nothing itself.
            Event::OpenFile(message, part) | Event::QuickLook(message, part) if cfg!(target_arch = "wasm32") => {
                fx.extend(self.step(Event::SaveFile(message, part), now));
            }
            Event::OpenFile(message, part) => {
                self.file_note = None;
                if let Some((key, f)) = self.file_info(&message, &part) {
                    let ready = match self.files.state(&message, &part) {
                        Some(files::State::Ready { path, detected, .. }) => Some((path.clone(), detected.clone().or(Some(f.mime.clone())))),
                        _ => None,
                    };
                    // The one decision, with the file's bytes when they're here (files::hand).
                    let hand = files::hand(&f.name, &f.mime, ready.as_ref().and_then(|(_, d)| d.as_deref()), ready.as_ref().map(|(p, _)| p.as_path()), false, self.file_trusted.contains(&(message.clone(), part.clone())));
                    if matches!(hand, files::Hand::Ask) {
                        // An attached web page or drawing asks first, once per file.
                        self.file_ask = Some((message, part));
                    } else if f.downloadable {
                        // An internet shortcut follows its address in any scheme when opened,
                        // and Outlook's winmail.dat opens in nothing: Save instead.
                        if matches!(hand, files::Hand::Save) {
                            fx.push(Effect::SaveDialog { message, part, name: files::safe_file_name(&f.name) });
                        } else {
                            match ready {
                                Some((path, detected)) => fx.push(Effect::OpenFile { path, name: f.name, detected }),
                                None => self.files.want(&key, files::Part { message, part }, files::Want::Open),
                            }
                        }
                    }
                    self.revs.reader += 1;
                }
            }
            Event::QuickLook(message, part) => {
                if let Some((key, f)) = self.file_info(&message, &part) {
                    let ready = match self.files.state(&message, &part) {
                        Some(files::State::Ready { path, detected, .. }) => Some((path.clone(), detected.clone())),
                        _ => None,
                    };
                    // The one decision, with the file's bytes when they're here (files::hand):
                    // web content and a shortcut open nothing from Space; what the panel wouldn't
                    // draw shows in Inbox's own preview.
                    let hand = files::hand(&f.name, &f.mime, ready.as_ref().and_then(|(_, d)| d.as_deref()), ready.as_ref().map(|(p, _)| p.as_path()), true, false);
                    match hand {
                        files::Hand::Nothing => {
                            // The row says where it would open; a press or Return opens it, after
                            // asking (6: an attached page is the oldest phishing carrier, a sign-in
                            // look-alike from disk).
                            self.file_note = Some((message, part));
                            self.revs.reader += 1;
                        }
                        // Outlook's wrapper: Space saves it, as Return does (it never previews).
                        files::Hand::Save if f.downloadable => fx.push(Effect::SaveDialog { message, part, name: files::safe_file_name(&f.name) }),
                        _ if f.downloadable => {
                            match self.quick_look(&message, &part) {
                                Some(e) => fx.push(e),
                                None => self.files.want(&key, files::Part { message, part }, files::Want::Look),
                            }
                            self.revs.reader += 1;
                        }
                        _ => {}
                    }
                }
            }
            Event::SaveFile(message, part) if cfg!(target_arch = "wasm32") => {
                if let Some((key, f)) = self.file_info(&message, &part).filter(|(_, f)| f.downloadable) {
                    let name = files::safe_file_name(&f.name).into();
                    self.files.want(&key, files::Part { message, part }, files::Want::Save(name));
                    self.revs.reader += 1;
                }
            }
            Event::SaveFile(message, part) => {
                if let Some((_, f)) = self.file_info(&message, &part).filter(|(_, f)| f.downloadable) {
                    fx.push(Effect::SaveDialog { message, part, name: files::safe_file_name(&f.name) });
                }
            }
            Event::SaveFileTo(message, part, to) if self.browse.saving.as_ref().is_some_and(|(m, p)| *m == message && *p == part) => {
                self.browse_save_to(&message, &part, to);
            }
            Event::SaveFileTo(message, part, to) => {
                if let Some((key, _)) = self.file_info(&message, &part) {
                    self.files.want(&key, files::Part { message, part }, files::Want::Save(to));
                    self.revs.reader += 1;
                }
            }
            Event::CancelFile(message, part) => {
                self.files.cancel(&files::Part { message, part });
                self.revs.reader += 1;
            }
            Event::AllFiles(message) => {
                self.files.toggle_all(&message);
                self.revs.reader += 1;
                // Opening the rest, the keys go to the first file it shows.
                if self.files.shows_all(&message)
                    && let Some(m) = self.reader.page.as_ref().and_then(|p| p.messages.iter().find(|m| m.header.id == message))
                {
                    let mut ids: Vec<&str> = m.header.attachments.iter().filter(|a| !a.inline).map(|a| a.id.as_str()).collect();
                    ids.sort_by_cached_key(|id| files::part_order(id));
                    if let Some(id) = ids.get(files::FEW) {
                        fx.push(Effect::FocusKey(format!("file-{id}")));
                    }
                }
            }
            Event::CopySender => {
                if let Some(a) = self.message_at().and_then(|m| m.header.from.address.clone()) {
                    fx.push(Effect::Copy(a));
                }
            }
            Event::ShowRun(first) => {
                if !self.run_shown(&first) {
                    self.runs.push(first);
                    self.revs.reader += 1;
                }
            }
            Event::ReplyTo(id, mode) => {
                let newest = self.reader.page.as_ref().and_then(|p| p.messages.last()).is_some_and(|m| m.header.id == id);
                self.compose(mode, now, &mut fx);
                self.reply_to = (!newest).then_some(id);
            }
            Event::TogglePlainOf(id) => {
                toggle(&mut self.plain, id);
                self.revs.reader += 1;
            }
            Event::OpenInBrowserOf(id) => {
                if self.html_body(&id).is_some() {
                    fx.push(Effect::OpenHtml(id));
                }
            }
            Event::Know(e) => fx.extend(self.know_event(e, now)),
            // Answered first thing in step_inner (mail/smart.rs, mail/links.rs).
            Event::Glance(_) | Event::Link(_) => {}
            Event::TogglePlain => {
                if let Some(id) = self.html_target() {
                    toggle(&mut self.plain, id);
                    self.revs.reader += 1;
                }
            }
            Event::OpenInBrowser => {
                if let Some(id) = self.html_target().filter(|id| self.html_body(id).is_some()) {
                    fx.push(Effect::OpenHtml(id));
                }
            }
            Event::AllowChanges(account) => fx.push(Effect::AllowChanges(account)),
            Event::Label { collection, apply } => self.server_change(MailAction::Label { collection, apply }, now, &mut fx),
            // On an account with labels and no folders (Gmail), Move to is a label added and the
            // one in view taken off, as one action (pick.rs).
            Event::MoveTo(collection) => match self.cursor() {
                Some(Item::Thread(k)) if !self.rights(&k).move_to && self.rights(&k).label => self.bulk_keys(pick::Bulk::Move(collection), vec![k], now, &mut fx),
                _ => self.server_change(MailAction::Move { collection }, now, &mut fx),
            },
            Event::ShowImages(id) => {
                if let Some(a) = self.sender_address(&id) {
                    *self.shown_from.entry(a).or_default() += 1;
                }
                if !self.allows_remote(&id) {
                    self.remote.push(id);
                    self.revs.reader += 1;
                }
            }
            Event::FocusReader => self.set_focus(Focus::Reader),
            Event::FocusList => self.set_focus(Focus::List),
            Event::Point(item) => self.point(item),
            Event::ToggleSwitcher => match self.overlay {
                Overlay::Switcher { .. } if self.drawer_until.is_some() => self.drawer_closes(&mut fx),
                Overlay::Switcher { .. } => self.set_overlay(Overlay::None),
                _ => {
                    let active = self.switcher_entries().iter().position(|e| e.scope == self.route.scope).unwrap_or(0);
                    self.set_overlay(Overlay::Switcher { active });
                    fx.push(Effect::RevealNav(active));
                }
            },
            Event::SwitcherMove(delta) => {
                // Over the rows in sight (a closed label's own labels are passed by).
                let seen = crate::parts::sidebar::visible(self);
                if let Overlay::Switcher { active } = self.overlay
                    && !seen.is_empty()
                {
                    let at = seen.iter().position(|n| *n == active).unwrap_or(0) as i32;
                    let next = seen[(at + delta).clamp(0, seen.len() as i32 - 1) as usize];
                    self.set_overlay(Overlay::Switcher { active: next });
                    fx.push(Effect::RevealNav(next));
                }
            }
            Event::GoNext => {
                self.going_at = self.key_at;
            }
            Event::Go(c) => {
                // G A as in Gmail: All mail, as G E does.
                let c = if c == 'a' { 'e' } else { c };
                self.going_at = f64::NEG_INFINITY;
                if c == 'l' {
                    // Labels have no one place: the drawer, at the first of them.
                    let label = |m: &Self| crate::parts::sidebar::visible(m).into_iter().find(|n| m.switcher_entries().get(*n).is_some_and(|e| e.role == Some(dir::Role::Other)));
                    let first = label(self).or_else(|| {
                        // No account in view: each account's, under its name.
                        self.all_labels = true;
                        label(self)
                    });
                    if let Some(active) = first {
                        self.set_overlay(Overlay::Switcher { active });
                        fx.push(Effect::RevealNav(active));
                    } else {
                        self.all_labels = false;
                        self.show_notice_for(NoticeKind::Info, crate::words::NO_LABELS.to_owned(), None, UndoRef::None, 3.0, now, &mut fx);
                    }
                } else if c == 'o' && self.plain() && !self.bundles {
                    // G O as in Superhuman: the inbox's Other.
                    self.set_overlay(Overlay::None);
                    fx.extend(self.step(Event::SetTab("other"), now));
                    fx.push(Effect::Focus(FocusTarget::List));
                } else if c == ';' {
                    // G ; as in Superhuman: the snippets, which are in Settings.
                    fx.extend(self.step(Event::OpenSettingsAt(commands::SNIPPETS_SECTION), now));
                } else if let Some((_, e)) = self.go_places().into_iter().find(|(k, _)| *k == c) {
                    self.set_overlay(Overlay::None);
                    fx.extend(self.step(Event::SetScope(e.scope), now));
                    fx.push(Effect::Focus(FocusTarget::List));
                } else if let Some(words) = crate::words::no_place(c) {
                    self.show_notice_for(NoticeKind::Info, words.to_owned(), None, UndoRef::None, 3.0, now, &mut fx);
                }
            }
            Event::HeldHere => {
                if let Some(Item::Thread(key)) = self.cursor() {
                    let words = if self.in_trash(&key) { crate::words::IN_TRASH } else { crate::words::IN_SPAM };
                    self.show_notice_for(NoticeKind::Info, words.to_owned(), None, UndoRef::None, 4.0, now, &mut fx);
                }
            }
            Event::Unarchive => {
                // Archived a moment ago: that's taken back (its change may not have left yet, when
                // a move to where the server still has it would change nothing).
                if let Some(Item::Thread(key)) = self.cursor()
                    && self.in_reminders(&key)
                {
                    let next = self.next_after(&Item::Thread(key.clone()));
                    let subject = self.summary(&key).map(|s| s.facts.subject.clone());
                    let here = self.reminders_here();
                    if here {
                        self.list.remove(&Item::Thread(key.clone()));
                        self.cache_drop_key(&key);
                        self.revs.list += 1;
                    }
                    self.wake(&key);
                    if here {
                        self.advance(next, now, &mut fx);
                    }
                    self.show_notice(NoticeKind::Undone, "Moved to Inbox".to_owned(), subject, UndoRef::None, now, &mut fx);
                } else if let Some(Item::Thread(key)) = self.cursor()
                    && let Some(at) = self.taken_out(&key)
                    && let UndoRef::Ready(op) = self.history[at].undo
                {
                    let u = self.history.remove(at);
                    self.undos.push_back(op);
                    let next = self.next_after(&Item::Thread(key.clone()));
                    self.cache_drop_key(&key);
                    self.list.remove(&Item::Thread(key));
                    self.revs.list += 1;
                    self.advance(next, now, &mut fx);
                    self.show_notice(NoticeKind::Undone, "Moved to Inbox".to_owned(), u.subject, UndoRef::None, now, &mut fx);
                } else if let Some(Item::Thread(key)) = self.cursor()
                    && let Some(inbox) = self.inbox_box(&key.account)
                {
                    let action = if self.dir.folders(&key.account) { MailAction::Move { collection: inbox } } else { MailAction::Label { collection: inbox, apply: true } };
                    self.server_change(action, now, &mut fx);
                }
            }
            Event::Spam(spam) => {
                if let Some(Item::Thread(key)) = self.cursor() {
                    match self.spam_action(&key, spam) {
                        Some(action) => self.server_change(action, now, &mut fx),
                        None => {
                            let cannot_move = self.dir.folders(&key.account) && !self.rights(&key).move_to && !self.is_demo(&key.account);
                            let words = if cannot_move { crate::words::NO_MOVE_SERVER } else { crate::words::NO_SPAM };
                            self.show_notice_for(NoticeKind::Info, words.to_owned(), None, UndoRef::None, 4.0, now, &mut fx);
                        }
                    }
                }
            }
            Event::Remind(until) if self.picking() => {
                self.set_overlay(Overlay::None);
                self.bulk(pick::Bulk::Remind(until), now, &mut fx);
            }
            Event::Remind(until) => {
                self.set_overlay(Overlay::None);
                if let Some(Item::Thread(key)) = self.cursor() {
                    self.remind(key, until, now, &mut fx);
                }
            }
            Event::SendAndDone => {
                // Nothing to archive it out of: it's sent as ⌘↩ would.
                fx.push(Effect::Compose(ComposeAct::SendDone));
            }
            Event::SwitcherRun => {
                if let Overlay::Switcher { active } = self.overlay {
                    fx.extend(self.step(Event::SwitcherPick(active), now));
                }
            }
            Event::SwitcherPick(index) => {
                if let Some(entry) = self.switcher_entries().into_iter().nth(index) {
                    let open = matches!(self.overlay, Overlay::Switcher { .. });
                    fx.extend(self.step(Event::SetScope(entry.scope), now));
                    // The chosen place's rows are the engine's answer, a frame or so away: the
                    // drawer stays over the last place's until they land and goes in their frame,
                    // so the last place's list never shows on its own (N8).
                    if open && self.arriving() && !self.in_drafts() && !self.in_scheduled() {
                        self.drawer_until = Some(now + DRAWER_WAIT);
                        // The keys stay in the drawer until it goes (drawer_closes moves them).
                        fx.retain(|e| !matches!(e, Effect::Focus(FocusTarget::List)));
                    } else {
                        self.set_overlay(Overlay::None);
                        fx.push(Effect::Focus(FocusTarget::List));
                    }
                }
            }
            Event::ToggleStack(id) => self.toggle_stack(id, &mut fx),
            Event::ToggleStarOf(key) => self.toggle_star(key, now, &mut fx),
            Event::ToggleReadOf(key) => {
                if let Some(unread) = self.summary(&key).map(|s| s.facts.unread) {
                    self.mark(key, unread, now, &mut fx);
                }
            }
            // Settings › OpenCode: the app asks the engine for these (App::send); the mail model
            // has nothing of its own to do.
            Event::OpenCodeRemote | Event::OpenCodeConnect | Event::OpenCodeDisconnect | Event::OpenCodeModel { .. } => {}
            // Remind me if no reply: the app asks the engine (or keeps it with the message).
            Event::FollowUp(at) => {
                self.set_overlay(Overlay::None);
                fx.push(Effect::Compose(ComposeAct::FollowUp(Some(at))));
            }
            Event::Unfollow => {
                self.set_overlay(Overlay::None);
                fx.push(Effect::Compose(ComposeAct::FollowUp(None)));
            }
            Event::Mute(on) => {
                self.set_overlay(Overlay::None);
                self.mute_step(on, now, &mut fx);
            }
            Event::Block(on) => {
                self.set_overlay(Overlay::None);
                self.block_step(on, now, &mut fx);
            }
            Event::Unblock(address) => self.unblock_step(address, &mut fx),
            Event::Retry(key, message) => {
                self.hydrate_failed.remove(&message);
                self.revs.reader += 1;
                let want = (key, message);
                if !self.hydrate.contains(&want) && !self.hydrating.contains(&want) {
                    self.hydrate.push(want);
                }
            }
            // Draft with OpenCode: with no reply open, ⌘J opens one first, as R does, and writes
            // it once it's there.
            Event::Write(act) => {
                if act == crate::write::Act::Start && self.reply == Reply::Closed {
                    self.reply_to = self.cursor_parent();
                    self.compose(crate::compose::Mode::Reply, now, &mut fx);
                }
                // Refused (an account that can't send says why), or nothing being written.
                if self.reply != Reply::Closed {
                    fx.push(Effect::Compose(ComposeAct::Write(act)));
                }
            }
            // A reply chip: the reply opens, as R opens it, with its words written.
            Event::Chip(n) => {
                if let Some(words) = self.chips().get(n).cloned() {
                    self.reply_to = self.cursor_parent();
                    self.compose(crate::compose::Mode::Reply, now, &mut fx);
                    if self.reply != Reply::Closed {
                        fx.push(Effect::Compose(ComposeAct::Chip(words)));
                    }
                }
            }
            // Snippets: the app has the message and the sheet's fields (app/snippets.rs).
            Event::Snippet(act) => fx.push(Effect::Compose(ComposeAct::Snippet(act))),
            Event::Rule(act) => self.rule_act(act, &mut fx),
            Event::Split(act) => self.split_act(act, now, &mut fx),
            Event::Contributed(id) => {
                let keys = if self.picking() { self.picked.clone() } else { self.cursor().and_then(|i| if let Item::Thread(k) = i { Some(k) } else { None }).into_iter().collect() };
                fx.push(Effect::Contributed(id, keys));
            }
            Event::Files(act) => fx = self.browse_step(act, now),
            Event::ToggleShortcuts => self.set_overlay(if self.overlay == Overlay::Shortcuts { Overlay::None } else { Overlay::Shortcuts }),
            Event::SendFeedback => fx.push(Effect::SendFeedback),
            Event::ReportIssue => fx.push(Effect::ReportIssue),
            Event::ForwardAttachment => fx.extend(crate::native::forward_attachment::step(self, now)),
        }
        fx
    }

    /// What's typed in the search field: ask the engine (it answers a local read), keeping the
    /// matches on screen until the new ones land.
    fn find(&mut self, text: String, fx: &mut Effects) {
        let Some(f) = &mut self.finder else { return };
        if f.query == text {
            return;
        }
        f.query = text.clone();
        f.pick = 0;
        // The highlight belonged to the last words.
        f.entity_pick = None;
        // "from:" with nothing after it asks for nothing, as an empty field.
        if find::engine_text(&text).is_empty() {
            self.want_find = None;
            f.hits.clear();
            f.entities.clear();
            f.ranked = false;
            f.answered.clear();
            f.total = 0;
            f.next = None;
        } else {
            self.ask_find(None);
        }
        self.revs.list += 1;
        let _ = fx;
    }

    /// Asks the engine for search's first page (after None) or the next.
    fn ask_find(&mut self, after: Option<String>) {
        let scope = self.find_scope();
        let Some(f) = &mut self.finder else { return };
        let text = find::engine_text(&f.query);
        if text.is_empty() || (after.is_none() && text == f.answered && !f.stale && f.everywhere_answered == f.everywhere) {
            return;
        }
        if after.is_none() {
            f.paging = false;
        }
        self.want_find = Some((text, scope, after));
    }

    /// The engine's matches landed: a first page replaces what showed (the cursor keeping its
    /// conversation if it's still there, else taking the first); a further page adds to it.
    fn found_landed(&mut self, q: String, further: bool, page: inbox_api::SearchPage, fx: &mut Effects) {
        let Some(f) = &mut self.finder else { return };
        // A split's results again after a change: they stay where the person is in them.
        let again = f.split.is_some() && f.answered == q;
        let mut dry = false;
        if further {
            // Pages can overlap (the engine's ranking moves with the clock between pages): keep
            // each conversation once, and a page that adds nothing asks for the next.
            let have: std::collections::HashSet<Key> = f.hits.iter().map(|h| h.row.key.clone()).collect();
            let before = f.hits.len();
            f.hits.extend(page.hits.into_iter().filter(|h| !have.contains(&h.row.key)));
            // Best first: the engine's order is kept.
            if !f.ranked && f.split.is_none() {
                f.hits[before..].sort_by_key(|h| std::cmp::Reverse(h.row.facts.date));
            }
            dry = f.hits.len() == before;
        } else {
            // The highlight stays while the same entities come back (a page read again); a new
            // list lets it go.
            let same = f.entities.len() == page.entities.len()
                && f.entities.iter().zip(&page.entities).all(|(had, fresh)| had.address == fresh.address);
            // Typing on (the words answered before are where these begin) keeps the room the
            // entities had; any other change of words, or none named, lets it go.
            let narrowing = !f.answered.is_empty() && q.trim_start().starts_with(f.answered.trim()) && !page.entities.is_empty();
            f.entity_room = if narrowing { f.entity_room.max(page.entities.len()) } else { page.entities.len() };
            f.entities = page.entities;
            f.ranked = page.ranked;
            if !same {
                f.entity_pick = None;
            }
            // The first `top` are top results (round 6), listed again among the rest in their
            // place: shown once, first.
            let top = page.top.min(page.hits.len());
            let firsts: std::collections::HashSet<Key> = page.hits[..top].iter().map(|h| h.row.key.clone()).collect();
            f.hits = page.hits.into_iter().enumerate().filter(|(i, h)| *i < top || !firsts.contains(&h.row.key)).map(|(_, h)| h).collect();
            f.top = f.hits[..top].iter().map(|h| h.row.key.clone()).collect();
            // Under their days, newest first; ranked hits keep the engine's order.
            if !f.ranked && f.split.is_none() {
                f.hits[top..].sort_by_key(|h| std::cmp::Reverse(h.row.facts.date));
            }
            f.gone.clear();
            f.stale = false;
            if !again {
                f.generation += 1;
            }
        }
        f.answered = q;
        f.everywhere_answered = f.everywhere;
        f.total = page.total;
        f.more = page.more;
        f.next = page.next;
        f.indexing = page.indexing;
        if !further && !again {
            fx.push(Effect::FindTop);
        }
        if dry && let Some(next) = f.next.clone() {
            f.paging = true;
            self.ask_find(Some(next));
        }
        self.revs.list += 1;
        self.cursor_on_found_from(!further && !again, fx);
        // The conversation the results show opens on the message that matches what's typed now.
        if !further
            && !again
            && let Some(q) = self.finder.as_ref().map(|f| f.query.trim().to_owned()).filter(|q| !q.is_empty())
        {
            match self.reader.page.as_ref().map(|p| self.arrival_target(p, &Arrive::Matching(q.clone()))) {
                Some(Some(id)) => {
                    if !self.expanded.contains(&id) {
                        self.expanded.push(id.clone());
                    }
                    self.want_bodies();
                    self.revs.reader += 1;
                    // The first message: the page at its top (refining the words can move the match
                    // back to it), not a sliver of the title under the band (99).
                    let first = self.reader.page.as_ref().and_then(|p| p.messages.first()).is_some_and(|m| m.header.id == id);
                    fx.push(if first { Effect::ScrollReader(0.0) } else { Effect::RevealMessage(id) });
                }
                _ => self.reader.arrive = Some(Arrive::Matching(q)),
            }
        }
    }

    /// Results landed: the cursor (and the conversation previewed beside) goes to the first
    /// result, or keeps the result it's on as a further page lands; the person reading a
    /// conversation keeps it.
    fn cursor_on_found_from(&mut self, fresh: bool, fx: &mut Effects) {
        let found: Vec<Item> = self.cursor_items();
        // A split's results come back to the row its cursor was on when the person left it, if
        // that's still one of its matches (the engine's tabs keep theirs the same way).
        if fresh
            && !matches!(self.selection, Selection::Reading { .. })
            && let Some(id) = self.finder.as_ref().and_then(|f| f.split.clone())
            && let Some(item) = self.split_place(&id)
            && found.contains(&item)
        {
            self.set_selection(Selection::Cursor(item.clone()));
            fx.push(Effect::Reveal(item_key(&item)));
            return;
        }
        // Someone reading one of the results keeps it. One reading a conversation that isn't
        // among them (the reply just sent, then "/": 6W1) doesn't: the cursor goes to the
        // results, so what's drawn as current and what Enter opens are the same row.
        if let Selection::Reading { thread, focus: Focus::Reader } = &self.selection
            && found.contains(&Item::Thread(thread.clone()))
        {
            return;
        }
        // A reply being written keeps its conversation whatever the results: moving off it would
        // close the reply unsaved (round 13's review; the frame's round 13 narrowed the rule above).
        if matches!(self.selection, Selection::Reading { focus: Focus::Reader, .. }) && matches!(self.reply, Reply::Open { .. }) {
            return;
        }
        let keep = !fresh && self.cursor().is_some_and(|c| found.contains(&c));
        if !keep && let Some(first) = found.first().cloned() {
            match (&self.selection, &first) {
                // Previewed beside the list: the first result previews.
                (Selection::Reading { .. }, Item::Thread(k)) if self.plain() => {
                    let k = k.clone();
                    self.set_selection(Selection::Reading { thread: k.clone(), focus: Focus::List });
                    self.open_reader(k, true);
                }
                _ => self.set_selection(Selection::Cursor(first)),
            }
            fx.push(Effect::Reveal(item_key(&found[0])));
        }
    }

    /// The keys leave the conversation for a list or search (6W1): what the reader shows is the
    /// list's cursor from now on, so results moving the cursor move the reader with it, and R, A
    /// and F answer what's in front of the person. A reply just sent stops holding the reader
    /// there ("land on the sent message" is for staying in that conversation). The search keeps
    /// the selection it opened from, for Escape.
    fn keys_to_list(&mut self) {
        // A reply being written stays with its conversation (handing over would close it unsaved).
        if matches!(self.reply, Reply::Open { .. }) {
            return;
        }
        if let Selection::Reading { thread, focus: Focus::Reader } = &self.selection {
            let thread = thread.clone();
            self.reader.settle_sent = None;
            self.set_selection(Selection::Cursor(Item::Thread(thread)));
        }
    }

    /// Back to where the person was: the same mailbox (it never left), the same cursor row; the
    /// list kept its scroll underneath.
    fn close_finder(&mut self, fx: &mut Effects) {
        if self.split_home(fx) {
            return;
        }
        let Some(f) = self.finder.take() else { return };
        self.clear_picks();
        // The conversation it was opened from shows again, if results previewed another.
        let back = match &f.before {
            Selection::Reading { thread, .. } if self.reader.key.as_ref() != Some(thread) => Some(thread.clone()),
            _ => None,
        };
        self.set_selection(f.before);
        if let Some(thread) = back {
            self.open_reader(thread, false);
        }
        self.revs.list += 1;
        if let Some(item) = self.cursor() {
            fx.push(Effect::Reveal(item_key(&item)));
        }
        fx.push(Effect::Focus(FocusTarget::List));
    }

    /// Bundles open in place in the list (the default layout with bundles on).
    fn shelved(&self) -> bool {
        self.plain() && self.bundles
    }

    fn view_changed(&mut self, fx: &mut Effects) {
        self.view = self.settings.view();
        self.revs.settings += 1;
        fx.push(Effect::Save);
    }

    fn look_changed(&mut self, fx: &mut Effects) {
        self.revs.settings += 1;
        fx.push(Effect::Save);
    }

    /// A new place: the next list starts afresh (a new freshness epoch for Editorial).
    fn navigate(&mut self) {
        self.epoch += 1;
        // Tab held down: the tabs step on and the list is read once the key stops, as one
        // swap rather than one behind each repeat (acceptance O5; Tick starts it).
        if self.last_now < self.tab_hold && self.splits_here() {
            self.tab_due = true;
            self.load = None;
        } else {
            self.tab_due = false;
            self.start_load(LoadKind::Replace);
        }
        self.tell_scope();
    }

    /// When a held Tab's list is next looked at (the app's wake).
    pub fn tab_wake(&self) -> Option<f64> {
        self.tab_due.then_some(self.tab_hold)
    }

    /// Tells the engine which scope is on screen for each account it fetches ahead for (Google),
    /// so the conversations it keeps ready are the ones in view. Every inbox is its default.
    fn tell_scope(&mut self) {
        if self.in_scheduled() {
            return;
        }
        let scope = match &self.route.scope {
            MailScope::Inboxes => "@inboxes".to_owned(),
            MailScope::Starred => "@starred".to_owned(),
            MailScope::Mailbox(id) => id.as_str().to_owned(),
        };
        let accounts: Vec<String> = match &self.route.scope {
            MailScope::Mailbox(id) => match self.dir.mailbox(id).map(|b| b.account.clone()).filter(|a| !a.is_empty()) {
                Some(a) => vec![a],
                // A cross-account place ("@sent") is on screen for every account.
                None => self.dir.accounts.iter().map(|a| a.info.id.clone()).collect(),
            },
            _ => self.dir.accounts.iter().map(|a| a.info.id.clone()).collect(),
        };
        for account in accounts {
            let fetches_ahead = self.dir.account(&account).is_some_and(|a| a.info.kind == "google");
            let told = self.scopes_sent.get(&account).map_or("@inboxes", String::as_str);
            if fetches_ahead && told != scope {
                self.scopes_sent.insert(account.clone(), scope.clone());
                self.want_scopes.push((account, scope.clone()));
            }
        }
    }

    fn set_route(&mut self, route: Route, fx: &mut Effects) {
        // Going to a place leaves the attachment browser (browse.rs).
        self.browse_leave();
        if route == self.route {
            return;
        }
        // A new place's list is read afresh: no open's read holds over from the old one.
        self.open_reads.clear();
        self.finder = None;
        self.want_draft_rows = true;
        self.draft_at = 0;
        self.sched_at = 0;
        self.sched_id = None;
        self.sched_open = false;
        self.sched_seen = self.scheduled().len();
        // Leaving Scheduled: its empty list isn't the next place's, which would say "Nothing in
        // …" until its first page lands (and take the keys' element with it).
        if self.in_scheduled() {
            self.list = List::default();
            self.revs.list += 1;
        }
        // Another place (the drawer, G I, a label): the band keeps the place on screen until its
        // list is replaced, so a new title never stands over the old rows for a frame.
        // One left from a list that never landed (Scheduled's, a failed read) holds nothing now.
        if !self.arriving() {
            self.held = None;
        }
        let prev_scope = self.route.scope.clone();
        if route.scope != self.route.scope && self.ready() && !self.list.is_empty() && self.held.is_none() {
            self.held = Some((self.title(), self.live_tabs(), self.route.scope.clone()));
            self.held_splits = self.splits_here();
        }
        self.route = route;
        // Drafts and Scheduled draw their own rows at once: their band comes with them.
        if self.in_drafts() || self.in_scheduled() {
            self.held = None;
        }
        let warm = if self.splits_here()
            && self.route.stack.is_none()
            && !self.route.more
            && self.route.all == self.plain()
            && let Some(tab) = self.route.tab
        {
            self.split_cache.get(&(self.route.scope.clone(), tab)).cloned()
        } else {
            None
        };
        if let Some(mut cached) = warm {
            // Carry forward fresher tab counts from the same inbox scope so the band counts
            // never flash back to an older count before the silent refresh lands.
            if prev_scope == self.route.scope && self.list.revision >= cached.revision && !self.list.sections.is_empty() {
                cached.sections = self.list.sections.clone();
            }
            let stale = cached.revision < self.latest || !self.local.is_empty();
            self.epoch += 1;
            self.round += 1;
            self.tab_due = false;
            self.load = None;
            self.incoming = None;
            self.list_busy = None;
            self.want_more = false;
            self.visible = 0..20;
            self.buffer_from_top = true;
            let keep_open = matches!(self.selection, Selection::Reading { .. }) && !self.plain();
            if !keep_open {
                self.set_selection(Selection::Empty);
            }
            self.clock = cached.clock;
            let list = List::from_page(cached);
            self.land(list, false, fx);
            self.tell_scope();
            if stale {
                self.buffer_from_top = true;
                self.start_load(LoadKind::Buffer);
            }
        } else {
            self.navigate();
            let keep_open = matches!(self.selection, Selection::Reading { .. }) && !self.plain();
            if !keep_open {
                self.set_selection(Selection::Empty);
            }
        }
        fx.push(Effect::Focus(FocusTarget::List));
    }

    fn set_selection(&mut self, next: Selection) {
        self.gap = None;
        // A key's, a click's or the list's own move shows the next person at once; a pointer's
        // move keeps what the column showed until it has rested (Mail::hover).
        self.who.show_now();
        // The default layout previews the cursor's conversation beside the list without
        // reading it.
        if self.previews()
            && !(self.hovering && self.open_key().is_none())
            && let Selection::Cursor(Item::Thread(k)) = &next
            && self.reader.key.as_ref() != Some(k)
        {
            self.open_reader(k.clone(), false);
        }
        if next == self.selection {
            return;
        }
        // The conversation shown, previewed or open: opening the one previewed keeps what was
        // unfolded in it (a search's matching message among them).
        let open = |s: &Selection| match s {
            Selection::Reading { thread, .. } | Selection::Cursor(Item::Thread(thread)) => Some(thread.clone()),
            _ => None,
        };
        if open(&next) != open(&self.selection) {
            self.expanded.clear();
            self.folded.clear();
            self.quoted.clear();
            self.turn_originals.clear();
            self.turn_more.clear();
            self.turns_whole = false;
            self.code_open.clear();
            self.file_note = None;
            self.file_ask = None;
            self.details.clear();
            self.runs.clear();
            self.reply_to = None;
            self.revs.reader += 1;
            // Closed without opening another: the engine stops reading it ahead.
            if open(&next).is_none() && open(&self.selection).is_some() {
                self.want_close = true;
            }
            if let (Reply::Open { thread }, Some(now_open)) = (&self.reply, open(&next))
                && *thread != now_open
            {
                self.set_reply(Reply::Closed);
            } else if open(&next).is_none() {
                self.set_reply(Reply::Closed);
            }
        }
        self.selection = next;
        self.revs.selection += 1;
    }

    /// The cursor's row, where a key's event would act on it and it isn't on screen (the list was
    /// scrolled from it). Not in the frames after the cursor moved, whose scroll is on its way.
    pub fn out_of_sight(&self, event: &Event, now: f64) -> Option<String> {
        if !on_cursor(event) || !self.list_shown() || self.picking() || self.finder.is_some() || self.in_drafts() || self.in_scheduled() || self.overlay != Overlay::None || self.visible.is_empty() || now - self.placed_at < 0.3 {
            return None;
        }
        let item = self.cursor()?;
        let at = self.list.position(&item)?;
        (!self.visible.contains(&at)).then(|| item_key(&item))
    }

    /// What a command on the cursor's conversation (in Drafts, its draft) would act on.
    fn cursor_target(&self) -> Option<String> {
        if self.in_drafts() && self.finder.is_none() && self.list_shown() {
            return self.draft_rows.get(self.draft_at()).map(|d| d.id.clone());
        }
        match self.cursor() {
            Some(Item::Thread(k)) => Some(key_str(&k)),
            Some(item) => Some(item_key(&item)),
            None => None,
        }
    }

    /// What a menu was opened on isn't here any more: said, and nothing done.
    fn target_gone(&mut self, now: f64) -> Effects {
        let mut fx = Effects::new();
        self.set_overlay(Overlay::None);
        self.show_notice_for(NoticeKind::Info, crate::words::TARGET_GONE.to_owned(), None, UndoRef::None, 5.0, now, &mut fx);
        fx.push(Effect::Focus(if self.list_shown() { FocusTarget::List } else { FocusTarget::Reader }));
        fx
    }

    /// The drawer that waited for the place picked in it goes, and the keys are on that place's list.
    fn drawer_closes(&mut self, fx: &mut Effects) {
        self.drawer_until = None;
        if matches!(self.overlay, Overlay::Switcher { .. }) {
            self.set_overlay(Overlay::None);
            fx.push(Effect::Focus(FocusTarget::List));
        }
    }

    /// When the drawer waiting for a picked place's list goes anyway (the app's wake).
    pub fn drawer_wake(&self) -> Option<f64> {
        self.drawer_until
    }

    fn set_overlay(&mut self, next: Overlay) {
        if !matches!(next, Overlay::Commands { .. }) {
            self.command_verb.clear();
            // The menu closed without a label or folder chosen: the one conversation it was
            // for is forgotten (CommandPick takes it before closing).
            self.alone_target = None;
            self.label_for = None;
        }
        if !matches!(next, Overlay::Switcher { .. }) {
            self.all_labels = false;
            self.drawer_until = None;
        }
        if matches!(next, Overlay::Commands { .. }) && !matches!(self.overlay, Overlay::Commands { .. }) {
            self.command_target = self.cursor_target();
        }
        if next != self.overlay {
            self.overlay = next;
            self.revs.overlay += 1;
        }
    }

    fn set_notice(&mut self, next: Notice) {
        if next != self.notice {
            self.notice = next;
            self.revs.notice += 1;
        }
    }

    fn set_reply(&mut self, next: Reply) {
        if next != self.reply {
            self.reply = next;
            self.revs.reply += 1;
            self.revs.reader += 1;
        }
    }

    fn set_focus(&mut self, focus: Focus) {
        if let Selection::Reading { thread, .. } = &self.selection {
            let thread = thread.clone();
            self.set_selection(Selection::Reading { thread, focus });
        }
    }

    fn toggle_stack(&mut self, id: &'static str, fx: &mut Effects) {
        let mut open = self.route.open.clone();
        match open.iter().position(|s| *s == id) {
            Some(at) => {
                open.remove(at);
            }
            None => open.push(id),
        }
        let inside = matches!(self.cursor(), Some(Item::Thread(t)) if self.bundle_of(&t) == Some(id));
        self.route.open = open;
        // The same place with a bundle opened or closed: what's on screen stays until the
        // list with it lands.
        self.start_load(LoadKind::Buffer);
        if inside && !self.route.open.contains(&id) {
            let item = Item::Stack(id);
            fx.push(Effect::Reveal(item_key(&item)));
            self.set_selection(Selection::Cursor(item));
        }
    }

    fn point(&mut self, item: Item) {
        if self.cursor().as_ref() == Some(&item) {
            return;
        }
        self.set_selection(Selection::Cursor(item));
    }

    /// The pointer moved onto a row: that row is the cursor, as a key's move would make it, and
    /// hover shows again after the keys have been driving. Only a move's new point counts, so a
    /// row that slides under a still pointer (a scroll, mail arriving, an archive) doesn't take
    /// it; nor does the pointer move the cursor while a row is being dragged, and while the
    /// reader or a new message covers the list the list doesn't take it either. The column keeps
    /// the person it showed until this move has rested, so sweeping the pointer across rows
    /// doesn't flash names.
    fn hover(&mut self, item: Item, at: [f32; 2], now: f64) {
        if self.hover_at == Some(at) {
            return;
        }
        self.hover_at = Some(at);
        if self.keys_driving {
            self.keys_driving = false;
            self.revs.list += 1;
        }
        if self.list_shown() && self.overlay == Overlay::None && self.row_drag.is_none() {
            let shown = self.person();
            let here = match self.cursor() {
                Some(Item::Thread(key)) => Some(key),
                _ => None,
            };
            self.hovering = true;
            self.point(item);
            self.hovering = false;
            if self.open_key().is_none() {
                self.plan_ahead();
            }
            self.who.hold(shown, here, now);
            if !self.pointed {
                self.pointed = true;
                self.revs.list += 1;
            }
        }
    }

    fn move_cursor(&mut self, delta: i32, fx: &mut Effects) {
        // Reading a conversation that left the list elsewhere: J goes to the row that took its
        // place, K to the one before it.
        if let Some(gap) = self.gap.take()
            && let Some(at) = self.list.position(&gap)
        {
            let items = self.list.items();
            let i = items.iter().position(|x| *x == gap).unwrap_or(0);
            let _ = at;
            let to = if delta > 0 { Some(gap) } else { i.checked_sub(1).and_then(|j| items.get(j).cloned()) };
            if let Some(Item::Thread(k)) = to {
                let focus = match self.selection {
                    Selection::Reading { focus, .. } => focus,
                    _ => Focus::List,
                };
                self.set_selection(Selection::Reading { thread: k.clone(), focus });
                self.open_stepped(k.clone(), fx);
                fx.push(Effect::Reveal(item_key(&Item::Thread(k))));
                return;
            }
        }
        // Up from the first result goes back to the search field.
        if delta < 0
            && self.finder.as_ref().is_some_and(|f| !f.in_field && !f.query.trim().is_empty())
            && self.cursor().is_some_and(|c| self.cursor_items().first() == Some(&c))
            && !matches!(self.selection, Selection::Reading { focus: Focus::Reader, .. })
        {
            fx.extend(self.step_inner(Event::FindToField, 0.0));
            return;
        }
        // In Scheduled they move over the scheduled messages.
        if self.in_scheduled() && self.finder.is_none() {
            let n = self.scheduled().len();
            if n > 0 && !self.sched_open {
                self.sched_at = (self.sched_at() as i32 + delta).clamp(0, n as i32 - 1) as usize;
                self.sched_id = self.scheduled().get(self.sched_at).map(|s| s.id);
                self.revs.list += 1;
                fx.push(Effect::Reveal(format!("sched-row-{}", self.sched_at)));
            }
            return;
        }
        // In a conversation opened from Drafts they go on to the next draft's.
        if self.in_drafts()
            && self.finder.is_none()
            && let Selection::Reading { thread, .. } = &self.selection
        {
            let key_of = |d: &inbox_api::DraftRow| d.conversation.clone().map(|c| Key::new(d.account.clone(), c));
            let mut at = self.draft_open_at().unwrap_or(self.draft_at()) as i32;
            let open = thread.clone();
            while let Some(d) = usize::try_from(at + delta.signum()).ok().and_then(|n| self.draft_rows.get(n)) {
                at += delta.signum();
                if let Some(key) = key_of(d).filter(|k| *k != open) {
                    self.draft_at = at as usize;
                    self.set_selection(Selection::Reading { thread: key.clone(), focus: Focus::Reader });
                    self.open_stepped(key, fx);
                    fx.push(Effect::Focus(FocusTarget::Reader));
                    break;
                }
            }
            return;
        }
        // In Drafts the keys move over the drafts themselves.
        if self.in_drafts() && self.finder.is_none() {
            let n = self.draft_rows.len();
            if n > 0 {
                self.draft_at = (self.draft_at() as i32 + delta).clamp(0, n as i32 - 1) as usize;
                self.revs.list += 1;
                fx.push(Effect::Reveal(format!("draft-row-{}", self.draft_at)));
            }
            return;
        }
        let items = self.cursor_items();
        if items.is_empty() {
            return;
        }
        let at = self.cursor().and_then(|c| items.iter().position(|i| *i == c));
        let next = match at {
            None if delta > 0 => 0,
            None => items.len() - 1,
            Some(at) => (at as i64 + i64::from(delta)).clamp(0, items.len() as i64 - 1) as usize,
        };
        let item = items[next].clone();
        if delta != 0 {
            self.travel = delta.signum();
        }
        // Keep a row or two of room past the cursor in the direction it moves: revealing the row
        // two ahead scrolls just far enough for that, and never more.
        let ahead = (next as i64 + 2 * i64::from(delta.signum())).clamp(0, items.len() as i64 - 1) as usize;
        // From a view scrolled past the cursor, its row first (the two ahead would be all of it).
        let at_edge = self.list.position(&item).is_some_and(|p| if delta > 0 { p < self.visible.start + 2 } else { p + 3 > self.visible.end });
        fx.push(Effect::Reveal(item_key(if at_edge && self.finder.is_none() && !self.visible.is_empty() { &item } else { &items[ahead] })));
        let reading = match &self.selection {
            Selection::Reading { focus, .. } => Some(*focus),
            _ => None,
        };
        match (&item, reading) {
            // Reading steps to the next conversation and opens it; on the list the cursor moves
            // and the conversation beside it is a preview.
            (Item::Thread(key), Some(_)) => {
                let key = key.clone();
                self.set_selection(Selection::Reading { thread: key.clone(), focus: Focus::Reader });
                self.open_stepped(key, fx);
            }
            _ => self.set_selection(Selection::Cursor(item)),
        }
    }
    /// A conversation the keys stepped onto (J, K, the arrows, Space at a conversation's end):
    /// shown at once, and read once the keys have rested on it for `LAND_SECS` (5B1: a held key
    /// never reads the conversations it passes; Enter's open reads at once).
    fn open_stepped(&mut self, key: Key, fx: &mut Effects) {
        if self.reader.key.as_ref() == Some(&key) && !self.reader.held_open {
            self.open_reader(key, true);
            return;
        }
        // Its text is downloaded as for any open (the demo's engine reads what it opens, so the
        // demo previews); only the reading waits.
        let demo = self.is_demo(&key.account);
        self.stepping = true;
        self.open_reader(key, !demo);
        self.stepping = false;
        self.reader.held_open = true;
        fx.push(Effect::WakeAt(self.stepped_at + LAND_SECS + 0.02));
    }

    /// A key reached the window at `now` (the keys resting on a conversation reads it): when a
    /// stepped-onto conversation waits to be read, the time to look again.
    pub fn set_key_repeat(&mut self, _repeat: bool, now: f64) -> Option<f64> {
        self.key_at = now;
        self.reader.held_open.then_some(now + LAND_SECS + 0.02)
    }


    fn activate(&mut self, item: Item, _focus: Focus, fx: &mut Effects) {
        match item {
            Item::Stack(id) if self.shelved() => {
                self.toggle_stack(id, fx);
                self.set_selection(Selection::Cursor(Item::Stack(id)));
                fx.push(Effect::Focus(FocusTarget::List));
            }
            Item::More(id) => {
                let at = self.list.position(&Item::More(id));
                self.route.more = true;
                self.start_load(LoadKind::Buffer);
                self.landing = Some(at.map_or(Landing::First, Landing::At));
                fx.push(Effect::Focus(FocusTarget::List));
            }
            Item::Stack(id) => {
                self.route.stack = Some(id);
                self.route.all = false;
                self.navigate();
                self.set_selection(Selection::Empty);
                self.landing = Some(Landing::First);
                fx.push(Effect::Focus(FocusTarget::List));
            }
            Item::Thread(key) => {
                // A search that found what the person opened is worth keeping.
                if let Some(q) = self.finder.as_ref().map(|f| f.query.trim().to_owned()).filter(|q| !q.is_empty()) {
                    self.recent.retain(|r| *r != q);
                    self.recent.insert(0, q);
                    self.recent.truncate(6);
                    fx.push(Effect::SavePanes);
                }
                // Opened from the results, the keys are in them when it's left.
                if let Some(f) = &mut self.finder {
                    f.in_field = false;
                }
                let item = Item::Thread(key.clone());
                let beside = std::mem::take(&mut self.beside);
                if self.finder.is_none() && (beside || self.list.position(&item).is_none()) {
                    // Opened from one opened this way: back goes to the first one's row.
                    let from = match (&self.opened_from, self.open_key()) {
                        (Some((from, opened)), Some(open)) if open == opened => Some(from.clone()),
                        _ => self.cursor(),
                    };
                    self.opened_from = from.filter(|c| self.list.position(c).is_some()).map(|c| (c, key.clone()));
                } else {
                    self.opened_from = None;
                }
                let summary = self.summary(&key).cloned();
                self.set_selection(Selection::Reading { thread: key.clone(), focus: Focus::Reader });
                self.open_reader(key, true);
                self.reader.summary = summary.or(self.reader.summary.take());
                fx.push(Effect::Focus(FocusTarget::Reader));
            }
        }
    }

    fn back(&mut self, fx: &mut Effects) {
        if self.overlay != Overlay::None {
            fx.extend(self.step(Event::CloseOverlay, 0.0));
            return;
        }
        if self.reply != Reply::Closed {
            self.set_reply(Reply::Closed);
            fx.push(Effect::Focus(FocusTarget::Reader));
            return;
        }
        if self.sched_open() {
            self.sched_open = false;
            self.revs.list += 1;
            fx.push(Effect::Reveal(format!("sched-row-{}", self.sched_at())));
            fx.push(Effect::Focus(FocusTarget::List));
            return;
        }
        if let Selection::Reading { thread, .. } = self.selection.clone() {
            // Over Drafts: its row.
            if self.in_drafts() && let Some(n) = self.draft_open_at() {
                self.draft_at = n;
            }
            self.reader.was_open = false;
            self.reader.hold_open_until = None;
            let item = Item::Thread(thread);
            let item = match self.opened_from.take() {
                Some((from, opened)) if self.finder.is_none() && item == Item::Thread(opened.clone()) && self.list.position(&from).is_some() => from,
                _ => item,
            };
            fx.push(Effect::Reveal(item_key(&item)));
            self.set_selection(Selection::Cursor(item));
            self.plan_ahead();
            fx.push(Effect::Focus(FocusTarget::List));
            return;
        }
        // The attachment browser goes back to where it was opened (browse.rs).
        if self.browse.place.is_some() {
            fx.extend(self.browse_step(browse::Act::Back, 0.0));
            return;
        }
        if self.finder.is_some() {
            self.close_finder(fx);
            return;
        }
        if self.shelved() {
            let open = match self.cursor() {
                Some(Item::Thread(t)) => self.bundle_of(&t),
                Some(Item::Stack(s)) if self.route.open.contains(&s) => Some(s),
                _ => None,
            };
            if let Some(id) = open {
                self.toggle_stack(id, fx);
                let item = Item::Stack(id);
                fx.push(Effect::Reveal(item_key(&item)));
                self.set_selection(Selection::Cursor(item));
                fx.push(Effect::Focus(FocusTarget::List));
                return;
            }
        }
        if let Some(stack) = self.route.stack {
            self.route.stack = None;
            self.navigate();
            self.set_selection(Selection::Empty);
            self.landing = Some(Landing::On(Item::Stack(stack)));
            fx.push(Effect::Focus(FocusTarget::List));
        } else if self.route.all && !self.plain() {
            self.route.all = false;
            self.navigate();
            self.set_selection(Selection::Empty);
            fx.push(Effect::Focus(FocusTarget::List));
        } else if self.cursor_shown() {
            // Nothing else to go back from: the cursor's fill goes, as before the keys or the
            // pointer moved it (list.rs state_of). The cursor stays where it was for the next key;
            // the pointer's next move shows it again.
            self.keys_driving = false;
            self.pointed = false;
            self.revs.list += 1;
        }
    }

    fn archive(&mut self, now: f64, fx: &mut Effects) {
        match self.cursor() {
            Some(Item::Thread(key)) => self.remove_thread(key, Edit::Archive, now, fx),
            Some(Item::Stack(id)) => self.archive_stack(id, now, fx),
            Some(Item::More(_)) | None => {}
        }
    }

    /// The next row after the cursor that isn't `removed`, else the one before.
    fn next_after(&self, removed: &Item) -> Option<Item> {
        // While searching, the results are the list: what comes next is the next result.
        let items = self.cursor_items();
        let Some(at) = self.cursor().and_then(|c| items.iter().position(|i| *i == c)) else {
            // It left the list already (elsewhere): what came after it there.
            return self.gap.clone().filter(|g| self.finder.is_none() && g != removed && items.contains(g));
        };
        let keeps = |i: &Item| i != removed;
        items[at + 1..].iter().find(|i| keeps(i)).or_else(|| items[..at].iter().rev().find(|i| keeps(i))).cloned()
    }

    /// An action on a search result shows in the results at once, as it does in a list: a star or
    /// a read changes the row; a delete takes it out, and an archive does where search looks in
    /// a mailbox archive takes it out of. Undo puts it back where it was.
    fn edit_found(&mut self, target: &Target, edit: Edit) {
        let Target::Thread(key) = target else { return };
        let leaves = match edit {
            Edit::Trash => true,
            Edit::Archive => self.finder.as_ref().is_some_and(|f| !f.everywhere) && !self.archive_keeps_row(key),
            _ => false,
        };
        let Some((at, unread, split)) = self.finder.as_ref().and_then(|f| {
            let at = f.hits.iter().position(|h| h.row.key == *key)?;
            Some((at, f.hits[at].row.facts.unread, f.split.clone()))
        }) else {
            return;
        };
        // A split's tab counts the unread that match it: the one read or out of its place is
        // one less in this frame, as the engine's tabs' counts move, before the count asked
        // again confirms it.
        if let Some(id) = split {
            let delta = match edit {
                // Marked read when it was unread, or unread when it was read.
                Edit::Read(v) if v == unread => {
                    if v {
                        -1
                    } else {
                        1
                    }
                }
                _ if leaves && unread => -1,
                _ => 0,
            };
            if delta != 0 {
                self.split_count_moved(&id, delta);
            }
        }
        let Some(f) = &mut self.finder else { return };
        match edit {
            Edit::Star(v) => f.hits[at].row.facts.starred = v,
            Edit::Read(v) => f.hits[at].row.facts.unread = !v,
            _ if leaves => {
                let hit = f.hits.remove(at);
                f.gone.push((at, hit));
                f.total = f.total.saturating_sub(1);
            }
            _ => {}
        }
        self.revs.list += 1;
    }

    /// Undo of an action on a search result: the result back where it was.
    /// The server refused `op`: the other halves of the same action, taken back (sent, by
    /// UndoMail; not yet sent, dropped), and the action leaves Z's history. Whether there were
    /// any, and their conversations.
    fn undo_other_halves(&mut self, op: i64) -> (bool, Vec<Key>) {
        let Some(at) = self.history.iter().position(|u| u.undo == UndoRef::Ready(op) || u.group.contains(&UndoRef::Ready(op))) else { return (false, Vec::new()) };
        let others: Vec<UndoRef> = std::iter::once(&self.history[at].undo).chain(self.history[at].group.iter()).filter(|g| **g != UndoRef::Ready(op)).cloned().collect();
        if !others.iter().any(|g| matches!(g, UndoRef::Ready(_) | UndoRef::Pending(_))) {
            return (false, Vec::new());
        }
        self.history.remove(at);
        let mut keys = Vec::new();
        for g in others {
            match g {
                UndoRef::Ready(x) => {
                    keys.extend(self.op_keys.remove(&x).unwrap_or_default());
                    self.quiet_undos.insert(x);
                    self.undos.push_back(x);
                }
                UndoRef::Pending(x) => {
                    self.all_acts.retain(|a| a.0 != x);
                    self.local.retain(|e| e.act != x);
                    self.drop_undo(x);
                }
                _ => {}
            }
        }
        if let Notice::Shown { undo: UndoRef::Ready(x), .. } = &self.notice
            && *x == op
        {
            self.set_notice(Notice::None);
        }
        (true, keys)
    }

    /// Search's results taken out for `keys`, back where each was: the last out first.
    fn found_back(&mut self, keys: &[Key]) {
        let Some(f) = &mut self.finder else { return };
        let mut i = f.gone.len();
        while i > 0 {
            i -= 1;
            if keys.contains(&f.gone[i].1.row.key) {
                let (at, hit) = f.gone.remove(i);
                f.hits.insert(at.min(f.hits.len()), hit);
                f.total += 1;
            }
        }
        self.revs.list += 1;
    }

    fn unedit_found(&mut self, key: &Key) {
        let Some(f) = &mut self.finder else { return };
        if let Some(i) = f.gone.iter().rposition(|(_, h)| h.row.key == *key) {
            let (at, hit) = f.gone.remove(i);
            f.hits.insert(at.min(f.hits.len()), hit);
            f.total += 1;
            self.revs.list += 1;
        }
    }

    /// Whether archiving conversation `key` leaves it in the list in view: archive takes mail out
    /// of the inbox (and out of an IMAP folder, Spam or Trash), not out of Starred, All mail,
    /// Sent, Drafts or a Gmail label (a folder, over IMAP).
    fn archive_keeps_row(&self, key: &Key) -> bool {
        use dir::Role;
        match &self.route.scope {
            MailScope::Inboxes => false,
            MailScope::Starred => true,
            MailScope::Mailbox(id) => match self.dir.mailbox(id).map(|b| Role::of(&b.role)) {
                Some(Role::Starred | Role::All | Role::Sent | Role::Drafts) => true,
                // A reminder's conversation leaves its place with its reminder.
                Some(Role::Other) if self.in_reminders(key) => false,
                Some(Role::Other) => self.dir.account(&key.account).is_some_and(|a| a.info.kind == "google" || a.write_rights.archive_from.is_some()),
                _ => false,
            },
        }
    }

    /// Sends an action to the engine and shows its effect at once.
    fn edit(&mut self, target: Target, edit: Edit) -> u64 {
        // Its account's server is needed: one with a problem says so again (take_used_accounts).
        if let Target::Thread(key) = &target
            && !self.used_accounts.contains(&key.account)
        {
            self.used_accounts.push(key.account.clone());
        }
        // Marked unread by the person: that wins over a read an Open made of it.
        if let (Target::Thread(key), Edit::Read(false)) = (&target, edit) {
            self.open_reads.retain(|(k, _)| k != key);
        }
        self.act_seq += 1;
        let id = self.act_seq;
        let subject = match &target {
            Target::Thread(k) => self.summary(k).map(|s| s.facts.subject.clone()),
            Target::Stack(_) => None,
        };
        let stays = matches!(edit, Edit::Archive) && matches!(&target, Target::Thread(k) if self.archive_keeps_row(k));
        if let (Some(f), Target::Thread(k)) = (&mut self.finder, &target) {
            f.touched.insert(k.clone());
        }
        self.edit_found(&target, edit);
        if let Target::Thread(k) = &target
            && matches!(edit, Edit::Archive | Edit::Trash)
            && !stays
        {
            self.brief_done(k.clone());
        }
        let e = LocalEdit { act: id, target: target.clone(), edit, revision: self.list.revision, answered: false, answered_at: 0.0, op: None, stays };
        self.list.apply(&e);
        if matches!(e.edit, Edit::Archive | Edit::Trash)
            && !e.stays
            && let Target::Thread(ref k) = e.target
        {
            self.cache_drop_key(k);
        }
        self.local.push(e);
        self.revs.list += 1;
        self.revs.reader += 1;
        let mail = self.mail_action(&target, edit_action(edit));
        self.acts.push_back(Act { id, target, edit, mail, until: None, subject, retried: 0 });
        id
    }

    /// An account's own mail changes on its server (the demo's changes stay on this computer):
    /// the action with the scope it was made in.
    fn mail_action(&self, target: &Target, action: MailAction) -> Option<(String, MailAction)> {
        let Target::Thread(key) = target else { return None };
        if self.dir.account(&key.account).is_none_or(|a| a.info.kind == "synthetic") {
            return None;
        }
        let scope = match &self.route.scope {
            MailScope::Inboxes => "@inboxes".to_owned(),
            MailScope::Starred => "@starred".to_owned(),
            // A conversation opened from Drafts is all of it, not the draft alone.
            MailScope::Mailbox(_) if self.in_drafts() && !self.list_shown() => {
                let inbox = self.inbox_box(&key.account).is_some_and(|i| self.summary(key).is_none_or(|s| s.mailboxes.is_empty() || s.mailboxes.contains(&i)));
                if inbox { "@inboxes".to_owned() } else { "@live".to_owned() }
            }
            MailScope::Mailbox(id) => id.as_str().to_owned(),
        };
        Some((scope, action))
    }

    /// A change only an account's server makes (a label, a folder), with no edit shown ahead
    /// of it but the row leaving when it moves out of what's on screen.
    fn server_change(&mut self, action: MailAction, now: f64, fx: &mut Effects) {
        let Some(key) = self.cursor().and_then(|i| if let Item::Thread(k) = i { Some(k) } else { None }) else { return };
        let Some(mail) = self.mail_action(&Target::Thread(key.clone()), action.clone()) else { return };
        // Its glyph: a folder for a move, a tag for a label, the archive box for the rest.
        let kind = match &action {
            MailAction::Move { .. } => NoticeKind::Moved,
            MailAction::Label { collection, .. } if !self.dir.boxes.iter().any(|b| b.id == *collection && dir::Role::of(&b.role) == dir::Role::Inbox) => NoticeKind::Labeled,
            _ => NoticeKind::Archived,
        };
        let (text, leaves) = match &action {
            MailAction::Label { collection, apply } => {
                let name = self.dir.boxes.iter().find(|b| b.id == *collection).map_or("label", |b| b.name.as_str()).to_owned();
                let inbox = self.dir.boxes.iter().any(|b| b.id == *collection && dir::Role::of(&b.role) == dir::Role::Inbox);
                (if *apply && inbox { "Moved to Inbox".to_owned() } else if *apply { format!("Labeled {name}") } else { format!("Removed {name}") }, *apply && inbox && self.in_trash(&key) || !apply && matches!(&self.route.scope, MailScope::Mailbox(id) if id.as_str() == collection))
            }
            // A special folder by its plain name ("Moved to Inbox"); one gone from the directory
            // in the account's own word.
            MailAction::Move { collection } => (format!("Moved to {}", self.dir.boxes.iter().find(|b| b.id == *collection).map_or_else(|| crate::words::moved_elsewhere(self.dir.folders(&key.account)).to_owned(), |b| if dir::Role::of(&b.role) == dir::Role::Other { b.leaf.clone() } else { nav_name(b).to_owned() })), true),
            MailAction::Spam(true) => (crate::words::MARKED_SPAM.to_owned(), true),
            MailAction::Spam(false) => ("Moved to Inbox".to_owned(), true),
            _ => return,
        };
        if leaves {
            // Leaving what's on screen looks like archiving here; spam leaves wherever it was
            // (Starred, All mail, results), as a delete does.
            let shown = if matches!(action, MailAction::Spam(true)) { Edit::Trash } else { Edit::Archive };
            let before = self.selection.clone();
            let subject = self.summary(&key).map(|s| s.facts.subject.clone());
            let next = self.next_after(&Item::Thread(key.clone()));
            let id = self.edit(Target::Thread(key.clone()), shown);
            if let Some(a) = self.acts.iter_mut().find(|a| a.id == id) {
                a.mail = Some(mail);
            }
            let item = Item::Thread(key);
            if self.cursor().as_ref() == Some(&item) {
                self.advance(next, now, fx);
            }
            self.show_notice(kind, text, subject, UndoRef::Pending(id), now, fx);
            if let Notice::Shown { selection, .. } = &mut self.notice {
                *selection = before.clone();
            }
            if let Some(u) = self.history.last_mut() {
                u.selection = before;
            }
        } else {
            self.act_seq += 1;
            let id = self.act_seq;
            let subject = self.summary(&key).map(|s| s.facts.subject.clone());
            self.acts.push_back(Act { id, target: Target::Thread(key.clone()), edit: Edit::Star(false), mail: Some(mail), until: None, subject: subject.clone(), retried: 0 });
            self.show_notice(kind, text, subject, UndoRef::Pending(id), now, fx);
        }
    }

    /// Opening a conversation reads it, once its messages are on screen (not a preview, not
    /// one fetched ahead): one undoable change with no notice. "Mark as unread" while it's open
    /// keeps it unread, since this runs once per open. One place, so it can become a setting.
    fn read_on_open(&mut self) {
        let Some(key) = self.open_key().cloned() else { return };
        if self.reader.key.as_ref() != Some(&key) || self.reader.read_marked || self.reader.held_open {
            return;
        }
        self.reader.read_marked = true;
        let rights = self.rights(&key);
        // The demo's Open marks it; a read-only account isn't asked to allow changes for this.
        if self.mail_action(&Target::Thread(key.clone()), MailAction::Read(true)).is_none() || rights.upgrade || !rights.read {
            return;
        }
        if self.summary(&key).is_some_and(|s| s.facts.unread) {
            self.edit(Target::Thread(key), Edit::Read(true));
        }
    }

    /// A change's receipt: once every message has its answer, the change is done; if the
    /// server turned any down, the row has already come back and one line says so.
    fn receipt(&mut self, op: i64, jobs: &[MailReceipt], now: f64, fx: &mut Effects) {
        if std::env::var_os("INBOX_METRICS").is_some() {
            // Counts by state: the whole list (2,250 for a whole mailbox) took 35 ms a frame to print.
            let mut by: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
            for j in jobs {
                *by.entry(j.state.as_str()).or_default() += 1;
            }
            eprintln!("inbox: change {op}: {by:?}");
        }
        let Some(at) = self.mail_ops.iter().position(|m| m.op == op) else { return };
        let active = |s: &str| matches!(s, "queued" | "sending" | "uncertain" | "waiting" | "accepted");
        // Conversations, not messages (a job is a message): "Sending 2,400 changes" counts what
        // the person picked.
        let mut seen = std::collections::HashSet::new();
        let mut waiting: HashMap<String, usize> = HashMap::new();
        for j in jobs.iter().filter(|j| active(&j.state)) {
            if seen.insert((j.a.as_str(), j.thread.as_str())) {
                *waiting.entry(j.a.clone()).or_default() += 1;
            }
        }
        if waiting != self.mail_ops[at].waiting {
            self.mail_ops[at].waiting = waiting;
            self.revs.dir += 1;
        }
        if jobs.iter().any(|j| active(&j.state)) {
            // Still on its way: look again when the account changes, and move on to the next.
            let m = self.mail_ops.remove(at);
            self.mail_ops.push(m);
            return;
        }
        let m = self.mail_ops.remove(at);
        self.want_receipts = !self.mail_ops.is_empty();
        // A bundle's parts looked at again (7W8) are no whole-mailbox change to save.
        if m.account.is_empty() && !self.parts_wait.contains(&op) {
            fx.push(Effect::SavePanes);
        }
        let failed = |j: &&MailReceipt| matches!(j.state.as_str(), "conflict" | "gone" | "rejected" | "failed") || j.state.starts_with("disabled");
        // The engine's summary says it whole: an undo always (what came back), a bulk action
        // always, by its parts: this receipt is its first account's alone, and another account's
        // server may have turned its part down (7W8).
        if let Some(sum) = m.sum
            && (sum == Sum::Undo || matches!(sum, Sum::Bulk { .. }) || jobs.iter().any(|j| failed(&j)))
        {
            // Looked at again for the other accounts' parts: this first part was handled before.
            let again = self.parts_wait.remove(&op);
            if again {
                self.want_sums.push((op, sum));
                self.sum_verbs.insert(op, m.verb);
                return;
            }
            if matches!(sum, Sum::Bulk { .. }) && jobs.iter().any(|j| failed(&j)) {
                // The server refused it after the action's other half was sent (a Gmail move is a
                // label and a taking off): that half is taken back, so nothing is left half
                // moved; and with none of it done, search's results come back where they were.
                // Only when none of it went (a refusal of the whole half): with some of it done the
                // other half stays, and the summary says what didn't happen.
                let (halved, other_keys) = if jobs.iter().any(|j| matches!(j.state.as_str(), "applied" | "satisfied")) { (false, Vec::new()) } else { self.undo_other_halves(op) };
                if halved {
                    self.halved.insert(op);
                }
                if halved || !jobs.iter().any(|j| j.state == "applied") {
                    let mut keys = self.op_keys.remove(&op).unwrap_or_default();
                    keys.extend(other_keys);
                    self.found_back(&keys);
                }
            }
            self.want_sums.push((op, sum));
            self.sum_verbs.insert(op, m.verb);
            // What the first failed message says, if the summary can't be had.
            if let Some(j) = jobs.iter().find(|j| failed(j)) {
                let why = match j.reason {
                    Some(inbox_api::ActionFailure::UndoConflict) => "It changed on the server since, so it was left as it is now.",
                    Some(inbox_api::ActionFailure::StateConflict) => "It had already changed on the server.",
                    _ => "The server didn't accept it.",
                };
                self.sum_fallback.insert(op, format!("Couldn't {}. {why}", m.verb));
            }
            if jobs.iter().any(|j| failed(&j)) && self.load.is_none() {
                self.start_load(LoadKind::Buffer);
            }
            return;
        }
        if let Some(j) = jobs.iter().find(failed) {
            // The engine says why: the server turned the change down, or the message changed on
            // the server since (an undo that would overwrite someone else's change).
            let why = match (j.reason, j.state.as_str()) {
                (Some(inbox_api::ActionFailure::UndoConflict), _) => "It changed on the server since, so it was left as it is now.",
                (Some(inbox_api::ActionFailure::StateConflict), _) => "It had already changed on the server.",
                (Some(inbox_api::ActionFailure::ServerRejected), _) => "The server didn't accept it.",
                (None, "gone") => "It's no longer on the server.",
                _ => "The server didn't accept it.",
            };
            let what = if j.reason == Some(inbox_api::ActionFailure::UndoConflict) { format!("Couldn't undo {}", m.verb) } else { format!("Couldn't {}", m.verb) };
            self.show_refusal(op, format!("{what}. {why}"), m.subject, now, fx);
            if self.load.is_none() {
                self.start_load(LoadKind::Buffer);
            }
        }
    }

    /// Whole-mailbox changes still on their way to a server, by operation: kept between runs.
    pub fn ops_waiting(&self) -> Vec<i64> {
        // (Kept per profile by the app: store::Frame.ops_following.)
        self.mail_ops.iter().filter(|m| m.account.is_empty()).map(|m| m.op).collect()
    }

    /// At launch: the operations an earlier run was still sending, followed again.
    pub fn follow_ops(&mut self, ops: &[i64]) {
        for op in ops {
            if !self.mail_ops.iter().any(|m| m.op == *op) {
                self.mail_ops.push(MailOp { op: *op, account: String::new(), verb: "change", subject: None, label: None, waiting: HashMap::new(), sum: None });
                self.mail_op_ids.push(*op);
            }
        }
        self.want_receipts = !self.mail_ops.is_empty();
    }

    /// A mail action not yet recorded by the engine (quitting waits for it: the engine drops
    /// work still queued when it stops).
    pub fn actions_on_the_way(&self) -> bool {
        !self.all_acts.is_empty() || self.act_busy || !self.acts.is_empty()
    }

    fn allowed(&self, key: &Key, edit: Edit) -> bool {
        let r = self.rights(key);
        match edit {
            Edit::Read(_) => r.read,
            Edit::Star(_) => r.star,
            Edit::Archive => r.archive,
            Edit::Trash => r.trash,
        }
    }

    /// A star on or off: like every action the session makes, it says so and Z takes it back
    /// (2W4).
    fn toggle_star(&mut self, key: Key, now: f64, fx: &mut Effects) {
        if let Some(starred) = self.summary(&key).map(|s| s.facts.starred)
            && self.allowed(&key, Edit::Star(!starred))
        {
            let subject = self.summary(&key).map(|s| s.facts.subject.clone());
            let id = self.edit(Target::Thread(key), Edit::Star(!starred));
            self.show_notice(NoticeKind::Starred, (if starred { "Unstarred" } else { "Starred" }).to_owned(), subject, UndoRef::Pending(id), now, fx);
        }
    }

    /// Marked read (`read`) or unread, with a notice and Undo like every action.
    fn mark(&mut self, key: Key, read: bool, now: f64, fx: &mut Effects) {
        if !self.allowed(&key, Edit::Read(read)) {
            return;
        }
        // The person decided for the open conversation: no read-on-rest or open undoes it.
        if self.reader.key.as_ref() == Some(&key) {
            self.reader.read_marked = true;
            self.reader.held_open = false;
        }
        let subject = self.summary(&key).map(|s| s.facts.subject.clone());
        let id = self.edit(Target::Thread(key), Edit::Read(read));
        self.show_notice(NoticeKind::Marked, (if read { "Marked read" } else { "Marked unread" }).to_owned(), subject, UndoRef::Pending(id), now, fx);
    }

    /// The cursor's conversation left the list: on to `next`. Reading goes on reading (the next
    /// conversation opens in its place, read once the keys rest on it); the list keeps the list.
    fn advance(&mut self, next: Option<Item>, now: f64, fx: &mut Effects) {
        self.placed_at = now;
        if matches!(self.landing, Some(Landing::On(_))) {
            self.landing = None;
        }
        if let Some(item) = &next {
            fx.push(Effect::Reveal(item_key(item)));
        }
        match (&self.selection, next) {
            (Selection::Reading { .. }, Some(Item::Thread(key))) => {
                self.stepped_at = now;
                self.set_selection(Selection::Reading { thread: key.clone(), focus: Focus::Reader });
                self.open_stepped(key, fx);
                fx.push(Effect::Focus(FocusTarget::Reader));
            }
            (_, next) => {
                self.set_selection(next.map_or(Selection::Empty, Selection::Cursor));
                fx.push(Effect::Focus(FocusTarget::List));
            }
        }
    }

    /// Out of the inbox until `until`, as an archive is, with the time it comes back.
    fn remind(&mut self, key: Key, until: i64, now: f64, fx: &mut Effects) {
        if !self.can_remind(&key) {
            return;
        }
        // Already waiting: its time changes, and it stays where it is.
        if self.in_reminders(&key) {
            let subject = self.summary(&key).map(|s| s.facts.subject.clone());
            self.wake(&key);
            self.snooze_act(&key, until);
            self.show_notice(NoticeKind::Reminded, crate::words::reminder_set(&self.clock.when(until)), subject, UndoRef::None, now, fx);
            return;
        }
        self.remove_thread(key, Edit::Archive, now, fx);
        let words = crate::words::reminder_set(&self.clock.when(until));
        if let Some(a) = self.acts.back_mut() {
            a.until = Some(until);
        }
        if let Notice::Shown { text, kind, .. } = &mut self.notice {
            *text = words.clone();
            *kind = NoticeKind::Reminded;
            self.revs.notice += 1;
        }
        if let Some(u) = self.history.last_mut() {
            u.text = words;
            // Its redo would be an archive.
            u.again = None;
        }
    }

    /// A reminder's conversation back in its inbox now (what's done with it next is done there).
    fn wake(&mut self, key: &Key) {
        self.snooze_act(key, WAKE);
    }

    fn snooze_act(&mut self, key: &Key, until: i64) {
        self.act_seq += 1;
        let subject = self.summary(key).map(|s| s.facts.subject.clone());
        let mail = Some(("@inboxes".to_owned(), MailAction::Archive));
        self.acts.push_back(Act { id: self.act_seq, target: Target::Thread(key.clone()), edit: Edit::Star(false), mail, until: Some(until), subject, retried: 0 });
    }

    fn remove_thread(&mut self, key: Key, edit: Edit, now: f64, fx: &mut Effects) {
        if !self.allowed(&key, edit) {
            return;
        }
        // Out of Reminders, the reminder goes with it: from the inbox it's done or deleted.
        let waiting = matches!(edit, Edit::Archive | Edit::Trash) && self.in_reminders(&key);
        if waiting {
            self.wake(&key);
        }
        let subject = self.summary(&key).map(|s| s.facts.subject.clone());
        let item = Item::Thread(key.clone());
        let before = self.selection.clone();
        let on_cursor = self.cursor().as_ref() == Some(&item);
        let next = if on_cursor { self.next_after(&item) } else { None };
        let wait = matches!(edit, Edit::Archive) && self.archive_keeps_row(&key);
        let id = self.edit(Target::Thread(key), edit);
        if waiting && let Some((scope, _)) = self.acts.back_mut().and_then(|a| a.mail.as_mut()) {
            *scope = "@inboxes".to_owned();
        }
        // The cursor moves only when its row leaves the list (archiving in Starred keeps a
        // starred conversation listed: R5).
        let cursor_removed = on_cursor && !self.list.items().contains(&item);
        if cursor_removed {
            self.advance(next, now, fx);
        }
        let (text, kind) = match edit {
            Edit::Trash => ("Deleted", NoticeKind::Deleted),
            _ => (crate::words::MARKED_DONE, NoticeKind::Archived),
        };
        if wait {
            self.deferred.push((id, kind, text.to_owned(), subject, before));
            return;
        }
        self.show_notice(kind, text.to_owned(), subject, UndoRef::Pending(id), now, fx);
        if let Notice::Shown { selection, .. } = &mut self.notice {
            *selection = before.clone();
        }
        // Z brings the cursor back to what it brings back (3R2).
        if let Some(u) = self.history.last_mut() {
            u.selection = before;
        }
    }

    fn archive_stack(&mut self, id: &'static str, now: f64, fx: &mut Effects) {
        let Some(stack) = self.list.stack(id) else { return };
        if !stack.archivable {
            return;
        }
        let (n, name) = (stack.count.total, stack.name);
        let before = self.selection.clone();
        let item = Item::Stack(id);
        let moves = match self.cursor() {
            Some(Item::Stack(s)) => s == id,
            Some(Item::Thread(t)) => self.bundle_of(&t) == Some(id),
            _ => false,
        };
        let next = if moves { self.next_after(&item) } else { None };
        let act = self.edit(Target::Stack(id), Edit::Archive);
        self.route.open.retain(|s| *s != id);
        if moves {
            if let Some(item) = &next {
                fx.push(Effect::Reveal(item_key(item)));
            }
            self.set_selection(next.map_or(Selection::Empty, Selection::Cursor));
        }
        self.show_notice(NoticeKind::Archived, format!("Marked done: {n} from {name}"), None, UndoRef::Pending(act), now, fx);
        if let Notice::Shown { selection, .. } = &mut self.notice {
            *selection = before.clone();
        }
        // Z brings the cursor back to what it brings back (3R2).
        if let Some(u) = self.history.last_mut() {
            u.selection = before;
        }
    }

    fn toggle_read(&mut self, now: f64, fx: &mut Effects) {
        let Some(Item::Thread(key)) = self.cursor() else { return };
        let Some(was_unread) = self.summary(&key).map(|s| s.facts.unread) else { return };
        if !self.allowed(&key, Edit::Read(was_unread)) {
            return;
        }
        self.mark(key.clone(), was_unread, now, fx);
        if !was_unread && matches!(self.selection, Selection::Reading { .. }) {
            let item = Item::Thread(key);
            fx.push(Effect::Reveal(item_key(&item)));
            self.set_selection(Selection::Cursor(item));
            fx.push(Effect::Focus(FocusTarget::List));
        }
    }

    /// A notice for the usual time: one whose Undo the engine keeps for `UNDO_SECS`, a hold's
    /// (a message waiting to send, a discarded draft) for `NOTICE_SECS`, one without for
    /// `PLAIN_SECS`.
    fn show_notice(&mut self, kind: NoticeKind, text: String, subject: Option<String>, undo: UndoRef, now: f64, fx: &mut Effects) {
        let secs = match undo {
            UndoRef::None | UndoRef::Retry(_) | UndoRef::SignIn(_) => PLAIN_SECS,
            UndoRef::Send(_) | UndoRef::Discard | UndoRef::DiscardQuiet => NOTICE_SECS,
            _ => UNDO_SECS,
        };
        self.show_notice_for(kind, text, subject, undo, secs, now, fx);
    }

    /// A problem that lasts (`NoticeKind::Trouble`): an account's (its action, `UndoRef::Retry`
    /// or `SignIn`) or the Mac being offline (`UndoRef::None`). In the words its account's line
    /// says (`parts::accounts::trouble_words`). The app decides when (`app::tend_troubles`).
    pub fn trouble_notice(&mut self, text: String, undo: UndoRef, now: f64) -> Effects {
        let mut fx = Effects::new();
        self.show_notice_for(NoticeKind::Trouble, text, None, undo, TROUBLE_SECS, now, &mut fx);
        fx
    }

    /// The problem is over (the account syncs again, the Mac is back online; `None`: offline):
    /// its notice, up or waiting, goes with it.
    pub fn trouble_gone(&mut self, account: Option<&str>, now: f64) -> Effects {
        let mut fx = Effects::new();
        let its = |kind: &NoticeKind, undo: &UndoRef| {
            *kind == NoticeKind::Trouble
                && match (undo, account) {
                    (UndoRef::Retry(a) | UndoRef::SignIn(a), Some(id)) => a == id,
                    (UndoRef::None, None) => true,
                    _ => false,
                }
        };
        let before = self.waiting.len();
        self.waiting.retain(|(_, w)| !its(&w.kind, &w.undo));
        if self.waiting.len() != before {
            self.revs.notice += 1;
        }
        if matches!(&self.notice, Notice::Shown { kind, undo, .. } if its(kind, undo)) {
            self.dismiss_notice(now, &mut fx);
        }
        fx
    }

    /// The accounts the person's actions needed since the app last asked (an archive, a star, a
    /// read, a move): one with a problem says so again (`app::tend_troubles`).
    pub fn take_used_accounts(&mut self) -> Vec<String> {
        std::mem::take(&mut self.used_accounts)
    }

    /// A notice that stays `secs` (a send's stays its hold).
    #[allow(clippy::too_many_arguments)]
    fn show_notice_for(&mut self, kind: NoticeKind, text: String, subject: Option<String>, undo: UndoRef, secs: f64, now: f64, fx: &mut Effects) {
        let due = now + secs;
        // A held undo this one replaces goes into the history first, so Z reaches this newer
        // action before it.
        let late = !self.notice_own && (self.notice_late || matches!(kind, NoticeKind::Info | NoticeKind::Elsewhere | NoticeKind::Trouble));
        let class = if kind == NoticeKind::Trouble { NoticeClass::Trouble } else if late { NoticeClass::Later } else { NoticeClass::Own };
        if !self.holds_back(late, class, &undo, now) {
            self.retire_held(&undo, now);
        }
        // An action already in the history (a late notice about it, offering its Undo again) isn't
        // put there a second time.
        let known = matches!(undo, UndoRef::Ready(_)) && self.history.iter().any(|u| u.undo == undo || u.group.contains(&undo));
        if matches!(undo, UndoRef::Pending(_) | UndoRef::Ready(_) | UndoRef::Label(_) | UndoRef::Split(_)) && !known {
            let (again, local) = match undo {
                UndoRef::Pending(id) => (self.acts.iter().find(|a| a.id == id).cloned(), self.local.iter().any(|e| e.act == id)),
                _ => (None, false),
            };
            if !self.redoing {
                self.redone.clear();
            }
            let act = match undo {
                UndoRef::Pending(id) => Some(id),
                _ => None,
            };
            self.history.push(Undoable { undo: undo.clone(), again, quiet: None, local, text: text.clone(), subject: subject.clone(), selection: self.selection.clone(), scope: self.route.scope.clone(), group: Vec::new(), bulk: None, act, until: None });
            if self.history.len() > UNDO_DEPTH {
                self.history.remove(0);
            }
        }
        let held = matches!(undo, UndoRef::Send(_) | UndoRef::Discard | UndoRef::DiscardQuiet | UndoRef::Removal);
        let own = std::mem::take(&mut self.notice_own);
        self.present(Waiting { kind, text, subject, undo, secs, until: held.then_some(due), own }, self.notice_late, now, fx);
    }

    /// Puts a notice up, or keeps it waiting (the rule in docs/style.md, "Notices"). One is up
    /// at a time, and each has a class (`NoticeClass`): what the person did, what came back
    /// later or from elsewhere, a problem that lasts.
    /// - A newer one takes the place of one of its own class, up or waiting.
    /// - The person's own always shows at once; one of another class it displaces, with time
    ///   left, waits to come back.
    /// - One of another class than the one up waits for its turn (one of each class waits), and
    ///   so does anything the person didn't cause while a notice's Undo is up; the one up counts
    ///   them.
    /// - Under a sheet (Settings, Add account, "Delete label?") or the drawer every notice waits.
    /// - One that replaces a notice whose undo lives only in it (a message in its hold, a
    ///   discarded draft) moves that undo into Z's history, good until its time was up.
    fn present(&mut self, n: Waiting, late: bool, now: f64, fx: &mut Effects) {
        let n = Waiting { subject: n.subject.map(|s| if s.trim().is_empty() { s } else { crate::words::subject(&s) }), ..n };
        let late = !n.own && (late || matches!(n.kind, NoticeKind::Info | NoticeKind::Elsewhere | NoticeKind::Trouble));
        let class = n.class(late);
        if self.holds_back(late, class, &n.undo, now) {
            let at = match &self.notice {
                Notice::Shown { due, .. } if *due > now => *due,
                _ => now + 0.5,
            };
            // The one it displaces from its class's place in the queue keeps its undo (a hold)
            // in Z's history.
            if let Some(i) = self.waiting.iter().position(|(c, _)| *c == class) {
                let (_, old) = self.waiting.remove(i);
                self.retire_waiting(old, now, fx);
            }
            self.waiting.push((class, n));
            self.revs.notice += 1;
            fx.push(Effect::WakeAt(at));
            return;
        }
        self.show_now(class, n, now, fx);
    }

    /// Puts `n` up now, of `class` (its place is free, or it's the person's own).
    fn show_now(&mut self, class: NoticeClass, n: Waiting, now: f64, fx: &mut Effects) {
        // The person's own displaces one of another class still up: it waits to come back.
        if let Notice::Shown { kind, text, subject, undo, due, secs, .. } = &self.notice
            && class != self.notice_class
            && now < *due
            && !self.waiting.iter().any(|(c, _)| *c == self.notice_class)
            && !matches!(undo, UndoRef::Send(_) | UndoRef::Discard | UndoRef::DiscardQuiet | UndoRef::Removal)
        {
            let back = Waiting { kind: *kind, text: text.clone(), subject: subject.clone(), undo: undo.clone(), secs: *secs, until: None, own: false };
            self.waiting.insert(0, (self.notice_class, back));
        }
        // A newer one of a class that was waiting takes its place there too.
        self.waiting.retain(|(c, _)| *c != class);
        self.retire_held(&n.undo, now);
        self.seq += 1;
        // A hold shows for what's left of it, not afresh.
        let secs = n.until.map_or(n.secs, |t| (t - now).max(0.5));
        let n = Waiting { secs, ..n };
        let due = now + n.secs;
        self.notice_class = class;
        self.set_notice(Notice::Shown { id: self.seq, kind: n.kind, text: n.text, subject: n.subject, undo: n.undo, selection: self.selection.clone(), due, secs: n.secs });
        // Under the pointer or the keys as it comes, its time stands still from the start.
        self.notice_paused = (self.notice_hovered || self.notice_focused).then_some(now).filter(|_| !self.notice_deadline());
        fx.push(Effect::WakeAt(due));
    }

    /// Whether a notice raised now waits: under a sheet, or (`late`) behind a notice whose
    /// Undo is still up (unless it's that same undo's own news, a send's progress).
    fn holds_back(&self, late: bool, class: NoticeClass, next: &UndoRef, now: f64) -> bool {
        let sheet = self.notice_covered();
        let up = matches!(&self.notice, Notice::Shown { due, .. } if now < *due);
        let live_undo = matches!(&self.notice, Notice::Shown { undo, due, .. } if now < *due && !matches!(undo, UndoRef::None | UndoRef::GoOn(_) | UndoRef::Retry(_) | UndoRef::SignIn(_)) && undo != next);
        sheet || (late && live_undo) || (late && up && class != self.notice_class)
    }

    /// A sheet (Settings, Add account, "Delete label?", a rule, the shortcuts), the drawer or the
    /// command menu is over the window: notices wait for it to close, and none is drawn over it
    /// (one drew over the menu's last rows in a short window).
    pub fn notice_covered(&self) -> bool {
        matches!(self.overlay, Overlay::Settings | Overlay::AddAccount { .. } | Overlay::DeleteLabel { .. } | Overlay::Rule { .. } | Overlay::Shortcuts | Overlay::Switcher { .. } | Overlay::Commands { .. })
    }

    /// The notice up runs to a deadline of its own (a message in its hold, a draft discarded, an
    /// account being removed): its time is the hold's and never stands still.
    fn notice_deadline(&self) -> bool {
        matches!(&self.notice, Notice::Shown { undo: UndoRef::Send(_) | UndoRef::Discard | UndoRef::DiscardQuiet | UndoRef::Removal, .. })
    }

    /// How many notices wait behind the one up.
    pub fn notices_waiting(&self) -> usize {
        let now = self.last_now;
        self.waiting.iter().filter(|(_, w)| w.until.is_none_or(|t| now < t)).count()
    }

    /// The notice up's time: (its id, how long it stays in all, when it goes, since when it has
    /// stood still). The bar along its foot shows what's left.
    pub fn notice_time(&self) -> Option<(u64, f64, f64, Option<f64>)> {
        match &self.notice {
            Notice::Shown { id, due, secs, .. } => Some((*id, *secs, *due, self.notice_paused)),
            Notice::None => None,
        }
    }

    /// The pointer came onto the notice or left it (`hovered`), or the keys came to its button or
    /// left (`focused`): its time stands still while either is there, and goes on from where it
    /// stood after. A hold's notice (`notice_deadline`) runs on: its time is when the message goes.
    pub fn hold_notice(&mut self, hovered: Option<bool>, focused: Option<bool>, now: f64) -> Effects {
        let mut fx = Effects::new();
        if let Some(h) = hovered {
            self.notice_hovered = h;
        }
        if let Some(f) = focused {
            self.notice_focused = f;
        }
        let held = self.notice_hovered || self.notice_focused;
        let deadline = self.notice_deadline();
        match (&mut self.notice, self.notice_paused) {
            (Notice::Shown { .. }, None) if held && !deadline => {
                self.notice_paused = Some(now);
                self.revs.notice += 1;
            }
            (Notice::Shown { due, .. }, Some(since)) if !held => {
                *due += (now - since).max(0.0);
                let at = *due;
                self.notice_paused = None;
                self.revs.notice += 1;
                fx.push(Effect::WakeAt(at));
            }
            (Notice::None, Some(_)) => self.notice_paused = None,
            _ => {}
        }
        fx
    }

    /// The notice up goes (Esc, or its button pressed), and the next waiting takes its place.
    fn dismiss_notice(&mut self, now: f64, fx: &mut Effects) {
        if matches!(self.notice, Notice::None) {
            return;
        }
        self.notice_gone();
        self.flush_waiting(false, now, fx);
    }

    /// The notice went: taken down, or its time up. The pointer that was over it gets no leave
    /// when it goes (its sheet is gone), so the next isn't held for it; one that comes under a
    /// pointer still there is told so as it comes.
    fn notice_gone(&mut self) {
        self.set_notice(Notice::None);
        self.notice_paused = None;
        self.notice_hovered = false;
    }

    /// A waiting notice that won't show (displaced, or its hold over): a hold's undo still goes
    /// into Z's history while it's good.
    fn retire_waiting(&mut self, w: Waiting, now: f64, fx: &mut Effects) {
        if let (Some(until), UndoRef::Send(_) | UndoRef::Discard | UndoRef::DiscardQuiet | UndoRef::Removal) = (w.until, &w.undo)
            && now < until
            && !self.history.iter().any(|u| u.undo == w.undo)
        {
            self.history.push(Undoable { undo: w.undo, again: None, quiet: None, local: false, text: w.text, subject: w.subject, selection: self.selection.clone(), scope: self.route.scope.clone(), group: Vec::new(), bulk: None, act: None, until: Some(until) });
            if self.history.len() > UNDO_DEPTH {
                self.history.remove(0);
            }
            fx.push(Effect::WakeAt(until));
        }
    }

    /// The notice up holds an undo that lives only in it (a message in its hold, a discarded
    /// draft) and `next` takes its place: that undo goes into Z's history, good until its time
    /// was up. Once per notice.
    fn retire_held(&mut self, next: &UndoRef, now: f64) {
        if let Notice::Shown { id, undo: held @ (UndoRef::Send(_) | UndoRef::Discard | UndoRef::DiscardQuiet | UndoRef::Removal), due, text, subject, selection, .. } = &self.notice
            && now < *due
            && held != next
            && self.retired != Some(*id)
            && !self.history.iter().any(|u| u.undo == *held)
        {
            self.retired = Some(*id);
            let entry = Undoable { undo: held.clone(), again: None, quiet: None, local: false, text: text.clone(), subject: subject.clone(), selection: selection.clone(), scope: self.route.scope.clone(), group: Vec::new(), bulk: None, act: None, until: Some(*due) };
            // Below the newer action's own entry when it's already on top (it waited under a
            // sheet, or was recorded just before): Z reaches the newer one first.
            let top_is_next = self.history.last().is_some_and(|u| u.undo == *next && !matches!(next, UndoRef::None));
            if top_is_next {
                let at = self.history.len() - 1;
                self.history.insert(at, entry);
            } else {
                self.history.push(entry);
            }
            if self.history.len() > UNDO_DEPTH {
                self.history.remove(0);
            }
        }
    }

    /// A notice that waited: up once nothing holds it back (no sheet, the notice before it done).
    /// `sheet_closed`: a sheet closed just now, so a notice still up from before it (with no
    /// Undo) gives way; otherwise only an empty place takes it (the person's newest stays its
    /// time).
    fn flush_waiting(&mut self, sheet_closed: bool, now: f64, fx: &mut Effects) {
        if self.waiting.is_empty() || self.notice_covered() {
            return;
        }
        let up = match &self.notice {
            Notice::Shown { undo, due, .. } if now < *due => Some(!matches!(undo, UndoRef::None | UndoRef::GoOn(_))),
            _ => None,
        };
        let free = match up {
            None => true,
            Some(undo) => sheet_closed && !undo,
        };
        if !free {
            return;
        }
        // Oldest first; a hold that ended while it waited has gone, nothing to show or undo.
        self.waiting.retain(|(_, n)| n.until.is_none_or(|t| now < t));
        if self.waiting.is_empty() {
            return;
        }
        let (class, n) = self.waiting.remove(0);
        self.revs.notice += 1;
        // Its turn: it shows in its own class, whatever waits after it.
        self.show_now(class, n, now, fx);
    }

    /// Lab builds only: raises a notice by name through the path it really takes, for a
    /// headless script to walk the notice rule (INBOX_DEBUG_NOTICES, app::debug_notices). The
    /// ones that can't be raised on demand: news, "changed elsewhere", late refusals, a hold
    /// raised under a sheet. A name it doesn't know raises nothing.
    #[cfg(feature = "lab")]
    pub fn debug_notice(&mut self, name: &str, now: f64) -> Effects {
        let mut fx = Effects::new();
        match name {
            "elsewhere" => self.show_notice_for(NoticeKind::Elsewhere, "“Receipts” was deleted elsewhere".to_owned(), None, UndoRef::None, NOTICE_SECS * 2.0, now, &mut fx),
            "late-refusal" => self.show_late_notice(NoticeKind::Failed, "Couldn't mark it done. The server didn't accept it.".to_owned(), None, now, &mut fx),
            "download" => self.show_notice_for(NoticeKind::Info, "Downloading older mail: about 2 hours left. Everything new arrives as usual.".to_owned(), None, UndoRef::None, 8.0, now, &mut fx),
            "already" => fx.extend(self.compose_own_notice(NoticeKind::Info, "debug@example.com is already in Crypt.".to_owned(), None, UndoRef::None, NOTICE_SECS, now)),
            "send-failed" => fx.extend(self.compose_late_notice(NoticeKind::Failed, "Couldn't send".to_owned(), None, UndoRef::None, NOTICE_SECS, now)),
            "hold" => fx.extend(self.compose_notice(NoticeKind::Sent, "Sending".to_owned(), Some("Debug hold".to_owned()), UndoRef::Send(900_001), crate::compose::HOLD_SECS, now)),
            "saved" => fx.extend(self.compose_notice(NoticeKind::Sent, "Draft saved".to_owned(), None, UndoRef::None, 3.0, now)),
            // A problem that lasts, as app::tend_troubles raises it, on the first account listed
            // (the demo's accounts never fail by themselves).
            "trouble" | "trouble-sign-in" => {
                let account = self.thread_keys().first().map(|k| k.account.clone()).unwrap_or_default();
                let (words, undo) = if name == "trouble" {
                    ("Can't reach the server since 4:51 PM · trying again at 5:02 PM.", UndoRef::Retry(account))
                } else {
                    ("Needs to be signed in again.", UndoRef::SignIn(account))
                };
                fx.extend(self.trouble_notice(words.to_owned(), undo, now));
            }
            "offline" => fx.extend(self.trouble_notice(crate::words::OFFLINE_LINE.to_owned(), UndoRef::None, now)),
            // "goon:N": "moved out elsewhere" with Next to the Nth conversation held; "deeplink:N":
            // the Nth opened as a notification's click opens it (6W1's check).
            n if let Some((what, at)) = n.split_once(':') && let Ok(at) = at.parse::<usize>() => {
                let Some(key) = self.thread_keys().get(at).cloned() else { return fx };
                match what {
                    "goon" => self.show_notice_for(NoticeKind::Elsewhere, "Moved out of Inbox elsewhere".to_owned(), None, UndoRef::GoOn(Item::Thread(key)), NOTICE_SECS * 2.0, now, &mut fx),
                    "deeplink" => fx.extend(self.step_inner(Event::ActivateNewest(key), now)),
                    _ => {}
                }
            }
            _ => {}
        }
        fx
    }

    /// Send and mark done are one step: one notice says both, for as long as the message is held,
    /// and Z takes both back.
    pub fn send_with_done(&mut self, now: f64) -> Effects {
        let mut fx = Effects::new();
        let n = self.history.len();
        if n >= 2
            && let (UndoRef::Send(out), Some(until)) = (self.history[n - 2].undo.clone(), self.history[n - 2].until)
            && matches!(self.history[n - 1].undo, UndoRef::Pending(_) | UndoRef::Ready(_))
            && matches!(&self.notice, Notice::Shown { undo, .. } if *undo == self.history[n - 1].undo)
        {
            let sent = self.history.remove(n - 2);
            let words = crate::words::SENDING_DONE.to_owned();
            if let Some(u) = self.history.last_mut() {
                u.text = words.clone();
                u.group.push(UndoRef::Send(out));
                u.again = None;
                u.selection = sent.selection;
            }
            if let Notice::Shown { text, due, secs, .. } = &mut self.notice {
                *text = words;
                *due = until;
                *secs = (until - now).max(0.5);
            }
            self.sent_done = Some((out, until));
            self.revs.notice += 1;
            fx.push(Effect::WakeAt(until));
        }
        fx
    }

    /// The composer's news that came back later (a send refused or unclear, its progress, a
    /// note): it waits behind an Undo.
    pub fn compose_late_notice(&mut self, kind: NoticeKind, text: String, subject: Option<String>, undo: UndoRef, secs: f64, now: f64) -> Effects {
        self.notice_late = true;
        let fx = self.compose_notice(kind, text, subject, undo, secs, now);
        self.notice_late = false;
        fx
    }

    /// A notice the person's own step just caused, whatever its kind (Info's "already in
    /// Inbox"): it doesn't wait behind an Undo.
    pub fn compose_own_notice(&mut self, kind: NoticeKind, text: String, subject: Option<String>, undo: UndoRef, secs: f64, now: f64) -> Effects {
        self.notice_own = true;
        let fx = self.compose_notice(kind, text, subject, undo, secs, now);
        self.notice_own = false;
        fx
    }

    /// A notice about something that came back later (a server's refusal of an earlier
    /// change): it waits behind a notice whose Undo is up.
    fn show_late_notice(&mut self, kind: NoticeKind, text: String, subject: Option<String>, now: f64, fx: &mut Effects) {
        self.show_late_notice_about(kind, text, subject, None, now, fx);
    }

    /// The server's refusal of a change: in its own notice's place at once (that one says it
    /// worked), else as news. There's nothing of it left to undo.
    fn show_refusal(&mut self, op: i64, text: String, subject: Option<String>, now: f64, fx: &mut Effects) {
        let own = matches!(&self.notice, Notice::Shown { undo: UndoRef::Ready(x), .. } if *x == op);
        self.history.retain(|u| u.undo != UndoRef::Ready(op) || !u.group.is_empty());
        if own {
            self.show_notice(NoticeKind::Failed, text, subject, UndoRef::None, now, fx);
        } else {
            self.show_late_notice(NoticeKind::Failed, text, subject, now, fx);
        }
    }

    /// A late notice about an action (its engine op): one that describes something still
    /// undoable offers Undo (the notice's rule, parts/notice.rs), when it's what Undo and Z take
    /// back now (the newest in the session's history); otherwise none.
    fn show_late_notice_about(&mut self, kind: NoticeKind, text: String, subject: Option<String>, op: Option<i64>, now: f64, fx: &mut Effects) {
        let undo = op.filter(|op| self.history.last().is_some_and(|u| u.until.is_none_or(|t| now < t) && (u.undo == UndoRef::Ready(*op) || u.group.contains(&UndoRef::Ready(*op))))).map_or(UndoRef::None, UndoRef::Ready);
        // A sentence that says what didn't happen is read longer than the 5 s of "Archived 2".
        let secs = if kind == NoticeKind::Failed { NOTICE_SECS * 2.0 } else { NOTICE_SECS };
        self.notice_late = true;
        self.show_notice_for(kind, text, subject, undo, secs, now, fx);
        self.notice_late = false;
    }

    /// The composer's notices: a message in its hold (Undo for its length), a draft kept or
    /// discarded, a send that didn't go.
    pub fn compose_notice(&mut self, kind: NoticeKind, text: String, subject: Option<String>, undo: UndoRef, secs: f64, now: f64) -> Effects {
        let mut fx = Effects::new();
        self.show_notice_for(kind, text, subject, undo, secs, now, &mut fx);
        fx
    }

    /// The notice up (`id`) says something else in place: the same notice going on, never one
    /// coming afresh, and nothing put in Z's history. A message's: its hold counting down, then
    /// "Sent" once the server has it (W5); "Undoing…", then "Undone" (S5). Given `kind`, `undo`
    /// and `secs` change too: its glyph, its button, and its time from now. False if it went.
    pub fn renotice(&mut self, id: u64, kind: Option<NoticeKind>, text: String, undo: Option<UndoRef>, secs: Option<f64>, now: f64) -> (bool, Effects) {
        let mut fx = Effects::new();
        let mut next = self.notice.clone();
        let Notice::Shown { id: up, kind: k, text: t, undo: u, due, secs: s, .. } = &mut next else { return (false, fx) };
        if *up != id {
            return (false, fx);
        }
        if let Some(kind) = kind {
            *k = kind;
        }
        *t = text;
        if let Some(undo) = undo {
            *u = undo;
        }
        if let Some(secs) = secs {
            (*due, *s) = (now + secs, secs);
            fx.push(Effect::WakeAt(now + secs));
        }
        self.set_notice(next);
        (true, fx)
    }

    /// The composer opened a draft (back from Undo, or a failed send): the layout makes room.
    pub fn compose_shown(&mut self, thread: Option<Key>) {
        // A reply that comes back to be edited (Edit on a message waiting to send, from Sent's
        // strip) opens its conversation, so the composer is in sight.
        if let Some(t) = &thread
            && self.reader.key.as_ref() != Some(t)
        {
            self.set_selection(Selection::Reading { thread: t.clone(), focus: Focus::Reader });
            self.open_reader(t.clone(), true);
        }
        self.set_reply(match thread {
            Some(thread) => Reply::Open { thread },
            None => Reply::New,
        });
    }

    /// The composer closed its draft.
    pub fn compose_closed(&mut self) {
        self.set_reply(Reply::Closed);
    }

    /// Conversations with a draft, and new-message drafts as (id, label), from the composer.
    pub fn set_drafts(&mut self, threads: Vec<Key>, new: Vec<(String, String)>, unclear: Vec<(u64, String, bool)>) {
        if threads != self.drafts || new != self.new_drafts {
            self.drafts = threads;
            self.new_drafts = new;
            self.revs.list += 1;
            // Drafts came or went: the Drafts list and its count follow.
            self.want_draft_rows = true;
            self.want_dir = true;
        }
        self.unclear = unclear;
    }
    /// Messages whose sending isn't known: (outgoing id, label, Send again offered).
    pub fn unclear(&self) -> &[(u64, String, bool)] {
        &self.unclear
    }
    /// The account can't reach its server: the system has no network, or its last try failed
    /// for want of one.
    /// Why an account's mail can't be downloaded right now, as the reader says it: the Mac is
    /// offline, the account needs signing in again, or its server isn't answering.
    pub fn account_trouble(&self, account: &str) -> Option<Trouble> {
        // The account's state as the directory reads it, the same as the sidebar and the foot.
        match self.dir.reach(account) {
            dir::Reach::Ok => None,
            dir::Reach::Offline => Some(Trouble::Offline),
            dir::Reach::SignIn => Some(Trouble::SignIn),
            dir::Reach::Paused => Some(Trouble::Paused),
            dir::Reach::CantSync => Some(Trouble::Server),
        }
    }
    /// The Mac's own network is gone, as the engine says it ("networkGone"): only then does the
    /// reader say "You're offline". An account paused because its server didn't answer is
    /// `server_unreachable`; `unreachable` is either.
    pub fn offline(&self, account: &str) -> bool {
        self.dir.account(account).and_then(|a| a.trouble).is_some_and(|t| t.reason == Some("networkGone"))
    }
    /// The app is about to take this conversation (and, in Drafts, the one open) out of the
    /// list itself, sending or discarding its draft: no "Moved out … elsewhere" for it. The
    /// app's own actions never raise an elsewhere notice.
    pub fn leaving_by_own(&mut self, key: Option<Key>) {
        // Only for the reloads of the next half minute: a reply whose conversation stays isn't
        // exempt for the rest of the session.
        let now = self.last_now;
        self.own_leaving.retain(|_, t| now - *t < 30.0);
        if let Some(k) = key {
            self.own_leaving.insert(k, now);
        }
        if matches!(&self.route.scope, MailScope::Mailbox(id) if self.dir.mailbox(id).is_some_and(|b| dir::Role::of(&b.role) == dir::Role::Drafts))
            && let Selection::Reading { thread, .. } = &self.selection
        {
            self.own_leaving.insert(thread.clone(), now);
        }
    }

    pub fn has_draft(&self, key: &Key) -> bool {
        self.drafts.contains(key)
    }
    pub fn new_drafts(&self) -> &[(String, String)] {
        &self.new_drafts
    }
    /// People seen in the conversations read this run, for completing recipients.
    pub fn people(&self) -> &[(String, String)] {
        &self.people
    }
    /// The addresses the impostor guard doubted on messages read this run, and why.
    pub fn doubtful(&self) -> &[(String, String)] {
        &self.doubtful
    }
    pub fn composing_new(&self) -> bool {
        self.reply == Reply::New
    }

    /// Reply, reply all or forward (the open conversation or the cursor's), or a new message
    /// from the account in view.
    fn compose(&mut self, mode: crate::compose::Mode, now: f64, fx: &mut Effects) {
        use crate::compose::Mode;
        if mode == Mode::New {
            self.set_reply(Reply::New);
            fx.push(Effect::Compose(ComposeAct::Open { mode, thread: None }));
            return;
        }
        let key = match self.open_key().cloned().or_else(|| match self.cursor() {
            Some(Item::Thread(k)) => Some(k),
            _ => None,
        }) {
            Some(k) => k,
            // Nothing to answer: say so (typing is swallowed for a moment meanwhile).
            None => {
                let words = if mode == Mode::Forward { "Pick a conversation to forward first." } else { "Pick a conversation to reply to first." };
                self.show_notice(NoticeKind::Failed, words.to_owned(), None, UndoRef::None, now, fx);
                return;
            }
        };
        match crate::compose::can_compose(&self.dir, &key.account) {
            crate::compose::Can::No => {
                let words = crate::compose::CANT_SEND.to_owned();
                self.show_notice(NoticeKind::Failed, words, None, UndoRef::None, now, fx);
                return;
            }
            crate::compose::Can::Allow => {
                self.show_notice(NoticeKind::Failed, crate::words::READ_ONLY.to_owned(), None, UndoRef::Allow(key.account), now, fx);
                return;
            }
            crate::compose::Can::Yes => {}
        }
        if self.open_key() != Some(&key) {
            self.activate(Item::Thread(key.clone()), Focus::Reader, fx);
            // The keys go to the reply, not the reader: the reader's focus lands when it shows,
            // a frame after the reply's, and would take back the letters being typed.
            fx.retain(|e| !matches!(e, Effect::Focus(FocusTarget::Reader)));
        }
        self.set_focus(Focus::Reader);
        self.set_reply(Reply::Open { thread: key.clone() });
        fx.push(Effect::Compose(ComposeAct::Open { mode, thread: Some(key) }));
    }

    /// What the notice's button does.
    pub fn notice_undo(&self) -> &UndoRef {
        static NONE: UndoRef = UndoRef::None;
        match &self.notice {
            Notice::Shown { undo, .. } => undo,
            Notice::None => &NONE,
        }
    }

    /// Conversations that arrived above what the person was looking at.
    /// New mail landed at the top while the list was there: keep it at its top (once).
    pub fn take_stick_top(&mut self) -> bool {
        std::mem::take(&mut self.stick_top)
    }

    pub fn arrived(&self) -> usize {
        self.arrived
    }
    /// The person is at the list's top (or went there): nothing new is waiting above.
    pub fn seen_top(&mut self) {
        if self.arrived > 0 {
            self.arrived = 0;
            self.revs.list += 1;
        }
    }

    /// Escape, or Clear, lets every pick go and nothing stays filled: the cursor's fill goes with
    /// them, as a second Escape would have put it away (Ryan: Esc clears). J shows it again where
    /// it is.
    fn let_picks_go(&mut self) {
        self.clear_picks();
        if self.cursor_shown() {
            self.keys_driving = false;
            self.pointed = false;
            self.revs.list += 1;
        }
    }

    /// The keys are moving the cursor: its row shows filled (list.rs state_of).
    pub fn keys_driving(&self) -> bool {
        self.keys_driving
    }

    /// The cursor's row shows filled: the keys moved it, or the pointer put it there and rests
    /// over the list (Ryan, 2026-12-03: "when I hover over … Fish Audio and press E it should E
    /// whatever I'm hovering over"). Either way the keys act on that row.
    pub fn cursor_shown(&self) -> bool {
        self.keys_driving || self.pointed
    }

    /// The cursor was put where it is by the app (the first row of a list that came up with
    /// none), not by the keys: it isn't shown until a key moves it.
    pub fn cursor_unshown(&mut self) {
        if self.cursor_shown() {
            self.keys_driving = false;
            self.pointed = false;
            self.revs.list += 1;
        }
    }

    /// Where the person is (less the list's scroll and an open draft, which the app adds).
    pub fn place(&self) -> Place {
        let (open, reading) = match &self.selection {
            Selection::Reading { thread, focus } => (Some(PlaceKey::of(thread)), *focus == Focus::Reader),
            _ => (None, false),
        };
        let cursor = match self.cursor() {
            Some(Item::Thread(k)) if open.is_none() => Some(PlaceKey::of(&k)),
            _ => None,
        };
        Place { mailbox: self.scope_string(), open, cursor, reading, scroll: 0.0, draft: None }
    }

    /// The mailbox a place names, if the directory still has it.
    pub fn scope_of_place(&self, mailbox: &str) -> Option<MailScope> {
        match mailbox {
            "@inboxes" => Some(MailScope::Inboxes),
            "@starred" => Some(MailScope::Starred),
            id => self.dir.mailbox(&m::MailboxId::new(id.to_owned())).map(|_| MailScope::Mailbox(m::MailboxId::new(id.to_owned()))),
        }
    }

    /// Whether Shift-Z has something to do again.
    pub fn can_redo(&self) -> bool {
        self.redone.iter().any(|u| u.again.is_some() || u.bulk.is_some())
    }

    /// Shift-Z: the newest action Z took back is done again, and a notice names it; it can be
    /// undone again like any action.
    fn redo(&mut self, now: f64, fx: &mut Effects) {
        let Some(u) = self.redone.pop() else { return };
        if let Some((what, keys)) = u.bulk.clone() {
            self.redoing = true;
            self.reload_now();
            self.bulk_keys(what, keys, now, fx);
            self.redoing = false;
            if let Notice::Shown { text, .. } = &mut self.notice {
                let more = if self.redone.is_empty() { String::new() } else { format!(" · {} more to redo", self.redone.len()) };
                *text = format!("Redone: {}{more}", u.text);
                self.revs.notice += 1;
            }
            return;
        }
        let Some(a) = u.again.clone() else { return };
        self.redoing = true;
        self.reload_now();
        // Taken back a moment ago, its row may still be on its way: the cursor waits for nothing.
        let item = match &a.target {
            Target::Thread(key) => Some(Item::Thread(key.clone())),
            Target::Stack(_) => None,
        };
        let before = self.selection.clone();
        let next = item.as_ref().filter(|i| self.cursor().as_ref() == Some(*i)).and_then(|i| self.next_after(i));
        match (&a.target, a.edit, u.local) {
            // Archive and Delete leave the list as they did the first time, the cursor moving on.
            (Target::Thread(key), Edit::Archive | Edit::Trash, true) if a.mail.is_none() => self.remove_thread(key.clone(), a.edit, now, fx),
            (target, edit, local) => {
                let id = if local {
                    let id = self.edit(target.clone(), edit);
                    if let Some(x) = self.acts.iter_mut().find(|x| x.id == id) {
                        x.mail = a.mail.clone();
                    }
                    id
                } else {
                    self.act_seq += 1;
                    let id = self.act_seq;
                    self.acts.push_back(Act { id, retried: 0, ..a.clone() });
                    id
                };
                // It leaves the list as it did the first time, the cursor moving on.
                if let Some(item) = &item
                    && self.cursor().as_ref() == Some(item)
                    && self.list.position(item).is_none()
                {
                    if matches!(&self.landing, Some(Landing::On(i)) if i == item) {
                        self.landing = None;
                    }
                    self.advance(next, now, fx);
                }
                self.show_notice(NoticeKind::Archived, u.text.clone(), u.subject.clone(), UndoRef::Pending(id), now, fx);
                if let Some(h) = self.history.last_mut() {
                    h.selection = before;
                    // A Mute or a Block again, for the Z and the Shift-Z after this one.
                    h.quiet = u.quiet.clone();
                }
            }
        }
        // A mute or a block is its move and a rule: the move was done again above, the rule here,
        // as the action asked the engine for it.
        if let Some(q) = &u.quiet {
            fx.push(Effect::Quiet(q.clone()));
        }
        // A redo that takes its row out of the list drops it from the picks, as Done and Delete
        // do: a picked row that isn't there still counts, and takes the next key's action.
        if let Target::Thread(key) = &a.target
            && matches!(a.edit, Edit::Archive | Edit::Trash)
            && !(matches!(a.edit, Edit::Archive) && self.archive_keeps_row(key))
        {
            self.picked.retain(|k| k != key);
            self.pick_except.retain(|k| k != key);
            self.pick_base.retain(|k| k != key);
            if self.pick_anchor.as_ref() == Some(key) {
                self.pick_anchor = None;
            }
            self.picks_changed();
        }
        self.redoing = false;
        if let Notice::Shown { text, .. } = &mut self.notice {
            let more = if self.redone.is_empty() { String::new() } else { format!(" · {} more to redo", self.redone.len()) };
            *text = format!("Redone: {}{more}", u.text);
            self.revs.notice += 1;
        }
    }

    /// What Z takes back next, in its notice's words (for the menu bar's "Undo Archive").
    pub fn undo_text(&self) -> Option<&str> {
        match &self.notice {
            Notice::Shown { undo: UndoRef::Send(_) | UndoRef::Discard | UndoRef::DiscardQuiet | UndoRef::Removal, text, .. } => Some(text.as_str()),
            _ => self.history.last().map(|u| u.text.as_str()),
        }
    }

    /// What Z takes back next, as a menu names it ("Archive", "Star"): Edit › Undo's title.
    pub fn undo_verb(&self) -> Option<&'static str> {
        self.undo_text().and_then(verb_of)
    }
    /// What Shift-Z does again next ("Archive"): Edit › Redo's title.
    pub fn redo_verb(&self) -> Option<&'static str> {
        self.redone.iter().rev().find(|u| u.again.is_some() || u.bulk.is_some()).and_then(|u| verb_of(&u.text))
    }

    /// Whether Z has something to take back.
    pub fn can_undo(&self) -> bool {
        matches!(&self.notice, Notice::Shown { undo: UndoRef::Send(_) | UndoRef::Discard | UndoRef::DiscardQuiet | UndoRef::Removal, .. }) || !self.history.is_empty()
    }

    /// Z: the newest of the session's actions comes back, whichever mailbox it was done in, and
    /// a notice names it; the next Z takes back the one before. A message in its hold or a draft
    /// just discarded comes first while its notice shows.
    fn undo(&mut self, now: f64, fx: &mut Effects) {
        self.history.retain(|u| u.until.is_none_or(|t| now < t));
        let mut back: Vec<Key> = Vec::new();
        let held = match &self.notice {
            Notice::Shown { undo: u @ (UndoRef::Send(_) | UndoRef::Discard | UndoRef::DiscardQuiet | UndoRef::Removal), selection, .. } => Some((u.clone(), selection.clone())),
            _ => None,
        };
        // Done through a Mac that isn't here: it stays to be undone when that one is.
        if held.is_none()
            && let Some(mac) = self.history.last().and_then(|u| std::iter::once(&u.undo).chain(&u.group).find_map(|r| if let UndoRef::Elsewhere { mac, .. } = r { Some(mac.clone()) } else { None }))
        {
            self.show_notice_for(NoticeKind::Info, crate::words::undo_elsewhere(&mac), None, UndoRef::None, NOTICE_SECS, now, fx);
            return;
        }
        let (mut back_to_reply, mut sent) = (false, false);
        let (undo, selection, said) = match held {
            Some((u, s)) => (u, s, None),
            None => {
                // A held undo moved here when its notice was replaced is good only until its hold
                // ended (the message has gone): past that, Z reaches the one before it.
                let Some(u) = std::iter::from_fn(|| self.history.pop()).find(|u| u.until.is_none_or(|t| now < t)) else { return };
                // The rows it took out of the list on screen come back with the key (below).
                if u.scope == self.route.scope {
                    if let Some(Act { target: Target::Thread(k), edit: Edit::Archive | Edit::Trash, .. }) = &u.again {
                        back.push(k.clone());
                    }
                    if let Some((pick::Bulk::Archive | pick::Bulk::Delete | pick::Bulk::Move(_) | pick::Bulk::Spam(true) | pick::Bulk::Remind(_), keys)) = &u.bulk {
                        back.extend(keys.iter().cloned());
                    }
                }
                // A search result it took out comes back where it was.
                if let Some(Act { target: Target::Thread(key), .. }) = &u.again {
                    let key = key.clone();
                    self.unedit_found(&key);
                }
                // A bulk action: every change in it comes back.
                if let Some((_, keys)) = &u.bulk {
                    for k in keys.clone() {
                        self.unedit_found(&k);
                    }
                }
                for g in u.group.clone() {
                    match g {
                        UndoRef::Pending(act) => {
                            self.local.retain(|e| e.act != act);
                            self.undo_after.push(act);
                        }
                        UndoRef::Ready(op) => {
                            self.local.retain(|e| e.op != Some(op));
                            self.undos.push_back(op);
                        }
                        // The reply sent with it, while it's held (past that it has gone).
                        UndoRef::Send(out) if self.sent_done.take().is_some_and(|(o, until)| o == out && now < until) => {
                            fx.push(Effect::Compose(ComposeAct::UndoSend(out)));
                            back_to_reply = true;
                        }
                        // It's gone: the Done alone comes back.
                        UndoRef::Send(_) => sent = true,
                        _ => {}
                    }
                }
                // Its cursor comes back only in the mailbox it was done in.
                let selection = if u.scope == self.route.scope { u.selection.clone() } else { self.selection.clone() };
                let said = Some((if sent { crate::words::MARKED_DONE.to_owned() } else { u.text.clone() }, u.subject.clone()));
                let undo = u.undo.clone();
                // A label change isn't redone (Shift-Z): its undo is the engine's, made once; nor
                // a held send or discard.
                if !matches!(undo, UndoRef::Label(_) | UndoRef::Send(_) | UndoRef::Discard | UndoRef::DiscardQuiet | UndoRef::Removal | UndoRef::Split(_)) && !u.group.iter().any(|g| matches!(g, UndoRef::Send(_))) {
                    self.redone.push(u);
                }
                (undo, selection, said)
            }
        };
        match undo {
            UndoRef::None | UndoRef::Allow(_) | UndoRef::GoOn(_) | UndoRef::Elsewhere { .. } | UndoRef::Retry(_) | UndoRef::SignIn(_) => return,
            // The engine takes the label change back (a deleted label is made again and put back
            // on its messages); the sidebar follows.
            // The engine takes the label change back (a deleted label is made again and put back
            // on its messages); the sidebar follows. Nothing of the mail's selection or notices:
            // the engine's answer says it once.
            UndoRef::Label(u) => {
                let Some(at) = self.label_undone.iter().position(|l| l.0 == u) else { return };
                let (_, said, made) = self.label_undone.remove(at);
                // Undoing a label made while it's in view: out of it first (as Delete does), so
                // its going isn't "deleted elsewhere".
                if let Some((account, label)) = made
                    && matches!(&self.route.scope, MailScope::Mailbox(id) if id.as_str() == label)
                    && let Some(scope) = self.dir.inbox_of(&account).map(|b| MailScope::Mailbox(m::MailboxId::new(b.id.clone())))
                {
                    fx.extend(self.step_inner(Event::SetScope(scope), now));
                }
                self.set_notice(Notice::None);
                fx.push(Effect::Label(LabelAct::Undo { undo: u, said }));
                self.want_dir = true;
                return;
            }
            UndoRef::Send(id) => {
                // Said in place as it happens: "Undoing…" until the draft is back, then "Undone"
                // (the app's), never the hold's countdown fading out over the card coming back
                // (S5).
                if let Notice::Shown { id: up, .. } = self.notice {
                    fx.extend(self.renotice(up, Some(NoticeKind::Undone), crate::words::UNDOING.to_owned(), Some(UndoRef::None), Some(NOTICE_SECS), now).1);
                }
                fx.push(Effect::Compose(ComposeAct::UndoSend(id)));
                return;
            }
            UndoRef::Discard => {
                self.set_notice(Notice::None);
                fx.push(Effect::Compose(ComposeAct::UndoDiscard));
                return;
            }
            UndoRef::DiscardQuiet => {
                self.set_notice(Notice::None);
                self.deleted.clear();
                self.want_draft_rows = true;
                fx.push(Effect::Draft(DraftAct::UndoDiscard));
                return;
            }
            UndoRef::Removal => {
                self.set_notice(Notice::None);
                fx.push(Effect::KeepAccount);
                return;
            }
            UndoRef::Split(undo) => {
                self.set_notice(Notice::None);
                self.split_back(undo, fx);
                return;
            }
            UndoRef::Pending(act) => {
                self.local.retain(|e| e.act != act);
                self.undo_after.push(act);
            }
            // Its edit may still be settling (LocalEdit::keeps): the row comes back now.
            UndoRef::Ready(op) => {
                self.local.retain(|e| e.op != Some(op));
                self.undos.push_back(op);
            }
        }
        // The rows it took out of this list come back now, where they were, not with the
        // engine's next list (acceptance S3). Each goes back over the row that was after it, so
        // that one first when it's coming back too (a bulk Undo: every row in the key's frame).
        let mut due: Vec<(Key, Taken)> = back.iter().filter_map(|k| self.list.taken.get(k).cloned().map(|t| (k.clone(), t))).collect();
        let first_out = due.iter().min_by_key(|(_, t)| t.at).map(|(k, _)| k.clone());
        while !due.is_empty() {
            let next = due.iter().position(|(_, t)| !t.before.as_ref().is_some_and(|b| due.iter().any(|(_, o)| row_key(&o.row) == *b))).unwrap_or(due.len() - 1);
            let (k, t) = due.remove(next);
            if self.list.put_back(&k, &t) {
                self.put_back.push((k, t));
                self.revs.list += 1;
            }
        }
        // Several back at once: the cursor on the first of them, as one back has it on its row.
        let mut selection = selection;
        if back.len() > 1
            && matches!(selection, Selection::Cursor(_))
            && let Some(top) = back.iter().filter_map(|k| self.list.position(&Item::Thread(k.clone())).map(|at| (at, k))).min_by_key(|(at, _)| *at).map(|(_, k)| k.clone()).or(first_out)
        {
            selection = Selection::Cursor(Item::Thread(top));
        }
        self.reload_now();
        let item = match &selection {
            Selection::Cursor(item) => Some(item.clone()),
            Selection::Reading { thread, .. } => Some(Item::Thread(thread.clone())),
            Selection::Empty => None,
        };
        // Done from inside a conversation, and still reading: that conversation again.
        let reopen = match (&selection, &self.selection) {
            (Selection::Reading { thread, .. }, Selection::Reading { thread: at, .. }) if thread != at && !back_to_reply && self.reply == Reply::Closed => Some(thread.clone()),
            _ => None,
        };
        if let Some(thread) = reopen {
            self.set_selection(Selection::Reading { thread: thread.clone(), focus: Focus::Reader });
            self.open_reader(thread, true);
            fx.push(Effect::Focus(FocusTarget::Reader));
        } else if !back_to_reply {
        // A reply taken back with its Done opens where it was being written.
            if let Some(item) = item
                && selection != self.selection
            {
                // The row comes back with the engine's next list; the cursor waits for it there.
                self.landing = Some(Landing::On(item.clone()));
                self.land_step = 0;
                fx.push(Effect::Reveal(item_key(&item)));
            }
            self.set_selection(selection);
            // The list has the keys again, wherever they'd gone while it was empty.
            if self.list_shown() && matches!(self.overlay, Overlay::None) && self.finder.is_none() {
                fx.push(Effect::Focus(FocusTarget::List));
            }
        }
        self.set_notice(Notice::None);
        // Say what came back, and that Z goes on.
        // "Undone", then what it was about (Superhuman's toast reads "undone"); the action's own
        // words ("Marked done") were the notice before it.
        if let Some((_, subject)) = said {
            let more = if self.history.is_empty() { String::new() } else { format!(" · {} more to undo", self.history.len()) };
            self.show_notice_for(NoticeKind::Undone, format!("Undone{more}"), subject, UndoRef::None, NOTICE_SECS, now, fx);
        }
    }

}

/// Whether an event acts on the cursor's conversation (or in Drafts its draft).
fn on_cursor(e: &Event) -> bool {
    use crate::compose::Mode;
    match e {
        Event::Archive | Event::Delete | Event::Unarchive | Event::Spam(_) | Event::ToggleStar | Event::ToggleRead | Event::Label { .. } | Event::MoveTo(_) | Event::Remind(_) | Event::OpenCursor | Event::OpenReply | Event::TogglePick | Event::ExtendPick(_) | Event::HeldHere => true,
        Event::Compose(mode) => !matches!(mode, Mode::New),
        Event::CommandsWith(v) => v == commands::REMIND_VERB || v == "Label as " || v == "Move to ",
        Event::Mute(_) | Event::Block(_) => true,
        Event::Contributed(id) => crate::contributed::on_conversations(id),
        Event::ForwardAttachment => true,
        _ => false,
    }
}

/// An undo of a bulk action, from the engine's summary: "Undone for 253; 17 had changed
/// elsewhere" (what changed since is left as it is now).
fn undo_summary(s: &inbox_api::ActionSummary) -> Option<(NoticeKind, String)> {
    // In conversations, as the action's own notice counted (a message can take two changes).
    let c = &s.conversations;
    let (changed, refused) = (c.changed_elsewhere, c.refused + c.gone);
    // All of it came back: "Undone: …" has said so.
    if changed + refused == 0 {
        return None;
    }
    let mut text = crate::words::plural_grouped(c.done, "Undone for {n} conversation", "Undone for {n} conversations");
    if changed > 0 {
        text.push_str(&crate::words::plural_grouped(changed, "; {n} had changed elsewhere", "; {n} had changed elsewhere"));
    }
    if refused > 0 {
        text.push_str(&crate::words::plural_grouped(refused, "; {n} couldn't be undone", "; {n} couldn't be undone"));
    }
    Some((if c.done == 0 { NoticeKind::Failed } else { NoticeKind::Undone }, text))
}

/// A bulk action that didn't all happen, from its parts (BulkParts), in conversations (the
/// summary's counts are messages): what didn't happen, and where when it spans accounts. None
/// when every part went through.
fn bulk_summary(verb: &str, all: usize, halved: bool, parts: &[inbox_api::BulkPart], did: Option<&(String, crate::words::Left)>, name: impl Fn(&str) -> Option<String>) -> Option<(NoticeKind, String)> {
    let not = |p: &inbox_api::BulkPart| p.summary.refused + p.summary.gone + p.summary.changed_elsewhere;
    let missed: usize = parts.iter().map(not).sum();
    if missed == 0 && !halved {
        return None;
    }
    let many = all > 1;
    let them = |s: &str| if many { s.replace(" it", " them") } else { s.to_owned() };
    // Over several accounts (7W8): what happened, then each account whose server didn't take
    // its part, by name, and where those conversations are now; in conversations.
    if parts.len() > 1
        && !halved
        && let Some((done_words, left)) = did
    {
        let c = |p: &inbox_api::BulkPart| p.summary.conversations;
        // Gone from the server isn't "back" anywhere: said apart.
        let miss = |p: &inbox_api::BulkPart| c(p).refused + c(p).changed_elsewhere;
        let done: usize = parts.iter().map(|p| c(p).done).sum();
        let missed: usize = parts.iter().map(miss).sum();
        let gone: usize = parts.iter().map(|p| c(p).gone).sum();
        let gone_words = match gone {
            0 => String::new(),
            1 => " 1 was already gone from the server.".to_owned(),
            g => format!(" {g} were already gone from the server."),
        };
        if missed == 0 && gone > 0 {
            return Some((NoticeKind::Failed, format!("{done_words} {done}.{gone_words}")));
        }
        if missed > 0 {
            let names: Vec<String> = parts.iter().filter(|p| miss(p) > 0).map(|p| name(&p.account).unwrap_or_else(|| p.account.clone())).collect();
            let changed_only = parts.iter().all(|p| c(p).refused == 0);
            let verb = if missed > 1 { verb.replace(" it", " them") } else { verb.to_owned() };
            return Some((NoticeKind::Failed, crate::words::bulk_partly(done_words, &verb, done, missed, &names, changed_only, *left) + &gone_words));
        }
    }
    let changed: usize = parts.iter().map(|p| p.summary.changed_elsewhere).sum();
    let why = if missed > 0 && changed == missed { if many { "They had changed on the server." } else { "It had changed on the server." } } else { "The server didn't accept it." };
    let done: usize = parts.iter().map(|p| p.summary.done).sum();
    let text = if halved {
        // A move's other half was taken back: nothing is left half done.
        if many { "Couldn't move them. The server didn't accept part of it, so they're back as they were.".to_owned() } else { "Couldn't move it. The server didn't accept part of it, so it's back as it was.".to_owned() }
    } else if done == 0 {
        crate::words::fill("Couldn't {verb}. {why}", &[("verb", &them(verb)), ("why", why)])
    } else {
        let wheres: Vec<String> = parts.iter().filter(|p| not(p) > 0).map(|p| name(&p.account).unwrap_or_else(|| p.account.clone())).collect();
        let place = if parts.len() > 1 { crate::words::fill(" in {accounts}", &[("accounts", &wheres.join(", "))]) } else { String::new() };
        crate::words::fill("Some of them couldn't be changed{place}. {why}", &[("place", &place), ("why", why)])
    };
    Some((NoticeKind::Failed, text))
}

impl Mail {
    /// A bundle undone: its parts are no longer followed, and nothing is said of them.
    fn forget_parts(&mut self, op: i64) {
        self.parts_wait.remove(&op);
        self.parts_tries.remove(&op);
        self.op_done.remove(&op);
        self.want_sums.retain(|(o, s)| !(*o == op && matches!(s, Sum::Bulk { .. })));
        self.mail_ops.retain(|x| !(x.op == op && x.account.is_empty() && matches!(x.sum, Some(Sum::Bulk { .. }))));
    }

    /// What a bulk action did, in its notice's words ("Archived", "Labeled Projects"), and where
    /// a conversation it didn't change is now: the words when an account's server didn't take it.
    fn done_words(&self, action: &MailAction) -> (String, crate::words::Left) {
        use crate::words::Left;
        let name = |c: &str| self.dir.boxes.iter().find(|b| b.id == c).map_or_else(|| "label".to_owned(), |b| b.leaf.clone());
        match action {
            MailAction::Archive => (crate::words::MARKED_DONE.to_owned(), Left::Inbox),
            MailAction::Trash => ("Deleted".to_owned(), Left::Back),
            MailAction::Spam(true) => (crate::words::MARKED_SPAM.to_owned(), Left::Back),
            MailAction::Spam(false) => ("Moved to Inbox".to_owned(), Left::Back),
            MailAction::Star(true) => ("Starred".to_owned(), Left::Unchanged),
            MailAction::Star(false) => ("Unstarred".to_owned(), Left::Unchanged),
            MailAction::Read(true) => ("Marked read".to_owned(), Left::Unchanged),
            MailAction::Read(false) => ("Marked unread".to_owned(), Left::Unchanged),
            MailAction::Label { collection, apply: true } => (format!("Labeled {}", name(collection)), Left::Unchanged),
            MailAction::Label { collection, apply: false } => (format!("Removed {}", name(collection)), Left::Unchanged),
            MailAction::Move { collection } => (format!("Moved to {}", self.dir.boxes.iter().find(|b| b.id == *collection).map_or_else(|| crate::words::moved_elsewhere(!self.dir.any_labels()).to_owned(), |b| if dir::Role::of(&b.role) == dir::Role::Other { b.leaf.clone() } else { nav_name(b).to_owned() })), Left::Back),
        }
    }
}

/// The verb a menu names an undoable action by, from what its notice said.
fn verb_of(said: &str) -> Option<&'static str> {
    [
        ("Marked done", "Mark Done"),
        ("Deleted", "Delete"),
        ("Labeled", "Label"),
        ("Removed", "Remove Label"),
        ("Moved", "Move"),
        ("Starred", "Star"),
        ("Unstarred", "Remove Star"),
        ("Marked as spam", "Mark as Spam"),
        ("Marked read", "Mark as Read"),
        ("Marked unread", "Mark as Unread"),
        ("Sending", "Send"),
        ("Sends in", "Send"),
        ("Draft discarded", "Discard Draft"),
        ("Draft deleted", "Delete Draft"),
    ]
    .iter()
    .find(|(s, _)| said.starts_with(s))
    .map(|(_, v)| *v)
}

/// Changes a route so the list shows a conversation it would hold back: the split it sorts
/// into, its stack, or the rest of its section.
fn reveal_in_route(route: &mut Route, s: &Summary, view: &View) {
    let t = m::Thread {
        id: m::ThreadId::new(""),
        account: m::AccountId::new(""),
        subject: String::new(),
        messages: std::sync::Arc::from([]),
        mailboxes: vec![],
        category: category(&s.facts.category),
        team: s.facts.team,
        unread: s.facts.unread,
        starred: s.facts.starred,
        last_ms: s.facts.date,
        has_attachments: s.facts.attachment,
        has_invite: s.facts.invite,
        rev: 0,
    };
    let spec = view.spec;
    let Some(section) = spec.sections.iter().find(|x| x.query.matches_fresh(&t, s.facts.unread)) else { return };
    match (spec.presentation, section.kind) {
        (Presentation::Tabs, _) => route.tab = Some(section.id),
        (Presentation::Shelf, SectionKind::Stack) => route.open.push(section.id),
        (Presentation::Stacked, SectionKind::Stack) => route.stack = Some(section.id),
        _ => route.more = true,
    }
}

/// A mailbox's name in the navigation: its role's plain word, or its own name.
pub fn nav_name(b: &inbox_api::BoxInfo) -> &str {
    match b.role.as_str() {
        "inbox" => "Inbox",
        "drafts" => "Drafts",
        "sent" => "Sent",
        "all" => "All mail",
        "archive" => "Done",
        "junk" => "Spam",
        "trash" => "Trash",
        "flagged" => "Starred",
        // The engine's own label for reminders, by what the app calls them.
        _ if b.name == REMINDERS => crate::words::REMINDERS,
        _ => &b.name,
    }
}

fn category(c: &str) -> m::Category {
    use m::Category::*;
    match c {
        "Receipts" => Receipts,
        "Deliveries" => Deliveries,
        "Newsletters" => Newsletters,
        "Notifications" => Notifications,
        "Promotions" => Promotions,
        "Social" => Social,
        _ => People,
    }
}

fn toggle(list: &mut Vec<String>, id: String) {
    match list.iter().position(|x| *x == id) {
        Some(i) => {
            list.remove(i);
        }
        None => list.push(id),
    }
}

fn now_ms() -> i64 {
    inbox_core::time::since_epoch().as_millis() as i64
}

/// The reads an Open made in the engine that no list has yet (`open_reads`): a list read
/// before the engine's own read would show them unread again, so they're kept read on it until a
/// list read after it lands (a newer revision), unless the person marked one unread since.
fn mark_open_reads(list: &mut List, revision: u64, reads: &[(Key, u64)], local: &[LocalEdit]) {
    for (key, at) in reads {
        if revision > *at {
            continue;
        }
        let unread = local.iter().any(|e| matches!((&e.target, e.edit), (Target::Thread(k), Edit::Read(false)) if k == key));
        if !unread && let Some(s) = list.summary_mut(key) {
            s.facts.unread = false;
        }
    }
}

/// Round 18 (composing): rows of conversations with a message just sent with files say so.
fn mark_sent_files(rows: &mut [Row], keys: &[Key]) {
    if keys.is_empty() {
        return;
    }
    for r in rows {
        if let Row::Thread(s) | Row::Member { row: s, .. } = r
            && keys.contains(&s.key)
        {
            s.facts.attachment = true;
        }
    }
}
