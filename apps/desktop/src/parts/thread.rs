//! The reader, one for every layout: the subject as a title, earlier messages folded to a line
//! each, the newest in full at a reading measure, and the reply box at the end. Each layout
//! sets its title and sender type (`layout::ReaderLook`); the body type and measure come from
//! `theme::reading` by the width of the pane the reader is given, so it reads as a centred
//! column from a 420 point pane to a whole 27 inch window. Column keeps its actions on a line
//! under the title, the others in their band.
//!
//! A message is who wrote it to whom and when, then what they said: plain text set as
//! paragraphs with live links, its quoted history, signature or legal footer folded behind one
//! quiet control (`mail::quote`), its attachments as facts. Its sender, every recipient and the
//! exact time are a press on the recipients away. A message's text shows honestly as the engine
//! has it: loading (its space held so nothing jumps when it lands), loaded, or failed with the
//! reason and a way to try again. A message with sender HTML shows it (`crate::html` prepares it)
//! in place of the text, its quoted history cut where its mail program marked it; the text
//! stands in when the renderer would show it worse, or when the person asks for plain text.
//! Blocked images are one quiet line in the message's header ("Images hidden · Show"), and a
//! hovered link's address shows small at the reader's foot.

use std::rc::Rc;

use inbox_api::{ContentState, Fault, Key, ReaderMessage, Summary, TextState};
use inbox_core::time::LocalClock;
use crate::words as w;
use inbox_html_rune::{HtmlViewEvent, HtmlViewState, Paper, ViewMut, ViewRef, html_body_view};
use rune::{El, Icon, Link, LinkPaint, Span, TextStyle, Tx, col, el, icon, rich, row, text};
use rune_kit::{Kit, glyphs};

use crate::compose::Mode;
use crate::host::Host;
use crate::html::{Html, Shown};
use crate::icons;
use crate::layout::ReaderLook;
use crate::mail::dir::sentence;
use crate::mail::quote::{self, Block, Fold, Kind, Split};
use crate::mail::{Event, Mail, Reply, files, has_html};
use crate::parts::actions;
use crate::mail::shield;
use crate::parts::{keycap, notice};
use crate::theme::{self, reading, ty, weight};

/// A conversation between people as turns (the default; `Mail::turns`).
pub mod turns;

/// The reader's element key: it takes focus when a conversation opens.
pub const KEY: &str = "reader";
/// A long conversation opens with the message the engine reads first this far below the
/// reader's top: the folded message before it still in view.
pub const FOCUS_AT: f32 = 26.0 + 36.0 + 20.0;
/// The reply box's key.
pub const REPLY_KEY: &str = "reply-input";

/// A turn's padding and the gap over it take more of the focus line's room than a card does:
/// a turn revealed sits this much lower, so the end of the one before it shows two lines of words
/// under the band's edge fade, not only its padding.
const TURN_CONTEXT: f32 = 24.0;

/// The element a reveal of message `id` scrolls to, and how far below the reader's top: its card
/// at `FOCUS_AT`, or in turns the turn it starts (turns.rs `reveal_key`) a little lower, so its
/// sender's line sits under the band with the end of the message before it above, either way.
pub fn reveal_at(mail: &Mail, id: &str) -> (String, f32) {
    match mail.reader().page.as_ref().filter(|_| mail.turns()).map(|page| turns::reveal_key(mail, page, id)) {
        Some(key) if key.starts_with("turn-") => (key, FOCUS_AT + TURN_CONTEXT),
        Some(key) => (key, FOCUS_AT),
        None => (format!("m-{id}"), FOCUS_AT),
    }
}

/// The key of Find in conversation's field (`find_bar`), for whoever needs to know a typing
/// field has the keys (`app::typing`).
pub const FIND_FIELD_KEY: &str = "thread-find-field";

/// The document's inner inset: text sits this far in from the column's edge, so folded rows
/// and fills can reach past it without pulling anything out of line.
const INSET: f32 = 12.0;
/// How far a message's card (and a folded row's fill) reaches past the column's edge: with the
/// inset, Superhuman's 2rem between a card's edge and its text (its card is 640 + 4rem wide).
const CARD_BLEED: f32 = 20.0;

/// The card's reach past the column for a pane this wide: `CARD_BLEED`, less where the margin
/// beside the column is narrower than that and a little air.
fn bleed(look: ReaderLook, extra: f32) -> f32 {
    let (at, _) = column_edges(look, pane());
    (CARD_BLEED + extra).min((at - 8.0).max(0.0)).floor()
}

/// A card's (or a folded row's) width when it reaches `reach` past the column on both sides.
fn reach_width(look: ReaderLook, reach: f32) -> f32 {
    let (_, width) = column_edges(look, pane());
    width + 2.0 * reach
}
/// A run of folded messages this long or longer shows its first and last two, and how many
/// are between (Mail's, so the keys know which are hidden).
use crate::mail::LONG_RUN;

thread_local! {
    /// This frame's pane width as the shell arranged it (set before the reader is built).
    static PANE_NOW: std::cell::Cell<Option<f32>> = const { std::cell::Cell::new(None) };
}

/// The reader's pane width for this frame, as the shell's arrangement gives it: not the last
/// frame's layout, which after the window jumps in size (shrunk and grown back, Zoom) laid the
/// reading column out for the old pane and centred it there, about 60 pt off, until the next
/// event (the HTML agent's finding).
pub fn set_pane_now(width: Option<f32>) {
    #[cfg(debug_assertions)]
    if let Some(w) = width
        && std::env::var_os("INBOX_METRICS").is_some()
        && let Some([laid, _]) = rune::memo::layout_size(KEY)
        && (laid - w).abs() > 0.5
    {
        eprintln!("inbox: reader pane {w} this frame, {laid} as last laid out");
    }
    PANE_NOW.set(width);
}

/// The width of the pane the reader was given: this frame's (set_pane_now), else as last laid
/// out (a first frame assumes a roomy one).
pub fn pane() -> f32 {
    PANE_NOW.get().unwrap_or_else(|| rune::memo::layout_size(KEY).map_or(1000.0, |[w, _]| w))
}

/// The height of the reader's pane (a frame late; a first frame assumes a roomy one).
fn pane_height() -> f32 {
    rune::memo::layout_size(KEY).map_or(900.0, |[_, h]| h)
}

/// The gutter: how far the reading column starts from the pane's leading edge (and the least
/// left beyond its trailing edge), in a pane this wide.
fn margin(pane: f32) -> f32 {
    if pane < 560.0 {
        reading::MARGIN_MIN
    } else if pane < 760.0 {
        reading::GUTTER_MID
    } else {
        reading::GUTTER
    }
}

/// Where the column starts in a pane `pane` wide for a column `width` wide: centred in the
/// pane at every width, never inside the gutter. (It used to keep the right column's room on a
/// window too narrow to show it, which set the column at the left with that room empty beside
/// it: Ryan's "over towards the left".)
fn lead(pane: f32, width: f32) -> f32 {
    ((pane - width) / 2.0).max(margin(pane)).floor()
}

/// The reader as it's set in a pane this wide: the body and measure from `theme::reading`, a
/// smaller title where the pane is narrow.
fn fit(look: ReaderLook, pane: f32) -> ReaderLook {
    let room = pane - 2.0 * margin(pane) - 2.0 * INSET;
    let measure = reading::MEASURE.min(room).max(200.0).floor();
    let narrow = measure < reading::NARROW;
    let title = if narrow && look.title.size > reading::TITLE_NARROW.size { reading::TITLE_NARROW } else { look.title };
    let body = if narrow { reading::BODY_NARROW } else if BODY_STEP.get() { reading::BODY_LARGER } else { reading::BODY };
    ReaderLook { body, measure, title, sender: reading::SENDER, ..look }
}

/// Where the reading column is in a pane `pane` wide: its leading edge (the gutter) and width
/// (the measure and its insets). The band's controls end over its trailing edge.
pub fn column_edges(look: ReaderLook, pane: f32) -> (f32, f32) {
    let look = fit(look, pane);
    let side = margin(pane);
    let width = (look.measure + 24.0).min(pane - 2.0 * side);
    (lead(pane, width), width)
}

thread_local! {
    /// Text size is Larger: the body takes `reading::BODY_LARGER` (17/28 once zoomed).
    static BODY_STEP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The person's text size, for the reader's body step (`fit`).
pub fn set_text_size(t: inbox_core::TextSize) {
    BODY_STEP.set(t == inbox_core::TextSize::Larger);
}

/// The reader's look in a pane `width` wide and its margin, for a page set like the reader's
/// (a new message).
pub fn fitted(look: ReaderLook, width: f32) -> (ReaderLook, f32) {
    (fit(look, width), margin(width))
}

/// The one place a formatted message's width is decided. `measure` is the text column, `room`
/// what the pane has beside its margins, `design` the width the mail was laid out for when
/// the HTML code reports one (a fixed-width table or container; None for prose-like mail that
/// flows to any width). Every message is the text column, on the text's edges, so its text
/// lines up with the header above it and with plain-text mail: a design narrower than the
/// column is centred in it by the renderer itself (inbox-html, the html part's contract), and
/// a wider one is scaled down to fit it. Nothing of a message reaches past the column (Ryan,
/// 2026-12-02: "I don't like how this extends to the sides"); designs used to spread out to
/// 800 pt across the margins. The cost: of the real copy's 73 designed messages, the seven
/// between 650 and 800 pt wide now show at 0.8 to 0.98 of their size, the widest near 0.66.
pub fn html_width(measure: f32, room: f32, design: Option<f32>) -> f32 {
    let _ = design;
    measure.min(room.max(1.0)).floor()
}

/// What's left of the blank at the top of formatted mail (`leading_blank_pt`), under the
/// header's own gap.
const LEAD_KEEP: f32 = 8.0;

/// The width sender HTML is laid out at and the type unstyled mail takes, for a reader pane
/// `pane` wide (`crate::app` works it out from the window; else the reader's last layout).
/// No design width is known yet, so it's the text column for every message: never wider than
/// the pane less its margins.
pub fn body_column(look: ReaderLook, pane: Option<f32>) -> (f32, TextStyle) {
    let pane = pane.unwrap_or_else(self::pane);
    let f = fit(look, pane);
    let room = pane - 2.0 * margin(pane) - 2.0 * INSET;
    (html_width(f.measure, room, None), f.body)
}

/// Each formatted message's width from its design width (`Html::design_width`), in a reader
/// pane `pane` wide: `html_width` with this pane's column and room.
pub fn message_widths(look: ReaderLook, pane: Option<f32>) -> impl Fn(Option<f32>) -> f32 {
    let pane = pane.unwrap_or_else(self::pane);
    let f = fit(look, pane);
    let room = pane - 2.0 * margin(pane) - 2.0 * INSET;
    move |design| html_width(f.measure, room, design)
}


/// "Marcus Bell": a person by name, their address when they have none, "me" for the person.
fn person(mail: &Mail, account: &str, name: &str, address: Option<&str>) -> String {
    // One of the person's own addresses: "me" for this conversation's account, "me · beta" for
    // another (two accounts of one person write to each other: "to me" twice told nothing).
    if let Some(a) = address.and_then(|a| mail.own_account_for(a, account)) {
        if a.info.id != account {
            return format!("me · {}", own_label(mail, a));
        }
        // docs/style.md, "Which of your addresses": the account's default address is "me";
        // another of its addresses (one of six send-as addresses) is named by the address.
        return match address {
            Some(at) if own_addresses(a) > 1 && !is_default_address(a, at) => at.trim().to_ascii_lowercase(),
            _ => "me".to_owned(),
        };
    }
    if name.trim().is_empty() || address.is_some_and(|a| a.eq_ignore_ascii_case(name.trim())) {
        // A name the same address has elsewhere (2N1), else the address.
        return address.and_then(|a| mail.name_for(a)).or_else(|| address.map(str::to_owned)).unwrap_or_default();
    }
    name.to_owned()
}

/// The address an account writes from by default: its default send-as identity, else its own.
fn default_address(a: &inbox_api::Account) -> String {
    a.identities.iter().find(|i| i.default).map(|i| i.address.clone()).or_else(|| a.info.address.clone()).unwrap_or_else(|| a.info.owner.clone()).trim().to_ascii_lowercase()
}

fn is_default_address(a: &inbox_api::Account, address: &str) -> bool {
    address.trim().eq_ignore_ascii_case(&default_address(a))
}

/// How many different addresses an account is (its own, its sign-in name, its send-as ones).
fn own_addresses(a: &inbox_api::Account) -> usize {
    let mut all: Vec<String> = a.info.address.iter().cloned().chain(std::iter::once(a.info.owner.clone())).chain(a.identities.iter().map(|i| i.address.clone())).map(|x| x.trim().to_ascii_lowercase()).filter(|x| x.contains('@')).collect();
    all.sort();
    all.dedup();
    all.len()
}

/// Another of the person's accounts, as "to me · …" names it: its name, or its address when another
/// account has the same name (two "Gmail"s, two "Jordan Reed"s).
fn own_label(mail: &Mail, a: &inbox_api::Account) -> String {
    let shared = mail.directory().accounts.iter().filter(|x| x.info.name.trim().eq_ignore_ascii_case(a.info.name.trim())).count() > 1;
    if shared || a.info.name.trim().is_empty() {
        a.info.address.clone().filter(|x| !x.trim().is_empty()).or_else(|| Some(a.info.owner.clone()).filter(|x| !x.trim().is_empty())).unwrap_or_else(|| "another account".to_owned())
    } else {
        a.info.name.clone()
    }
}

/// The address one of the person's own messages is from, where they have several it could be.
fn own_address(mail: &Mail, account: &str, m: &ReaderMessage) -> Option<String> {
    let at = m.header.from.address.as_deref().map(str::trim).filter(|a| !a.is_empty())?;
    let said = mail.own_account_for(at, account).is_some_and(|a| a.info.id != account || own_addresses(a) > 1);
    said.then(|| at.to_owned())
}

/// "to Ana, Marcus and 12 others" / "to me, cc Ana": the recipients in a line.
fn recipients(mail: &Mail, account: &str, m: &ReaderMessage) -> Option<String> {
    // The line that opens the header, drawn and spoken: the speaking path's proof.
    shield::inject("speak", &m.header.preview);
    let h = &m.header;
    if let Some(line) = people_line(mail, account, &h.to, &h.cc) {
        return Some(line);
    }
    // The person's own mail (sent with only Bcc, a draft with no one yet) came to no one.
    if is_me(mail, m) || is_draft(mail, m) {
        return None;
    }
    // No To or Cc (undisclosed recipients, a Bcc): where it came, by the engine's arrived_at,
    // named as the rule names it; absent or blank, "to me".
    Some(match h.arrived_at.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        Some(at) => format!("to {}", person(mail, account, "", Some(at))),
        None => "to me".to_owned(),
    })
}

/// "to Ana, Marcus and 12 others" / "to me, cc Ana" for these To and Cc; None when they name no
/// one.
fn people_line(mail: &Mail, account: &str, to: &[inbox_api::mail::Person], cc: &[inbox_api::mail::Person]) -> Option<String> {
    // A recipient that reads as nothing (a group's "team:;", a blank name with no address) isn't
    // listed: the line never says "to " and stops.
    let to: Vec<String> = to.iter().map(|p| person(mail, account, &p.name, p.address.as_deref())).filter(|s| !s.trim().is_empty()).collect();
    let cc: Vec<String> = cc.iter().map(|p| person(mail, account, &p.name, p.address.as_deref())).filter(|s| !s.trim().is_empty()).collect();
    if to.is_empty() && cc.is_empty() {
        return None;
    }
    let all = to.len() + cc.len();
    if all > 4 {
        let named: Vec<&str> = to.iter().chain(&cc).take(3).map(String::as_str).collect();
        return Some(format!("to {} and {} others", named.join(", "), all - named.len()));
    }
    let mut out = String::new();
    if !to.is_empty() {
        out = format!("to {}", to.join(", "));
    }
    if !cc.is_empty() {
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(&format!("cc {}", cc.join(", ")));
    }
    Some(out)
}

/// "Wednesday 25 November 2026 at 9:24 PM": a message's exact time, the clock's `print_date` (in
/// the region's order, on the person's clock).
fn exact(mail: &Mail, t: i64) -> String {
    mail.clock().print_date(t)
}

/// A file's size as a person says it: "312 bytes", "86 KB", "2.0 MB", "4.0 GB", "Empty".
pub(crate) fn file_size(bytes: u64) -> String {
    const K: f64 = 1024.0;
    let b = bytes as f64;
    match bytes {
        0 => "Empty".to_owned(),
        1 => "1 byte".to_owned(),
        n if n < 1024 => format!("{n} bytes"),
        n if n < 1024 * 1024 => format!("{} KB", (b / K).round()),
        n if n < 1024 * 1024 * 1024 => format!("{:.1} MB", b / (K * K)),
        _ => format!("{:.1} GB", b / (K * K * K)),
    }
}

/// What kind of file an attachment is, in a word.
pub(crate) fn kind(mime: &str, name: &str) -> (String, &'static Icon) {
    let m = mime.to_ascii_lowercase();
    // An extension reads as a kind only when it looks like one: two to five letters or digits,
    // after a name ("README" has none, ".env" is a name, "a.b.c.d.e.f" ends in a letter).
    let ext = name.rsplit_once('.').filter(|(stem, _)| !stem.is_empty()).map(|(_, e)| e.to_ascii_uppercase()).filter(|e| (2..=5).contains(&e.chars().count()) && e.chars().all(|c| c.is_ascii_alphanumeric()) && e.chars().any(|c| c.is_ascii_alphabetic()));
    if m.starts_with("image/") {
        return (ext.unwrap_or_else(|| "Image".to_owned()), &glyphs::FILE_IMAGE);
    }
    let word = match m.as_str() {
        "application/pdf" => Some("PDF"),
        // A calendar file listed as a file is one only attached (an invitation shows as its block).
        "text/calendar" | "application/ics" => Some("Calendar file"),
        // Outlook's wrapper (winmail.dat): said plainly, never as noise ("DAT").
        _ if crate::mail::files::outlook_wrapper(name, &m) => Some("Outlook attachment Crypt can't open"),
        "application/zip" | "application/x-zip-compressed" => Some("ZIP archive"),
        _ if m.contains("wordprocessingml") || m == "application/msword" => Some("Word document"),
        _ if m.contains("spreadsheetml") || m == "application/vnd.ms-excel" => Some("Spreadsheet"),
        _ if m.contains("presentationml") || m == "application/vnd.ms-powerpoint" => Some("Presentation"),
        _ if m.starts_with("audio/") => Some("Audio"),
        _ if m.starts_with("video/") => Some("Video"),
        _ => None,
    };
    let glyph = if m.starts_with("text/") || m.contains("pdf") || m.contains("document") { &glyphs::FILE_TEXT } else { &glyphs::FILE };
    (word.map(str::to_owned).or(ext).unwrap_or_else(|| "File".to_owned()), glyph)
}

/// The message's files, inline pictures left out (the HTML shows them in place). Each row opens
/// its file (fetched first, with progress and a way to stop), has Save…, says why a file can't
/// be had, shows a fetched image's picture, and drags a fetched file out to other apps. A long
/// list shows its first few and a row for the rest.
fn attachments<S: Host>(k: &Kit, mail: &Mail, m: &ReaderMessage) -> Option<El> {
    // An invitation shown above as its facts isn't listed again as a file: the facts open it.
    let invited = mail.invitation(m).is_some();
    // A signature part isn't a file a person wants (the details say "Signed").
    let mut files: Vec<_> = m.header.attachments.iter().filter(|a| !a.inline && !(invited && is_calendar(&a.mime, &a.name)) && files::signature_part(&a.name, &a.mime).is_none()).collect();
    // In the order they were attached: part "10" after part "9" ("f10" after "f9").
    files.sort_by_cached_key(|a| files::part_order(&a.id));
    if files.is_empty() {
        return None;
    }
    let i = theme::ink(k.dark);
    let state = mail.files();
    let account = mail.reader().page.as_ref().map(|p| p.key.account.clone()).unwrap_or_default();
    // Nothing can come down now: the Mac is offline, or the account's server isn't answering.
    let offline = mail.unreachable(&account);
    let demo = mail.is_demo(&account);
    // The demo's files: the few it has bytes for come with their type, the rest with none
    // (source-synthetic), so only the rest stay facts with nothing behind them.
    let byteless = |mime: &str| demo && mime == "application/octet-stream";
    // Gmail says a part's size as its file's; an IMAP server says it encoded, so how far a
    // download has got is shown in bytes with a bar that moves without measuring.
    let sized = mail.directory().account(&account).is_some_and(|a| a.info.kind == "google");
    let id = m.header.id.clone();
    let all = files.len() <= files::MANY || state.shows_all(&id);
    let shown = if all { files.len() } else { files::FEW };
    // A downloaded picture's preview, decoded (the file's own pixels and size).
    let preview = |part: &str, mime: &str| -> Option<(rune::Pixels, [f32; 2])> {
        match state.picture(&id, part) {
            Some(files::State::Ready { path, detected, bytes, .. }) => state.thumb(path, detected.as_deref().unwrap_or(mime), *bytes),
            _ => None,
        }
    };
    // Two or more pictures here: a run of previews above the other files, not a column of tall
    // rows; one picture keeps its row, taller, with its preview.
    let pictures: Vec<_> = files.iter().take(shown).filter_map(|a| preview(&a.id, &a.mime).map(|p| (*a, p))).collect();
    let run = pictures.len() >= 2;
    let run_el = run.then(|| {
        let tiles = pictures.iter().map(|(a, (px, [w, h]))| {
            let s = (TILE_W / w).max(TILE_H / h);
            let name = file_name(&a.name, a.original_name.as_deref());
            let (m_id, p_id) = (id.clone(), a.id.clone());
            let (sm, sp) = (id.clone(), a.id.clone());
            let save = small_button::<S>(k, format!("save-{}", a.id), &glyphs::FOLDER, None, format!("Save {name}…"), Event::SaveFile(sm, sp));
            let key = format!("{id}/{}", a.id);
            k.interactive(
                el().key(format!("preview-{}", a.id))
                    .size(TILE_W, TILE_H)
                    .radius(7.0)
                    .clip_rounded(7.0)
                    .border(1.0, i.edge)
                    .center()
                    .role("button")
                    .label(format!("{name}, {}, picture", file_size(a.size)))
                    .help(format!("{name}: Space or a click shows it"))
                    .focusable(true)
                    .focus_ring(2.0, 1.0, i.accent)
                    .hover_group()
                    .cursor(rune::Cursor::Pointer)
                    .on_layout_tx(move |_s: &mut S, r: [f32; 4], tx: &mut Tx| {
                        note_file_rect(&key, r);
                        tx.live_only();
                    })
                    .on_press_tx(move |s: &mut S, tx: &mut Tx| s.send(Event::QuickLook(m_id.clone(), p_id.clone()), tx))
                    // N and P from a picture count from its message (the key goes on to them).
                    .on_key({
                        let km = id.clone();
                        move |s: &mut S, ev: &rune::KeyEvent, tx: &mut Tx| {
                            let plain = !(ev.mods.cmd || ev.mods.ctrl || ev.mods.alt || ev.mods.shift);
                            if plain && matches!(&ev.key, rune::Key::Text(t) if t == "n" || t == "p") {
                                s.send(Event::KeysIn(km.clone()), tx);
                            }
                            false
                        }
                    })
                    .child(el().size((w * s).round(), (h * s).round()).pixels(px).a11y_hidden())
                    .child(el().pin(None, Some(4.0), Some(4.0), None).radius(7.0).fill(i.raised).group_opacity(0.0, 1.0).child(save)),
            )
        });
        row().key("previews").w_full().gap(8.0).flex_wrap().pb(4.0).role("group").label(format!("{} pictures", pictures.len())).children(tiles)
    });
    let rows = files.iter().take(shown).filter(|a| !(run && pictures.iter().any(|(p, _)| p.id == a.id))).map(|a| {
        let st = state.state(&id, &a.id);
        // Once it's here, what its bytes are and how many (a server's size counts the encoding).
        let (here_type, here_bytes) = match state.picture(&id, &a.id) {
            Some(files::State::Ready { detected, bytes, .. }) => (detected.clone().or(a.detected.clone()), Some(*bytes)),
            _ => (a.detected.clone(), None),
        };
        let mime = here_type.as_deref().unwrap_or(&a.mime);
        let special = files::special(mime, &a.name);
        let (what, glyph) = match special {
            files::Special::Message => ("Forwarded message".to_owned(), &icons::ENVELOPE),
            _ => kind(mime, &a.name),
        };
        let downloadable = a.downloadable && !byteless(&a.mime);
        // The engine refuses a file over its limit before fetching any of it; say so up front.
        let too_large = a.too_large && !demo;
        let busy = match st {
            Some(files::State::Busy { want, received, total, .. }) if *want != files::Want::Peek => Some((*received, total.or(Some(a.size).filter(|n| *n > 0)))),
            _ => None,
        };
        let ready = match st {
            Some(files::State::Ready { path, saved, .. }) => Some((path.clone(), saved.clone())),
            _ => None,
        };
        let failed = match st {
            Some(files::State::Failed { why, .. }) => Some(*why),
            _ => None,
        };
        // What can't be had says why, on the row itself; offline, only fetched files open.
        // Demo mail says so once, under its list; its rows keep their facts.
        let why = if demo {
            None
        } else if !a.downloadable {
            Some("Can't be downloaded".to_owned())
        } else if too_large && ready.is_none() && !a.cached {
            Some(files::Why::TooLarge.sentence().to_owned())
        } else if let Some(w) = failed {
            Some(w.sentence().to_owned())
        } else if offline && ready.is_none() && !a.cached && busy.is_none() {
            Some(match mail.account_trouble(&account) {
                Some(crate::mail::Trouble::SignIn) => "Sign in to this account again to download".to_owned(),
                Some(crate::mail::Trouble::Server) if mail.server_unreachable(&account) => "Downloads when the server answers".to_owned(),
                Some(crate::mail::Trouble::Server) => "Downloads when the account syncs again".to_owned(),
                Some(crate::mail::Trouble::Paused) => "Downloads when the server allows".to_owned(),
                _ => files::Why::Offline.sentence().to_owned(),
            })
        } else {
            None
        };
        let unavailable = ready.is_none() && !a.cached && (offline || too_large);
        let opens = downloadable && busy.is_none() && !unavailable && failed.is_none_or(files::Why::retry);
        let n = here_bytes.unwrap_or(a.size);
        // An IMAP size before fetching counts the encoding: "about".
        let size = if n == 0 { "Empty".to_owned() } else if a.size_estimated && here_bytes.is_none() { format!("about {}", file_size(n)) } else { file_size(n) };
        // Space on a web attachment: where it would open, said here and nowhere else.
        let noted = mail.file_note().is_some_and(|(nm, np)| *nm == id && *np == a.id);
        let meta = match (&busy, &why, &ready) {
            _ if noted && files::shortcut(&a.name, &a.mime) => "A shortcut to a web address: it doesn't open from mail. Save keeps it".to_owned(),
            _ if noted => "Opens in your browser · Return opens it".to_owned(),
            (Some((got, Some(of))), _, _) if sized && *of > 0 && *got > 0 && got <= of => format!("Downloading {} of {}", file_size(*got), file_size(*of)),
            (Some((got, _)), _, _) if *got > 0 => format!("Downloading · {}", file_size(*got)),
            (Some(_), _, _) => "Downloading…".to_owned(),
            (None, Some(w), _) => w.clone(),
            (None, None, Some((_, Some(to)))) => format!("{what} · {size} · Saved to {}", to.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()),
            // What a forwarded message or invitation is, as the engine read it.
            _ => match (&a.message, &a.calendar) {
                (Some(m), _) => [Some(what.clone()), (!m.from.is_empty()).then(|| format!("from {}", m.from)), m.date_ms.map(|d| mail.clock().full_date(d)).or_else(|| (!m.date.is_empty()).then(|| "Date unreadable".to_owned()))].into_iter().flatten().collect::<Vec<_>>().join(" · "),
                (None, Some(c)) => [Some(what.clone()), Some(when_text(mail, (c.start_ms, c.end_ms, c.all_day), (&c.start, &c.end))).filter(|w| !w.is_empty()), (!c.location.is_empty()).then(|| c.location.clone())].into_iter().flatten().collect::<Vec<_>>().join(" · "),
                (None, None) => format!("{what} · {size}"),
            },
        };
        // Its own title (a message's subject, an event's name) over the file's name.
        let title = match (&a.message, &a.calendar) {
            (Some(m), _) if !m.subject.trim().is_empty() => m.subject.clone(),
            (None, Some(c)) if !c.title.trim().is_empty() => c.title.clone(),
            _ => file_name(&a.name, a.original_name.as_deref()),
        };
        // The picture of a fetched image, large enough to recognise (the row taller for it),
        // cropped to fill its square.
        let thumb = match state.picture(&id, &a.id) {
            Some(files::State::Ready { path, .. }) => state.thumb(path, mime, n),
            _ => None,
        };
        let pictured = thumb.is_some();
        let mark = match thumb {
            Some((px, [w, h])) => {
                let s = (PREVIEW / w).max(PREVIEW / h);
                el().size(PREVIEW, PREVIEW).radius(7.0).clip_rounded(7.0).border(1.0, i.edge).center().child(el().size((w * s).round(), (h * s).round()).pixels(&px)).a11y_hidden()
            }
            None => row().size(THUMB, THUMB).radius(6.0).fill(i.chip).center().child(icon(glyph, 15.0).color(i.muted)).a11y_hidden(),
        };
        let mut words = col().gap(1.0).grow(1.0).shrink().min_w(0.0)
            .child(text(title.clone()).font(ty::UI_MEDIUM).color(if opens || busy.is_some() { i.text } else { i.muted }).truncate().a11y_hidden())
            .child(text(meta.clone()).font(ty::META).color(if failed.is_some_and(|w| w != files::Why::Offline) || (too_large && ready.is_none() && !a.cached) { k.c.danger.fg } else { i.faint }).truncate().a11y_hidden());
        if let Some((got, of)) = busy {
            let track = row().key("progress").w(PROGRESS_W).h(2.0).mt(3.0).radius(1.0).fill(i.rule).clip_rounded(1.0).a11y_hidden();
            words = words.child(match of.filter(|n| sized && *n > 0 && got <= *n) {
                Some(of) => track.child(el().w((PROGRESS_W * (got as f32 / of as f32)).max(2.0)).h(2.0).radius(1.0).fill(i.accent)),
                // A quarter-length segment crossing the track, over and over.
                None => track.child(el().w(PROGRESS_W / 4.0).h(2.0).radius(1.0).fill(i.accent).looping(rune::LoopSpec::slide(1.4, [-1.0, 0.0], [4.0, 0.0]))),
            });
        }
        // An attached message whose Date line can't be read says so; the line itself is in the
        // row's details (its tooltip and spoken description), never shown as if it were a date.
        let raw_date = a.message.as_ref().filter(|m| m.date_ms.is_none() && !m.date.trim().is_empty()).map(|m| format!("Its Date line reads: {}", m.date.trim()));
        let label = if title != file_name(&a.name, a.original_name.as_deref()) { format!("{title}, {meta}, {}", file_name(&a.name, a.original_name.as_deref())) } else { format!("{title}, {meta}") };
        let (m_id, p_id) = (id.clone(), a.id.clone());
        let rect_key = format!("{id}/{}", a.id);
        let (qm, qp) = (id.clone(), a.id.clone());
        let mut r = row()
            .key(format!("file-{}", a.id))
            .w_full()
            .min_h(if pictured { PREVIEW + 12.0 } else { ROW_H })
            .on_layout_tx(move |_s: &mut S, r: [f32; 4], tx: &mut Tx| {
                note_file_rect(&rect_key, r);
                tx.live_only();
            })
            .py(4.0)
            .px(6.0)
            .mx(-6.0)
            .gap(10.0)
            .center_y()
            .radius(8.0)
            .label(label.clone())
            .child(mark)
            .child(words);
        if let Some(raw) = raw_date {
            r = r.description(raw.clone()).help(raw);
        }
        if opens {
            r = r
                .role("button")
                .help(format!("Open {}", file_name(&a.name, a.original_name.as_deref())))
                .focusable(true)
                .focus_ring(2.0, 1.0, i.accent)
                .hover_group()
                .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT)
                .cursor(rune::Cursor::Pointer)
                .on_press_tx(move |s: &mut S, tx: &mut Tx| s.send(Event::OpenFile(m_id.clone(), p_id.clone()), tx))
                // Space is Quick Look on a file (Return and a click open it); Space elsewhere
                // pages the conversation.
                .on_key(move |s: &mut S, ev: &rune::KeyEvent, tx: &mut Tx| {
                    let plain = !(ev.mods.cmd || ev.mods.ctrl || ev.mods.alt || ev.mods.shift);
                    if plain && matches!(&ev.key, rune::Key::Text(t) if t == " ") {
                        s.send(Event::QuickLook(qm.clone(), qp.clone()), tx);
                        return true;
                    }
                    // Return opens it, as a click does (Rune presses only on Space).
                    if plain && matches!(ev.key, rune::Key::Enter) {
                        s.send(Event::OpenFile(qm.clone(), qp.clone()), tx);
                        return true;
                    }
                    // N and P from here count from this message (the key goes on to them).
                    if plain && matches!(&ev.key, rune::Key::Text(t) if t == "n" || t == "p") {
                        s.send(Event::KeysIn(qm.clone()), tx);
                    }
                    false
                });
            // A fetched file drags out to Finder or another app, as a copy under its own name.
            if let Some((path, _)) = &ready {
                let (path, name, detected) = (path.clone(), a.name.clone(), here_type.clone().or(Some(a.mime.clone())));
                r = r.drag_out(move |_: &S| files::named_copy(&path, &name, detected.as_deref()).map(|p| rune::DragItem::new().file(p)));
            }
            r = k.interactive(r);
        } else {
            r = r.role("listitem");
        }
        // Stop a download; or Save…, for any file that can be had.
        let (m_id, p_id) = (id.clone(), a.id.clone());
        if busy.is_some() {
            r = r.child(small_button::<S>(k, format!("stop-{}", a.id), &glyphs::CLOSE, None, format!("Stop downloading {}", file_name(&a.name, a.original_name.as_deref())), Event::CancelFile(m_id, p_id)));
        } else if downloadable && failed.is_none_or(files::Why::retry) && !unavailable {
            r = r.child(small_button::<S>(k, format!("save-{}", a.id), &glyphs::FOLDER, Some("Save…"), format!("Save {}…", file_name(&a.name, a.original_name.as_deref())), Event::SaveFile(m_id, p_id)));
        }
        r
    });
    let mut list = col().key("attachments").w_full().pt(4.0).gap(2.0).role("list").label(if files.len() == 1 { "1 attachment".to_owned() } else { format!("{} attachments", files.len()) }).children(run_el).children(rows);
    if files.len() > files::MANY {
        let rest = files.len() - files::FEW;
        let words = if all { "Show fewer files".to_owned() } else { format!("{rest} more files") };
        let m_id = id.clone();
        let more = row()
            .key("more-files")
            .role("button")
            .label(words.clone())
            .expanded(all)
            .h(28.0)
            .px(6.0)
            .mx(-6.0)
            .gap(8.0)
            .center_y()
            .radius(8.0)
            .focusable(true)
            .focus_ring(2.0, 1.0, i.accent)
            .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT)
            .cursor(rune::Cursor::Pointer)
            .child(row().w(THUMB).center().child(icon(if all { &glyphs::CHEVRON_UP } else { &glyphs::CHEVRON_DOWN }, 11.0).color(i.faint)).a11y_hidden())
            .child(text(words).font(ty::UI).color(i.muted).a11y_hidden())
            .on_press_tx(move |s: &mut S, tx: &mut Tx| s.send(Event::AllFiles(m_id.clone()), tx));
        list = list.child(k.interactive(more));
    }
    if files.iter().any(|a| byteless(&a.mime)) {
        list = list.child(row().key("demo-files").h(24.0).center_y().child(text(files::Why::Demo.sentence()).font(ty::META).color(i.faint)));
    }
    Some(list)
}

