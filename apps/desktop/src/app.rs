//! The app: its state (the mail model, the engine that owns the mail, what Rune needs for text
//! fields and panes, the accounts settings), how events reach the mail model, how its effects
//! run, and how the engine's answers come back between frames. The engine runs on threads of
//! its own; nothing here waits on it, the disk or the network, except headless runs, which let
//! the engine settle before their first frame so scenes and scripts start from the same state.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rune::time::Instant;

use inbox_core::LocalClock;
use inbox_api::{AccountInput, Answer, Authorization, Command, CompletionMode, ContentState, Event as EngineEvent, Fault, Key, Notice as EngineNotice};
use zeroize::Zeroizing;
use rune::{KeyEvent, TextEdit, Tx, Waker};

use crate::accounts::{Accounts, Action, Field, Status};
use crate::backend::{Pending, Profile, command};
use crate::host::Host;
use crate::compose::{Composer, Field as ComposeField, Mode};
use crate::html::{Html, Look as HtmlLook};
use crate::layout::Layout;
use crate::mailer::Mailer;
use crate::mail::{Changed, ComposeAct, Effect, Event, FocusTarget, Mail, Notice, NoticeKind, Overlay, Req, UndoRef};
use crate::parts::{commands, list, thread};
use crate::store::{Saved, Store};
use crate::{keys, theme};

#[cfg(not(target_arch = "wasm32"))]
mod control;
#[cfg(not(target_arch = "wasm32"))]
mod native_control;
mod followup;
mod quiet;
// When each conversation waiting in Reminders comes back (app/reminders.rs).
mod reminders;
// Draft with OpenCode's requests (crate::write).
mod write;
// Reply chips' requests (mail/chips.rs).
mod chips;
// Snippets: the message's offer and Settings › Snippets (parts/snippets.rs).
mod snippets;
/// Autopilot rules' asks and answers (app/rules.rs).
mod rules;

pub const APP_ID: &str = "ly.anoma.inbox";

/// How long one poll spends draining the engine before it leaves the rest for the next frame.
const DRAIN: Duration = Duration::from_millis(2);

pub struct App {
    pub mail: Mail,
    engine: Option<Mailer>,
    /// The engine's word on messages on their way (subscribed before they're listed).
    outgoing_sub: Option<crate::mailer::OutgoingSubscription>,
    /// The engine's repairs of the mail store (native/launch.rs holds the launch on them).
    pub(crate) repairs: Option<crate::mailer::RepairSubscription>,
    /// The engine's word that a Google sign-in's browser came back (round 7): "Finishing
    /// sign-in…", with Cancel (5W6).
    sign_in_sub: Option<crate::mailer::SignInSubscription>,
    /// A repair of the mail store in this session (round 8): Repairing, Repaired, Refused.
    repair_sub: Option<crate::mailer::RepairSubscription>,
    /// Where each draft is saved on the account, as it changes (round 8's draft sync).
    draft_sub: Option<crate::mailer::DraftSubscription>,
    pending: HashMap<u64, Pending>,
    /// Why the service couldn't be started, if it couldn't.
    service_failure: crate::mailer::ServiceFailure,
    /// Since when the service has been away, whether it was ever there, and the link last seen.
    link_away: Option<Instant>,
    link_opened: bool,
    link_last: inbox_client::Link,
    link_said: Option<&'static str>,
    /// Settings › Servers: the Macs, and Remote access.
    pub servers: crate::servers::Servers,
    pub remote: crate::remote::Remote,
    /// The server the app is on, and the view of the Macs it last gave (and when).
    server_now: Option<String>,
    macs: Option<(inbox_api::mesh::MeshView, i64)>,
    macs_said: Option<Instant>,
    /// When the app last moved to another server: its directory is that one's a moment later.
    moved_at: Option<Instant>,
    /// Which server each request only one server can answer was asked of.
    asked_of: HashMap<u64, Option<String>>,
    /// Those that went with their server, until it's known which the app is on now.
    parted: Vec<(Option<String>, Parted)>,
    /// A way to another Mac's server being made ready, to move to at a quiet moment.
    #[cfg(not(target_arch = "wasm32"))]
    toward: Option<Toward>,
    /// Files on their way from another Mac, or read to go to it.
    #[cfg(not(target_arch = "wasm32"))]
    carried: (std::sync::mpsc::Sender<Carried>, std::sync::mpsc::Receiver<Carried>),
    /// The service's version this page began with, and a later one it should be reloaded for.
    #[cfg(target_arch = "wasm32")]
    service_was: Option<inbox_client::Service>,
    #[cfg(target_arch = "wasm32")]
    updated: Option<Updated>,
    /// The keyboard is up, and how many more times the caret is brought into view for it.
    #[cfg(target_arch = "wasm32")]
    keyboard: Option<u8>,
    /// The directory revision DismissRepair was sent at (once per page).
    repair_dismissed: Option<u64>,
    waker: Arc<Mutex<Option<Waker>>>,
    /// How far the engine has got with attachments being fetched.
    transfers: Option<crate::mailer::TransferSubscription>,
    pub reply: TextEdit,
    pub query: TextEdit,
    /// The list pane's search field.
    pub find: TextEdit,
    /// Effects that need a frame's Tx, taken when there was none (`App::run`).
    deferred: Vec<Effect>,
    /// Where the open conversation's page goes, asked for before it was on screen (its page in,
    /// its formatting not yet: shell/zen.rs reader_visible): placed in the change that first draws
    /// it (`place_reader`).
    reader_place: Option<(inbox_api::Key, crate::mail::Opening)>,
    /// The conversation the reader has been placed for since it was last drawn: it's placed once,
    /// the change that first draws it.
    placed: Option<inbox_api::Key>,
    /// A draft deleted from the Drafts list is on its way back: it returns to the list, closed.
    quiet_back: bool,
    /// The window's width as the view last laid it out (0 before the first frame).
    pub window_width: std::cell::Cell<f32>,
    /// The reader's height as the last frame laid it out (the window less the band).
    pub window_height: std::cell::Cell<f32>,
    /// A key to give the keys to at the next poll (asked for where there was no Tx).
    focus_next: Option<String>,
    /// A text field that asked for the keys and hasn't had them yet, and how many frames have
    /// begun since (5W1): typing goes into it, not to single-letter commands, until it has them,
    /// stops being wanted (its surface closed) or two frames pass without them (it won't come).
    asked: Option<(Wanted, u8)>,
    /// Typing is swallowed until then: a field the person asked for didn't open.
    swallow_until: f64,
    /// The engine was asked for the image senders (and given the settings file's) this run.
    images_asked: bool,
    /// The letter that last opened a field, and whether it has come back up (`App::blocks_opener`).
    opener: Option<(char, bool)>,
    /// A mailbox just opened: its list holds its top until then while its pages land, unless
    /// the person moves the cursor off its first row.
    top_until: f64,
    /// Until when the list is kept at its top after new mail landed there.
    stick_until: f64,
    /// A restored place's scroll, applied once its list has rows.
    restore_scroll: Option<f32>,
    /// A restored place's cursor whose row isn't here yet (further down, or gone), and until when
    /// it's waited for.
    restore_cursor: Option<(crate::mail::Item, Instant)>,
    /// What the account being removed hadn't sent.
    unsent: Vec<crate::compose::Draft>,
    /// "Remind me if no reply" chosen on a conversation: its words, for the engine's answer.
    followup_notice: Option<(String, Option<String>)>,
    /// What was asked of a conversation just opened, whose messages aren't here yet.
    when_read: Option<(inbox_api::Key, Event, Instant)>,
    /// The row chosen for a list that had none (rest_cursor): not the person's choice.
    rested: Option<crate::mail::Item>,
    /// The notice's emptying bar, for the notice it belongs to.
    pub notice_timer: Option<(u64, rune::Tween<[f32; 4]>)>,
    /// What the bar was made for: the notice, when it goes, since when it stood still.
    notice_stamp: Option<(u64, u64, Option<u64>)>,
    /// A message's notice the app keeps saying where it is (`tend_send_notice`): the notice's id,
    /// the message's, and when its hold ends.
    send_notice: Option<(u64, u64, f64)>,
    /// What the rows of messages in their hold last said (`parts::compose::hold_words`): the rows
    /// and Sent's strip count down with the card (N1).
    hold_said: Vec<(u64, String)>,
    /// The keys were on the notice's button last frame (its time stands still meanwhile).
    notice_focused: bool,
    /// A notice that came where none was up, and the frame it came in: drawn from the next frame
    /// on, so it enters on its own motion (`notice::notice`'s `entering`).
    notice_entering: Option<(u64, u64)>,
    /// Frames polled so far (`notice_entering`'s clock).
    frames: u64,
    /// Lasting problems already said (`tend_troubles`), by account (None: offline).
    troubles: HashMap<Option<String>, TroubleSaid>,
    /// Accounts the person asked to try again, and when that try ended (None: still going): one
    /// still failing a moment after says so again.
    retried: Vec<(String, Option<f64>)>,
    pub accounts: Accounts,
    /// The engine couldn't open the profile.
    pub fault: Option<Fault>,
    /// A Google sign-in page waiting for a frame that can open the browser.
    sign_in_page: Option<Zeroizing<String>>,
    #[cfg(not(target_arch = "wasm32"))]
    callback: Option<crate::accounts::Callback>,
    /// The Google client configuration's path from the settings file, if it names one.
    google_saved: Option<std::path::PathBuf>,
    profile: Profile,
    pub(crate) headless: bool,
    /// The conversation Quick Look was opened over, while it may be up (headless: as if it were).
    quick_look_over: Option<inbox_api::Key>,
    /// Inbox's own Quick Look, where the system has no panel (preview.rs).
    pub(crate) preview: Option<crate::preview::Preview>,
    /// The preview's picture and whether it had finished decoding at the last poll: the frame
    /// that draws it (or another one) is asked for when either changes.
    preview_ready: Option<([u8; 32], bool)>,
    /// A headless run paced to the wall clock (`--realtime`): it lets the engine work between
    /// frames as a window does, rather than waiting for it.
    realtime: bool,
    store: Store,
    #[cfg(not(target_arch = "wasm32"))]
    control: control::Control,
    #[cfg(not(target_arch = "wasm32"))]
    native_control: native_control::NativeControl,
    metrics: Metrics,
    /// Sender HTML: the documents the reader shows and their preparation.
    pub html: Html,
    /// The engine request that opened the conversation in the reader, which closing it names.
    open_request: Option<u64>,
    /// The message being written and those on their way.
    pub composer: Composer,
    /// Only the latest request to open a saved draft may change the composer.
    continue_request: Option<u64>,
    /// Drafts continued from an account's Drafts: the account and entry each one continues.
    continued: HashMap<String, (String, String)>,
    /// The directory revision the outbox last listed drafts for.
    composer_dir: u64,
    /// "Open in browser" files, removed as the app quits.
    opened_files: std::cell::RefCell<Vec<std::path::PathBuf>>,
    /// The find marks last asked for: (query, formatted messages laid out, documents installed).
    find_marks_for: Option<(String, Vec<String>, u64)>,
    /// The formatted match last made current.
    find_current_for: Option<(String, usize)>,
    /// The app's place in the system: its menu bar, window title and frame (`native`).
    pub(crate) native: crate::native::Native,
    /// "Now", the zone and the hour setting kept current (`clock`).
    ticker: crate::clock::Ticker,
    /// The first run's "Add your mail" was shown and closed (store::Frame::welcomed).
    welcomed: bool,
    /// The first minutes' coach (coach.rs): showing, finished or skipped once (store::Frame::coached),
    /// and due once the first account added from the first-run page has mail listed.
    pub(crate) coach: Option<crate::coach::Coach>,
    /// The first run (onboard/): its pages in place of the app until an account of the person's
    /// own is here, then the hand-off into the inbox.
    pub(crate) onboard: crate::onboard::Onboard,
    coached: bool,
    coach_due: bool,
    /// An address whose sign-in waited on the browser when the app last closed (7N5).
    signing_in: Option<String>,
    /// Microsoft accounts other profiles remember (kept as they are when this one saves), and
    /// whether this profile's changed since the last save.
    ms_other: Vec<(String, String, String)>,
    ms_dirty: bool,
    /// An account was just added and the directory doesn't list it yet: the first run's sheet
    /// isn't opened again meanwhile ("no accounts" for a moment).
    just_added: bool,
    /// Polls left to give the new account's list the keys (focus_list_after_add).
    focus_list_tries: u8,
    /// When the app last asked every account for new mail (launch, a wake, Check for new mail);
    /// None until the first, at launch once the accounts are known.
    checked: Option<Instant>,
    /// Settings › Agents: the person's own agents on this Mac.
    pub agents: crate::agents::Agents,
}

/// Timings for INBOX_METRICS=1: launch to the first list landing and to the frame after it,
/// every five seconds the longest the app spent between frames taking the engine's news, and
/// for each conversation the person opens, the time to its first readable message and to all.
struct Metrics {
    opened: Option<(Key, Instant, bool)>,
    /// The cursor's conversation since the key that moved it there, until its page is complete
    /// (`thread::page_complete`): "inbox: reader complete N ms".
    stepped: Option<(Key, Instant)>,
    /// What of the stepped-to page has come: its page, its bodies, its formatting (ms).
    stage: [Option<f64>; 3],
    /// The first conversation shown after launch is complete ("inbox: reader at launch").
    launch_reader: bool,
    /// The opened conversation, until one of its messages shows as sender HTML.
    formatted: Option<(Key, Instant)>,
    launched: Instant,
    landed: Option<Duration>,
    painted: bool,
    report: bool,
    window: Option<Instant>,
    longest_poll: Duration,
    polls: u32,
}

/// How long a way to another Mac may take to be ready, and how long until it's tried again.
#[cfg(not(target_arch = "wasm32"))]
const TOWARD_LIMIT: Duration = Duration::from_secs(10);
#[cfg(not(target_arch = "wasm32"))]
const TOWARD_AGAIN: Duration = Duration::from_secs(30);
/// The largest file one request carries to another Mac.
#[cfg(not(target_arch = "wasm32"))]
const MAX_CARRIED: u64 = 22 * 1024 * 1024;

/// A request that went with the server that alone could answer it.
enum Parted {
    Mail(Box<Req>),
    Compose(crate::compose::Ask),
}

#[cfg(not(target_arch = "wasm32"))]
struct Toward {
    way: Mailer,
    to: String,
    ready: bool,
    over: bool,
    since: Instant,
}

/// A file between this Mac and the one the mail is read through.
#[cfg(not(target_arch = "wasm32"))]
enum Carried {
    Here(Box<(Req, Result<Answer, Fault>)>),
    There(Box<(Option<Command>, Pending)>),
}

/// Only the server it's asked of can answer it.
fn pinned(c: &Command) -> bool {
    c.server_scoped() || !c.portable()
}

/// "Now" in the person's zone (`clock::Ticker` keeps it current).
fn local_clock() -> LocalClock {
    LocalClock::now()
}

impl App {
    pub fn new(saved: Saved, store: Store, profile: Profile, headless: bool, launched: Instant) -> App {
        let Saved { mut settings, google, synced, frame, mac, session } = saved;
        let ticker = crate::clock::Ticker::start(headless);
        // Settings saved under a retired preset or layout (Runway, Editorial, Shelf) open in
        // Column, the one desktop layout.
        if settings.preset != inbox_core::PresetId::Column {
            settings.preset = inbox_core::PresetId::Column;
        }
        let waker: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
        let slot = waker.clone();
        let wake = move || {
            if let Some(w) = slot.lock().ok().and_then(|g| g.clone()) {
                w();
            }
        };
        let html_wake: Arc<dyn Fn() + Send + Sync> = {
            let slot = waker.clone();
            Arc::new(move || {
                if let Some(w) = slot.lock().ok().and_then(|g| g.clone()) {
                    w();
                }
            })
        };
        // A person's theme files: read now, so the first frame is drawn in the chosen one, and
        // watched from here on.
        crate::themes::start(&profile.path, profile.disposable, {
            let slot = waker.clone();
            Arc::new(move || {
                if let Some(w) = slot.lock().ok().and_then(|g| g.clone()) {
                    w();
                }
            })
        });
        let html_ca = inbox_api::lab_var_os!("INBOX_FIXTURE_CA").map(std::path::PathBuf::from).filter(|_| profile.fixture);
        let mut html = Html::new(html_wake, &profile.path, profile.fixture, html_ca);
        // Senders whose pictures show without asking, as kept in Settings › Images.
        html.set_trusted_senders(settings.trusted_senders.iter().cloned());
        let service_failure = crate::mailer::ServiceFailure::default();
        let (engine, fault) = match Mailer::open(&profile, headless, &service_failure, wake) {
            Ok(e) => (Some(e), None),
            Err(f) => (None, Some(f)),
        };
        let servers = crate::servers::Servers::default();
        let remote = crate::remote::Remote::new(engine.as_ref().is_some_and(Mailer::remote));
        let outgoing_sub = engine.as_ref().map(Mailer::subscribe_outgoing);
        let repairs = engine.as_ref().map(Mailer::subscribe_repair);
        let sign_in_sub = engine.as_ref().map(Mailer::subscribe_sign_in);
        let repair_sub = engine.as_ref().map(Mailer::subscribe_repair);
        let draft_sub = engine.as_ref().map(Mailer::subscribe_drafts);
        // Drafts live beside the mail (the demo's, until the engine keeps them).
        let mut composer = Composer::new(Some(&profile.path));
        crate::mail::smart::load(&profile.path);
        composer.outbox.comes_back = engine.as_ref().is_some_and(Mailer::remote);
        let transfers = engine.as_ref().map(Mailer::subscribe_transfers);
        let mut app = App {
            welcomed: false,
            coach: None,
            coached: false,
            coach_due: false,
            onboard: crate::onboard::Onboard::default(),
            signing_in: None,
            ms_other: Vec::new(),
            ms_dirty: false,
            just_added: false,
            focus_list_tries: 0,

            checked: None,
            transfers,
            mail: Mail::new(settings, local_clock(), &synced),
            engine,
            pending: HashMap::new(),
            servers,
            server_now: None,
            macs: None,
            macs_said: None,
            moved_at: None,
            asked_of: HashMap::new(),
            parted: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            toward: None,
            #[cfg(not(target_arch = "wasm32"))]
            carried: std::sync::mpsc::channel(),
            remote,
            #[cfg(target_arch = "wasm32")]
            service_was: None,
            #[cfg(target_arch = "wasm32")]
            updated: None,
            #[cfg(target_arch = "wasm32")]
            keyboard: None,
            service_failure,
            link_away: None,
            link_opened: false,
            link_last: inbox_client::Link::Connecting,
            link_said: None,
            repair_dismissed: None,
            waker,
            reply: TextEdit::new(""),
            query: TextEdit::new(""),
            find: TextEdit::new(""),
            deferred: Vec::new(),
            reader_place: None,
            placed: None,
            quiet_back: false,
            window_width: std::cell::Cell::new(0.0),
            window_height: std::cell::Cell::new(0.0),
            focus_next: None,
            asked: None,
            swallow_until: f64::NEG_INFINITY,
            images_asked: false,
            opener: None,
            top_until: f64::NEG_INFINITY,
            stick_until: f64::NEG_INFINITY,
            restore_scroll: None,
            restore_cursor: None,
            rested: None,
            continue_request: None,
            continued: HashMap::new(),
            when_read: None,
            unsent: Vec::new(),
            followup_notice: None,
            notice_timer: None,
            notice_stamp: None,
            send_notice: None,
            hold_said: Vec::new(),
            notice_focused: false,
            notice_entering: None,
            frames: 0,
            troubles: HashMap::new(),
            retried: Vec::new(),
            accounts: Accounts::default(),
            fault,
            sign_in_page: None,
            #[cfg(not(target_arch = "wasm32"))]
            callback: None,
            google_saved: google,
            profile,
            headless,
            quick_look_over: None,
            preview: None,
            preview_ready: None,
            realtime: headless && std::env::args().any(|a| a == "--realtime"),
            store,
            #[cfg(not(target_arch = "wasm32"))]
            control: control::Control::default(),
            #[cfg(not(target_arch = "wasm32"))]
            native_control: native_control::NativeControl::default(),
            html,
            open_request: None,
            opened_files: std::cell::RefCell::new(Vec::new()),
            find_marks_for: None,
            find_current_for: None,
            composer,
            composer_dir: u64::MAX,
            outgoing_sub,
            repairs,
            draft_sub,
            sign_in_sub,
            repair_sub,
            native: crate::native::Native::default(),
            ticker,
            metrics: Metrics { launch_reader: false, stage: [None; 3], stepped: None, opened: None, formatted: None, launched, landed: None, painted: false, report: std::env::var_os("INBOX_METRICS").is_some(), window: None, longest_poll: Duration::ZERO, polls: 0 },
            agents: crate::agents::Agents::new(headless),
        };
        app.sync_drafts();
        if let Some(frame) = frame {
            app.mail.set_nav_hidden(frame.nav_hidden);
            app.mail.set_bundles(frame.bundles);
            app.mail.set_recent(frame.recent.clone());
            app.mail.set_labels(frame.labels.clone());
            // Only this profile's: an id from another profile's database means something else there.
            let here = app.profile.path.display().to_string();
            let ops: Vec<i64> = frame.ops_following.iter().filter(|(p, _)| *p == here).map(|(_, op)| *op).collect();
            app.mail.follow_ops(&ops);
            app.welcomed = frame.welcomed;
            app.coached = frame.coached;
            app.signing_in = frame.signing_in.iter().find(|(p, _)| *p == here).map(|(_, a)| a.clone());
            app.accounts.ms_accounts = frame.microsoft.iter().filter(|(p, _, _)| *p == here).map(|(_, n, id)| (n.clone(), id.clone())).collect();
            app.ms_other = frame.microsoft.iter().filter(|(p, _, _)| *p != here).cloned().collect();
            let ids = app.accounts.ms_accounts.iter().map(|(n, _)| n.clone()).collect();
            app.mail.set_microsoft(ids);
            app.mail.set_agent_unsub_ok(frame.agent_unsubscribe);
        }
        // OpenCode's state, for what uses it outside Settings (unsubscribing through its agent),
        // and the screener's.
        app.ask_opencode();
        app.mail.screen_refresh();
        app.native.prefs = mac.unwrap_or_default();
        // The mailbox the person left, before the first list is asked for (`native::session`).
        crate::native::begin(&mut app, session);
        // Pre-warm rune::text::measure's fallback font tables once at launch (Emoji, Math, CJK,
        // Cyrillic, Arabic) so scrolling onto the first non-ASCII subject never drops a frame.
        let _ = rune::text::measure("\u{034F}\u{2500}\u{2728}\u{1F384}\u{FE0F}🎉∑中あ한Аب", &[], crate::parts::rows::column::ROW_TEXT, None);
        if headless {
            app.settle(Duration::from_secs(30));
        }
        app
    }

    /// The Mac choices changed (`native`): kept with the settings.
    pub(crate) fn save_mac(&self) {
        self.store.save_mac(self.native.prefs.clone());
    }

    /// The window's place changed (`native::session`).
    pub(crate) fn save_session(&self, session: &crate::native::Session) {
        self.store.save_session(session.clone());
    }

    /// A request of the app's own Mac side (the inbox watch); its answer goes back there.
    pub(crate) fn submit_native(&mut self, c: Command) -> Option<u64> {
        self.submit(c, Pending::Native)
    }

    /// The message being written, saved now rather than after the pause the composer waits for:
    /// its fields (caret included) go to the outbox at once. With `wait` (quitting) the engine's
    /// answer is waited for too, up to that long, since the engine drops work still queued when
    /// it stops; a draft the engine was still beginning gets a second save once it is begun.
    /// Returns whether the draft is kept: false when the engine refused the save (a full disk) or
    /// didn't answer in time.
    pub(crate) fn save_writing(&mut self, wait: Option<Duration>) -> bool {
        // Quitting: a mail action the engine hasn't recorded yet (E a moment ago, a whole
        // mailbox's archive) goes to it first and its answer is waited for, since the engine
        // drops what's still queued when it stops (5B2).
        if let Some(limit) = wait {
            let end = Instant::now() + limit;
            while self.mail.actions_on_the_way() && Instant::now() < end {
                self.drain(0.0, None);
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        if self.composer.draft.is_none() {
            return true;
        }
        // What's typed in To, Cc or Bcc and not yet a token is kept only in memory for an
        // account's draft (the engine stores recipients): it becomes tokens first, as closing the
        // composer does, so a quit mid-address keeps it.
        self.composer.settle();
        self.composer.save_now();
        self.pump_compose();
        let Some(limit) = wait else { return !self.native.draft_unsaved };
        let end = Instant::now() + limit;
        let saving = |s: &App| s.pending.values().any(|p| matches!(p, Pending::Compose(_)));
        for round in 0..2 {
            while saving(self) && Instant::now() < end {
                self.drain(0.0, None);
                self.pump_compose();
                std::thread::sleep(Duration::from_millis(1));
            }
            if round == 0 && self.composer.draft.as_ref().is_some_and(|d| !d.pending()) {
                self.composer.save_now();
                self.pump_compose();
            }
        }
        !saving(self) && !self.native.draft_unsaved
    }

    /// Wakes the window's poll from another thread.
    fn wake_up(&self) -> Arc<dyn Fn() + Send + Sync> {
        let slot = self.waker.clone();
        Arc::new(move || {
            if let Some(w) = slot.lock().ok().and_then(|g| g.clone()) {
                w();
            }
        })
    }

    /// The engine, for the app quitting to stop it (`native`).
    pub(crate) fn take_engine(&mut self) -> Option<Mailer> {
        #[cfg(not(target_arch = "wasm32"))]
        if self.engine.as_ref().is_some_and(Mailer::remote) { control::finish(self); }
        self.engine.take()
    }

    /// A new account's address while its sign-in waits on the browser (not signing one in again).
    fn waiting_address(&self) -> Option<String> {
        let f = &self.accounts.form;
        (matches!(f.status, Status::Opening | Status::Browser | Status::Finishing) && f.reauth.is_none() && f.modify.is_none()).then(|| f.address.text.trim().to_owned()).filter(|a| !a.is_empty())
    }

    /// Keeps the frame as the person left it (store::Frame).
    pub fn save_panes(&self) {
        self.store.save_frame(crate::store::Frame { nav_hidden: self.mail.nav_hidden(), bundles: self.mail.bundles(), recent: self.mail.recent().to_vec(), welcomed: self.welcomed, labels: self.mail.labels().clone(), ops_following: self.mail.ops_waiting().into_iter().map(|op| (self.profile.path.display().to_string(), op)).collect(), signing_in: self.waiting_address().map(|a| (self.profile.path.display().to_string(), a)).into_iter().collect(), microsoft: self.ms_other.iter().cloned().chain(self.accounts.ms_accounts.iter().map(|(n, id)| (self.profile.path.display().to_string(), n.clone(), id.clone()))).collect(), agent_unsubscribe: self.mail.agent_unsub_ok(), coached: self.coached });
    }

    /// A notice that came where none was up isn't drawn until the next frame (`notice_entering`).
    pub fn notice_entering(&self) -> bool {
        self.notice_entering.is_some()
    }

    /// A new notice gets a fresh timer bar, one whose time stood still or goes on again a bar from
    /// where it stood; none keeps none.
    fn sync_notice(&mut self) {
        let shown = self.mail.notice_time();
        let stamp = shown.map(|(id, _, due, paused)| (id, due.to_bits(), paused.map(f64::to_bits)));
        if self.notice_stamp != stamp {
            // One coming where none was up enters on its own frame; one taking another's place
            // changes in place.
            self.notice_entering = match (self.notice_stamp, stamp) {
                (None, Some((id, ..))) => Some((id, self.frames)),
                (_, None) => None,
                _ => self.notice_entering,
            };
            self.notice_stamp = stamp;
            let region = crate::shell::notice_region(self, self.window_width.get());
            let now = self.mail.last_now();
            // One saying something under way ("Sending…", "Undoing…") has no bar: what it waits
            // for has no time to show.
            let under_way = matches!(self.mail.notice(), crate::mail::Notice::Shown { text, undo: UndoRef::None, .. } if text == crate::words::SENDING || text == crate::words::UNDOING);
            self.notice_timer = shown.filter(|_| !under_way).map(|(id, secs, due, paused)| {
                let at = paused.unwrap_or(now);
                let left = ((due - at) / secs.max(0.01)).clamp(0.0, 1.0) as f32;
                (id, crate::parts::notice::timer(left, due - at, paused.is_some(), crate::parts::notice::width_for(&self.mail, region)))
            });
        }
    }

    /// A message's notice follows it (W5): in its hold, when it goes, counting down, with Undo;
    /// past it, "Sending…" while it's handed over; "Sent" a moment once the server has it, or
    /// "Waiting to send" when it can't go yet. The same notice saying the next thing, in place:
    /// none comes afresh, and Z's history is untouched. A refusal or a doubt says itself
    /// (`happened`): "Sending…" makes way for it.
    fn tend_send_notice(&mut self, now: f64, tx: &mut Tx) {
        use crate::compose::SendState;
        let crate::mail::Notice::Shown { id, kind: NoticeKind::Sent, undo, due, text, .. } = self.mail.notice() else {
            self.send_notice = None;
            return;
        };
        let (id, due, said, held_out) = (*id, *due, text.clone(), if let UndoRef::Send(out) = undo { Some(*out) } else { None });
        // A hold's notice just put up (Send, Send now, Send again, one found on its way after a
        // restart): followed from now on. Not an invitation's answer, nor a message going up in
        // parts (its own notice says how far).
        if let Some(out) = held_out
            && self.send_notice.is_none_or(|(n, ..)| n != id)
        {
            let held = self.composer.outbox.outgoing.iter().any(|o| o.id == out && matches!(o.state, SendState::Held { .. }) && o.progress.is_none());
            self.send_notice = (held && !self.composer.outbox.is_answer(out)).then_some((id, out, due));
        }
        let Some((_, out, ends)) = self.send_notice.filter(|(n, ..)| *n == id) else { return };
        let state = self.composer.outbox.outgoing.iter().find(|o| o.id == out).filter(|o| o.progress.is_none()).map(|o| o.state.clone());
        let (next, undo, secs) = match state {
            Some(SendState::Held { .. }) if now < ends => {
                let left = (ends - now).ceil().max(1.0);
                tx.wake_at(ends - (left - 1.0));
                (crate::words::sends_in(left as u64), None, None)
            }
            // Past its hold, being handed over: "Sending…" stays while it is (a slow server), up to
            // a minute, until it says how it went.
            Some(SendState::Held { .. }) if said == crate::words::SENDING => {
                if due - now < 1.0 && now - ends < SENDING_MAX {
                    let (_, fx) = self.mail.renotice(id, None, said, None, Some(SENDING_SECS), now);
                    self.run(fx, Some(tx));
                }
                return;
            }
            Some(SendState::Held { .. }) => (crate::words::SENDING.to_owned(), Some(UndoRef::None), Some(SENDING_SECS)),
            Some(SendState::Sent) => (crate::words::SENT.to_owned(), Some(UndoRef::None), Some(SENT_SECS)),
            Some(SendState::Waiting) => ("Waiting to send".to_owned(), Some(UndoRef::None), Some(crate::mail::NOTICE_SECS)),
            // Refused, not sure it went, back as a draft, going up in parts: its own notice says
            // so, which "Sending…" was keeping waiting.
            _ => {
                self.send_notice = None;
                if said == crate::words::SENDING {
                    let fx = self.mail.step(Event::DismissNotice, now);
                    self.run(fx, Some(tx));
                }
                return;
            }
        };
        if matches!(state, Some(SendState::Sent | SendState::Waiting)) {
            self.send_notice = None;
        }
        if next != said {
            let (_, fx) = self.mail.renotice(id, None, next, undo, secs, now);
            self.run(fx, Some(tx));
        }
    }

    /// Undo on a message in its hold has an answer (S5): its draft is back ("Undoing…" says
    /// "Undone"), or it couldn't be taken back and what says why ("too late", another Mac's)
    /// takes the notice's place.
    fn undo_settled(&mut self, back: bool, now: f64) {
        let crate::mail::Notice::Shown { id, text, .. } = self.mail.notice() else { return };
        if text != crate::words::UNDOING {
            return;
        }
        let id = *id;
        let fx = if back { self.mail.renotice(id, None, crate::words::UNDONE.to_owned(), None, Some(UNDONE_SECS), now).1 } else { self.mail.step(Event::DismissNotice, now) };
        self.run(fx, None);
    }

    /// Where the open conversation's page goes: now, where the reader is drawn, and it counts as
    /// placed; else kept until the change that first draws it (`place_reader`). Asked for with no
    /// conversation open (a page read ahead under the cursor), it goes nowhere.
    fn place_page(&mut self, place: crate::mail::Opening, tx: &mut Tx) {
        let Some(key) = self.mail.open_key().cloned() else { return };
        if crate::shell::zen::reader_visible(self) {
            self.scroll_reader(&place, tx);
            self.placed = Some(key);
        } else {
            self.reader_place = Some((key, place));
        }
    }

    fn scroll_reader(&self, place: &crate::mail::Opening, tx: &mut Tx) {
        match place {
            crate::mail::Opening::Message(id) => {
                let (key, at) = thread::reveal_at(&self.mail, id);
                tx.scroll_key_to(key, at);
            }
            crate::mail::Opening::At(y) => tx.scroll_to_y(thread::KEY, *y),
        }
    }

    /// The change that first draws the open conversation's page (an open from the list, J or K)
    /// draws it where it goes, never at its top first: where it was asked to go while it waited,
    /// else where the person left it this session, else its first new or newest message
    /// (`Mail::opening`). Placing it as the page lands wasn't enough (Ryan, 2026-12-03: a
    /// six-message conversation opened at its first): a page read ahead under the cursor lands
    /// before the conversation opens, with no reader to place.
    fn place_reader(&mut self, tx: &mut Tx) {
        let open = self.mail.open_key().filter(|_| !self.mail.composing_new()).cloned();
        if self.reader_place.as_ref().is_some_and(|(k, _)| Some(k) != open.as_ref()) {
            self.reader_place = None;
        }
        let Some(key) = open.filter(|_| crate::shell::zen::reader_visible(self)) else {
            if self.mail.open_key().is_none() {
                self.placed = None;
            }
            return;
        };
        if self.placed.as_ref() == Some(&key) {
            return;
        }
        let place = self.reader_place.take().map(|(_, p)| p).or_else(|| self.mail.opening());
        if let Some(p) = place {
            self.scroll_reader(&p, tx);
        }
        self.placed = Some(key);
    }

    /// The cursor always has a place: a list that comes up with none puts it on the first
    /// row, so the first key acts and the reader has something to preview. Returns that row.
    fn rest_cursor(&mut self) -> Option<String> {
        let m = &self.mail;
        // Drafts has its own cursor over the drafts.
        if m.cursor().is_some() || !m.list_shown() || *m.overlay() != Overlay::None || m.list().items().is_empty() || m.arriving() || (m.in_drafts() && m.finder().is_none()) {
            return None;
        }
        let fx = self.mail.step(Event::Move(1), 0.0);
        // Put there for the first key, not shown filled until one moves it.
        self.mail.cursor_unshown();
        self.run(fx, None);
        self.rested = self.mail.cursor();
        self.mail.cursor().map(|i| crate::mail::item_key(&i))
    }

    fn run(&mut self, effects: Vec<Effect>, mut tx: Option<&mut Tx>) {
        // Scrolling and focus need a frame's Tx: without one (an answer taken while headless
        // runs settle) they wait for the next frame instead of being lost.
        let effects = if tx.is_none() {
            let (later, now): (Vec<Effect>, Vec<Effect>) = effects.into_iter().partition(|e| matches!(e, Effect::RevealMessage(_) | Effect::KeepMessage(_) | Effect::FocusMessage(_) | Effect::FocusKey(_) | Effect::RevealKey(..) | Effect::ScrollReader(_) | Effect::ConfirmUnsubscribe(..) | Effect::RevealMatch(..)));
            self.deferred.extend(later);
            now
        } else {
            let mut all = std::mem::take(&mut self.deferred);
            all.extend(effects);
            all
        };
        for effect in effects {
            match effect {
                Effect::Save => {
                    self.store.save(self.mail.settings());
                    // Senders whose pictures show without asking: the engine's list once it has
                    // answered (Settings › Images), the settings file's until then.
                    let trusted: Vec<String> = match &self.composer.outbox.image_senders {
                        Some(list) => list.iter().map(|s| s.sender.clone()).collect(),
                        None => self.mail.settings().trusted_senders.iter().cloned().collect(),
                    };
                    self.html.set_trusted_senders(trusted);
                }
                Effect::SavePanes => self.save_panes(),
                Effect::Draft(act) => match act {
                    crate::mail::DraftAct::Discard(id) => {
                        if self.composer.draft.as_ref().is_some_and(|d| d.id == id) {
                            self.composer.draft = None;
                            self.mail.compose_closed();
                        }
                        self.composer.outbox.discard(&id, crate::compose::now_ms());
                        self.sync_drafts();
                    }
                    crate::mail::DraftAct::UndoDiscard => {
                        // Back in the Drafts list, closed: the engine's comes back by Happened::Back.
                        self.quiet_back = true;
                        if self.composer.outbox.undo_discard().is_some() {
                            self.quiet_back = false;
                        }
                        self.sync_drafts();
                    }
                },
                Effect::WakeAt(due) => {
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.wake_at(due);
                    }
                }
                Effect::HtmlLanded => self.sync_html(true),
                Effect::AllowChanges(account) => self.allow_changes(account),
                Effect::Label(act) => self.label(act, tx.as_deref_mut()),
                Effect::KeepAccount => {
                    self.accounts.held_remove = None;
                    self.accounts.revision += 1;
                }
                Effect::DismissRepair => self.dismiss_repair(),
                Effect::ThemesFolder => crate::themes::open_folder(),
                Effect::NewTheme => {
                    if let Ok(id) = crate::themes::new_theme() {
                        let fx = self.mail.step(Event::SetTheme(id), 0.0);
                        self.run(fx, tx.as_deref_mut());
                    }
                }
                Effect::DownloadAnyway(on) => {
                    let _sent = self.submit(Command::DownloadAnyway { on }, Pending::Repair);
                }
                Effect::Compose(act) => self.compose(act, tx.as_deref_mut()),
                Effect::OpenHtml(id) => self.open_html(&id),
                Effect::Copy(text) => {
                    if let Some(tx) = tx.as_deref_mut() {
                        if self.headless {
                            eprintln!("inbox: copy {text}");
                        }
                        tx.copy(text);
                    }
                }
                #[cfg(target_arch = "wasm32")]
                Effect::OpenFile { path, name, .. } => crate::web::download(&path.to_string_lossy(), &name),
                #[cfg(not(target_arch = "wasm32"))]
                Effect::OpenFile { path, name, detected } => {
                    let Some(copy) = crate::mail::files::named_copy(&path, &name, detected.as_deref()) else { continue };
                    if self.headless {
                        eprintln!("inbox: open attachment {}", copy.display());
                    } else {
                        open_file(&copy);
                    }
                }
                Effect::QuickLook { files, at, part } => {
                    // Each file as a copy under its own name (what Quick Look shows as its title),
                    // with its own type. A copy that can't be made (the file gone from the cache)
                    // is left out and the pressed file keeps its own place, never the next one's;
                    // when its own copy is the one missing, nothing shows.
                    let mut pressed = None;
                    let mut copies: Vec<(std::path::PathBuf, Option<String>)> = Vec::new();
                    for (i, (p, n, d)) in files.iter().enumerate() {
                        if let Some(copy) = crate::mail::files::named_copy(p, n, d.as_deref()) {
                            if i == at {
                                pressed = Some(copies.len());
                            }
                            copies.push((copy, d.clone()));
                        }
                    }
                    let Some(at) = pressed else { continue };
                    let named: Vec<std::path::PathBuf> = copies.iter().map(|(p, _)| p.clone()).collect();
                    let own = || crate::preview::Preview::new(copies.clone(), at);
                    // The last look, at the copies by their real names: a copy the panel would
                    // draw with a web view, or a kind it has no safe viewer for, shows in Inbox's
                    // own preview instead; Space never opens a file in its app.
                    if named.len() != files.len() || !named.iter().all(|p| crate::mail::files::quick_look_copy_ok(p)) {
                        if self.headless {
                            eprintln!("inbox: quick look {} ({} of {})", named.get(at).map_or_else(|| "own".to_owned(), |p| p.display().to_string()), at + 1, named.len());
                        } else {
                            // One panel at a time: Inbox's own replaces the system's.
                            inbox_mac::quick_look_close();
                        }
                        self.quick_look_over = self.mail.reader().key.clone();
                        self.preview = Some(own());
                        continue;
                    }
                    let rect = thread::file_rect(&part);
                    self.quick_look_over = self.mail.reader().key.clone();
                    if self.headless {
                        eprintln!("inbox: quick look {} ({} of {}) at {:?}", named[at].display(), at + 1, named.len(), rect);
                        self.preview = Some(own());
                    } else {
                        // One panel at a time: the system's replaces Inbox's own.
                        self.preview = None;
                        if inbox_mac::quick_look(&named, at, rect) == inbox_mac::QuickLook::Unavailable {
                            self.preview = Some(own());
                        }
                    }
                }
                // N or P with the panel up: it follows to the message's first file here.
                Effect::QuickLookFollow { files, at, part } => {
                    if self.quick_look_up() {
                        let named: Vec<std::path::PathBuf> = files.iter().filter_map(|(p, n, d)| crate::mail::files::named_copy(p, n, d.as_deref())).collect();
                        if named.len() == files.len() && named.iter().all(|p| crate::mail::files::quick_look_copy_ok(p)) {
                            let rect = thread::file_rect(&part);
                            // Inbox's own follows too (preview.rs).
                            if let Some(p) = &mut self.preview {
                                p.follow(named.iter().cloned().zip(files.iter().map(|(_, _, d)| d.clone())).collect(), at);
                            }
                            if self.headless {
                                eprintln!("inbox: quick look follows to {} ({} of {}) at {:?}", named[at].display(), at + 1, named.len(), rect);
                            } else if self.preview.is_none() {
                                quick_look(&named, at, rect);
                            }
                        }
                    }
                }
                Effect::QuickLookClose => self.close_quick_look(),
                Effect::SaveDialog { message, part, name } => {
                    let Some(tx) = tx.as_deref_mut() else { continue };
                    let options = rune::FileDialogOptions { title: "Save Attachment".to_owned(), directory: dirs_downloads(), file_name: Some(name), filters: Vec::new() };
                    tx.save_file(options, move |s: &mut App, result: rune::FileDialogResult, tx: &mut Tx| match result {
                        Ok(Some(to)) => s.send(Event::SaveFileTo(message, part, to), tx),
                        Ok(None) => {}
                        Err(e) => eprintln!("inbox: save dialog: {e}"),
                    });
                }
                // The engine can't yet unsubscribe (it doesn't expose List-Unsubscribe or send
                // the one-click POST): a stub says what it would do.
                // The same question from every way in, at the message's own link.
                Effect::ConfirmUnsubscribe(id, way) => {
                    if let Some(tx) = tx.as_deref_mut() {
                        let menu = crate::mail::unsub::confirm_menu(&way, self.mail.agent_unsub_ok());
                        let anchor = format!("unsubscribe-{id}");
                        tx.popup_menu(menu, anchor, move |s: &mut App, picked, tx| match picked {
                            Some("yes") => s.send(Event::UnsubscribeNow(id.clone()), tx),
                            Some("page") => s.send(Event::UnsubscribePage(id.clone()), tx),
                            _ => {}
                        });
                    }
                }
                Effect::OpenMessageLink(url) => {
                    if let Some(tx) = tx.as_deref_mut() {
                        self.html_event(inbox_html_rune::HtmlViewEvent::OpenLink(url), tx);
                    }
                }
                Effect::OpenUrl(url) => {
                    if self.headless {
                        eprintln!("inbox: open link {url}");
                    }
                    if let Some(tx) = tx.as_deref_mut() {
                        let _refused = tx.open_url(&url);
                    }
                }
                Effect::Quiet(act) => self.quiet_act(act),
                Effect::FollowOutgoing(id) => {
                    // An invitation's answer: its hold says what it is, Undo takes it back, and a
                    // changed answer takes the held one's place (round 18).
                    if let Some((message, p)) = self.mail.invite_answer_of(id) {
                        for out in self.composer.outbox.mark_answer(id, message, crate::words::answer_held(&p)) {
                            self.mail.forget_send(out);
                        }
                    }
                    self.composer.outbox.changed(id);
                }
                // The system's print panel where there is one (native/print.rs), else the browser.
                Effect::Print => {
                    if !crate::native::print(self) {
                        self.print_conversation();
                    }
                }
                Effect::SendFeedback => {
                    if let Some(tx) = tx.as_deref_mut() {
                        crate::native::feedback(self, tx);
                    }
                }
                Effect::ReportIssue => {
                    if let Some(tx) = tx.as_deref_mut() {
                        crate::native::report_issue(self, tx);
                    }
                }
                Effect::RevealMatch(id, nth) => {
                    if let Some(at) = self.html.set_current_match(&id, Some(nth))
                        && let Some(tx) = tx.as_deref_mut()
                    {
                        thread::reveal_in_html(&id, at, crate::mail::FIND_AT, tx);
                    }
                }
                Effect::ScrollReader(y) => {
                    if let Some(tx) = tx.as_deref_mut() {
                        self.place_page(crate::mail::Opening::At(y), tx);
                    }
                }
                Effect::RevealKey(key, at) => {
                    // A part of Settings that lives in Advanced, or on an account's own page, is
                    // opened first (⌘K's "Settings: …", Draft with OpenCode's Connect); its
                    // heading is marked while Settings stays open.
                    if *self.mail.overlay() == crate::mail::Overlay::Settings {
                        crate::parts::settings::mark_section(Some(key.clone()));
                    }
                    let key = self.reveal_in_settings(key);
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.scroll_key_to(key, at);
                    }
                }
                // Asked for outside a handler (an engine's answer): given on the next poll, not lost.
                Effect::FocusKey(key) => match tx.as_deref_mut() {
                    Some(tx) => tx.focus_when_shown(key, true),
                    None => self.focus_next = Some(key),
                },
                Effect::FocusMessage(id) => {
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.focus_when_shown(format!("m-{id}"), false);
                    }
                }
                Effect::RevealMessage(id) => {
                    if let Some(tx) = tx.as_deref_mut() {
                        self.place_page(crate::mail::Opening::Message(id), tx);
                    }
                }
                // Earlier messages landed above: what was being read stays where it was drawn.
                Effect::KeepMessage(id) => {
                    if let Some(tx) = tx.as_deref_mut() {
                        match thread::message_top(&id) {
                            Some(at) => tx.scroll_key_to(format!("m-{id}"), at),
                            None => tx.keep_on_screen(format!("m-{id}")),
                        }
                    }
                }
                Effect::Reveal(key) => {
                    self.stick_until = f64::NEG_INFINITY;
                    if let Some(tx) = tx.as_deref_mut() {
                        // While searching, the row to show is a result's, not the mailbox's
                        // underneath.
                        if self.mail.browsing() {
                            // The attachment browser's tiles: the row of them it's in.
                            if let Some(row) = crate::parts::browse::reveal_key(&key) {
                                tx.scroll_into_view(format!("{}/{row}", crate::parts::browse::ROWS_KEY));
                            }
                        } else if self.mail.searching() {
                            tx.scroll_into_view(format!("{}/{key}", self.mail.found_key()));
                        } else {
                            tx.scroll_into_view(format!("{}/{key}", list::rows_key(&self.mail)));
                        }
                    }
                }
                Effect::SelectFind => {
                    let end = self.find.text.len();
                    self.find.set_selection(0, end);
                }
                Effect::RevealNav(n) => {
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.scroll_into_view(format!("nav-body/nav-{n}"));
                    }
                }
                Effect::RevealTab(key) => {
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.scroll_into_view_in("tabs", key);
                    }
                }
                Effect::CheckMail => self.check_mail(),
                Effect::ContinueDraft { account, entry, conversation, local } => self.continue_draft(account, entry, conversation, local, tx.as_deref_mut()),
                Effect::ShowCc => {
                    if let Some(tx) = tx.as_deref_mut()
                        && self.composer.draft.is_some()
                    {
                        crate::parts::compose::show_cc(self, crate::compose::Field::Cc, tx);
                    }
                }
                Effect::FindTop => {
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.scroll_to_instant("find-scroll", 0.0, 0.0);
                    }
                }
                Effect::Focus(target) => match target {
                    FocusTarget::Reply => self.reply.focused = true,
                    FocusTarget::Commands => self.query.focused = true,
                    FocusTarget::Find => self.find.focused = true,
                    FocusTarget::ThreadFind => self.mail.thread_find_edit().focused = true,
                    FocusTarget::List => {
                        if let Some(tx) = tx.as_deref_mut() {
                            // While searching the results are the list (the inbox under them is
                            // inert and takes no focus).
                            let key = if self.mail.browse_place().is_some() { crate::parts::browse::GRID_KEY } else if self.mail.finder().is_some() { crate::shell::places::RESULTS_KEY } else { list::KEY };
                            // The attachment browser's grid is drawn in this change: focused in
                            // it, a closing command menu leaves it there (no hand-back to the
                            // list it covers).
                            if self.mail.browse_place().is_some() {
                                tx.focus(key, false);
                                crate::parts::browse::focus_soon();
                            } else {
                                tx.focus_when_shown(key, false);
                            }
                        }
                    }
                    FocusTarget::Reader => {
                        thread::reader_took_keys();
                        if let Some(tx) = tx.as_deref_mut() {
                            tx.focus_when_shown(thread::KEY, false);
                        }
                    }
                },
                Effect::Contributed(id, keys) => self.contributed(&id, keys, tx.as_deref_mut()),
                Effect::ClearReply => self.reply = TextEdit::new(""),
                Effect::ClearQuery => self.query = TextEdit::new(""),
                Effect::SetQuery(text) => self.query = TextEdit::new(text),
                Effect::SetFind(text) => {
                    let focused = self.find.focused;
                    self.find = TextEdit::new(text);
                    self.find.focused = focused;
                }
                Effect::ForwardAttachment(t) => crate::native::forward_attachment::start(self, t),
            }
        }
    }

    /// Sends the mail model's requests the engine hasn't been asked yet.
    fn pump(&mut self) {
        self.chips_tick();
        let Some(engine) = self.engine.as_mut() else { return };
        for req in self.mail.pump() {
            // Closing names the open it ends, so a late close can't end a newer one.
            let cmd = match &req {
                Req::CloseReader => match self.open_request.take() {
                    Some(open) => Command::CloseReaderFor { open },
                    None => continue,
                },
                // Another Mac has no path of this one's: the file is fetched, and put where it was asked for.
                Req::Attachment(a) if engine.away() => Command::Attachment { key: a.key.clone(), message: a.at.message.clone(), part: a.at.part.clone() },
                _ => command(&req),
            };
            let pinned = pinned(&cmd).then(|| engine.server());
            match engine.submit(cmd) {
                Ok(id) => {
                    if let Req::Attachment(a) = &req {
                        self.mail.file_sent(a, id);
                    }
                    if matches!(req, Req::Open { .. }) {
                        self.open_request = Some(id);
                    }
                    if let Some(at) = pinned {
                        self.asked_of.insert(id, at);
                    }
                    self.pending.insert(id, Pending::Mail(Box::new(req)));
                }
                Err(_) => self.mail.unsent(req),
            }
        }
        self.pump_rules();
    }

    /// Takes what the engine sent since the last frame, for at most `DRAIN`. Returns whether
    /// anything changed and whether more is waiting.
    fn drain(&mut self, now: f64, mut tx: Option<&mut Tx>) -> (bool, bool) {
        let started = Instant::now();
        let mut changed = false;
        let mut more = false;
        let mut need_aux_drain = false;
        loop {
            if started.elapsed() > DRAIN && (!self.headless || self.realtime) {
                more = true;
                break;
            }
            let Some(event) = self.engine.as_mut().and_then(Mailer::try_event) else { break };
            match event {
                EngineEvent::Authorization(a) => {
                    changed = true;
                    self.authorization(a, tx.as_deref_mut());
                }
                EngineEvent::Ready => {
                    changed = true;
                    self.mail.engine_ready();
                    // Follow-ups, mutes and blocks as the engine has them, before anything changes.
                    self.ask_followups();
                    self.ask_quiet();
                    self.ask_snoozes();
                }
                // A service that couldn't be started: the app takes over once the client has ended.
                EngineEvent::StartupFailed(_) if self.service_gone().is_some() => { changed = true; }
                // A service of another protocol: the page gets its own build of it (web_poll).
                #[cfg(target_arch = "wasm32")]
                EngineEvent::StartupFailed(_) if self.engine.as_ref().and_then(Mailer::service).is_some_and(|s| s.protocol != inbox_api::wire::PROTOCOL) => { changed = true; }
                EngineEvent::StartupFailed(f) => {
                    changed = true;
                    self.fault = Some(f);
                }
                EngineEvent::Stopped => {
                    changed = true;
                    match self.service_gone() {
                        Some(why) => self.take_over(why),
                        None => {
                            // The service ended this browser's session (removed, or a new password).
                            #[cfg(target_arch = "wasm32")]
                            if self.engine.as_ref().and_then(Mailer::link) == Some(inbox_client::Link::Unauthorized) {
                                crate::web::sign_in();
                            }
                            #[cfg(target_arch = "wasm32")]
                            self.service_seen();
                            self.engine = None;
                        }
                    }
                }
                EngineEvent::RefreshRequired { .. } => {
                    changed = true;
                    self.mail.refresh_all();
                }
                EngineEvent::Moved { to, .. } => {
                    changed = true;
                    self.moved(to, now);
                    // Another Mac's: its own follow-ups, mutes and blocks.
                    self.ask_followups();
                    self.ask_quiet();
                    self.ask_snoozes();
                }
                EngineEvent::Notice(EngineNotice::Changed { revision, accounts, threads, directory, list, reader, whole_account }) => {
                    let before = self.mail.revisions();
                    need_aux_drain |= list || reader || whole_account || !threads.is_empty();
                    self.mail.changed(Changed { revision, accounts, threads, directory, list, reader, whole_account });
                    let settings = *self.mail.overlay() == Overlay::Settings;
                    self.mail.rules_mut().news(settings, inbox_core::time::now_ms());
                    if self.mail.revisions() != before || settings {
                        changed = true;
                    }
                }
                EngineEvent::Notice(EngineNotice::Account { account, state, delta }) => {
                    changed = true;
                    let before = self.mail.directory().progress(&account).synced_ms;
                    if state == inbox_api::SyncState::Removed {
                        self.account_left(&account, now);
                    }
                    self.mail.sync(&account, state, &delta);
                    if self.mail.directory().progress(&account).synced_ms != before {
                        // When each account last finished a sync outlives this run.
                        let dir = self.mail.directory();
                        let times = dir.accounts.iter().filter_map(|a| dir.progress(&a.info.id).synced_ms.map(|ms| (a.info.id.clone(), ms))).collect();
                        self.store.save_synced(times);
                    }
                    self.accounts.revision += 1;
                }
                EngineEvent::Reply { id, result } => {
                    let asked_of = self.asked_of.remove(&id);
                    match self.pending.remove(&id) {
                    // Only the server it was asked of can answer it: which one the app is on now is
                    // seen first (`settle_parted`).
                    Some(Pending::Mail(req)) if asked_of.is_some() && matches!(result, Err(Fault::Closed)) && matches!(*req, Req::Undo { .. } | Req::Receipt { .. } | Req::Summary { .. }) && self.engine.as_ref().is_some_and(Mailer::remote) => {
                        changed = true;
                        self.parted.push((asked_of.flatten(), Parted::Mail(req)));
                    }
                    Some(Pending::Compose(ask)) if asked_of.is_some() && matches!(result, Err(Fault::Closed)) && self.composer.outbox.comes_back => {
                        changed = true;
                        self.parted.push((asked_of.flatten(), Parted::Compose(ask)));
                    }
                    #[cfg(not(target_arch = "wasm32"))]
                    Some(Pending::Mail(req)) if matches!((&*req, &result), (Req::Attachment(_), Ok(Answer::Attachment(_)))) && self.engine.as_ref().is_some_and(Mailer::away) => {
                        changed = true;
                        self.fetch_file(*req, result);
                    }
                    // The service went away with it: asked again, as if it had never been sent.
                    Some(Pending::Mail(req)) if matches!(result, Err(Fault::Closed)) && self.engine.as_ref().is_some_and(Mailer::remote) && Self::again(&req) => {
                        changed = true;
                        self.mail.unsent(*req);
                    }
                    // Fire-and-forget hints whose answers carry no UI state: don't trigger a full
                    // view commit (or split a wheel frame into two commits) when they finish.
                    Some(Pending::Mail(req)) if matches!(*req, Req::CloseReader | Req::VisibleScope { .. } | Req::RowsInView { .. } | Req::CancelAttachment(_)) => {
                        let fx = self.mail.answer(*req, result, now);
                        if !fx.is_empty() {
                            changed = true;
                        }
                        self.run(fx, tx.as_deref_mut());
                    }
                    // A read-ahead list page buffered off-screen or speculative Ahead cache fill
                    // changes nothing visible unless revisions, version, or effects moved.
                    Some(Pending::Mail(req)) if matches!(*req, Req::View { .. } | Req::WarmSplit { .. } | Req::Ahead { .. } | Req::AheadBody { .. } | Req::SignIns) => {
                        let before = (self.mail.revisions(), self.mail.list().version, self.mail.pick_rev(), self.mail.arriving(), self.mail.signins_rev());
                        let fx = self.mail.answer(*req, result, now);
                        let moved = !fx.is_empty() || before != (self.mail.revisions(), self.mail.list().version, self.mail.pick_rev(), self.mail.arriving(), self.mail.signins_rev());
                        if moved {
                            changed = true;
                        }
                        self.run(fx, tx.as_deref_mut());
                    }
                    Some(Pending::Mail(req)) => {
                        changed = true;
                        let fx = self.mail.answer(*req, result, now);
                        self.run(fx, tx.as_deref_mut());
                    }
                    Some(Pending::Compose(ask)) => {
                        changed = true;
                        // A draft the engine couldn't keep (a full disk): quitting asks first.
                        if let crate::compose::Ask::Save { .. } = &ask {
                            self.native.draft_unsaved = result.is_err();
                        }
                        self.composer.outbox.answer(ask, result, crate::compose::now_ms());
                        self.composer.revision += 1;
                        self.sync_drafts();
                    }
                    Some(Pending::Native) => {
                        changed = true;
                        crate::native::answer(self, id, result);
                    }
                    Some(Pending::Write) => {
                        changed = true;
                        self.write_answer(id, result);
                    }
                    Some(Pending::Chips) => {
                        changed = true;
                        self.chips_answer(id, result);
                    }
                    Some(other @ (Pending::FollowUps | Pending::QuietList | Pending::Snoozes)) => {
                        let before = (self.mail.revisions(), self.mail.snooze_rev());
                        self.account_answer(other, id, result);
                        if (self.mail.revisions(), self.mail.snooze_rev()) != before {
                            changed = true;
                        }
                    }
                    Some(other) => {
                        changed = true;
                        self.account_answer(other, id, result);
                    }
                    None => {}
                    }
                }
            }
            self.pump();
        }
        if need_aux_drain {
            self.ask_followups();
            self.ask_quiet();
            self.ask_snoozes();
        }
        while let Some(t) = self.transfers.as_mut() {
            match t.try_recv() {
                Ok(p) => {
                    self.mail.transfer(&p);
                    changed = true;
                }
                Err(crate::mailer::SubscriptionError::Lagged(_)) => {}
                Err(_) => break,
            }
        }
        self.pump();
        if self.settle_parted(now) {
            changed = true;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.carried_tick(now, tx.as_deref_mut()) {
            changed = true;
        }
        if self.macs_tick(tx.as_deref_mut(), now) {
            self.accounts.revision += 1;
            changed = true;
        }
        self.added_tick();
        self.repair_tick();
        // A confirmed removal whose 8 s are up: now it happens.
        if let Some((account, at)) = self.accounts.held_remove.clone()
            && at.elapsed().as_secs_f64() >= REMOVE_HOLD_SECS
        {
            self.accounts.held_remove = None;
            self.mail.removal_over();
            // What it hadn't sent is taken back first: never sent by an account that comes back.
            let (unsent, sends) = self.composer.outbox.take_unsent(&account);
            self.unsent = unsent;
            for id in sends {
                let _sent = self.submit(Command::UndoSend(id), Pending::Discard);
            }
            if self.submit(Command::Remove(account.clone()), Pending::Remove(account.clone())).is_some() {
                self.accounts.removing.push(account);
            }
            self.accounts.revision += 1;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(callback) = &mut self.callback {
            if self.accounts.form.request != Some(callback.request) || self.accounts.form.status != Status::Browser {
                self.callback = None;
            } else if let Ok(url) = callback.result.try_recv() {
                let request = callback.request;
                self.callback = None;
                self.accounts.form.status = Status::Finishing;
                if self.submit(Command::GoogleRedirect { request, url }, Pending::Redirect).is_none() {
                    self.accounts.form.status = Status::Failed(Fault::Closed);
                }
                self.accounts.revision += 1;
                changed = true;
            }
        }
        // Half a minute in the browser with nothing back: its address can be pasted instead.
        if self.accounts.form.status == Status::Browser
            && !self.accounts.browser_late
            && self.accounts.browser_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(30))
        {
            self.accounts.browser_late = true;
            self.accounts.revision += 1;
        }
        // The Mac's network gone (or back): the browser sign-in's step says so at once.
        let offline = self.mail.directory().network == inbox_api::NetworkPath::Offline;
        if self.accounts.offline != offline {
            self.accounts.offline = offline;
            self.accounts.revision += 1;
            changed = true;
        }
        // The first run: no mail of the person's own and the sheet never closed: it opens on
        // the demo, "Add your mail", the one thing to decide.
        // No account: the page is the add steps, so they hold the keys whenever nothing else is
        // open (Escape has nowhere else to go). The demo's first launch still offers it once.
        let none = self.mail.directory().ready && self.mail.directory().none();
        if !none {
            self.just_added = false;
        }
        self.ms_resolve();
        let none = none && !self.just_added;
        // A sign-in that failed, or was waiting on the browser, when Inbox last ran: the address
        // step says so once, with the address that waited (7N5), unless it's an account by now.
        if self.mail.directory().ready && !std::mem::replace(&mut self.accounts.failed_seen, true) && !self.accounts.form.busy() && self.accounts.form.address.text.trim().is_empty() {
            let failed = self.mail.directory().failed_sign_in.as_ref().filter(|_| none).map(|f| crate::words::client_problem(&f.fault).map(|(w, _)| w).or_else(|| crate::words::sign_in_fault(&f.fault)).unwrap_or(crate::words::SIGN_IN_UNFINISHED));
            let waited = self.signing_in.take().filter(|address| !self.mail.directory().accounts.iter().any(|a| a.info.address.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(address))));
            if let Some(words) = failed.or(waited.as_ref().map(|_| crate::words::SIGN_IN_UNFINISHED)) {
                self.accounts.form.unfinished = Some(words.to_owned());
                if let Some(address) = waited {
                    self.accounts.form.address = rune::TextEdit::new(&address);
                    // Said once: what's kept now is what's waiting now (nothing).
                    self.save_panes();
                }
                self.accounts.revision += 1;
            }
        }
        if (none || (!self.welcomed && self.mail.directory().ready && !self.mail.directory().own())) && *self.mail.overlay() == Overlay::None && !self.headless_quiet() {
            self.welcomed = true;
            let before = self.mail.overlay().clone();
            let fx = self.mail.step(Event::AddAccount, 0.0);
            self.run(fx, None);
            self.overlay_moved(&before);
        }
        // At launch, as soon as the accounts are known, ask each for what arrived while the app
        // was closed, rather than waiting for the engine's first poll (2W7).
        if self.checked.is_none() && self.mail.directory().ready && !self.mail.directory().accounts.is_empty() {
            self.check_mail();
        }
        self.sync_find_marks();
        if self.html.poll() {
            changed = true;
            // Pictures that landed above the reading place don't move the words being read.
            if let Some(tx) = tx.as_deref_mut() {
                thread::keep_place(&self.html, tx);
            }
        }
        if self.compose_tick(now) {
            changed = true;
        }
        self.sync_html(false);
        if self.metrics.opened.is_some() {
            self.report_reader();
        }
        if self.metrics.report
            && !self.metrics.launch_reader
            && let Some(key) = self.mail.reader().key.clone()
            && thread::page_complete(&self.mail, &self.html, &key)
        {
            self.metrics.launch_reader = true;
            eprintln!("inbox: reader at launch complete {:.1} ms after launch", self.metrics.launched.elapsed().as_secs_f64() * 1000.0);
        }
        if let Some((key, at)) = self.metrics.stepped.clone() {
            let ms = at.elapsed().as_secs_f64() * 1000.0;
            if let Some(page) = self.mail.reader().page.as_ref().filter(|p| p.key == key) {
                self.metrics.stage[0].get_or_insert(ms);
                let full: Vec<_> = (0..page.messages.len()).filter(|&i| self.mail.shows_in_full(page, i)).map(|i| &page.messages[i]).collect();
                if full.iter().all(|m| m.content != ContentState::NotLoaded && m.content != ContentState::Loading) {
                    self.metrics.stage[1].get_or_insert(ms);
                }
                let html = full.iter().filter(|m| m.content == ContentState::Loaded && thread::shows_html(&self.mail, m)).count();
                if html > 0 && full.iter().all(|m| !thread::shows_html(&self.mail, m) || self.html.view(&m.header.id).is_some()) {
                    self.metrics.stage[2].get_or_insert(ms);
                }
                if thread::page_complete(&self.mail, &self.html, &key) {
                    let f = |v: Option<f64>| v.map_or("-".to_owned(), |v| format!("{v:.1}"));
                    eprintln!("inbox: reader complete {ms:.1} ms (page {}, bodies {}, formatted {}; {} shown, {html} formatted)", f(self.metrics.stage[0]), f(self.metrics.stage[1]), f(self.metrics.stage[2]), full.len());
                    self.metrics.stepped = None;
                }
            }
        }
        if let Some((key, at)) = self.metrics.formatted.clone()
            && let Some(page) = self.mail.reader().page.as_ref().filter(|p| p.key == key)
            && page.messages.iter().any(|m| self.html.view(&m.header.id).is_some())
        {
            eprintln!("inbox: html first formatted {:.1} ms (prepared in {:.2} ms)", at.elapsed().as_secs_f64() * 1000.0, self.html.last_ms.unwrap_or(0.0));
            self.metrics.formatted = None;
        }
        if self.metrics.landed.is_none() && self.mail.ready() {
            self.metrics.landed = Some(self.metrics.launched.elapsed());
        }
        (changed, more)
    }

    /// Where the mail is kept, for the screen that says it couldn't be opened.
    pub fn profile_path(&self) -> &std::path::Path {
        &self.profile.path
    }

    /// This run opens its profile as a test one (named with INBOX_PROFILE, or an isolated run).
    pub fn profile_is_test(&self) -> bool {
        self.profile.fixture
    }

    /// True only on the initial launch frames so the root view can pre-warm Rune's isolated
    /// layer GPU pipeline on launch instead of stalling 60 ms on the first email open or tab switch.
    pub(crate) fn warming_gpu(&self) -> bool {
        self.frames <= 1
    }

    /// Where the person is, as one serialisable value (`mail::Place`): the mailbox, the open
    /// conversation or the cursor's, whether the keys are in it, the list's scroll and a draft
    /// open for writing. The Mac app keeps it with the window and hands it back on relaunch.
    #[allow(dead_code, reason = "the Mac app's window restoration (native/, mac/citizen-2) calls it")]
    pub fn place(&self) -> crate::mail::Place {
        let mut p = self.mail.place();
        p.scroll = list::scrolled();
        p.draft = self.composer.draft.as_ref().map(|d| d.id.clone());
        p
    }

    /// Back to a place (`App::place`): its mailbox, its conversation or cursor, its draft and
    /// its scroll. What's gone since falls back quietly: an unknown mailbox leaves the inbox, an
    /// unknown conversation leaves the list's first row, an unknown draft opens nothing.
    #[allow(dead_code, reason = "the Mac app's window restoration (native/, mac/citizen-2) calls it")]
    pub fn restore_place(&mut self, p: crate::mail::Place, tx: &mut Tx) {
        // Already there (begin went to it before the first list): going again reloaded the
        // list from its top and the cursor landed on the first row, not the saved one.
        if let Some(scope) = self.mail.scope_of_place(&p.mailbox).filter(|sc| *sc != self.mail.route().scope) {
            self.send(Event::SetScope(scope), tx);
        }
        self.top_until = f64::NEG_INFINITY;
        if let Some(open) = &p.open {
            let item = crate::mail::Item::Thread(open.key());
            self.send(Event::Point(item.clone()), tx);
            self.send(Event::Activate(item), tx);
            if !p.reading {
                self.send(Event::Back, tx);
            }
        } else if let Some(c) = &p.cursor {
            // Never on a row that isn't there: nothing would be chosen and E, R and the rest would
            // do nothing. One further down comes with the scroll (restore_frame).
            let item = crate::mail::Item::Thread(c.key());
            if self.mail.list().position(&item).is_some() {
                self.send(Event::Point(item), tx);
            } else if p.scroll > 0.0 {
                self.restore_cursor = Some((item, Instant::now() + RESTORE_CURSOR));
            }
        }
        if let Some(id) = p.draft
            && self.composer.outbox.draft(&id).is_some()
        {
            self.send(Event::OpenDraft(id), tx);
        }
        self.restore_scroll = (p.scroll > 0.0).then_some(p.scroll);
    }

    /// What waits for a conversation's messages, once they're here; not if the person has left it.
    /// After a while it's done as it is, which says what's wrong.
    fn read_now(&mut self, tx: &mut Tx) {
        let Some((key, event, asked)) = self.when_read.take() else { return };
        if self.mail.open_key() != Some(&key) {
            return;
        }
        let here = self.mail.reader().page.as_ref().is_some_and(|p| p.key == key && !p.messages.is_empty());
        if here || asked.elapsed() > Duration::from_secs(5) {
            self.send(event, tx);
        } else {
            self.when_read = Some((key, event, asked));
            tx.wake_after(Duration::from_millis(50));
        }
    }

    /// A reply under a conversation, drawn at least partly in the window.
    fn reply_in_sight(&self) -> bool {
        let Some(d) = self.composer.draft.as_ref() else { return false };
        if d.thread.is_none() || self.mail.composing_new() {
            return false;
        }
        let [_, y, _, h] = self.composer.drawn.get();
        let window = rune::memo::layout_size("window").map_or(f32::MAX, |[_, wh]| wh);
        h > 0.0 && y < window && y + h > 0.0
    }

    /// A reply opening at a conversation's foot comes into sight with the page's own room under
    /// it (the reader scrolled to its end), not pressed against the window's edge; a new message
    /// brings its area into view.
    fn reveal_composer(&mut self, tx: &mut Tx) {
        // A reply's conversation glides to it whatever opened it: a key, or the engine handing
        // back a draft Undo took back (a commit no input caused lands its scroll at once).
        if !self.mail.composing_new() && self.composer.draft.as_ref().is_some_and(|d| d.thread.is_some()) {
            tx.animated();
            // Undo: the words go back from the message on its way into the card, as they came.
            if let Some(out) = self.composer.undoing.take() {
                tx.motion(crate::parts::compose::LAUNCH);
                tx.launch(crate::parts::compose::out_body_key(out), crate::parts::compose::BODY_KEY);
            }
        }
        // A draft taken up again with the keys in its words: where typing goes, the caret at the
        // end of them, comes first, as before 51 (the header rows scroll above).
        if self.composer.has_words() && !matches!(self.wanted_field(), Some(Wanted::Compose(f)) if f != ComposeField::Body) {
            if self.mail.composing_new() {
                tx.scroll_into_view(crate::parts::compose::AREA_KEY);
            } else {
                self.glide_to_reply(tx);
            }
            return;
        }
        if self.mail.composing_new() {
            // The page from its top: the title and every header row, the keys in To (51).
            tx.scroll_to_instant(crate::parts::compose::SCROLL_KEY, 0.0, 0.0);
        } else {
            // The card is there in the first frame (no expand, as Superhuman's inline reply); the
            // conversation glides to its end to show it, in about Superhuman's 208 ms. A short
            // window too: the card at its own height under the message it answers, not filling
            // the pane (B1: the message went out of sight, and Undo's glide to the page's end
            // left only the card's foot).
            self.glide_to_reply(tx);
        }
    }

    /// The conversation glides to its end, where a reply just opened, from the next frame: the
    /// card is laid out by then, so the glide's end is past it (asked in the frame it mounts, the
    /// offset was clamped to the conversation without it).
    fn glide_to_reply(&mut self, tx: &mut Tx) {
        self.composer.glide_end = true;
        self.composer.glide_began = Some(rune::time::Instant::now());
        tx.wake_at(tx.clock() + 1.0 / 120.0);
    }

    /// The reader pane's width as the default layout arranges the window it last laid out (the
    /// list beside it, or the conversation alone). Worked out rather than read back from layout,
    /// which only answers inside a view build, so HTML is laid out for the pane it lands in.
    fn reader_width(&self) -> Option<f32> {
        let width = self.window_width.get();
        if width <= 0.0 {
            return None;
        }
        Some(crate::shell::zen::arrange(self, width).main)
    }

    /// What sender HTML is prepared for now: the appearance, page tone, text size and the
    /// reader's width.
    fn html_look(&self) -> HtmlLook {
        let look = theme::look();
        let reader = Layout::of(&self.mail).reader();
        // The body's column and type, as the reader sets them for its pane's width.
        thread::set_text_size(self.mail.settings().text_size);
        let (width, body) = thread::body_column(reader, self.reader_width());
        // In dark mode, light mode's style too: a message the dark-mode check sends to light paper
        // is set as light mode sets it.
        let light = look.dark.then(|| crate::html::base_style(theme::Look { dark: false, ..look }, body));
        HtmlLook { dark: look.dark, width, scale: self.html.scale(), style: crate::html::base_style(look, body), light, whole: false, fold: false }
    }

    /// Brings the reader's sender HTML up to date; `now` prepares what's missing before the
    /// frame instead of on the worker.
    fn sync_html(&mut self, now: bool) {
        let look = self.html_look();
        let shown = reader_shown(&self.mail);
        let widths = thread::message_widths(Layout::of(&self.mail).reader(), self.reader_width());
        // The opened message's first tiles fill the reader's height, not a tall window's (the HTML
        // agent's finding: it was never set).
        self.html.set_screen_height(self.window_height.get());
        self.html.sync(&self.mail, &look, now, shown, &widths);
    }

    /// "Open in browser": the message as a page (`Html::export`: no scripts, its header first,
    /// inline pictures embedded, remote ones only if the person showed them here or trusts the
    /// sender), written to a private temporary file and handed to the system. Headless runs only
    /// say where it went.
    #[cfg_attr(target_arch = "wasm32", allow(unreachable_code))]
    fn open_html(&self, id: &str) {
        let Some(safe) = self.html.export(&self.mail, id) else { return };
        #[cfg(target_arch = "wasm32")]
        {
            crate::web::open_page(&safe);
            return;
        }
        let dir = std::env::temp_dir().join("inbox-open-in-browser");
        let path = dir.join(format!("message-{}-{}.html", std::process::id(), self.html.revision));
        if std::fs::create_dir_all(&dir).is_err() || std::fs::write(&path, safe).is_err() {
            return;
        }
        if self.headless {
            eprintln!("inbox: open in browser {}", path.display());
        } else {
            open_file(&path);
        }
        // The browser has read it within a minute; the app's quitting takes it sooner.
        self.opened_files.borrow_mut().push(path.clone());
        let _spawned = std::thread::Builder::new().name("open-in-browser".into()).spawn(move || {
            std::thread::sleep(Duration::from_secs(60));
            let _removed = std::fs::remove_file(&path);
        });
    }

    /// The conversation's find in formatted mail: the renderer marks the query in every
    /// formatted message it has laid out, Mail counts those marks and nothing else, and the
    /// current match is the renderer's current one. Asked again only when the query or the
    /// messages laid out change.
    fn sync_find_marks(&mut self) {
        let query = self.mail.thread_find().map(|f| f.query.trim().to_owned()).unwrap_or_default();
        let ids: Vec<String> = self.mail.reader().page.as_ref().map(|p| {
            p.messages.iter().filter(|m| thread::shows_html(&self.mail, m) && self.html.view(&m.header.id).is_some()).map(|m| m.header.id.clone()).collect()
        }).unwrap_or_default();
        let current = self.mail.formatted_current();
        let key = (query.clone(), ids.clone(), self.html.revision_of_docs());
        if self.find_marks_for.as_ref() == Some(&key) {
            if self.find_current_for != current {
                self.find_current_for = current.clone();
                if current.is_none() {
                    for id in &ids {
                        self.html.set_current_match(id, None);
                    }
                }
            }
            return;
        }
        let mut marks = HashMap::new();
        if query.is_empty() {
            self.html.find("", "");
        } else {
            for id in &ids {
                let n = self.html.find(id, &query).len();
                if n > 0 {
                    marks.insert(id.clone(), n);
                }
            }
        }
        self.mail.set_formatted_marks(marks);
        self.find_marks_for = Some(key);
    }

    /// Print…: the open conversation as a page for the system's browser, which shows its print
    /// dialog (`crate::print`). Headless runs only say where it went.
    #[cfg_attr(target_arch = "wasm32", allow(unreachable_code))]
    fn print_conversation(&self) {
        let nonce = format!("{:x}{:x}", run_id(), inbox_core::time::since_epoch().as_nanos());
        let Some(page) = crate::print::page(&self.mail, &self.html, &nonce) else { return };
        #[cfg(target_arch = "wasm32")]
        {
            crate::web::print(&page);
            return;
        }
        let dir = std::env::temp_dir().join("inbox-print");
        let path = dir.join(format!("conversation-{}-{}.html", std::process::id(), self.html.revision));
        if std::fs::create_dir_all(&dir).is_err() || std::fs::write(&path, page).is_err() {
            return;
        }
        // Headless runs say where it went and leave it to be read.
        if self.headless {
            eprintln!("inbox: print {}", path.display());
            return;
        }
        open_file(&path);
        // Kept while the person prints; gone when the app quits.
        self.opened_files.borrow_mut().push(path);
    }

    /// INBOX_METRICS: once the opened conversation has a readable message, and once every
    /// message is readable, how long that took from the key or press that opened it.
    fn report_reader(&mut self) {
        let Some((key, at, first)) = self.metrics.opened.clone() else { return };
        let Some(page) = self.mail.reader().page.as_ref().filter(|p| p.key == key) else { return };
        let loaded = page.messages.iter().filter(|m| m.content == ContentState::Loaded).count();
        let ms = at.elapsed().as_secs_f64() * 1000.0;
        if loaded > 0 && !first {
            eprintln!("inbox: reader first readable {ms:.1} ms ({loaded}/{} messages)", page.total);
            self.metrics.opened = Some((key.clone(), at, true));
        }
        if loaded == page.total && page.messages.len() == page.total {
            eprintln!("inbox: reader all readable {ms:.1} ms ({} messages)", page.total);
            self.metrics.opened = None;
        }
    }

    /// Headless runs only: lets the engine answer what's been asked of the profile before the
    /// next frame or scene step, so a run doesn't race the engine. Never the network.
    fn settle(&mut self, limit: Duration) {
        let started = Instant::now();
        while started.elapsed() < limit && self.engine.is_some() {
            let (changed, _) = self.drain(0.0, None);
            self.rest_cursor();
            let remote = |k: &inbox_api::Key| self.mail.directory().account(&k.account).is_some_and(|a| a.info.kind != "synthetic");
            let waiting = self.pending.values().any(|p| p.local(&remote));
            if self.mail.ready() && self.mail.idle() && !waiting && !changed {
                break;
            }
            std::thread::sleep(Duration::from_micros(500));
        }
        self.sync_notice();
    }

    /// The add account form opened or closed: it opens on its first field, and forgets the
    /// password as it closes, calling off a sign-in that's waiting on the browser.
    /// Asks every account of the person's own for new mail now: Check for new mail, launch and a
    /// wake. (The window coming forward is the engine's own quick look, on SetForeground.)
    pub fn check_mail(&mut self) {
        self.checked = Some(Instant::now());
        let ids: Vec<String> = self.mail.directory().accounts.iter().filter(|a| a.info.kind != "synthetic").map(|a| a.info.id.clone()).collect();
        for account in ids {
            if self.accounts.busy.contains(&account) || self.accounts.removing.contains(&account) {
                continue;
            }
            // The engine's "look now": a history check (Gmail) or a round (IMAP), with any
            // backoff cleared; it answers at once and the results arrive as usual.
            if self.submit(Command::CheckNow(Some(account.clone())), Pending::Sync(account.clone())).is_some() {
                self.accounts.busy.push(account);
            }
        }
        self.accounts.revision += 1;
    }

    /// Headless runs don't open the first run's sheet by themselves (every test's demo would start
    /// under it) unless INBOX_FIRST_RUN is set; the app does.
    /// No first-run sheet: headless runs unless INBOX_FIRST_RUN asks for it, and any run with
    /// the demo on (INBOX_DEMO=1: the demo is there to be looked at, the Mac agent's finding).
    fn headless_quiet(&self) -> bool {
        (self.headless && std::env::var_os("INBOX_FIRST_RUN").is_none()) || inbox_api::lab_var_os!("INBOX_DEMO").is_some_and(|v| v != "0")
    }

    /// Closes the add account sheet (back to Settings when it came from there).
    /// A step to say after the first run's page has given way to the mail (the account is
    /// here now): in the Add account sheet over it.
    fn sheet_for_step(&mut self) {
        if !matches!(self.mail.overlay(), Overlay::AddAccount { .. }) {
            let before = self.mail.overlay().clone();
            let fx = self.mail.step(Event::AddAccount, 0.0);
            self.run(fx, None);
            self.overlay_moved(&before);
            self.accounts.revision += 1;
        }
    }

    /// A sign-in that failed: the keys on Google's page for what's wrong with the person's own
    /// client, else on signing in again. A password turned down: in its field, what's typed next
    /// taking its place.
    fn focus_fix(&mut self) {
        let f = &mut self.accounts.form;
        let Status::Failed(fault) = f.status else { return };
        if f.step == crate::accounts::Step::Password {
            let edit = match fault {
                Fault::AuthRequired => &mut f.password,
                fault if crate::accounts::outgoing(fault).is_some() => &mut f.out_server,
                _ => return,
            };
            edit.focused = true;
            let end = edit.text.len();
            edit.set_selection(0, end);
            return;
        }
        if f.step != crate::accounts::Step::Google {
            return;
        }
        let own = f.client.as_deref().is_some_and(|c| c != crate::clients::BUILT_IN);
        let copyable = f.client.as_deref().is_some_and(|c| self.accounts.clients.whole_id(c).is_some());
        let key = match fault {
            Fault::Provider(p) if own => crate::words::client_problem(p.reason).and_then(|(_, next)| {
                next.iter().find_map(|n| match n {
                    crate::words::ClientNext::Google(_) | crate::words::ClientNext::Api => Some("fix-google"),
                    crate::words::ClientNext::CopyId => copyable.then_some("copy-client-id"),
                })
            }),
            _ => None,
        };
        self.run(vec![crate::mail::Effect::FocusKey(key.unwrap_or("sign-in").to_owned())], None);
    }

    /// A draft back in the composer: a reply opens its conversation, out of the Scheduled place
    /// first (it shows messages on their way, not conversations, and its scope is the app's own).
    fn show_composer(&mut self, thread: Option<Key>) {
        if thread.is_some() && self.mail.in_scheduled() {
            let now = self.mail.last_now();
            let fx = self.mail.step(Event::SetScope(inbox_core::MailScope::Inboxes), now);
            self.run(fx, None);
        }
        self.mail.compose_shown(thread);
    }

    /// The add account steps are on screen: their sheet, or the page of a run with no account.
    fn adding_account(&self) -> bool {
        matches!(self.mail.overlay(), Overlay::AddAccount { .. }) || (self.mail.directory().ready && self.mail.directory().none())
    }

    fn wants_client_file(&self) -> bool {
        let f = &self.accounts.form;
        f.step == crate::accounts::Step::Client && f.kind == crate::accounts::Kind::Google && !f.busy()
    }

    /// The client's downloaded file (client_secret….json), chosen or dropped: both fields filled,
    /// or what's wrong with it under the first.
    fn client_file(&mut self, path: &std::path::Path, tx: &mut Tx) {
        use std::io::Read as _;
        let mut text = String::new();
        let read = std::fs::File::open(path).and_then(|f| f.take(64 * 1024).read_to_string(&mut text));
        self.client_text(read.is_ok().then_some(text), tx);
    }

    fn client_text(&mut self, text: Option<String>, tx: &mut Tx) {
        if !self.wants_client_file() {
            return;
        }
        let text = text.unwrap_or_default();
        let f = &mut self.accounts.form;
        if text.trim_start().starts_with('{') {
            f.client_id.replace_text(text);
            f.edited(Field::ClientId);
        } else {
            f.status = Status::Incomplete(Field::ClientId, crate::words::CLIENT_FILE_NOT);
        }
        if f.status == Status::Editing {
            f.client_id.focused = false;
            f.client_secret.focused = false;
            tx.focus_when_shown("save-client", true);
        }
        self.accounts.revision += 1;
    }

    /// The client step's Continue: the client kept (its secret written once, never shown again),
    /// then on to signing in with it.
    fn save_client(&mut self) {
        use crate::accounts::Field;
        let f = &self.accounts.form;
        if f.busy() {
            return;
        }
        // A Microsoft app registration: its ID alone (a public client has no secret).
        if f.kind == crate::accounts::Kind::Microsoft {
            match crate::microsoft::check_app_id(&f.client_id.text) {
                Ok(client_id) => {
                    self.accounts.ms_app = Some(crate::microsoft::App { client_id, tenant: None });
                    let f = &mut self.accounts.form;
                    f.step = crate::accounts::Step::Google;
                    f.status = Status::Editing;
                    self.run(vec![crate::mail::Effect::FocusKey("sign-in".to_owned())], None);
                }
                Err(why) => self.accounts.form.status = Status::Incomplete(Field::ClientId, why),
            }
            self.accounts.revision += 1;
            return;
        }
        let name = crate::clients::domain(f.reauth_address.as_deref().unwrap_or(f.address.text.trim())).to_owned();
        let checked = crate::clients::check_id(&f.client_id.text).map_err(|w| (Field::ClientId, w)).and_then(|id| crate::clients::check_secret(&f.client_secret.text).map(|s| (id, s)).map_err(|w| (Field::ClientSecret, w)));
        let (id, secret) = match checked {
            Ok(x) => x,
            Err((field, why)) => {
                self.accounts.form.status = Status::Incomplete(field, why);
                self.accounts.revision += 1;
                return;
            }
        };
        // A name another client has is refused by the engine (7W5): made unique ("example.com 2").
        let taken = |n: &str| self.accounts.clients.list.iter().any(|c| c.name.eq_ignore_ascii_case(n));
        let name = if name.is_empty() { "Google client".to_owned() } else { name };
        // Within the engine's 100 characters, suffix included.
        let name: String = name.chars().take(90).collect();
        let name = if taken(&name) { (2..1000).map(|n| format!("{name} {n}")).find(|n| !taken(n)).unwrap_or(name) } else { name };
        let api_base = inbox_api::lab_var!("INBOX_GOOGLE_API_BASE").ok().filter(|_| self.profile.fixture);
        // The engine checks it (its ID, and Google's token endpoint) and keeps the ID and secret
        // in the credential store. The secret leaves the form now: it isn't kept or shown again.
        let cmd = Command::AddGoogleClient { name, source: inbox_api::GoogleClientSource::Parts { client_id: id.clone(), secret }, domain: None, api_base };
        match self.submit(cmd, Pending::Client(crate::backend::ClientAsk::Add { whole: id })) {
            Some(req) => {
                let f = &mut self.accounts.form;
                f.request = Some(req);
                f.status = Status::Adding;
                f.client_secret = rune::TextEdit::new("").secure();
            }
            None => self.accounts.form.status = Status::Failed(Fault::Full),
        }
        self.accounts.revision += 1;
    }

    /// The engine's answers about the person's clients.
    fn client_answer(&mut self, ask: crate::backend::ClientAsk, id: u64, result: Result<Answer, Fault>) {
        use crate::backend::ClientAsk;
        use crate::accounts::Field;
        match ask {
            ClientAsk::MicrosoftAgain => {
                let f = &mut self.accounts.form;
                if f.request != Some(id) || f.kind != crate::accounts::Kind::Microsoft || f.reauth.is_none() { return; }
                f.request = None;
                let name = f.reauth.as_deref().unwrap_or_default();
                if let Ok(Answer::SignInClients(list)) = result
                    && let Some(c) = list.iter().find(|c| c.provider == "microsoft" && c.accounts.iter().any(|n| n == name))
                    && let Some(id) = c.client_id.clone()
                {
                    self.accounts.ms_app = Some(crate::microsoft::App { client_id: id, tenant: c.tenant.clone() });
                    self.sign_in();
                } else {
                    f.step = crate::accounts::Step::Client;
                    f.status = Status::Editing;
                }
            }
            ClientAsk::List => {
                if let Ok(Answer::GoogleClients(list)) = result {
                    let google = || self.mail.directory().accounts.iter().filter(|a| a.info.kind == "google");
                    let legacy_accounts = google().filter(|a| a.google_client.is_none() && !a.google_built_in).map(|a| a.info.name.clone()).collect();
                    let built_in_accounts = google().filter(|a| a.google_built_in).map(|a| a.info.name.clone()).collect();
                    self.accounts.clients.replace(&list, legacy_accounts, built_in_accounts);
                }
            }
            ClientAsk::Add { whole } => {
                if self.accounts.form.request != Some(id) {
                    return;
                }
                self.accounts.form.request = None;
                let go_on = |s: &mut Self, client: String| {
                    let f = &mut s.accounts.form;
                    f.client_id = rune::TextEdit::new("");
                    f.status = Status::Editing;
                    f.client = Some(client);
                    f.step = crate::accounts::Step::Google;
                    f.ways_open = false;
                    s.check_google();
                    s.run(vec![crate::mail::Effect::FocusKey("sign-in".to_owned())], None);
                    // The first run's "Continue with Google" kept the client and goes straight on
                    // to its sign-in (one press, not two).
                    if std::mem::take(&mut s.accounts.form.go_on) {
                        s.sign_in();
                    }
                };
                match result {
                    Ok(Answer::GoogleClientAdded(c)) => {
                        self.accounts.clients.added(&c, &whole);
                        go_on(self, c.id.clone());
                    }
                    // Already here: that one is used.
                    Ok(Answer::GoogleClientExists { name }) => {
                        let found = self.accounts.clients.list.iter().find(|x| x.name == name).map(|x| x.id.clone());
                        match found {
                            Some(c) => go_on(self, c),
                            None => self.accounts.form.status = Status::Incomplete(Field::ClientId, "This client is already in Crypt."),
                        }
                    }
                    Ok(Answer::GoogleClientChecked(check)) => {
                        let why = check.problem.as_ref().map_or("Google didn't take this client.", crate::clients::problem_words);
                        let field = if matches!(check.problem, Some(inbox_api::GoogleClientProblem::WrongSecret)) { Field::ClientSecret } else { Field::ClientId };
                        self.accounts.form.status = Status::Incomplete(field, why);
                        // The keys on the field it names (the secret left the form: typed again).
                        let key = if field == Field::ClientSecret { "account-field-client-secret" } else { "account-field-client-id" };
                        self.run(vec![crate::mail::Effect::FocusKey(key.to_owned())], None);
                    }
                    // A name the engine refuses (taken meanwhile), not an account already here:
                    // said on the ID, the field there is.
                    Err(Fault::Invalid) => self.accounts.form.status = Status::Incomplete(Field::ClientId, crate::words::CLIENT_SAVE_REFUSED),
                    Err(f) => self.accounts.form.status = Status::Failed(f),
                    Ok(_) => {}
                }
                self.list_clients();
            }
            ClientAsk::Rename => {
                if result.is_err() {
                    self.accounts.client_rename_problem = Some(crate::words::CLIENT_NAME_REFUSED);
                } else {
                    // Renamed: the keys on its Rename, where they were.
                    if let Some((id, _)) = self.accounts.client_renaming.take() {
                        self.run(vec![crate::mail::Effect::FocusKey(format!("rename-client-{id}"))], None);
                    }
                }
                self.list_clients();
            }
            ClientAsk::Remove(client) => {
                match result {
                    Ok(Answer::GoogleClientInUse { accounts }) => {
                        let dir = self.mail.directory();
                        let names = accounts.iter().map(|n| dir.accounts.iter().find(|a| a.info.name == *n).and_then(|a| a.info.address.clone()).unwrap_or_else(|| n.clone())).collect();
                        self.accounts.client_refused = Some((client, names));
                    }
                    _ => self.accounts.client_refused = None,
                }
                self.list_clients();
            }
        }
        self.accounts.revision += 1;
    }

    /// The engine's list of the person's clients, asked again.
    fn list_clients(&mut self) {
        let _sent = self.submit(Command::ListGoogleClients, Pending::Client(crate::backend::ClientAsk::List));
    }

    fn close_form(&mut self) {
        self.accounts.other = None;
        if matches!(self.mail.overlay(), Overlay::AddAccount { .. }) {
            let before = self.mail.overlay().clone();
            let fx = self.mail.step(Event::CloseOverlay, 0.0);
            self.run(fx, None);
            self.overlay_moved(&before);
        }
    }

    /// A Microsoft account just added, now in the directory: remembered by its id.
    /// Entries an earlier build kept by name become ids.
    fn ms_resolve(&mut self) {
        let named: Vec<(usize, String)> = self.accounts.ms_accounts.iter().enumerate().filter(|(_, (x, _))| self.mail.directory().account(x).is_none()).filter_map(|(i, (x, _))| self.mail.directory().accounts.iter().find(|a| a.info.name.eq_ignore_ascii_case(x)).map(|a| (i, a.info.id.clone()))).collect();
        if !named.is_empty() {
            for (i, id) in named {
                self.accounts.ms_accounts[i].0 = id;
            }
            let ids = self.accounts.ms_accounts.iter().map(|(x, _)| x.clone()).collect();
            self.mail.set_microsoft(ids);
            self.save_panes();
        }
        let Some((name, app, known)) = self.accounts.ms_unresolved.clone() else { return };
        let found = self.mail.directory().accounts.iter().find(|a| !known.contains(&a.info.id) && a.info.name.eq_ignore_ascii_case(&name)).map(|a| a.info.id.clone());
        let Some(id) = found else { return };
        self.accounts.ms_unresolved = None;
        self.accounts.ms_accounts.retain(|(x, _)| *x != id);
        self.accounts.ms_accounts.push((id.clone(), app));
        let ids = self.accounts.ms_accounts.iter().map(|(x, _)| x.clone()).collect();
        self.mail.set_microsoft(ids);
        self.save_panes();
        self.accounts.revision += 1;
    }

    /// A new account's sheet closed: the keys to its mail, with nothing else open. Asked on the
    /// next polls until the list has them (the first run's page going away left them on the band's
    /// search button), for a few polls at most.
    fn focus_list_after_add(&mut self) {
        if *self.mail.overlay() == Overlay::None {
            self.focus_list_tries = 12;
        }
    }

    /// An account just added, once the directory shows it: its sheet closes on its mail, and it is
    /// set up without asking. It's named by its address where the person gave no name (Google's
    /// comes with its first read); a folder account's folders are named where its server leaves
    /// some unnamed (the engine's suggestions), and Inbox changes its mail as the person acts on it.
    fn added_tick(&mut self) {
        let Some(added) = &self.accounts.added else { return };
        let dir = self.mail.directory();
        let Some(a) = dir.accounts.iter().find(|a| !added.known.contains(&a.info.id) && a.info.kind != "synthetic" && (a.info.kind == "google") == added.google) else {
            if added.since.elapsed() > Duration::from_secs(15) && !added.shown {
                self.accounts.added = None;
                self.add_over();
            }
            return;
        };
        let (id, address, google, by_address, name) = (a.info.id.clone(), a.info.address.clone().filter(|x| !x.is_empty()), added.google, added.by_address, added.name.clone());
        if !added.shown {
            if let Some(added) = self.accounts.added.as_mut() {
                added.shown = true;
            }
            // Its logo goes from the sheet to its name in the accounts column (aside.rs), and
            // stays there a moment; the sheet leaves on its mail.
            self.accounts.arrived = Some(crate::accounts::Arrived { account: id.clone(), look: self.accounts.form.look.clone(), since: Instant::now(), placed: false });
            self.accounts.animate = true;
            // Added from the first-run page: the keys' coach once its mail is listed (never for an
            // account added later, or a person who has seen it).
            self.coach_due |= !self.coached && self.accounts.first;
            self.add_over();
        }
        if google && by_address && address.is_none() {
            return;
        }
        let has_folders = self.mail.directory().boxes.iter().any(|b| b.account == id && crate::mail::dir::Role::of(&b.role) != crate::mail::dir::Role::Inbox);
        if !google && !has_folders {
            return;
        }
        self.accounts.added = None;
        // Never "Google-2".
        if let Some(name) = if by_address { address } else { name } {
            let _sent = self.submit(Command::RenameAccount { account: id.clone(), name }, Pending::Rename);
        }
        if google {
            return;
        }
        let dir = self.mail.directory();
        let boxes: Vec<&inbox_api::BoxInfo> = dir.boxes.iter().filter(|b| b.account == id && crate::mail::dir::Role::of(&b.role) != crate::mail::dir::Role::Inbox).collect();
        let unnamed: Vec<(&'static str, String)> = crate::accounts::ROLES
            .iter()
            .filter(|r| !boxes.iter().any(|b| crate::mail::dir::role_name(crate::mail::dir::Role::of(&b.role)) == Some(**r)))
            .filter_map(|r| boxes.iter().find(|b| b.suggested_role.as_deref() == Some(*r)).map(|b| (*r, b.id.clone())))
            .collect();
        let read_only = dir.account(&id).is_some_and(|a| crate::mail::dir::Rights::of(a).read_only());
        for (role, mailbox) in unnamed {
            let _ = self.submit(Command::SetMailboxRole { account: id.clone(), role: role.to_owned(), mailbox: Some(mailbox) }, Pending::Role);
        }
        // Refused, the account stays readable and its row in Settings offers Allow changes.
        if read_only {
            let _ = self.submit(Command::ConfigureImapWrites { account: id, archive: None, trash: None }, Pending::Role);
        }
    }

    /// The form is done with: its sheet closes (the password with it), the keys to the mail.
    fn add_over(&mut self) {
        self.accounts.form = crate::accounts::Form { kind: self.accounts.form.kind, ..Default::default() };
        self.close_form();
        self.focus_list_after_add();
        self.accounts.revision += 1;
    }

    /// The add account form's first field has the keys, so an address typed at once lands:
    /// Email for IMAP (the name is in its server settings), the name for Google (2W6).
    /// Continue from the address: what its mail is decides the next step (Google's browser, a
    /// password, or a sentence when it's mail the app can't add yet).
    /// Add Account (IMAP): the engine connects and signs in, keeping what it found
    /// (PrepareImap); once that's back the account is added from it (AddPrepared). Cancel while
    /// it checks lets it go (DiscardPrepared), and nothing is saved.
    fn prepare_imap(&mut self) {
        if self.accounts.form.busy() {
            return;
        }
        self.accounts.known_at_add = self.mail.directory().accounts.iter().map(|a| a.info.id.clone()).collect();
        match self.accounts.form.input(self.profile.fixture, self.fixture_ca()) {
            Err((field, why)) => {
                self.accounts.form.status = Status::Incomplete(field, why);
                if matches!(field, Field::Server | Field::Port | Field::Username | Field::OutServer | Field::OutPort) {
                    self.accounts.form.show_server = true;
                }
            }
            Ok(connection) => {
                let identity = self.accounts.form.identity();
                match self.submit(Command::PrepareImap { connection, identity }, Pending::Prepare) {
                    Some(id) => {
                        self.accounts.form.request = Some(id);
                        self.accounts.form.status = Status::Testing;
                    }
                    None => self.accounts.form.status = Status::Failed(Fault::Full),
                }
            }
        }
    }

    /// An IMAP account's new password: the engine signs in with it, and keeps it if that worked.
    fn set_password(&mut self) {
        let f = &mut self.accounts.form;
        let Some(name) = f.reauth.clone().filter(|_| !f.busy()) else { return };
        let Some(found) = self.mail.directory().accounts.iter().find(|a| a.info.name == name || a.info.id == name) else { return };
        let account = found.info.id.clone();
        // Gmail's or Workspace's (an app password, shown in groups of four): its sixteen letters.
        let google = found.server.as_deref().is_some_and(|s| s.eq_ignore_ascii_case("imap.gmail.com"));
        let f = &mut self.accounts.form;
        let password = crate::accounts::password_letters(google, &f.password.text);
        if password.is_empty() {
            f.status = Status::Incomplete(Field::Password, crate::accounts::NO_PASSWORD);
            f.password.focused = true;
            self.accounts.revision += 1;
            return;
        }
        match self.submit(Command::SetImapPassword { account, password }, Pending::Password) {
            Some(id) => {
                self.accounts.form.request = Some(id);
                self.accounts.form.status = Status::Testing;
            }
            None => self.accounts.form.status = Status::Failed(Fault::Full),
        }
        self.accounts.revision += 1;
    }

    /// The engine's answer to Continue (or the lookup as it was typed): the step it leads to.
    fn discovered(&mut self, d: inbox_api::Discovery) {
        if d.reason == Some("invalidAddress") {
            self.accounts.form.status = Status::Incomplete(Field::Address, crate::words::NOT_AN_ADDRESS);
            self.accounts.revision += 1;
            return;
        }
        // Offline, with nothing known about it: Continue tries again (its servers can be
        // filled in by hand too).
        if d.reason == Some("offline") && d.provider == inbox_api::ProviderKind::Unknown {
            let f = &mut self.accounts.form;
            f.discovery = Some(crate::accounts::from_engine(d));
            f.status = Status::Failed(Fault::Offline);
            f.address.focused = true;
            self.accounts.revision += 1;
            return;
        }
        self.apply_discovery(crate::accounts::from_engine(d));
    }

    /// The address changed: what was known of another address goes, a provider's own domain is
    /// looked up at once (no network: the engine knows it), any other once the typing pauses.
    /// The sheet follows a frame later (magic_tick), so its change animates and the typing doesn't.
    fn retarget(&mut self, tx: &mut Tx) {
        let f = &mut self.accounts.form;
        if f.step != crate::accounts::Step::Address || f.reauth.is_some() || f.modify.is_some() {
            return;
        }
        let address = f.address.text.trim().to_ascii_lowercase();
        if f.peeked.as_ref().is_some_and(|p| p.address != address) {
            f.peeked = None;
        }
        if f.lookup.as_ref().is_some_and(|l| l.address != address) {
            f.lookup = None;
        }
        if crate::accounts::looks_complete(&address) && f.peeked.is_none() && f.lookup.is_none() {
            let known = inbox_api::providers::of_address(&address).is_some();
            let due = tx.clock() + if known { 0.0 } else { crate::accounts::LOOKUP_PAUSE };
            f.lookup = Some(crate::accounts::Lookup { address, due, request: None, said: false });
            tx.wake_at(due);
        }
        tx.wake_after(Duration::ZERO);
    }

    /// Each frame: the coach starts once the first account's mail is listed with nothing over the
    /// list, and goes once its closing line has stayed its time.
    fn coach_tick(&mut self, now: f64, tx: &mut Tx) {
        // After the first run's hand-off has landed (onboard::Onboard::coach_may).
        if self.coach_due && self.coach.is_none() && *self.mail.overlay() == Overlay::None && self.mail.directory().own() && !self.mail.list().is_empty() && self.onboard.coach_may(now) {
            self.coach_due = false;
            self.coach = Some(crate::coach::Coach::new());
            // A test profile can say which app opens email links (headless runs don't ask the system).
            if let Some(app) = inbox_api::lab_var!("INBOX_TEST_MAIL_LINKS").ok().filter(|_| self.profile.fixture) {
                crate::native::sample_mail_links(self, inbox_mac::MailLinks::Other(app));
            }
            // A change no input caused: the frame redraws for it (poll reports the revision).
            self.accounts.revision += 1;
            tx.animated();
        }
        // A finished lesson's moment is up: the next one (or the closing line).
        if let Some(c) = self.coach.as_mut() {
            if c.tick(now) {
                if c.finished() {
                    tx.wake_after(Duration::from_secs_f64(crate::coach::END_SECS));
                }
                self.accounts.revision += 1;
                tx.animated();
            } else if let Some(at) = c.done_at {
                tx.wake_after(Duration::from_secs_f64((at + crate::coach::HOLD_SECS - now).max(0.0)));
            }
        }
        // The closing line's time runs only while it can be seen: ⌘K, its last lesson, opens the
        // command menu over it, so its time starts on the first frame after the menu goes, however
        // long it stayed.
        let hidden = *self.mail.overlay() != Overlay::None;
        if let Some(c) = self.coach.as_mut().filter(|c| c.finished()) {
            if hidden {
                c.ended_at = None;
            } else if c.ended_at.is_none() {
                c.ended_at = Some(now);
                tx.wake_after(Duration::from_secs_f64(crate::coach::END_SECS));
            } else if let Some(at) = c.ended_at.filter(|_| !c.over(now)) {
                tx.wake_after(Duration::from_secs_f64((at + crate::coach::END_SECS - now).max(0.0)));
            }
        }
        // After the closing line, once: email links can open in Crypt, where another app opens
        // them now (Settings › General keeps the same choice).
        if self.coach.as_ref().is_some_and(|c| c.over(now) && !c.offering) {
            if self.links_elsewhere() {
                if let Some(c) = self.coach.as_mut() {
                    c.offering = true;
                }
            } else {
                self.coach = None;
                self.coached = true;
                self.save_panes();
            }
            self.accounts.revision += 1;
            tx.animated();
        }
    }

    /// Where the person is, for the coach: writing (a reply or a new message), reading a
    /// conversation, or in the list.
    pub(crate) fn coach_place(&self) -> crate::coach::Place {
        use crate::coach::Place;
        if *self.mail.reply() != crate::mail::Reply::Closed {
            Place::Writing
        } else if self.mail.open_key().is_some() {
            Place::Reader
        } else {
            Place::List
        }
    }

    /// Another app opens email links on this Mac (as the system last said).
    fn links_elsewhere(&self) -> bool {
        matches!(crate::native::mac_state(self).mail_links, inbox_mac::MailLinks::Other(_))
    }

    /// The coach's last card: email links open in Crypt (the system asks the person to confirm).
    pub(crate) fn coach_use_crypt(&mut self, tx: &mut Tx) {
        crate::native::mac_change(self, crate::native::MacChange::UseForMailLinks, tx);
        self.coach_skip(tx);
    }

    /// Skip on the coach's bar: gone, and not shown again.
    pub(crate) fn coach_skip(&mut self, tx: &mut Tx) {
        self.coach = None;
        self.coach_due = false;
        self.coached = true;
        self.save_panes();
        self.accounts.revision += 1;
        tx.animated();
    }

    /// Each frame: a lookup that's due is sent, one that runs a while is said, the sheet becomes
    /// the provider's the address is (or no one's), and a new account's logo leaves its name.
    /// What changes here animates (its own frame, after the typing that caused it).
    fn magic_tick(&mut self, now: f64, tx: &mut Tx) {
        let due = self.accounts.form.lookup.as_ref().filter(|l| l.request.is_none()).map(|l| (l.address.clone(), l.due));
        if let Some((address, at)) = due {
            if now >= at {
                let sent = self.submit(Command::DiscoverAccount { address }, Pending::Peek);
                let f = &mut self.accounts.form;
                match sent {
                    Some(id) => {
                        if let Some(l) = f.lookup.as_mut() {
                            l.request = Some(id);
                            l.due = now;
                        }
                        tx.wake_at(now + crate::accounts::LOOKUP_SAID);
                    }
                    None => f.lookup = None,
                }
            } else {
                tx.wake_at(at);
            }
        }
        if let Some(l) = self.accounts.form.lookup.as_mut().filter(|l| l.request.is_some() && !l.said) {
            if now >= l.due + crate::accounts::LOOKUP_SAID {
                l.said = true;
                self.accounts.animate = true;
                self.accounts.revision += 1;
            } else {
                tx.wake_at(l.due + crate::accounts::LOOKUP_SAID);
            }
        }
        // Form::target: the provider shown stays while the domain is edited, until another (or
        // none) is recognised or no "@" is left.
        let target = self.accounts.form.target();
        if target != self.accounts.form.look {
            self.accounts.form.look = target;
            self.accounts.animate = true;
            self.accounts.revision += 1;
        }
        // Back on Settings (it was added from there): its row brought into view, where the logo lands.
        if let Some(a) = self.accounts.arrived.as_mut().filter(|a| !a.placed) {
            a.placed = true;
            if *self.mail.overlay() == Overlay::Settings {
                // At once, in the frame the logo sets off, so it lands where it's seen.
                tx.scroll_center_in_instant("settings-scroll", format!("account-row-{}", a.account));
            }
        }
        if let Some(a) = &self.accounts.arrived {
            let left = crate::accounts::ARRIVED_SECS - a.since.elapsed().as_secs_f64();
            if left <= 0.0 {
                self.accounts.arrived = None;
                self.accounts.animate = true;
                self.accounts.revision += 1;
            } else {
                tx.wake_after(Duration::from_secs_f64(left));
            }
        }
        if std::mem::take(&mut self.accounts.animate) {
            tx.animated();
            // The sheet's tint on the reveal's spring, with the logo (the sheet's own spring for
            // its colours is a quick 0.15 s, for Settings and Add account trading places).
            tx.color_motion(crate::parts::reveal::REVEAL);
        }
    }

    fn continue_from_address(&mut self) {
        let f = &mut self.accounts.form;
        if f.busy() {
            return;
        }
        // The provider is shown, and it's this address's (not one held while the domain is
        // edited): its sign-in opens with its step (Continue with Google, once).
        f.go_on = f.look.is_some() && f.recognised().is_some_and(|r| r == f.look);
        let address = f.address.text.trim().to_owned();
        // Already here (5W3: adding it again ended in "Google sign-in isn't set up correctly"):
        // go to it and say so, rather than sign in to it twice.
        let existing = self.mail.directory().accounts.iter().find(|a| a.info.kind != "synthetic" && a.info.address.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(&address))).map(|a| a.info.id.clone());
        if let Some(id) = existing {
            let inbox = self.mail.directory().inbox_of(&id).map(|b| inbox_core::MailScope::Mailbox(inbox_core::model::MailboxId::new(b.id.clone())));
            // The app's clock (not 0: the notice would be gone on the next tick), and straight to
            // the mail, not back to Settings if the steps came from there.
            let now = self.mail.last_now();
            self.mail.close_overlays();
            let mut fx = Vec::new();
            if let Some(scope) = inbox {
                fx.extend(self.mail.step(Event::SetScope(scope), now));
            }
            fx.extend(self.mail.compose_own_notice(NoticeKind::Info, format!("{address} is already in Crypt."), None, UndoRef::None, crate::mail::NOTICE_SECS, now));
            self.accounts.form.address.text.clear();
            self.run(fx, None);
            return;
        }
        let f = &mut self.accounts.form;
        if let Some(why) = crate::accounts::address_problem(&address) {
            f.status = Status::Incomplete(Field::Address, why);
            return;
        }
        // Looked up already as it was typed: on at once.
        let lower = address.to_ascii_lowercase();
        if let Some(p) = self.accounts.form.peeked.clone().filter(|p| p.address == lower) {
            self.accounts.fits = p.fits;
            self.discovered(p.answer);
            return;
        }
        // Being looked up: Continue waits for that answer, not a second one.
        let f = &mut self.accounts.form;
        if let Some(id) = f.lookup.as_ref().filter(|l| l.address == lower).and_then(|l| l.request) {
            f.request = Some(id);
            f.status = Status::Looking;
            self.accounts.revision += 1;
            return;
        }
        f.lookup = None;
        // The engine says what it is (round 5's Discover: known providers, autoconfig, MX, SRV;
        // within two seconds, offline at once).
        match self.submit(Command::DiscoverAccount { address }, Pending::Discover) {
            Some(id) => {
                let f = &mut self.accounts.form;
                f.request = Some(id);
                f.status = Status::Looking;
            }
            None => self.accounts.form.status = Status::Failed(Fault::Full),
        }
        self.accounts.revision += 1;
    }

    /// The engine's answer to Continue: the easiest way that works for the address, filled in.
    fn apply_discovery(&mut self, mut d: crate::accounts::Discovery) {
        use crate::accounts::{Kind, Provider, Step};
        // Google: an app password, unless Google's own sign-in is switched on for new accounts
        // (inbox_api::google_sign_in_offered); then the client this build carries, else the
        // person's own that fits this address (one an account at its domain uses, else the
        // newest); with none, an app password.
        self.load_clients();
        let service_fit = self.accounts.fits.as_ref().and_then(|f| f.first().cloned());
        let fit = if self.engine.as_ref().is_some_and(Mailer::remote_sign_in) {
            service_fit
        } else {
            self.accounts.clients.by_id(crate::clients::BUILT_IN).map(|c| c.id.clone()).or(service_fit).or_else(|| self.accounts.clients.legacy_config().map(|_| crate::clients::LEGACY.to_owned()))
        };
        if matches!(d.provider, Provider::Microsoft)
            && let Some(app) = crate::microsoft::built_in_for(self.accounts.form.address.text.trim())
        {
            self.accounts.ms_app = Some(app);
        }
        if let Some(gmail) = d.by_password.as_deref_mut() {
            crate::accounts::stand_in_gmail(gmail, self.profile.fixture);
        }
        crate::accounts::stand_in_imap(&mut d, self.profile.fixture);
        let have_app = self.accounts.ms_app.is_some();
        let f = &mut self.accounts.form;
        f.status = Status::Editing;
        // "Other ways to connect" from the address step: its step opens with them shown, and the
        // browser stays shut (go_on is taken below).
        let ways = std::mem::take(&mut f.ways_first);
        f.ways_open = ways;
        if ways {
            f.go_on = false;
        }
        f.address.focused = false;
        let provider = d.provider.clone();
        let by_password = d.by_password.is_some();
        let no_imap = d.no_imap;
        f.discovery = Some(d);
        match provider {
            // No IMAP at all: the address step says what the provider's way is, with no password step.
            _ if no_imap => f.address.focused = true,
            Provider::Google if (fit.is_none() || !inbox_api::google_sign_in_offered()) && by_password => f.use_password(),
            Provider::Google => {
                f.kind = Kind::Google;
                f.step = if fit.is_some() { Step::Google } else { Step::Client };
                f.client = fit;
            }
            // A personal address goes straight to the browser when Inbox ships its own
            // registration for them (the engine's microsoft_built_in()); else the person's own.
            Provider::Microsoft => {
                f.kind = Kind::Microsoft;
                f.step = if have_app { Step::Google } else { Step::Client };
            }
            Provider::Imap { .. } => f.use_password(),
        }
        let step = f.step;
        self.accounts.revision += 1;
        // The keys go to the sign-in's button (the field that had them is gone), not to the
        // window's Settings: the address, Return, Return signs in (6R1). Without a client, to its
        // ID, unless the ways are open: then nothing new takes them.
        match step {
            Step::Google => self.run(vec![crate::mail::Effect::FocusKey("sign-in".to_owned())], None),
            Step::Client if !ways => {
                let own = self.accounts.form.kind == crate::accounts::Kind::Microsoft && crate::microsoft::built_in_for(self.accounts.form.address.text.trim()).is_none();
                self.run(vec![crate::mail::Effect::FocusKey(if own { "own-microsoft" } else { "account-field-client-id" }.to_owned())], None)
            }
            _ => {}
        }
        self.check_google();
        // "Continue with Google" (or Microsoft) was pressed with the provider shown: its sign-in
        // opens now, not after a second press of the same words.
        let ready = self.accounts.google_ready || self.accounts.form.kind == Kind::Microsoft;
        if std::mem::take(&mut self.accounts.form.go_on) && step == Step::Google && ready {
            self.sign_in();
        }
    }

    fn focus_form(&mut self) {
        let f = &mut self.accounts.form;
        if (f.reauth.is_some() && f.kind != crate::accounts::Kind::Imap) || f.modify.is_some() {
            return;
        }
        // The address first; on the password step, the password.
        match f.step {
            crate::accounts::Step::Password => f.password.focused = true,
            crate::accounts::Step::Client => f.client_id.focused = true,
            _ => f.address.focused = true,
        }
    }

    /// The open draft's signature follows its From (`Composer::swap_signature`).
    fn match_signature(&mut self) {
        let Some(d) = self.composer.draft.as_ref() else { return };
        let from = if d.fields.from.is_empty() { self.mail.directory().account(&d.account).and_then(|a| a.info.address.clone()).unwrap_or_default() } else { d.fields.from.clone() };
        let block = self.mail.settings().signature(&from).map(inbox_core::Signature::block).unwrap_or_default();
        self.composer.swap_signature(&block);
    }

    /// Settings' signature fields, one per send-as address, filled from the settings as the
    /// sheet opens (what's typed then saves as it goes).
    fn fill_signatures(&mut self) {
        self.load_clients();
        // Gmail's own signature for an address (its send-as setting, as plain text) is offered
        // once, as the starting text of an empty one; emptied after that, it stays empty.
        let offers: Vec<(String, String)> = self
            .mail
            .directory()
            .accounts
            .iter()
            .flat_map(|a| a.identities.iter())
            .filter(|i| !i.signature.trim().is_empty() && !self.mail.settings().signatures.contains_key(&i.address.to_lowercase()))
            .map(|i| (i.address.clone(), i.signature.trim_end().to_owned()))
            .collect();
        for (address, text) in offers {
            let fx = self.mail.step(Event::SetSignature(address, inbox_core::Signature { text, gmail_offered: true }), 0.0);
            self.run(fx, None);
        }
        let settings = self.mail.settings().clone();
        let mut fields = std::collections::BTreeMap::new();
        for (_, address, _) in crate::compose::identities(self.mail.directory()) {
            let key = address.to_lowercase();
            let text = settings.signatures.get(&key).map(|s| s.text.clone()).unwrap_or_default();
            fields.insert(key, TextEdit::new(text));
        }
        self.composer.signatures = fields;
        self.composer.revision += 1;
        // Their order is by use: how much of each account's Sent is from each address.
        let own: Vec<String> = self.mail.directory().accounts.iter().filter(|a| a.info.kind != "synthetic").map(|a| a.info.id.clone()).collect();
        self.composer.outbox.ask_sent_counts(own.into_iter());
    }

    /// Settings › OpenCode: how it stands, asked as the sheet opens.
    fn ask_opencode(&mut self) {
        let _sent = self.submit(Command::OpenCodeStatus, Pending::OpenCodeStatus);
    }

    /// Settings asked to show `key`: Advanced opened for what lives there; the addresses an account
    /// sends from shown on that account's page (the one most sent from). The key to scroll to.
    fn reveal_in_settings(&mut self, key: String) -> String {
        if *self.mail.overlay() != Overlay::Settings {
            return key;
        }
        if crate::parts::settings::in_advanced(&key) {
            self.accounts.advanced = true;
            self.accounts.detail = None;
            self.accounts.revision += 1;
        } else if key == "signatures" {
            let dir = self.mail.directory();
            let used = |a: &inbox_api::Account| a.identities.iter().map(|x| self.composer.outbox.sent_counts.get(&x.address.to_lowercase()).copied().unwrap_or(0)).sum::<usize>();
            // The most sent from; on a tie, the first in the list.
            let pick = dir.accounts.iter().filter(|a| a.info.kind != "synthetic" && !a.identities.is_empty()).rev().max_by_key(|a| used(a)).map(|a| a.info.id.clone());
            if let Some(id) = pick {
                self.accounts.detail = Some(id);
                self.accounts.revision += 1;
            }
        }
        key
    }

    fn overlay_moved(&mut self, before: &Overlay) {
        let form = |o: &Overlay| matches!(o, Overlay::AddAccount { .. });
        let now = self.mail.overlay().clone();
        if now == Overlay::Settings && *before != Overlay::Settings {
            self.fill_signatures();
            self.ask_opencode();
            self.mail.rules_mut().want_list(inbox_core::time::now_ms());
        }
        if form(&now) && !form(before) {
            self.check_google();
            self.accounts.first = !self.mail.directory().own();
            // Adding starts at the address (signing in again and allowing changes have their own
            // one-button sheet).
            // Busy (a check on its way): the step it was on stays (review 10: an IMAP check
            // reopened on Google's step).
            if self.accounts.form.reauth.is_some() && self.accounts.form.kind == crate::accounts::Kind::Imap {
                self.accounts.form.step = crate::accounts::Step::Password;
            } else if self.accounts.form.reauth.is_some() || self.accounts.form.modify.is_some() {
                self.accounts.form.step = crate::accounts::Step::Google;
            } else if !self.accounts.form.busy() {
                let f = &mut self.accounts.form;
                f.step = crate::accounts::Step::Address;
                (f.app_page_opened, f.ways_first, f.ms_own) = (false, false, false);
            }
            self.focus_form();
            self.accounts.revision += 1;
        } else if form(before) && !form(&now) {
            self.accounts.allowing = None;
            self.cancel_sign_in();
            if let Some(engine) = self.engine.as_mut() { engine.sign_in_here(false); }
            // Closed: the first run's sheet doesn't open by itself again (saved after the sign-in
            // is called off, so no waiting address is kept, 7N5).
            if !self.welcomed {
                self.welcomed = true;
                self.save_panes();
            }
            // A password asked for again: none of it is the next add's.
            if self.accounts.form.reauth.is_some() && self.accounts.form.kind == crate::accounts::Kind::Imap {
                self.accounts.form = crate::accounts::Form::default();
            }
            self.accounts.form.reauth = None;
            self.accounts.form.reauth_address = None;
            self.accounts.form.modify = None;
            self.accounts.form.forget_password();
            if !self.accounts.form.busy() {
                self.accounts.form.status = Status::Editing;
            }
            self.accounts.revision += 1;
        }
        if now != Overlay::Settings {
            self.remote.leave();
            self.agents.leave();
            if *before == Overlay::Settings {
                self.agents.settings_closed();
            }
            let wake = self.wake_up();
            self.servers.leave(&self.profile.path, &wake);
            self.accounts.confirm = None;
            // Settings opens on its list again, Advanced closed.
            if *before == Overlay::Settings {
                self.accounts.detail = None;
                self.accounts.advanced = false;
            }
        }
        // Settings closing with a snippet open: one left empty goes, as closing it would.
        if *before == Overlay::Settings && now != Overlay::Settings {
            self.snippets_closed();
        }
    }

    /// Steps the mail outside a handler (scenes, before the first frame).
    pub fn step(&mut self, event: Event) {
        let before = self.mail.overlay().clone();
        let fx = self.mail.step(event, 0.0);
        self.run(fx, None);
        self.overlay_moved(&before);
        self.pump();
        if self.headless && !self.realtime {
            self.settle(Duration::from_secs(5));
        }
        self.rest_cursor();
        self.sync_notice();
    }

    /// The engine has a Google sign-in page for the form's sign-in: the browser opens it, and
    /// the form waits for the browser to hand the result back, or for the person to paste it
    /// where the browser can't. A fixture profile never opens a browser: with
    /// INBOX_FIXTURE_BROWSER it leaves the page in that folder for a test's stand-in browser.
    fn authorization(&mut self, a: Authorization, tx: Option<&mut Tx>) {
        if self.accounts.form.request != Some(a.request) || !self.accounts.form.signing_in() { return; }
        #[cfg(not(target_arch = "wasm32"))]
        let listening = {
            self.callback = self.engine.as_ref().is_some_and(Mailer::remote_sign_in)
                .then(|| crate::accounts::Callback::start(a.request, &a.url, self.wake_up())).flatten();
            self.callback.is_some()
        };
        #[cfg(target_arch = "wasm32")]
        let listening = false;
        let form = &mut self.accounts.form;
        form.status = match a.mode {
            _ if listening => Status::Browser,
            _ if crate::accounts::paste_sign_in() => Status::Paste,
            CompletionMode::Loopback => Status::Browser,
            CompletionMode::Paste => Status::Paste,
        };
        // Kept across a quit while it waits (7N5).
        self.save_panes();
        self.accounts.browser_at = Some(Instant::now());
        self.accounts.browser_late = false;
        let form = &mut self.accounts.form;
        let waiting = form.status == Status::Browser;
        if form.status == Status::Paste {
            form.redirect.focused = true;
        }
        // The button pressed is gone: focus stays in the form (and a second Return does no harm).
        if waiting {
            self.run(vec![crate::mail::Effect::FocusKey("sign-in-waiting".to_owned())], None);
        }
        self.accounts.revision += 1;
        let url = Zeroizing::new(a.url);
        if self.profile.fixture {
            if let Some(dir) = fixture_browser() {
                write_private(&dir.join("authorize-url"), &url);
            }
            return;
        }
        #[cfg(target_arch = "wasm32")]
        if crate::web::fill_tab(&url) {
            return;
        }
        match tx {
            Some(tx) => {
                let _refused = tx.open_url(&url);
            }
            None => self.sign_in_page = Some(url),
        }
    }

    /// Files were attached (or why one wasn't): shown, said aloud.
    fn say_attached(&mut self, said: Option<String>, why: Option<String>, tx: &mut Tx) {
        // Why one wasn't added is a fact, not an alarm: the quiet line beside Send.
        if let Some(w) = &why {
            self.composer.line = Some((w.clone(), false));
            self.composer.revision += 1;
        }
        // What was attached in sight above Send (it landed half under it at 1440x900): the files
        // are the message's end, and the sticky foot sits under them there.
        // Short, the files fold into the foot ("1 file"): nothing to bring into view, and
        // scrolling to the end put To under the band (c640).
        if said.is_some() && !crate::parts::compose::short() {
            tx.scroll_into_view(crate::parts::compose::END_KEY);
        }
        let words = [said, why].into_iter().flatten().collect::<Vec<_>>().join(". ");
        if !words.is_empty() {
            tx.announce(words, rune::LiveRegion::Polite);
        }
        tx.wake_at(tx.clock() + 0.7);
    }

    /// Stops waiting for a Google sign-in. The engine has no way to call one off, so an empty
    /// address ends it there (the engine would otherwise hold the name for five minutes).
    fn cancel_sign_in(&mut self) {
        let form = &mut self.accounts.form;
        if !form.signing_in() {
            return;
        }
        let request = form.request.take();
        // A wait on the person's own client called off: Google may have said "Access blocked"
        // on its own page (a consent screen in testing, this address not a test user), which
        // never comes back here; said, with the page to fix it.
        let own = form.status == Status::Browser && form.client.as_deref().is_some_and(|c| c != crate::clients::LEGACY && c != crate::clients::BUILT_IN);
        form.status = if own { Status::Failed(Fault::Provider(inbox_api::ProviderFailure { kind: inbox_api::FailureKind::Permission, status: None, reason: "notTestUser", domain: "google", retry_after: None })) } else { Status::Editing };
        form.redirect = TextEdit::new("");
        if let Some(request) = request {
            let _sent = self.submit(Command::CancelGoogle { request }, Pending::Redirect);
        }
        // Nothing waits on the browser now (7N5).
        self.save_panes();
    }

    fn continue_at(&self) -> [u64; 3] {
        let v = self.mail.revisions();
        [v.selection, v.reply, v.overlay]
    }

    fn continue_draft(&mut self, account: String, entry: String, conversation: Option<String>, local: bool, tx: Option<&mut Tx>) {
        if local && self.composer.outbox.draft(&entry).is_some_and(|d| d.account == account) {
            self.continue_request = None;
            self.open_saved_draft(account, entry, tx);
            return;
        }
        let at = self.continue_at();
        if self.continue_request.and_then(|id| self.pending.get(&id)).is_some_and(|p| {
            matches!(p, Pending::Continue { account: a, entry: e, local: l, at: v, .. } if *a == account && *e == entry && *l == local && *v == at)
        }) {
            return;
        }
        let command = if local { Command::GetDraft(entry.clone()) } else { Command::ContinueDraft { account: account.clone(), entry: entry.clone() } };
        self.continue_request = self.submit(command, Pending::Continue { account, entry, conversation, local, at });
        if self.continue_request.is_none() {
            self.continue_failed();
        }
    }

    fn open_saved_draft(&mut self, account: String, id: String, tx: Option<&mut Tx>) {
        let Some(d) = self.composer.outbox.draft(&id).filter(|d| d.account == account && !crate::compose::sent_elsewhere(d)) else {
            self.continue_failed();
            return;
        };
        let conversation = if d.mode == Mode::New { None } else { d.thread_key().filter(|k| k.account == account).map(|k| k.id) };
        let now = tx.as_deref().map_or_else(|| self.mail.last_now(), Tx::clock);
        let fx = self.mail.step(Event::OpenOwnDraft { id, account, conversation }, now);
        self.run(fx, tx);
    }

    fn continue_failed(&mut self) {
        let fx = self.mail.compose_notice(NoticeKind::Failed, "Couldn't open the saved draft".to_owned(), None, UndoRef::None, crate::mail::NOTICE_SECS, self.mail.last_now());
        self.run(fx, None);
    }

    /// Starts a Google sign-in for the form: a new account, or signing one in again.
    /// What the composer was asked to do.
    fn compose(&mut self, act: ComposeAct, mut tx: Option<&mut Tx>) {
        if matches!(&act, ComposeAct::Open { .. } | ComposeAct::OpenDraft(_) | ComposeAct::Close | ComposeAct::Discard | ComposeAct::Send | ComposeAct::SendDone | ComposeAct::SendLater(_) | ComposeAct::UndoSend(_) | ComposeAct::UndoDiscard) {
            self.continue_request = None;
        }
        let now = tx.as_deref().map_or(0.0, Tx::clock);
        // A reply's card comes and goes in the frame it's asked for (the conversation lands its
        // changes at once), but these commits stay animated: the conversation glides to a reply
        // opening at its end, and Send and Undo carry the words between the card and the message
        // on its way (`Tx::launch`). Everything else the composer does lands in one frame: faded,
        // a new message's page showed through what takes its place.
        let card = self.composer.draft.as_ref().is_some_and(|d| d.thread.is_some()) && !self.mail.composing_new();
        let moves = match &act {
            ComposeAct::Open { thread: Some(_), mode } => *mode != Mode::New,
            ComposeAct::OpenDraft(id) => !self.mail.composing_new() && self.composer.outbox.draft(id).is_some_and(|d| d.thread.is_some()),
            ComposeAct::Close | ComposeAct::Send | ComposeAct::SendLater(_) | ComposeAct::SendDone => card,
            // Undo brings a sent reply's card back into its conversation the way it came.
            ComposeAct::UndoSend(id) => self.composer.outbox.outgoing.iter().any(|o| o.id == *id && o.draft.thread.is_some()),
            _ => false,
        };
        if let Some(tx) = tx.as_deref_mut() {
            if moves {
                tx.animated();
            } else {
                tx.instant();
            }
        }
        let was_new = self.mail.composing_new();
        match act {
            ComposeAct::Open { mode, thread } => {
                if self.composer.draft.is_some() {
                    self.composer.close();
                }
                match thread.as_ref().and_then(|t| self.composer.outbox.draft_for(t).cloned()) {
                    // A reply that has to go as a new message (begun_in) opens where it was
                    // begun, as it was written: under this conversation.
                    Some(mut d) => {
                        if d.thread.is_none() {
                            d.thread = d.begun_in.clone();
                        }
                        self.composer.load(d);
                    }
                    None => {
                        let d = self.begin_draft(mode, thread.as_ref());
                        self.composer.load_new(d);
                    }
                }
                self.say_why_not_sent();
                self.focus_compose(mode);
            }
            ComposeAct::OpenDraft(id) => {
                if self.composer.draft.as_ref().is_some_and(|d| d.id == id) {
                    return;
                }
                if let Some(d) = self.composer.outbox.draft(&id).cloned() {
                    if self.composer.draft.is_some() {
                        self.composer.close();
                    }
                    let mode = d.mode;
                    self.composer.load(d);
                    self.say_why_not_sent();
                    self.focus_compose(mode);
                }
            }
            ComposeAct::Close => {
                self.unfocus_compose(None, was_new);
                let kept = self.composer.draft.as_ref().map(|d| if d.engine { crate::words::draft_saved(crate::compose::on_server(d), self.composer.saved_on.as_deref()) } else { "Draft saved".to_owned() });
                if self.composer.close() {
                    // Said only when it's true: the demo's file may not have been written.
                    let fx = if self.composer.outbox.write_failed.get() {
                        self.mail.compose_notice(NoticeKind::Failed, concat!("The draft couldn't be saved on ", mac!(), ". The disk may be full: free some space and close it again.").to_owned(), None, UndoRef::None, crate::mail::NOTICE_SECS, now)
                    } else {
                        self.mail.compose_notice(NoticeKind::Sent, kept.unwrap_or_else(|| "Draft saved".to_owned()), None, UndoRef::None, 3.0, now)
                    };
                    self.run(fx, None);
                }
            }
            ComposeAct::SendLater(at) => {
                self.composer.later_at = Some(at);
                self.composer.later_open = false;
                self.compose(ComposeAct::Send, tx.as_deref_mut());
                self.composer.later_at = None;
            }
            ComposeAct::SendDone => {
                let reply = self.composer.draft.as_ref().and_then(|d| d.thread_key());
                self.compose(ComposeAct::Send, tx.as_deref_mut());
                // Sent (its draft is gone, not held back by a problem): its conversation is done.
                if self.composer.draft.is_none()
                    && let Some(key) = reply
                    && self.mail.rights(&key).archive
                {
                    let fx = self.mail.step(crate::mail::Event::ArchiveItem(crate::mail::Item::Thread(key)), now);
                    self.run(fx, tx.as_deref_mut());
                    let fx = self.mail.send_with_done(now);
                    self.run(fx, tx.as_deref_mut());
                }
            }
            ComposeAct::FollowUp(at) => self.followup_event(at),
            ComposeAct::SendNow(id) => {
                if let Some(out) = self.composer.outbox.send_now(id, crate::compose::now_ms()) {
                    self.composer.revision += 1;
                    self.sync_drafts();
                    let fx = self.mail.compose_notice(NoticeKind::Sent, crate::words::sends_in(crate::compose::HOLD_SECS as u64), None, UndoRef::Send(out), crate::compose::HOLD_SECS, now);
                    self.run(fx, None);
                }
            }
            ComposeAct::Unschedule(id) => {
                self.composer.outbox.unschedule(id, crate::compose::now_ms());
                self.composer.revision += 1;
                self.sync_drafts();
            }
            ComposeAct::Send => {
                // Sent from another device while open here: never a second time.
                if self.composer.draft.as_ref().is_some_and(crate::compose::sent_elsewhere) {
                    self.composer.line = Some((crate::words::DRAFT_SENT_ELSEWHERE.to_owned(), true));
                    self.composer.revision += 1;
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.announce(crate::words::DRAFT_SENT_ELSEWHERE, rune::LiveRegion::Assertive);
                    }
                    return;
                }
                // From an address it can't send from: why, and nothing chosen for the person.
                if let Some(d) = self.composer.draft.as_ref()
                    && let Some(why) = crate::compose::unusable(self.mail.directory(), &d.account, &d.fields.from)
                {
                    let line = crate::words::unusable_line(&d.fields.from, why);
                    self.composer.line = Some((line.clone(), true));
                    self.composer.revision += 1;
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.announce(&line, rune::LiveRegion::Assertive);
                    }
                    return;
                }
                self.composer.settle();
                // What stops it goes under the field to fix, which takes the keyboard; it's
                // marked invalid there and said at once.
                if let Some((field, why)) = self.composer.problem_at() {
                    self.composer.note = Some((field, why.clone()));
                    self.composer.focus(field);
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.announce(why, rune::LiveRegion::Assertive);
                        tx.scroll_into_view(crate::parts::compose::field_key(field));
                    }
                    return;
                }
                // It was another account's, which was removed: the From it has now is asked about once.
                if let Some(line) = self.composer.asked_from.take() {
                    let line = format!("{line} {} sends it.", crate::words::send_key_text());
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.announce(line.clone(), rune::LiveRegion::Assertive);
                    }
                    self.composer.line = Some((line, false));
                    self.composer.revision += 1;
                    return;
                }
                // A forward still waiting for its message's files doesn't go without them (4W4).
                if self.composer.files_wait.is_some() {
                    self.composer.line = Some((FILES_COMING.to_owned(), true));
                    self.composer.revision += 1;
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.announce(FILES_COMING, rune::LiveRegion::Assertive);
                    }
                    return;
                }
                // An account's files go as the engine's copies (round 8: replaced "Files can't be
                // sent yet" and the stay-a-draft path). Send waits for any still being taken or
                // fetched, and names one that couldn't be fetched.
                self.composer.check_files(true);
                if let Some(why) = self.composer.files_not_ready() {
                    self.composer.line = Some((why.clone(), true));
                    self.composer.revision += 1;
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.announce(why, rune::LiveRegion::Assertive);
                    }
                    return;
                }
                // The words speak of a file and none is attached: asked once, as for a subject.
                let no_files = self.composer.draft.as_ref().is_none_or(|d| d.fields.attachments.is_empty());
                if no_files && !self.composer.asked_no_file && crate::compose::mentions_attachment(&self.composer.body.text) {
                    self.composer.asked_no_file = true;
                    self.composer.line = Some((format!("You mention an attachment, but nothing is attached. {} attaches a file; {} sends it as it is.", crate::words::attach_key_hint(), crate::words::send_key_text()), false));
                    self.composer.revision += 1;
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.announce(format!("You mention an attachment, but nothing is attached. {} attaches a file; {} sends it as it is.", crate::words::attach_key_spoken(), crate::words::send_key_spoken()), rune::LiveRegion::Assertive);
                    }
                    return;
                }
                // No subject on a new message or a forward: asked once, beside Send; ⌘↩ again
                // sends it. A message without text but with a subject goes.
                let no_subject = self.composer.draft.as_ref().is_some_and(|d| matches!(d.mode, Mode::New | Mode::Forward) && self.composer.subject.text.trim().is_empty());
                if no_subject && !self.composer.asked_no_subject {
                    self.composer.asked_no_subject = true;
                    self.composer.line = Some((format!("No subject. Send anyway? {} sends it.", crate::words::send_key_text()), false));
                    self.composer.revision += 1;
                    if let Some(tx) = tx.as_deref_mut() {
                        tx.announce(format!("No subject. Send anyway? {} sends it.", crate::words::send_key_spoken()), rune::LiveRegion::Assertive);
                    }
                    return;
                }
                self.composer.save_now();
                self.composer.keep_body();
                let Some(d) = self.composer.draft.take() else { return };
                let subject = crate::compose::named(&d);
                // Its conversation (or, in Drafts, the draft's own row) going is the app's doing.
                self.mail.leaving_by_own(d.thread_key());
                // Send later: the time it was asked for (`ComposeAct::SendLater`).
                let later = self.composer.later_at;
                let out = match later {
                    Some(at) => self.composer.outbox.send_later(&d.id, at, crate::compose::now_ms()),
                    None => self.composer.outbox.send(&d.id, crate::compose::now_ms()),
                };
                if let Some(out) = out {
                    // The words leave the card for their place in the conversation; the card itself
                    // goes in this frame and the message on its way is there in it.
                    if card && let Some(tx) = tx.as_deref_mut() {
                        tx.motion(crate::parts::compose::LAUNCH);
                        tx.launch(crate::parts::compose::BODY_KEY, crate::parts::compose::out_body_key(out));
                    }
                    self.send_followup(&d, later);
                    // The engine's copy of a reply doesn't carry its conversation; the composer's
                    // does, and the list marks the conversation "Sending…" by it.
                    if let Some(o) = self.composer.outbox.outgoing.iter_mut().find(|o| o.id == out) && o.draft.thread.is_none() {
                        o.draft.thread = d.thread.clone();
                    }
                    self.sync_drafts();
                    self.composer.revision += 1;
                    self.mail.compose_closed();
                    self.unfocus_compose(tx.as_deref_mut(), was_new);
                    let fx = match later {
                        Some(at) => self.mail.compose_notice(NoticeKind::Sent, crate::words::scheduled_notice(&self.mail.clock().when(at)), subject, UndoRef::Send(out), crate::mail::NOTICE_SECS * 2.0, now),
                        None => self.mail.compose_notice(NoticeKind::Sent, crate::words::sends_in(crate::compose::HOLD_SECS as u64), subject, UndoRef::Send(out), crate::compose::HOLD_SECS, now),
                    };
                    self.run(fx, None);
                }
            }
            ComposeAct::Discard => {
                self.composer.collect();
                self.composer.keep_body();
                if let Some(d) = self.composer.draft.take() {
                    self.mail.leaving_by_own(d.thread_key());
                    if let Some((account, entry)) = self.continued.get(&d.id) {
                        self.mail.set_draft_aside(account, entry, true);
                    }
                    self.composer.outbox.discard(&d.id, crate::compose::now_ms());
                    self.composer.revision += 1;
                    self.mail.compose_closed();
                    self.unfocus_compose(tx, was_new);
                    let fx = self.mail.compose_notice(NoticeKind::Deleted, "Draft discarded".to_owned(), None, UndoRef::Discard, crate::mail::NOTICE_SECS, now);
                    self.run(fx, None);
                }
            }
            ComposeAct::UndoSend(id) => {
                if moves {
                    self.composer.undoing = Some(id);
                }
                if let Some(d) = self.composer.outbox.undo_send(id, crate::compose::now_ms()) {
                    let (thread, mode) = (d.thread_key(), d.mode);
                    self.composer.load(d);
                    self.show_composer(thread);
                    self.focus_compose(mode);
                    self.undo_settled(true, now);
                } else if !self.composer.outbox.outgoing.iter().any(|o| o.id == id && o.undoing()) {
                    // Not asked of the engine (whose answer brings the draft back): it couldn't
                    // be taken back, and what says why comes in the notice's place.
                    self.undo_settled(false, now);
                }
            }
            ComposeAct::UndoDiscard => {
                if let Some(d) = self.composer.outbox.undo_discard() {
                    if let Some((account, entry)) = self.continued.get(&d.id) {
                        self.mail.set_draft_aside(account, entry, false);
                    }
                    let (thread, mode) = (d.thread_key(), d.mode);
                    self.composer.load(d);
                    self.show_composer(thread);
                    self.focus_compose(mode);
                }
            }
            ComposeAct::CheckAgain(id) => {
                self.composer.outbox.check_again(id);
                self.composer.revision += 1;
            }
            ComposeAct::TryNow(id) => {
                self.composer.outbox.try_now(id);
                self.composer.revision += 1;
            }
            ComposeAct::Write(act) => self.write(act, tx),
            ComposeAct::Chip(words) => self.chip_into_draft(&words),
            ComposeAct::Snippet(act) => self.snippet(act, tx),
            ComposeAct::SendAgain(id) => {
                if let Some(out) = self.composer.outbox.send_again(id, crate::compose::now_ms()) {
                    self.composer.revision += 1;
                    let fx = self.mail.compose_notice(NoticeKind::Sent, crate::words::sends_in(crate::compose::HOLD_SECS as u64), None, UndoRef::Send(out), crate::compose::HOLD_SECS, now);
                    self.run(fx, None);
                }
            }
        }
        self.pump_compose();
        self.sync_drafts();
    }

    /// The composer closed: its fields let go of the keyboard, which goes back to the
    /// conversation (or the list, after a new message).
    /// What's being written is on screen: a new message, or a reply in the conversation open.
    fn composer_in_sight(&self) -> bool {
        match self.mail.reply() {
            crate::mail::Reply::New => true,
            crate::mail::Reply::Open { thread } => !self.mail.list_shown() && self.mail.open_key() == Some(thread),
            crate::mail::Reply::Closed => false,
        }
    }

    /// The conversation being answered isn't on screen any more (marked done, deleted, stepped
    /// past, unread): its reply is put away as Escape puts it away, saved, and gives up the keys.
    fn leave_composer(&mut self, tx: &mut Tx) {
        if self.composer.draft.is_none() || self.composer_in_sight() {
            return;
        }
        for f in [ComposeField::To, ComposeField::Cc, ComposeField::Bcc, ComposeField::Subject, ComposeField::Body, ComposeField::Quote] {
            self.composer.edit(f).focused = false;
        }
        self.composer.moving = None;
        self.composer.typed = false;
        if matches!(self.asked, Some((Wanted::Compose(_), _))) {
            self.asked = None;
        }
        self.composer.close();
        self.mail.compose_closed();
        self.sync_drafts();
        // Its field took the focus with it.
        if tx.focused().is_none_or(crate::parts::compose::holds) {
            tx.focus_when_shown(if self.mail.list_shown() { list::KEY } else { thread::KEY }, false);
        }
    }

    fn unfocus_compose(&mut self, tx: Option<&mut Tx>, new: bool) {
        for f in [ComposeField::To, ComposeField::Cc, ComposeField::Bcc, ComposeField::Subject, ComposeField::Body, ComposeField::Quote] {
            self.composer.edit(f).focused = false;
        }
        if let Some(tx) = tx {
            tx.focus_when_shown(if new { list::KEY } else { thread::KEY }, false);
        }
    }

    /// The caret goes to the body, or the To field when it's empty (a new message, a forward).
    fn focus_compose(&mut self, mode: Mode) {
        let c = &mut self.composer;
        for f in [ComposeField::To, ComposeField::Cc, ComposeField::Bcc, ComposeField::Subject, ComposeField::Body, ComposeField::Quote] {
            c.edit(f).focused = false;
        }
        let to = matches!(mode, Mode::New | Mode::Forward) && c.tokens(ComposeField::To).is_empty();
        c.edit(if to { ComposeField::To } else { ComposeField::Body }).focused = true;
        self.reply.focused = false;
        c.reveal = true;
        c.revision += 1;
    }

    /// A new draft, filled in from the conversation: who it goes to, the subject, the original
    /// quoted below.
    fn begin_draft(&mut self, mode: Mode, thread: Option<&inbox_api::Key>) -> crate::compose::Draft {
        let dir = self.mail.directory();
        // A new message goes from the account whose mailbox is in view, when it can send (as in
        // Mail; round 13: from beta's inbox it went from alpha), else the first that can.
        let can = |id: &str| crate::compose::can_compose(dir, id) == crate::compose::Can::Yes;
        let in_view = dir.account_of(&self.mail.route().scope).map(|a| a.info.id.clone()).filter(|id| can(id));
        let account = thread.map(|t| t.account.clone()).or(in_view).or_else(|| dir.accounts.iter().find(|a| can(&a.info.id)).map(|a| a.info.id.clone())).unwrap_or_default();
        let page = self.mail.reader().page.as_ref().filter(|p| Some(&p.key) == thread);
        // The message the person replied to from its header, else the newest.
        let answered = page.and_then(|p| self.mail.reply_parent().and_then(|id| p.messages.iter().find(|m| m.header.id == id)).or(p.messages.last()));
        let engine = dir.account(&account).is_some_and(|a| a.info.kind != "synthetic");
        let own = dir.account(&account).and_then(|a| a.info.address.clone()).unwrap_or_default();
        // Filled in at once from what's on screen, so writing starts now; an account of the
        // person's own then takes the engine's recipients, subject and quote as they arrive.
        let mut f = crate::compose::Fields { from: if engine { String::new() } else { own.clone() }, ..Default::default() };
        // A forward of a message whose parts aren't known yet (opened a moment ago) waits for
        // them; its files and block come when they are (4W4).
        let known = answered.is_some_and(|m| matches!(m.content, inbox_api::ContentState::Loaded));
        // An account's forward gets the original's files from the engine (fetched once); the
        // demo's are added here, waiting for the message's parts when they aren't known yet.
        self.composer.files_wait = (mode == Mode::Forward && !known && !engine).then(|| thread.cloned()).flatten().map(|k| (k, answered.map(|m| m.header.id.clone())));
        // The account's own send-as addresses, for the From a reply goes from.
        let mine: Vec<String> = dir.account(&account).map(|a| a.identities.iter().filter(|i| i.verified).map(|i| i.address.clone()).chain(a.info.address.iter().cloned()).collect()).unwrap_or_default();
        if let (Some(p), Some(last)) = (page, answered) {
            let h = &last.header;
            // A reply goes from the address the message was sent to, when it's one of the
            // account's (the engine decides the same from delivery addresses; this is the screen's
            // guess until it answers, and what an offline reply that goes as new keeps).
            if mode != Mode::New
                && let Some(to_me) = h.to.iter().chain(&h.cc).filter_map(|x| x.address.as_deref()).find(|a| mine.iter().any(|m| m.eq_ignore_ascii_case(a)))
            {
                f.from = to_me.to_owned();
            }
            let token = |n: &str, a: &str| if n.is_empty() || n == a { a.to_owned() } else { format!("{n} <{a}>") };
            let from = h.from.address.clone().unwrap_or_default();
            // The person's own addresses never stay in a reply's To or Cc (`without_own`); a
            // reply to their own message goes to its recipients.
            // The sending account's addresses; the person's other accounts stay where they were.
            let mut owned = crate::compose::own_addresses_of(dir, &account);
            if !own.is_empty() {
                owned.push(own.to_lowercase());
            }
            let original: Vec<String> = h.to.iter().filter_map(|x| x.address.as_ref().map(|a| token(&x.name, a))).collect();
            if matches!(mode, Mode::Reply | Mode::ReplyAll) {
                if !last.from_me && !from.is_empty() {
                    f.to = vec![token(&h.from.name, &from)];
                }
                if mode == Mode::ReplyAll {
                    // To stays To and Cc stays Cc, as Gmail, Outlook and Apple Mail keep them.
                    for x in &h.to {
                        if let Some(a) = x.address.as_ref()
                            && !f.to.iter().any(|t| crate::compose::address_of(t).eq_ignore_ascii_case(a))
                        {
                            f.to.push(token(&x.name, a));
                        }
                    }
                    f.cc = h.cc.iter().filter_map(|x| x.address.as_ref().map(|a| token(&x.name, a))).collect();
                }
                crate::compose::without_own(&mut f.to, &mut f.cc, &owned, &original);
                f.show_cc = !f.cc.is_empty();
            }
            self.composer.original = original;
            // "Re: " or "Fwd: " once; the sender's own prefixes stay (`compose::prefixed`).
            f.subject = crate::compose::prefixed(mode, &p.title);
            f.given_subject = f.subject.clone();
            // The message as the person reads it: its text, else its formatted body as text,
            // else the start the list shows.
            let text = h.text.clone().filter(|t| !t.trim().is_empty()).or_else(|| self.mail.html_body(&h.id).map(|b| inbox_core::html_to_text(&String::from_utf8_lossy(&b.html)))).filter(|t| !t.trim().is_empty()).unwrap_or_else(|| h.preview.clone());
            // With its year: the mail is read elsewhere and later.
            let when = self.mail.clock().mail_date(h.date);
            // The person who wrote it by name: the header's, else a name seen for that address,
            // else the address.
            let who = Some(h.from.name.trim().trim_matches('"').trim().to_owned())
                .filter(|n| !n.is_empty() && !n.eq_ignore_ascii_case(&from))
                .or_else(|| self.mail.people().iter().find(|(n, a)| a.eq_ignore_ascii_case(&from) && !n.trim().is_empty() && !n.eq_ignore_ascii_case(a)).map(|(n, _)| n.clone()))
                .unwrap_or_else(|| from.clone());
            // A forward takes the message's files along (each can be taken off); pictures its
            // HTML shows in place stay with the HTML.
            if mode == Mode::Forward && known && !engine {
                f.attachments = forwarded_files(p, h);
            }
            f.quote = if mode == Mode::Forward {
                self.forward_block(&p.title, h)
            } else {
                // The person by name, and their address, as careful clients write it.
                let who = if who.eq_ignore_ascii_case(&from) || from.is_empty() { who } else { format!("{who} <{from}>") };
                format!("On {when}, {who} wrote:\n{}", text.lines().map(|l| format!("> {l}")).collect::<Vec<_>>().join("\n"))
            };
        }
        // The From's signature under the words to come (a new message's text, a reply's above
        // its quote): put once, here, so reopening a draft never doubles it.
        let signer = if f.from.is_empty() { own.as_str() } else { f.from.as_str() };
        if let Some(sig) = self.mail.settings().signature(signer) {
            f.signature = sig.block();
            f.body = f.signature.clone();
        }
        if engine {
            let parent = answered.map(|m| m.header.id.clone());
            // What's filled in now is replaced by the engine's lists when it answers.
            self.composer.prefill = Some([f.to.clone(), f.cc.clone(), f.bcc.clone()]);
            return self.composer.outbox.begin(&account, true, mode, thread, parent, f);
        }
        self.composer.prefill = None;
        self.composer.outbox.begin(&account, false, mode, thread, None, f)
    }

    /// The forwarded-message block: From, Date, Subject and To over the message's text, unquoted.
    fn forward_block(&self, title: &str, h: &inbox_api::Header) -> String {
        let token = |n: &str, a: &str| if n.is_empty() || n == a { a.to_owned() } else { format!("{n} <{a}>") };
        let from = h.from.address.clone().unwrap_or_default();
        let text = h.text.clone().filter(|t| !t.trim().is_empty()).or_else(|| self.mail.html_body(&h.id).map(|b| inbox_core::html_to_text(&String::from_utf8_lossy(&b.html)))).filter(|t| !t.trim().is_empty()).unwrap_or_else(|| h.preview.clone());
        let when = self.mail.clock().mail_date(h.date);
        let to = h.to.iter().filter_map(|x| x.address.as_ref().map(|a| token(&x.name, a))).collect::<Vec<_>>().join(", ");
        let to = if to.is_empty() { String::new() } else { format!("\nTo: {to}") };
        format!("{}\nFrom: {}\nDate: {when}\nSubject: {title}{to}\n\n{text}", crate::compose::FORWARD_MARK, token(&h.from.name, &from))
    }

    /// A forward waiting for its message's parts (4W4): once the reader has them, its files
    /// (and the forwarded block, if it hasn't one) are added and said; if they can't be loaded,
    /// the line by Send says so. Whether anything changed.
    fn forward_files(&mut self) -> bool {
        let Some((key, msg)) = self.composer.files_wait.clone() else { return false };
        if !self.composer.draft.as_ref().is_some_and(|d| d.mode == Mode::Forward && d.thread_key().as_ref() == Some(&key)) {
            self.composer.files_wait = None;
            return false;
        }
        let Some(p) = self.mail.reader().page.as_ref().filter(|p| p.key == key) else { return false };
        let Some(m) = msg.as_ref().and_then(|id| p.messages.iter().find(|m| &m.header.id == id)).or(p.messages.last()) else { return false };
        match &m.content {
            inbox_api::ContentState::Loaded => {
                let (files, block) = (forwarded_files(p, &m.header), self.forward_block(&p.title, &m.header));
                let n = self.composer.add_forwarded(files, Some(block));
                // The line that asked to wait for them is done with once they're listed (5N1).
                if self.composer.line.as_ref().is_some_and(|(l, _)| l == FILES_COMING) {
                    self.composer.line = None;
                    self.composer.revision += 1;
                }
                if n > 0 {
                    self.composer.said = Some(if n == 1 { "Added 1 file from the forwarded message".to_owned() } else { format!("Added {n} files from the forwarded message") });
                }
                true
            }
            inbox_api::ContentState::Failed(_) => {
                self.composer.files_wait = None;
                self.composer.line = Some(("The forwarded message's files couldn't be loaded, so none are attached.".to_owned(), true));
                self.composer.revision += 1;
                true
            }
            _ => false,
        }
    }

    /// Saves after a pause, hands the outbox's requests to the engine and shows what came of
    /// them: the engine's draft taking over a begun one, a draft back after Undo, a send that
    /// failed (back as the draft with one line why) or whose result isn't known. Returns whether
    /// anything changed.
    fn compose_tick(&mut self, now: f64) -> bool {
        let mut changed = self.composer.autosave();
        changed |= self.forward_files();
        // An account draft's files still being fetched by the engine: read again until listed.
        if self.composer.poll_files() {
            self.pump_compose();
        }
        // A file attached from this computer moved, changed or came back: its row says so.
        if self.composer.draft.as_ref().is_some_and(|d| !d.fields.attachments.is_empty()) && self.composer.check_files(false) {
            changed = true;
        }
        if self.mail.directory().revision != self.composer_dir {
            self.composer_dir = self.mail.directory().revision;
            let dir = self.mail.directory();
            let own = dir.accounts.iter().filter(|a| a.info.kind != "synthetic" && a.rights.can_send).map(|a| a.info.id.clone()).collect::<Vec<_>>();
            self.composer.outbox.sync_accounts(own.into_iter());
            self.composer.own = crate::compose::own_addresses(self.mail.directory());
            self.composer.own_ids = crate::compose::identities(self.mail.directory());
        }
        // Settings › Images is the engine's list now (`ImageSenders`): the senders the settings
        // file kept go to it once, and leave the file when the engine's list has them.
        if !self.images_asked {
            self.images_asked = true;
            for sender in self.mail.settings().trusted_senders.iter() {
                self.composer.outbox.images(inbox_api::Command::AllowImages { sender: sender.clone(), account: None, added_ms: None });
            }
            self.composer.outbox.images(inbox_api::Command::ImageSenders);
        }
        if let Some(list) = self.composer.outbox.take_images() {
            let senders: Vec<String> = list.iter().map(|s| s.sender.clone()).collect();
            let moved: Vec<String> = self.mail.settings().trusted_senders.iter().filter(|a| senders.contains(&a.to_ascii_lowercase())).cloned().collect();
            for a in moved {
                let fx = self.mail.step(Event::TrustSender(a, false), now);
                self.run(fx, None);
            }
            self.html.set_trusted_senders(senders.clone());
            self.mail.set_image_senders(senders);
            changed = true;
        }
        // A large message going up: the notice says how far, every tenth, with Undo (which stops
        // it).
        let going: Vec<(u64, u64, String)> = self.composer.outbox.outgoing.iter().filter_map(|o| o.progress.filter(|(s, t)| *t > 0 && s < t).map(|(s, t)| (o.id, s * 10 / t, o.draft.fields.subject.clone()))).collect();
        for (out, tenth, subject) in going {
            if self.composer.shown_progress.get(&out) != Some(&tenth) {
                self.composer.shown_progress.insert(out, tenth);
                let o = self.composer.outbox.outgoing.iter().find(|o| o.id == out).and_then(|o| o.progress);
                let words = crate::parts::compose::sending_words(o);
                // News of the send under way: it waits behind another action's Undo.
                let fx = self.mail.compose_late_notice(NoticeKind::Sent, words, (!subject.trim().is_empty()).then_some(subject), UndoRef::Send(out), 30.0, now);
                self.run(fx, None);
            }
        }
        if self.composer.outbox.tick(crate::compose::now_ms()) {
            changed = true;
            self.composer.revision += 1;
        }
        // Messages on their way: each change the engine reports brings its snapshot.
        if let Some(sub) = self.outgoing_sub.as_mut() {
            loop {
                match sub.try_recv() {
                    Ok(c) => self.composer.outbox.changed(c.id),
                    Err(crate::mailer::SubscriptionError::Lagged(_)) => self.composer.outbox.relist(),
                    Err(_) => break,
                }
            }
        }
        // Drafts on the account: each change of where one is saved.
        if let Some(sub) = self.draft_sub.as_mut() {
            loop {
                match sub.try_recv() {
                    Ok(ch) => {
                        changed |= self.composer.outbox.draft_changed(ch);
                    }
                    Err(crate::mailer::SubscriptionError::Lagged(_)) => self.composer.outbox.relist_drafts(),
                    Err(_) => break,
                }
            }
        }
        changed |= self.composer.refresh_server();
        // A sign-in's browser came back: the form says it's finishing, not "finish in your
        // browser" (5W6).
        // The store being repaired in this session: one line while it runs; refused, said.
        if let Some(sub) = self.repair_sub.as_mut() {
            while let Ok(p) = sub.try_recv() {
                let now = match p {
                    inbox_api::RepairProgress::Repairing => crate::mail::RepairNow::Repairing,
                    inbox_api::RepairProgress::Repaired(_) => crate::mail::RepairNow::Done,
                    inbox_api::RepairProgress::Refused { .. } => crate::mail::RepairNow::Refused,
                };
                self.mail.set_repair_now(now);
                changed = true;
            }
        }
        if let Some(sub) = self.sign_in_sub.as_mut() {
            while let Ok(p) = sub.try_recv() {
                let form = &mut self.accounts.form;
                if form.request == Some(p.request) && matches!(form.status, Status::Opening | Status::Browser | Status::Paste) && p.stage == inbox_api::SignInStage::Finishing {
                    form.status = Status::Finishing;
                    self.accounts.revision += 1;
                    changed = true;
                }
            }
        }
        self.pump_compose();
        if self.composer.apply_names() {
            changed = true;
        }
        for h in self.composer.outbox.take_happened() {
            changed = true;
            self.composer.revision += 1;
            self.happened(h, now);
        }
        if changed {
            self.sync_drafts();
        }
        changed
    }

    /// Sends the outbox's requests to the engine; one the engine can't take is answered as a
    /// fault, so nothing waits on it.
    fn pump_compose(&mut self) {
        let mut asks = self.composer.outbox.take_queue().into_iter();
        // The service can be away a while: what doesn't fit in its queue waits here.
        while !self.composer.outbox.comes_back || self.pending.len() < inbox_api::MAX_REQUESTS {
            let Some((cmd, ask)) = asks.next() else { break };
            if self.submit(cmd, Pending::Compose(ask.clone())).is_none() {
                self.composer.outbox.answer(ask, Err(inbox_api::Fault::Closed), crate::compose::now_ms());
            }
        }
        self.composer.outbox.put_back(asks.collect());
    }

    /// The app is on another Mac's server: the mail on screen stays until it's been read again there,
    /// and what's being written goes along.
    pub(crate) fn moved(&mut self, to: String, now: f64) {
        let from = self.server_now.replace(to.clone());
        let Some(from) = from.filter(|f| *f != to) else { return self.mail.refresh_all() };
        self.moved_at = Some(Instant::now());
        if self.metrics.report {
            eprintln!("inbox: moved to {to} at {} ms", inbox_core::time::now_ms());
        }
        let mac = self.mac_name(&from);
        self.open_request = None;
        self.native.forget_foreground();
        let fx = self.mail.moved(Some(&from), &mac, &to, now);
        self.mail.say_scopes_again();
        self.composer.outbox.changed_server(Some(&from), &mac, &to);
        // Where a draft is saved now: on the Mac read through, when it isn't this one.
        #[cfg(not(target_arch = "wasm32"))]
        {
            let own = self.engine.as_ref().and_then(|e| e.links()).and_then(|l| l.own());
            self.composer.saved_on = own.is_some_and(|own| own != to).then(|| self.mac_name(&to));
        }
        if self.composer.draft.is_some() {
            self.composer.save_now();
        }
        self.sync_drafts();
        self.run(fx, None);
        self.accounts.revision += 1;
    }

    /// For a capture: the app moves to another Mac's server (the same engine's, read again).
    pub(crate) fn sample_move(&mut self) {
        self.server_now = Some("s_b81c22d49e0f7751".to_owned());
        self.macs = Some((inbox_api::mesh::MeshView { servers: vec![inbox_api::mesh::ServerView { id: "s_b81c22d49e0f7751".to_owned(), name: "Mac Studio".to_owned(), kind: inbox_api::mesh::ServerKind::Desktop, key: String::new(), version: String::new(), protocol: 1, state: inbox_api::mesh::ServerState::Unreachable, seen_ms: None, addresses: Vec::new() }], ..Default::default() }, 0));
        self.moved("s_4f2a9c1e0b7d6a33".to_owned(), 0.0);
        self.pump();
        self.settle(Duration::from_secs(5));
    }

    fn mac_name(&self, id: &str) -> String {
        let named = |v: &inbox_api::mesh::MeshView| v.servers.iter().find(|s| s.id == id).map(|s| s.name.clone());
        self.macs.as_ref().and_then(|(v, _)| named(v)).or_else(|| self.servers.view.as_ref().and_then(named)).unwrap_or_else(|| crate::words::OTHER_MAC.to_owned())
    }

    /// What only one server could answer, and that went with it: asked again where it's the same one
    /// that came back, else said as it is.
    fn settle_parted(&mut self, now: f64) -> bool {
        let Some(engine) = self.engine.as_ref().filter(|e| e.link() == Some(inbox_client::Link::Open)) else { return false };
        let here = engine.server();
        let parted = std::mem::take(&mut self.parted);
        let any = !parted.is_empty();
        for (at, p) in parted {
            let mac = at.as_deref().map(|a| self.mac_name(a)).unwrap_or_else(|| crate::words::OTHER_MAC.to_owned());
            match p {
                Parted::Mail(req) if at == here => self.mail.unsent(*req),
                Parted::Mail(req) => {
                    let undo = matches!(*req, Req::Undo { .. });
                    let fx = self.mail.answer(*req, Err(Fault::Closed), now);
                    self.run(fx, None);
                    if undo {
                        let fx = self.mail.compose_late_notice(NoticeKind::Failed, crate::words::undo_elsewhere(&mac), None, UndoRef::None, crate::mail::NOTICE_SECS, now);
                        self.run(fx, None);
                    }
                }
                Parted::Compose(ask) if at == here => self.composer.outbox.answer(ask, Err(Fault::Closed), crate::compose::now_ms()),
                Parted::Compose(ask) => self.composer.outbox.parted(ask, at.as_deref(), &mac, crate::compose::now_ms()),
            }
            self.composer.revision += 1;
        }
        if any {
            self.sync_drafts();
        }
        any
    }

    /// What the app's own link says of the Macs, between frames: the account rows' words, and where
    /// the app should be.
    fn macs_tick(&mut self, tx: Option<&mut Tx>, now: f64) -> bool {
        let Some(engine) = self.engine.as_ref().filter(|e| e.remote()) else { return false };
        if self.server_now.is_none() && engine.link() == Some(inbox_client::Link::Open) {
            self.server_now = engine.server();
        }
        let mut changed = false;
        if let Some(v) = engine.mesh()
            && self.macs.as_ref().is_none_or(|(old, _)| *old != v)
        {
            self.macs = Some((v, inbox_core::time::now_ms()));
            self.macs_said = None;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let (Some(links), Some((v, at))) = (engine.links(), &self.macs) {
            // How many accounts this server's mail has, once its directory is the one on screen.
            if let Some(on) = self.server_now.as_deref()
                && engine.link() == Some(inbox_client::Link::Open)
                && self.mail.directory().ready
                && self.moved_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
            {
                let n = self.mail.directory().accounts.iter().filter(|a| a.info.kind != "synthetic").count();
                if links.counted_as(on) != Some(n) {
                    links.counted(on, n);
                    self.macs_said = None;
                }
            }
            if self.macs_said.is_none_or(|t| t.elapsed() >= Duration::from_secs(10)) {
                self.macs_said = Some(Instant::now());
                let own = links.own().unwrap_or_else(|| v.this.clone());
                self.servers.declined.extend(links.declined());
                self.servers.device = links.device();
                let through = crate::servers::through(v, &own, *at, inbox_core::time::now_ms());
                let name = |id: &str| v.servers.iter().find(|s| s.id == id).map(|s| s.name.clone());
                let leads = v.accounts.iter().filter_map(|a| Some((a.id.clone(), name(a.lead.as_deref().filter(|l| *l != v.this)?)?))).collect();
                self.mail.catching_up = (leads, (v.this != own).then(|| name(&v.this)).flatten());
                // Where a message relayed from here goes: the Mac that fetches its account.
                self.composer.outbox.relays = v.accounts.iter().filter_map(|a| Some((a.id.clone(), name(a.lead.as_deref().filter(|l| *l != own)?)?))).collect();
                let too = crate::servers::sign_in_too(v, &own, &self.servers.declined);
                if through != self.accounts.through || too != self.accounts.sign_in_too {
                    (self.accounts.through, self.accounts.sign_in_too) = (through, too);
                    changed = true;
                }
            }
            changed |= self.toward_tick(now);
        }
        #[cfg(target_arch = "wasm32")]
        let _ = now;
        if self.macs.as_ref().is_some_and(|(v, _)| v.servers.len() > 1)
            && let Some(tx) = tx
        {
            tx.wake_after(Duration::from_secs(2));
        }
        changed
    }

    /// Moving by choice: the new link is made ready while the old one goes on, and taken at a quiet
    /// moment.
    #[cfg(not(target_arch = "wasm32"))]
    fn toward_tick(&mut self, now: f64) -> bool {
        let Some(here) = self.server_now.clone() else { return false };
        let open = self.engine.as_ref().and_then(Mailer::link) == Some(inbox_client::Link::Open);
        if let Some(t) = &mut self.toward {
            while let Some(e) = t.way.try_event() {
                match e {
                    EngineEvent::Ready => t.ready = true,
                    EngineEvent::StartupFailed(_) | EngineEvent::Stopped => t.over = true,
                    _ => {}
                }
            }
            let there = t.way.server();
            if t.over || (t.ready && there.as_deref() != Some(t.to.as_str())) || (!t.ready && t.since.elapsed() >= TOWARD_LIMIT) {
                t.way.shutdown();
                t.over = true;
                // Another try after a while.
                if t.since.elapsed() >= TOWARD_AGAIN {
                    self.toward = None;
                }
                return false;
            }
            if !t.ready || t.way.link() != Some(inbox_client::Link::Open) {
                return false;
            }
            // Still where it should be.
            let wanted = self.engine.as_ref().and_then(Mailer::links).and_then(|l| l.better(&here));
            if wanted.as_deref() != self.toward.as_ref().map(|t| t.to.as_str()) {
                if let Some(t) = self.toward.take() {
                    t.way.shutdown();
                }
                return false;
            }
            if self.composer.draft.is_some() && self.composer.save_if_dirty() {
                self.pump_compose();
            }
            if !open || !self.still() {
                return false;
            }
            let Some(t) = self.toward.take() else { return false };
            self.take_way(t.way, now);
            return true;
        }
        if open
            && let Some(to) = self.engine.as_ref().and_then(Mailer::links).and_then(|l| l.better(&here))
            && let Some(way) = self.engine.as_ref().and_then(|e| e.toward(to.clone()))
        {
            self.toward = Some(Toward { way, to, ready: false, over: false, since: Instant::now() });
        }
        false
    }

    /// Nothing asked and unanswered, nothing to undo on screen, nothing being handed over or signed
    /// in to.
    #[cfg(not(target_arch = "wasm32"))]
    fn still(&self) -> bool {
        let undo = matches!(self.mail.notice(), Notice::Shown { undo, .. } if !matches!(undo, UndoRef::None | UndoRef::GoOn(_)));
        self.pending.is_empty() && self.parted.is_empty() && self.mail.idle() && !self.mail.actions_on_the_way() && !undo && self.composer.outbox.quiet() && !self.accounts.form.busy()
    }

    /// The app is on `way` from here; the old one is let go.
    #[cfg(not(target_arch = "wasm32"))]
    fn take_way(&mut self, way: Mailer, now: f64) {
        let Some(to) = way.server() else { return };
        self.outgoing_sub = Some(way.subscribe_outgoing());
        self.repairs = Some(way.subscribe_repair());
        self.repair_sub = Some(way.subscribe_repair());
        self.sign_in_sub = Some(way.subscribe_sign_in());
        self.draft_sub = Some(way.subscribe_drafts());
        self.transfers = Some(way.subscribe_transfers());
        if let Some(old) = self.engine.replace(way) {
            old.shutdown();
        }
        self.asked_of.clear();
        self.moved(to, now);
    }

    /// A file another Mac has for this client: its bytes, then the answer as if it were here.
    #[cfg(not(target_arch = "wasm32"))]
    fn fetch_file(&mut self, req: Req, result: Result<Answer, Fault>) {
        let (Some(links), Some(server)) = (self.engine.as_ref().and_then(Mailer::links).cloned(), self.engine.as_ref().and_then(Mailer::server)) else { return };
        let (Ok(Answer::Attachment(mut f)), Req::Attachment(a)) = (result, &req) else { return };
        let save = match &a.want {
            crate::mail::files::Want::Save(to) => Some(to.clone()),
            _ => None,
        };
        let (done, wake) = (self.carried.0.clone(), self.wake_up());
        let spawned = std::thread::Builder::new().name("inbox-file".into()).spawn(move || {
            let result = crate::mail::files::fetched_to().map_err(|_| Fault::Storage).and_then(|to| {
                links.fetch(&server, &f.path.to_string_lossy(), &to)?;
                if let Some(save) = save {
                    std::fs::copy(&to, &save).map_err(|_| Fault::Storage)?;
                    crate::mail::files::quarantine(&save);
                    f.saved_to = Some(save);
                }
                f.path = to;
                Ok(Answer::Attachment(f))
            });
            let _gone = done.send(Carried::Here(Box::new((req, result))));
            wake();
        });
        if let Err(e) = spawned {
            eprintln!("inbox: file not fetched: {e}");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn read_file(&mut self, draft: String, path: std::path::PathBuf, name: String, mime: Option<String>, p: Pending) {
        let (done, wake) = (self.carried.0.clone(), self.wake_up());
        let spawned = std::thread::Builder::new().name("inbox-file".into()).spawn(move || {
            // Over what a request may carry, it isn't read.
            let bytes = std::fs::metadata(&path).ok().filter(|m| m.len() <= MAX_CARRIED).and_then(|_| std::fs::read(&path).ok());
            let _gone = done.send(Carried::There(Box::new((bytes.map(|bytes| Command::AttachBytes { draft, name, mime: mime.unwrap_or_default(), bytes, id: None }), p))));
            wake();
        });
        if let Err(e) = spawned {
            eprintln!("inbox: file not read: {e}");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn carried_tick(&mut self, now: f64, mut tx: Option<&mut Tx>) -> bool {
        let mut any = false;
        while let Ok(c) = self.carried.1.try_recv() {
            any = true;
            match c {
                Carried::Here(here) => {
                    let (req, result) = *here;
                    let fx = self.mail.answer(req, result, now);
                    self.run(fx, tx.as_deref_mut());
                }
                Carried::There(there) => {
                    let (cmd, Pending::Compose(ask)) = *there else { continue };
                    let went = cmd.is_some_and(|c| self.submit_now(c, Pending::Compose(ask.clone())).is_some());
                    if !went {
                        self.composer.outbox.answer(ask, Err(Fault::Full), crate::compose::now_ms());
                        self.composer.revision += 1;
                    }
                }
            }
        }
        any
    }

    /// Asked again when the service comes back, having gone with it unanswered: reads, and
    /// changes that end the same made twice. Not what would take more the second time (a whole
    /// mailbox's change), nor what is sent.
    fn again(req: &Req) -> bool {
        !matches!(req, Req::ActAll { keys: None, .. } | Req::Unsubscribe { .. } | Req::RespondInvitation { .. } | Req::CloseReader | Req::CancelAttachment(_) | Req::FindIn { .. })
    }

    /// Why the mail's service can't be had, when it can't be started at all.
    fn service_gone(&self) -> Option<String> {
        self.engine.as_ref().filter(|e| e.remote()).and_then(|_| self.service_failure.get())
    }

    /// The service couldn't be started and nothing holds the profile: the engine opens it in this
    /// process for the rest of the run, so the mail is here all the same. Settings › Remote access
    /// says why.
    fn take_over(&mut self, why: String) {
        eprintln!("inbox: the service couldn't be started ({why}): the mail is opened in this process");
        let wake = self.wake_up();
        match Mailer::here(&self.profile, self.headless, move || wake()) {
            Ok(m) => {
                self.outgoing_sub = Some(m.subscribe_outgoing());
                self.repairs = Some(m.subscribe_repair());
                self.repair_sub = Some(m.subscribe_repair());
                self.sign_in_sub = Some(m.subscribe_sign_in());
                self.draft_sub = Some(m.subscribe_drafts());
                self.transfers = Some(m.subscribe_transfers());
                self.engine = Some(m);
                self.remote.failed(why);
                self.native.forget_foreground();
                self.mail.say_scopes_again();
                self.open_request = None;
                self.composer.outbox.comes_back = false;
                self.composer.outbox.relist();
                self.composer.outbox.relist_drafts();
            }
            Err(f) => {
                self.engine = None;
                self.fault = Some(f);
            }
        }
        self.link_away = None;
        self.link_last = inbox_client::Link::Open;
        self.accounts.revision += 1;
    }

    /// How the connection to the service stands, between frames: what the engine is told by the
    /// window is said again to one that came back, and the line that says it's away comes after
    /// 3 s.
    fn link_tick(&mut self, tx: &mut Tx) -> bool {
        use inbox_client::Link;
        let Some(link) = self.engine.as_ref().and_then(Mailer::link) else { return false };
        if link == Link::Open {
            if self.link_away.take().is_some() && self.link_opened {
                self.open_request = None;
                self.native.forget_foreground();
                self.mail.say_scopes_again();
                self.composer.outbox.relist();
                self.composer.outbox.relist_drafts();
            }
            self.link_opened = true;
        } else {
            let since = *self.link_away.get_or_insert_with(Instant::now);
            // It was there and can't be started again: waited for no longer (its client ends, and
            // the app takes over).
            if self.link_opened && since.elapsed() >= LINK_GIVE_UP && self.service_failure.get().is_some() {
                if let Some(e) = &self.engine {
                    e.shutdown();
                }
                return false;
            }
            if self.link_opened && since.elapsed() < LINK_GIVE_UP {
                tx.wake_after(LINK_GIVE_UP.saturating_sub(since.elapsed()) + Duration::from_millis(20));
            }
            let left = LINK_QUIET.saturating_sub(since.elapsed());
            if !left.is_zero() {
                tx.wake_after(left + Duration::from_millis(20));
            }
        }
        if link != self.link_last && self.metrics.report {
            eprintln!("inbox: link {link:?}");
        }
        self.link_last = link;
        let line = self.link_line();
        std::mem::replace(&mut self.link_said, line) != line
    }

    /// What the window says of a service that has been away more than 3 s.
    pub(crate) fn link_line(&self) -> Option<&'static str> {
        use inbox_client::Link;
        #[cfg(target_arch = "wasm32")]
        if self.updated.as_ref().is_some_and(|u| u.stuck) {
            return Some(crate::words::UPDATED);
        }
        let away = self.link_away.is_some_and(|t| t.elapsed() >= LINK_QUIET);
        match self.link_last {
            Link::Unauthorized => Some(crate::words::SERVICE_REFUSED),
            Link::Lost if away => Some(crate::words::RECONNECTING),
            Link::Connecting if away => Some(crate::words::CONNECTING),
            _ => None,
        }
    }

    fn account_name(&self, id: &str) -> String {
        self.mail.directory().account(id).map_or_else(|| id.to_owned(), |a| a.info.name.clone())
    }

    /// Another account a message of `gone`'s can go on from: one that can send, else any of the
    /// person's own. Its id and name.
    fn other_account(&self, gone: &str) -> Option<(String, String)> {
        let own = || self.mail.directory().accounts.iter().filter(|a| a.info.id != gone && a.info.kind != "synthetic" && a.sync != inbox_api::SyncState::Removed);
        own().find(|a| a.rights.can_send).or_else(|| own().next()).map(|a| (a.info.id.clone(), a.info.name.clone()))
    }

    /// An account went (removed here, or by another program): what's being written from it goes on
    /// as a new message of another account's, which is said and asked about before it's sent; its
    /// other drafts went with it, as removing said; nothing of its mail stays open.
    fn account_left(&mut self, account: &str, now: f64) {
        let name = self.account_name(account);
        let writing = self.composer.draft.as_ref().is_some_and(|d| d.account == account);
        let taken = if writing { self.composer.take_ended() } else { None }.filter(|d| !d.is_empty());
        let other = self.other_account(account);
        let mut unsent = std::mem::take(&mut self.unsent);
        unsent.extend(self.composer.outbox.take_unsent(account).0);
        unsent.retain(|d| d.account == account);
        self.composer.outbox.account_left(account);
        // What it hadn't sent is kept as the other's drafts, sent by no one.
        let kept = other.as_ref().map_or(0, |(to, _)| {
            let n = unsent.len();
            for d in unsent {
                self.composer.outbox.taken_on(d, to);
            }
            n
        });
        let fx = self.mail.account_left(account);
        self.run(fx, None);
        if writing {
            self.mail.compose_closed();
        }
        if let (Some(d), Some((to, from))) = (taken, other) {
            let d = self.composer.outbox.taken_on(d, &to);
            self.composer.load(d);
            let line = crate::words::fill("{account} was removed. This will go from {from}.", &[("account", &name), ("from", &from)]);
            self.composer.line = Some((line.clone(), false));
            self.composer.asked_from = Some(line);
            self.show_composer(None);
            self.composer.focus(ComposeField::Body);
        }
        self.sync_drafts();
        let fx = self.mail.compose_notice(NoticeKind::Deleted, crate::words::fill(if kept > 0 { "Removed {account}. What it hadn't sent is in Drafts." } else { "Removed {account}" }, &[("account", &name)]), None, UndoRef::None, crate::mail::NOTICE_SECS, now);
        self.run(fx, None);
        self.accounts.revision += 1;
    }

    fn happened(&mut self, h: crate::compose::Happened, now: f64) {
        use crate::compose::Happened;
        let notice = |s: &mut App, kind, text: &str, undo, secs| {
            let fx = s.mail.compose_notice(kind, text.to_owned(), None, undo, secs, now);
            s.run(fx, None);
        };
        // What came back from the outbox later (a send refused or unclear, a note): it waits
        // behind another action's Undo (docs/style.md, "Notices").
        let late_notice = |s: &mut App, kind, text: &str, undo, secs| {
            let fx = s.mail.compose_late_notice(kind, text.to_owned(), None, undo, secs, now);
            s.run(fx, None);
        };
        match h {
            Happened::Began { local, draft } => {
                let own = crate::compose::own_addresses_of(self.mail.directory(), &draft.account);
                let original = std::mem::take(&mut self.composer.original);
                self.composer.adopt(&local, &draft, &own, &original);
                crate::write::renamed(&mut self.composer, &local, &draft.id);
                // A forward's or a continued draft's files, as the engine has them (5N1): listed
                // now, "Getting it…" while fetched.
                if draft.engine && !draft.fields.attachments.is_empty() {
                    self.composer.apply_files(&draft.id, None, draft.fields.attachments.clone());
                }
                // The engine named the From: its signature, if the person hasn't touched it.
                self.match_signature();
                // A reply the rule left with no one to send to (round 18): the keys go to To, where
                // the person picks who; nothing is said in red.
                let c = &mut self.composer;
                if matches!(draft.mode, Mode::Reply | Mode::ReplyAll) && c.draft.as_ref().is_some_and(|d| d.id == draft.id) && c.tokens(ComposeField::To).is_empty() && c.edit(ComposeField::Body).focused && { let b = c.edit(ComposeField::Body); b.text.trim().is_empty() || b.is_pristine() } {
                    c.edit(ComposeField::Body).focused = false;
                    c.edit(ComposeField::To).focused = true;
                    c.revision += 1;
                }
            }
            Happened::NotBegun { local, why } => {
                if self.composer.draft.as_ref().is_some_and(|d| d.id == local) {
                    self.composer.draft = None;
                    self.mail.compose_closed();
                }
                notice(self, NoticeKind::Failed, &why, UndoRef::None, crate::mail::NOTICE_SECS);
            }
            Happened::Back(_) if std::mem::take(&mut self.quiet_back) => self.sync_drafts(),
            Happened::Back(d) => {
                if self.composer.draft.is_some() {
                    self.composer.close();
                }
                let (thread, mode) = (d.thread_key(), d.mode);
                self.composer.load(d);
                self.show_composer(thread);
                self.focus_compose(mode);
                self.undo_settled(true, now);
            }
            Happened::Failed(d, why) => {
                // A refused From with no other From to choose (round 18).
                let why = if why == crate::words::SENDER_REFUSED && crate::compose::senders(self.mail.directory(), &d, None).len() <= 1 { crate::words::SENDER_REFUSED_ONE.to_owned() } else { why };
                // It's in Drafts ("Not sent", with why): the person is somewhere else by now, so
                // neither the window nor the keys go to it.
                let subject = crate::compose::named(&d);
                self.mail.send_failed(d.id.clone(), why.clone());
                self.sync_drafts();
                self.composer.revision += 1;
                let text = subject.map_or_else(|| why.clone(), |s| format!("“{s}”: {why}"));
                let fx = self.mail.compose_late_notice(NoticeKind::Failed, text, None, UndoRef::None, crate::mail::NOTICE_SECS * 2.0, now);
                self.run(fx, None);
            }
            Happened::Unclear(_) => late_notice(self, NoticeKind::Failed, "Not sure it was sent", UndoRef::None, crate::mail::NOTICE_SECS),
            Happened::TooLate(_) => notice(self, NoticeKind::Failed, "Too late to undo: it's on its way", UndoRef::None, crate::mail::NOTICE_SECS),
            Happened::HeldAgain(out, secs) | Happened::Resumed(out, secs) => notice(self, NoticeKind::Sent, &crate::words::sends_in(secs.ceil() as u64), UndoRef::Send(out), secs),
            Happened::Answered(out, words, secs) => notice(self, NoticeKind::Sent, words, UndoRef::Send(out), secs),
            Happened::TakenBack(eid) => {
                self.mail.invite_taken_back(eid);
                self.undo_settled(true, now);
            }
            Happened::Note(line) => late_notice(self, NoticeKind::Failed, &line, UndoRef::None, crate::mail::NOTICE_SECS),
            Happened::Gone(subject) => self.composer.said = Some(if subject.trim().is_empty() { "Sent".to_owned() } else { format!("Sent: {subject}") }),
            Happened::NeedsSignIn { account, subject } => {
                let words = crate::words::fill("Couldn't send: sign in to {account} again. It's in Sent, under On its way.", &[("account", &self.account_name(&account))]);
                let fx = self.mail.compose_late_notice(NoticeKind::Failed, words, (!subject.trim().is_empty()).then_some(subject), UndoRef::None, crate::mail::NOTICE_SECS * 2.0, now);
                self.run(fx, None);
            }
            Happened::Waiting(subject) => self.composer.said = Some(if subject.trim().is_empty() { "Waiting to send".to_owned() } else { format!("Waiting to send: {subject}") }),
            Happened::Files { id, token, list } => self.composer.apply_files(&id, token, list),
            Happened::FileRefused { id, token, fault } => {
                if let Some(words) = self.composer.file_refused(&id, token, &fault) {
                    self.composer.said = Some(words);
                }
            }
            Happened::Line(line) => {
                self.composer.line = Some((line, false));
                self.composer.revision += 1;
            }
            Happened::Server(id, server) => {
                use inbox_api::DraftServer as Ds;
                let open = self.composer.draft.as_ref().is_some_and(|d| d.id == id);
                self.composer.refresh_server();
                match server {
                    // Over the account's 4 MB: said once for this draft, where it's being written.
                    // Never over a line that's already there (a refused send's words come first).
                    Ds::Off { why } if why == "tooLarge" && open && self.composer.line.is_none() && self.composer.told_large.insert(id.clone()) => {
                        self.composer.line = Some((crate::words::DRAFT_TOO_LARGE.to_owned(), false));
                        self.composer.revision += 1;
                    }
                    // Sent elsewhere (round 15): the engine ended the draft. Open here, the
                    // composer closes on its conversation; open or not, words written only here
                    // are kept as a new draft, and the notice says so.
                    Ds::SentElsewhere => {
                        let d = if open { self.composer.take_ended() } else { self.composer.outbox.draft(&id).cloned() };
                        if let Some(d) = d {
                            let thread = d.thread.clone();
                            let kept = self.composer.outbox.ended_elsewhere(d).is_some();
                            self.happened(crate::compose::Happened::SentElsewhere { thread, entry: None, kept }, now);
                        }
                    }
                    // Changed elsewhere: the account's other version fetched now, for the choice.
                    Ds::Conflict { .. } => {
                        if let Some(account) = self.composer.draft.as_ref().filter(|d| d.id == id).map(|d| d.account.clone()) {
                            self.composer.outbox.check_account(&account);
                        }
                    }
                    _ => {}
                }
            }
            Happened::OpenOther { account, entry, conversation } => {
                // This one set aside as it is (it stays in Drafts, changed elsewhere), the other
                // opened in its place.
                self.compose(ComposeAct::Close, None);
                self.run(vec![crate::mail::Effect::ContinueDraft { account, entry, conversation, local: false }], None);
            }
            Happened::SentElsewhere { thread, entry: _, kept } => {
                let words = if kept { crate::words::SENT_ELSEWHERE_KEPT } else { crate::words::SENT_ELSEWHERE };
                // A reply closes onto its conversation, where the sent message is; a new message
                // leaves the person where they are (it's in Sent).
                if let Some((account, conversation)) = thread {
                    let fx = self.mail.step(Event::OpenConversation { account, conversation }, 0.0);
                    self.run(fx, None);
                }
                let fx = self.mail.compose_late_notice(NoticeKind::Sent, words.to_owned(), None, UndoRef::None, crate::mail::NOTICE_SECS, now);
                self.run(fx, None);
                self.sync_drafts();
            }
            Happened::KeptOther(_) => {
                self.composer.line = Some((crate::words::DRAFT_KEPT_OTHER.to_owned(), false));
                self.composer.revision += 1;
            }
        }
    }

    /// The list's Draft marks and the command menu's drafts and unclear sends, from the outbox.
    /// The draft just opened is one a send came back from: why, under it.
    fn say_why_not_sent(&mut self) {
        let Some(id) = self.composer.draft.as_ref().map(|d| d.id.clone()) else { return };
        if let Some(why) = self.mail.draft_failure(&id) {
            self.composer.line = Some((format!("Couldn't send. {why}"), true));
        }
    }

    fn sync_drafts(&mut self) {
        let threads = self.composer.outbox.threads();
        let new = self.composer.outbox.new_drafts().map(|d| (d.id.clone(), d.label())).collect();
        self.mail.set_drafts(threads, new, self.composer.outbox.unclear());
        // Messages on their way, for the rows, Sent and Drafts.
        let sending = self
            .composer
            .outbox
            .outgoing
            .iter()
            .filter_map(|o| {
                let state = match o.state {
                    crate::compose::SendState::Held { .. } => crate::mail::SendingState::Holding,
                    crate::compose::SendState::Relayed { .. } => crate::mail::SendingState::Holding,
                    crate::compose::SendState::Waiting => crate::mail::SendingState::Waiting,
                    crate::compose::SendState::Unclear => crate::mail::SendingState::Unsure,
                    crate::compose::SendState::NotFound => crate::mail::SendingState::NotFound,
                    crate::compose::SendState::Scheduled { .. } => crate::mail::SendingState::Scheduled,
                    crate::compose::SendState::Maybe => crate::mail::SendingState::MaybeSent,
                    _ => return None,
                };
                let to = o.draft.fields.to.iter().map(|t| crate::compose::address_of(t).to_owned()).collect::<Vec<_>>().join(", ");
                let waiting = match state {
                    crate::mail::SendingState::Waiting if let Some(a) = &o.away => Some(crate::words::waiting_from(&a.mac)),
                    crate::mail::SendingState::Waiting if o.draft.engine => Some(o.why.as_ref().map_or_else(|| "Waiting to send".to_owned(), |(r, n)| crate::words::waiting(r, *n, self.mail.clock()))),
                    crate::mail::SendingState::Holding if let crate::compose::SendState::Relayed { mac } = &o.state => Some(crate::words::sending_from(mac)),
                    // A large message going up: how far.
                    crate::mail::SendingState::Holding if o.progress.is_some() => Some(crate::parts::compose::sending_words(o.progress)),
                    // In its hold: the seconds it has left, as its notice counts them (N1).
                    crate::mail::SendingState::Holding => crate::parts::compose::hold_words(&self.mail, o, crate::compose::now_ms()),
                    crate::mail::SendingState::Scheduled => match o.state {
                        crate::compose::SendState::Scheduled { at_ms } => Some(o.away.as_ref().map_or_else(|| crate::words::scheduled_line(&self.mail.clock().when(at_ms)), |a| crate::words::scheduled_from(&a.mac, &self.mail.clock().when(at_ms)))),
                        _ => None,
                    },
                    _ => None,
                };
                let at_ms = match o.state {
                    crate::compose::SendState::Scheduled { at_ms } => Some(at_ms),
                    _ => None,
                };
                Some(crate::mail::Sending { id: o.id, thread: o.draft.thread_key(), to, subject: o.draft.fields.subject.clone(), state, waiting, at_ms })
            })
            .collect();
        self.mail.set_sending(sending);
        self.mail.set_sent_files(self.composer.outbox.sent_files().to_vec());
        // The Scheduled place goes once it's empty; a message open there that left closes.
        // Without a frame here, the list takes the keys at the next one (focus_next), not dropped.
        let (focus, fx): (Vec<_>, Vec<_>) = self.mail.settle_scheduled().into_iter().partition(|e| *e == crate::mail::Effect::Focus(crate::mail::FocusTarget::List));
        if !focus.is_empty() {
            self.focus_next = Some(crate::parts::list::KEY.to_owned());
        }
        self.run(fx, None);
    }

    /// "Allow changes" on a read-only Google account: the sign-in sheet, asking Google for
    /// permission to change mail. The change the person tried isn't replayed; they try again.
    /// A label change for the engine (round 5): create, rename, delete, what a delete would do,
    /// and Undo.
    fn label(&mut self, act: crate::mail::LabelAct, tx: Option<&mut Tx>) {
        use crate::mail::LabelAct as L;
        let c = match act.clone() {
            L::Create { account, name } => Command::CreateLabel { account, name },
            L::Rename { account, label, name, .. } => Command::RenameLabel { account, label, name },
            L::Delete { account, label, .. } => Command::DeleteLabel { account, label },
            L::Impact { account, label } => Command::LabelImpact { account, label },
            L::Undo { undo, .. } => Command::UndoLabel(undo),
        };
        if self.submit(c, Pending::Label(act)).is_none() {
            let now = self.mail.last_now();
            let fx = self.mail.step(Event::LabelFailed(crate::words::LABEL_FAILED.into()), now);
            self.run(fx, tx);
        }
    }

    /// The engine's answer to a label change: the notice (with Undo), or why it didn't happen.
    fn label_answer(&mut self, act: crate::mail::LabelAct, result: Result<Answer, Fault>) {
        use crate::mail::LabelAct as L;
        let now = self.mail.last_now();
        let event = match (act, result) {
            (L::Impact { label, .. }, Ok(Answer::LabelImpact { conversations, messages, only_here })) => Event::LabelImpactIs { label, impact: (conversations, messages, only_here) },
            // No count: the question still stands, without it.
            (L::Impact { .. }, _) => return,
            // An undo's notice has no Undo of its own.
            (L::Undo { said, .. }, Ok(Answer::Label { .. })) => Event::LabelDone { text: said, undo: None, undone: String::new(), made: None },
            (act, Ok(Answer::Label { undo, label })) => {
                let made = match &act {
                    L::Create { account, .. } => Some((account.clone(), label)),
                    _ => None,
                };
                Event::LabelDone { text: crate::words::label_done(&act), undo: Some(undo), undone: crate::words::label_undone(&act), made }
            }
            (act, Err(f)) => Event::LabelFailed(crate::words::label_failed(&act, &f)),
            (_, Ok(_)) => return,
        };
        let fx = self.mail.step(event, now);
        self.run(fx, None);
    }

    /// Tells the engine the repair was said (or had nothing to say), once per page.
    fn dismiss_repair(&mut self) {
        if self.repair_dismissed == Some(self.mail.directory().revision) {
            return;
        }
        if self.submit(Command::DismissRepair, Pending::Repair).is_some() {
            self.repair_dismissed = Some(self.mail.directory().revision);
        }
    }

    /// A repair with nothing to say is dismissed at once; mail downloading again once it is
    /// all here (every account's older mail complete and none syncing).
    fn repair_tick(&mut self) {
        use crate::mail::dir::RepairSay;
        let dir = self.mail.directory();
        let done = match &dir.repair {
            RepairSay::Quiet => true,
            // Every account that can download by itself is done. One that needs the person (signed
            // out, a certificate) doesn't hold the line up, or it would come back every launch;
            // one offline or paused for the network does (the line hides while paused).
            RepairSay::Downloading => {
                dir.ready
                    && dir.accounts.iter().filter(|a| a.info.kind != "synthetic" && a.sync != inbox_api::SyncState::SignInNeeded && a.sync != inbox_api::SyncState::Removed && !a.trouble.as_ref().is_some_and(crate::words::trouble_acts)).all(|a| a.backfill == inbox_api::BackfillState::Complete && a.sync == inbox_api::SyncState::Idle)
            }
            _ => false,
        };
        if done {
            self.dismiss_repair();
        }
    }

    /// The folders the writes step offers as an account's Trash or Archive: the person's own
    /// (never the inbox, Sent, Drafts or Spam, also when the server names them only by name),
    /// those named for the role first ("Trash", "Deleted Items"; "Archive").
    fn writes_folders(&self, account: &str, need: &str) -> Vec<(String, String, String)> {
        let last = |name: &str| name.rsplit(['/', '.']).next().unwrap_or(name).to_lowercase();
        const TRASH: &[&str] = &["trash", "deleted", "deleted items", "deleted messages", "bin"];
        const ARCHIVE: &[&str] = &["archive", "archives", "all mail"];
        const OTHER: &[&str] = &["drafts", "draft", "junk", "junk e-mail", "junk email", "spam", "bulk mail", "sent", "sent items", "sent mail", "sent messages", "outbox", "templates"];
        let fits = |n: &str| if need == "trash" { TRASH.contains(&n) } else { ARCHIVE.contains(&n) };
        let mut out: Vec<(bool, String, String)> = self
            .mail
            .directory()
            .boxes
            .iter()
            .filter(|b| b.account == account && crate::mail::dir::Role::of(&b.role) == crate::mail::dir::Role::Other)
            .filter(|b| {
                let n = last(&b.name);
                !OTHER.contains(&n.as_str()) && (fits(&n) || !(TRASH.contains(&n.as_str()) || ARCHIVE.contains(&n.as_str())))
            })
            .map(|b| (!fits(&last(&b.name)), b.id.clone(), b.name.clone()))
            .collect();
        out.sort_by_key(|f| f.0);
        out.into_iter().map(|(_, id, name)| (account.to_owned(), id, name)).collect()
    }

    /// Changes allowed: once the directory brings the account's new rights, the step asks for the
    /// Trash or Archive the engine still lacks (Trash first), or ends: "can change" with Done, or,
    /// where the server can't move mail (no MOVE), that only star and read work here.
    fn writes_settle(&mut self) {
        let Some(w) = self.accounts.writes.as_ref().filter(|w| w.settling > 0) else { return };
        let account = w.account.clone();
        let (chose_trash, chose_archive) = (w.trash.is_some(), w.archive.is_some());
        let rights = self.mail.directory().account(&account).map(|a| a.write_rights.clone());
        let left = w.settling - 1;
        let Some(r) = rights.filter(|r| r.read || r.star || !r.folders.is_empty() || left == 0) else {
            if let Some(w) = self.accounts.writes.as_mut() {
                w.settling = left;
            }
            return;
        };
        let need = if r.folders.is_empty() {
            None
        } else if r.trash.is_none() && !chose_trash {
            Some("trash")
        } else if r.archive.is_none() && !chose_archive {
            Some("archive")
        } else {
            None
        };
        let folders = need.map(|n| self.writes_folders(&account, n)).unwrap_or_default();
        let Some(w) = self.accounts.writes.as_mut() else { return };
        w.settling = 0;
        let focus = if let Some(need) = need {
            w.need = Some(need);
            let first = folders.first().map(|f| format!("writes-folder-{}", f.1));
            self.accounts.folders_of = folders;
            first
        } else {
            w.done = true;
            w.no_move = r.folders.is_empty();
            Some("writes-done".to_owned())
        };
        self.accounts.revision += 1;
        if let Some(key) = focus {
            self.run(vec![crate::mail::Effect::FocusKey(key)], None);
        }
    }

    /// ConfigureImapWrites for an IMAP or Microsoft account, with the folders chosen so far.
    fn configure_writes(&mut self, account: String, chosen: Option<(&'static str, String)>) {
        if account.is_empty() {
            return;
        }
        let mut w = self.accounts.writes.take().filter(|w| w.account == account).unwrap_or_else(|| crate::accounts::WritesAsk { account: account.clone(), ..Default::default() });
        match chosen {
            Some(("trash", id)) => w.trash = Some(id),
            Some((_, id)) => w.archive = Some(id),
            None => {}
        }
        w.need = None;
        w.failed = None;
        w.request = self.submit(Command::ConfigureImapWrites { account: account.clone(), archive: w.archive.clone(), trash: w.trash.clone() }, Pending::Writes(account));
        if w.request.is_none() {
            w.failed = Some(crate::mail::dir::sentence(Fault::Full).to_owned());
        }
        self.accounts.writes = Some(w);
        self.accounts.revision += 1;
    }

    fn allow_changes(&mut self, account: String) {
        if self.accounts.form.busy() {
            return;
        }
        // An IMAP or Microsoft account: the step that lets Inbox change its mail on the server.
        if self.mail.directory().account(&account).is_some_and(|a| a.info.kind != "google") {
            self.accounts.allowing = Some(account.clone());
            self.accounts.writes = None;
            if !matches!(self.mail.overlay(), Overlay::AddAccount { .. }) {
                let before = self.mail.overlay().clone();
                let fx = self.mail.step(Event::AddAccount, 0.0);
                self.run(fx, None);
                self.overlay_moved(&before);
            }
            // Already changing mail, a folder missing ("Choose a folder…"): straight to the question.
            let writes = self.mail.directory().account(&account).is_some_and(|a| {
                let r = crate::mail::dir::Rights::of(a);
                r.archive || r.trash || r.star || r.read
            });
            if writes {
                self.configure_writes(account, None);
                return;
            }
            self.run(vec![crate::mail::Effect::FocusKey("allow-writes".to_owned())], None);
            self.accounts.revision += 1;
            return;
        }
        self.accounts.form = crate::accounts::Form { kind: crate::accounts::Kind::Google, modify: Some(account), ..Default::default() };
        let before = self.mail.overlay().clone();
        let fx = self.mail.step(Event::AddAccount, 0.0);
        self.run(fx, None);
        self.overlay_moved(&before);
        self.accounts.revision += 1;
    }

    fn sign_in(&mut self) {
        if self.accounts.form.busy() {
            return;
        }
        let paste = self.engine.as_ref().is_some_and(Mailer::remote_sign_in);
        // A tab opens only inside the press that asks; the page's address comes later.
        #[cfg(target_arch = "wasm32")]
        crate::web::hold_tab();
        // Signing an account in again with another of the person's clients: the engine moves it
        // (a new consent on Google's page; the account keeps its mail).
        if let Some(name) = self.accounts.form.reauth.clone()
            && let Some(account) = self.mail.directory().accounts.iter().find(|a| a.info.name == name || a.info.id == name)
            && let Some(chosen) = self.accounts.form.client.clone().filter(|c| *c != crate::clients::LEGACY)
            && self.accounts.clients.client_of(account).is_none_or(|own| own.id != chosen)
        {
            let account = account.info.id.clone();
            match self.submit(Command::MoveGoogleAccount { account, client: chosen, paste }, Pending::Add) {
                Some(id) => {
                    self.accounts.form.request = Some(id);
                    self.accounts.form.status = Status::Opening;
                }
                None => self.accounts.form.status = Status::Failed(Fault::Full),
            }
            return;
        }
        if let Some(account) = self.accounts.form.modify.clone() {
            match self.submit(Command::AuthorizeGoogleModify { account, paste }, Pending::Add) {
                Some(id) => {
                    self.accounts.form.request = Some(id);
                    self.accounts.form.status = Status::Opening;
                }
                None => self.accounts.form.status = Status::Failed(Fault::Full),
            }
            return;
        }
        // A Microsoft address: the engine's sign-in with the person's registration (the same
        // browser flow as Google's), named by the address.
        if self.accounts.form.kind == crate::accounts::Kind::Microsoft {
            let address = self.accounts.form.address.text.trim().to_owned();
            let Some(app) = self.accounts.ms_app.clone() else { return };
            self.accounts.known_at_add = self.mail.directory().accounts.iter().map(|a| a.info.id.clone()).collect();
            self.accounts.typed_at_add = address.clone();
            self.accounts.ms_adding = Some((address.clone(), app.client_id.clone()));
            let mut input = crate::microsoft::input(self.accounts.form.reauth.as_deref().unwrap_or(&address), &app, self.profile.fixture);
            input.paste = paste;
            match self.submit(Command::Add(AccountInput::Microsoft(input)), Pending::Add) {
                Some(id) => {
                    self.accounts.form.request = Some(id);
                    self.accounts.form.status = Status::Opening;
                }
                None => self.accounts.form.status = Status::Failed(Fault::Full),
            }
            self.accounts.revision += 1;
            return;
        }
        // The accounts before this sign-in: the one it adds is the one not among them, even when
        // it's in the directory before the add answers (6W5).
        self.accounts.known_at_add = self.mail.directory().accounts.iter().map(|a| a.info.id.clone()).collect();
        self.accounts.typed_at_add = self.accounts.form.address.text.trim().to_owned();
        self.accounts.client_at_add = self.accounts.form.client.clone();
        let taken: Vec<String> = self.mail.directory().accounts.iter().filter(|a| a.info.kind != "synthetic").flat_map(|a| [a.info.name.clone(), a.info.id.clone()]).collect();
        // Debug builds: a sign-in that fails with a named Google setup problem, to see its words
        // and next steps before the engine names them (INBOX_DEBUG_SIGNIN_FAULT=apiDisabled…).
        #[cfg(debug_assertions)]
        if let Ok(want) = std::env::var("INBOX_DEBUG_SIGNIN_FAULT")
            && let Some(reason) = crate::words::CLIENT_REASONS.iter().find(|r| **r == want)
        {
            self.accounts.form.status = Status::Failed(Fault::Provider(inbox_api::ProviderFailure { kind: inbox_api::FailureKind::Permission, status: Some(403), reason, domain: "google", retry_after: None }));
            self.accounts.revision += 1;
            self.focus_fix();
            return;
        }
        let base = inbox_api::lab_var!("INBOX_GOOGLE_API_BASE").ok().filter(|_| self.profile.fixture);
        // One of the person's own clients (the engine's), or the development client's file.
        let client = self.sign_in_client();
        let input = match client {
            // The client this build carries: named to the engine as its configuration.
            Some(c) if c == crate::clients::BUILT_IN && !paste => self.accounts.form.google_input(&taken, Some(std::path::Path::new(crate::clients::BUILT_IN)), base).map(AccountInput::Google),
            Some(c) if c != crate::clients::LEGACY => self.accounts.form.google_input(&taken, Some(std::path::Path::new("")), base).map(|g| AccountInput::GoogleClient(inbox_api::GoogleClientInput { name: g.name, client: c, api_base: g.api_base, paste })),
            _ => {
                let config = self.accounts.clients.legacy_config().map(std::path::Path::to_path_buf);
                self.accounts.form.google_input(&taken, config.as_deref(), base).map(AccountInput::Google)
            }
        };
        match input {
            Err((field, why)) => self.accounts.form.status = Status::Incomplete(field, why),
            Ok(input) => match self.submit(Command::Add(input), Pending::Add) {
                Some(id) => {
                    self.accounts.form.request = Some(id);
                    self.accounts.form.status = Status::Opening;
                }
                None => self.accounts.form.status = Status::Failed(Fault::Full),
            },
        }
    }

    /// Where the Google sign-in client configuration is, if this computer has one:
    /// INBOX_GOOGLE_OAUTH_CONFIG; else the path in the settings file (if a file is there); else
    /// the development default `~/.config/inbox-dev/google-oauth.env` (if it's there). Only
    /// whether a file exists is checked; the engine is the one that reads it. A fixture profile
    /// (every automated run) never falls back to the development default, so a test never hands
    /// the engine a real configuration.
    fn google_config(&self) -> Option<std::path::PathBuf> {
        if let Some(path) = inbox_api::lab_var_os!("INBOX_GOOGLE_OAUTH_CONFIG").filter(|p| !p.is_empty()) {
            return Some(path.into());
        }
        if let Some(saved) = self.google_saved.clone().filter(|p| p.is_file()) {
            return Some(saved);
        }
        if self.profile.fixture {
            return None;
        }
        Some(crate::store::expand_home("~/.config/inbox-dev/google-oauth.env")).filter(|p| p.is_file())
    }

    /// The person's clients, asked of the engine (and the development client's file placed).
    fn load_clients(&mut self) {
        if !self.accounts.clients.asked {
            let legacy = if self.engine.as_ref().is_some_and(Mailer::remote_sign_in) { None } else { self.google_config() };
            self.accounts.clients.place(&self.profile.path, legacy);
            self.accounts.clients.replace(&[], Vec::new(), Vec::new());
        }
        self.list_clients();
    }

    /// The client this sign-in uses: the one chosen on the step, else (signing in again) the
    /// account's own.
    fn sign_in_client(&self) -> Option<String> {
        if let Some(c) = &self.accounts.form.client {
            return Some(c.clone());
        }
        let name = self.accounts.form.reauth.as_ref()?;
        let a = self.mail.directory().accounts.iter().find(|a| a.info.name == *name || a.info.id == *name)?;
        if a.google_built_in { return Some(crate::clients::BUILT_IN.to_owned()); }
        self.accounts.clients.client_of(a).map(|c| c.id.clone())
    }

    /// Notes whether Google sign-in can start here, for the form to say so before it's pressed.
    fn check_google(&mut self) {
        self.load_clients();
        let ready = match self.sign_in_client() {
            Some(c) if c == crate::clients::LEGACY => self.accounts.clients.legacy_config().is_some(),
            Some(_) => true,
            None => false,
        } || self.accounts.form.modify.is_some();
        if self.accounts.google_ready != ready {
            self.accounts.google_ready = ready;
            self.accounts.revision += 1;
        }
    }

    /// A test's stand-in browser left the address it ended up on: it goes into the paste field
    /// as the person would paste it. Fixture profiles only.
    fn fixture_paste(&mut self) {
        if !self.profile.fixture || self.accounts.form.status != Status::Paste {
            return;
        }
        let Some(file) = fixture_browser().map(|d| d.join("redirect-url")) else { return };
        if let Ok(text) = std::fs::read_to_string(&file) {
            let _removed = std::fs::remove_file(&file);
            self.accounts.form.redirect.replace_text(text.trim().to_owned());
            self.accounts.revision += 1;
        }
    }

    fn submit(&mut self, c: Command, p: Pending) -> Option<u64> {
        // A file named by its path here is sent to another Mac as its bytes.
        #[cfg(not(target_arch = "wasm32"))]
        if let Command::AttachFile { draft, path, name, mime } = &c
            && self.engine.as_ref().is_some_and(Mailer::away)
        {
            self.read_file(draft.clone(), path.clone(), name.clone(), mime.clone(), p);
            return Some(0);
        }
        self.submit_now(c, p)
    }

    fn submit_now(&mut self, c: Command, p: Pending) -> Option<u64> {
        let engine = self.engine.as_mut()?;
        let pinned = pinned(&c).then(|| engine.server());
        let signs_in = matches!(c, Command::Add(_) | Command::AuthorizeGoogleModify { .. });
        let id = engine.submit(c).ok()?;
        // Progress comes from the same service that started this sign-in.
        if signs_in {
            self.sign_in_sub = Some(engine.subscribe_sign_in());
        }
        if let Some(at) = pinned {
            self.asked_of.insert(id, at);
        }
        self.pending.insert(id, p);
        Some(id)
    }

    /// The test certificate authority a fixture profile trusts for a loopback server, from
    /// INBOX_FIXTURE_CA; never read for the real profile.
    fn fixture_ca(&self) -> Option<std::path::PathBuf> {
        if !self.profile.fixture {
            return None;
        }
        inbox_api::lab_var_os!("INBOX_FIXTURE_CA").map(std::path::PathBuf::from)
    }

    fn account_answer(&mut self, p: Pending, id: u64, result: Result<Answer, Fault>) {
        if matches!(p, Pending::Repair) {
            return;
        }
        if matches!(p, Pending::DefaultFrom) {
            self.mail.want_directory();
            self.pump();
            if let Err(f) = result {
                let now = self.mail.last_now();
                let fx = self.mail.compose_notice(NoticeKind::Failed, crate::mail::dir::sentence(f).to_owned(), None, UndoRef::None, crate::mail::NOTICE_SECS, now);
                self.run(fx, None);
            }
            return;
        }
        if let Pending::Writes(account) = p {
            if !self.accounts.writes.as_ref().is_some_and(|w| w.account == account && w.request == Some(id)) {
                return;
            }
            // The engine refused for want of a Trash or Archive folder: asked in the same step.
            // (Allowed, the step asks for what's still missing once the new rights arrive:
            // writes_settle.)
            let need = match &result {
                Err(Fault::Provider(p)) if p.reason == "noTrashFolder" => Some("trash"),
                Err(Fault::Provider(p)) if p.reason == "noArchiveFolder" => Some("archive"),
                _ => None,
            };
            let folders = need.map(|n| self.writes_folders(&account, n)).unwrap_or_default();
            let Some(w) = self.accounts.writes.as_mut() else { return };
            w.request = None;
            if let Some(need) = need {
                w.need = Some(need);
                let first = folders.first().map(|f| format!("writes-folder-{}", f.1));
                self.accounts.folders_of = folders;
                if let Some(key) = first {
                    self.run(vec![crate::mail::Effect::FocusKey(key)], None);
                }
            } else {
                match result {
                    Ok(_) => {
                        // On: what the account can change now comes with the directory; the step
                        // waits for it (writes_settle) to ask for a missing Trash or Archive, or
                        // to say the server can't move mail.
                        w.settling = 600;
                        self.mail.want_directory();
                        self.pump();
                    }
                    Err(f) => w.failed = Some(crate::mail::dir::sentence(f).to_owned()),
                }
            }
            self.accounts.revision += 1;
            return;
        }
        if let Pending::Adopt(account) = p {
            self.accounts.adopting.retain(|a| *a != account);
            self.accounts.adopt_failed = result.is_err().then_some(account);
            self.accounts.revision += 1;
            self.mail.want_directory();
            self.pump();
            return;
        }
        let was = self.accounts.form.status;
        // An add answered (added, refused, or another account): nothing waits on the browser.
        let add = matches!(p, Pending::Add | Pending::Redirect);
        if let Pending::Client(ask) = p {
            self.client_answer(ask, id, result);
        } else {
            self.account_answer_inner(p, id, result);
        }
        if self.accounts.form.status != was {
            self.focus_fix();
        }
        if add || std::mem::take(&mut self.ms_dirty) {
            self.save_panes();
        }
    }

    fn account_answer_inner(&mut self, p: Pending, id: u64, result: Result<Answer, Fault>) {
        if matches!(p, Pending::FollowUp | Pending::FollowUps) {
            self.followup_answer(p, result);
            return;
        }
        if matches!(p, Pending::Quiet | Pending::QuietList) {
            self.quiet_answer(p, result);
            return;
        }
        if matches!(p, Pending::Snoozes) {
            self.snoozes_answer(result);
            return;
        }
        if let Pending::Rule(ask) = p {
            self.rule_answer(ask, result);
            return;
        }
        if matches!(p, Pending::OpenCode | Pending::OpenCodeStatus) {
            // A refusal the engine couldn't ask its server about (closed, a full disk): the
            // button is free again and the row says nothing more than it knows.
            match result {
                Ok(Answer::OpenCode(status)) => self.mail.set_opencode(status),
                _ => self.mail.opencode_mut().busy = false,
            }
            return;
        }
        if let Pending::Label(act) = p {
            self.label_answer(act, result);
            return;
        }
        // What the address is: the step it leads to.
        // What an address is, asked as it was typed: kept for Continue, and the sheet shows whose
        // it is (magic_tick). Continue waiting on it takes it as Discover's answer.
        if matches!(p, Pending::Peek) {
            let f = &mut self.accounts.form;
            let mine = f.lookup.as_ref().is_some_and(|l| l.request == Some(id));
            if !mine && f.request != Some(id) {
                return;
            }
            let address = f.lookup.take().map_or_else(|| f.address.text.trim().to_ascii_lowercase(), |l| l.address);
            if let Ok(Answer::DiscoveredAccount { discovery, google_clients }) = &result
                && discovery.reason != Some("invalidAddress")
            {
                f.peeked = Some(crate::accounts::Peeked { address, answer: discovery.clone(), fits: Some(google_clients.iter().map(|g| g.client.id.clone()).collect()) });
            }
            self.accounts.animate = true;
            self.accounts.revision += 1;
            if self.accounts.form.request != Some(id) {
                return;
            }
        }
        if matches!(p, Pending::Discover | Pending::Peek) {
            if self.accounts.form.request != Some(id) {
                return;
            }
            self.accounts.form.request = None;
            let address = self.accounts.form.address.text.trim().to_owned();
            // The person's clients that fit a Google address: an internal one of its
            // organisation first, then external ones; none fits: a client is needed.
            let (d, fits) = match result {
                Ok(Answer::DiscoveredAccount { discovery, google_clients }) => (discovery, Some(google_clients.into_iter().map(|f| f.client.id).collect::<Vec<_>>())),
                Ok(Answer::Discovered(d)) => (d, None),
                // No answer at all: as the engine says offline, from the domain alone.
                _ => (inbox_api::Discovery {
                    address: address.clone(),
                    provider: inbox_api::ProviderKind::Unknown,
                    provider_name: None,
                    provider_id: None,
                    sign_in: inbox_api::SignIn::Password { app_password: None },
                    imap: Vec::new(),
                    smtp: Vec::new(),
                    source: inbox_api::DiscoverySource::Guess,
                    smtp_source: None,
                    complete: false,
                    reason: Some("timeout"),
                },
                None),
            };
            self.accounts.fits = fits.clone();
            if d.reason != Some("invalidAddress") {
                self.accounts.form.peeked = Some(crate::accounts::Peeked { address: address.to_ascii_lowercase(), answer: d.clone(), fits });
            }
            // An answer, not the person: the step it leads to still moves.
            self.accounts.animate = true;
            self.discovered(d);
            return;
        }
        if let Pending::Continue { account, entry, conversation, local, at } = p {
            if self.continue_request != Some(id) {
                return;
            }
            self.continue_request = None;
            if self.continue_at() != at {
                return;
            }
            if let Ok(Answer::Draft(mut d)) = result
                && d.account == account && (!local || d.id == entry)
            {
                let draft = d.id.clone();
                let new = self.composer.outbox.draft(&draft).is_none();
                if !local {
                    // A provider new message's thread is just the card itself; its composer
                    // belongs in the pane. A provider reply stays attached to its conversation.
                    d.thread = if d.mode == inbox_api::ComposeMode::New { None } else { d.thread.or(conversation) };
                }
                if !local {
                    self.continued.insert(draft.clone(), (account.clone(), entry.clone()));
                    self.mail.set_draft_aside(&account, &entry, false);
                }
                self.composer.outbox.answer(crate::compose::Ask::Get, Ok(Answer::Draft(d)), crate::compose::now_ms());
                if new && !local {
                    self.composer.outbox.from_account(&draft);
                }
                self.composer.revision += 1;
                self.sync_drafts();
                self.open_saved_draft(account, draft, None);
            } else {
                self.continue_failed();
            }
            return;
        }
        // A prepared account: add it, or (called off meanwhile) let it go.
        if matches!(p, Pending::Prepare) {
            let mine = self.accounts.form.request == Some(id);
            match result {
                Ok(Answer::Prepared(ticket)) if mine => match self.submit(Command::AddPrepared(ticket), Pending::Add) {
                    Some(next) => {
                        self.accounts.form.request = Some(next);
                        self.accounts.form.status = Status::Adding;
                    }
                    None => self.accounts.form.status = Status::Failed(Fault::Full),
                },
                Ok(Answer::Prepared(ticket)) => {
                    let _ = self.submit(Command::DiscardPrepared(ticket), Pending::Discard);
                }
                Err(f) if mine => {
                    self.accounts.form.request = None;
                    self.accounts.form.status = Status::Failed(f);
                    self.focus_fix();
                }
                _ => {}
            }
            self.accounts.revision += 1;
            return;
        }
        let form = &mut self.accounts.form;
        match p {
            Pending::Password if form.request == Some(id) => {
                form.request = None;
                match result {
                    Ok(_) => self.close_form(),
                    Err(f) => {
                        form.status = Status::Failed(f);
                        form.password.focused = true;
                    }
                }
            }
            Pending::Redirect => {
                // The add the address belongs to reports how the sign-in went.
                if let Err(f) = result
                    && form.status == Status::Finishing
                {
                    form.request = None;
                    form.status = Status::Failed(f);
                    self.focus_fix();
                }
            }
            Pending::Add if form.request == Some(id) => {
                form.request = None;
                match result {
                    // Google signed in as another address than the one typed: nothing kept yet;
                    // "You signed in as X, not Y" with Keep and Sign in again (6W5, the engine's
                    // SignedInAs).
                    Ok(Answer::SignedInAs { request, address, asked }) => {
                        form.status = Status::Editing;
                        // Already here: Keep would only be refused (7R4).
                        self.accounts.other_here = self.mail.directory().accounts.iter().any(|a| a.info.address.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(&address)) || a.info.name.eq_ignore_ascii_case(&address));
                        self.accounts.other_reauth = form.reauth.is_some();
                        self.accounts.other = Some((request, address, asked));
                        self.sheet_for_step();
                        // The keys on signing in as the address typed (what was asked for).
                        self.run(vec![crate::mail::Effect::FocusKey("sign-in-again".to_owned())], None);
                    }
                    Ok(_) => {
                        // Added: the form is done with once the account's mail is here
                        // (added_tick).
                        let kind = form.kind;
                        let modifying = form.modify.is_some() || form.reauth.is_some();
                        let unnamed = form.name.text.trim().is_empty();
                        let typed = form.address.text.trim().to_owned();
                        form.status = Status::Adding;
                        // An account added: the first run is over (its sheet doesn't open again by
                        // itself).
                        if !self.welcomed {
                            self.welcomed = true;
                            self.ms_dirty = true;
                        }
                        self.just_added = true;
                        // A Microsoft account: remembered with its registration by its id, once
                        // the directory lists it (ms_resolve).
                        if kind == crate::accounts::Kind::Microsoft
                            && let Some((name, app)) = self.accounts.ms_adding.take()
                        {
                            self.accounts.ms_unresolved = Some((name, app, self.accounts.known_at_add.clone()));
                        }
                        if modifying {
                            self.accounts.form = crate::accounts::Form { kind, ..Default::default() };
                            self.close_form();
                        } else {
                            let google = kind == crate::accounts::Kind::Google;
                            let name = (kind == crate::accounts::Kind::Imap && unnamed && !typed.is_empty()).then_some(typed);
                            self.accounts.added = Some(crate::accounts::Added { known: std::mem::take(&mut self.accounts.known_at_add), google, name, by_address: google && unnamed, since: Instant::now(), shown: false });
                            self.added_tick();
                        }
                    }
                    Err(f) => form.status = Status::Failed(f),
                }
            }
            Pending::Role => self.mail.want_directory(),
            Pending::Sync(account) => {
                self.accounts.busy.retain(|a| *a != account);
                self.accounts.failed.retain(|(a, _)| *a != account);
                // Stale: the account was removed (or the check replaced) while it ran.
                if let Err(f) = result
                    && !matches!(f, Fault::Stale)
                {
                    // A write that failed may mean the disk is full: the directory says so.
                    if f == Fault::Storage {
                        self.mail.want_directory();
                    }
                    self.accounts.failed.push((account, f));
                } else if self.mail.directory().disk_full {
                    self.mail.want_directory();
                }
            }
            Pending::Remove(account) => {
                self.accounts.removing.retain(|a| *a != account);
                if let Err(f) = result {
                    // Still here: what was taken back is its drafts again.
                    self.unsent.clear();
                    self.composer.outbox.relist_drafts();
                    self.accounts.failed.push((account, f));
                } else {
                    // A Microsoft account's registration goes with it.
                    if self.accounts.ms_accounts.iter().any(|(x, _)| *x == account) {
                        self.accounts.ms_accounts.retain(|(x, _)| *x != account);
                        let ids = self.accounts.ms_accounts.iter().map(|(x, _)| x.clone()).collect();
                        self.mail.set_microsoft(ids);
                        self.ms_dirty = true;
                    }
                    self.list_clients();
                }
            }
            _ => {}
        }
        self.accounts.revision += 1;
    }
    /// A contributed command (contributed.rs) pressed, for these conversations.
    fn contributed(&mut self, id: &str, keys: Vec<inbox_api::Key>, tx: Option<&mut Tx>) {
        use crate::contributed::Press;
        let Some(entry) = crate::contributed::find(id) else { return };
        match entry.press {
            Press::Action(action) => {
                let wake = self.wake_up();
                if let Some(said) = self.agents.run(&action, &keys, &self.profile.path, &wake) {
                    self.agents_ran(said, tx);
                }
            }
            Press::Event(event) => match tx {
                Some(tx) => self.send(event(&keys), tx),
                None => self.step(event(&keys)),
            },
            Press::Call(call) => {
                if let Some(tx) = tx {
                    call(self, &keys, tx);
                }
            }
        }
    }

    /// An action's answer: what it copies goes on the clipboard, and its line is the notice, as
    /// the service wrote it.
    pub(crate) fn agents_ran(&mut self, ran: crate::agents::Ran, mut tx: Option<&mut Tx>) {
        if let (Some(text), Some(tx)) = (ran.copy, tx.as_deref_mut()) {
            tx.copy(text);
        }
        if ran.result.trim().is_empty() {
            return;
        }
        let (kind, secs) = if ran.ok { (NoticeKind::Info, 5.0) } else { (NoticeKind::Failed, 10.0) };
        // The person's own press's answer: it doesn't wait behind an Undo.
        let fx = self.mail.compose_own_notice(kind, ran.result, None, UndoRef::None, secs, self.mail.last_now());
        self.run(fx, tx);
    }
}

impl Host for App {
    fn mail(&self) -> &Mail {
        &self.mail
    }
    fn html(&self) -> &Html {
        &self.html
    }
    fn composer(&self) -> &Composer {
        &self.composer
    }
    fn compose_mut(&mut self) -> &mut Composer {
        &mut self.composer
    }
    fn compose_edit(&mut self, field: ComposeField) -> &mut TextEdit {
        self.composer.edit(field)
    }
    fn compose_edited(&mut self, field: ComposeField, tx: &mut Tx) {
        // Undo goes back a word at a time: a space or line typed ends the step.
        if matches!(field, ComposeField::Body | ComposeField::Quote | ComposeField::Subject) {
            let e = self.composer.edit(field);
            if e.anchor == e.focus && e.text.get(..e.focus).is_some_and(|t| t.ends_with(char::is_whitespace)) {
                e.break_history_group();
            }
        }
        self.composer.edited(field);
        if field == ComposeField::Body {
            crate::write::typed(&mut self.composer);
            self.composer.snippet_pick.at = 0;
        }
        // Writing in the message's last paragraph: its end comes into view with each edit, so the
        // line being written shows above Send (Rune's caret follow would leave it under the foot
        // held at the pane's edge). Earlier in the text, the caret follow alone does.
        if field == ComposeField::Body {
            let e = self.composer.edit_ref(field);
            // The signature under the words (untouched) isn't more of the message to write.
            let sig = self.composer.draft.as_ref().map(|d| d.fields.signature.as_str()).filter(|s| !s.is_empty() && e.text.ends_with(*s)).map_or(0, str::len);
            let words_end = e.text.len() - sig;
            // Not with the quoted text open: the composer's end is under the quote then, and
            // bringing it into view scrolled the message itself away (and Rune's spelling pass
            // over a field wholly off screen panics: round 10's grid at 640x440). The caret
            // follow keeps the line being written in sight.
            let quote_open = self.composer.draft.as_ref().is_some_and(|d| d.fields.show_quote && !d.fields.quote.is_empty());
            if !quote_open && e.focus <= words_end && e.text.get(e.focus..words_end).is_some_and(|rest| !rest.contains('\n')) {
                tx.scroll_into_view(crate::parts::compose::END_KEY);
            }
        }
        if ComposeField::RECIPIENTS.contains(&field) {
            let typed = self.composer.edit_ref(field).text.clone();
            self.composer.outbox.ask_people(&typed);
            self.pump_compose();
        }
        // Saving waits for a pause; a frame comes for it.
        tx.wake_at(tx.clock() + 0.7);
    }
    fn compose_enter(&mut self, field: ComposeField) {
        if !self.compose_accept(field) {
            self.composer.settle();
        }
    }
    fn compose_suggest(&mut self, field: ComposeField, by: i32) -> bool {
        let n = self.composer.suggestions(field, self.mail.people(), self.mail.doubtful()).len();
        if n == 0 {
            return false;
        }
        let at = (self.composer.pick_at.min(n - 1) as i32 + by).rem_euclid(n as i32);
        self.composer.pick_at = at as usize;
        self.composer.revision += 1;
        true
    }
    fn compose_accept(&mut self, field: ComposeField) -> bool {
        let found = self.composer.suggestions(field, self.mail.people(), self.mail.doubtful());
        let Some(p) = found.get(self.composer.pick_at.min(found.len().saturating_sub(1))) else { return false };
        let token = Composer::token_of(p);
        self.composer.pick(field, token);
        self.composer.outbox.ask_people("");
        true
    }
    fn compose_hide_people(&mut self) {
        self.composer.people_hidden = true;
        self.composer.revision += 1;
    }
    fn compose_pick(&mut self, field: ComposeField, token: String) {
        self.composer.pick(field, token);
    }
    fn compose_remove(&mut self, field: ComposeField, at: usize) {
        self.composer.remove_token(field, at);
    }
    fn compose_show_bcc(&mut self) {
        self.composer.show_bcc();
    }
    fn compose_keep_this(&mut self) {
        use inbox_api::DraftServer as Ds;
        let Some(d) = self.composer.draft.clone() else { return };
        self.composer.save_now();
        match d.server {
            // The other version first, as its own draft, then this one over the account's copy.
            // The engine names the other version (round 11); searching only when it didn't.
            Ds::Conflict { remote_at_ms } => match d.other.clone() {
                Some(entry) => self.composer.outbox.keep_other(&d.id, &d.account, &entry),
                None => self.composer.outbox.find_other(&d.id, &d.account, remote_at_ms, false),
            },
            Ds::DeletedElsewhere => self.composer.outbox.resolve(&d.id),
            _ => {}
        }
        self.pump_compose();
    }
    fn compose_open_other(&mut self, tx: &mut Tx) {
        use inbox_api::DraftServer as Ds;
        let Some(d) = self.composer.draft.clone() else { return };
        let Ds::Conflict { remote_at_ms } = d.server else { return };
        self.composer.save_now();
        match d.other.clone() {
            Some(entry) => self.happened(crate::compose::Happened::OpenOther { account: d.account.clone(), entry, conversation: None }, tx.clock()),
            None => self.composer.outbox.find_other(&d.id, &d.account, remote_at_ms, true),
        }
        self.pump_compose();
    }
    fn compose_toggle(&mut self, cc: bool) {
        self.composer.toggle(cc);
    }
    fn compose_paste(&mut self, field: ComposeField, text: &str) {
        self.composer.paste_recipients(field, text);
    }
    fn writer_edit(&mut self) -> &mut TextEdit {
        &mut self.composer.writer.field
    }
    fn snippet_edit(&mut self, text: bool) -> &mut TextEdit {
        if text { &mut self.composer.snippets.text } else { &mut self.composer.snippets.name }
    }
    fn compose_moving(&mut self, _at: f64) {
        self.composer.moving = Some(0);
    }
    fn compose_line(&mut self, line: &str) {
        self.composer.line = Some((line.to_owned(), false));
        self.composer.revision += 1;
    }
    fn compose_attach(&mut self, paths: &[std::path::PathBuf], tx: &mut Tx) {
        let (said, why) = self.composer.attach(paths);
        self.say_attached(said, why, tx);
    }
    fn compose_attach_picture(&mut self, png: &[u8], tx: &mut Tx) {
        match self.composer.attach_picture(png) {
            Some(said) => {
                if !crate::parts::compose::short() {
                    tx.scroll_into_view(crate::parts::compose::END_KEY);
                }
                tx.announce(said, rune::LiveRegion::Polite);
            }
            None => self.compose_line("The pasted picture couldn't be kept, so it isn't attached."),
        }
        tx.wake_at(tx.clock() + 0.7);
    }
    fn compose_unattach(&mut self, at: usize, tx: &mut Tx) {
        if let Some(name) = self.composer.unattach(at) {
            tx.announce(format!("Removed {name}"), rune::LiveRegion::Polite);
            // The keys go to the next file's remove button, else the message.
            let left = self.composer.draft.as_ref().map_or(0, |d| d.fields.attachments.len());
            if left > 0 {
                self.composer.moving = Some(0);
                tx.focus(format!("compose-file-{}-remove", at.min(left - 1)), true);
            } else {
                self.composer.focus(ComposeField::Body);
            }
        }
        tx.wake_at(tx.clock() + 0.7);
    }
    fn compose_all_files(&mut self) {
        self.composer.files_all = true;
        self.composer.revision += 1;
    }
    fn opener_blocks(&mut self, key: &KeyEvent, tx: &Tx) -> bool {
        self.blocks_opener(key, tx)
    }
    fn cancel_remove(&mut self) -> bool {
        let open = self.accounts.confirm.take().is_some();
        if open {
            self.accounts.revision += 1;
        }
        open
    }
    fn signature_edit(&mut self, address: &str) -> &mut TextEdit {
        self.composer.signatures.entry(address.to_owned()).or_insert_with(|| TextEdit::new(""))
    }
    fn set_default_from(&mut self, account: &str, address: &str, _tx: &mut Tx) {
        let _sent = self.submit(Command::SetDefaultFrom { account: account.to_owned(), address: Some(address.to_owned()) }, Pending::DefaultFrom);
    }

    fn opencode_edit(&mut self) -> &mut crate::mail::OpenCodeState {
        self.mail.opencode_mut()
    }

    fn rule_edit(&mut self, field: crate::mail::rules::Field) -> &mut TextEdit {
        self.mail.rules_mut().edit(field)
    }

    fn signature_open(&mut self, address: Option<String>, tx: &mut Tx) {
        if let Some(a) = &address {
            tx.focus(format!("signature-{a}"), true);
        }
        self.composer.signature_open = address;
        self.composer.revision += 1;
    }
    fn signature_changed(&mut self, address: &str, tx: &mut Tx) {
        let text = self.composer.signatures.get(address).map(|e| e.text.clone()).unwrap_or_default();
        let gmail_offered = self.mail.settings().signatures.get(&address.to_lowercase()).is_some_and(|s| s.gmail_offered);
        self.send(Event::SetSignature(address.to_owned(), inbox_core::Signature { text, gmail_offered }), tx);
    }
    fn compose_from_open(&mut self) {
        self.composer.from_open = !self.composer.from_open;
        self.composer.revision += 1;
    }
    fn compose_from_typed(&mut self, t: &str) -> String {
        let c = &mut self.composer;
        if c.from_typed_at.is_none_or(|at| at.elapsed() > std::time::Duration::from_secs(1)) {
            c.from_typed.clear();
        }
        c.from_typed.push_str(&t.to_lowercase());
        c.from_typed_at = Some(rune::time::Instant::now());
        c.from_typed.clone()
    }
    fn compose_later_open(&mut self, open: bool) {
        self.composer.later_open = open;
        if !open {
            self.composer.later = rune::TextEdit::new("");
        }
        self.composer.revision += 1;
    }
    fn compose_later(&mut self) -> &mut rune::TextEdit {
        self.composer.revision += 1;
        &mut self.composer.later
    }
    fn compose_later_unread(&mut self) {
        self.composer.later_unread = Some(self.composer.later.text.clone());
        self.composer.revision += 1;
    }
    fn compose_from(&mut self, account: String, address: String) {
        self.composer.from_open = false;
        self.composer.collect();
        let Some(mut d) = self.composer.draft.take() else { return };
        if d.account == account {
            d.fields.from = address;
            self.composer.outbox.save(&mut d);
            self.composer.draft = Some(d);
            self.composer.revision += 1;
        } else {
            let d = self.composer.outbox.moved(d, &account, address);
            self.composer.load(d);
            self.focus_compose(Mode::New);
        }
        // Another address, another signature (unless the person edited this one).
        self.match_signature();
        self.pump_compose();
    }
    fn html_mut(&mut self) -> &mut Html {
        &mut self.html
    }
    fn html_event(&mut self, event: inbox_html_rune::HtmlViewEvent, tx: &mut Tx) {
        use inbox_html_rune::HtmlViewEvent as E;
        match event {
            E::HoverLink(url) => {
                // A known redirector's link shows, and opens, at the address it names (mail/trackers.rs).
                let url = url.map(|u| crate::mail::trackers::unwrap(&u).unwrap_or(u));
                // Another link under the pointer: what the foot asked or said goes.
                if url.is_some() && url != self.html.hover {
                    self.html.confirm = None;
                    self.html.refused = None;
                }
                self.html.hover = url;
                self.html.revision += 1;
            }
            // The reader's own "Show all N lines" (this launch's address), and any address on the
            // stand-in host a sender wrote: nowhere but here (a sender's own matches no fold).
            E::OpenLink(url) if url.starts_with(crate::mail::machine::show_code()) || crate::mail::machine::reader_own(&url) => {
                // The reader's own "Show all N lines" under a folded run of code (machine::fold_html):
                // each message whose body carries that address shows its code whole (two copies
                // of one notification carry the same one).
                let ids: Vec<String> = self.mail.reader().page.as_ref().map(|p| {
                    p.messages.iter().map(|m| m.header.id.clone()).filter(|id| self.mail.html_body(id).is_some_and(|b| b.folded_href() == Some(url.as_str()))).collect()
                }).unwrap_or_default();
                for id in ids {
                    self.send(Event::ShowCode(id), tx);
                }
            }
            E::OpenLink(url) => {
                let url = crate::mail::trackers::unwrap(&url).unwrap_or(url);
                self.html.revision += 1;
                self.html.refused = None;
                let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
                match scheme.as_str() {
                    // Mail links start a message in the composer.
                    "mailto" => {
                        // Words naming another address than the one it writes to: asked first too.
                        let doubt = self.html.check_any(&url).is_some_and(|c| c.mismatch);
                        if doubt && self.html.confirm.as_deref() != Some(url.as_str()) {
                            self.html.hover = Some(url.clone());
                            self.html.confirm = Some(url);
                            return;
                        }
                        self.html.confirm = None;
                        crate::native::open_url(self, &url, tx);
                    }
                    "http" | "https" => {
                        // Words naming another address than where it goes: the foot asks first.
                        let doubt = self.html.check_any(&url).is_some_and(|c| c.mismatch);
                        if doubt && self.html.confirm.as_deref() != Some(url.as_str()) {
                            self.html.hover = Some(url.clone());
                            self.html.confirm = Some(url);
                            return;
                        }
                        self.html.confirm = None;
                        if self.headless {
                            eprintln!("inbox: open link {url}");
                        }
                        let _refused = tx.open_url(&url);
                    }
                    // Anything else (tel:, sms:, file:, an app's own scheme) isn't opened here.
                    _ => {
                        self.html.confirm = None;
                        self.html.hover = Some(url.clone());
                        self.html.refused = Some(url);
                    }
                }
            }
            E::CopiedText(_) => {}
            // A right-click on a link or the selection (or the Menu key on a link): Mail's menu.
            E::Menu(m) => {
                let Some(menu) = crate::mail::links::menu(m.link.as_deref(), &m.words, m.selection.is_some()) else { return };
                if self.headless {
                    eprintln!("inbox: link menu {}", m.link.as_deref().unwrap_or("(selection)"));
                }
                let (href, words, selection) = (m.link.unwrap_or_default(), m.words, m.selection);
                tx.popup_menu(menu, m.at, move |s: &mut App, picked, tx| match picked {
                    Some("copy") => {
                        if let Some(text) = selection {
                            s.run(vec![crate::mail::Effect::Copy(text)], Some(tx));
                        }
                    }
                    Some(id) => {
                        if let Some(e) = crate::mail::links::picked(id, &href, &words) {
                            s.send(e, tx);
                        }
                    }
                    None => {}
                });
            }
        }
    }
    fn send(&mut self, event: Event, tx: &mut Tx) {
        // The coach counts the press its lesson asks for; the event goes on as it would.
        let at = self.coach_place();
        if let Some(c) = self.coach.as_mut()
            && c.saw(&event, at, tx.clock())
        {
            // A finished lesson stays a moment, all its keys filled, before the next (coach_tick).
            if c.done_at.is_some() {
                tx.wake_after(Duration::from_secs_f64(crate::coach::HOLD_SECS));
            }
            self.accounts.revision += 1;
        }
        // The command menu opening: the link under the pointer or with the keys, and the message's
        // links, for its Copy link rows (mail/links.rs).
        if matches!(event, Event::ToggleCommands) {
            let at = self.html.focus_link.clone().or_else(|| self.html.hover.clone());
            let here = crate::mail::links::here(&self.html, &self.mail, at.as_deref());
            self.mail.set_links(here);
        }
        // Settings › OpenCode: the engine has it (a connect, a model, how it stands), never the
        // mail model; "Use another server…" is this sheet's own.
        match &event {
            Event::OpenCodeRemote => {
                self.mail.opencode_mut().remote = true;
                tx.wake_at(tx.clock());
                return;
            }
            Event::OpenCodeConnect => {
                let state = self.mail.opencode_mut();
                state.busy = true;
                let typed = (state.remote && !state.address.text.trim().is_empty()).then(|| state.address.text.trim().to_owned());
                let password = zeroize::Zeroizing::new(state.password.text.clone());
                let command = match typed {
                    Some(address) => Command::ConnectOpenCode { address: Some(address), password: Some(password) },
                    None => Command::ConnectOpenCode { address: None, password: None },
                };
                self.submit(command, Pending::OpenCode);
                tx.wake_at(tx.clock());
                return;
            }
            Event::OpenCodeDisconnect => {
                self.mail.opencode_mut().busy = true;
                self.submit(Command::DisconnectOpenCode, Pending::OpenCode);
                tx.wake_at(tx.clock());
                return;
            }
            Event::OpenCodeModel { provider, id } => {
                self.mail.opencode_mut().busy = true;
                self.submit(Command::SetOpenCodeModel { provider: provider.clone(), id: id.clone() }, Pending::OpenCode);
                tx.wake_at(tx.clock());
                return;
            }
            _ => {}
        }
        // "Always show images from …" and Settings' Remove: the engine keeps the list.
        if let Event::TrustSender(sender, on) = &event {
            let c = if *on { inbox_api::Command::AllowImages { sender: sender.clone(), account: None, added_ms: None } } else { inbox_api::Command::ForbidImages(sender.clone()) };
            self.composer.outbox.images(c);
            tx.wake_at(tx.clock());
            return;
        }
        // A message unfolds or folds in one frame, so rows never pass over each other.
        if matches!(event, Event::ToggleMessage(_)) {
            tx.instant();
        }
        // Search opens whole in one frame, nothing in it fading in (appearance 37), and closes
        // the same way (below).
        if matches!(event, Event::FindOpen | Event::FindWith(_)) {
            tx.instant();
        }
        let finding = self.mail.finder().is_some();
        // The cursor's fill moves in the frame the cursor does: with J held, one row is the
        // cursor in every frame, never a smear of fills fading in and out.
        // So too when a row leaves under it (archive, delete, move): the next row is the
        // cursor the frame it takes the place (appearance 45).
        if matches!(event, Event::Move(_) | Event::Point(_) | Event::Activate(_) | Event::Hover(..) | Event::Archive | Event::Delete | Event::MoveTo(_) | Event::Bound(..)) {
            tx.color_motion(rune::Spring::NONE);
        }
        // Rows leave or come back by the person's hand: the lists that land after it keep that
        // motion going (shell/turn.rs).
        crate::shell::turn::note_rows(&event, tx.clock());
        // A menu's choice that asks for words (Label…, Reply) and can't be done: the words meant
        // for it are no commands.
        let asks_for = matches!(&event, Event::Bound(_, e) | Event::Alone(_, e) if matches!(**e, Event::CommandsWith(_) | Event::Compose(_)));
        let before = self.mail.overlay().clone();
        let was_open = self.mail.open_key().cloned();
        let was_cursor = self.mail.cursor();
        let appearance = self.mail.settings().appearance;
        let wanted = self.wanted_field();
        let scope = self.mail.route().scope.clone();
        let tab = matches!(event, Event::SetTab(_) | Event::StepTab(_));
        let again = match &event {
            Event::SetTab(t) => self.mail.splits_here() && self.mail.page() == format!("split-{t}"),
            _ => false,
        };
        // INBOX_METRICS: how long an action on several picked conversations takes to apply.
        let bulk = (self.metrics.report && self.mail.picking()).then(|| (self.mail.picked().len(), format!("{event:?}"))).filter(|(_, e)| matches!(e.as_str(), "Archive" | "Delete" | "ToggleStar" | "ToggleRead"));
        let started = Instant::now();
        let fx = self.mail.step(event, tx.clock());
        self.run(fx, Some(tx));
        // Search closed (Escape, Back from the results, its close button): the list's band, its
        // brief and its rows are there whole the frame it goes, nothing fading or growing in
        // under it (acceptance O9).
        if finding && self.mail.finder().is_none() {
            tx.instant();
        }
        if let Some((n, what)) = bulk {
            eprintln!("inbox: bulk {what} on {n} applied in {:.2} ms", started.elapsed().as_secs_f64() * 1000.0);
        }
        // A scroll position belongs to one mailbox: another opens at its top (its cursor on
        // its first row), never at the offset the last one was left at.
        if self.mail.route().scope != scope {
            tx.scroll_to_instant(list::KEY, 0.0, 0.0);
            self.top_until = tx.clock() + TOP_HOLD_SECS;
        }
        // A split opens at its top (shell/turn.rs tend scrolls it as its list lands), and stays
        // there while its first rows settle. The chosen pill pressed again goes back to the top
        // too, the cursor on the first row (shown only if the keys were moving it).
        if tab {
            self.top_until = tx.clock() + TOP_HOLD_SECS;
        }
        if again {
            tx.scroll_to_instant(list::KEY, 0.0, 0.0);
            if let Some(first) = self.mail.list().items().into_iter().next()
                && self.mail.cursor().as_ref() != Some(&first)
            {
                let fx = self.mail.step(Event::Point(first), tx.clock());
                self.run(fx, Some(tx));
            }
        }
        if asks_for && matches!(self.mail.notice(), crate::mail::Notice::Shown { text, .. } if text == crate::words::TARGET_GONE) {
            self.swallow_until = tx.clock() + SWALLOW_SECS;
        }
        self.leave_composer(tx);
        // A field asked for the keys: until it has them, typing goes to it (on_key, poll).
        if let Some(w) = self.wanted_field()
            && Some(w) != wanted
        {
            self.asked = Some((w, 0));
        }
        // Light and dark switch in one frame (from Settings or the command menu): a colour tween
        // between them passes through a mid grey that reads as a flash.
        if self.mail.settings().appearance != appearance {
            tx.color_motion(rune::Spring::NONE);
            tx.instant();
        }
        self.overlay_moved(&before);
        // The list on screen became another page at the press (a place or a split left).
        crate::shell::turn::tend(&self.mail, tx);
        if self.metrics.report
            && let Some(crate::mail::Item::Thread(key)) = self.mail.cursor()
            && was_cursor != self.mail.cursor()
        {
            if let Some((k, at)) = self.metrics.stepped.take() {
                eprintln!("inbox: reader left incomplete {:.1} ms {}", at.elapsed().as_secs_f64() * 1000.0, crate::mail::key_str(&k).len());
            }
            self.metrics.stepped = Some((key.clone(), Instant::now()));
            self.metrics.stage = [None; 3];
            // Complete as the key is handled: the frame it draws shows it.
            if thread::page_complete(&self.mail, &self.html, &key) {
                eprintln!("inbox: reader complete 0.0 ms (in the key's frame)");
                self.metrics.stepped = None;
            }
        }
        if self.metrics.report
            && let Some(key) = self.mail.open_key()
            && was_open.as_ref() != Some(key)
        {
            self.metrics.opened = Some((key.clone(), Instant::now(), false));
            self.metrics.formatted = Some((key.clone(), Instant::now()));
            self.report_reader();
        }
        self.pump();
        if self.mail.open_key().is_some() || was_open.is_some() {
            self.sync_html(false);
        }
        if let Some(key) = self.rest_cursor() {
            tx.scroll_into_view(format!("{}/{key}", list::rows_key(&self.mail)));
        }
        self.sync_notice();
        // A notice that just came is drawn from the next frame (notice_entering).
        if self.notice_entering.is_some() {
            tx.wake_at(tx.clock() + 1.0 / 60.0);
        }
        // A reply opening at a long conversation's foot comes into sight.
        if std::mem::take(&mut self.composer.reveal) {
            self.reveal_composer(tx);
        }
        wake_for_outbox(&self.composer, tx);
        // The command menu keeps its highlighted row in view.
        if let Overlay::Commands { active, .. } = self.mail.overlay() {
            tx.scroll_into_view(commands::active_row_key(&self.mail, *active));
        }
        // Fresh sign-ins count down by the minute and go when they end (mail/signin.rs).
        let wall = inbox_core::time::now_ms();
        if let Some(due) = self.mail.signin_tick(wall) {
            tx.wake_at(tx.clock() + (due - wall).max(250) as f64 / 1000.0);
        }
        // A conversation opened, closed or stepped: its motion goes in this change (shell/turn.rs).
        crate::shell::turn::tend_reader(self, tx);
        self.place_reader(tx);
        // The menu bar and window title follow.
        crate::native::tend(self, tx);
    }
    fn send_quiet(&mut self, event: Event) {
        self.step(event);
    }
    fn reply_edit(&mut self) -> &mut TextEdit {
        &mut self.reply
    }
    fn thread_find(&self) -> &TextEdit {
        static NONE: std::sync::LazyLock<TextEdit> = std::sync::LazyLock::new(|| TextEdit::new(""));
        self.mail.thread_find().map_or(&*NONE, |f| &f.edit)
    }
    fn thread_find_edit(&mut self) -> &mut TextEdit {
        self.mail.thread_find_edit()
    }
    fn query_edit(&mut self) -> &mut TextEdit {
        &mut self.query
    }
    fn visible_rows(&mut self, range: std::ops::Range<usize>) {
        self.mail.set_visible(range);
        self.pump();
    }
    fn accounts(&self) -> &Accounts {
        &self.accounts
    }
    fn mac(&self) -> crate::native::MacState {
        crate::native::mac_state(self)
    }
    fn send_when_read(&mut self, key: inbox_api::Key, event: Event, tx: &mut Tx) {
        self.when_read = Some((key, event, Instant::now()));
        self.read_now(tx);
    }
    fn set_mac(&mut self, change: crate::native::MacChange, tx: &mut Tx) {
        crate::native::mac_change(self, change, tx);
    }
    fn remote_act(&mut self, act: crate::remote::Act, tx: &mut Tx) {
        #[cfg(target_arch = "wasm32")]
        if act == crate::remote::Act::SignOut {
            self.composer.save_if_dirty();
            return crate::web::sign_out();
        }
        let wake = self.wake_up();
        if let Some(t) = self.remote.act(act, &self.profile.path, &wake) {
            tx.copy(t);
        }
        tx.wake_after(Duration::from_secs(1));
        self.accounts.revision += 1;
    }
    fn servers_act(&mut self, act: crate::servers::Act, tx: &mut Tx) {
        use crate::servers::Act;
        match &act {
            Act::SignIn(account) => {
                let name = self.account_name(account);
                if self.accounts.form.busy() { return; }
                if let Some(engine) = self.engine.as_mut() { engine.sign_in_here(true); }
                return self.account(Action::SignInAgain(name), tx);
            }
            #[cfg(not(target_arch = "wasm32"))]
            Act::NotNow(account) => {
                if let Some(links) = self.engine.as_ref().and_then(Mailer::links) {
                    links.decline(account);
                }
                self.accounts.sign_in_too.remove(account);
            }
            Act::Join => tx.focus_when_shown("invite-field", true),
            Act::Rename => tx.focus_when_shown("mac-name-field", true),
            _ => {}
        }
        let wake = self.wake_up();
        if let Some(t) = self.servers.act(act, &self.profile.path, &wake) {
            tx.copy(t);
        }
        tx.wake_after(Duration::from_millis(700));
        self.accounts.revision += 1;
    }
    fn invite_edit(&mut self) -> &mut TextEdit {
        &mut self.servers.field
    }
    fn mac_name_edit(&mut self) -> &mut TextEdit {
        self.servers.renaming.get_or_insert_with(|| TextEdit::new(""))
    }
    fn remote_back(&mut self) -> bool {
        // An account's own page goes back to the list (Escape there, or its Back).
        if let Some(account) = self.accounts.detail.take()
            && self.mail.directory().account(&account).is_some()
        {
            self.accounts.confirm = None;
            self.accounts.renaming = None;
            self.focus_next = Some(format!("account-row-{account}"));
            self.accounts.revision += 1;
            return true;
        }
        if self.remote.page && self.servers.back() {
            self.accounts.revision += 1;
            return true;
        }
        let left = self.remote.back();
        if left {
            let wake = self.wake_up();
            self.servers.leave(&self.profile.path, &wake);
        }
        if left {
            self.accounts.revision += 1;
        }
        left
    }
    fn rename_edit(&mut self) -> &mut TextEdit {
        &mut self.accounts.renaming.get_or_insert_with(|| (String::new(), TextEdit::new(""))).1
    }
    fn client_rename_edit(&mut self) -> &mut TextEdit {
        &mut self.accounts.client_renaming.get_or_insert_with(|| (String::new(), TextEdit::new(""))).1
    }
    fn form_edit(&mut self, field: Field) -> &mut TextEdit {
        self.accounts.form.edit(field)
    }
    fn account(&mut self, action: Action, tx: &mut Tx) {
        // "Copied" says the last thing done: any other action ends it.
        if !matches!(action, Action::CopyClientId(_) | Action::CopyLink(_)) && self.accounts.copied.take().is_some() {
            self.accounts.revision += 1;
        }
        match action {
            Action::Open => return self.send(Event::AddAccount, tx),
            Action::Continue => {
                // Return in the field of an address no step can add: it stays (the button there
                // is Use another address).
                if self.accounts.form.step == crate::accounts::Step::Address && crate::accounts::no_way_in(&self.accounts.form) {
                    return;
                }
                self.accounts.form.unfinished = None;
                self.continue_from_address();
            }
            Action::OwnFromAddress => {
                self.accounts.form.unfinished = None;
                self.continue_from_address();
                self.accounts.form.ms_own = true;
                self.run(vec![crate::mail::Effect::FocusKey("account-field-client-id".to_owned())], Some(tx));
            }
            // The address step's suggestion: the provider's own domain, and the sheet knows the
            // address as it does once it's typed (the keys back in the field).
            Action::OtherAddress => {
                self.accounts.form.address.replace_text(String::new());
                self.account(Action::Edited(Field::Address), tx);
                self.run(vec![crate::mail::Effect::FocusKey("account-field-address".to_owned())], Some(tx));
            }
            Action::FixDomain(domain) => {
                let address = self.accounts.form.address.text.trim().to_owned();
                if let Some((local, _)) = address.rsplit_once('@') {
                    self.accounts.form.address.replace_text(format!("{local}@{domain}"));
                    self.account(Action::Edited(Field::Address), tx);
                    self.run(vec![crate::mail::Effect::FocusKey("account-field-address".to_owned())], Some(tx));
                }
            }
            // The password step after a lookup that ran out of time: looked up again, none of
            // the old answer kept.
            Action::LookAgain => {
                let f = &mut self.accounts.form;
                if f.busy() {
                    return;
                }
                f.step = crate::accounts::Step::Address;
                f.status = Status::Editing;
                f.peeked = None;
                f.lookup = None;
                f.discovery = None;
                self.continue_from_address();
            }
            Action::Back => {
                let f = &mut self.accounts.form;
                if f.busy() {
                    return;
                }
                f.step = crate::accounts::Step::Address;
                f.status = Status::Editing;
                f.show_server = false;
                f.ways_open = false;
                f.app_page_opened = false;
                f.ways_first = false;
                f.ms_own = false;
                f.forget_secrets();
                f.address.focused = true;
            }
            Action::AppPasswordPage => {
                if let Some(p) = self.accounts.form.app_password().filter(|p| !p.url.is_empty()) {
                    self.sign_in_page = Some(zeroize::Zeroizing::new(p.url.to_owned()));
                }
                self.accounts.form.app_page_opened = true;
                // The paste after the browser lands in the password, not the address.
                self.run(vec![crate::mail::Effect::FocusKey("account-field-password".to_owned())], Some(tx));
            }
            Action::SignIn => self.sign_in(),
            // Backed out: the other ways to connect are there to choose.
            Action::CancelSignIn => {
                self.cancel_sign_in();
                self.accounts.form.ways_open = true;
                self.run(vec![crate::mail::Effect::FocusKey("sign-in".to_owned())], Some(tx));
            }
            // The browser still hands it back by itself if it can.
            Action::PasteInstead => {
                if self.accounts.form.status == Status::Browser {
                    self.accounts.form.status = Status::Paste;
                    tx.focus_when_shown("account-field-redirect", true);
                }
            }
            #[cfg(target_arch = "wasm32")]
            Action::ChooseClientFile => crate::web::pick(),
            #[cfg(not(target_arch = "wasm32"))]
            Action::ChooseClientFile => {
                let options = rune::FileDialogOptions { title: "Choose the client's file".to_owned(), directory: dirs_downloads(), file_name: None, filters: Vec::new() }.filter("JSON", &["json"]);
                tx.open_file(options, |s: &mut App, result: rune::FileDialogResult, tx: &mut Tx| {
                    if let Ok(Some(path)) = result {
                        s.client_file(&path, tx);
                    }
                });
            }
            Action::SubmitRedirect => {
                let form = &mut self.accounts.form;
                if form.status != Status::Paste || form.redirect.text.trim().is_empty() {
                    return;
                }
                let url = Zeroizing::new(form.redirect.text.trim().to_owned());
                form.redirect = TextEdit::new("");
                if let Some(request) = form.request {
                    form.status = Status::Finishing;
                    let _sent = self.submit(Command::GoogleRedirect { request, url }, Pending::Redirect);
                }
            }
            Action::SignInAgain(account) => {
                if self.accounts.form.busy() {
                    return;
                }
                if let Some(a) = self.mail.directory().accounts.iter().find(|a| (a.info.name == account || a.info.id == account) && a.info.kind == "microsoft") {
                    let address = a.info.address.clone().unwrap_or_else(|| a.info.name.clone());
                    let registration = a.microsoft_registration.clone();
                    self.accounts.form = crate::accounts::Form {
                        kind: crate::accounts::Kind::Microsoft, reauth: Some(a.info.name.clone()),
                        reauth_address: Some(address.clone()), ..Default::default()
                    };
                    self.accounts.form.address.replace_text(address);
                    self.send(Event::AddAccount, tx);
                    if registration.as_deref() == Some("Crypt") {
                        self.accounts.ms_app = Some(crate::microsoft::App { client_id: String::new(), tenant: None });
                        self.sign_in();
                    } else {
                        self.accounts.form.request = self.submit(Command::SignInClients, Pending::Client(crate::backend::ClientAsk::MicrosoftAgain));
                        if self.accounts.form.request.is_none() { self.accounts.form.status = Status::Failed(Fault::Closed); }
                    }
                    return;
                }
                let found = self.mail.directory().accounts.iter().find(|a| a.info.name == account || a.info.id == account).map(|a| a.info.clone());
                // An account with a password: the password, nothing of Google's.
                if found.as_ref().is_some_and(|i| i.kind != "google") {
                    let reauth_address = found.and_then(|i| i.address);
                    self.accounts.form = crate::accounts::Form { kind: crate::accounts::Kind::Imap, reauth: Some(account), reauth_address, step: crate::accounts::Step::Password, ..Default::default() };
                    self.send(Event::AddAccount, tx);
                    return;
                }
                // Its own client, named on the step (and listed by "Choose another client").
                self.load_clients();
                let own = self.mail.directory().accounts.iter().find(|a| a.info.name == account || a.info.id == account).and_then(|a| self.accounts.clients.client_of(a)).map(|c| c.id.clone());
                let reauth_address = found.and_then(|i| i.address);
                self.accounts.form = crate::accounts::Form { kind: crate::accounts::Kind::Google, reauth: Some(account), reauth_address, client: own, ..Default::default() };
                self.send(Event::AddAccount, tx);
                self.sign_in();
            }
            Action::SetPassword => self.set_password(),
            Action::Edited(field) => {
                self.accounts.form.edited(field);
                if field == Field::Address {
                    self.retarget(tx);
                }
            }
            Action::SetSecurity(s) => self.accounts.form.set_security(s),
            Action::SetOutSecurity(s) => self.accounts.form.set_out_security(s),
            Action::ToggleServer => self.accounts.form.show_server = !self.accounts.form.show_server,
            // The test's answer, if it comes, is no longer waited for (its request is forgotten).
            Action::CancelTest => {
                if self.accounts.form.status == Status::Testing {
                    self.accounts.form.request = None;
                    self.accounts.form.status = Status::Editing;
                }
            }
            // Add Account: the connection is tested first (Cancel works while it waits; nothing
            // is kept), then added at once (the engine reuses the tested connection).
            Action::Add => self.prepare_imap(),
            Action::Sync(account) => {
                if self.submit(Command::Sync(account.clone()), Pending::Sync(account.clone())).is_some() {
                    // Still failing once it's done: said again (tend_troubles).
                    self.retried.retain(|(a, _)| *a != account);
                    self.retried.push((account.clone(), None));
                    self.accounts.busy.push(account);
                }
            }
            Action::AskRemove(account) => {
                // The message being written goes too where no other account can take it on.
                let d = self.composer.draft.as_ref().filter(|d| d.account == account && !d.is_empty());
                self.accounts.confirm_writing = d.is_some() && self.other_account(&account).is_none();
                self.accounts.confirm = Some(account);
            }
            Action::StartRename(account) => {
                let name = self.mail.directory().account(&account).map(|a| a.info.name.clone()).unwrap_or_default();
                let mut edit = TextEdit::new(name.clone());
                edit.set_selection(0, name.len());
                edit.focused = true;
                self.accounts.renaming = Some((account, edit));
                tx.focus_when_shown("rename-field", false);
            }
            Action::Rename => {
                if let Some((account, edit)) = self.accounts.renaming.take() {
                    let name = edit.text.trim().to_owned();
                    let current = self.mail.directory().account(&account).map(|a| a.info.name.clone());
                    if !name.is_empty() && current.as_deref() != Some(name.as_str()) {
                        let _sent = self.submit(Command::RenameAccount { account, name }, Pending::Rename);
                    }
                }
            }
            Action::CancelRename => self.accounts.renaming = None,
            Action::AllowWrites(account) => self.configure_writes(account, None),
            Action::WritesFolder(role, id) => {
                let account = self.accounts.writes.as_ref().map(|w| w.account.clone()).unwrap_or_default();
                self.configure_writes(account, Some((role, id)));
            }
            Action::AllowNow(account) if self.mail.directory().account(&account).is_some_and(|a| a.info.kind != "google") => self.allow_changes(account),
            Action::AllowNow(account) => {
                self.accounts.form = crate::accounts::Form { kind: crate::accounts::Kind::Google, modify: Some(account), ..Default::default() };
                self.accounts.revision += 1;
                self.sign_in();
            }
            Action::AdoptNow(account) => {
                // macOS may ask about the account's sign-in once (Always Allow: never again).
                if !self.accounts.adopting.contains(&account) && self.submit(Command::AdoptClientNow { account: account.clone() }, Pending::Adopt(account.clone())).is_some() {
                    self.accounts.adopting.push(account);
                    self.accounts.adopt_failed = None;
                }
            }
            Action::SaveClient => self.save_client(),
            Action::ClientMore(id) => {
                let open = self.accounts.client_more.as_deref() != Some(id.as_str());
                self.accounts.client_more = open.then(|| id.clone());
                // The button that had the keys goes as the actions show: the keys to the first of
                // them, never back to the sheet's top (Tabs from there reached an account's Remove).
                if open {
                    let first = if self.accounts.clients.whole_id(&id).is_some() { format!("copy-client-{id}") } else { format!("rename-client-{id}") };
                    tx.focus_when_shown(first, true);
                }
            }
            Action::CopyClientId(id) => {
                // The whole ID (an administrator trusts a client by it), where this app has it.
                let Some(whole) = self.accounts.clients.whole_id(&id).map(str::to_owned) else { return };
                tx.copy(whole);
                self.accounts.copied = Some(id);
                self.accounts.revision += 1;
                return;
            }
            Action::ChooseClientFor(name) => {
                // Signing it in again, the client list open on the step and nothing started: the
                // person picks, then signs in.
                if self.accounts.form.busy() {
                    return;
                }
                self.load_clients();
                let own = self.mail.directory().accounts.iter().find(|a| a.info.name == name || a.info.id == name).and_then(|a| self.accounts.clients.client_of(a)).map(|c| c.id.clone());
                let first_other = self.accounts.clients.list.iter().find(|c| Some(&c.id) != own.as_ref()).map(|c| c.id.clone());
                let reauth_address = self.mail.directory().accounts.iter().find(|a| a.info.name == name || a.info.id == name).and_then(|a| a.info.address.clone());
                self.accounts.form = crate::accounts::Form { kind: crate::accounts::Kind::Google, reauth: Some(name), reauth_address, client: own, ways_open: true, ..Default::default() };
                self.send(Event::AddAccount, tx);
                // The keys on the first other client: Space picks it, Return signs in with it.
                let key = first_other.map_or("way-client".to_owned(), |id| format!("use-client-{id}"));
                self.run(vec![crate::mail::Effect::FocusKey(key)], Some(tx));
                return;
            }
            Action::OpenConsole(url) => self.run(vec![crate::mail::Effect::OpenUrl(url)], Some(tx)),
            Action::CopyLink(url) => {
                tx.copy(url.clone());
                self.accounts.copied = Some(url);
                self.accounts.revision += 1;
                return;
            }
            Action::Ways => self.accounts.form.ways_open = true,
            // The address step's other ways: on to its step with them shown, and no browser.
            Action::WaysFirst => {
                self.accounts.form.ways_first = true;
                self.accounts.form.unfinished = None;
                self.continue_from_address();
                // Nothing opens by itself with the ways chosen; an address that didn't go on (not
                // complete, already here) doesn't keep the choice for a later Continue.
                let f = &mut self.accounts.form;
                f.go_on = false;
                if f.step == crate::accounts::Step::Address && f.status != Status::Looking {
                    f.ways_first = false;
                }
            }
            // A registration of the person's own: its form, with the keys in the ID.
            Action::OwnMicrosoft => {
                self.accounts.form.ms_own = true;
                self.run(vec![crate::mail::Effect::FocusKey("account-field-client-id".to_owned())], Some(tx));
            }
            Action::PickClient(id) => {
                let f = &mut self.accounts.form;
                if f.busy() {
                    return;
                }
                f.kind = crate::accounts::Kind::Google;
                f.step = crate::accounts::Step::Google;
                f.client = Some(id);
                f.ways_open = false;
                f.status = Status::Editing;
                f.forget_secrets();
                self.check_google();
                self.run(vec![crate::mail::Effect::FocusKey("sign-in".to_owned())], Some(tx));
            }
            Action::UseMicrosoft => {
                let f = &mut self.accounts.form;
                let Some(app) = crate::microsoft::built_in_for(f.address.text.trim()).filter(|_| !f.busy()) else { return };
                f.step = crate::accounts::Step::Google;
                f.ways_open = false;
                f.status = Status::Editing;
                self.accounts.ms_app = Some(app);
                self.run(vec![crate::mail::Effect::FocusKey("sign-in".to_owned())], Some(tx));
            }
            Action::UsePassword => {
                // From the wait on the browser (its own link there): that sign-in is called off first.
                if self.accounts.form.signing_in() {
                    self.cancel_sign_in();
                }
                if !self.accounts.form.busy() {
                    self.accounts.form.use_password();
                }
            }
            Action::NewClient => {
                let f = &mut self.accounts.form;
                if f.busy() {
                    return;
                }
                if f.kind != crate::accounts::Kind::Microsoft {
                    f.kind = crate::accounts::Kind::Google;
                }
                f.step = crate::accounts::Step::Client;
                f.ways_open = false;
                f.status = Status::Editing;
                f.forget_secrets();
                self.run(vec![crate::mail::Effect::FocusKey("account-field-client-id".to_owned())], Some(tx));
            }
            Action::StartClientRename(id) => {
                let name = self.accounts.clients.name_of(&id).unwrap_or_default().to_owned();
                let mut edit = rune::TextEdit::new(&name);
                edit.focused = true;
                self.accounts.client_renaming = Some((id, edit));
                self.accounts.client_refused = None;
                self.accounts.client_rename_problem = None;
            }
            Action::ClientRename => {
                // The engine's rules said before it's asked (7R3): the field stays, with why.
                let why = self.accounts.client_renaming.as_ref().and_then(|(id, edit)| {
                    let n = edit.text.trim();
                    if n.is_empty() {
                        Some(crate::words::CLIENT_NAME_EMPTY)
                    } else if n.chars().count() > 100 {
                        Some(crate::words::CLIENT_NAME_LONG)
                    } else if self.accounts.clients.list.iter().any(|c| c.id != *id && c.name.eq_ignore_ascii_case(n)) {
                        Some(crate::words::CLIENT_NAME_TAKEN)
                    } else {
                        None
                    }
                });
                self.accounts.client_rename_problem = why;
                if why.is_none()
                    && let Some((id, edit)) = self.accounts.client_renaming.clone()
                {
                    let unchanged = self.accounts.clients.name_of(&id).is_some_and(|n| n == edit.text.trim());
                    // The field stays until the engine answers: a refusal is said under it.
                    if unchanged || self.submit(Command::RenameGoogleClient { client: id, name: edit.text.trim().to_owned() }, Pending::Client(crate::backend::ClientAsk::Rename)).is_none() {
                        self.accounts.client_renaming = None;
                    }
                }
            }
            Action::CancelClientRename => {
                self.accounts.client_renaming = None;
                self.accounts.client_rename_problem = None;
            }
            Action::RemoveClient(id) => {
                let _sent = self.submit(Command::RemoveGoogleClient { client: id.clone() }, Pending::Client(crate::backend::ClientAsk::Remove(id)));
            }
            Action::KeepOther => {
                // Kept: the engine adds it, and the add goes on as any does.
                if let Some((request, _, _)) = self.accounts.other.take() {
                    match self.submit(Command::KeepSignIn { request }, Pending::Add) {
                        Some(id) => {
                            self.accounts.form.request = Some(id);
                            self.accounts.form.status = Status::Adding;
                        }
                        None => self.accounts.form.status = Status::Failed(Fault::Full),
                    }
                }
            }
            Action::SignInAgainForTyped => {
                // Not that one: it's let go, and the sign-in starts again for the address typed,
                // with the same client.
                if let Some((request, _, asked)) = self.accounts.other.take() {
                    let _sent = self.submit(Command::CancelGoogle { request }, Pending::Redirect);
                    let f = &mut self.accounts.form;
                    f.address.text = asked;
                    f.step = crate::accounts::Step::Google;
                    f.status = Status::Editing;
                }
                self.accounts.revision += 1;
                self.sign_in();
            }
            Action::NotNow => {
                self.accounts.allowing = None;
                self.accounts.writes = None;
                self.close_form();
                self.focus_list_after_add();
            }
            Action::OpenAgain => {
                self.cancel_sign_in();
                self.accounts.browser_late = false;
                self.sign_in();
            }
            Action::TypingEnd => self.accounts.typing = None,
            Action::Typed { text, form } => {
                use crate::accounts::Typing;
                // In the add account form, into its first field (where it was going); in
                // Settings' accounts (or Google's step), nowhere: then a Return ends the word, and
                // the next one presses the button.
                let field = form
                    .then(|| match self.accounts.form.step {
                        crate::accounts::Step::Address => Some(Field::Address),
                        crate::accounts::Step::Password => Some(Field::Password),
                        crate::accounts::Step::Client => Some(Field::ClientId),
                        crate::accounts::Step::Google => None,
                    })
                    .flatten();
                self.accounts.typing = match field {
                    Some(f) => Some(Typing::Field(f, 0)),
                    // A Return, or a Space after the letters, ends the word: the next presses.
                    None if text.is_none() || text.as_deref() == Some(" ") => None,
                    None => tx.focused().map(|k| Typing::On(k.to_owned())),
                };
                if let Some(field) = field {
                    let f = &mut self.accounts.form;
                    let e = f.edit(field);
                    e.focused = true;
                    let end = e.text.len();
                    e.set_selection(end, end);
                    e.insert(text.as_deref().unwrap_or(""));
                    f.edited(field);
                    self.accounts.revision += 1;
                }
            }
            Action::SetRole { account, role, mailbox } => {
                let _ = self.submit(Command::SetMailboxRole { account, role: role.to_owned(), mailbox }, Pending::Role);
            }
            Action::CancelRemove => self.accounts.confirm = None,
            Action::OpenDetail(account) => {
                self.accounts.detail = Some(account);
                self.accounts.confirm = None;
                self.accounts.renaming = None;
                // The keys go to the page's way back, so Return and Space don't arm anything on it.
                tx.focus_when_shown("settings-back", false);
            }
            Action::CloseDetail => {
                if let Some(account) = self.accounts.detail.take() {
                    self.accounts.confirm = None;
                    self.accounts.renaming = None;
                    tx.focus_when_shown(format!("account-row-{account}"), true);
                }
            }
            Action::ToggleAdvanced => {
                self.accounts.advanced = !self.accounts.advanced;
                if self.accounts.advanced {
                    tx.scroll_into_view("advanced");
                }
            }
            // Confirmed: it happens in 8 s, and Undo on the row takes it back until then.
            Action::Remove(account) => {
                self.accounts.confirm = None;
                self.accounts.held_remove = Some((account.clone(), Instant::now()));
                tx.wake_at(tx.clock() + REMOVE_HOLD_SECS + 0.05);
                // Said outside Settings too, with its Undo (a notice waits for the sheet to close).
                let name = self.account_name(&account);
                let fx = self.mail.compose_notice(NoticeKind::Deleted, crate::words::fill("Removing {account}", &[("account", &name)]), None, UndoRef::Removal, REMOVE_HOLD_SECS, tx.clock());
                self.run(fx, Some(tx));
            }
            Action::UndoRemove => {
                self.accounts.held_remove = None;
                self.mail.removal_over();
            }
        }
        self.accounts.revision += 1;
    }
    fn agents_act(&mut self, act: crate::agents::Act, tx: &mut Tx) {
        let wake = self.wake_up();
        if let Some(t) = self.agents.act(act, &self.profile.path, &wake) {
            tx.copy(t);
        }
        tx.wake_after(Duration::from_secs(1));
        self.accounts.revision += 1;
    }
}

impl Drop for App {
    fn drop(&mut self) {
        for path in self.opened_files.borrow().iter() {
            let _removed = std::fs::remove_file(path);
        }
        if let Some(e) = self.take_engine() {
            if self.profile.disposable {
                // A throwaway profile goes once the engine has let it go.
                e.join();
                let _removed = std::fs::remove_dir_all(&self.profile.path);
            } else {
                e.shutdown();
            }
        }
    }
}

/// How long a restored cursor's row may take to come with its list.
const RESTORE_CURSOR: Duration = Duration::from_millis(700);
/// How long the service may be away before the window says so.
const LINK_QUIET: Duration = Duration::from_secs(3);
/// How long a service that can't be started again is waited for.
const LINK_GIVE_UP: Duration = Duration::from_secs(20);

/// A text field the app can give the keys to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wanted {
    Compose(ComposeField),
    Reply,
    Find,
    Query,
    Form(Field),
    Rename,
}

/// The conversation gliding to a reply opening at its end (Superhuman's: about 208 ms).
const REPLY_SCROLL: rune::Spring = rune::Spring::new(0.21, 0.0);
/// Past any conversation's end: a scroll offset clamps to the content's end.
const END_OF_PAGE: f32 = 1.0e7;

/// A message's notice past its hold (`App::tend_send_notice`): "Sending…" stays up this long
/// for the server to take it; "Sent" and "Undone" this long, a moment to be read.
const SENDING_SECS: f64 = 8.0;
const SENDING_MAX: f64 = 60.0;
const SENT_SECS: f64 = 2.5;
const UNDONE_SECS: f64 = 2.5;

/// Said by Send while a forward's files haven't come (4W4); gone once they're listed (5N1).
const FILES_COMING: &str = "The forwarded message's files are still coming. Send again when they're listed.";

/// How long a mailbox's list holds its top while its first pages land (B5: as later pages were
/// measured, the virtual rows could glide a just-opened list 1,500 pt down).
const TOP_HOLD_SECS: f64 = 0.6;
/// How long the letters after a refused field-opening command are swallowed, at most (4W3).
const SWALLOW_SECS: f64 = 0.8;
/// How long a confirmed account removal waits, Undo in reach, before it happens.
const REMOVE_HOLD_SECS: f64 = 8.0;

impl App {
    /// A letter command that can't run where the keys are: one line why when it would have
    /// opened a field, and the typing after it goes nowhere.
    fn refused(&mut self, key: inbox_core::Hotkey, tx: &mut Tx) {
        let now = tx.clock();
        // Over Settings or another sheet the letters were never meant for the mailbox behind it:
        // nothing to explain ("a" in Settings isn't a refused Reply all), nothing swallowed.
        if *self.mail.overlay() != Overlay::None {
            return;
        }
        // A new message covers the list: the letters weren't meant for the row behind it.
        if self.mail.composing_new() {
            return;
        }
        let anything = self.mail.open_key().is_some() || self.mail.cursor().is_some();
        // V on a Gmail conversation: Gmail has labels where other mail has folders.
        let here = self.mail.open_key().cloned().or_else(|| match self.mail.cursor() {
            Some(crate::mail::Item::Thread(k)) => Some(k),
            _ => None,
        });
        let gmail = here.as_ref().and_then(|k| self.mail.directory().account(&k.account)).is_some_and(|a| a.info.kind == "google");
        let why = match key.key {
            // Several picked: a reply or a forward is to one conversation (4R1).
            inbox_core::Key::Char('r' | 'a') if self.mail.picking() && !key.primary => Some(if matches!(self.mail.selection(), crate::mail::Selection::Reading { .. }) { "Replies go to one conversation." } else { "Replies go to one conversation. Escape lets the selection go." }),
            inbox_core::Key::Char('f') if self.mail.picking() && !key.primary => Some(if matches!(self.mail.selection(), crate::mail::Selection::Reading { .. }) { "Forward one conversation at a time." } else { "Forward one conversation at a time. Escape lets the selection go." }),
            inbox_core::Key::Char('v') if anything && gmail && !key.primary => Some("Gmail has labels, not folders: L adds or changes one."),
            // No Gmail account: there are only folders, and L files as V does.
            inbox_core::Key::Char('l') if !anything && !key.primary && !self.mail.directory().any_labels() => crate::mail::commands::refused_why(inbox_core::Hotkey::plain(inbox_core::Key::Char('v')), false),
            _ => crate::mail::commands::refused_why(key, anything),
        };
        if let Some(why) = why {
            // The rest of the word meant for the field that didn't open goes nowhere (4W3); only
            // with this line saying why, and only for a key that would have opened a field.
            if opens_field(key) {
                self.swallow_until = now + SWALLOW_SECS;
            }
            let fx = self.mail.compose_notice(NoticeKind::Failed, why.to_owned(), None, UndoRef::None, 3.0, now);
            self.run(fx, Some(tx));
            tx.announce(why, rune::LiveRegion::Polite);
        }
    }

    /// Whether this key is the one that just opened a field: its auto-repeat, or a second press
    /// before it came back up or before the field it opened has the keys (4N7, 4B2, 5W1). It
    /// goes nowhere. Any other key ends the guard; so does a press after both.
    pub(crate) fn blocks_opener(&mut self, ev: &KeyEvent, tx: &Tx) -> bool {
        let Some((c, released)) = self.opener else { return false };
        if matches!(ev.key, rune::Key::Modifier { .. }) {
            return false;
        }
        let same = !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt && typed(ev).is_some_and(|t| t.chars().eq(std::iter::once(c)));
        if same && (tx.key_repeat() || !released || self.asked.is_some()) {
            return true;
        }
        self.opener = None;
        false
    }

    /// The text field that wants the keys: the one whose edit is marked focused.
    fn wanted_field(&self) -> Option<Wanted> {
        let c = &self.composer;
        // Only a field on screen.
        if c.draft.is_some() && self.composer_in_sight() {
            for f in [ComposeField::To, ComposeField::Cc, ComposeField::Bcc, ComposeField::Subject, ComposeField::Body, ComposeField::Quote] {
                if c.edit_ref(f).focused {
                    return Some(Wanted::Compose(f));
                }
            }
        }
        if self.reply.focused {
            return Some(Wanted::Reply);
        }
        if self.find.focused && self.mail.finder().is_some() && self.mail.list_shown() {
            return Some(Wanted::Find);
        }
        if self.query.focused && matches!(self.mail.overlay(), Overlay::Commands { .. }) {
            return Some(Wanted::Query);
        }
        if matches!(self.mail.overlay(), Overlay::AddAccount { .. }) {
            let form = &self.accounts.form;
            for (f, e) in [(Field::Name, &form.name), (Field::Address, &form.address), (Field::Server, &form.server), (Field::Port, &form.port), (Field::Username, &form.username), (Field::OutServer, &form.out_server), (Field::OutPort, &form.out_port), (Field::Password, &form.password), (Field::Redirect, &form.redirect)] {
                if e.focused {
                    return Some(Wanted::Form(f));
                }
            }
        }
        self.accounts.renaming.as_ref().filter(|(_, e)| e.focused).map(|_| Wanted::Rename)
    }

    /// Typing that arrived before its field had the keys: into the field, as if typed there.
    fn type_into(&mut self, w: Wanted, text: &str, tx: &mut Tx) {
        match w {
            Wanted::Compose(f) => {
                self.composer.edit(f).insert(text);
                self.compose_edited(f, tx);
            }
            Wanted::Reply => self.reply.insert(text),
            Wanted::Find => {
                self.find.insert(text);
                let q = self.find.text.clone();
                self.send(Event::FindQuery(q), tx);
            }
            Wanted::Query => {
                self.query.insert(text);
                let q = self.query.text.clone();
                self.send(Event::CommandQuery(q), tx);
            }
            Wanted::Form(f) => self.accounts.form.edit(f).insert(text),
            Wanted::Rename => {
                if let Some((_, e)) = &mut self.accounts.renaming {
                    e.insert(text);
                }
            }
        }
        self.composer.revision += 1;
        self.accounts.revision += 1;
    }
}

/// What a key types, if it types (no Command or Control): letters, digits, punctuation, space.
fn typed(ev: &KeyEvent) -> Option<&str> {
    match &ev.key {
        rune::Key::Text(t) if !ev.mods.cmd && !ev.mods.ctrl && !t.is_empty() => Some(t.as_str()),
        _ => None,
    }
}

/// The text fields whose typing keys stay theirs.
pub(crate) fn typing(tx: &Tx) -> bool {
    matches!(tx.focused(), Some(k) if k.ends_with(thread::REPLY_KEY) || k.ends_with(commands::INPUT_KEY) || k.ends_with(crate::shell::places::FIND_KEY) || k.ends_with(thread::FIND_FIELD_KEY) || k.contains("account-field") || k == "rename-field" || crate::parts::compose::is_field(k))
}

/// A file or picture dropped anywhere in the window (the root's handler; the composer's own
/// catches drops on it first): the files join the open draft, or with none open a new message
/// starts with them.
pub(crate) fn dropped_files(s: &mut App, files: &[std::path::PathBuf], tx: &mut Tx) {
    // While an account is being added it's for that: the client's downloaded file on its step,
    // and nothing of a message.
    if s.adding_account() {
        if s.wants_client_file()
            && let Some(path) = files.first()
        {
            s.client_file(path, tx);
        }
        return;
    }
    if s.composer.draft.is_none() {
        s.send(Event::Compose(crate::compose::Mode::New), tx);
    }
    s.compose_attach(files, tx);
}

/// Tab and Shift-Tab go round the search place while it's open (field, scope, Close, the
/// results, the filter chips, and round again), so the keys never slip from a query onto the
/// sidebar or the reader unnoticed; Escape leaves it. Called by the field's keys and the chips'
/// row (shell/column.rs). True when it took the key.
pub(crate) fn search_cycle(s: &mut App, ev: &KeyEvent, tx: &mut Tx) -> bool {
    // A composition in the search field: its keys are the input method's (no result opened, no
    // suggestion taken, no Tab out).
    if s.find.is_composing() {
        return true;
    }
    // "/" held, or pressed twice, opened search: it doesn't type a slash there; a held
    // Return opens one result, a held Escape closes one thing (4B2).
    if s.blocks_opener(ev, tx) || (tx.key_repeat() && matches!(ev.key, rune::Key::Enter | rune::Key::Escape)) {
        return true;
    }
    if ev.key != rune::Key::Tab || ev.mods.cmd || ev.mods.ctrl || ev.mods.alt || s.mail.finder().is_none() {
        return false;
    }
    // The filters' last control, not From…: Date and Files after it were out of reach.
    let last = crate::shell::places::last_filter();
    match (tx.focused(), ev.mods.shift) {
        (Some(k), false) if k == last => {
            s.find.focused = true;
            true
        }
        (Some(k), true) if k == crate::shell::places::FIND_KEY => {
            s.find.focused = false;
            tx.focus(last, true);
            true
        }
        _ => false,
    }
}

/// Who has the keys: a text field (it types them), the composer (any of its controls: tokens,
/// Cc Bcc, From, the quote control, Send, Discard, suggestions), or the app's own commands (the
/// list, the reader, an overlay's keys). The one place this is decided; `on_key` acts on it.
enum Holder {
    Field,
    /// The composer, and the field a letter typed there belongs in.
    Composer(Option<ComposeField>),
    /// The search place's controls (its scope and Close): letters go to its field.
    Search,
    App,
}

/// Whether the list and the reader have the keys (`holder` says App): the menu bar's single-key
/// items act only then (`native::menu`).
pub(crate) fn app_has_keys(s: &App, tx: &Tx) -> bool {
    matches!(holder(s, tx), Holder::App)
}

fn holder(s: &App, tx: &Tx) -> Holder {
    let moving = s.composer.draft.is_some() && s.composer.moving.is_some();
    match tx.focused() {
        _ if typing(tx) => Holder::Field,
        Some(k) if s.composer.draft.is_some() && crate::parts::compose::holds(k) => Holder::Composer(crate::parts::compose::field_near(k)),
        // Between a key that moves the keyboard to a composer field and the frame that gives it
        // to the field, nothing has focus: the keys are still the composer's, for that field.
        None if s.composer.draft.is_some() && matches!(s.wanted_field(), Some(Wanted::Compose(_))) => match s.wanted_field() {
            Some(Wanted::Compose(f)) => Holder::Composer(Some(f)),
            _ => Holder::App,
        },
        // Or to one of its controls (Shift-Tab round to Discard, a recipient selected).
        None if moving => Holder::Composer(None),
        Some(k) if (k.starts_with("find-") || k.starts_with("chip-")) && s.mail.finder().is_some() => Holder::Search,
        // The search place with nothing found: the list beside it shows no match, so its
        // keys (Return there moves them to it) act on nothing, rather than on the mailbox
        // behind the search.
        k if s.mail.finder().is_some_and(|f| f.hits.is_empty()) && k.is_none_or(|k| k == list::KEY) => Holder::Search,
        // A press on the composer's empty space, or on the conversation behind it (its page, a
        // formatted message's view), took the keys off every control while the composer holds
        // the person's words (73): they stay the
        // composer's, the message's, so the next sentence is never run as commands. Escape,
        // Discard, Send, ⌘ chords and opening something on purpose (a row, a mailbox) still act.
        k if s.composer.draft.as_ref().is_some_and(|d| !d.is_empty() || s.composer.has_words()) && k.is_none_or(|k| k == "reader" || k == thread::KEY || k.starts_with("conversation-") || k == crate::parts::compose::SCROLL_KEY || k == "new-message" || k.starts_with("html-")) => {
            Holder::Composer(Some(ComposeField::Body))
        }
        // Or on the list beside it where no row is (a day's heading, the space under the rows),
        // by pointer: the list has focus, but nothing was opened. A press on another row opens it
        // (the reply closes, and this no longer holds); the list reached by keyboard acts.
        Some(k) if k == list::KEY && !tx.focus_visible() && *s.mail.reply() != crate::mail::Reply::Closed && s.composer.draft.as_ref().is_some_and(|d| !d.is_empty() || s.composer.has_words()) => {
            Holder::Composer(Some(ComposeField::Body))
        }
        _ => Holder::App,
    }
}

/// Keys the focused control passed on, or every key while nothing has focus.
pub(crate) fn on_key(s: &mut App, ev: &KeyEvent, tx: &mut Tx) -> bool {
    // The key that just opened a field doesn't type into it (4N7, 4B2): held, or pressed twice.
    if s.blocks_opener(ev, tx) {
        return true;
    }
    // F6: the keys to the notice's button (Try again, Next…; Undo has Z too), and back.
    if ev.key == rune::Key::Function(6) && !(ev.mods.cmd || ev.mods.alt || ev.mods.ctrl || ev.mods.shift) {
        if tx.focused().is_some_and(|f| f.contains(crate::parts::notice::LAYER)) {
            tx.focus(list::KEY, false);
            return true;
        }
        if let Some(key) = crate::parts::notice::action_key(&s.mail) {
            tx.focus(key, true);
            return true;
        }
    }
    #[cfg(all(not(target_os = "macos"), not(target_arch = "wasm32")))]
    if crate::native::on_ctrl_chord(s, ev, tx) {
        return true;
    }
    // Inside the composer no key of the list's or the reader's acts: ⌥⌘C or ⇧⌘C (B for Bcc)
    // open the copy fields, a letter goes to the field it belongs in (or nowhere), and of the
    // rest only Escape and ⌘ chords (Send, the command menu, Settings) go on.
    if let Holder::Search = holder(s, tx) {
        if let Some(text) = typed(ev) {
            s.find.focused = true;
            let end = s.find.text.len();
            s.find.set_selection(end, end);
            s.type_into(Wanted::Find, text, tx);
            return true;
        }
        if !(ev.mods.cmd || ev.key == rune::Key::Escape) {
            return true;
        }
    }
    if let Holder::Composer(near) = holder(s, tx) {
        if (ev.mods.alt || ev.mods.shift) && (ev.is_command('c') || ev.is_command('b')) {
            crate::parts::compose::show_cc::<App>(s, if ev.is_command('c') { ComposeField::Cc } else { ComposeField::Bcc }, tx);
            return true;
        }
        if ev.mods.shift && ev.is_command('a') {
            crate::parts::compose::attach_dialog::<App>(s, tx);
            return true;
        }
        // Escape closes the innermost thing: an open From list alone.
        if ev.key == rune::Key::Escape && s.composer.from_open {
            s.composer.from_open = false;
            s.composer.revision += 1;
            return true;
        }
        if let Some(text) = typed(ev) {
            // A reply has no Subject field: the From button's letters go to the message.
            let near = match near {
                Some(ComposeField::Subject) if s.composer.draft.as_ref().is_some_and(|d| !matches!(d.mode, crate::compose::Mode::New | crate::compose::Mode::Forward)) => Some(ComposeField::Body),
                n => n,
            };
            if let Some(f) = near {
                if matches!(f, ComposeField::Cc | ComposeField::Bcc) {
                    crate::parts::compose::show_cc::<App>(s, f, tx);
                } else {
                    s.composer.focus(f);
                }
                // At the end of what's written: in the message, above an untouched signature.
                let end = if f == ComposeField::Body { s.composer.words_end() } else { s.composer.edit_ref(f).text.len() };
                s.composer.edit(f).set_selection(end, end);
                s.type_into(Wanted::Compose(f), text, tx);
                // Typed on a control, not a field: the keys are moving to the field, and the
                // composer keeps them meanwhile (holder()); a space right after is typing.
                if tx.focused().is_some_and(|k| !crate::parts::compose::is_field(k)) {
                    s.composer.typed = true;
                    s.composer.moving = Some(0);
                }
            }
            return true;
        }
        if !(ev.mods.cmd || ev.key == rune::Key::Escape) {
            return true;
        }
    }
    // Keyboard layouts (round 8): on a layout with no Latin letters (Russian, Greek, Hebrew,
    // Arabic…) a letter is the command its key sits on (the key marked E archives); "#" or "/"
    // typed with Option (⌥3 on a British Mac) is the command it types. Latin layouts (AZERTY,
    // QWERTZ, Dvorak) follow the character, as the keys' hints show it.
    let mapped = if typing(tx) { None } else { layout_key(ev, tx) };
    let ev = mapped.as_ref().unwrap_or(ev);
    // A held key acts once (4B2): the OS's auto-repeat moves (J, K, the arrows, N, P, Shift-J/K
    // extending a range) but never archives, deletes, stars, marks, labels, moves, sends,
    // discards, replies, composes, opens, undoes, redoes or selects again. Typing's repeats are
    // the fields' and the composer's, above.
    if tx.key_repeat() && !typing(tx) && !keys::hotkey(ev).is_some_and(moves) {
        return true;
    }
    // A held moving key steps without reading what it passes (5B1).
    if let Some(due) = s.mail.set_key_repeat(tx.key_repeat(), tx.clock()) {
        tx.wake_at(due);
    }
    // From the key that asks for a text field (R, A, F, C, /, Cmd-K, a click on Compose) until
    // that field has the keys, typing goes into it, never to single-letter commands (`asked`,
    // ended in poll by state, not a clock: a closed surface holds nothing). When a writing
    // command couldn't open its field (its notice says why), its word's letters are swallowed
    // for a moment rather than archiving or starring.
    if !typing(tx) && let Some(text) = typed(ev) {
        let now = tx.clock();
        if let Some((w, _)) = s.asked {
            if s.wanted_field() == Some(w) {
                s.type_into(w, text, tx);
                return true;
            }
            s.asked = None;
        }
        // After a refused L, V, R, A, F or C the person is mid-word (a label's name after L):
        // its letters go nowhere for a moment (4W3). Only plain letters: "/", digits and
        // punctuation act.
        if now < s.swallow_until && !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt && text.chars().all(|c| c.is_alphabetic()) {
            return true;
        }
    }
    // Anything else ends the swallow, and acts.
    if tx.clock() < s.swallow_until && !matches!(ev.key, rune::Key::Modifier { .. }) {
        s.swallow_until = f64::NEG_INFINITY;
    }
    let Some(key) = keys::hotkey(ev) else { return false };
    // In a field only the menu, settings and Escape act; the field types the rest.
    if typing(tx) && !(key.primary || key.key == inbox_core::Key::Escape) {
        return false;
    }
    // A contributed command's key (⇧⌘T too) is the field's while a field has the keys.
    if typing(tx) && crate::contributed::is_key(key) {
        return false;
    }
    let letter = !typing(tx) && crate::mail::commands::is_letter_command(key);
    // A key while the drawer waits for the place picked in it (N8): the drawer goes now and the
    // key acts on the list, as it did before the wait (the drawer's own closing keys just close it).
    if s.mail.drawer_wake().is_some() && !matches!(s.mail.event_for_key(key), Some(crate::mail::Event::CloseOverlay)) {
        s.send(crate::mail::Event::CloseOverlay, tx);
        if matches!(s.mail.event_for_key(key), Some(crate::mail::Event::ToggleSwitcher)) {
            return true;
        }
    }
    let Some(event) = s.mail.event_for_key(key) else {
        // A letter command that can't run here: the letters after it mustn't act either.
        if letter {
            s.refused(key, tx);
            return true;
        }
        return false;
    };
    // N and P from a file row or a link: from the message it's in, not the one the reader's
    // cursor last stood on.
    // (A file row says which message it's in itself, from its own key handler.)
    if matches!(event, crate::mail::Event::MessageStep(_))
        && let Some(id) = tx.focused().and_then(|f| s.html.message_for_focus(&s.mail, f))
    {
        s.send(crate::mail::Event::KeysIn(id), tx);
    }
    // A key never acts on a row out of sight: it's brought into view, and the next press acts.
    if let Some(row) = s.mail.out_of_sight(&event, tx.clock()) {
        s.run(vec![crate::mail::Effect::Reveal(row)], Some(tx));
        return true;
    }
    let before = notice_id(&s.mail);
    s.send(event, tx);
    // A letter that opened a field: its repeats and a quick second press don't type there.
    if opens_field(key)
        && s.wanted_field().is_some()
        && let inbox_core::Key::Char(c) = key.key
    {
        s.opener = Some((c, false));
    }
    // One that ran and was refused (its notice says why) stops the typing after it the same way.
    if letter
        && opens_field(key)
        && notice_id(&s.mail) != before
        && matches!(s.mail.notice(), crate::mail::Notice::Shown { kind: crate::mail::NoticeKind::Failed, .. })
    {
        s.swallow_until = tx.clock() + SWALLOW_SECS;
    }
    true
}

/// The opener letter came back up (`App::blocks_opener`): a later press of it is a new one.
pub(crate) fn on_key_up(s: &mut App, ev: &KeyEvent, _tx: &mut Tx) -> bool {
    if let Some((c, false)) = s.opener
        && typed(ev).is_some_and(|t| t.chars().eq(std::iter::once(c)))
    {
        s.opener = Some((c, true));
    }
    false
}

/// At each frame's start, the key holds that wait for focus end by what happened, never by a
/// clock (5W1): a field asked for has the keys, or isn't wanted any more, or two frames went by
/// without it; the composer's keys moving to one of its controls have landed.
fn keys_settle(s: &mut App, tx: &Tx) {
    // Nothing written yet over an untouched signature: a press in the message's empty space
    // puts the caret after the signature (its end is the nearest place); it goes where the words
    // go, above it (86). A press on a signature's line keeps its place, to edit it.
    {
        let we = s.composer.words_end();
        let sig = s.composer.draft.as_ref().map_or(0, |d| d.fields.signature.len());
        let e = s.composer.edit_ref(ComposeField::Body);
        if e.focused && sig > 0 && e.anchor == e.focus && e.focus == e.text.len() && e.text.len() > we && e.text[..we].trim().is_empty() && e.text.ends_with(s.composer.draft.as_ref().map_or("", |d| d.fields.signature.as_str())) {
            s.composer.edit(ComposeField::Body).set_selection(we, we);
            s.composer.revision += 1;
        }
    }
    // Letters typed on the add form's controls: to a field until it has the keys (two frames at
    // most, or the form gone); nowhere on a control until the keys move off it.
    let form_shown = matches!(s.mail.overlay(), Overlay::AddAccount { .. }) || s.mail.directory().none() || matches!(s.mail.overlay(), Overlay::Settings);
    s.accounts.typing = match s.accounts.typing.take() {
        Some(crate::accounts::Typing::Field(f, n)) if form_shown && n < 2 && !tx.focused().is_some_and(|k| k.contains("account-field")) => Some(crate::accounts::Typing::Field(f, n + 1)),
        Some(crate::accounts::Typing::On(k)) if tx.focused() == Some(k.as_str()) => Some(crate::accounts::Typing::On(k)),
        _ => None,
    };
    if let Some((w, n)) = s.asked {
        s.asked = (!typing(tx) && s.wanted_field() == Some(w) && n < 2).then_some((w, n + 1));
    }
    if let Some(n) = s.composer.moving {
        let landed = n >= 1 && tx.focused().is_some();
        if landed || n >= 2 || s.composer.draft.is_none() {
            s.composer.moving = None;
            s.composer.typed = false;
        } else {
            s.composer.moving = Some(n + 1);
        }
    }
}

/// A message's files as a forward's attachments (pictures its HTML shows in place stay with it).
fn forwarded_files(p: &inbox_api::ReaderPage, h: &inbox_api::Header) -> Vec<crate::compose::Attached> {
    h.attachments
        .iter()
        .filter(|a| !a.inline)
        .map(|a| crate::compose::Attached {
            name: a.name.clone(),
            bytes: a.size,
            mime: a.mime.clone(),
            source: crate::compose::Source::Forwarded { account: p.key.account.clone(), thread: p.key.id.clone(), message: h.id.clone(), part: a.id.clone() },
            modified_ms: None,
            engine: None,
            token: None,
        })
        .collect()
}

/// The key as the commands should see it on this layout (`on_key`): None when it's already right.
fn layout_key(ev: &KeyEvent, tx: &Tx) -> Option<KeyEvent> {
    let rune::Key::Text(t) = &ev.key else { return None };
    let mut chars = t.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else { return None };
    if ev.mods.alt && !ev.mods.cmd && matches!(c, '#' | '/') {
        let mut mods = ev.mods;
        mods.alt = false;
        return Some(KeyEvent { key: ev.key.clone(), mods });
    }
    if c.is_alphabetic() && !is_latin(c) {
        // Where the key sits (`KeyE`): the letter it is on a Latin layout.
        let name = format!("{:?}", tx.physical_key()?);
        let l = name.strip_prefix("Key").filter(|s| s.len() == 1)?.chars().next()?.to_ascii_lowercase();
        let l = if ev.mods.shift || c.is_uppercase() { l.to_ascii_uppercase() } else { l };
        return Some(KeyEvent { key: rune::Key::Text(l.to_string()), mods: ev.mods });
    }
    None
}

/// Latin script: Basic Latin to Latin Extended-B, Latin Extended Additional, -C and -D.
fn is_latin(c: char) -> bool {
    (c as u32) < 0x0250 || ('\u{1E00}'..='\u{1EFF}').contains(&c) || ('\u{2C60}'..='\u{2C7F}').contains(&c) || ('\u{A720}'..='\u{A7FF}').contains(&c)
}

/// Letter commands that open a field or a menu with words to type: refused, the word typed
/// after them is swallowed for a moment; run, they don't type into what they opened.
fn opens_field(key: inbox_core::Hotkey) -> bool {
    !key.primary && !key.shift && matches!(key.key, inbox_core::Key::Char('c' | 'r' | 'a' | 'f' | 'h' | 'b' | 'l' | 'v' | '/'))
}

/// Keys whose auto-repeat is honoured: moving the cursor, a range, a message or a tab, in the
/// mailbox, the command menu and the switcher alike.
fn moves(key: inbox_core::Hotkey) -> bool {
    use inbox_core::Key;
    !key.primary && matches!(key.key, Key::Up | Key::Down | Key::Left | Key::Right | Key::Char('j' | 'k' | 'n' | 'p')) && !(key.shift && matches!(key.key, Key::Char('n')))
}

fn notice_id(m: &Mail) -> Option<u64> {
    match m.notice() {
        crate::mail::Notice::Shown { id, .. } => Some(*id),
        crate::mail::Notice::None => None,
    }
}

/// Between frames: the engine's answers, then the undo notice's timer.
/// A frame comes when the outbox next has something to do by itself (a hold running out), so a
/// sent message shows as sent even when nothing else wakes the app.
fn wake_for_outbox(c: &Composer, tx: &mut Tx) {
    if let Some(due) = c.outbox.next_due_ms() {
        let wait = ((due - crate::compose::now_ms()) as f64 / 1000.0).max(0.0) + 0.02;
        tx.wake_at(tx.clock() + wait);
    }
    if let Some(next) = c.outbox.next_count_ms(crate::compose::now_ms()) {
        tx.wake_at(tx.clock() + ((next - crate::compose::now_ms()) as f64 / 1000.0).max(0.0) + 0.02);
    }
}

/// A lasting problem already seen (`tend_troubles`): which it is, and since when it has been
/// over (it may come back: an account flickering between tries).
#[derive(Clone, Debug)]
struct TroubleSaid {
    what: String,
    over: Option<f64>,
}

/// One that comes back within this long of being over isn't said again (an account's tries).
const TROUBLE_BACK: f64 = 30.0;
/// A Try again ends (the account isn't busy) a moment before the account's state says how it
/// went: still failing this long after, it's said again.
const RETRY_SETTLE: f64 = 1.5;

/// Lasting problems with the mail coming in (`places::troubles`): one the person must act on
/// (sign in again, a refused password) is a notice once as it starts (or as the app opens with
/// it), and again only when a Try again they asked for ends with it still there; its notice goes
/// the moment it's over. One the app works through itself is never a notice. Its account's own
/// line (the drawer's, Settings) says it for as long as it lasts, with the same action; nothing
/// sits over or above the list, nor in the band, for as long as it lasts.
fn tend_troubles(s: &mut App, now: f64, tx: &mut Tx) {
    if !s.mail.ready() {
        return;
    }
    let now_troubles = crate::shell::places::troubles(&s.mail);
    // Which accounts the person acted on: no longer a reason to say a problem again (said once).
    let _used = s.mail.take_used_accounts();
    // When each Try again ended.
    for (id, ended) in &mut s.retried {
        let busy = s.accounts.busy.contains(id);
        if busy {
            *ended = None;
        } else if ended.is_none() {
            *ended = Some(now);
        }
    }
    let mut fx = Vec::new();
    // Over: its notice goes (up or waiting); its line already reads well again.
    let over: Vec<Option<String>> = s.troubles.iter().filter(|(id, said)| said.over.is_none() && !now_troubles.iter().any(|t| t.account == **id)).map(|(id, _)| id.clone()).collect();
    for id in over {
        if let Some(said) = s.troubles.get_mut(&id) {
            said.over = Some(now);
        }
        fx.extend(s.mail.trouble_gone(id.as_deref(), now));
    }
    s.troubles.retain(|_, said| said.over.is_none_or(|t| now - t < TROUBLE_BACK));
    for t in &now_troubles {
        let retried = t.account.as_ref().is_some_and(|id| s.retried.iter().any(|(a, ended)| a == id && ended.is_some_and(|e| now - e >= RETRY_SETTLE)));
        let say = match s.troubles.get_mut(&t.account) {
            None => true,
            // Back soon after it was over (the account's next try): its line says it, quietly.
            Some(said) if said.over.is_some() => {
                said.over = None;
                said.what != t.what
            }
            // A different problem of the same account (not syncing, then signing in).
            Some(said) if said.what != t.what => true,
            Some(_) => retried,
        };
        // Only a problem the person must act on (sign in again, a refused password, a
        // certificate) is a notice, once as it starts. One the app works through by itself (a
        // server that doesn't answer, offline, a rate limit) is the drawer's account line's alone
        // (Ryan, 2026-12-02: "errors should not be shown up here"). A Try again the person asked
        // for still says how it went.
        let say = say && (t.needs || retried);
        // The Try again is answered (said again now, or not needed): done with.
        if retried {
            s.retried.retain(|(id, _)| Some(id) != t.account.as_ref());
        }
        if say {
            s.troubles.insert(t.account.clone(), TroubleSaid { what: t.what.clone(), over: None });
            fx.extend(s.mail.trouble_notice(t.words.clone(), t.action.clone(), now));
        } else if let Some(said) = s.troubles.get_mut(&t.account) {
            said.what = t.what.clone();
        }
    }
    // A Try again is done with once it has ended and settled: still failing, said above; over,
    // nothing to say. One whose account is fine was done with at once.
    s.retried.retain(|(id, ended)| ended.is_none_or(|e| now - e < RETRY_SETTLE) && now_troubles.iter().any(|t| t.account.as_deref() == Some(id.as_str())));
    if !fx.is_empty() {
        s.run(fx, Some(tx));
        s.sync_notice();
    }
}

/// Lab builds only (never in a release, built without `lab`): INBOX_DEBUG_NOTICES="1.5=late-refusal,
/// 3=elsewhere" raises those notices by name at those seconds of the app's clock
/// (`Mail::debug_notice`), so a headless script can walk the notice rule's cases that can't be
/// made to happen on demand.
#[cfg(feature = "lab")]
fn debug_notices(s: &mut App, now: f64, tx: &mut Tx) {
    thread_local! {
        static PLAN: std::cell::RefCell<Option<Vec<(f64, String)>>> = const { std::cell::RefCell::new(None) };
    }
    let due: Vec<String> = PLAN.with_borrow_mut(|plan| {
        let plan = plan.get_or_insert_with(|| {
            std::env::var("INBOX_DEBUG_NOTICES").unwrap_or_default().split(',').filter_map(|p| p.split_once('=')).filter_map(|(t, n)| Some((t.trim().parse().ok()?, n.trim().to_owned()))).collect()
        });
        let (now_due, later): (Vec<_>, Vec<_>) = plan.drain(..).partition(|(t, _)| *t <= now);
        *plan = later;
        if let Some(next) = plan.iter().map(|(t, _)| *t).reduce(f64::min) {
            tx.wake_at(next);
        }
        now_due.into_iter().map(|(_, n)| n).collect()
    });
    for name in due {
        // "move": the app reads through another Mac's server from here (the same engine, read again).
        if name == "move" {
            let on = s.server_now.clone().unwrap_or_else(|| "s_b81c22d49e0f7751".to_owned());
            s.server_now = Some(on.clone());
            s.moved(if on == "s_b81c22d49e0f7751" { "s_4f2a9c1e0b7d6a33" } else { "s_b81c22d49e0f7751" }.to_owned(), now);
            s.pump();
            continue;
        }
        // "resize:WxH": the window to that size, as dragging its corner would (a live-resize walk).
        if let Some((w, h)) = name.strip_prefix("resize:").and_then(|v| v.split_once('x')) {
            if let (Ok(w), Ok(h)) = (w.parse::<f64>(), h.parse::<f64>()) {
                inbox_mac::resize_main_window(w, h);
                eprintln!("inbox: resized to {w}x{h} at {now:.1} s");
            }
            continue;
        }
        // "textsize:125%": the text size, as Settings sets it (the appearance matrix's 110 and 125%).
        if let Some(want) = name.strip_prefix("textsize:") {
            if let Some(o) = inbox_core::TextSize::ALL.iter().find(|o| o.name() == want) {
                let fx = s.mail.step(Event::SetTextSize(*o), now);
                s.run(fx, Some(tx));
            }
            continue;
        }
        let fx = s.mail.debug_notice(&name, now);
        s.run(fx, Some(tx));
    }
}

/// What a page gives between frames: files picked, dropped or pasted, and a tab held for a
/// sign-in that didn't come to one.
/// The service is another version than the page was made for.
#[cfg(target_arch = "wasm32")]
struct Updated {
    to: inbox_client::Service,
    since: Instant,
    /// It wasn't reloaded by itself: something written can't be kept first, or it already was.
    stuck: bool,
}

#[cfg(target_arch = "wasm32")]
impl App {
    /// Notices a service of another version or protocol (after it was updated and restarted).
    fn service_seen(&mut self) {
        let Some(now) = self.engine.as_ref().and_then(Mailer::service) else { return };
        let was = self.service_was.get_or_insert_with(|| now.clone());
        if self.updated.is_none() && (*was != now || now.protocol != inbox_api::wire::PROTOCOL) {
            self.updated = Some(Updated { to: now, since: Instant::now(), stuck: false });
        }
    }

    /// Reloads the page for the service's new version, once what's written is kept. One whose
    /// draft can't be kept, or that was reloaded for this version already, says so instead.
    fn reload_for_update(&mut self, tx: &mut Tx) {
        self.service_seen();
        if self.updated.as_ref().is_none_or(|u| u.stuck) {
            return;
        }
        let wrote = self.composer.save_if_dirty();
        let Some(u) = self.updated.as_mut() else { return };
        let gone = self.engine.is_none();
        if !gone && (wrote || (!self.pending.is_empty() && u.since.elapsed() < Duration::from_secs(5))) {
            tx.wake_after(Duration::from_millis(200));
            return;
        }
        // A service this page can't speak to takes no draft: one on screen stays there to copy.
        u.stuck = (gone && self.composer.draft.is_some()) || !crate::web::reload_once(&format!("{} {}", u.to.protocol, u.to.version));
        if u.stuck {
            self.accounts.revision += 1;
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn web_poll(s: &mut App, tx: &mut Tx) {
    // A phone's keyboard took the page's foot: the words being written stay in view. Again once
    // the page has been laid out in what's left.
    let up = crate::web::keyboard_up();
    if up && s.keyboard.is_none_or(|n| n > 0) && s.composer.draft.is_some() {
        tx.scroll_into_view(crate::parts::compose::CARET_KEY);
        tx.wake_after(Duration::from_millis(60));
    }
    s.keyboard = up.then(|| s.keyboard.map_or(4, |n| n.saturating_sub(1)));
    crate::web::set_link_open(s.engine.as_ref().and_then(Mailer::link) == Some(inbox_client::Link::Open));
    s.reload_for_update(tx);
    if crate::web::take_sign_out_failed() {
        s.remote.problem = Some(crate::words::SIGN_OUT_FAILED.to_owned());
        s.accounts.revision += 1;
    }
    for file in crate::web::take_files() {
        // As dropped_files.
        if s.adding_account() {
            s.client_text((file.bytes.len() <= 64 * 1024).then(|| String::from_utf8(file.bytes).ok()).flatten(), tx);
            continue;
        }
        if s.composer.draft.is_none() {
            s.send(Event::Compose(crate::compose::Mode::New), tx);
        }
        let (said, why) = s.composer.attach_bytes(file.name, file.mime, file.bytes);
        s.say_attached(said, why, tx);
    }
    if !s.accounts.form.signing_in() {
        crate::web::drop_tab();
    }
}

pub(crate) fn poll(s: &mut App, now: f64, tx: &mut Tx) -> bool {
    // A notice that came where none was up, in an earlier frame: it mounts now, in a change that
    // asks for motion, so it fades and rises whatever landed the change that raised it.
    s.frames += 1;
    let entered = s.notice_entering.is_some_and(|(_, at)| at < s.frames);
    if entered {
        s.notice_entering = None;
        tx.animated();
    }
    let started = Instant::now();
    let before = (s.mail.revisions(), s.accounts.revision);
    let (changed, more) = s.drain(now, Some(tx));
    #[cfg(not(target_arch = "wasm32"))]
    let changed = control::tick(s, tx) | native_control::tick(s, tx) | changed;
    // A theme file changed: the frame draws it.
    let changed = crate::themes::take_change() | changed;
    // The list landed as another tab's page: it slides in; or just after rows left or came back
    // by the person's hand, they go on moving (shell/turn.rs).
    if changed && crate::shell::turn::rows_moving(tx.clock()) {
        tx.animated();
    }
    crate::shell::turn::tend(&s.mail, tx);
    s.magic_tick(now, tx);
    s.onboard_tick(now, tx);
    s.coach_tick(now, tx);
    // The preview's picture finished decoding (or another file is shown): ask for the frame
    // that draws it in its place.
    let ready = s.preview.as_ref().and_then(crate::preview::Preview::pictures_ready);
    let picture_landed = std::mem::replace(&mut s.preview_ready, ready) != ready;
    s.leave_composer(tx);
    keys_settle(s, tx);
    #[cfg(target_arch = "wasm32")]
    web_poll(s, tx);
    if s.link_tick(tx) {
        s.accounts.revision += 1;
    }
    // Settings › Remote access: the service's answers, and the time a link has left.
    if s.remote.page {
        let wake = s.wake_up();
        let (moved, copy) = s.remote.tick(&s.profile.path, &wake);
        if let Some(t) = copy {
            tx.copy(t);
        }
        if moved {
            s.accounts.revision += 1;
        }
        tx.wake_after(Duration::from_secs(1));
    }
    // Settings › Agents: the agents that have connected, while the sheet shows them; the
    // service's actions, and their answers, whenever the mail is the service's.
    if !cfg!(target_arch = "wasm32") && s.remote.available {
        let section = *s.mail.overlay() == Overlay::Settings && !s.remote.page;
        let wake = s.wake_up();
        let (moved, ran) = s.agents.tick(&s.profile.path, &wake, section);
        if moved {
            s.accounts.revision += 1;
        }
        for r in ran {
            s.agents_ran(r, Some(tx));
        }
        tx.wake_after(Duration::from_secs(if section { 1 } else { 30 }));
    }
    // Lab: each frame's time on the run's clock and the wall's, to find a frame by when it was drawn.
    if crate::mailer::LAB && std::env::var_os("INBOX_METRICS_FRAMES").is_some() {
        eprintln!("inbox: frame {now:.3} s, {} ms", inbox_core::time::now_ms());
    }
    // A move's first list from the server moved to: this frame shows it.
    if s.mail.take_moved_list() && s.metrics.report {
        let from = s.mail.moved_from.take().map_or_else(|| "the top".to_owned(), |r| format!("row {r}"));
        eprintln!("inbox: moved list in the frame at {now:.3} s, {} ms, read from {from}", inbox_core::time::now_ms());
    }
    // Settings › Servers: the Macs, while the page is open.
    if s.remote.page && s.remote.failed.is_none() {
        let wake = s.wake_up();
        let (moved, view) = s.servers.tick(true, &s.profile.path, &wake);
        #[cfg(target_arch = "wasm32")]
        drop(view);
        #[cfg(not(target_arch = "wasm32"))]
        if let (Some(v), Some(links)) = (view, s.engine.as_ref().and_then(Mailer::links)) {
            // This Mac's own service's answer (the page asks it as its local program): the first
            // other Mac is heard of here before the app's link says so.
            if links.view().is_none_or(|k| k.revision < v.revision || k.this != v.this) {
                links.told_here(&v);
                links.enrol();
            }
        }
        if moved {
            s.accounts.revision += 1;
        }
    }
    // The keys left the composer (another pane, a sheet, nothing): what's written is kept now,
    // not after a pause (round 12).
    if s.composer.draft.is_some() && !tx.focused().is_some_and(crate::parts::compose::holds) {
        s.composer.save_if_dirty();
    }
    #[cfg(feature = "lab")]
    debug_notices(s, now, tx);
    tend_troubles(s, now, tx);
    // The keys on the notice's button hold its time, as the pointer over it does.
    let on_notice = tx.focused().is_some_and(|f| f.contains(crate::parts::notice::LAYER));
    if on_notice != s.notice_focused {
        s.notice_focused = on_notice;
        s.send(Event::NoticeFocus(on_notice), tx);
    }
    if let Some(key) = s.focus_next.take() {
        tx.focus_when_shown(key, true);
    }
    s.writes_settle();
    // After a new account's sheet closed: the list, until it has the keys (or something else is
    // opened meanwhile).
    if s.focus_list_tries > 0 {
        let k = crate::parts::list::KEY;
        let has = tx.focused().is_some_and(|f| f == k || f.ends_with(&format!("/{k}")) || f.contains(&format!("{k}/")));
        if has || *s.mail.overlay() != Overlay::None {
            s.focus_list_tries = 0;
        } else {
            s.focus_list_tries -= 1;
            tx.focus(k, false);
        }
    }
    // The client step on a short window (or at a larger text size): the field that has the keys,
    // and its problem under it, scroll into view whole (107); again when what's under it changes
    // as it's typed, for three frames (a scroll reads the layout a frame behind).
    {
        thread_local! {
            static LAST: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
            static AGAIN: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
        }
        let f = &s.accounts.form;
        let which = if f.step != crate::accounts::Step::Client {
            None
        } else if f.client_secret.focused {
            Some("client-secret")
        } else if f.client_id.focused {
            Some("client-id")
        } else {
            None
        };
        if which.is_none() {
            LAST.with_borrow_mut(String::clear);
        }
        if let Some(which) = which {
            let state = format!("{which}|{}|{}|{:?}", f.client_id.text.len(), f.client_secret.text.len(), f.status);
            if LAST.with_borrow(|l| *l != state) {
                LAST.set(state);
                AGAIN.set(3);
            }
            if AGAIN.get() > 0 {
                AGAIN.set(AGAIN.get() - 1);
                tx.scroll_into_view(format!("{which}-stack"));
                tx.wake_after(std::time::Duration::from_millis(16));
            }
        }
    }
    // An unsubscribe message's fate, from the composer's outbox.
    {
        let out = &s.composer.outbox.outgoing;
        s.mail.note_unsub_mail(|o| out.iter().find(|x| x.engine_id() == Some(o)).map(|x| (x.state == crate::compose::SendState::Sent, x.undoing())));
        // An invitation's answer, the same way (round 19, the reader's).
        s.mail.note_invite_mail(|o| {
            use crate::compose::SendState as St;
            use crate::mail::invite::Fate;
            out.iter().find(|x| x.engine_id() == Some(o)).map(|x| match x.state {
                St::Sent => Fate::Sent,
                St::Failed(_) | St::NotFound => Fate::Failed,
                _ => Fate::Held { undoing: x.undoing() },
            })
        });
    }
    // The reader's place in its conversation, kept for coming back to it this session.
    if let Some((key, y)) = thread::reader_scroll() {
        s.mail.note_place(&key, y);
    }
    if s.headless && !s.realtime {
        s.settle(Duration::from_millis(400));
    }
    if let Some(url) = s.sign_in_page.take() {
        let _refused = tx.open_url(&url);
    }
    s.fixture_paste();
    // A change's reload waiting its turn (reloads during a sync are spaced out).
    if let Some(t) = s.mail.reload_wake() {
        tx.wake_at(t.max(tx.clock()) + 0.01);
    }
    // The date bubble goes a second after a long jump ends.
    if let Some(t) = s.mail.bubble_wake() {
        tx.wake_at(t.max(tx.clock()) + 0.01);
    }
    // A split's count held back by its second.
    if let Some(t) = s.mail.split_wake() {
        tx.wake_at(t.max(tx.clock()) + 0.01);
    }
    // The attachment browser just opened: its grid takes the keys once whatever closed in the
    // same change (the command menu) has handed focus back (parts/browse.rs).
    if crate::parts::browse::focus_due() && s.mail.browsing() && *s.mail.overlay() == Overlay::None {
        tx.focus(crate::parts::browse::GRID_KEY, false);
    }
    // When the keys are the list's and nothing holds focus (launch, a sheet just closed, the
    // conversation just closed), the list takes it, so a screen reader is on the list and hears
    // its cursor row (its active descendant) on every move (appearance 49).
    if s.mail.ready()
        && *s.mail.overlay() == Overlay::None
        && s.mail.list_focused()
        && !s.mail.searching()
        && s.composer.draft.is_none()
        && tx.focused().is_none()
    {
        // The attachment browser over the list takes it instead (parts/browse.rs).
        tx.focus(if s.mail.browse_place().is_some() { crate::parts::browse::GRID_KEY } else { list::KEY }, false);
    }
    // Keep the macOS display link running through active list scrolling and momentum so
    // CoreVideo isn't stopped and restarted between consecutive OS scroll events.
    #[cfg(target_os = "macos")]
    if !s.headless && (list::pacing_scroll() || (s.mail.open_key().is_some() && !crate::shell::zen::reader_visible(s))) {
        tx.wake_after(Duration::ZERO);
    }
    // At the list's top, what arrived above is in sight.
    if s.mail.arrived() > 0 && list::scrolled() < 1.0 {
        s.mail.seen_top();
    }
    // New mail at the top while the list was there: it stays at its top for the frames the
    // new rows settle in (the virtual list would otherwise hold the old first row in place).
    if s.mail.take_stick_top() {
        s.stick_until = tx.clock() + 0.25;
    }
    if tx.clock() < s.stick_until {
        tx.scroll_to_instant(list::KEY, 0.0, 0.0);
        tx.wake_at(tx.clock() + 1.0 / 60.0);
    }
    s.read_now(tx);
    // A restored place's scroll, once its list has rows to scroll.
    if let Some(y) = s.restore_scroll
        && !s.mail.list().items().is_empty()
    {
        s.restore_scroll = None;
        tx.scroll_to_instant(list::KEY, 0.0, y);
    }
    // And its cursor, once its row is here; not after the person has moved. One that isn't there
    // any more: a row in sight, where the list was left.
    if let Some((item, until)) = s.restore_cursor.take()
        && s.mail.cursor().is_none_or(|c| s.rested.as_ref() == Some(&c))
    {
        if s.mail.list().position(&item).is_some() {
            s.send(Event::Point(item), tx);
        } else if Instant::now() < until {
            tx.wake_after(until - Instant::now());
            s.restore_cursor = Some((item, until));
        } else if list::scrolled() >= 1.0
            && let Some(row) = s.mail.middle_in_sight()
        {
            s.send(Event::Point(row), tx);
        }
    }
    if tx.clock() < s.top_until {
        let first = s.mail.list().items().into_iter().next();
        if s.mail.cursor().is_none() || s.mail.cursor() == first {
            tx.scroll_to_instant(list::KEY, 0.0, 0.0);
            tx.wake_at(tx.clock() + 1.0 / 60.0);
        } else {
            s.top_until = f64::NEG_INFINITY;
        }
    }
    if let Some(key) = s.rest_cursor() {
        tx.scroll_into_view(format!("{}/{key}", list::rows_key(&s.mail)));
    }
    // A new day, zone or hour setting: the list asks again, for its headings and dates.
    if s.ticker.tick(now) {
        s.mail.refresh_all();
    }
    tx.wake_at(s.ticker.next_minute(now));
    if let Some(words) = s.composer.said.take() {
        tx.announce(words, rune::LiveRegion::Polite);
    }
    // The link the keys are on (Tab in a message): the reader's foot says where it goes.
    // A finger that opened one leaves the focus on it, not a question of where it goes.
    let focus_link = tx.focused().filter(|_| !crate::theme::frame::touch()).and_then(|f| s.html.link_for_focus(&s.mail, f));
    if focus_link != s.html.focus_link {
        s.html.focus_link = focus_link;
        s.html.revision += 1;
    }
    let first = s.composer.draft.as_ref().filter(|_| s.mail.composing_new()).and_then(|d| d.fields.to.first()).map(|t| {
        let address = crate::compose::address_of(t).to_owned();
        (crate::compose::display_name(t).or_else(|| s.mail.name_for(&address)).unwrap_or_default(), address)
    });
    s.mail.set_writing_to(first);
    // Before the tick, which takes a notice down at its time: a hold's ending says "Sending…".
    s.tend_send_notice(now, tx);
    let now_ms = crate::compose::now_ms();
    let held: Vec<_> = s.composer.outbox.outgoing.iter().filter_map(|o| crate::parts::compose::hold_words(&s.mail, o, now_ms).map(|w| (o.id, w))).collect();
    if held != s.hold_said {
        s.hold_said = held;
        s.sync_drafts();
    }
    let fx = s.mail.step(Event::Tick, now);
    s.run(fx, Some(tx));
    // What this frame's answers, timers and lasting problems raised gets its bar, and enters next
    // frame (notice_entering); one whose time ran out leaves on its own motion too, the frame it
    // goes.
    let was_up = s.notice_stamp.is_some();
    s.sync_notice();
    if was_up && s.notice_stamp.is_none() {
        tx.animated();
    }
    if s.notice_entering.is_some() {
        tx.wake_at(tx.clock() + 1.0 / 60.0);
    }
    if let Some(due) = s.mail.preview_due() {
        tx.wake_at(due.max(now));
    }
    if let Some(due) = s.mail.waiting_due() {
        tx.wake_at(due.max(now));
    }
    // Tab held down: its tab's list is read once the key stops.
    if let Some(due) = s.mail.tab_wake() {
        tx.wake_at(due.max(now));
    }
    // The drawer waiting for a picked place's list goes by this time at the latest (N8).
    if let Some(due) = s.mail.drawer_wake() {
        tx.wake_at(due.max(now));
    }
    // Another conversation in the reader: Quick Look over the last one's files closes.
    if s.quick_look_over.is_some() && s.quick_look_over.as_ref() != s.mail.reader().key.as_ref() {
        s.close_quick_look();
    }
    s.sync_notice();
    if std::mem::take(&mut s.composer.glide_end) && s.composer.draft.is_some() {
        tx.animated();
        tx.scroll_to_with(thread::KEY, 0.0, END_OF_PAGE, REPLY_SCROLL);
        s.composer.gliding_until = now + 0.4;
    }
    if std::mem::take(&mut s.composer.reveal) {
        s.reveal_composer(tx);
    }
    wake_for_outbox(&s.composer, tx);
    // Attached files are looked at again every two seconds while a draft has them.
    if s.composer.draft.as_ref().is_some_and(|d| d.fields.attachments.iter().any(|f| f.path().is_some())) {
        tx.wake_at(now + 2.0);
    }
    // A reply in sight stays where it shows while the conversation above it changes (its
    // messages laid out again as images land, a new message arriving): the page moves, not the
    // reply. One scrolled out of sight is left alone; a scroll in the same frame wins.
    let reflowed = s.html.take_reflowed();
    // Not while the conversation glides to a reply just opened (the hold stopped it a few points in).
    if (reflowed || changed) && s.reply_in_sight() && now >= s.composer.gliding_until {
        tx.keep_on_screen(crate::parts::compose::AREA_KEY);
    }
    if reflowed {
        tx.animated();
    }
    if more {
        tx.wake_at(now);
    }
    if s.metrics.report && !s.metrics.painted && let Some(landed) = s.metrics.landed {
        if before.0.list != s.mail.revisions().list {
            // The list landed this frame; the next poll reports it painted.
        } else {
            s.metrics.painted = true;
            let epoch = inbox_core::time::since_epoch().as_millis();
            eprintln!("inbox: first list landed {:.1} ms after launch, painted by {:.1} ms (wall clock {epoch} ms)", landed.as_secs_f64() * 1000.0, s.metrics.launched.elapsed().as_secs_f64() * 1000.0);
            if std::env::var_os("INBOX_EXIT_AFTER_PAINT").is_some() {
                std::process::exit(0);
            }
        }
    }
    if s.metrics.report {
        let m = &mut s.metrics;
        m.longest_poll = m.longest_poll.max(started.elapsed());
        m.polls += 1;
        let window = *m.window.get_or_insert_with(Instant::now);
        if window.elapsed() >= Duration::from_secs(5) {
            eprintln!("inbox: {} polls in 5 s, longest {:.2} ms", m.polls, m.longest_poll.as_secs_f64() * 1000.0);
            let (docs, bytes) = s.html.tile_bytes();
            eprintln!("inbox: html {docs} documents shown, {:.1} MiB of tiles, last prepared in {:.2} ms", bytes as f64 / 1048576.0, s.html.last_ms.unwrap_or(0.0));
            (m.window, m.longest_poll, m.polls) = (Some(Instant::now()), Duration::ZERO, 0);
        }
    }
    // A conversation came on screen in a frame no input caused (its page was read): its motion
    // goes in this change, which draws it (shell/turn.rs).
    let reader = crate::shell::turn::tend_reader(s, tx);
    s.place_reader(tx);
    changed || picture_landed || entered || reader || before != (s.mail.revisions(), s.accounts.revision)
}

/// INBOX_FIXTURE_BROWSER: the folder a test's stand-in browser watches. Read only for fixture
/// profiles.
fn fixture_browser() -> Option<std::path::PathBuf> {
    inbox_api::lab_var_os!("INBOX_FIXTURE_BROWSER").map(std::path::PathBuf::from)
}

/// Writes a file only this user can read, replacing what was there.
fn write_private(path: &std::path::Path, text: &str) {
    use std::io::Write as _;
    let _removed = std::fs::remove_file(path);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    if let Ok(mut f) = options.open(path) {
        let _written = f.write_all(text.as_bytes());
    }
}

pub(crate) fn setup(s: &mut App, waker: Waker) {
    #[cfg(target_arch = "wasm32")]
    crate::web::set_waker(waker.clone());
    if let Ok(mut slot) = s.waker.lock() {
        *slot = Some(waker.clone());
    }
    // Pictures of fetched image attachments decode off the main thread and wake it when done.
    s.mail.files_mut().set_images(rune::ImageCache::new(waker.clone()));
    // Inbox's own Quick Look decodes its pictures the same way (preview.rs).
    crate::preview::set_images(rune::ImageCache::new(waker.clone()));
    // People's pictures beside their names in a conversation's turns (mail/faces.rs).
    crate::mail::faces::setup(waker.clone());
    // Anything that arrived before the waker did gets a frame now.
    waker();
}

/// Tells this run's files from another's.
fn run_id() -> u32 {
    #[cfg(not(target_arch = "wasm32"))]
    return std::process::id();
    #[cfg(target_arch = "wasm32")]
    (crate::web::random() as u32)
}

pub(crate) fn init() -> App {
    let launched = Instant::now();
    let headless = rune::tooling::headless_run().is_some();
    let profile = Profile::choose(APP_ID, headless);
    // Headless runs keep no settings, unless Rune's isolated-run variables point them at a
    // folder of their own.
    let isolated = ["RUNE_PREFS_DIR", "RUNE_DIRS_ROOT"].iter().any(|v| std::env::var_os(v).is_some());
    if headless && !isolated {
        return App::new(Saved::default(), Store::memory(), profile, true, launched);
    }
    let (store, saved) = Store::open(APP_ID);
    App::new(saved, store, profile, headless, launched)
}

/// Whether the layout shows the reader now: an open conversation, or the cursor's conversation
/// it previews.
fn reader_shown(mail: &Mail) -> bool {
    mail.open_key().is_some()
}

/// The person's Downloads folder, where a Save dialog for an attachment starts.
fn dirs_downloads() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(std::path::PathBuf::from(home).join("Downloads")).filter(|p| p.is_dir())
}

impl App {
    /// Quick Look may be up over the open conversation (the system's panel says so; headless,
    /// as if it had opened).
    fn quick_look_up(&mut self) -> bool {
        // Inbox's own is up (preview.rs).
        if self.preview.is_some() {
            return true;
        }
        if !self.headless && !inbox_mac::quick_look_shown() {
            self.quick_look_over = None;
        }
        self.quick_look_over.is_some()
    }
    /// Closes Quick Look if it's up.
    fn close_quick_look(&mut self) {
        if self.quick_look_up() {
            self.quick_look_over = None;
            self.preview = None;
            if self.headless {
                eprintln!("inbox: quick look closes");
            } else {
                inbox_mac::quick_look_close();
            }
        }
    }
}

/// Quick Look over `files` (local paths, each named as the sender named it), showing `at` first,
/// zooming from `rect` (window points: the file's row or preview), the panel's arrows stepping
/// between them; Space or Escape closes it, and Space on the same row again too. The system's
/// panel (`inbox_mac::quick_look`); where there's none (not a Mac), the file opens as Open
/// opens it.
fn quick_look(files: &[std::path::PathBuf], at: usize, rect: Option<[f32; 4]>) {
    // Refused (a kind the panel would draw with a web view): nothing, not the system's opener.
    if inbox_mac::quick_look(files, at, rect) == inbox_mac::QuickLook::Unavailable
        && let Some(p) = files.get(at)
    {
        open_file(p);
    }
}

/// Opens a local file in the system's default app for it (the browser for HTML). Rune opens
/// only http, https and mailto links.
pub(crate) fn open_file(path: &std::path::Path) {
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("/usr/bin/open");
        let _opened = cmd.arg(path).spawn();
    }
    // Windows and Linux ask the system's own opener (`inbox_platform`: ShellExecuteW, xdg-open).
    #[cfg(all(not(target_os = "macos"), not(target_arch = "wasm32")))]
    inbox_platform::open_file(path);
    #[cfg(target_arch = "wasm32")]
    let _ = path;
}