/// An invitation's time as facts: "Sat 28 Nov, 9:00–10:00", a whole day, or a start.
fn when_text(mail: &Mail, (start_ms, end_ms, all_day): (Option<i64>, Option<i64>, bool), (start, end): (&str, &str)) -> String {
    let c = mail.clock();
    // A whole day is kept as UTC midnight: read it in UTC, as the invitation's own line does,
    // or a zone west of UTC shows the day before.
    let utc = LocalClock::new(c.now_ms, 0);
    match (start_ms, end_ms) {
        (Some(d), _) if all_day => utc.long_date(d),
        (Some(s), Some(t)) if c.start_of_day(s) == c.start_of_day(t) => c.span(s, t),
        (Some(s), Some(t)) => format!("{} – {}", c.full_date(s), c.full_date(t)),
        (Some(s), None) => c.full_date(s),
        // A time in a named zone, as the file writes it.
        (None, _) if !end.is_empty() => format!("{start} – {end}"),
        (None, _) => start.to_owned(),
    }
}

/// An attachment row's own small control: a glyph, with its word where there's room.
fn small_button<S: Host>(k: &Kit, key: String, glyph: &'static Icon, word: Option<&str>, label: String, event: Event) -> El {
    let i = theme::ink(k.dark);
    let mut b = row()
        .key(key)
        .role("button")
        .label(label.clone())
        .help(label)
        .h(28.0)
        .min_w(28.0)
        .px(if word.is_some() { 8.0 } else { 0.0 })
        .gap(6.0)
        .center()
        .radius(7.0)
        .focusable(true)
        .focus_ring(2.0, 1.0, i.accent)
        .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT)
        .cursor(rune::Cursor::Pointer)
        .child(icon(glyph, 13.0).color(i.faint).group_color(i.muted).a11y_hidden());
    if let Some(w) = word {
        b = b.child(text(w).font(ty::META).color(i.muted).a11y_hidden());
    }
    k.interactive(b.on_press_tx(move |s: &mut S, tx: &mut Tx| s.send(event.clone(), tx)))
}

/// An attachment's glyph square or picture, its row's least height, and its progress bar.
const THUMB: f32 = 32.0;
const ROW_H: f32 = 44.0;
/// A downloaded picture's preview in its own row.
const PREVIEW: f32 = 72.0;
/// A picture's preview in a run of them.
const TILE_W: f32 = 112.0;
const TILE_H: f32 = 84.0;

thread_local! {
    /// Each file row's or preview's rectangle (window points) as last laid out: where Quick
    /// Look zooms from. Cleared past a few hundred.
    static FILE_RECTS: std::cell::RefCell<std::collections::HashMap<String, [f32; 4]>> = std::cell::RefCell::new(std::collections::HashMap::new());
}

pub(crate) fn note_file_rect(part: &str, r: [f32; 4]) {
    FILE_RECTS.with_borrow_mut(|m| {
        if m.len() > 256 && !m.contains_key(part) {
            m.clear();
        }
        m.insert(part.to_owned(), r);
    });
}

/// Where a file's row or preview was last drawn (window points), by "<message>/<part>" (parts
/// are numbered within their message).
pub fn file_rect(part: &str) -> Option<[f32; 4]> {
    FILE_RECTS.with_borrow(|m| m.get(part).copied())
}
const PROGRESS_W: f32 = 160.0;

/// Whether a message has a file row to show (inline pictures and signature parts have none).
fn listed_files(h: &inbox_api::Header) -> bool {
    h.attachments.iter().any(|a| !a.inline && files::signature_part(&a.name, &a.mime).is_none())
}

fn is_calendar(mime: &str, name: &str) -> bool {
    crate::mail::invite::calendar_file(mime, name)
}

/// ⌘O, as Superhuman's "open links & attachments": the files of the message the keys are on,
/// else of the newest message shown in full that has any, in their rows' order. One file opens;
/// with more the keys go to the first row (Return opens it, Space shows it, Tab goes on).
fn open_files<S: Host>(s: &mut S, tx: &mut Tx) -> bool {
    let Some((id, parts)) = s.mail().files_to_open() else { return false };
    if let [only] = parts.as_slice() {
        s.send(Event::OpenFile(id, only.clone()), tx);
    } else {
        tx.focus(format!("file-{}", parts[0]), true);
    }
    true
}

/// A text button in the reader's quiet style with its own spoken label and tooltip (the
/// invitation's answers, its page's fold).
fn invite_button<S: Host>(k: &Kit, key: String, words: &str, label: String, help: Option<String>, event: Event) -> El {
    let i = theme::ink(k.dark);
    let mut b = row()
        .key(key)
        .role("button")
        .label(label)
        .h(28.0)
        .px(8.0)
        .center_y()
        .radius(7.0)
        .focusable(true)
        .focus_ring(2.0, 1.0, i.accent)
        .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT)
        .cursor(rune::Cursor::Pointer)
        .child(text(words.to_owned()).font(ty::UI_MEDIUM).color(i.text).a11y_hidden())
        .on_press_tx(move |s: &mut S, tx: &mut Tx| s.send(event.clone(), tx));
    if let Some(h) = help {
        b = b.help(h);
    }
    k.interactive(b)
}

/// What a calendar message says, in one calm block above its text (round 19): the event, who
/// sent it and how many are asked, when in the person's zone (and the organiser's where it
/// reads differently), how often, where, the organiser's own note, and the person's answer:
/// Accept, Maybe, Decline (Y, M, D) where they can answer; what they answered after, with a way
/// to change it. Every word of it is the sender's, cleaned (mail/invite.rs): capped, no
/// direction overrides, never a link.
fn invite<S: Host>(k: &Kit, mail: &Mail, key: &Key, m: &ReaderMessage, look: ReaderLook, original: Option<bool>) -> Option<El> {
    use crate::mail::invite::{self as inv, Kind, Partstat};
    let f = mail.invitation(m)?;
    let i = theme::ink(k.dark);
    let id = m.header.id.clone();
    let account = key.account.clone();
    let mine = |a: &str| mail.is_own_address(a, &account);
    let title = Some(inv::clean(&f.summary, inv::TITLE_MAX)).filter(|t| !t.is_empty()).unwrap_or_else(|| "Untitled event".to_owned());
    let named = |name: &str, address: &str| Some(inv::clean(name, inv::NAME_MAX)).filter(|n| !n.is_empty()).unwrap_or_else(|| inv::clean(address, inv::NAME_MAX));
    let org = f.organizer.as_ref().filter(|o| !o.name.trim().is_empty() || !o.address.trim().is_empty());
    let org_name = org.map(|o| named(&o.name, &o.address));
    let org_mine = org.is_some_and(|o| !o.address.is_empty() && mine(&o.address));
    let me = f.me(&mine);
    let is_org = |a: &inv::Attendee| org.is_some_and(|o| o.address.eq_ignore_ascii_case(&a.address));
    let asked = f.attendees.iter().filter(|a| !is_org(a)).count();
    let others = f.attendees.iter().filter(|a| !is_org(a) && !me.is_some_and(|x| x.address.eq_ignore_ascii_case(&a.address))).count();
    let people = |n: usize| if n == 1 { "1 person".to_owned() } else { format!("{n} people") };
    let you_and = match others {
        0 => "you".to_owned(),
        1 => "you and 1 other".to_owned(),
        n => format!("you and {n} others"),
    };
    // Who sent it and who's asked, in the words of what it is.
    let said = match f.kind {
        Kind::New if org_mine => Some(format!("You invited {}", people(asked))),
        Kind::New => match (&org_name, me.is_some()) {
            (Some(o), true) => Some(format!("{o} invited {you_and}")),
            (Some(o), false) if asked > 0 => Some(format!("Invitation from {o} · {} invited", people(asked))),
            (Some(o), false) => Some(format!("Invitation from {o}")),
            (None, _) if asked > 0 => Some(format!("Invitation · {} invited", people(asked))),
            (None, _) => Some("Invitation".to_owned()),
        },
        Kind::Update => {
            let what = if f.recurrence_id.is_some() { "changed one date of this series" } else { "changed this event" };
            let who = if org_mine { "You".to_owned() } else { org_name.clone().unwrap_or_else(|| "The organizer".to_owned()) };
            let asked_words = if me.is_some() { format!(" · {you_and} invited") } else if asked > 0 { format!(" · {} invited", people(asked)) } else { String::new() };
            Some(format!("{who} {what}{asked_words}"))
        }
        Kind::Cancellation => Some(match &org_name {
            Some(o) if !org_mine => format!("Canceled by {o}"),
            _ => "Canceled".to_owned(),
        }),
        Kind::Reply => f.attendees.first().map(|a| {
            let who = named(&a.name, &a.address);
            match a.partstat {
                Partstat::Accepted => format!("{who} accepted"),
                Partstat::Tentative => format!("{who} answered maybe"),
                Partstat::Declined => format!("{who} declined"),
                Partstat::Delegated => format!("{who} passed it to someone else"),
                _ => format!("{who} answered"),
            }
        }),
        Kind::Other => Some(match &org_name {
            Some(o) => format!("Calendar event from {o}"),
            None => "Calendar event".to_owned(),
        }),
        Kind::Unknown => None,
    };
    let when = f.start.as_ref().map(|s| inv::when_words(mail.clock(), s, f.end.as_ref(), f.all_day)).filter(|w| !w.is_empty());
    let often = f.recurrence.as_ref().and_then(|r| r.words.as_deref()).map(|w| inv::clean(w, inv::PLACE_MAX)).filter(|w| !w.is_empty());
    let place = Some(inv::place(&f.location)).filter(|p| !p.is_empty());
    let note = Some(inv::note(&f.description)).filter(|n| !n.is_empty());
    // What became of it later (cancelled, or changed by a newer request below), and what an
    // update changed from the version before it.
    let since = mail.invitation_since(m, &f);
    let before = (f.kind == Kind::Update).then(|| mail.invitation_before(m, &f)).flatten();
    let changed = before.as_ref().map(|b| inv::changes(mail.clock(), b, &f)).unwrap_or_default();
    // The answer: given here, the person's reply, the file's, or an earlier version's at the same
    // sequence (it stands); an earlier version's at a lower sequence must be given again.
    let answering = f.answerable(&mine);
    let from = mail.my_invitation_answer_from(m, &f, &mine);
    let stands = from.as_ref().is_some_and(|(_, w)| *w == inv::AnswerFrom::Earlier);
    let given = from.map(|(p, _)| p);
    let again = (f.kind == Kind::Update && given.is_none()).then(|| mail.invitation_answered_before(m, &f)).flatten().filter(|(_, s)| *s < f.sequence);
    let held = mail.invitation_held(&id);
    let gone = match (since, f.kind) {
        (Some(Kind::Update), Kind::Cancellation) => Some("Rescheduled since: see the newer invitation below."),
        (Some(Kind::Cancellation), _) => Some("Cancelled since, so there's nothing to answer."),
        (Some(Kind::Update), _) if answering => Some("Changed since: answer the newer invitation below."),
        (_, Kind::Cancellation) => Some("This event won't take place, so there's nothing to answer."),
        _ => None,
    };
    let answer = if let Some(words) = gone {
        Some(text(words).key("invite-gone").font(ty::UI).color(i.muted).wrap().w_full().role("status").label(words))
    } else if !answering {
        None
    } else {
        Some(match given {
            Some(p) => {
                let did = match p {
                    Partstat::Accepted => "You accepted",
                    Partstat::Tentative => "You answered maybe",
                    _ => "You declined",
                };
                let words = if stands { format!("{did}; your answer stands.") } else { format!("{did}.") };
                // While its reply is held, the answer can be taken back with Undo; Change answer
                // comes once it's gone (a second reply then follows the first).
                row()
                    .key("invite-answered")
                    .gap(4.0)
                    .center_y()
                    .child(text(words.clone()).font(ty::UI).color(i.muted).role("status").label(words))
                    .children((!held).then(|| invite_button::<S>(k, format!("invite-change-{id}"), "Change answer", format!("Change your answer to {title}"), None, Event::ChangeInvitationAnswer(id.clone()))))
            }
            None => {
                let lead = match &again {
                    Some((p, _)) => Some(format!(
                        "You {} the earlier version; this change needs your answer again.",
                        match p {
                            Partstat::Accepted => "accepted",
                            Partstat::Tentative => "answered maybe to",
                            _ => "declined",
                        }
                    )),
                    None if mail.invitation_taken_back(&id) => Some("Not answered.".to_owned()),
                    None => None,
                };
                col()
                    .key("invite-answering")
                    .gap(2.0)
                    .children(lead.map(|w| text(w.clone()).key("invite-lead").font(ty::UI).color(i.muted).wrap().w_full().role("status").label(w)))
                    .child(
                        row()
                            .key("invite-answers")
                            .gap(4.0)
                            .ml(-8.0)
                            .center_y()
                            // Y, M and D answer only from here, with the keys on one of the three.
                            .on_key({
                                let id = id.clone();
                                move |s: &mut S, ev: &rune::KeyEvent, tx: &mut Tx| {
                                    let m = ev.mods;
                                    let answer = match &ev.key {
                                        rune::Key::Text(t) if !(m.cmd || m.alt || m.ctrl) && t.eq_ignore_ascii_case("y") => Partstat::Accepted,
                                        rune::Key::Text(t) if !(m.cmd || m.alt || m.ctrl) && t.eq_ignore_ascii_case("m") => Partstat::Tentative,
                                        rune::Key::Text(t) if !(m.cmd || m.alt || m.ctrl) && t.eq_ignore_ascii_case("d") => Partstat::Declined,
                                        _ => return false,
                                    };
                                    if !tx.key_repeat() {
                                        s.send(Event::AnswerInvitation(id.clone(), answer), tx);
                                    }
                                    true
                                }
                            })
                            .child(invite_button::<S>(k, format!("invite-accept-{id}"), "Accept", format!("Accept {title}"), Some("Accept (Y)".into()), Event::AnswerInvitation(id.clone(), Partstat::Accepted)))
                            .child(invite_button::<S>(k, format!("invite-maybe-{id}"), "Maybe", format!("Answer maybe to {title}"), Some("Maybe (M)".into()), Event::AnswerInvitation(id.clone(), Partstat::Tentative)))
                            .child(invite_button::<S>(k, format!("invite-decline-{id}"), "Decline", format!("Decline {title}"), Some("Decline (D)".into()), Event::AnswerInvitation(id.clone(), Partstat::Declined))),
                    )
            }
        })
    };
    // Its file (invite.ics), opened in the calendar app.
    let file = m.header.attachments.iter().find(|a| inv::calendar_file(&a.mime, &a.name) && !a.inline).map(|a| a.id.clone());
    let open = file.map(|part| {
        let mid = m.header.id.clone();
        invite_button::<S>(k, "invite-open".into(), "Open in Calendar", format!("Open {title} in Calendar"), None, Event::OpenFile(mid, part))
    });
    // The invitation's own page, folded under the block when the block says it all.
    let page = original.map(|open| {
        let words = if open { "Hide the original invitation" } else { "Show the original invitation" };
        invite_button::<S>(k, "invite-original".into(), words, words.to_owned(), None, Event::ToggleInvitationOriginal(id.clone()))
    });
    let tail = (open.is_some() || page.is_some()).then(|| row().key("invite-tail").gap(4.0).ml(-8.0).center_y().children(open).children(page));
    let line = |s: String| text(s).font(ty::UI).color(i.muted).wrap().w_full();
    Some(
        row()
            .key("invite")
            .role("group")
            .label(format!("Invitation: {title}"))
            .w_full()
            .gap(12.0)
            .items_start()
            .pt(2.0)
            .child(row().h(look.body.line_height).center_y().child(icon(&icons::CALENDAR, 15.0).color(i.muted).a11y_hidden()))
            .child(
                col()
                    .gap(3.0)
                    .grow(1.0)
                    .shrink()
                    .child(text(title.clone()).key("invite-title").font(weight(look.body, 600.0)).color(i.text).wrap().w_full())
                    .children(said.map(|s| line(s).key("invite-said")))
                    .children((!changed.is_empty()).then(|| line(changed.join(" · ")).key("invite-changed")))
                    .children(when.map(|w| text(w).key("invite-when").font(look.body).color(i.body).wrap().w_full()))
                    .children(often.map(|w| line(w).key("invite-often")))
                    .children(place.map(|p| text(p).key("invite-place").font(look.body).color(i.body).wrap().w_full()))
                    .children(note.map(|n| line(n).key("invite-note").pt(4.0)))
                    .children(answer.map(|a| a.pt(6.0)))
                    .children(tail),
            ),
    )
}

/// "Me" for the person, whichever of their addresses it's from (beside it, as anyone's is).
fn sender_name(mail: &Mail, account: &str, m: &ReaderMessage) -> String {
    let from = &m.header.from;
    if m.from_me {
        return "Me".to_owned();
    }
    match from.address.as_deref().and_then(|a| mail.own_account_for(a, account)) {
        Some(_) => "Me".to_owned(),
        None if from.name.trim().is_empty() || from.address.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(from.name.trim())) => from.address.as_deref().and_then(|a| mail.name_for(a)).or_else(|| from.address.clone().filter(|a| !a.trim().is_empty())).unwrap_or_else(|| "Unknown sender".to_owned()),
        // "Amazon.com via Inbound" is Amazon.com (the relay is in the details); a name that's
        // only "via TeslaNav" is the relay's own name, never a bare "via …".
        None => match relayed(&from.name) {
            Some((own, _)) if !own.is_empty() => own.to_owned(),
            Some((_, relay)) if !relay.is_empty() => relay.to_owned(),
            _ => from.name.clone(),
        },
    }
}

/// A display name that says it was relayed: its own part and the relay's ("Ana via Club" →
/// ("Ana", "Club"); "via TeslaNav" → ("", "TeslaNav")).
pub fn relayed(name: &str) -> Option<(&str, &str)> {
    let t = name.trim();
    if let Some(rest) = t.strip_prefix("via ").or_else(|| t.strip_prefix("Via ")) {
        return Some(("", rest.trim()));
    }
    let lower = t.to_ascii_lowercase();
    let at = lower.rfind(" via ")?;
    Some((t[..at].trim().trim_matches(['\'', '"']), t[at + 5..].trim()))
}

/// The message "New" sits over: the first new to the person after ones they've read.
fn starts_new(mail: &Mail, id: &str) -> bool {
    mail.first_new().and_then(|i| mail.reader().page.as_ref().and_then(|p| p.messages.get(i))).is_some_and(|m| m.header.id == id)
}

fn is_me(mail: &Mail, m: &ReaderMessage) -> bool {
    m.from_me || m.header.from.address.as_deref().is_some_and(|a| mail.own_account(a).is_some())
}

/// The unread mark, hung in the margin to the left of the text.
fn unread_dot(k: &Kit, top: f32) -> El {
    let i = theme::ink(k.dark);
    el().size(6.0, 6.0).radius(3.0).fill(i.accent).pin(Some(-13.0), Some(top), None, None).a11y_hidden()
}

/// How much of its start a folded message's line is set from: twice what its widest shows, since
/// all of it (300 characters) is shaped for each of thirty messages as a conversation opens.
const FOLDED_SHAPED: usize = 160;

/// An earlier message folded to one line: sender, the start of it, a clip if it has files, the
/// date. Pressing opens it.
fn folded<S: Host>(k: &Kit, mail: &Mail, account: &str, m: &ReaderMessage, look: ReaderLook) -> El {
    let i = theme::ink(k.dark);
    let who = sender_name(mail, account, m);
    let me = is_me(mail, m);
    let id = m.header.id.clone();
    let unread = mail.was_unread(m);
    let draft = is_draft(mail, m);
    let h = 36.0;
    let name_w = (look.measure * 0.24).clamp(92.0, 168.0).round();
    // Read as a heading would be, message by message: who, whether it's new, when, how it starts.
    let start: String = m.header.preview.split_whitespace().take(14).collect::<Vec<_>>().join(" ");
    let new = if starts_new(mail, &m.header.id) { "New, " } else { "" };
    let said = if draft { format!("Your draft, {}", mail.clock().full_date(m.header.date)) } else { format!("{new}{who}{}, {}", if unread { ", unread" } else { "" }, mail.clock().full_date(m.header.date)) };
    let at = mail.reader_at() == Some(m.header.id.as_str());
    let reach = bleed(look, 0.0);
    let mut r = row()
        .key(format!("m-{}", m.header.id))
        .role("button")
        .label(if start.is_empty() { said } else { format!("{said}: {start}") })
        .expanded(false)
        .w(reach_width(look, reach))
        .h(h)
        .ml(-reach)
        .px(INSET + reach)
        .gap(14.0)
        .center_y()
        .radius(10.0)
        .focusable(true)
        .focus_ring(2.0, 1.0, i.accent)
        .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT).cursor(rune::Cursor::Pointer);
    if unread {
        r = r.child(unread_dot(k, h / 2.0 - 3.0).ml(INSET + reach));
    }
    // The keys' message: the cursor's fill, as the list's cursor row has.
    if at {
        r = r.fill(i.cursor);
    }
    let name_font = weight(reading::FOLDED, if unread { 560.0 } else if me { 400.0 } else { 510.0 });
    // A sender known only by address shows its name part here (the whole address is in its
    // spoken name and in the message's header).
    let shown_who = if who.contains('@') && !who.contains(' ') { who.split('@').next().unwrap_or(&who).to_owned() } else { who.clone() };
    let r = r
        .child(text(shown_who).font(name_font).color(if me { i.muted } else { i.text }).w(name_w).min_w(name_w).truncate().a11y_hidden())
        // A preview that would show only a few words (a narrow pane, large text) is left out
        // rather than cut to a fragment.
        .children((look.measure - name_w - 2.0 * INSET - 3.0 * 14.0 - 64.0 >= 120.0).then(|| text(m.header.preview.chars().take(FOLDED_SHAPED).collect::<String>()).font(reading::FOLDED).color(i.muted).truncate_fade().grow(1.0).shrink().a11y_hidden()))
        .children((look.measure - name_w - 2.0 * INSET - 3.0 * 14.0 - 64.0 < 120.0).then(|| el().grow(1.0).a11y_hidden()))
        .children(m.header.attachments.iter().any(|a| !a.inline).then(|| icon(&icons::PAPERCLIP, 13.0).color(i.faint).a11y_hidden()))
        // A draft says so where a sent message has its date.
        .child(if draft { text("Draft").font(weight(ty::META, 600.0)).color(i.text).a11y_hidden() } else { text(mail.clock().list_date(m.header.date)).font(ty::META).color(i.faint).a11y_hidden() })
        .on_press_tx(move |s: &mut S, tx| s.send(Event::ToggleMessage(id.clone()), tx));
    k.interactive(r)
}

/// "6 more messages" between the first and the last two of a long run of folded ones, with who
/// wrote them. Pressing shows them all.
fn more_row<S: Host>(k: &Kit, mail: &Mail, account: &str, hidden: &[&ReaderMessage], look: ReaderLook) -> El {
    let i = theme::ink(k.dark);
    let first = hidden.first().map(|m| m.header.id.clone()).unwrap_or_default();
    let mut names: Vec<String> = Vec::new();
    for m in hidden {
        // Names only: an address belongs on the message, not in the summary of a run.
        let n = sender_name(mail, account, m);
        if !names.contains(&n) {
            names.push(n);
        }
    }
    let unread = hidden.iter().filter(|m| mail.was_unread(m)).count();
    let said = format!("{} more messages", hidden.len());
    let r = row()
        .key(format!("run-{first}"))
        .role("button")
        // What it shows, said as it reads: how many, from whom, how many unread.
        .label(format!("Show {said}, from {}{}", names.join(", "), match unread { 0 => String::new(), 1 => ", 1 unread".to_owned(), n => format!(", {n} unread") }))
        .w(reach_width(look, bleed(look, 0.0)))
        .h(40.0)
        .ml(-bleed(look, 0.0))
        .px(INSET + bleed(look, 0.0))
        .gap(12.0)
        .center_y()
        .radius(10.0)
        .focusable(true)
        .focus_ring(2.0, 1.0, i.accent)
        .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT).cursor(rune::Cursor::Pointer)
        .child(text(said).font(weight(ty::UI, 560.0)).color(i.muted).a11y_hidden())
        .child(text(names.join(", ")).font(ty::UI).color(i.faint).truncate().shrink().grow(1.0).a11y_hidden())
        .children((unread > 0).then(|| text(if unread == 1 { "1 unread".to_owned() } else { format!("{unread} unread") }).font(ty::META).color(i.accent).a11y_hidden()))
        .on_press_tx(move |s: &mut S, tx: &mut Tx| {
            tx.instant();
            s.send(Event::ShowRun(first.clone()), tx);
        });
    k.interactive(r)
}

/// Whether a message's start (its preview) is all of its text: its plain text part is no bigger
/// than the start (a "Thanks" sent as "Thanks\r\n"); only HTML: not known.
fn start_is_whole(m: &ReaderMessage, start: &str) -> bool {
    // Its text parts' sizes, when known (a headers-only sync keeps a placeholder of 0 bytes).
    if m.header.parts.iter().any(|p| !p.attachment && p.mime.starts_with("text/") && p.bytes > 0) {
        let plain: u64 = m.header.parts.iter().filter(|p| !p.attachment && p.mime.starts_with("text/plain")).map(|p| p.bytes).sum();
        let html = m.header.parts.iter().any(|p| !p.attachment && p.mime.starts_with("text/html"));
        // The store cuts a start at 48 words or 220 characters, Gmail's snippet near 200: a start
        // that long may be cut, so it isn't counted whole.
        let at_cut = start.split_whitespace().count() >= 48 || start.chars().count() >= 140;
        return plain > 0 && !html && !at_cut && plain as usize <= start.len() + 24;
    }
    // Its parts not known yet (headers only): a short start of a message too small to hold more
    // (the provider's size, headers included, under 2.5 KB, no files) is all of it.
    start.chars().count() < 140 && m.header.attachments.is_empty() && m.header.size_estimate.is_some_and(|n| n <= 2500)
}

/// A message's start (its preview) shown where its text isn't here: as written when it's the
/// whole text (`start_is_whole`); else cut back to a whole word and ended with "…" unless it
/// ends a sentence, so it never reads as the whole message.
fn partial_unless(preview: &str, whole: bool) -> String {
    let t = preview.trim_end();
    if whole {
        return t.to_owned();
    }
    if t.ends_with(['.', '!', '?', '…', '"', '”', ')', ':']) {
        return t.to_owned();
    }
    // The engine cuts a preview at a length: a last word may be half of one.
    let cut = match t.rfind(char::is_whitespace) {
        Some(at) if at >= t.len() * 3 / 5 && t.chars().last().is_some_and(char::is_alphanumeric) => t[..at].trim_end(),
        _ => t,
    };
    format!("{cut}…")
}

/// The space a message's text takes while it's on its way, at the body's line height, as many
/// lines as its text part's size suggests (three when it's unknown), so the page barely moves
/// when the text lands. Empty: the grey placeholder bars that stood in it read as something
/// random opening (Ryan, 2026-12-02: "it's opening some random stuff"); the room alone holds
/// the place, and a screen reader hears that it's loading.
fn loading(_k: &Kit, look: ReaderLook, lines: usize) -> El {
    let line = look.body.line_height;
    col().key("loading").w_full().h(line * lines.max(1) as f32).role("status").label("Loading the message")
}

/// The lines of a message's text past its start (the list's preview), as far as its size tells:
/// what the loading lines under the start should take, so the text landing moves nothing.
fn lines_after_start(m: &ReaderMessage, start: &str) -> usize {
    let parts = m.header.parts.iter().filter(|p| !p.attachment);
    let plain: u64 = parts.clone().filter(|p| p.mime.starts_with("text/plain")).map(|p| p.bytes).sum();
    let html: u64 = parts.filter(|p| p.mime.starts_with("text/html")).map(|p| p.bytes).sum();
    let chars = if plain > 0 { plain } else if html > 0 { html / 3 } else { m.header.size_estimate.map_or(0, |n| u64::from(n).saturating_sub(1500) / 3) };
    (chars as usize).saturating_sub(start.chars().count()).div_ceil(85).min(6)
}

/// How many lines a message's text will take, from its text part's size: about 85 characters
/// to a line at the reading measure. HTML-only mail counts a third of its size as text.
fn estimated_lines(m: &ReaderMessage) -> usize {
    let parts = m.header.parts.iter().filter(|p| !p.attachment);
    let plain: u64 = parts.clone().filter(|p| p.mime.starts_with("text/plain")).map(|p| p.bytes).sum();
    let html: u64 = parts.filter(|p| p.mime.starts_with("text/html")).map(|p| p.bytes).sum();
    // Without part sizes, the provider's estimate of the whole message (headers included).
    let chars = if plain > 0 { plain } else if html > 0 { html / 3 } else { m.header.size_estimate.map_or(0, |n| u64::from(n).saturating_sub(1500) / 3) };
    if chars == 0 { 3 } else { (chars as usize / 85 + 2).clamp(2, 24) }
}

/// A quiet sentence about a message's text, with an optional action after it.
/// The conversation's messages whose text isn't here (not downloaded, or on its way).
fn missing(mail: &Mail) -> Vec<String> {
    // Only those drawn open (folded rows say nothing of their text).
    mail.reader().page.as_ref().map(|p| p.messages.iter().filter(|m| matches!(m.content, inbox_api::ContentState::NotLoaded | inbox_api::ContentState::Loading) && mail.is_expanded(&m.header.id)).map(|m| m.header.id.clone()).collect()).unwrap_or_default()
}

/// Whether this message is the first of the conversation's that aren't here.
fn first_missing(mail: &Mail, id: &str) -> bool {
    missing(mail).first().is_none_or(|f| f == id)
}

fn status_line(k: &Kit, key: &str, said: String) -> El {
    let i = theme::ink(k.dark);
    text(said).key(key.to_owned()).font(ty::UI).color(i.muted).wrap().w_full().role("status")
}

/// Whether a message's parts are known and none of them is text: only then may the reader say
/// it has no text. A message whose parts aren't known yet (its manifest is a placeholder) has
/// text that simply isn't here.
fn known_textless(m: &ReaderMessage) -> bool {
    let parts: Vec<_> = m.header.parts.iter().filter(|p| !p.attachment && !p.mime.eq_ignore_ascii_case("message/rfc822")).collect();
    !parts.is_empty() && !parts.iter().any(|p| p.mime.to_ascii_lowercase().starts_with("text/"))
}

/// A message whose text isn't on this computer: what's known of it (the start the list
/// shows), why the rest isn't here in plain words (not downloaded yet, offline, or what went
/// wrong), and a way to try again. Never "no text" for text that's merely elsewhere.
fn not_here<S: Host>(k: &Kit, mail: &Mail, key: &Key, m: &ReaderMessage, look: ReaderLook, fault: Option<Fault>) -> Option<El> {
    let i = theme::ink(k.dark);
    if fault == Some(Fault::Invalid) && known_textless(m) {
        // A message that's only its files says nothing about text.
        return (!listed_files(&m.header) && mail.invitation(m).is_none()).then(|| status_line(k, "failed", "This message has no text.".to_owned()));
    }
    let offline = mail.offline(&key.account);
    // Opening this one message failed for a reason trying again won't change.
    let lasting = match &fault {
        Some(Fault::Provider(p)) if p.reason == "responseLimit" => Some("This message is too large to open here; its start is above."),
        Some(Fault::Provider(p)) if p.reason == "unreadablePart" => Some("Its text couldn't be read; its start is above."),
        _ => None,
    };
    if let Some(said) = lasting {
        let preview = m.header.preview.trim();
        return Some(
            col()
                .key("failed")
                .w_full()
                .gap(10.0)
                .children((!preview.is_empty()).then(|| text(partial_unless(preview, start_is_whole(m, preview))).key("preview").font(look.body).color(i.body).wrap().w_full().selectable(true).selection_color(k.selection())))
                .child(status_line(k, "failed-why", if preview.is_empty() { said.replace("; its start is above", "") } else { said.to_owned() })),
        );
    }
    let trouble = mail.account_trouble(&key.account);
    let said = match fault {
        // What's really in the way, as the account stands.
        _ if trouble == Some(crate::mail::Trouble::SignIn) => "Sign in to this account again to download this message.".to_owned(),
        // The Mac is online but the account's server doesn't answer: never "offline".
        // Said once for the conversation, on its first message not here (110): the rest show
        // what's known of them.
        _ if fault.is_none() && (offline || mail.server_unreachable(&key.account)) && !first_missing(mail, &m.header.id) => String::new(),
        // The composing agent's one wording for the state (words::not_downloaded).
        _ if mail.server_unreachable(&key.account) => crate::words::not_downloaded(false, true, mail.directory().account(&key.account).map_or("the server", crate::words::server_of)),
        _ if trouble == Some(crate::mail::Trouble::Server) => "This account can't sync right now; it downloads when it can.".to_owned(),
        _ if trouble == Some(crate::mail::Trouble::Paused) => "The server asked Crypt to wait; it downloads when it can.".to_owned(),
        _ if offline => crate::words::not_downloaded(true, false, ""),
        None => "Not downloaded yet.".to_owned(),
        // Tried and refused (the engine couldn't ask for it): the start, and that it failed.
        Some(Fault::Invalid) if mail.download_failed(&m.header.id).is_some() => if m.header.preview.trim().is_empty() { "This message couldn't be downloaded.".to_owned() } else { "This message couldn't be downloaded; its start is above.".to_owned() },
        Some(Fault::Invalid) => "Not downloaded yet.".to_owned(),
        // The server sent it, but garbled (broken base64 or quoted-printable).
        Some(Fault::Provider(p)) if p.kind == inbox_api::FailureKind::InvalidResponse => "Its text couldn't be read.".to_owned(),
        Some(f) => format!("Couldn't download this message. {}", sentence(f)),
    };
    // Signed out, trying again can't work: signing in can.
    if trouble == Some(crate::mail::Trouble::SignIn) {
        let google = mail.directory().account(&key.account).filter(|a| a.info.kind == "google").map(|a| a.info.name.clone());
        let sign_in = row()
            .key("sign-in-again")
            .role("button")
            .label("Sign in again")
            .h(28.0)
            .px(8.0)
            .center_y()
            .radius(7.0)
            .focusable(true)
            .focus_ring(2.0, 1.0, i.accent)
            .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT)
            .cursor(rune::Cursor::Pointer)
            .child(text("Sign in again").font(ty::UI_MEDIUM).color(i.text).a11y_hidden())
            .on_press_tx(move |s: &mut S, tx: &mut Tx| match &google {
                Some(name) => s.account(crate::accounts::Action::SignInAgain(name.clone()), tx),
                None => s.send(Event::OpenSettings, tx),
            });
        let preview = m.header.preview.trim();
        let said = if preview.is_empty() || start_is_whole(m, preview) { said } else { format!("Only its start is here. {said}") };
        return Some(
            col()
                .key("failed")
                .w_full()
                .gap(10.0)
                .children((!preview.is_empty()).then(|| text(partial_unless(preview, start_is_whole(m, preview))).key("preview").font(look.body).color(i.body).wrap().w_full().selectable(true).selection_color(k.selection())))
                .child(row().w_full().gap(6.0).center_y().flex_wrap().role("status").child(text(said).font(ty::UI).color(i.muted).wrap().shrink()).child(k.interactive(sign_in))),
        );
    }
    let (key, id) = (key.clone(), m.header.id.clone());
    let retry = row()
        .key("retry")
        .role("button")
        .label("Try downloading this message again")
        .h(28.0)
        .px(8.0)
        .center_y()
        .radius(7.0)
        .focusable(true)
        .focus_ring(2.0, 1.0, i.accent)
        .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT)
        .cursor(rune::Cursor::Pointer)
        .child(text("Try again").font(ty::UI_MEDIUM).color(i.text).a11y_hidden())
        .on_press_tx(move |s: &mut S, tx: &mut Tx| s.send(Event::Retry(key.clone(), id.clone()), tx));
    let preview = m.header.preview.trim();
    // A start shown says it's only the start (never a body cut mid-sentence as if whole).
    let said = if preview.is_empty() || said.is_empty() || said.contains("its start is above") || start_is_whole(m, preview) { said } else { format!("Only its start is here. {said}") };
    // Said already on the conversation's first message not here: what's known of this one.
    if said.is_empty() {
        return (!preview.is_empty()).then(|| col().key("failed").w_full().child(text(partial_unless(preview, start_is_whole(m, preview))).key("preview").font(look.body).color(i.body).wrap().w_full().selectable(true).selection_color(k.selection())));
    }
    Some(
        col()
            .key("failed")
            .w_full()
            .gap(10.0)
            .children((!preview.is_empty()).then(|| text(partial_unless(preview, start_is_whole(m, preview))).key("preview").font(look.body).color(i.body).wrap().w_full().selectable(true).selection_color(k.selection())))
            .child(
                row()
                    .w_full()
                    .gap(6.0)
                    .center_y()
                    .flex_wrap()
                    .role("status")
                    .child(text(said).font(ty::UI).color(i.muted).wrap().shrink())
                    .child(k.interactive(retry)),
            ),
    )
}

/// Ties a closure's borrow of the host to the view state it returns.
fn view_ref<S: Host, F: for<'a> Fn(&'a S) -> Option<&'a HtmlViewState> + 'static>(f: F) -> ViewRef<S> {
    Rc::new(f)
}
fn view_mut<S: Host, F: for<'a> Fn(&'a mut S) -> Option<&'a mut HtmlViewState> + 'static>(f: F) -> ViewMut<S> {
    Rc::new(f)
}
fn on_html<S: Host>(s: &mut S, event: HtmlViewEvent, tx: &mut Tx) {
    s.html_event(event, tx);
}

/// A message's sender HTML in the body's column, on the reader's own page: the renderer adapts
/// light-designed mail's colours to a dark page itself, so there's no band behind it. One the
/// dark-mode check sent to light paper sits on a sheet of light mode's page (`paper`).
fn html_body<S: Host>(html: &Html, id: &str, v: &HtmlViewState) -> El {
    let (a, b) = (id.to_owned(), id.to_owned());
    html_body_view::<S>(format!("html-{id}"), v, html.scale(), paper(v), view_ref::<S, _>(move |s: &S| s.html().view(&a)), view_mut::<S, _>(move |s: &mut S| s.html_mut().view_mut(&b)), on_html::<S>)
}

/// How far light paper reaches around a message on it, each side: the column's own inset, so the
/// message keeps its place and the sheet fills the reading column exactly, never past it (a
/// newsletter stays in the reading column: Ryan).
const PAPER_PAD: f32 = INSET;

/// The sheet under a message the dark-mode check sent to light paper: exactly light mode's page,
/// undimmed (Ryan, 2026-12-02: "just do it in light mode"), with the padding a page gives it.
fn paper(v: &HtmlViewState) -> Option<Paper> {
    (v.surface_mode() == inbox_html::SurfaceMode::LightPaperCard).then(|| {
        let look = theme::look();
        let fill = theme::palette(theme::Look { dark: false, ..look }).page;
        Paper { fill, pad_x: PAPER_PAD, pad_y: PAPER_PAD, radius: 10.0, border: None, dim: 0.0, under: theme::palette(look).page }
    })
}

/// Quiet images status line in a message's header: hidden in the default automatic-images case
/// (only surfacing if downloads actually failed); appears with "Show" when images are off for
/// this message (Settings › Images off, Spam, or suspicious/impostor mail).
fn images_line<S: Host>(k: &Kit, mail: &Mail, html: &Html, key: &Key, m: &ReaderMessage) -> Option<El> {
    let id = &m.header.id;
    let i = theme::ink(k.dark);
    let guarded = mail.images_guarded(key, m);
    let manual = !mail.auto_images() || guarded;
    // In the default automatic case, stay quiet while images load (they fade in smoothly).
    if html.images_loading(id) {
        return manual.then(|| text("Loading images…").key("images").font(ty::META).color(i.faint));
    }
    let failed = html.images_failed(id);
    let counts = html.picture_counts(id);
    if failed > 0 {
        // Asked for and none came: say so, and offer to ask again.
        let target = id.to_owned();
        let again = row()
            .key("retry-images")
            .role("button")
            .label("Try loading images again")
            .h(28.0)
            .px(8.0)
            .center()
            .radius(6.0)
            .focusable(true)
            .focus_ring(2.0, 1.0, i.accent)
            .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT)
            .cursor(rune::Cursor::Pointer)
            .child(text("Try again").font(ty::META).color(i.muted).a11y_hidden())
            .on_press_tx(move |s: &mut S, _tx: &mut Tx| s.html_mut().retry_images(&target));
        return Some(row().key("images").gap(2.0).my(-4.0).center_y().role("status").child(text(match (failed, counts.arrived) {
            (1, 0) => "An image couldn't load  ·".to_owned(),
            (_, 0) => "Images couldn't load  ·".to_owned(),
            (n, _) => format!("{n} of {} images couldn't load  ·", counts.total.max(n)),
        }).font(ty::META).color(i.faint)).child(k.interactive(again)));
    }
    // "Always show from this sender" only once the person has pressed Show on this message (it
    // takes Show's place), for a sender with an address not trusted yet; it's always in More.
    let always = mail.sender_address(id).filter(|a| !mail.trusts_sender(a)).map(|address| {
        let target = id.to_owned();
        k.interactive(
            row()
                .key("always-images")
                .role("button")
                .label(format!("Always show images from {address}"))
                .h(28.0)
                .px(8.0)
                .center()
                .radius(6.0)
                .focusable(true)
                .focus_ring(2.0, 1.0, i.accent)
                .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT)
                .cursor(rune::Cursor::Pointer)
                .child(text("Always show from this sender").font(ty::META).color(i.muted).a11y_hidden())
                .on_press_tx(move |s: &mut S, tx: &mut Tx| s.send(Event::AllowImages(target.clone(), true), tx)),
        )
    });
    if !html.images_hidden(id) {
        // Only offer "Always show from this sender" when automatic images are off (and never for
        // Spam or suspicious/impostor mail).
        let always = always.filter(|_| !mail.auto_images() && !guarded && mail.showed_images(id) && counts.total > 0)?;
        return Some(row().key("images").gap(2.0).my(-4.0).center_y().child(text("Images shown  ·").font(ty::META).color(i.faint).label("Images shown")).child(always));
    }
    let target = id.to_owned();
    let show = row()
        .key("show-images")
        .role("button")
        .label("Show images")
        .h(28.0)
        .px(8.0)
        .center()
        .radius(6.0)
        .focusable(true)
        .focus_ring(2.0, 1.0, i.accent)
        .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT).cursor(rune::Cursor::Pointer)
        .child(text("Show").font(ty::META).color(i.muted).a11y_hidden())
        .on_press_tx(move |s: &mut S, tx: &mut Tx| s.send(Event::ShowImages(target.clone()), tx));
    // The 28 point target sits in the 20 point line without making it taller.
    // How many pictures are waiting, when the renderer knows ("12 images hidden").
    let n = html.view(id).map_or(0, |v| v.blocked_pictures());
    let said = match n {
        0 => "Images hidden  ·".to_owned(),
        1 => "1 image hidden  ·".to_owned(),
        n => format!("{n} images hidden  ·"),
    };
    let spoken = said.trim_end_matches(['·', ' ']).to_owned();
    Some(row().key("images").gap(2.0).my(-4.0).center_y().flex_wrap().child(text(said).font(ty::META).color(i.faint).label(spoken)).child(k.interactive(show)))
}

/// How long the reader must be still before a fresh Space at its end crosses to the next
/// conversation (a page's glide is shorter).
const SPACE_REST: std::time::Duration = std::time::Duration::from_millis(300);

/// How long a conversation with nothing to scroll must have been shown before a single Space
/// goes on from it: long enough to have read it at a glance (6W2: Enter then Space at once
/// carried the reader past what it had just opened). A second press goes on once the page
/// is at rest.
const SPACE_GLANCE: std::time::Duration = std::time::Duration::from_millis(1000);

thread_local! {
    /// When the conversation now in the reader was put in front of the person: it opened, or
    /// the keys came back to it (Enter, Escape from a reply).
    static SHOWN_AT: std::cell::Cell<Option<rune::time::Instant>> = const { std::cell::Cell::new(None) };
    /// A Space at the end that was held back (`key_str` of its conversation): the next fresh
    /// press there goes on.
    static SPACE_HELD: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The reader takes the keys (the app calls it on `FocusTarget::Reader`): Space's rest and
/// glance count from now.
pub fn reader_took_keys() {
    let now = rune::time::Instant::now();
    SHOWN_AT.set(Some(now));
    MOVED_AT.set(Some(now));
    SPACE_HELD.set(None);
}

thread_local! {
    /// The person has scrolled this conversation upward since it opened.
    static SCROLLED_UP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// When the reader last moved: a page, a scroll, a conversation opening in it.
    static MOVED_AT: std::cell::Cell<Option<rune::time::Instant>> = const { std::cell::Cell::new(None) };
}

thread_local! {
    /// The reader's scroll as last reported: its conversation (`key_str`), offset, most and
    /// viewport height.
    static SCROLL: std::cell::RefCell<Option<(String, f32, f32, f32)>> = const { std::cell::RefCell::new(None) };
}

thread_local! {
    /// Each formatted message's body: its top on screen (window points) and how much of its
    /// top is trimmed; and the reader's viewport top.
    static ROOMS: std::cell::RefCell<std::collections::HashMap<String, (f32, f32)>> = std::cell::RefCell::new(std::collections::HashMap::new());
    static VIEW_TOP: std::cell::Cell<f32> = const { std::cell::Cell::new(0.0) };
}

thread_local! {
    /// Each message shown in full: its top where it was last drawn (window points).
    static TOPS: std::cell::RefCell<std::collections::HashMap<String, f32>> = std::cell::RefCell::new(std::collections::HashMap::new());
}

/// How far below the reader's top message `id` was last drawn, if it was.
pub fn message_top(id: &str) -> Option<f32> {
    TOPS.with_borrow(|m| m.get(id).copied()).map(|y| y - VIEW_TOP.get())
}

/// Brings a formatted message's match into view: `at` is its rectangle in points from the top
/// of the message's HTML; it sits `below` points under the reader's top, as a plain match does.
pub fn reveal_in_html(id: &str, at: [f32; 4], below: f32, tx: &mut Tx) {
    let Some((room, trim)) = ROOMS.with_borrow(|m| m.get(id).copied()) else { return };
    let Some((_, offset)) = reader_scroll() else { return };
    let y = offset + (room - VIEW_TOP.get()) - trim + at[1];
    tx.scroll_to_y(KEY, (y - below).max(0.0));
}

/// Pictures landed in formatted mail: the reader scrolls by however much the words at its top
/// moved, so the person keeps their place (`Html::follow`). Only for a message whose body
/// starts above the viewport's top: one below it moves nothing that's being read.
fn html_trim(v: &HtmlViewState) -> f32 {
    // On paper the message starts the sheet's padding below the room's top, untrimmed.
    if paper(v).is_some() {
        return -PAPER_PAD;
    }
    // Always clamp by the first accessible element's top (including images) so a top logo with
    // transparent top pixels or a transitioning placeholder keeps the exact same trim before and
    // after remote images load.
    let first = v.accessible().iter().map(|n| n.rect[1]).fold(f32::INFINITY, f32::min);
    let blank = v.leading_blank_pt().min(first);
    if blank.is_finite() && blank > LEAD_KEEP { (blank - LEAD_KEEP).floor() } else { 0.0 }
}

pub fn keep_place(html: &Html, tx: &mut Tx) {
    let ids = html.relaid();
    if ids.is_empty() {
        return;
    }
    let Some((_, offset)) = reader_scroll() else { return };
    // Never scroll when the reader is at the top of the conversation: anchoring while at offset 0
    // would push the title, header, and body upward as images land.
    if offset <= 0.5 {
        return;
    }
    let top = VIEW_TOP.get();
    let mut by = 0.0;
    for id in ids {
        let Some((room, old_trim)) = ROOMS.with_borrow(|m| m.get(&id).copied()) else { continue };
        let new_trim = html.view(&id).map_or(old_trim, html_trim);
        if let Some(delta) = html.scroll_delta(&id, room, top, old_trim, new_trim) {
            by += delta;
        }
    }
    if by.abs() > 0.5 {
        tx.scroll_to_with(KEY, 0.0, (offset + by).max(0.0), rune::Spring::NONE);
    }
}

/// Where the reader is scrolled, for the person's place (`Mail::note_place`).
pub fn reader_scroll() -> Option<(String, f32)> {
    SCROLL.with_borrow(|s| s.as_ref().map(|(k, y, _, _)| (k.clone(), *y)))
}

thread_local! {
    /// The conversation's find while one message's text is drawn: the words, which of this
    /// message's matches is current, and how many of its matches were drawn so far (Mail
    /// counts them in the same order: `Mail::thread_matches`).
    static FIND: std::cell::RefCell<Option<(String, Option<usize>, usize, (rune::Color, rune::Color, rune::Color))>> = const { std::cell::RefCell::new(None) };
}

/// Marks of the find's matches in `s`, the current one ringed and keyed for scrolling to it.
/// Find's one design for a mark (94), in plain text and formatted mail alike: every match a
/// quiet tint of the person's accent under its words (20% in light, 34% in dark), the current
/// one a stronger tint (34%, 50%) ringed 1.5 pt in the accent itself. The text keeps its colour.
pub fn find_ink(k: &Kit) -> (rune::Color, rune::Color, rune::Color) {
    let i = theme::ink(k.dark);
    let (quiet, strong) = if k.dark { (0.34, 0.5) } else { (0.2, 0.34) };
    (k.alpha(i.accent, quiet), k.alpha(i.accent, strong), i.accent)
}

fn find_marks(s: &str) -> Vec<rune::TextHighlight> {
    FIND.with_borrow_mut(|f| {
        let Some((query, current, seen, (quiet, strong, ring))) = f.as_mut() else { return Vec::new() };
        crate::mail::find_in(s, query)
            .into_iter()
            .map(|r| {
                let nth = *seen;
                *seen += 1;
                if Some(nth) == *current { rune::TextHighlight::new(r, *strong).ring(*ring, 1.5).key(crate::mail::FIND_CURRENT) } else { rune::TextHighlight::new(r, *quiet) }
            })
            .collect()
    })
}

/// One paragraph of plain text with its links live: the accent, underlined under the pointer,
/// opened in the browser. Code-like tokens (addresses, URLs, timestamps) stay whole on a line;
/// a token wider than any line breaks at its slashes, or anywhere as a last resort.
fn paragraph<S: Host>(k: &Kit, s: &str, refs: &[(String, String)], font: TextStyle, color: rune::Color, measure: f32) -> El {
    let i = theme::ink(k.dark);
    let mut linked = quote::linkify(s, refs);
    let line = (measure / (font.size * 0.56)).max(8.0) as usize;
    let shown = quote::keep_tokens(&linked.text, &mut linked.links, line);
    let mut spans: Vec<Span> = linked.links.iter().map(|(r, _)| Span::new(r.start, r.end).color(i.accent)).collect();
    // Markdown's `inline code`: fixed-width, the backticks kept as written (a face, nothing more).
    if CODE_SPANS.get() {
        let mut start = 0;
        for line in shown.split('\n') {
            spans.extend(crate::mail::machine::code_spans(line).map(|r| Span::new(start + r.start, start + r.end).mono()));
            start += line.len() + 1;
        }
    }
    let marks = find_marks(&shown);
    // Each link's words, for its menu's Copy Link Text.
    let words: Vec<(String, String)> = linked.links.iter().map(|(r, u)| (u.clone(), shown.get(r.clone()).unwrap_or("").replace(['\u{2060}', '\u{200b}'], ""))).collect();
    let mut t = rich(shown, spans).font(font).color(color).selectable(true).selection_color(k.selection()).w_full().wrap_anywhere().copy_breaks(2, 2).text_highlights(marks);
    for (r, url) in &linked.links {
        let shown = url.strip_prefix("mailto:").unwrap_or(url);
        t = t.link(Link::new(r.clone(), url.clone()).hover(LinkPaint::new().underline(i.accent)).help(shown.chars().take(120).collect::<String>()));
    }
    if !linked.links.is_empty() {
        let menus = rune::popup_menu_supported();
        t = t.on_link(|s: &mut S, url: &str, tx: &mut Tx| s.html_event(HtmlViewEvent::OpenLink(url.to_owned()), tx));
        // A right-click on one (or the Menu key with the keys on it): the link's menu, with its words.
        if menus {
            t = t.on_link_secondary(move |s: &mut S, url: &str, p: rune::PointerPress, tx: &mut Tx| {
                let words = words.iter().find(|(u, _)| u == url).map(|(_, w)| w.clone()).unwrap_or_default();
                s.html_event(HtmlViewEvent::Menu(inbox_html_rune::MenuAt { link: Some(url.to_owned()), words, selection: None, at: (p.x, p.y) }), tx);
            });
        }
    }
    t.dir_by_paragraph()
}

/// Lines set as they were typed, a long run folded after twelve lines with "Show all N lines"
/// under them (the message's own choice, `CODE_FOLD`, opens it).
fn folded_code<S: Host>(k: &Kit, s: &str, size: f32, color: rune::Color) -> El {
    let lines: Vec<&str> = s.lines().collect();
    let n = lines.iter().filter(|l| !l.trim().is_empty()).count();
    let fold = CODE_FOLD.with_borrow(|f| f.clone()).filter(|(_, open)| !open && n >= crate::mail::machine::CODE_FOLD_MIN);
    match fold {
        Some((id, _)) => {
            // Through the twelfth line with words on it, the count the label gives.
            let upto = lines.iter().enumerate().filter(|(_, l)| !l.trim().is_empty()).nth(crate::mail::machine::CODE_FOLD_KEEP - 1).map_or(lines.len(), |(i, _)| i + 1);
            let kept = lines[..upto].join("\n");
            col().w_full().gap(4.0).child(preformatted::<S>(k, &kept, size, color)).child(show_code::<S>(k, id, n))
        }
        None => preformatted::<S>(k, s, size, color),
    }
}

/// "Show all N lines" under a folded run of code, a quiet link in the accent.
fn show_code<S: Host>(k: &Kit, id: String, n: usize) -> El {
    let i = theme::ink(k.dark);
    let said = format!("Show all {n} lines");
    text(said.clone())
        .key("show-code")
        .font(ty::UI)
        .color(i.accent)
        .role("button")
        .label(said)
        .focusable(true)
        .focus_ring(2.0, 1.0, i.accent)
        .on_press_tx(move |s: &mut S, tx: &mut Tx| {
            tx.instant();
            s.send(Event::ShowCode(id.clone()), tx);
        })
}

/// Lines whose spacing is their meaning (a table, a diagram, code), in a fixed-width face a step
/// smaller, never reflowed: wider than the column, they scroll sideways on their own.
fn preformatted<S: Host>(k: &Kit, s: &str, size: f32, color: rune::Color) -> El {
    // Box drawing (┌─┐│└┘) joins only in a face that has those characters at the line's full
    // height: the system's own fixed-width face (SF Mono), lines set at its natural height.
    let boxes = s.chars().any(|c| ('\u{2500}'..='\u{257f}').contains(&c));
    let px = (size * 0.82).round();
    let (font, spans) = if boxes {
        (TextStyle::new(px, 400.0).lh((px * 1.2).round()).family(rune::Family::SystemMono), Vec::new())
    } else {
        (TextStyle::new(px, 400.0).lh((size * 1.25).round()), vec![Span::new(0, s.len()).mono()])
    };
    let t = text(s.to_owned()).spans(spans).font(font).color(color).selectable(true).selection_color(k.selection()).copy_breaks(2, 2).text_highlights(find_marks(s));
    col().key("pre").w_full().scroll_x().child(t)
}

struct HtmlImg {
    src: String,
    alt: String,
    title: String,
    width: Option<f32>,
    height: Option<f32>,
}

fn decode_html_attr(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
}

fn parse_html_dim(val: &str) -> Option<f32> {
    let v = val.trim().trim_end_matches("px").trim();
    let n: f32 = v.parse().ok()?;
    (1.0..=4096.0).contains(&n).then_some(n)
}

fn parse_html_imgs(html: &[u8]) -> Vec<HtmlImg> {
    let Ok(s) = std::str::from_utf8(html) else { return Vec::new() };
    let lower = s.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find("<img") {
        let start = pos + rel;
        let after = lower.as_bytes().get(start + 4).copied();
        if !matches!(after, Some(b' ' | b'\t' | b'\n' | b'\r' | b'/' | b'>')) {
            pos = start + 4;
            continue;
        }
        let Some(end_rel) = s[start..].find('>') else { break };
        let tag = &s[start + 4..start + end_rel];
        pos = start + end_rel + 1;
        let mut img = HtmlImg { src: String::new(), alt: String::new(), title: String::new(), width: None, height: None };
        let bytes = tag.as_bytes();
        let mut j = 0;
        while j < bytes.len() {
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\n' | b'\r' | b'/') {
                j += 1;
            }
            let name_start = j;
            while j < bytes.len() && !matches!(bytes[j], b'=' | b' ' | b'\t' | b'\n' | b'\r' | b'/') {
                j += 1;
            }
            let name = &tag[name_start..j];
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\n' | b'\r') {
                j += 1;
            }
            if j >= bytes.len() || bytes[j] != b'=' {
                continue;
            }
            j += 1;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\n' | b'\r') {
                j += 1;
            }
            let val = if j < bytes.len() && matches!(bytes[j], b'"' | b'\'') {
                let q = bytes[j];
                j += 1;
                let vs = j;
                while j < bytes.len() && bytes[j] != q {
                    j += 1;
                }
                let v = &tag[vs..j];
                if j < bytes.len() {
                    j += 1;
                }
                v
            } else {
                let vs = j;
                while j < bytes.len() && !matches!(bytes[j], b' ' | b'\t' | b'\n' | b'\r') {
                    j += 1;
                }
                &tag[vs..j]
            };
            if name.eq_ignore_ascii_case("src") {
                img.src = decode_html_attr(val).trim().to_owned();
            } else if name.eq_ignore_ascii_case("alt") {
                img.alt = decode_html_attr(val).trim().to_owned();
            } else if name.eq_ignore_ascii_case("title") {
                img.title = decode_html_attr(val).trim().to_owned();
            } else if name.eq_ignore_ascii_case("width") {
                img.width = parse_html_dim(val);
            } else if name.eq_ignore_ascii_case("height") {
                img.height = parse_html_dim(val);
            }
        }
        if !img.src.is_empty() {
            out.push(img);
        }
        if out.len() >= 128 {
            break;
        }
    }
    out
}

fn percent_decode_cid(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(val) = u8::from_str_radix(&raw[i + 1..i + 3], 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn apply_html_dims([nw, nh]: [f32; 2], w: Option<f32>, h: Option<f32>) -> [f32; 2] {
    match (w, h) {
        (Some(w), Some(h)) => [w, h],
        (Some(w), None) if nw > 0.0 => [w, (nh * (w / nw)).max(1.0)],
        (None, Some(h)) if nh > 0.0 => [(nw * (h / nh)).max(1.0), h],
        _ => [nw, nh],
    }
}

/// Resolves `[image: alt]` (Gmail) and `[cid:…]` (Outlook) placeholders in plain text against the
/// message's inline `cid:` parts and image attachments.
pub(super) struct InlineCtx<'a> {
    mail: &'a Mail,
    m: &'a ReaderMessage,
    html_imgs: std::cell::OnceCell<Vec<HtmlImg>>,
    used_cids: std::cell::RefCell<std::collections::HashSet<String>>,
    used_files: std::cell::RefCell<std::collections::HashSet<String>>,
    used_html: std::cell::RefCell<std::collections::HashSet<usize>>,
}

impl<'a> InlineCtx<'a> {
    pub(super) fn new(mail: &'a Mail, m: &'a ReaderMessage) -> Self {
        Self {
            mail,
            m,
            html_imgs: std::cell::OnceCell::new(),
            used_cids: std::cell::RefCell::new(std::collections::HashSet::new()),
            used_files: std::cell::RefCell::new(std::collections::HashSet::new()),
            used_html: std::cell::RefCell::new(std::collections::HashSet::new()),
        }
    }

    pub(super) fn used_file(&self, part_id: &str) -> bool {
        self.used_files.borrow().contains(part_id)
    }

    fn imgs(&self) -> &[HtmlImg] {
        self.html_imgs.get_or_init(|| self.mail.html_body(&self.m.header.id).map(|b| parse_html_imgs(b.whole())).unwrap_or_default())
    }

    fn decode_cid(&self, cid_raw: &str, w: Option<f32>, h: Option<f32>) -> Option<(rune::Pixels, [f32; 2])> {
        let cid = percent_decode_cid(cid_raw).trim().trim_start_matches('<').trim_end_matches('>').to_ascii_lowercase();
        let stem = cid.split('@').next().unwrap_or(&cid);
        if let Some(body) = self.mail.html_body(&self.m.header.id) {
            let found = body
                .inline
                .iter()
                .find(|p| p.content_id.eq_ignore_ascii_case(&cid))
                .or_else(|| body.inline.iter().find(|p| p.content_id.split('@').next().is_some_and(|s| s.eq_ignore_ascii_case(stem))));
            if let Some(part) = found {
                self.used_cids.borrow_mut().insert(part.content_id.to_ascii_lowercase());
                let key = format!("{}/cid/{}", self.m.header.id, part.content_id);
                return self.mail.files().inline_image(&key, &part.mime, &part.bytes).map(|(px, sz)| (px, apply_html_dims(sz, w, h)));
            }
        }
        self.match_attachment(stem, w, h)
    }

    fn match_attachment(&self, needle: &str, w: Option<f32>, h: Option<f32>) -> Option<(rune::Pixels, [f32; 2])> {
        if needle.is_empty() {
            return None;
        }
        let found = self.m.header.attachments.iter().find(|a| {
            if !a.mime.starts_with("image/") {
                return false;
            }
            let names = [Some(a.name.as_str()), a.original_name.as_deref()];
            names.into_iter().flatten().any(|n| {
                let n = n.trim();
                n.eq_ignore_ascii_case(needle) || n.rsplit_once('.').is_some_and(|(s, _)| s.eq_ignore_ascii_case(needle))
            })
        })?;
        self.used_files.borrow_mut().insert(found.id.clone());
        match self.mail.files().picture(&self.m.header.id, &found.id) {
            Some(files::State::Ready { path, detected, bytes, .. }) => {
                self.mail.files().photo(path, detected.as_deref().unwrap_or(&found.mime), *bytes).map(|(px, sz)| (px, apply_html_dims(sz, w, h)))
            }
            _ => None,
        }
    }

    fn resolve(&self, r: quote::ImageRef<'_>) -> Option<(rune::Pixels, [f32; 2], String)> {
        match r {
            quote::ImageRef::Cid(raw) => {
                let cid = raw.trim().trim_start_matches('<').trim_end_matches('>').to_ascii_lowercase();
                let (alt, w, h) = self
                    .imgs()
                    .iter()
                    .find(|i| i.src.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("cid:")) && percent_decode_cid(&i.src[4..]).trim().eq_ignore_ascii_case(&cid))
                    .map(|i| (if !i.alt.is_empty() { i.alt.clone() } else { i.title.clone() }, i.width, i.height))
                    .unwrap_or_default();
                let (px, sz) = self.decode_cid(&cid, w, h)?;
                let label = if !alt.is_empty() { alt } else { cid.split('@').next().unwrap_or("Inline image").to_owned() };
                Some((px, sz, label))
            }
            quote::ImageRef::Alt(alt) => {
                let alt = alt.trim();
                // 1. Check HTML <img> matching this alt/title.
                if !alt.is_empty() {
                    let imgs = self.imgs();
                    if let Some((idx, img)) = imgs.iter().enumerate().find(|(idx, i)| !self.used_html.borrow().contains(idx) && (i.alt.eq_ignore_ascii_case(alt) || i.title.eq_ignore_ascii_case(alt))) {
                        self.used_html.borrow_mut().insert(idx);
                        if img.src.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("cid:")) {
                            let (px, sz) = self.decode_cid(&img.src[4..], img.width, img.height)?;
                            return Some((px, sz, alt.to_owned()));
                        }
                        // Explicitly remote (https://…): no local cid/attachment part, drop cleanly.
                        return None;
                    }
                }
                // 2. Attachment filename matching alt.
                if let Some((px, sz)) = self.match_attachment(alt, None, None) {
                    return Some((px, sz, alt.to_owned()));
                }
                // 3. Next unused inline cid part in message order (when HTML didn't claim alt as remote).
                if let Some(body) = self.mail.html_body(&self.m.header.id)
                    && let Some(part) = body.inline.iter().find(|p| !self.used_cids.borrow().contains(&p.content_id.to_ascii_lowercase()))
                {
                    let (w, h) = self
                        .imgs()
                        .iter()
                        .find(|i| i.src.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("cid:")) && percent_decode_cid(&i.src[4..]).trim().eq_ignore_ascii_case(&part.content_id))
                        .map(|i| (i.width, i.height))
                        .unwrap_or((None, None));
                    self.used_cids.borrow_mut().insert(part.content_id.to_ascii_lowercase());
                    let key = format!("{}/cid/{}", self.m.header.id, part.content_id);
                    if let Some((px, sz)) = self.mail.files().inline_image(&key, &part.mime, &part.bytes) {
                        return Some((px, apply_html_dims(sz, w, h), if alt.is_empty() { "Inline image".to_owned() } else { alt.to_owned() }));
                    }
                }
                // 4. Text-only fallback: next unused inline image attachment.
                if self.mail.html_body(&self.m.header.id).is_none()
                    && let Some(a) = self.m.header.attachments.iter().find(|a| a.inline && a.mime.starts_with("image/") && !self.used_files.borrow().contains(&a.id))
                {
                    self.used_files.borrow_mut().insert(a.id.clone());
                    if let Some(files::State::Ready { path, detected, bytes, .. }) = self.mail.files().picture(&self.m.header.id, &a.id)
                        && let Some((px, sz)) = self.mail.files().photo(path, detected.as_deref().unwrap_or(&a.mime), *bytes)
                    {
                        return Some((px, sz, if alt.is_empty() { file_name(&a.name, a.original_name.as_deref()) } else { alt.to_owned() }));
                    }
                }
                None
            }
        }
    }
}

fn inline_image_el(px: &rune::Pixels, [nw, nh]: [f32; 2], alt: &str, measure: f32) -> El {
    let max_w = measure.max(32.0);
    let scale = if nw > max_w && nw > 0.0 { max_w / nw } else { 1.0 };
    let w = (nw * scale).round().max(1.0);
    let h = (nh * scale).round().max(1.0);
    let label = if alt.trim().is_empty() { "Inline image".to_owned() } else { alt.trim().to_owned() };
    el().size(w, h)
        .radius(4.0)
        .clip_rounded(4.0)
        .role("img")
        .label(label)
        .child(el().size(w, h).pixels(px).a11y_hidden())
}

/// Renders one paragraph of plain text, turning `[image: …]` and `[cid:…]` placeholders into the
/// matching inline image (at its natural size up to `measure`) or dropping them without leaving
/// stray blank lines behind.
pub(super) fn text_paragraph_els<S: Host>(
    k: &Kit,
    para: &str,
    refs: &[(String, String)],
    font: TextStyle,
    color: rune::Color,
    measure: f32,
    inline: Option<&InlineCtx<'_>>,
) -> Vec<El> {
    if !quote::has_image_placeholder(para) {
        return vec![paragraph::<S>(k, para, refs, font, color, measure)];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let flush = |cur: &mut String, out: &mut Vec<El>| {
        let trimmed = cur.trim_matches('\n');
        if !trimmed.trim().is_empty() {
            out.push(paragraph::<S>(k, trimmed, refs, font, color, measure));
        }
        cur.clear();
    };
    for line in para.split('\n') {
        if !quote::has_image_placeholder(line) {
            if !cur.is_empty() {
                cur.push('\n');
            }
            cur.push_str(line);
            continue;
        }
        let segs = quote::split_image_placeholders(line);
        let mut line_buf = String::new();
        let mut had_image = false;
        for seg in segs {
            match seg {
                quote::TextSegment::Text(t) => {
                    if !line_buf.is_empty() && !line_buf.ends_with(' ') && !t.starts_with(' ') && !t.is_empty() {
                        line_buf.push(' ');
                    }
                    line_buf.push_str(t);
                }
                quote::TextSegment::Image(img_ref) => {
                    if let Some((px, sz, label)) = inline.and_then(|ctx| ctx.resolve(img_ref)) {
                        had_image = true;
                        let before = line_buf.trim();
                        if !before.is_empty() {
                            if !cur.is_empty() {
                                cur.push('\n');
                            }
                            cur.push_str(before);
                        }
                        line_buf.clear();
                        flush(&mut cur, &mut out);
                        out.push(inline_image_el(&px, sz, &label, measure));
                    }
                }
            }
        }
        let rem = line_buf.trim();
        if !rem.is_empty() {
            if !cur.is_empty() {
                cur.push('\n');
            }
            cur.push_str(rem);
        } else if !had_image {
            // Line consisted solely of dropped placeholder(s): omit the empty line cleanly.
        }
    }
    flush(&mut cur, &mut out);
    if out.len() > 1 {
        vec![col().w_full().gap(8.0).children(out)]
    } else {
        out
    }
}

fn drive_file_glyph(title: &str, url: &str, service: &str) -> &'static Icon {
    if url.to_ascii_lowercase().contains("/folders/") {
        return &glyphs::FOLDER;
    }
    let ext = title.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "heic" | "svg") {
        &glyphs::FILE_IMAGE
    } else if matches!(ext.as_str(), "pdf" | "doc" | "docx" | "txt" | "md" | "rtf") || service == "Google Docs" {
        &glyphs::FILE_TEXT
    } else {
        &glyphs::FILE
    }
}

/// Quiet native file row for a Google Drive / Docs / Sheets / Slides link in plain text.
pub(super) fn drive_file_row<S: Host>(k: &Kit, spec: &str, idx: usize) -> El {
    let mut parts = spec.splitn(3, '\u{0}');
    let title = parts.next().unwrap_or("").to_owned();
    let url = parts.next().unwrap_or("").to_owned();
    let service = parts.next().unwrap_or("Google Drive").to_owned();
    let i = theme::ink(k.dark);
    let glyph = drive_file_glyph(&title, &url, &service);
    let mark = row().size(28.0, 28.0).radius(6.0).fill(i.chip).center().child(icon(glyph, 14.0).color(i.muted)).a11y_hidden();
    let words = col()
        .gap(1.0)
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .child(text(title.clone()).font(ty::UI_MEDIUM).color(i.text).group_color(i.accent).truncate().a11y_hidden())
        .child(text(service.clone()).font(ty::META).color(i.faint).truncate().a11y_hidden());
    let open_url = url.clone();
    let menu_url = url.clone();
    let menu_words = title.clone();
    let mut r = row()
        .key(format!("drive-{idx}"))
        .w_full()
        .max_w(420.0)
        .min_h(ROW_H)
        .py(6.0)
        .px(10.0)
        .gap(10.0)
        .center_y()
        .radius(8.0)
        .border(1.0, i.edge)
        .role("link")
        .label(format!("{title}, {service}"))
        .help(url.chars().take(120).collect::<String>())
        .focusable(true)
        .focus_ring(2.0, 1.0, i.accent)
        .hover_group()
        .cursor(rune::Cursor::Pointer)
        .child(mark)
        .child(words)
        .on_press_tx(move |s: &mut S, tx: &mut Tx| s.html_event(HtmlViewEvent::OpenLink(open_url.clone()), tx));
    if rune::popup_menu_supported() {
        r = r.on_secondary_press(move |s: &mut S, p, tx| {
            s.html_event(HtmlViewEvent::Menu(inbox_html_rune::MenuAt { link: Some(menu_url.clone()), words: menu_words.clone(), selection: None, at: (p.x, p.y) }), tx);
        });
    }
    k.interactive(r)
}

/// Blocks of a message's text: paragraphs with room between them, quoted lines a step back and
/// in, an attribution or a forward's headers as a quiet line, Google Drive/Docs links as quiet
/// file rows, inline images where matched, tables and diagrams as they were typed. Copying takes
/// the text as written, without the invisible marks that keep tokens whole.
#[allow(clippy::too_many_arguments)]
fn prose<S: Host>(k: &Kit, blocks: &[Block], refs: &[(String, String)], body: TextStyle, quote_font: TextStyle, base: u8, measure: f32, inline: Option<&InlineCtx<'_>>) -> El {
    let i = theme::ink(k.dark);
    let gap = (body.line_height * reading::PARAGRAPH).round();
    let mut c = col().w_full().gap(gap).selection_group(true).selection_copy(|sel: &rune::TextSelection| Some(sel.text().replace(['\u{2060}', '\u{200b}'], "")));
    let mut idx = 0;
    while idx < blocks.len() {
        let b = &blocks[idx];
        let depth = b.level.saturating_sub(base).min(4);
        let indent = f32::from(depth) * 16.0;
        let quoted = b.level > 0;
        match b.kind {
            Kind::Attribution => c = c.child(text(b.text.clone()).font(ty::UI).color(i.faint).wrap().w_full().selectable(true).pl(indent).text_highlights(find_marks(&b.text))),
            // A forward's headers as written, each on its line, in the secondary tone.
            Kind::Forward => {
                c = c.child(col().w_full().pl(indent).child(text(b.text.clone()).font(ty::UI).color(i.muted).wrap().w_full().selectable(true).text_highlights(find_marks(&b.text))));
            }
            Kind::Pre => {
                let (size, color) = if quoted { (quote_font.size, i.muted) } else { (body.size, i.body) };
                c = c.child(col().w_full().pl(indent).child(folded_code::<S>(k, &b.text, size, color)));
            }
            // Code: fixed-width, never reflowed, wider lines scroll sideways; its fences as
            // written. A face, never a decoration a reader could take for the sender's.
            // A long run folds after twelve lines, as a quote does (a help dump of forty
            // options reads as noise); "Show all N lines" shows the rest.
            Kind::Code => {
                c = c.child(col().w_full().pl(indent).child(folded_code::<S>(k, &b.text, body.size, i.body)));
            }
            // A heading by weight alone, its hashes kept.
            Kind::Heading => {
                c = c.child(text(b.text.clone()).font(weight(body, 620.0)).color(i.body).wrap().w_full().selectable(true).pl(indent).text_highlights(find_marks(&b.text)));
            }
            Kind::Item => {
                let (marker, words) = b.text.split_once('\u{0}').unwrap_or(("", &b.text));
                c = c.child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .items_start()
                        .pl(indent)
                        .child(text(marker.to_owned()).font(body).color(i.body).min_w(18.0).a11y_hidden())
                        .child(col().grow(1.0).shrink().min_w(0.0).child(paragraph::<S>(k, words, refs, body, i.body, measure - indent - 26.0))),
                );
            }
            Kind::DriveFile => {
                let mut rows = col().w_full().gap(6.0).pl(indent);
                while idx < blocks.len() && blocks[idx].kind == Kind::DriveFile && blocks[idx].level == b.level {
                    rows = rows.child(drive_file_row::<S>(k, &blocks[idx].text, idx));
                    idx += 1;
                }
                c = c.child(rows);
                continue;
            }
            Kind::Text => {
                let (font, color) = if quoted { (quote_font, i.muted) } else { (body, i.body) };
                let pgap = (font.line_height * reading::PARAGRAPH).round();
                let mut els = Vec::new();
                for p in b.text.split("\n\n") {
                    els.extend(text_paragraph_els::<S>(k, p, refs, font, color, measure - indent, inline));
                }
                if !els.is_empty() {
                    c = c.child(col().w_full().gap(pgap).pl(indent).children(els));
                }
            }
        }
        idx += 1;
    }
    c
}

/// The control that unfolds what a message folds, and what it folds once it's open.
fn fold_control<S: Host>(k: &Kit, id: &str, fold: Fold, open: bool) -> El {
    let i = theme::ink(k.dark);
    let what = match fold {
        Fold::Quote => "quoted text",
        Fold::Signature => "signature",
        Fold::Notice => "notice",
    };
    let said = format!("{} {what}", if open { "Hide" } else { "Show" });
    let target = id.to_owned();
    // A glyph on the text's edge; its fill shows under the pointer.
    let glyph = row()
        .h(20.0)
        .w(32.0)
        .center()
        .radius(6.0)
        .child(el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0)).radius(6.0).fill(i.hover).group_opacity(0.0, 1.0))
        .child(icon(&MORE, 14.0).color(i.muted).group_color(i.text).a11y_hidden());
    let target_el = row()
        .key("quoted-toggle")
        .role("button")
        .label(said.clone())
        .help(said)
        .expanded(open)
        .h(28.0)
        .w(40.0)
        .ml(-13.0)
        .my(-4.0)
        .center()
        .radius(8.0)
        .focusable(true)
        .focus_ring(2.0, 1.0, i.accent)
        .hover_group()
        .child(glyph)
        // It opens in one frame, as an unfolding message does: nothing fades in over what moves.
        .on_press_tx(move |s: &mut S, tx: &mut Tx| {
            tx.instant();
            s.send(Event::ToggleQuoted(target.clone()), tx);
        });
    row().child(target_el)
}

thread_local! {
    /// The paragraphs being drawn are Markdown: `inline code` is set as code.
    static CODE_SPANS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The message being drawn and whether its long code is unfolded ("Show all N lines").
    static CODE_FOLD: std::cell::RefCell<Option<(String, bool)>> = const { std::cell::RefCell::new(None) };
}

/// Whether a message's plain text is machine mail (set a step smaller, code fixed-width) and
/// whether it's Markdown (structure drawn): from a program by the engine's filing or its
/// address, or mostly code-like lines; never the person's own, never asked for as plain text.
pub fn machine_text(mail: &Mail, key: &Key, m: &ReaderMessage) -> (bool, bool) {
    if mail.is_plain(&m.header.id) {
        return (false, false);
    }
    machine_text_offered(mail, key, m)
}

/// `machine_text` before the person's "Show plain text": whether there's anything to show
/// plainly.
pub fn machine_text_offered(mail: &Mail, key: &Key, m: &ReaderMessage) -> (bool, bool) {
    let h = &m.header;
    if is_me(mail, m) || (has_html(m) && mail.html_body(&h.id).is_some()) {
        return (false, false);
    }
    let Some(text) = h.text.as_deref() else { return (false, false) };
    let category = mail.summary(key).map(|s| s.facts.category.as_str()).unwrap_or("");
    // The engine's per-message evidence first (List-Id, Auto-Submitted, Precedence, a no-reply
    // sender, the provider's category); the conversation's filing and the address as before.
    let machine = h.automated.is_some() || crate::mail::machine::automated(category, h.from.address.as_deref()) || crate::mail::machine::code_share(text) > 0.3;
    (machine, crate::mail::machine::markdown(text))
}

/// The list's start of a message, standing in for its text while that downloads: only what the
/// sender wrote, cut before its quoted history ("On … wrote:", "> …"), so quotes never show raw
/// for the moment before the text folds them (76).
pub fn own_preview(p: &str) -> &str {
    let mut end = p.len();
    if let Some(i) = p.find(" > ").or_else(|| p.starts_with("> ").then_some(0)) {
        end = end.min(i);
    }
    if let Some(w) = p.find(" wrote:")
        && let Some(on) = p[..w].rfind("On ")
    {
        end = end.min(on);
    }
    if let Some(i) = p.find("-----Original Message-----") {
        end = end.min(i);
    }
    let t = p[..end].trim_end();
    if t.is_empty() { p } else { t }
}

/// The body a step down, for machine mail.
fn machine_body(body: TextStyle) -> TextStyle {
    TextStyle::new(body.size - 1.0, 400.0).lh(body.line_height - 2.0)
}

/// A message's text as the reader reads it: the engine's own quote (the demo) or what the
/// splitter finds in its text.
fn read_text(mail: &Mail, m: &ReaderMessage) -> Split {
    let h = &m.header;
    let mut split = h.text.as_deref().map(quote::split).unwrap_or_default();
    // History that isn't in the earlier messages isn't folded: it may be the person's own words.
    if split.fold == Some(Fold::Quote) && !mail.quote_holds(&h.id) {
        let folded = std::mem::take(&mut split.folded);
        split.shown.extend(folded);
        split.fold = None;
        return split;
    }
    if split.fold.is_none()
        && let Some((attribution, quoted)) = &h.quoted
        && mail.quote_holds(&h.id)
    {
        let mut folded = vec![Block { level: 1, kind: Kind::Attribution, text: attribution.clone() }];
        folded.extend(quote::split(quoted).shown.into_iter().map(|b| Block { level: b.level + 1, ..b }));
        split.fold = Some(Fold::Quote);
        split.folded = folded;
    }
    split
}

/// Who, to whom, when: the sender, the recipients in a line that opens the whole header, the
/// date with its exact time under the pointer, and the message's own actions beside the date,
/// always shown (faint) as Superhuman's are. No unread dot: a message being read isn't unread
/// (the "New" line marks where the new ones start).
fn header<S: Host>(k: &Kit, mail: &Mail, html: &Html, key: &Key, m: &ReaderMessage, look: ReaderLook, in_html: bool) -> El {
    let i = theme::ink(k.dark);
    let h = &m.header;
    let who = sender_name(mail, &key.account, m);
    let who_said = who.clone();
    let me = is_me(mail, m);
    let id = h.id.clone();
    let open = mail.shows_details(&h.id);
    // Every message says who wrote it. Under a message shown in full from the same sender, the
    // address goes, and the recipients line too when they're the same people; the first message
    // in full after folded rows, the one "New" starts at, the one the keys are on and one with
    // its details open keep the whole header.
    let page = mail.reader().page.as_ref();
    let at = page.and_then(|p| p.messages.iter().position(|x| x.header.id == h.id));
    let prev = page.zip(at).filter(|(_, i)| *i > 0).filter(|(p, i)| mail.shows_in_full(p, i - 1)).map(|(p, i)| &p.messages[i - 1]);
    let who_of = |name: &str, address: Option<&str>| (name.to_owned(), address.map(str::to_ascii_lowercase));
    let people = |m: &ReaderMessage| m.header.to.iter().chain(&m.header.cc).map(|p| who_of(&p.name, p.address.as_deref())).collect::<Vec<_>>();
    let whole = starts_new(mail, &h.id) || mail.reader_at() == Some(h.id.as_str()) || open;
    let repeat = !whole && prev.is_some_and(|p| who_of(&p.header.from.name, p.header.from.address.as_deref()) == who_of(&h.from.name, h.from.address.as_deref()));
    let same_people = repeat && prev.is_some_and(|p| people(p) == people(m));
    // What's drawn here is said once, by the heading's own name: the sender's name and the date
    // beside it are silent text. The address is under the pointer on the name and in the
    // details, as Superhuman keeps its header to who and when (part 1's superhuman.md).
    let address = if me { own_address(mail, &key.account, m) } else { h.from.address.clone().filter(|a| !h.from.name.trim().is_empty() && *a != h.from.name) };
    let name_help = match address.as_deref().filter(|_| !me) {
        Some(a) => format!("{who_said} <{a}>"),
        None => who_said.clone(),
    };
    let mut name = row().gap(8.0).items_end().min_w(0.0).shrink().child(text(who).truncate().shrink().min_w(0.0).help(name_help).font(look.sender).color(if me { i.muted } else { i.text }).a11y_hidden());
    // Each message is a heading (who wrote it, whether it's new, the exact time), so a screen
    // reader moves message by message; its actions are beside the heading, not in it.
    // N and P bring the keys (and VoiceOver) here; Tab passes over it.
    name = name.key("heading").focusable(true).tab_index(-1).role("heading").level(2).label(format!("{}{who_said}{}, {}", if starts_new(mail, &h.id) { "New, " } else { "" }, if mail.was_unread(m) { ", unread" } else { "" }, exact(mail, h.date)));
    // Which of the person's own addresses it's from, where they have several (anyone else's is
    // under the pointer on the name).
    if let Some(a) = address.filter(|_| me && !repeat) {
        name = name.child(text(a).font(ty::UI).color(i.faint).truncate().shrink().selectable(true).a11y_hidden());
    }
    // "to me, Ana": beside the sender where the column has room (Superhuman's "Alex to Jon &
    // Me"), on a line of its own under it in a narrow one.
    let narrow = look.measure < reading::NARROW;
    let mut to_el = None;
    // A short window keeps the header to one line: beside the sender "to me" still fits; on a
    // line of its own it waits in the details.
    if let Some(to) = recipients(mail, &key.account, m).filter(|_| !same_people && (pane_height() >= 560.0 || !narrow)) {
        let target = id.clone();
        let line = row()
            .key("recipients")
            .role("button")
            .label(if open { "Hide details".to_owned() } else { format!("{to}, show details") })
            .expanded(open)
            .h(28.0)
            .my(-4.0)
            .px(5.0)
            .ml(-5.0)
            .gap(4.0)
            .center_y()
            .radius(5.0)
            .min_w(0.0)
            .shrink()
            .focusable(true)
            .focus_ring(2.0, 1.0, i.accent)
            .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT).cursor(rune::Cursor::Pointer)
            .child(text(to).font(ty::UI).color(i.muted).truncate().shrink().a11y_hidden())
            .child(icon(if open { &glyphs::CHEVRON_UP } else { &glyphs::CHEVRON_DOWN }, 11.0).color(i.faint).a11y_hidden())
            .on_press_tx(move |s: &mut S, tx: &mut Tx| {
                tx.instant();
                s.send(Event::ToggleDetails(target.clone()), tx);
            });
        to_el = Some(k.interactive(line));
    }
    // What's worth a word about the message, on one quiet line under who and when, each with its
    // one action: its pictures held back ("22 images hidden · Show"), the trackers kept out,
    // leaving the list. It wraps rather than crowds a narrow column.
    let images = images_line::<S>(k, mail, html, key, m);
    // "1 tracker blocked" where its HTML carries any (parts/glance.rs).
    let trackers = crate::parts::glance::trackers_mark(k, mail, &h.id, html.view(&h.id).map(|v| v.tracker_services()));
    let mut notes = usize::from(images.is_some()) + usize::from(trackers.is_some());
    let mut second = row().key("notes").gap(14.0).center_y().min_w(0.0).flex_wrap().children(images).children(trackers);
    // A list's mail says how to leave it: a quiet link, asked to confirm.
    // "Unsubscribed" only once the engine said it was done; while it goes, it says so.
    let mut still = None;
    if !is_me(mail, m) && let Some(way) = mail.unsubscribe_of(&h.id) {
        let i = theme::ink(k.dark);
        // A finished unsubscribe the engine remembers says when (across relaunches).
        let said = match mail.unsub_state(&h.id) {
            Some(crate::mail::UnsubState::Done) => Some(match mail.unsub_done_at(&h.id) {
                Some(t) => format!("Unsubscribed on {}", mail.clock().long_date(t)),
                None => "Unsubscribed".to_owned(),
            }),
            Some(crate::mail::UnsubState::Sending) if matches!(way, crate::mail::UnsubWay::Agent(_)) => Some(crate::mail::unsub::AGENT_WORKING.to_owned()),
            Some(crate::mail::UnsubState::Sending) => Some("Unsubscribing…".to_owned()),
            Some(crate::mail::UnsubState::Mailing(_)) => Some("Sending the unsubscribe message…".to_owned()),
            _ => None,
        };
        let page = matches!(way, crate::mail::UnsubWay::Page(_));
        // The list kept sending after the person left it: a line of its own under this one.
        still = crate::mail::unsub::still_sending(h.date, mail.unsub_done_at(&h.id)).map(|done| crate::parts::unsub::still_sending::<S>(k, mail, &h.id, h.from.address.as_deref(), done));
        if still.is_none() {
            notes += 1;
            second = second.child(if let Some(said) = said {
                text(said.clone()).key(format!("unsubscribe-{}", h.id)).font(ty::META).color(i.faint).role("status").label(said)
            } else {
                let target = h.id.clone();
                let label = if page { "Unsubscribe (opens the list's page)" } else { "Unsubscribe" };
                k.interactive(
                    row()
                        .key(format!("unsubscribe-{}", h.id))
                        .role("button")
                        .label(label)
                        .h(28.0)
                        .px(6.0)
                        .my(-4.0)
                        .center()
                        .radius(6.0)
                        .focusable(true)
                        .focus_ring(2.0, 1.0, i.accent)
                        .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT)
                        .cursor(rune::Cursor::Pointer)
                        .child(text("Unsubscribe").font(ty::META).color(i.faint).a11y_hidden())
                        .on_press_tx(move |s: &mut S, tx: &mut Tx| s.send(Event::Unsubscribe(target.clone()), tx)),
                )
            });
        }
    }
    // Each message is a heading (who wrote it and when), so a screen reader moves message by
    // message.
    let top = row().key("header").w_full().gap(12.0).items_start();
    // The date in the list's short form ("9:16 PM", "Sat", "28 Nov"), as Superhuman's "JUN 13";
    // the exact time under the pointer and in the details.
    let when = mail.clock().list_date(h.date);
    // The actions fold into "More" before the sender's name would show fewer than ten
    // characters beside them and the date.
    let buttons = 1 + if mail.directory().rights(&key.account).reply { 2 + usize::from(h.to.len() + h.cc.len() > 1) } else { 0 };
    let name_room = look.measure - 28.0 * buttons as f32 - 6.5 * when.chars().count() as f32 - 24.0;
    // In a narrow column a message's header is its sender, its time and one More (which holds
    // Reply, Reply all and Forward); the reply box below the conversation is where replying
    // starts. A row of glyphs on every header beside the action line's was the densest thing
    // left at 640 wide.
    let folded = look.measure < reading::NARROW || name_room < look.sender.size * 0.58 * (who_said.chars().count().min(10) as f32);
    let date = text(when).font(ty::META).color(i.faint).help(exact(mail, h.date)).a11y_hidden();
    // Who (and to whom, where there's room), then the recipients where there isn't, then the notes.
    let (beside, under) = if narrow { (None, to_el) } else { (to_el, None) };
    let first = row().w_full().gap(8.0).min_w(0.0).center_y().h(look.sender.line_height).child(name).children(beside);
    top.child(col().grow(1.0).min_w(0.0).gap(2.0).child(first).children(under.map(|e| row().min_w(0.0).child(e))).children((notes > 0).then_some(second)).children(still.map(|e| row().child(e))))
        .child(row().h(look.sender.line_height).gap(2.0).center_y().child(message_actions::<S>(k, mail, key, m, in_html, folded)).child(date.ml(6.0)))
}

/// A file's name as the sender wrote it (the engine's `original_name`, 3N2), without the
/// characters that could disguise it (direction controls, other invisible controls); the
/// safe `name` is only what it's saved as.
pub(crate) fn file_name(name: &str, original: Option<&str>) -> String {
    let raw = original.filter(|n| !n.trim().is_empty()).unwrap_or(name);
    let clean: String = raw.chars().filter(|c| !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' | '\u{061c}' | '\u{feff}')).collect();
    if clean.trim().is_empty() { name.to_owned() } else { clean }
}

/// The part of a domain someone registers: "mail.paypal.co.uk" → "paypal.co.uk".
fn registrable(domain: &str) -> String {
    let labels: Vec<&str> = domain.trim_end_matches('.').split('.').filter(|l| !l.is_empty()).collect();
    let n = labels.len();
    let two_level = n >= 3 && matches!(labels[n - 2], "co" | "com" | "org" | "net" | "ac" | "gov" | "ne" | "or") && labels[n - 1].len() == 2;
    let keep = if two_level { 3 } else { 2 };
    labels[n.saturating_sub(keep)..].join(".").to_ascii_lowercase()
}

/// A word that is a domain: letters, digits and hyphens in two or more dotted parts, the last
/// all letters ("paypal.com", "secure-login.net"), not a version or a price ("v2.1", "4.99").
fn as_domain(word: &str) -> Option<&str> {
    let w = word.trim_matches(|c: char| !c.is_alphanumeric());
    let parts: Vec<&str> = w.split('.').collect();
    let ok = parts.len() >= 2
        && parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        && parts.last().is_some_and(|t| t.len() >= 2 && t.chars().all(|c| c.is_ascii_alphabetic()))
        && parts[..parts.len() - 1].iter().any(|p| p.chars().any(|c| c.is_ascii_alphabetic()));
    ok.then_some(w)
}

/// A quiet line when the sender's name names an address or a domain the message didn't come
/// from ("support@paypal.com" or "PayPal.com" over another domain). Only what disagrees, and
/// nothing about brands: a list of names is wrong both ways, and a false alarm on honest mail
/// teaches people to ignore the line. A list relaying its members ("Jo via Club", from the
/// list's own address) is what it says.
fn sender_doubt(mail: &Mail, m: &ReaderMessage) -> Option<String> {
    let from = &m.header.from;
    let address = from.address.as_deref()?;
    let name = if m.from_raw.trim().is_empty() { from.name.as_str() } else { m.from_raw.as_str() };
    if is_me(mail, m) || name.trim().is_empty() {
        return None;
    }
    let domain = registrable(address.rsplit_once('@')?.1);
    // A relay that says it is one: a list (it has List-Unsubscribe, or is Google Groups), or the
    // person's own forwarding sending from their own domain ("Amazon.com via Inbound").
    let list = m.header.unsubscribe.is_some() || domain == "googlegroups.com";
    let own = m.header.to.iter().chain(&m.header.cc).filter_map(|p| p.address.as_deref()).filter_map(|a| a.rsplit_once('@')).any(|(_, d)| registrable(d) == domain)
        || mail.owns_domain(&domain, registrable);
    if (list || own) && name.to_lowercase().contains(" via ") {
        return None;
    }
    let words = name.split(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '(' | ')' | '"' | '\'' | ',' | ';' | '[' | ']'));
    for w in words {
        // An address in the name: "support@paypal.com <x@other.net>".
        if let Some((l, d)) = w.rsplit_once('@')
            && !l.is_empty()
            && let Some(d) = as_domain(d)
        {
            if registrable(d) != domain {
                let shown = format!("{l}@{d}");
                return Some(format!("The name shows {shown}, but this was sent from {address}."));
            }
            continue;
        }
        // A domain in the name: "PayPal.com Security" from another domain.
        if let Some(d) = as_domain(w)
            && registrable(d) != domain
        {
            // A name that says it was relayed ("Amazon.com via Inbound") is told as a relay, not
            // as a disagreement; it's still said, since anyone can write "via".
            // ASCII lowering keeps every byte where it was, so the original can be cut at the same
            // place ("PayPal.com via Kx" with the Kelvin sign shrank under Unicode lowering).
            let lower = name.to_ascii_lowercase();
            if let Some((_, through)) = lower.split_once(" via ") {
                let through = name[name.len() - through.len()..].trim();
                return Some(format!("The name says {}; it came through {domain} (\"via {through}\").", d.to_ascii_lowercase()));
            }
            return Some(format!("The name shows {}, but this was sent from {domain}.", d.to_ascii_lowercase()));
        }
    }
    None
}

/// The sender, every recipient with their address, and the exact time, under the header.
fn details(k: &Kit, mail: &Mail, m: &ReaderMessage) -> El {
    let i = theme::ink(k.dark);
    let h = &m.header;
    let full = |name: &str, address: Option<&str>| match address {
        Some(a) if !name.trim().is_empty() && name != a => format!("{name} <{a}>"),
        Some(a) => a.to_owned(),
        None => name.to_owned(),
    };
    let line = |label: &str, value: String| {
        row()
            .w_full()
            .gap(12.0)
            .items_start()
            .child(text(label.to_owned()).font(ty::UI).color(i.faint).w(44.0).min_w(44.0))
            .child(text(value).font(ty::UI).color(i.text).wrap().shrink().grow(1.0).selectable(true).selection_color(k.selection()))
    };
    let list = |ps: Vec<(&str, Option<&str>)>| ps.into_iter().map(|(n, a)| full(n, a)).collect::<Vec<_>>().join(", ");
    let mut c = col().key("details").w_full().gap(4.0).pt(2.0).selection_group(true).child(line("From", full(&h.from.name, h.from.address.as_deref())));
    // Recipients that read as nothing aren't listed (as in the line above, `recipients`).
    let real = |name: &str, address: Option<&str>| !name.trim().is_empty() || address.is_some_and(|a| !a.trim().is_empty());
    let to: Vec<(&str, Option<&str>)> = h.to.iter().map(|p| (p.name.as_str(), p.address.as_deref())).filter(|(n, a)| real(n, *a)).collect();
    let cc: Vec<(&str, Option<&str>)> = h.cc.iter().map(|p| (p.name.as_str(), p.address.as_deref())).filter(|(n, a)| real(n, *a)).collect();
    let fallback = to.is_empty() && cc.is_empty();
    if !to.is_empty() {
        c = c.child(line("To", list(to)));
    }
    if !cc.is_empty() {
        c = c.child(line("Cc", list(cc)));
    }
    // No To or Cc with an address (a Bcc, undisclosed recipients): where it came, as the line
    // above the details names it.
    if let Some(at) = h.arrived_at.as_deref().map(str::trim).filter(|a| !a.is_empty() && fallback && !is_me(mail, m) && !is_draft(mail, m)) {
        c = c.child(line("To", at.to_owned()));
    }
    // Signed (an S/MIME or OpenPGP signature part): said, never "verified": Inbox doesn't check it.
    if let Some(kind) = h.attachments.iter().find_map(|f| files::signature_part(&f.name, &f.mime)) {
        c = c.child(line("Signed", format!("{kind} · not checked by Crypt")));
    }
    c.child(line("Date", exact(mail, h.date)))
}

/// A message's own actions, always there for the keys and the eye but faint, darkening while
/// the pointer is over its header: reply, reply all and forward to this message, and for
/// sender HTML the plain text and the browser.
fn message_actions<S: Host>(k: &Kit, mail: &Mail, key: &Key, m: &ReaderMessage, in_html: bool, folded: bool) -> El {
    let i = theme::ink(k.dark);
    let id = m.header.id.clone();
    let can_reply = mail.directory().rights(&key.account).reply;
    let group = m.header.to.len() + m.header.cc.len() > 1;
    let html = mail.html_body(&id).is_some();
    let plain_label = if mail.is_plain(&id) || !in_html { w::SHOW_FORMATTED } else { w::SHOW_PLAIN };
    // Plain text with structure drawn (machine mail, Markdown) offers itself raw too.
    let (mach, md) = machine_text_offered(mail, key, m);
    let structured = !html && (mach || md);
    let structured_label = if mail.is_plain(&id) { "Show formatted message" } else { "Show plain text" };
    // Formatted mail from an address: its exception-list entry (when automatic images are off,
    // or when already on the list so the person can remove it).
    let trust = mail
        .sender_address(&id)
        .filter(|_| html && !mail.images_guarded(key, m))
        .map(|a| (mail.trusts_sender(&a), a))
        .filter(|(on, _)| *on || !mail.auto_images());
    // Everything a message offers, in one menu: what doesn't fit beside a narrow header, and
    // what's never shown there (the address, details, unsubscribing).
    let more = {
        let target = id.clone();
        let unsub = mail.unsubscribe_of(&id).is_some() && mail.unsub_state(&id).is_none_or(|st| matches!(st, crate::mail::UnsubState::Failed(_)));
        let b = row()
            .key("msg-more")
            .role("button")
            .label("More for this message")
            .help("More")
            // The tooltip's word isn't read again after the name.
            .description("")
            .size(28.0, 28.0)
            .center()
            .radius(7.0)
            .focusable(true)
            .focus_ring(2.0, 1.0, i.accent)
            .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT)
            .cursor(rune::Cursor::Pointer)
            .child(icon(&MORE, 14.0).color(i.faint).group_color(i.muted).a11y_hidden())
            .on_press_tx(move |_s: &mut S, tx: &mut Tx| {
                use rune::{PopupItem, PopupMenu};
                let mut menu = PopupMenu::new();
                if folded && can_reply {
                    menu = menu.item(PopupItem::new("reply", w::REPLY));
                    if group {
                        menu = menu.item(PopupItem::new("reply-all", w::title(w::REPLY_ALL, false)));
                    }
                    menu = menu.item(PopupItem::new("forward", w::FORWARD)).separator();
                }
                // How the message is shown: in this menu only (two cryptic glyphs on every
                // header were the densest thing in the reader).
                if html {
                    menu = menu.item(PopupItem::new("plain", w::title(plain_label, false))).item(PopupItem::new("browser", w::title(w::OPEN_IN_BROWSER, false))).separator();
                } else if structured {
                    menu = menu.item(PopupItem::new("plain", w::title(structured_label, false))).separator();
                }
                menu = menu.item(PopupItem::new("details", w::title(w::MESSAGE_DETAILS, false))).item(PopupItem::new("copy", w::title(w::COPY_SENDER, false)));
                if let Some((on, _)) = &trust {
                    menu = menu.item(PopupItem::new("trust", w::title(if *on { "Stop always showing images from this sender" } else { "Always show images from this sender" }, false)));
                }
                if unsub {
                    menu = menu.separator().item(PopupItem::new("unsubscribe", w::title(w::UNSUBSCRIBE, true)));
                }
                let t = target.clone();
                let trust = trust.clone();
                tx.popup_menu(menu, "msg-more", move |s: &mut S, picked, tx| {
                    let e = match picked.as_deref() {
                        Some("reply") => Event::ReplyTo(t.clone(), Mode::Reply),
                        Some("reply-all") => Event::ReplyTo(t.clone(), Mode::ReplyAll),
                        Some("forward") => Event::ReplyTo(t.clone(), Mode::Forward),
                        Some("plain") => Event::TogglePlainOf(t.clone()),
                        Some("browser") => Event::OpenInBrowserOf(t.clone()),
                        Some("details") => Event::ToggleDetails(t.clone()),
                        Some("copy") => Event::CopySenderOf(t.clone()),
                        Some("trust") => match &trust {
                            Some((on, _)) => Event::AllowImages(t.clone(), !on),
                            None => return,
                        },
                        Some("unsubscribe") => Event::Unsubscribe(t.clone()),
                        _ => return,
                    };
                    s.send(e, tx);
                });
            });
        k.interactive(b)
    };
    let button = |name: &str, glyph: &'static Icon, label: String, event: Event| {
        let b = row()
            .key(format!("msg-{name}"))
            .role("button")
            .label(label.clone())
            .help(label)
            .size(28.0, 28.0)
            .center()
            .radius(7.0)
            .focusable(true)
            .focus_ring(2.0, 1.0, i.accent)
            .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT).cursor(rune::Cursor::Pointer)
            .child(icon(glyph, 14.0).color(i.faint).group_color(i.muted).a11y_hidden())
            .on_press_tx(move |s: &mut S, tx: &mut Tx| s.send(event.clone(), tx));
        k.interactive(b)
    };
    let mut r = row().key("message-actions").role("toolbar").label("Message actions").gap(0.0).my(-3.0).center_y();
    if folded {
        return r.child(more);
    }
    if mail.directory().rights(&key.account).reply {
        r = r.child(button("reply", &icons::REPLY, "Reply to this message".to_owned(), Event::ReplyTo(id.clone(), Mode::Reply)));
        if m.header.to.len() + m.header.cc.len() > 1 {
            r = r.child(button("reply-all", &actions::REPLY_ALL, "Reply all to this message".to_owned(), Event::ReplyTo(id.clone(), Mode::ReplyAll)));
        }
        r = r.child(button("forward", &FORWARD, "Forward this message".to_owned(), Event::ReplyTo(id.clone(), Mode::Forward)));
    }
    r.child(more)
}

/// A message kept in its account's Drafts: the person's reply, still being written.
pub fn is_draft(mail: &Mail, m: &ReaderMessage) -> bool {
    mail.reader().key.as_ref().is_some_and(|key| {
        mail.directory().boxes_of(&key.account).any(|b| crate::mail::dir::Role::of(&b.role) == crate::mail::dir::Role::Drafts && m.header.mailboxes.contains(&b.id))
    })
}

/// A draft continued here and then discarded: hidden until its account's copy is deleted.
pub fn set_aside(mail: &Mail, m: &ReaderMessage) -> bool {
    mail.reader().key.as_ref().is_some_and(|key| mail.draft_set_aside(&key.account, &m.header.id))
}

/// Whether a message shown in full may show now: its text is here (or there's a reason it
/// can't be, offline or not fetchable) and, for sender HTML, its formatting is done. Text still
/// to be downloaded is waited for only a moment (then loading lines show); formatting of mail
/// that's already here a little longer (it's coming, so lines would only flash).
fn message_ready(mail: &Mail, html: &Html, key: &Key, m: &ReaderMessage, widths: &dyn Fn(Option<f32>) -> f32) -> bool {
    // Judged one message at a time: one that can't be judged is ready (it shows that it
    // couldn't be shown), and holds nothing else back.
    if shield::failed(&m.header.id).is_some() {
        return true;
    }
    shield::run(&m.header.id, "measure", || message_ready_inner(mail, html, key, m, widths)).unwrap_or(true)
}

fn message_ready_inner(mail: &Mail, html: &Html, key: &Key, m: &ReaderMessage, widths: &dyn Fn(Option<f32>) -> f32) -> bool {
    shield::inject("measure", &m.header.preview);
    match m.content {
        ContentState::Loaded => {
            let id = &m.header.id;
            // Formatting isn't done while a designed message is still to be laid out again at
            // its own width (the first layout finds the width it was designed for).
            let relaying = match html.shown(id) {
                Shown::Html(v) => (v.width_pt() - widths(html.design_width(id).flatten())).abs() > 0.5,
                _ => false,
            };
            let formatting = has_html(m) && !mail.is_plain(id) && (relaying || mail.html_pending(m) || (mail.html_body(id).is_some() && matches!(html.shown(id), Shown::Waiting)));
            !formatting || !mail.reader_holding_local()
        }
        ContentState::NotLoaded | ContentState::Loading => mail.text_wont_come(&key.account) || !m.header.fetchable || !mail.reader_holding(),
        ContentState::Failed(_) => true,
    }
}

/// Whether this message shows as sender HTML (it has HTML and isn't asked for as text).
pub fn shows_html(mail: &Mail, m: &ReaderMessage) -> bool {
    has_html(m) && !mail.is_plain(&m.header.id)
}

/// Every message the page shows in full is here, as it will be read: its text, and its
/// formatting laid out when it's sender HTML (a failure or offline counts as done). For
/// INBOX_METRICS' "reader complete".
pub fn page_complete(mail: &Mail, html: &Html, key: &Key) -> bool {
    let Some(page) = mail.reader().page.as_ref().filter(|p| p.key == *key) else { return false };
    (0..page.messages.len()).filter(|&i| mail.shows_in_full(page, i)).all(|i| {
        let m = &page.messages[i];
        if shield::failed(&m.header.id).is_some() {
            return true;
        }
        match m.content {
            ContentState::Loaded => !has_html(m) || mail.is_plain(&m.header.id) || matches!(html.shown(&m.header.id), Shown::Html(_)),
            ContentState::Failed(_) => true,
            _ => mail.text_wont_come(&key.account) || !m.header.fetchable || mail.download_failed(&m.header.id).is_some(),
        }
    })
}

/// The conversation's messages may show: its page is here, and every message it shows in full
/// may show (`message_ready`).
fn page_ready(mail: &Mail, html: &Html, key: &Key, look: ReaderLook) -> bool {
    let Some(page) = mail.reader().page.as_ref().filter(|p| p.key == *key) else { return false };
    let widths = message_widths(look, None);
    // Turns show every message's own words (the last thirty), and the ones shown as they came.
    if mail.turns() {
        let n = page.messages.len();
        let here = |m: &ReaderMessage| match m.content {
            ContentState::Loaded | ContentState::Failed(_) => true,
            _ => mail.text_wont_come(&key.account) || !m.header.fetchable || mail.download_failed(&m.header.id).is_some(),
        };
        return page.messages[n.saturating_sub(30)..].iter().all(here) && page.messages.iter().filter(|m| mail.turn_original(&m.header.id)).all(|m| message_ready(mail, html, key, m, &widths));
    }
    (0..page.messages.len()).filter(|&i| mail.shows_in_full(page, i)).all(|i| message_ready(mail, html, key, &page.messages[i], &widths))
}

/// Whether an open conversation from the list is ready to mount in place of the list: true
/// immediately when its page and local HTML formatting are ready (or it failed, or it was stepped
/// to from another open conversation, or the brief open hold expired for a slow network download).
pub fn ready_to_show(mail: &Mail, html: &Html, key: &Key, look: ReaderLook) -> bool {
    if mail.reader_stepped() || mail.reader().failed.is_some() || !mail.reader_holding_open() {
        return true;
    }
    page_ready(mail, html, key, look)
}

/// The newest message's header from the list's row, while its page is read: sender and date
/// where the real header puts them.
fn pending_header(k: &Kit, mail: &Mail, s: &Summary, look: ReaderLook) -> El {
    let i = theme::ink(k.dark);
    let when = if look.measure < reading::NARROW { mail.clock().list_date(s.facts.date) } else { mail.clock().full_date(s.facts.date) };
    let who = if s.facts.sender.trim().is_empty() { s.facts.sender_address.clone().unwrap_or_default() } else { s.facts.sender.clone() };
    row()
        .key("pending-header")
        .w_full()
        .gap(12.0)
        .items_start()
        .role("heading")
        .level(2)
        .label(format!("{who}, {}", exact(mail, s.facts.date)))
        .child(text(who).font(look.sender).color(i.text).truncate().shrink().grow(1.0).a11y_hidden())
        .child(row().h(look.sender.line_height).center_y().child(text(when).font(ty::META).color(i.faint).a11y_hidden()))
}

/// A draft in the conversation, in the person's own voice and marked as one: what's written so
/// far, quietly, and pressing it carries on writing it in the composer, in place, as a reply
/// to the message it answers.
fn draft_message<S: Host>(k: &Kit, mail: &Mail, m: &ReaderMessage, look: ReaderLook, _parent: Option<String>) -> El {
    let i = theme::ink(k.dark);
    let h = &m.header;
    // What the person wrote, without the history a draft quotes.
    let written: Option<String> = (m.content == ContentState::Loaded).then(|| h.text.as_deref().map(quote::split)).flatten().map(|s| s.shown.iter().filter(|b| b.level == 0 && b.kind == Kind::Text).map(|b| b.text.clone()).collect::<Vec<_>>().join("\n\n")).filter(|t| !t.trim().is_empty());
    let shown = written.unwrap_or_else(|| h.preview.trim().to_owned());
    let target = mail.reader().key.clone().map(|thread| Event::ContinueDraftCard { thread, entry: h.id.clone() });
    let words: String = shown.split_whitespace().take(12).collect::<Vec<_>>().join(" ");
    let top = row()
        .key("header")
        .w_full()
        .gap(10.0)
        .items_end()
        .role("heading")
        .level(2)
        .label(format!("Your draft, saved {}", exact(mail, h.date)))
        .child(text("Me").font(look.sender).color(i.muted).a11y_hidden())
        .child(text("Draft").font(weight(ty::META, 560.0)).color(k.c.danger.fg).a11y_hidden())
        .child(el().grow(1.0))
        .child(text(mail.clock().full_date(h.date)).font(ty::META).color(i.faint).help(format!("Saved {}", exact(mail, h.date))).a11y_hidden());
    let mut body = col().w_full().gap((look.body.line_height * 0.6).round());
    if !shown.is_empty() {
        body = body.child(text(shown).font(look.body).color(i.muted).wrap().w_full().a11y_hidden());
    }
    body = body.child(row().gap(6.0).center_y().child(icon(&icons::REPLY, 13.0).color(i.faint).a11y_hidden()).child(text("Continue writing").font(ty::UI).color(i.faint).a11y_hidden()));
    // Its heading reads as every message's does; what's written and "Continue writing" are one
    // button under it.
    let b = col()
        .key("continue")
        .role("button")
        .label(format!("Continue writing your draft: {words}"))
        .w_full()
        .mx(-INSET)
        .px(INSET)
        .my(-8.0)
        .py(8.0)
        .gap(12.0)
        .radius(10.0)
        .focusable(true)
        .focus_ring(2.0, 1.0, i.accent)
        .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT)
        .cursor(rune::Cursor::Pointer)
        .child(body)
        .on_press_tx({
            let target = target.clone();
            move |s: &mut S, tx: &mut Tx| {
                if let Some(event) = &target {
                    s.send(event.clone(), tx);
                }
            }
        });
    // The heading is part of what continues it under the pointer, and stays a heading of its
    // own for VoiceOver; the keys use the button.
    let i2 = theme::ink(k.dark);
    let whole = col()
        .key(format!("m-{}", h.id))
        .w_full()
        .gap(12.0)
        .mx(-INSET)
        .px(INSET)
        .my(-8.0)
        .py(8.0)
        .radius(10.0)
        .hover(i2.hover)
        .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT)
        .cursor(rune::Cursor::Pointer)
        .on_press_tx(move |s: &mut S, tx: &mut Tx| {
            if let Some(event) = &target {
                s.send(event.clone(), tx);
            }
        })
        // A pointer target for the eye; to VoiceOver a group holding the heading and the button.
        .role("group")
        .label("Your draft")
        .child(top)
        .child(k.interactive(b.mx(0.0).px(0.0).my(0.0).py(0.0)));
    whole
}

fn message<S: Host>(k: &Kit, mail: &Mail, html: &Html, key: &Key, m: &ReaderMessage, look: ReaderLook) -> El {
    let h = &m.header;
    shield::inject("draw", &h.preview);
    let showing_html = m.content == ContentState::Loaded && has_html(m) && !mail.is_plain(&h.id);
    let shown = match html.shown(&h.id) {
        _ if !showing_html => Shown::Text,
        // Its HTML is a moment away: hold the space rather than show the text first.
        _ if mail.html_pending(m) => Shown::Waiting,
        Shown::Waiting if mail.html_body(&h.id).is_none() => Shown::Text,
        s => s,
    };
    let in_html = matches!(shown, Shown::Html(_));
    // Machine mail a step smaller, its code fixed-width; Markdown with its structure; "Show
    // plain text" gives either back raw.
    let (machine, md) = machine_text(mail, key, m);
    let look = if machine { ReaderLook { body: machine_body(look.body), ..look } } else { look };
    let quote_font = if look.body.size < reading::BODY.size { reading::QUOTE_NARROW } else { reading::QUOTE };
    let split = (m.content == ContentState::Loaded).then(|| read_text(mail, m)).map(|mut s| {
        s.shown = crate::mail::machine::structure(std::mem::take(&mut s.shown), md, machine);
        s
    });
    CODE_SPANS.set(md);
    // Only machine mail folds its long code (a person's aligned columns stay whole).
    CODE_FOLD.set(machine.then(|| (h.id.clone(), mail.is_code_open(&h.id))));
    // The conversation's find marks its matches in this message's text as it's drawn.
    let ctx = mail.thread_find().filter(|f| !f.query.trim().is_empty() && !in_html).map(|f| {
        let current = mail.thread_matches().get(f.at).filter(|x| x.message == h.id).map(|x| x.nth);
        (f.query.clone(), current, 0usize, find_ink(k))
    });
    FIND.with_borrow_mut(|f| *f = ctx);
    let mut body = col().key("body-block").w_full().gap((look.body.line_height * 0.6).round());
    // An invitation's facts above its text (round 19); when they're the engine's whole reading,
    // the invitation's own page (Google's grid, Outlook's text) folds under them.
    let facts = mail.invitation(m);
    let invited = facts.is_some();
    let fold_original = facts.as_ref().is_some_and(|f| f.says_all(h.from.address.as_deref()));
    let original_folded = fold_original && !mail.is_invitation_original_open(&h.id);
    body = body.children(invite::<S>(k, mail, key, m, look, fold_original.then_some(!original_folded)));
    // Its smart card, where there's no invitation (parts/glance.rs).
    body = body.children(crate::parts::glance::card::<S>(k, mail, key, m, &sender_name(mail, &key.account, m), look));
    // What folds: the text's fold where the text is what's shown; formatted mail folds where its
    // HTML was cut at a quote (with its text, or by its mail program's marks alone).
    // The cut as the shown document was prepared (sync decided it), so a fold never hides history
    // without its control.
    let html_cut = in_html && mail.html_body(&h.id).is_some_and(|b| b.trimmed()) && (mail.is_quoted_open(&h.id) || !html.prepared_whole(&h.id));
    let mut fold = if in_html { html_cut.then_some(Fold::Quote) } else { split.as_ref().and_then(|s| s.fold) };
    // A message with no text part says so (or, when it's only its files or an invitation,
    // nothing): it's never "not downloaded yet".
    let no_text = m.text == TextState::NoText && !in_html && split.as_ref().is_none_or(|s| s.shown.is_empty() && s.folded.is_empty());
    body = match (&m.content, shown) {
        _ if original_folded => {
            fold = None;
            body
        }
        _ if no_text => {
            fold = None;
            let quiet = listed_files(h) || invited || h.problem.is_some();
            let preview = h.preview.trim();
            if quiet {
                body
            } else if !preview.is_empty() {
                // No text part the engine could read, but the list has its start: show that.
                body.child(text(preview.to_owned()).key("preview").font(look.body).color(theme::ink(k.dark).body).wrap().w_full().selectable(true).selection_color(k.selection()))
                    .child(status_line(k, "partial", "Only the start of this message could be read.".to_owned()))
            } else {
                body.child(status_line(k, "empty", "This message has no text.".to_owned()))
            }
        }
        // Formatting a moment away: its exact height when it was laid out before at this width
        // (nothing moves when it lands), else quiet lines.
        (ContentState::Loaded, Shown::Waiting) => match html.known_height(&h.id, message_widths(look, None)(html.design_width(&h.id).flatten())).map(|h0| if html.papered(&h.id) { h0 + 2.0 * PAPER_PAD } else { h0 }) {
            Some(height) => body.child(col().key("loading-room").w_full().h(height).clip_rounded(0.0).child(loading(k, look, ((height / look.body.line_height) as usize).clamp(2, 12)))),
            None => body.child(loading(k, look, estimated_lines(m))),
        },
        // Laid out wider than the text where the pane allows, centred on the text's column.
        // Formatted mail with nothing in it (empty parts): said, not an empty page.
        (ContentState::Loaded, Shown::Html(v)) if v.accessible().iter().all(|n| n.text.trim().is_empty() && n.url.is_none()) && !v.has_blocked_remote_content() && v.height_pt() < 60.0 => {
            if listed_files(h) || invited { body } else { body.child(status_line(k, "empty", "This message has no text.".to_owned())) }
        }
        (ContentState::Loaded, Shown::Html(v)) => {
            // The room is what html_width decides for this pane now, not the width the view was
            // last laid out at: the view lays itself out again to its room (sync_geometry), so
            // sizing the room from the view would keep a narrowed pane's mail at its old width.
            let width = message_widths(look, None)(v.design_width_pt());
            // A message's own first line sits one line's leading under the header, whatever the
            // sender padded: the blank the renderer measures at the top of its first tile (a
            // notification's padding, a hidden logo's row and its margin, an empty table row) is
            // trimmed to LEAD_KEEP, designs included. Never past the first words or link.
            let trim = html_trim(v);
            // Centred on the column: the text column's own width on the text's edges (the
            // renderer centres a narrower design inside it), and a design wider than the column
            // out into the margins equally both sides, moved only as far as the pane's margins
            // need.
            let p = pane();
            let (at, _) = column_edges(look, p);
            let text_left = at + INSET;
            let centred = text_left + ((look.measure - width) / 2.0).floor();
            let side = margin(p);
            let shift = centred.min(p - side - width).max(side) - text_left;
            let _ = html.design_on_page(&h.id);
            // On light paper the sheet reaches out around the message, which stays where it was.
            let pad = if paper(v).is_some() { PAPER_PAD } else { 0.0 };
            // Where its body's top is on screen, for keeping the reading place as pictures land.
            let room = row().key("html-room").role("none").w(width + 2.0 * pad).ml(shift - pad).on_layout_tx({
                let id = h.id.clone();
                move |_s: &mut S, r: [f32; 4], tx: &mut Tx| {
                    ROOMS.with_borrow_mut(|m| {
                        if m.len() > 512 && !m.contains_key(&id) {
                            m.clear();
                        }
                        m.insert(id.clone(), (r[1], trim))
                    });
                    tx.live_only();
                }
            });
            let room = if trim > 0.0 {
                room.h((v.height_pt() - trim).max(0.0)).clip_rounded(0.0).items_start().child(html_body::<S>(html, &h.id, v).mt(-trim))
            } else {
                room.child(html_body::<S>(html, &h.id, v))
            };
            // The mail's own colour stays inside its column, painted by the mail itself: it isn't
            // carried on to the reader's sides any more (it ran edge to edge across the window
            // once the window was all reader: Ryan, 2026-12-02).
            body.child(room)
        }
        (content, _) => match content {
            ContentState::Loaded => {
                let inline_ctx = InlineCtx::new(mail, m);
                let split = split.as_ref();
                let mut b = match split.filter(|s| !s.shown.is_empty()) {
                    Some(s) => body.child(prose::<S>(k, &s.shown, &s.refs, look.body, quote_font, 0, look.measure, Some(&inline_ctx)).key("body")),
                    None => {
                        fold = None;
                        match h.text.as_deref().filter(|t| !t.trim().is_empty()) {
                            // Nothing the person wrote besides what folds: show it all.
                            Some(_) => body.child(prose::<S>(k, &split.map(|s| s.folded.clone()).unwrap_or_default(), &split.map(|s| s.refs.clone()).unwrap_or_default(), look.body, quote_font, 0, look.measure, Some(&inline_ctx)).key("body")),
                            None if !listed_files(h) && !invited => body.child(status_line(k, "empty", "This message has no text.".to_owned())),
                            None => body,
                        }
                    }
                };
                if let Some(cut) = &m.text_cut {
                    b = b.child(cut_line::<S>(k, mail, &h.id, cut.shown_bytes, cut.total_bytes));
                } else if h.clipped {
                    b = b.child(clipped_line::<S>(k, mail, &h.id));
                }
                b
            }
            // Its download failed: what's known, why (a lasting reason first), and Try again.
            ContentState::NotLoaded if let Some(f) = mail.download_failed(&h.id) => body.children(not_here::<S>(k, mail, key, m, look, Some(f))),
            // Where its text can't come now (offline, signed out, paused, or the account's
            // downloads failing while it can't sync), what's known and why, at once; the download
            // is still tried, and its text takes the line's place if it comes.
            ContentState::NotLoaded | ContentState::Loading if mail.text_wont_come(&key.account) || !h.fetchable => body.children(not_here::<S>(k, mail, key, m, look, None)),
            // The text is on its way: its start, from the preview, holds its place (an unfolded
            // message's text comes in a frame or two later, and loading lines would flicker).
            // Once it has waited a moment (a long conversation's earlier messages queue behind the
            // account's own downloads, up to a minute), quiet loading lines under its start say
            // the rest is coming: the start alone would read as the whole message.
            // The lines take the room its size says the rest needs; a message its start already
            // holds ends its start with an ellipsis instead.
            ContentState::NotLoaded | ContentState::Loading if !h.preview.trim().is_empty() => {
                let own = own_preview(&h.preview);
                let more = lines_after_start(m, own);
                // A start that is the whole text (a "Thanks") never ends in "…".
                let words = if mail.waiting_long(&h.id) && more == 0 && !start_is_whole(m, own) { format!("{}…", own.trim_end()) } else { own.to_owned() };
                let start = text(words).key("preview").font(look.body).color(theme::ink(k.dark).body).wrap().w_full();
                // The room is taken from the first frame, the lines drawn in it only once it has
                // waited: neither their coming nor (mostly) the text's moves what's below.
                if more > 0 {
                    let lines = loading(k, look, more);
                    let lines = if mail.waiting_long(&h.id) { lines } else { lines.layer_opacity(0.0).a11y_hidden() };
                    body.child(col().key("preview").w_full().gap(look.body.line_height * 0.5).child(start).child(lines))
                } else {
                    body.child(start)
                }
            }
            ContentState::NotLoaded | ContentState::Loading => body.child(loading(k, look, estimated_lines(m))),
            ContentState::Failed(f) => body.children(not_here::<S>(k, mail, key, m, look, Some(*f))),
        },
    };
    if let Some(f) = fold {
        let open = mail.is_quoted_open(&h.id);
        body = body.child(fold_control::<S>(k, &h.id, f, open));
        // Formatted mail opens to its whole HTML (laid out above, in place of the cut).
        if open && !html_cut
            && let Some(s) = split.as_ref()
        {
            let base = s.folded.iter().map(|b| b.level).min().unwrap_or(0);
            let inline_ctx = InlineCtx::new(mail, m);
            body = body.child(prose::<S>(k, &s.folded, &s.refs, quote_font, quote_font, base, look.measure, Some(&inline_ctx)).key("quoted"));
        }
    }
    FIND.with_borrow_mut(|f| *f = None);
    body = body.children(attachments::<S>(k, mail, m));
    // Where it was drawn, so earlier messages arriving above don't move it (`message_top`).
    let mut c = col()
        .key(format!("m-{}", h.id))
        .w_full()
        .gap(14.0)
        .on_layout_tx({
            let id = h.id.clone();
            move |_s: &mut S, r: [f32; 4], tx: &mut Tx| {
                TOPS.with_borrow_mut(|m| {
                    if m.len() > 512 && !m.contains_key(&id) {
                        m.clear();
                    }
                    m.insert(id.clone(), r[1])
                });
                tx.live_only();
            }
        })
        .child(header::<S>(k, mail, html, key, m, look, in_html));
    // A sign of impersonation the engine found speaks first (parts/impostor.rs).
    if let Some(line) = crate::parts::impostor::line(k, m) {
        c = c.child(line);
    } else if let Some(doubt) = sender_doubt(mail, m) {
        c = c.child(row().key("sender-doubt").w_full().mt(-6.0).role("note").label(doubt.clone()).child(text(doubt).font(ty::META).color(theme::ink(k.dark).muted).wrap().w_full().a11y_hidden()));
    }
    if let Some(p) = problem_line::<S>(k, mail, m) {
        c = c.child(p);
    }
    if mail.shows_details(&h.id) {
        c = c.child(details(k, mail, m));
    }
    c.child(body)
}

/// One plain line for what the engine couldn't read of a message (`Header.problem`), and what
/// the person can do about it. Nothing alarming: the rest of the message reads as usual.
fn problem_line<S: Host>(k: &Kit, mail: &Mail, m: &ReaderMessage) -> Option<El> {
    let i = theme::ink(k.dark);
    let h = &m.header;
    let files = h.attachments.iter().any(|a| !a.inline);
    let said = match h.problem.as_deref()?.split(" at ").next()? {
        "headerTooLarge" => "This message's header is unusually large, so only its start was read.".to_owned(),
        "unreadableHeader" => "Its sender and subject couldn't be read; the rest is shown as it came.".to_owned(),
        "unreadableStructure" => "Its layout couldn't be read, so its first part is shown as plain text.".to_owned(),
        "unreadableMessage" => "This message couldn't be read; only that it arrived is known.".to_owned(),
        "encrypted" if files => "This message is encrypted, and Crypt can't open it. Save the encrypted file below to open it in an app that has the key.".to_owned(),
        "encrypted" => "This message is encrypted, and Crypt can't open it. File › Save Original… keeps it, to open in an app that has the key.".to_owned(),
        _ => return None,
    };
    let mut r = row().key("problem").w_full().gap(6.0).center_y().flex_wrap().role("note").label(said.clone()).child(text(said).font(ty::UI).color(i.muted).wrap().shrink().a11y_hidden());
    if mail.html_body(&h.id).is_some() {
        r = r.child(quiet_button::<S>(k, "problem-browser", "Open in browser", Event::OpenInBrowserOf(h.id.clone())));
    }
    Some(r)
}

/// "The rest of this message is too long to show here", with the browser for its whole HTML.
/// A text over the reader's limit (a 50 MB log): its start is above; the whole of it opens as
/// a file.
fn cut_line<S: Host>(k: &Kit, mail: &Mail, id: &str, shown: u64, total: u64) -> El {
    let i = theme::ink(k.dark);
    let said = format!("Only the first {} of this message's {} is shown.", file_size(shown), file_size(total));
    let busy = mail.files().busy_any(id);
    let r = row().key("cut").w_full().gap(6.0).center_y().flex_wrap().role("status").child(text(said).font(ty::UI).color(i.muted).wrap().shrink());
    if busy {
        r.child(text("Opening the whole text…").font(ty::UI).color(i.faint))
    } else {
        r.child(quiet_button::<S>(k, "cut-open", "Open the whole text", Event::OpenWholeText(id.to_owned())))
    }
}

fn clipped_line<S: Host>(k: &Kit, mail: &Mail, id: &str) -> El {
    let i = theme::ink(k.dark);
    let said = "The rest of this message is too long to show here.";
    let mut r = row().key("clipped").w_full().gap(6.0).center_y().flex_wrap().role("status").child(text(said).font(ty::UI).color(i.muted).wrap().shrink());
    if mail.html_body(id).is_some() {
        r = r.child(quiet_button::<S>(k, "clipped-browser", "Open in browser", Event::OpenInBrowserOf(id.to_owned())));
    }
    r
}

/// A message that couldn't be shown (shield): it says so, and Show original gives its text as
/// it came, with nothing of the reader's done to it (no folding, structure, links or marks).
fn unshowable<S: Host>(k: &Kit, mail: &Mail, m: &ReaderMessage, look: ReaderLook) -> El {
    // What the failed drawing set for its message is put back.
    CODE_SPANS.set(false);
    CODE_FOLD.set(None);
    FIND.with_borrow_mut(|f| *f = None);
    let id = m.header.id.clone();
    let i = theme::ink(k.dark);
    let said = "This message couldn't be shown.";
    let mut c = col().key(format!("unshown-{id}")).w_full().gap(12.0).child(text(said).font(look.body).color(i.text).role("text").label(said));
    if mail.original_shown(&id) {
        let raw = original_text(mail, m);
        let shown = shield::quietly("original", || {
            let px = (look.body.size * 0.82).round();
            text(raw).font(TextStyle::new(px, 400.0).lh((look.body.size * 1.25).round()).family(rune::Family::SystemMono)).color(i.muted).selectable(true).selection_color(k.selection())
        });
        c = c.child(shown.unwrap_or_else(|| text("Its original couldn't be shown either. File › Save Original… keeps it as it was sent.").font(ty::META).color(i.muted)));
    } else {
        c = c.child(
            row()
                .gap(8.0)
                .child(quiet_button::<S>(k, &format!("show-original-{id}"), "Show original", Event::ShowOriginal(id.clone())))
                .child(quiet_button::<S>(k, &format!("report-issue-{id}"), crate::words::REPORT_ISSUE, Event::ReportIssue)),
        );
    }
    c
}

/// A folded message that couldn't be shown: one quiet line in its place.
fn unshowable_row(k: &Kit, id: &str) -> El {
    let i = theme::ink(k.dark);
    row().key(format!("unshown-row-{id}")).w_full().h(44.0).px(INSET).center_y().child(text("This message couldn't be shown.").font(reading::FOLDED).color(i.muted))
}

/// A message's text as it came (its plain text, else its HTML's source), the first 100 KB.
fn original_text(mail: &Mail, m: &ReaderMessage) -> String {
    const MOST: usize = 100_000;
    let s = match m.header.text.as_deref().filter(|t| !t.trim().is_empty()) {
        Some(t) => t.to_owned(),
        None => mail.html_body(&m.header.id).map(|b| String::from_utf8_lossy(b.whole()).into_owned()).unwrap_or_else(|| "(Nothing of it is here.)".to_owned()),
    };
    if s.len() > MOST { format!("{}…", &s[..s.floor_char_boundary(MOST)]) } else { s }
}

/// A small text button in a status line ("Try again", "Open in browser").
fn quiet_button<S: Host>(k: &Kit, key: &str, words: &str, event: Event) -> El {
    let i = theme::ink(k.dark);
    k.interactive(
        row()
            .key(key.to_owned())
            .role("button")
            .label(words.to_owned())
            .h(28.0)
            .px(8.0)
            .center_y()
            .radius(7.0)
            .focusable(true)
            .focus_ring(2.0, 1.0, i.accent)
            .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT)
            .cursor(rune::Cursor::Pointer)
            .child(text(words.to_owned()).font(ty::UI_MEDIUM).color(i.text).a11y_hidden())
            .on_press_tx(move |s: &mut S, tx: &mut Tx| s.send(event.clone(), tx)),
    )
}

/// 4,984 with the thousands marked.
pub(crate) fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// An address that says it takes no replies.
fn no_reply_address(address: &str) -> bool {
    let local = address.split('@').next().unwrap_or("").to_ascii_lowercase().replace(['-', '_', '.'], "");
    local.starts_with("noreply") || local.starts_with("donotreply") || local == "mailerdaemon"
}

/// Who the reply box names: the sender's whole display name ("Reply to Smart Cookie", "Reply to
/// Kelli Smart"), which the box shortens on screen but not in its spoken name.
fn reply_name(name: &str, address: Option<&str>) -> String {
    // The sender's whole display name, always (the lead's rule, round 19: guessing which names
    // are people's is wrong for someone; "Reply to Smart Cookie", "Reply to Kelli Smart"). Only a
    // forwarding service's rewrite is taken off ("Ana Ruiz via Team Forum", "via TeslaNav").
    let name = name.trim();
    let name = match name.find(" via ") {
        Some(i) if i > 0 => name[..i].trim(),
        _ => name.strip_prefix("via ").map(str::trim).unwrap_or(name),
    };
    if name.is_empty() { address.unwrap_or("").to_owned() } else { name.to_owned() }
}

/// The quiet field at a conversation's foot that opens the composer; with a draft kept, its
/// first words and a quiet "Draft".
fn reply_box<S: Host>(k: &Kit, to: &str, draft: Option<&str>, has_draft: bool, no_reply: bool) -> El {
    let i = theme::ink(k.dark);
    let words = draft.map(|b| b.split_whitespace().take(12).collect::<Vec<_>>().join(" ")).filter(|w| !w.is_empty());
    let draft_words_none = words.is_none();
    let field = row()
        .key("reply-closed")
        .role("button")
        .label(match (&words, has_draft, to.is_empty(), no_reply) {
            // A draft waits here: said before anything else.
            (Some(w), true, ..) => format!("Continue your draft: {w}"),
            (None, true, true, _) => "Continue your draft".to_owned(),
            (None, true, false, _) => format!("Continue your draft to {to}"),
            (_, false, true, _) => "Reply".to_owned(),
            (_, false, false, false) => format!("Reply to {to}"),
            (_, false, false, true) => format!("Reply to {to}, a no-reply address"),
        })
        .shortcut_hint("R")
        .w_full()
        .h(40.0)
        .px(INSET)
        .gap(10.0)
        .center_y()
        .radius(8.0)
        .focusable(true)
        .focus_ring(2.0, 1.0, i.accent)
        .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT).cursor(rune::Cursor::Pointer)
        .children(has_draft.then(|| text("Draft").font(weight(ty::META, 600.0)).color(i.text).a11y_hidden()))
        .child(text(words.unwrap_or_else(|| if to.is_empty() { "Reply".to_owned() } else { format!("Reply to {to}") })).font(ty::ROW).color(i.faint).truncate().grow(1.0).shrink().a11y_hidden())
        .children((no_reply && draft_words_none).then(|| text("No-reply address").font(ty::META).color(i.faint).a11y_hidden()))
        .child(keycap::words(k, "R"))
        .on_press_tx(|s: &mut S, tx: &mut Tx| s.send(Event::OpenReply, tx));
    k.interactive(field)
}

/// A subject as a title: without the "Re:" and "Fwd:" a reply piles on it.
fn title_of(subject: &str) -> String {
    let mut s = subject.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        let Some(p) = ["re:", "fwd:", "fw:", "aw:", "wg:", "tr:", "sv:", "vs:"].iter().find(|p| lower.starts_with(*p)) else { break };
        s = s[p.len()..].trim_start();
    }
    crate::words::subject(s)
}

/// The conversation's title, as its page heads it and a short window's band carries it (N3: the
/// band took the list's subject, the newest message's, so a reply sent turned it to "Re: …").
pub(crate) fn conversation_title(mail: &Mail, key: &Key, summary: Option<&Summary>) -> String {
    let page = mail.reader().page.as_ref().filter(|p| p.key == *key);
    title_of(&page.map(|p| p.title.clone()).or_else(|| summary.map(|s| s.facts.subject.clone())).unwrap_or_default())
}

/// More than one other person on a message of the open conversation: Reply all reaches someone
/// Reply doesn't.
pub fn reaches_others(mail: &Mail, key: &Key) -> bool {
    mail.reader().page.as_ref().filter(|p| p.key == *key).is_some_and(|p| {
        p.messages.iter().any(|m| {
            let h = &m.header;
            let mut others: Vec<String> = std::iter::once(&h.from).chain(&h.to).chain(&h.cc).filter_map(|x| x.address.clone()).filter(|a| !mail.is_mine(a) && mail.own_account(a).is_none()).map(|a| a.to_ascii_lowercase()).collect();
            others.sort();
            others.dedup();
            others.len() > 1
        })
    })
}

/// The title, its byline and the messages.
fn page<S: Host>(k: &Kit, mail: &Mail, html: &Html, key: &Key, summary: Option<&Summary>, look: ReaderLook) -> El {
    let i = theme::ink(k.dark);
    let reader = mail.reader();
    let page = reader.page.as_ref().filter(|p| p.key == *key);
    let subject = conversation_title(mail, key, summary);
    // The account only says something when there are several, and then by its address, as
    // Settings shows it: its name can be one the person never chose (an address's first part, a
    // command line's "workspace"), which reads as jargon under the subject (Ryan, 2026-12-01).
    let account = mail.directory().account(&key.account).filter(|_| mail.directory().accounts.len() > 1);
    let mut meta = Vec::new();
    if let Some(a) = account {
        meta.push(a.info.address.clone().filter(|x| !x.trim().is_empty()).unwrap_or_else(|| a.info.name.clone()));
    }
    // A read-only account isn't announced on every conversation: it's said once when the
    // account is added, and a refused change says why. How many messages it holds isn't said
    // either: they're on the page under it (Ryan, 2026-12-02: "this extra text is useless").
    // Remind me if no reply: when it comes back, or that no one has.
    meta.extend(crate::parts::followup::byline(mail, key));
    meta.extend(crate::parts::quiet::byline(mail, key));
    let mut byline = row().key("byline").gap(8.0).center_y();
    let has_byline = !meta.is_empty();
    // Read as words, without the dots between them.
    byline = byline.label(meta.join(", ")).child(text(meta.join("  ·  ")).font(ty::UI).color(i.muted).a11y_hidden());
    // A short window has room for two lines of it.
    let short = pane_height() < 560.0;
    // A subject that runs past two lines steps down, so it heads the page without shouting.
    // Past four lines (a subject hundreds of characters long) it ends with an ellipsis, the
    // whole subject under the pointer and in its heading's name.
    let title_font = if subject.chars().count() > 90 || (short && subject.chars().count() > 40) { reading::TITLE_NARROW } else { look.title };
    let heading = text(subject.clone()).font(title_font).color(i.text).wrap().max_lines(if short { 2 } else { 4 }).help(if short || subject.chars().count() > 160 { subject.clone() } else { String::new() }).selectable(true).role("heading").level(1).label(subject.clone());
    let title = col()
        .key("title")
        .w_full()
        .px(INSET)
        .gap(if look.title.size > 26.0 { 10.0 } else { 8.0 })
        .child(heading)
        // Nothing to say under the title (one account, no reminder): no line. No gist or
        // overview under it ("Ana asks …", "Waiting on their answer since …"): the messages
        // say it themselves (Ryan, 2026-12-02).
        .children((has_byline && !short).then_some(byline));
    // A short window (split view, a laptop's half): the subject is one line in the action line
    // instead of a title block, so the message starts in the window's top third (74).
    let mut title = Some(title);
    let mut doc = col().key("messages").w_full().children(if short { None } else { title.take() });
    if short {
        // The frame's band carries the subject in a short window (frame round 9).
        doc = doc.children(title.take().filter(|_| !look.title_in_band)).child(el().h(if look.title_in_band { 8.0 } else { 18.0 }));
    } else {
        doc = doc.child(el().h(28.0));
    }
    // Between the subject, the folded messages and the open ones there's only space.
    let rule = |key: String| el().key(key).h(0.0).a11y_hidden();
    let Some(page) = page else {
        // The conversation's headers are a local read away (a frame at most): nothing in their
        // place rather than a loading state, so an open that's already here never flashes one.
        return match (reader.failed, summary) {
            (Some(f), _) => doc.child(rule("rule-0".into())).child(el().h(24.0)).child(col().w_full().px(INSET).child(status_line(k, "failed", format!("Couldn't open this conversation. {}", sentence(f))))),
            // Its page is a moment away: who wrote the newest and when, from the list, over the
            // quiet loading state.
            (None, Some(s)) if mail.reader_stepped() || !(mail.reader_holding() || mail.reader_holding_local()) => doc.child(rule("rule-0".into())).child(el().h(24.0)).child(col().w_full().px(INSET).gap(14.0).child(pending_header(k, mail, s, look)).child(loading(k, look, 4))),
            (None, _) => doc,
        };
    };
    // Its messages appear together once their text is in (a moment at most for mail on this
    // computer), rather than loading lines and bodies landing one by one. Until then they're
    // laid out unseen, so formatted mail prepares for its place.
    let ready = page_ready(mail, html, key, look);
    let outer = doc;
    // A conversation between people: as turns (turns.rs).
    if mail.turns() {
        let doc = col().w_full().children(earlier_row::<S>(k, mail, key)).child(turns::messages::<S>(k, mail, html, key, page, look));
        return outer.child(if ready || mail.reader_stepped() { doc } else { doc.opacity(0.0).a11y_hidden() });
    }
    let mut doc = col().key("conversation-messages").w_full();
    // Folded messages sit between hairlines; an open message gets air and a hairline above.
    // Everything is keyed by message, a run of folded ones by its last, so the reader's scroll
    // anchor holds the row on screen when earlier messages arrive above it. A long run shows
    // its first and its last two, and how many are between.
    let mut run: Vec<&ReaderMessage> = Vec::new();
    let end_run = |run: &mut Vec<&ReaderMessage>| -> Option<(String, El)> {
        let last = run.last()?.header.id.clone();
        let msgs = std::mem::take(run);
        let mut rows: Vec<El> = Vec::new();
        let fold_row = |m: &ReaderMessage| {
            let id = &m.header.id;
            let row = shield::failed(id).is_none().then(|| shield::run(id, "draw", || folded::<S>(k, mail, &key.account, m, look))).flatten();
            [rule(format!("fold-rule-{id}")), row.unwrap_or_else(|| unshowable_row(k, id))]
        };
        if msgs.len() >= LONG_RUN && !mail.run_shown(&msgs[1].header.id) {
            let n = msgs.len();
            rows.extend(fold_row(msgs[0]));
            rows.push(rule(format!("run-rule-{}", msgs[1].header.id)));
            rows.push(more_row::<S>(k, mail, &key.account, &msgs[1..n - 2], look));
            for m in &msgs[n - 2..] {
                rows.extend(fold_row(m));
            }
        } else {
            for m in &msgs {
                rows.extend(fold_row(m));
            }
        }
        Some((last.clone(), col().key(format!("folded-{last}")).w_full().children(rows)))
    };
    // Messages sit straight on the page, no card round them: one hairline between each and the
    // next, a run of folded ones counting as one (Ryan, 2026-12-01: no cards).
    let mut after = mail.earlier_hidden().is_some();
    let close_run = |doc: El, run: &mut Vec<&ReaderMessage>, after: &mut bool| match end_run(run) {
        Some((last, rows)) => {
            let doc = doc.children(after.then(|| hairline(k, look, format!("sep-{last}"))));
            *after = true;
            doc.child(rows)
        }
        None => doc,
    };
    doc = doc.children(earlier_row::<S>(k, mail, key));
    // While the composer is open here, it is the draft: the kept draft steps out of its way.
    let composing = matches!(mail.reply(), Reply::Open { thread } if thread == key);
    for (idx, m) in page.messages.iter().enumerate() {
        let id = &m.header.id;
        if is_draft(mail, m) && (composing || set_aside(mail, m)) {
            continue;
        }
        if mail.shows_in_full(page, idx) {
            doc = close_run(doc, &mut run, &mut after);
            // Formatted mail the HTML engine panicked on shows as its text; with none, it can't
            // be shown at all.
            if html.engine_panicked(id) && m.header.text.as_deref().is_none_or(|t| t.trim().is_empty()) {
                shield::fail(id, "measure");
            }
            // One message that can't be drawn says so; the rest of the page draws (shield).
            let drawn = shield::failed(id).is_none().then(|| shield::run(id, "draw", || if is_draft(mail, m) {
                draft_message::<S>(k, mail, m, look, None).mx(0.0).px(0.0)
            } else {
                message::<S>(k, mail, html, key, m, look)
            })).flatten();
            let shown = drawn.unwrap_or_else(|| unshowable::<S>(k, mail, m, look));
            // "New" over the first message new to the person, after ones they've read.
            let marker = (mail.first_new() == Some(idx)).then(|| {
                // Spoken as the start of the message's own heading ("New, Ana Ruiz, …"); drawn in
                // ink, not the accent (the accent is the unread dot, focus and selection).
                row().key("new-marker").w_full().px(INSET).pt(10.0).a11y_hidden().child(text("New").font(ty::META).color(i.faint))
            });
            // A formatted message wider than the column widens its slot round it.
            let wide = html.view(id).filter(|_| shows_html(mail, m)).map(|v| message_widths(look, None)(v.design_width_pt()));
            let reach = bleed(look, wide.map_or(0.0, |w| ((w - look.measure) / 2.0).max(0.0)));
            doc = doc.child(full_card(k, id, look, reach, marker, shown, after));
            after = true;
        } else {
            run.push(m);
        }
    }
    let doc = close_run(doc, &mut run, &mut after);
    // A first open waits unseen for its formatting; a step shows what's here with the quiet
    // loading state for what isn't.
    outer.child(if ready || mail.reader_stepped() { doc } else { doc.opacity(0.0).a11y_hidden() })
}

/// A long conversation opened on its window: the earlier messages, a press away (and, scrolled
/// up to, on their way by themselves).
fn earlier_row<S: Host>(k: &Kit, mail: &Mail, key: &Key) -> Option<El> {
    let i = theme::ink(k.dark);
    let n = mail.earlier_hidden()?;
    // On their way: it says so, and a press doesn't ask again.
    let fetching = mail.earlier_fetching();
    let words = match (n, fetching) {
        (1, false) => "1 earlier message".to_owned(),
        (n, false) => format!("{} earlier messages", thousands(n)),
        (1, true) => "Getting 1 earlier message…".to_owned(),
        (n, true) => format!("Getting {} earlier messages…", thousands(n)),
    };
    let b = row()
        .key("earlier")
        .role("button")
        .label(if fetching { words.clone() } else { format!("{words}, show them") })
        .busy(fetching)
        .w_full()
        .h(44.0)
        .px(INSET)
        .gap(10.0)
        .center_y()
        .radius(10.0)
        .focusable(true)
        .focus_ring(2.0, 1.0, i.accent)
        .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT)
        .cursor(rune::Cursor::Pointer)
        .child(icon(&glyphs::CHEVRON_UP, 11.0).color(i.faint).a11y_hidden())
        .child(text(words).font(reading::FOLDED).color(i.muted).a11y_hidden())
        .on_press_tx(|s: &mut S, tx: &mut Tx| s.send(Event::EarlierMessages, tx))
        // Scrolled up to it (the person reading upward, not the page at rest where it
        // opened): the next 200 come by themselves, above, nothing moving.
        .on_layout_tx({
            let here = crate::mail::key_str(key);
            move |s: &mut S, _r: [f32; 4], tx: &mut Tx| {
            // Only this conversation's own scroll (the last one's can still be recorded).
            let near_top = SCROLL.with_borrow(|v| v.as_ref().is_some_and(|(k, y, max, _)| *k == here && *max > 0.0 && *y < 400.0 && *y < *max - 1.0));
            if near_top && SCROLLED_UP.get() {
                s.send(Event::EarlierMessages, tx);
            }
        }});
Some(k.interactive(b))
}

/// A message shown in full, straight on the page: no card, edge or corners of its own (Ryan,
/// 2026-12-01: four surfaces fought, the page, the card's edge, its fill and the mail's own), its
/// text on the column's text edges, its slot reaching `reach` past them. `after` something above
/// it, a hairline between them; "New" over it where the person's new mail starts. No bar or other
/// mark on the message the keys act on (no focus bars).
fn full_card(k: &Kit, id: &str, look: ReaderLook, reach: f32, marker: Option<El>, shown: El, after: bool) -> El {
    let card = col().key(format!("card-{id}")).w(reach_width(look, reach)).ml(-reach).px(INSET + reach).pt(MESSAGE_PAD).pb(MESSAGE_PAD).child(shown);
    col()
        .key(format!("full-{id}"))
        .w_full()
        .children(marker)
        .child(if after { hairline(k, look, format!("rule-{id}")) } else { el().key(format!("rule-{id}")).h(0.0).a11y_hidden() })
        .child(card)
        .hover_group()
}

/// Above and below a message's words, inside its slot.
const MESSAGE_PAD: f32 = 22.0;

/// The one line between a conversation's messages (and before its reply), as wide as their slots.
fn hairline(k: &Kit, look: ReaderLook, key: String) -> El {
    let reach = bleed(look, 0.0);
    el().key(key).w(reach_width(look, reach)).ml(-reach).h(1.0).fill(theme::ink(k.dark).rule).a11y_hidden()
}

/// Whether the conversation shows the copy of a message the engine sent: one of the person's,
/// dated about when it went, that starts with its words (its preview, else its text).
fn has_copy(mail: &Mail, key: &Key, o: &crate::compose::Outgoing) -> bool {
    let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let start: String = flat(&o.draft.fields.body).chars().take(24).collect();
    let Some(page) = mail.reader().page.as_ref().filter(|p| p.key == *key) else { return false };
    page.messages.iter().any(|m| {
        let said = if m.header.preview.trim().is_empty() { m.header.text.as_deref().unwrap_or("") } else { m.header.preview.as_str() };
        is_me(mail, m) && !is_draft(mail, m) && (m.header.date - o.at_ms).abs() <= 5 * 60_000 && (said.trim().is_empty() || flat(said).starts_with(&start))
    })
}

/// The slot the composer fills (a reply's under the conversation, a new message's page), as wide
/// as the messages' slots and reaching as far past the column, and the inset from its edge to its
/// words, which sit on the messages' text edge (O15: the reply was 10 to 14 pt narrower each side
/// than the messages above it).
pub(crate) fn card_slot(look: ReaderLook) -> (El, f32) {
    let reach = bleed(look, 0.0);
    (row().w(reach_width(look, reach)).ml(-reach), INSET + reach)
}

/// One of the person's messages on its way (parts/compose.rs `outgoing`), drawn as the message
/// its sent copy will be: the same card, header and text, its original folded behind the same
/// "…", so the copy takes its place in the conversation with nothing moving (W5: the borderless
/// block became a card, its header and the reply under it moving). `when` stands where the
/// copy's date will ("Sending…", "Waiting to send"), red for a `problem`; `muted` writes the
/// words in the secondary tone while they wait to go; `under` is what it offers meanwhile (Edit,
/// Try now). Its words are keyed `out-{id}/out-body` (`Tx::launch` from the card).
#[allow(clippy::too_many_arguments)]
pub(crate) fn outgoing_card<S: Host>(k: &Kit, mail: &Mail, account: &str, look: ReaderLook, id: u64, from: &str, to: &[inbox_api::mail::Person], cc: &[inbox_api::mail::Person], words: &str, quote_text: &str, when: String, problem: bool, muted: bool, under: Vec<El>) -> El {
    let i = theme::ink(k.dark);
    // "Me", and which of the person's addresses it's from where they have several (`header`).
    let from = from.trim();
    let address = (!from.is_empty() && mail.own_account_for(from, account).is_some_and(|a| a.info.id != account || own_addresses(a) > 1)).then(|| from.to_owned());
    let mut name = row().gap(8.0).items_end().min_w(0.0).shrink().child(text("Me").truncate().shrink().min_w(0.0).font(look.sender).color(i.muted));
    if let Some(a) = address {
        name = name.child(text(a).font(ty::UI).color(i.faint).truncate().shrink());
    }
    // The recipients' line where the copy's is, its chevron with it (it opens nothing yet).
    let narrow = look.measure < reading::NARROW;
    let line = people_line(mail, account, to, cc).filter(|_| pane_height() >= 560.0 || !narrow).map(|to| {
        row().h(28.0).my(-4.0).px(5.0).ml(-5.0).gap(4.0).center_y().min_w(0.0).shrink().child(text(to).font(ty::UI).color(i.muted).truncate().shrink()).child(icon(&glyphs::CHEVRON_DOWN, 11.0).color(i.faint).a11y_hidden())
    });
    let (beside, below) = if narrow { (None, line) } else { (line, None) };
    let first = row().w_full().gap(8.0).min_w(0.0).center_y().h(look.sender.line_height).child(name).children(beside);
    let header = row()
        .key("header")
        .w_full()
        .gap(12.0)
        .items_start()
        .child(col().grow(1.0).min_w(0.0).gap(2.0).child(first).children(below.map(|e| row().min_w(0.0).child(e))))
        .child(row().h(look.sender.line_height).center_y().child(text(when).key("send-state").font(ty::META).color(if problem { k.c.danger.fg } else { i.faint }).ml(6.0)));
    // Its text as the copy's will read (`read_text`): the words, then the original folded.
    let quote_font = if look.body.size < reading::BODY.size { reading::QUOTE_NARROW } else { reading::QUOTE };
    let whole = if quote_text.trim().is_empty() { words.to_owned() } else { format!("{}\n\n{quote_text}", words.trim_end()) };
    let split = quote::split(&whole);
    let shown = if muted {
        text(words.to_owned()).font(look.body).color(i.muted).wrap().w_full()
    } else if split.shown.is_empty() {
        prose::<S>(k, &quote::split(words).shown, &split.refs, look.body, quote_font, 0, look.measure, None)
    } else {
        prose::<S>(k, &split.shown, &split.refs, look.body, quote_font, 0, look.measure, None)
    };
    let mut body = col().w_full().gap((look.body.line_height * 0.6).round()).child(shown.key("out-body"));
    if split.fold.is_some() && !muted {
        // The copy's "…" (`fold_control`), drawn alone: nothing here unfolds yet.
        let glyph = row().h(20.0).w(32.0).center().child(icon(&MORE, 14.0).color(i.muted));
        body = body.child(row().a11y_hidden().child(row().h(28.0).w(40.0).ml(-13.0).my(-4.0).center().child(glyph)));
    }
    let message = col().key(format!("out-{id}")).w_full().gap(14.0).child(header).child(body).children(under);
    full_card(k, &format!("out{id}"), look, bleed(look, 0.0), None, message, true)
}

thread_local! {
    /// The conversation the reader last kept a notice's room under, whether a reply was being
    /// written then, and that room (N4).
    static NOTICE_ROOM: std::cell::RefCell<Option<(String, bool, f32)>> = const { std::cell::RefCell::new(None) };
}

/// The room the page keeps at its foot for a notice: given when one comes up, then kept while the
/// same conversation shows the same way (read, or with a reply open), so one leaving never
/// shortens the page under a reader scrolled to its end (N4: at 640 the conversation scrolled
/// itself ~36 pt as "Sent" went). Nothing moves when it comes either: room added below the end
/// moves nothing on screen. It goes once it can without moving anything: the page at rest where
/// the shorter page still reaches (not within the room of its end; with a reply open, only on a
/// page taller than the pane, as the room also sets the reply's height). A reply opened or closed
/// starts afresh (the page changes then anyway), so a reply opened once the notice has gone has
/// Send at its foot.
fn notice_room(mail: &Mail, shown: &str, composing: bool) -> f32 {
    let up = notice::room(mail);
    NOTICE_ROOM.with(|held| {
        let mut held = held.borrow_mut();
        if up > 0.0 {
            *held = Some((shown.to_owned(), composing, up));
            return up;
        }
        match &*held {
            Some((key, was, room)) if key == shown && *was == composing && !SCROLL.with_borrow(|s| s.as_ref().is_some_and(|(k, y, max, _)| k == shown && *y <= if composing { *max - *room } else { (*max - *room).max(0.0) } + 0.5)) => *room,
            _ => {
                *held = None;
                0.0
            }
        }
    })
}

/// The conversation the reader shows (key), in a scroll view that fills the height it's given.
pub fn thread_view<S: Host>(k: &Kit, mail: &Mail, html: &Html, composer: &crate::compose::Composer, key: &Key, look: ReaderLook) -> El {
    set_text_size(mail.settings().text_size);
    let pane = pane();
    let look = fit(look, pane);
    let summary = mail.summary(key);
    let facts = summary.map(|s| (s.facts.starred, s.facts.unread));
    // (Turns: photos and people's pictures draw again as they decode.)
    let version = (crate::mail::key_str(key), mail.revisions().reader, facts, theme::look(), look.measure.to_bits(), look.body.size.to_bits(), shield::revision(), mail.directory().revision, html.revision, (mail.files().photos_ready(), crate::mail::faces::revision()));
    // (The reader's own revision covers its page, its focus and what's unfolded.)
    let open = matches!(mail.reply(), Reply::Open { thread } if thread == key);
    let to = mail
        .reader()
        .page
        .as_ref()
        .filter(|p| p.key == *key)
        .and_then(|p| p.messages.last())
        .map(|m| {
            // Replying to one's own message goes to whoever it went to.
            // This account's own message (another of the person's accounts is someone to answer).
            let own = m.header.from.address.as_deref().and_then(|a| mail.own_account_for(a, &key.account)).is_some_and(|a| a.info.id == key.account);
            let (p, addr) = if own { (m.header.to.first().map(|p| person(mail, &key.account, &p.name, p.address.as_deref())), m.header.to.first().and_then(|p| p.address.clone())) } else { (None, m.header.from.address.clone()) };
            let name = p.unwrap_or_else(|| match m.header.from.address.as_deref().and_then(|a| mail.own_account_for(a, &key.account)) {
                Some(a) => format!("me · {}", own_label(mail, a)),
                None => sender_name(mail, &key.account, m),
            });
            // A sender with neither name nor address: just "Reply".
            if m.header.from.address.is_none() && m.header.from.name.trim().is_empty() && !own {
                String::new()
            } else {
                reply_name(&name, addr.as_deref())
            }
        })
        .unwrap_or_default();
    // A sender that takes no replies (no-reply@…) is said so in the box.
    let no_reply = mail
        .reader()
        .page
        .as_ref()
        .filter(|p| p.key == *key)
        .and_then(|p| p.messages.last())
        .filter(|m| !is_me(mail, m))
        .and_then(|m| m.header.from.address.as_deref())
        .is_some_and(no_reply_address);
    // An account that can't send offers no reply box; nor does a conversation whose messages
    // aren't showing yet, or whose newest is the person's draft (pressing it carries on).
    let last_draft = mail.reader().page.as_ref().filter(|p| p.key == *key).and_then(|p| p.messages.last()).is_some_and(|m| is_draft(mail, m));
    let can_reply = mail.directory().rights(&key.account).reply;
    let composing = open && composer.draft.as_ref().is_some_and(|d| d.thread_key().as_ref() == Some(key));
    // The closed box waits for the messages and steps aside for a draft; the composer, once
    // open, always shows. It waits as the keys step too: a page still drawing its body's loading
    // lines is a guess at its height, and a box under it would move when the body lands.
    let ready = page_ready(mail, html, key, look);
    let boxed = can_reply && (composing || (ready && !last_draft && !mail.on_feed()));
    // The page follows the cursor in the frame it moves: the title, sender and date from what
    // the list has, the body as soon as it's here (read and formatted ahead for the next ones).
    let shown_key = crate::mail::key_str(key);
    let room = notice_room(mail, &shown_key, composing);
    let line = look.body.line_height;
    let draft_words = composer.outbox.draft_for(key).map(|d| d.fields.body.as_str());
    let has_draft = mail.has_draft(key) || draft_words.is_some();
    let messages_v = hash64(&version);
    let box_v = (boxed && !composing).then(|| hash64(&(&to, draft_words, has_draft, no_reply, theme::look(), look.measure.to_bits())));
    // A first open (launch, or the reader opening from nothing) shows its page whole or not at
    // all while its hold lasts: no title over loading lines in the first frame.
    let unseen = !ready && !composing && !mail.reader_stepped() && (mail.reader_holding() || mail.reader_holding_local()) && mail.reader().failed.is_none();
    let doc = col()
        .key("page")
        .w_full()
        // A short window (split view, a small laptop half) gives its height to the reading, not
        // to air above the title.
        .pt(if pane_height() < 560.0 { look.top.min(12.0) } else { look.top })
        .pb(if composing { 12.0 + theme::frame::safe()[2] } else if mail.reader().keep_room { 96.0 + pane_height() } else { 96.0 })
        // While a reply is written the page is at least the pane's height, the reply filling
        // what the conversation leaves, Send at its foot (a short window's too, B1).
        .min_h(if composing { (theme::frame::body() - room).max(0.0) } else { 0.0 })
        .opacity(if unseen { 0.0 } else { 1.0 })
        .child(rune::memo("messages", messages_v, || {
            // Past the per-message boundaries, the conversation's own parts (its title, the
            // earlier-messages row): one that fails says so, and the app goes on.
            let whole = crate::mail::key_str(key);
            let drawn = shield::failed(&whole).is_none().then(|| shield::run(&whole, "draw", || page::<S>(k, mail, html, key, summary, look))).flatten();
            drawn.unwrap_or_else(|| col().key("page-failed").w_full().px(INSET).child(status_line(k, "failed", "This conversation couldn't be shown.".to_owned())))
        }))
        .children(crate::parts::compose::outgoing::<S>(k, mail, composer.outbox.outgoing_for(key, crate::compose::now_ms()).filter(|o| !(o.draft.engine && o.state == crate::compose::SendState::Sent && has_copy(mail, key, o))).collect(), look))
        .children(boxed.then(|| {
            // On the page under the conversation, as its messages are: the same hairline above it.
            if composing {
                col().w_full().grow(1.0).child(hairline(k, look, "reply-rule".into())).child(card_slot(look).0.grow(1.0).child(crate::parts::compose::area::<S>(k, mail, composer, look)))
            } else {
                // Its words on the text's edge, its fill past it.
                col().w_full().child(hairline(k, look, "reply-rule".into())).child(el().h(10.0)).child(row().w_full().child(rune::memo("reply-closed", box_v.unwrap_or(0), || reply_box::<S>(k, &to, draft_words, has_draft, no_reply)))).children(crate::parts::chips::line::<S>(k, mail).map(|l| l.px(INSET)))
            }
        }));
    let width = look.measure;
    let title = summary.map(|s| s.facts.subject.clone()).unwrap_or_default();
    let viewport = col()
        .key(KEY)
        .on_layout_tx(|_s: &mut S, r: [f32; 4], tx: &mut Tx| {
            VIEW_TOP.set(r[1]);
            tx.live_only();
        })
        .role("article")
        .label(title)
        .focusable(true)
        .no_focus_ring()
        .w_full()
        .h_full()
        .min_h(0.0)
        .scroll(rune::ScrollSpec { stick_bottom: false })
        // Space and Shift-Space page the conversation while the keys are in it, as Page Down and
        // Page Up do, on a press and on its repeats. Space crosses into the next conversation
        // (which opens, and so is read) only on a fresh press, never a repeat, made while the
        // page is already at its end and at rest (5B1: a held Space walked the whole inbox,
        // marking each read). Shift-Space never crosses.
        // Where it's scrolled, for the person's place in it and for Space.
        .on_scroll_offset({
            let k = shown_key.clone();
            move |at: rune::ScrollPos| {
                SCROLL.with_borrow_mut(|s| {
                    // A new conversation (or a scroll): the moment it last moved, for "at rest".
                    // What's shown changing (a fold opening, pictures landing, the reply closing)
                    // counts as moving: the page has to come to rest again.
                    let moved = s.as_ref().is_none_or(|(kk, y, max, view)| *kk != k || (*y - at.offset[1]).abs() > 0.5 || (*max - at.max[1]).abs() > 0.5 || (*view - at.viewport[1]).abs() > 0.5);
                    // Scrolled upward within the same conversation: the earlier messages may come.
                    let up = s.as_ref().is_some_and(|(kk, y, ..)| *kk == k && at.offset[1] < *y - 0.5);
                    if s.as_ref().is_none_or(|(kk, ..)| *kk != k) {
                        SCROLLED_UP.set(false);
                        SHOWN_AT.set(Some(rune::time::Instant::now()));
                        SPACE_HELD.set(None);
                    } else if up {
                        SCROLLED_UP.set(true);
                    }
                    if moved {
                        MOVED_AT.set(Some(rune::time::Instant::now()));
                    }
                    *s = Some((k.clone(), at.offset[1], at.max[1], at.viewport[1]));
                })
            }
        })
        .on_key(move |s: &mut S, ev: &rune::KeyEvent, tx: &mut Tx| {
            if ev.is_command('o') && !ev.mods.shift && !ev.mods.alt {
                return open_files(s, tx);
            }
            let space = matches!(&ev.key, rune::Key::Text(t) if t == " ") && !ev.mods.cmd && !ev.mods.alt && !ev.mods.ctrl;
            // The reader itself, or a message heading in it that N or P brought the keys to (a
            // field or control inside keeps its own keys).
            let on_reader = tx.focused().is_some_and(|f| f == KEY || f.ends_with(&format!("/{KEY}")) || ((f.starts_with(&format!("{KEY}/")) || f.contains(&format!("/{KEY}/"))) && f.ends_with("/heading")));
            if space && on_reader {
                // A screen less two lines, so the last two read stay in view; at the end of a
                // conversation Space goes on to the next one (Shift-Space at the top stays).
                let Some((_, y, max, view)) = SCROLL.with_borrow(|s| s.clone()) else {
                    tx.scroll_page(KEY, if ev.mods.shift { -1 } else { 1 });
                    return true;
                };
                let step = (view - 2.0 * line).max(line);
                // At rest: nothing has scrolled it for a moment (a page's glide, or the
                // conversation having just opened, counts as moving).
                let now = rune::time::Instant::now();
                let at_rest = MOVED_AT.get().is_none_or(|t| now.duration_since(t) >= SPACE_REST);
                if ev.mods.shift {
                    if y > 0.5 {
                        tx.scroll_to(KEY, 0.0, (y - step).max(0.0));
                        MOVED_AT.set(Some(now));
                    }
                } else if y >= max - 1.0 {
                    // A page with nothing to scroll is at its end the moment it opens: it goes on
                    // only once it has been shown long enough to read, or on a second press.
                    let here = SCROLL.with_borrow(|s| s.as_ref().map(|(k, ..)| k.clone()));
                    let second = SPACE_HELD.with_borrow(|h| h.is_some() && *h == here);
                    let glanced = max > 1.0 || SHOWN_AT.get().is_none_or(|t| now.duration_since(t) >= SPACE_GLANCE);
                    if !tx.key_repeat() {
                        // A second press needs the page at rest too: Space hammered at a key's
                        // rate mustn't run through a list of short notes.
                        if at_rest && (second || glanced) {
                            SPACE_HELD.set(None);
                            s.send(Event::Move(1), tx);
                        } else if max <= 1.0 {
                            // (A long page's end waits for its rest alone: two quick taps
                            // paging through it mustn't run on past it.)
                            SPACE_HELD.set(here);
                        }
                    }
                } else {
                    tx.scroll_to(KEY, 0.0, (y + step).min(max));
                    MOVED_AT.set(Some(now));
                }
                return true;
            }
            false
        })
        // Text arriving above what's on screen doesn't move it.
        .scroll_anchor()
        .scroll_edge_fade(24.0)
        // One conversation's page, keyed by it: moving to another (J and K over the list, a
        // preview becoming the next) is a cut, with nothing of the last one fading over the
        // new one, nothing under its title springing, at any key-repeat rate.
        // Inside it nothing animates either (a body landing, a title rewrapping): a page is
        // always drawn whole and where it ends up.
        // The notice's room goes under the page, not on the reader's frame: the viewport's
        // height stays put as the notice comes and goes, and the page still scrolls clear of it.
        .child(col().key(format!("conversation-{shown_key}")).w_full().pb(room).transition(rune::Transition::none()).instant_changes().child({
            // The column at its leading edge (`lead`), the pane's gutter kept past it.
            let (at, _) = column_edges(look, pane);
            row().w_full().pl(at).pr(margin(pane)).child(doc.w_full().max_w(width + 24.0)).child(el().grow(1.0).a11y_hidden())
        }));
    // While the link line shows, the page ends above it (98), unless the pointer is in that
    // strip itself (then the line moves aside instead: shortening the page under the pointer
    // would clip the link it's on and the line would come and go).
    let hint = print_bar::<S>(k, mail).or_else(|| file_ask_bar::<S>(k, mail)).or_else(|| link_hint::<S>(k, html));
    let foot = if hint.is_some() && !pointer_low() { LINK_FOOT } else { 0.0 };
    col()
        .key("reader-room")
        .w_full()
        .h_full()
        .min_h(0.0)
        .pb(foot)
        .on_pointer_move_any(|p: rune::PointerEvent, tx: &mut Tx| {
            POINTER_Y.set(p.y);
            tx.live_only();
        })
        .children(find_bar::<S>(k, mail))
        .child(k.scroll_bar(viewport))
        .children(hint)
}

fn hash64(v: &impl std::hash::Hash) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

/// The open conversation's find (⌘F): the field, how many matches and which, the next and
/// previous, and closing. Enter steps forward, Shift-Enter back, Escape closes.
fn find_bar<S: Host>(k: &Kit, mail: &Mail) -> Option<El> {
    let f = mail.thread_find()?;
    let i = theme::ink(k.dark);
    let hits = mail.thread_matches();
    let n = hits.len();
    let formatted = hits.get(f.at).is_some_and(|h| h.formatted);
    // The count is only of what's marked; folded formatted mail that has the words is said to,
    // without a count it can't show.
    let _ = formatted;
    let folded = mail.thread_unmarked();
    let also = match folded {
        0 => String::new(),
        1 => " · also in a folded message".to_owned(),
        n => format!(" · also in {n} folded messages"),
    };
    let count = match (f.query.trim().is_empty(), n) {
        (true, _) => String::new(),
        (false, 0) if folded > 0 => format!("No matches shown{also}"),
        (false, 0) => "No matches".to_owned(),
        (false, n) => format!("{} of {n}{also}", f.at + 1),
    };
    let keys = |s: &mut S, ev: &rune::KeyEvent, tx: &mut Tx| -> bool {
        let e = match &ev.key {
            rune::Key::Enter => Event::ThreadFindStep(if ev.mods.shift { -1 } else { 1 }),
            rune::Key::Escape => Event::ThreadFindClose,
            _ => return false,
        };
        s.send(e, tx);
        true
    };
    let input = rune::text_input(&f.edit, ty::ROW)
        .key(FIND_FIELD_KEY)
        .single_line()
        .grow(1.0)
        .min_w(80.0)
        .py(5.0)
        .color(i.text)
        .placeholder("Find in conversation", i.faint)
        .caret(i.text, k.selection())
        .label("Find in conversation")
        .on_edit(|s: &mut S| s.thread_find_edit())
        .on_input_change(|s: &mut S, tx: &mut Tx| {
            let text = s.thread_find().text.clone();
            s.send(Event::ThreadFindQuery(text), tx);
        })
        .on_input_key(keys);
    let button = |key: &str, glyph: &'static Icon, label: &str, event: Event, on: bool| {
        let b = row()
            .key(key.to_owned())
            .role("button")
            .label(label.to_owned())
            .help(label.to_owned())
            .size(28.0, 28.0)
            .center()
            .radius(7.0)
            .focusable(on)
            .focus_ring(2.0, 1.0, i.accent)
            .hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT)
            .cursor(rune::Cursor::Pointer)
            .child(icon(glyph, 13.0).color(if on { i.muted } else { i.faint }).a11y_hidden());
        let b = if on { b.on_press_tx(move |s: &mut S, tx: &mut Tx| s.send(event.clone(), tx)) } else { b };
        k.interactive(b)
    };
    let bar = row()
            .key("thread-find")
            .role("search")
            .label("Find in conversation")
            .w_full()
            .h(44.0)
            .px(16.0)
            .gap(8.0)
            .center_y()
            .fill(i.page)
            .child(icon(&glyphs::SEARCH, 14.0).color(i.faint).a11y_hidden())
            .child(input)
            .child(text(count.clone()).font(ty::META).color(i.faint).role("status").label(count).live_region(rune::LiveRegion::Polite))
            .child(button("find-previous", &glyphs::CHEVRON_UP, "Previous match", Event::ThreadFindStep(-1), n > 0))
            .child(button("find-next", &glyphs::CHEVRON_DOWN, "Next match", Event::ThreadFindStep(1), n > 0))
            .child(button("find-close", &icons::CLOSE, "Close find", Event::ThreadFindClose, true));
    Some(col().w_full().child(bar).child(el().w_full().h(1.0).fill(i.rule).a11y_hidden()))
}

/// The room the link line takes at the pane's foot while it shows.
const LINK_FOOT: f32 = 40.0;

thread_local! {
    /// Where the pointer last moved in the reader's room, from its top.
    static POINTER_Y: std::cell::Cell<f32> = const { std::cell::Cell::new(-1.0) };
}

/// The pointer is in the strip the link line would take.
fn pointer_low() -> bool {
    POINTER_Y.get() > pane_height() - LINK_FOOT - 8.0
}

/// Where the link under the pointer really goes, small at the reader's lower left over whatever
/// is there, as a browser's status line: its registrable domain strong, the rest quiet, the host
/// in punycode where its letters mix scripts (`Html::check_any`). A link whose words name another
/// address, pressed, asks here before it opens; one that won't open here says why.
fn link_hint<S: Host>(k: &Kit, html: &Html) -> Option<El> {
    let i = theme::ink(k.dark);
    // A question or a refusal stays until it's answered or another link is pointed at.
    let url = html.confirm.as_deref().or(html.refused.as_deref()).or(html.hover.as_deref()).or(html.focus_link.as_deref())?;
    // The reader's own "Show all N lines" goes nowhere: nothing to say about it.
    if url.starts_with(crate::mail::machine::show_code()) || crate::mail::machine::reader_own(url) {
        return None;
    }
    let check = html.check_any(url);
    let confirm = html.confirm.as_deref() == Some(url);
    let refused = html.refused.as_deref() == Some(url);
    // Lower left, or lower right with the pointer in the strip (it's never under the pointer).
    let low = pointer_low();
    let room = (pane() / 2.0 - 24.0).max(160.0);
    let bar = move |e: El| if low { e.pin(None, None, Some(12.0), Some(8.0 + theme::frame::safe()[2])).max_w(room) } else { e.pin(Some(12.0), None, None, Some(8.0 + theme::frame::safe()[2])).max_w(560.0) };
    let bar = move |e: El| bar(e).key("link-hint").min_h(24.0).px(8.0).py(3.0).gap(6.0).center_y().radius(6.0).fill(i.raised).border(1.0, i.edge);
    if refused {
        let scheme = url.split(':').next().unwrap_or("").to_owned();
        let said = format!("Crypt opens web and mail links only; this is a “{scheme}:” link.");
        return Some(bar(row()).role("status").label(said.clone()).child(text(said).font(ty::META).color(i.muted).truncate()));
    }
    let (host, path) = match &check {
        Some(c) => {
            let rest = url.split_once("://").map(|(_, r)| r).or_else(|| url.strip_prefix("mailto:")).unwrap_or(url);
            let rest = rest.split_once(['/', '?', '#']).map(|(_, p)| &rest[rest.len() - p.len() - 1..]).unwrap_or("");
            (c.host.clone(), if url.starts_with("mailto:") { String::new() } else { rest.to_owned() })
        }
        None => (url.strip_prefix("https://").unwrap_or(url).to_owned(), String::new()),
    };
    let strong = link_domain(&host);
    let lead = host.len().saturating_sub(strong.len());
    let shown = format!("{host}{path}");
    let spans = vec![Span::new(0, lead).color(i.faint), Span::new(lead, host.len()).color(i.text).weight(600.0), Span::new(host.len(), shown.len()).color(i.faint)];
    let line = rich(shown.clone(), spans).font(ty::META).truncate().a11y_hidden();
    if confirm {
        let said = format!("This link goes to {strong}, not where its words say.");
        let target = url.to_owned();
        let open = k.interactive(row().key("link-open").role("button").label(format!("Open {strong}")).h(22.0).px(6.0).center().radius(5.0).focusable(true).focus_ring(2.0, 1.0, i.accent).hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT).cursor(rune::Cursor::Pointer).child(text("Open").font(ty::META).color(i.text).a11y_hidden()).on_press_tx(move |s: &mut S, tx: &mut Tx| s.html_event(HtmlViewEvent::OpenLink(target.clone()), tx)));
        let cancel = k.interactive(row().key("link-cancel").role("button").label("Don't open").h(22.0).px(6.0).center().radius(5.0).focusable(true).focus_ring(2.0, 1.0, i.accent).hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT).cursor(rune::Cursor::Pointer).child(text("Cancel").font(ty::META).color(i.muted).a11y_hidden()).on_press_tx(|s: &mut S, _tx: &mut Tx| {
            let h = s.html_mut();
            h.confirm = None;
            h.hover = None;
            h.revision += 1;
        }));
        return Some(bar(row()).role("alert").label(format!("{said} {shown}. Press Return on the link again to open it.")).child(text(said).font(ty::META).color(i.text).shrink().truncate().a11y_hidden()).child(open).child(cancel));
    }
    Some(bar(row()).a11y_hidden().child(line))
}

/// A print gathering its messages says how far it's got, with Cancel (nothing prints), in the
/// foot where a link's question is. Print All always; Print only while messages are missing.
fn print_bar<S: Host>(k: &Kit, mail: &Mail) -> Option<El> {
    let (ready, total, all) = mail.print_status()?;
    if !all && ready >= total {
        return None;
    }
    let i = theme::ink(k.dark);
    let said = if all { format!("Getting every message to print: {} of {}", thousands(ready), thousands(total)) } else { format!("Getting the messages to print: {} of {}", thousands(ready), thousands(total)) };
    let cancel = k.interactive(row().key("print-cancel").role("button").label("Cancel printing").h(22.0).px(6.0).center().radius(5.0).focusable(true).focus_ring(2.0, 1.0, i.accent).hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT).cursor(rune::Cursor::Pointer).child(text("Cancel").font(ty::META).color(i.text).a11y_hidden()).on_press_tx(|s: &mut S, tx: &mut Tx| s.send(Event::PrintCancel, tx)));
    Some(row().key("print-progress").pin(Some(12.0), None, None, Some(8.0 + theme::frame::safe()[2])).max_w(560.0).min_h(24.0).px(8.0).py(3.0).gap(6.0).center_y().radius(6.0).fill(i.raised).border(1.0, i.edge).role("status").label(said.clone()).busy(true).child(text(said).font(ty::META).color(i.text).shrink().truncate().a11y_hidden()).child(cancel))
}

/// The question before an attached web page opens, in the foot where a link's question is, with
/// the same controls: Open (this file from now on) and Cancel.
fn file_ask_bar<S: Host>(k: &Kit, mail: &Mail) -> Option<El> {
    let (_, _, name) = mail.file_ask()?;
    let i = theme::ink(k.dark);
    let low = pointer_low();
    let room = (pane() / 2.0 - 24.0).max(160.0);
    let bar = move |e: El| if low { e.pin(None, None, Some(12.0), Some(8.0 + theme::frame::safe()[2])).max_w(room) } else { e.pin(Some(12.0), None, None, Some(8.0 + theme::frame::safe()[2])).max_w(560.0) };
    let bar = move |e: El| bar(e).key("link-hint").min_h(24.0).px(8.0).py(3.0).gap(6.0).center_y().radius(6.0).fill(i.raised).border(1.0, i.edge);
    let said = format!("{name} opens as a web page in your browser, where it can look like any site, a sign-in page too.");
    let open = k.interactive(row().key("file-open").role("button").label(format!("Open {name}")).h(22.0).px(6.0).center().radius(5.0).focusable(true).focus_ring(2.0, 1.0, i.accent).hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT).cursor(rune::Cursor::Pointer).child(text("Open").font(ty::META).color(i.text).a11y_hidden()).on_press_tx(|s: &mut S, tx: &mut Tx| s.send(Event::FileAskOpen, tx)));
    let cancel = k.interactive(row().key("file-cancel").role("button").label("Don't open").h(22.0).px(6.0).center().radius(5.0).focusable(true).focus_ring(2.0, 1.0, i.accent).hover_motion(theme::motion::HOVER_IN, theme::motion::HOVER_OUT).cursor(rune::Cursor::Pointer).child(text("Cancel").font(ty::META).color(i.muted).a11y_hidden()).on_press_tx(|s: &mut S, tx: &mut Tx| s.send(Event::FileAskCancel, tx)));
    Some(bar(row()).role("alert").label(said.clone()).child(text(said).font(ty::META).color(i.text).shrink().truncate().a11y_hidden()).child(open).child(cancel))
}

/// A link's host as a person should read it to know whose it is: its registrable part
/// (`registrable`), a hosting service's site counted as its own ("someone.github.io"), an
/// address's domain, an IP address whole.
fn link_domain(host: &str) -> String {
    let h = host.rsplit_once('@').map_or(host, |(_, d)| d);
    if h.parse::<std::net::IpAddr>().is_ok() || h.starts_with('[') {
        return h.to_owned();
    }
    const HOSTED: &[&str] = &["github.io", "vercel.app", "pages.dev", "netlify.app", "workers.dev", "herokuapp.com", "blogspot.com", "appspot.com", "web.app", "firebaseapp.com"];
    let labels: Vec<&str> = h.split('.').collect();
    let n = labels.len();
    if n >= 3 && HOSTED.contains(&labels[n - 2..].join(".").as_str()) {
        return labels[n - 3..].join(".");
    }
    registrable(h)
}

/// Forward: an arrow leaving to the right, the reply glyph's mirror.
pub static FORWARD: Icon = Icon {
    name: "inbox-forward",
    view: 16.0,
    body: r#"<path d="M9.5 4L13.5 8L9.5 12" stroke="currentColor" stroke-width="1.25" fill="none" stroke-linecap="round" stroke-linejoin="round"/><path d="M13.5 8H6.5C4.3 8 2.5 9.8 2.5 12V12.5" stroke="currentColor" stroke-width="1.25" fill="none" stroke-linecap="round"/>"#,
};
/// Three dots: what a message folds.
pub static MORE: Icon = Icon {
    name: "inbox-more",
    view: 16.0,
    body: r#"<circle cx="3.5" cy="8" r="1.15" fill="currentColor"/><circle cx="8" cy="8" r="1.15" fill="currentColor"/><circle cx="12.5" cy="8" r="1.15" fill="currentColor"/>"#,
};
