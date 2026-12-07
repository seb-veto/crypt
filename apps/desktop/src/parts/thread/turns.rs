//! A conversation between people as turns (Settings › Inbox › Conversations › Turns, the
//! default; `Mail::turns` decides which conversations): each person's run of messages under a
//! small face, their name and the time, then what they wrote this time in full and as written
//! (paragraphs, blank lines, lists, indentation). Quoted history, the greeting, the sign-off and a
//! phone's "Sent from my iPhone" are left out; the message as it came is a press away (O, or
//! "…", Show original). The person's own turns sit on a light fill of their colour; photos sent
//! with the mail are a grid. A long conversation gathers what came before its last turns under
//! "So far" (Shift O shows everything). Campaigns, newsletters, notifications and single
//! messages never come here.

use super::*;
use inbox_api::ReaderPage;
use inbox_api::mail::FileInfo;

/// A face's size on the name's line, and the room between it and the name.
const FACE: f32 = 20.0;
const FACE_GAP: f32 = 8.0;
/// A turn's words fold under "Show more" only past this many characters, after about SHOWN of
/// them, at a paragraph's end.
const LONG_TURN: usize = 1800;
const SHOWN: usize = 1100;
/// A conversation of this many turns or more gathers its earlier ones under "So far", all but
/// the last KEEP and anything new.
const DIGEST_AT: usize = 8;
const KEEP: usize = 2;
/// A picture put inline in a person's message counts as a photo from this size (a logo in a
/// signature is smaller).
const INLINE_PHOTO: u64 = 20 * 1024;

/// How a turn sets its words: the reader's body type (so the person's text size), Superhuman's
/// spacing (16 between paragraphs; 16 inside a turn and 20 between turns, about 52 from one turn's
/// last line to the next one's name), at most 640 wide.
#[derive(Clone, Copy)]
struct Space {
    body: TextStyle,
    para: f32,
    name: TextStyle,
    time: TextStyle,
    head_gap: f32,
    pad: f32,
    between: f32,
}

fn space(look: ReaderLook) -> Space {
    Space { body: look.body, para: 16.0, name: weight(ty::UI, 620.0), time: ty::META, head_gap: 8.0, pad: 16.0, between: 20.0 }
}

/// A line a phone's or an app's mail program adds under the words ("Sent from my iPhone"): a
/// signature, not something the person wrote.
fn device_line(line: &str) -> bool {
    let l = line.trim().to_lowercase();
    l.len() < 64 && ["sent from my ", "get outlook for ", "enviado desde mi ", "envoyé de mon ", "von meinem ", "inviato da ", "sent from yahoo mail", "sent from mail for windows"].iter().any(|p| l.starts_with(p))
}

/// Leaves a phone's signature line ("Sent from my iPhone") out of what a message shows in full.
fn drop_device(blocks: &mut Vec<Block>) {
    while let Some(last) = blocks.last_mut() {
        if last.level != 0 || last.kind != Kind::Text {
            return;
        }
        let mut paras: Vec<String> = last.text.split("\n\n").map(str::to_owned).collect();
        let before = paras.len();
        while paras.last().is_some_and(|p| p.lines().all(|l| l.trim().is_empty() || device_line(l))) {
            paras.pop();
        }
        if paras.len() == before {
            return;
        }
        if paras.is_empty() {
            blocks.pop();
        } else {
            last.text = paras.join("\n\n");
            return;
        }
    }
}

/// A person as a turn names them: "You", else their name.
fn turn_name(mail: &Mail, account: &str, m: &ReaderMessage) -> String {
    if is_me(mail, m) { "You".to_owned() } else { sender_name(mail, account, m) }
}

/// Who wrote it, for telling runs apart: the person themselves, else the sender's address.
fn who(mail: &Mail, m: &ReaderMessage) -> String {
    if is_me(mail, m) {
        return "\u{0}me".to_owned();
    }
    m.header.from.address.clone().unwrap_or_else(|| m.header.from.name.clone()).to_lowercase()
}

/// Consecutive messages from one person, within six hours of the one before: one turn.
fn runs<'a>(mail: &Mail, msgs: &[&'a ReaderMessage]) -> Vec<Vec<&'a ReaderMessage>> {
    const GAP: i64 = 6 * 3_600_000;
    let mut out: Vec<Vec<&ReaderMessage>> = Vec::new();
    for m in msgs {
        match out.last_mut() {
            Some(run) if run.last().is_some_and(|l| who(mail, l) == who(mail, m) && m.header.date - l.header.date <= GAP) => run.push(m),
            _ => out.push(vec![m]),
        }
    }
    out
}

/// Photos a person sent with their mail (pictures a campaign shows in its HTML never come here):
/// the image files, and pictures a phone put inline in the message (20 KB or more, so a logo in a
/// signature isn't one), in the order they were attached. A file only named like a picture and
/// sent as bytes of no stated kind (a few mail programs, the demo's files with nothing behind
/// them) is listed by its name instead of holding an empty tile.
pub fn photos(m: &ReaderMessage) -> Vec<&FileInfo> {
    let named = |a: &FileInfo| matches!(a.name.rsplit('.').next().map(str::to_ascii_lowercase).as_deref(), Some("jpg" | "jpeg" | "png" | "heic" | "webp" | "gif"));
    let image = |a: &FileInfo| a.mime.starts_with("image/") || (named(a) && a.mime != "application/octet-stream");
    let mut out: Vec<&FileInfo> = m.header.attachments.iter().filter(|a| image(a) && (!a.inline || a.size >= INLINE_PHOTO)).collect();
    out.sort_by_cached_key(|a| files::part_order(&a.id));
    out
}

/// A photo's pixels, once it's here and decoded at a size for the column.
fn pixels(mail: &Mail, message: &str, a: &FileInfo) -> Option<(rune::Pixels, [f32; 2])> {
    match mail.files().picture(message, &a.id) {
        Some(files::State::Ready { path, detected, bytes, .. }) => mail.files().photo(path, detected.as_deref().unwrap_or(&a.mime), *bytes),
        _ => None,
    }
}

/// One photo cropped to fill `w` × `h` (or whole, `contain`), a quiet fill until it's decoded,
/// so nothing moves when it lands. Space, Return or a press shows it (Quick Look).
#[allow(clippy::too_many_arguments)]
fn tile<S: Host>(k: &Kit, mail: &Mail, message: &str, a: &FileInfo, nth: usize, of: usize, w: f32, h: f32, contain: bool, over: Option<String>) -> El {
    let i = theme::ink(k.dark);
    let name = file_name(&a.name, a.original_name.as_deref());
    let (m_id, p_id) = (message.to_owned(), a.id.clone());
    let (km, kp) = (message.to_owned(), a.id.clone());
    let key = format!("{message}/{}", a.id);
    let mut t = el()
        .key(format!("photo-{}", a.id))
        .size(w.floor(), h.floor())
        .radius(6.0)
        .clip_rounded(6.0)
        .center()
        .role("button")
        .label(format!("Photo {nth} of {of}, {name}"))
        .help(format!("{name}: Space or a click shows it"))
        .focusable(true)
        .focus_ring(2.0, 1.0, i.accent)
        .cursor(rune::Cursor::Pointer)
        .on_layout_tx(move |_s: &mut S, r: [f32; 4], tx: &mut Tx| {
            note_file_rect(&key, r);
            tx.live_only();
        })
        .on_press_tx(move |s: &mut S, tx: &mut Tx| s.send(Event::QuickLook(m_id.clone(), p_id.clone()), tx))
        .on_key(move |s: &mut S, ev: &rune::KeyEvent, tx: &mut Tx| {
            let plain = !(ev.mods.cmd || ev.mods.ctrl || ev.mods.alt || ev.mods.shift);
            if plain && (matches!(ev.key, rune::Key::Enter) || matches!(&ev.key, rune::Key::Text(t) if t == " ")) {
                s.send(Event::QuickLook(km.clone(), kp.clone()), tx);
                return true;
            }
            false
        });
    match pixels(mail, message, a) {
        Some((px, [pw, ph])) => {
            let s = if contain { (w / pw).min(h / ph) } else { (w / pw).max(h / ph) };
            t = t.child(el().size((pw * s).round(), (ph * s).round()).pixels(&px).a11y_hidden());
        }
        None => t = t.fill(i.tray),
    }
    if let Some(more) = over {
        t = t.child(el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0)).fill(rune::Color { r: 0.0, g: 0.0, b: 0.0, a: 0.55 }).center().child(text(more).font(weight(ty::TITLE, 600.0)).color(rune::Color { r: 1.0, g: 1.0, b: 1.0, a: 1.0 })).a11y_hidden());
    }
    k.interactive(t)
}

/// Photos as a grid `width` wide: one at its own shape; two side by side; three as one large and
/// two beside it; four as two by two; more as two by two with "+N" on the last.
fn grid<S: Host>(k: &Kit, mail: &Mail, message: &str, list: &[&FileInfo], width: f32) -> El {
    const GAP: f32 = 4.0;
    let n = list.len();
    let half = ((width - GAP) / 2.0).floor();
    let t = |a: &FileInfo, nth: usize, w: f32, h: f32, over: Option<String>| tile::<S>(k, mail, message, a, nth, n, w, h, false, over);
    let body = match n {
        0 => col(),
        1 => {
            let shape = pixels(mail, message, list[0]).map(|(_, [w, h])| h / w).unwrap_or(0.75);
            col().child(t(list[0], 1, width, (width * shape).clamp(160.0, 460.0), None))
        }
        2 => row().gap(GAP).child(t(list[0], 1, half, half, None)).child(t(list[1], 2, half, half, None)),
        3 => {
            let big = ((width - GAP) * 2.0 / 3.0).floor();
            let small = width - GAP - big;
            let h = (big * 0.75).floor();
            row().gap(GAP).child(t(list[0], 1, big, h, None)).child(col().gap(GAP).child(t(list[1], 2, small, ((h - GAP) / 2.0).floor(), None)).child(t(list[2], 3, small, ((h - GAP) / 2.0).floor(), None)))
        }
        _ => {
            let h = (half * 0.75).floor();
            let more = n.saturating_sub(4);
            col()
                .gap(GAP)
                .child(row().gap(GAP).child(t(list[0], 1, half, h, None)).child(t(list[1], 2, half, h, None)))
                .child(row().gap(GAP).child(t(list[2], 3, half, h, None)).child(t(list[3], 4, half, h, (more > 0).then(|| format!("+{more}")))))
        }
    };
    body.key(format!("photos-{message}")).role("group").label(if n == 1 { "1 photo".to_owned() } else { format!("{n} photos") })
}

/// Where a message's top is, for N and P (as `message` keeps it).
fn tracked<S: Host>(e: El, id: &str) -> El {
    let id = id.to_owned();
    e.on_layout_tx(move |_s: &mut S, r: [f32; 4], tx: &mut Tx| {
        TOPS.with_borrow_mut(|m| {
            if m.len() > 512 && !m.contains_key(&id) {
                m.clear();
            }
            m.insert(id.clone(), r[1])
        });
        tx.live_only();
    })
}

/// A person's hue: the same every time for their address.
fn hue_of(key: &str) -> f32 {
    let h = key.bytes().fold(0x811c_9dc5u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
    (h % 360) as f32
}

/// A person's face: their picture (mail/faces.rs: Contacts, a brand's logo, BIMI, Gravatar when
/// it's on), else their initials on their own colour (theme::face).
fn face(k: &Kit, mail: &Mail, account: &str, address: &str, initials: &str, hue: f32) -> El {
    use crate::mail::faces::Face;
    let round = |e: El| e.size(FACE, FACE).radius(FACE / 2.0).clip_rounded(FACE / 2.0).center().a11y_hidden();
    match crate::mail::faces::face(mail, account, address) {
        Face::Picture(px, [w, h]) => {
            let s = (FACE / w).max(FACE / h);
            round(el()).child(el().size((w * s).round(), (h * s).round()).pixels(&px))
        }
        Face::Brand(p) => round(el()).child(crate::parts::mark::provider_mark(k, p, FACE)),
        Face::Initials => {
            let (bg, fg) = theme::face(k.dark, hue);
            round(row()).fill(bg).child(text(initials.to_owned()).font(TextStyle::new(8.5, 650.0).lh(10.0)).color(fg))
        }
    }
}

/// "10:13 AM" today, "Mon 2:04 PM" before.
fn when(mail: &Mail, ms: i64) -> String {
    let (day, time) = (mail.clock().list_date(ms), mail.clock().time(ms));
    if day == time { time } else { format!("{day} {time}") }
}

fn greet_word(line: &str) -> bool {
    let lower = line.trim().to_lowercase();
    ["hi", "hello", "hey", "dear", "hiya", "hola", "morning", "good morning"].iter().any(|g| lower == *g || lower.starts_with(&format!("{g} ")) || lower.starts_with(&format!("{g},")))
}

fn closing_word(line: &str) -> bool {
    let lower = line.trim().trim_end_matches([',', '!', '.']).to_lowercase();
    ["thanks", "thank you", "many thanks", "thanks so much", "thanks again", "thank you so much", "with thanks", "best", "best wishes", "cheers", "regards", "kind regards", "love", "talk soon", "all the best", "warmly", "speak soon", "x"].contains(&lower.as_str())
}

/// The greeting ("Hi Mira," on its line, or "Hi Mira, " before the first sentence) left out of
/// the first paragraph.
fn trim_greeting(blocks: &mut Vec<Block>) {
    let Some(b) = blocks.iter_mut().find(|b| b.level == 0 && b.kind == Kind::Text) else { return };
    let mut paras: Vec<String> = b.text.split("\n\n").map(str::to_owned).collect();
    let Some(first) = paras.first_mut() else { return };
    let mut lines: Vec<String> = first.lines().map(str::to_owned).collect();
    let Some(line) = lines.first().cloned() else { return };
    if !greet_word(&line) {
        return;
    }
    if line.trim_end().ends_with(',') && line.split_whitespace().count() <= 4 {
        lines.remove(0);
    } else if let Some(comma) = line.find(',').filter(|c| *c <= 28) {
        let rest = line[comma + 1..].trim_start();
        let mut c = rest.chars();
        lines[0] = match c.next() {
            Some(f) if f.is_lowercase() => f.to_uppercase().chain(c).collect(),
            _ => rest.to_owned(),
        };
    }
    *first = lines.join("\n");
    paras.retain(|p| !p.trim().is_empty());
    b.text = paras.join("\n\n");
    if b.text.trim().is_empty() {
        blocks.retain(|b| !(b.level == 0 && b.kind == Kind::Text && b.text.trim().is_empty()));
    }
}

/// The sign-off ("Thanks,\nMira", "Best,\nJordan\nEllis Studio") left out of the last paragraph.
fn trim_sign_off(blocks: &mut Vec<Block>) {
    let Some(b) = blocks.iter_mut().rev().find(|b| b.level == 0 && b.kind == Kind::Text) else { return };
    let mut paras: Vec<String> = b.text.split("\n\n").map(str::to_owned).collect();
    let several = paras.len() > 1;
    let Some(last) = paras.last_mut() else { return };
    let lines: Vec<String> = last.lines().map(str::to_owned).collect();
    if let Some(at) = lines.iter().rposition(|l| closing_word(l))
        && lines[at + 1..].iter().all(|l| l.split_whitespace().count() <= 4)
        && (at > 0 || several)
    {
        *last = lines[..at].join("\n");
    }
    paras.retain(|p| !p.trim().is_empty());
    b.text = paras.join("\n\n");
    blocks.retain(|b| !(b.level == 0 && b.kind == Kind::Text && b.text.trim().is_empty()));
}

/// What a message says in its turn: its own words as written (paragraphs, blank lines, lists,
/// indentation), without quoted history, the greeting, the sign-off or a phone's line; and
/// whether anything was left out (its original then says more). Its start from the list while
/// its text is on its way.
fn turn_blocks(mail: &Mail, m: &ReaderMessage) -> (Vec<Block>, Vec<(String, String)>, bool) {
    let (mut blocks, refs, folded) = match m.content {
        ContentState::Loaded => {
            let s = read_text(mail, m);
            (s.shown, s.refs, s.fold.is_some())
        }
        _ => (Vec::new(), Vec::new(), false),
    };
    if blocks.is_empty() {
        let start = own_preview(&m.header.preview).trim().to_owned();
        if !start.is_empty() {
            blocks.push(Block { level: 0, kind: Kind::Text, text: start });
        }
    }
    let before = blocks.clone();
    drop_device(&mut blocks);
    trim_greeting(&mut blocks);
    trim_sign_off(&mut blocks);
    let trimmed = folded || blocks != before;
    (blocks, refs, trimmed)
}

fn chars_of(blocks: &[Block]) -> usize {
    blocks.iter().map(|b| b.text.chars().count()).sum()
}

/// The first of a long turn's words, up to about `SHOWN` characters at a paragraph's end.
fn first_of(blocks: &[Block]) -> Vec<Block> {
    let mut out = Vec::new();
    let mut n = 0;
    for b in blocks {
        if n >= SHOWN {
            break;
        }
        if b.level == 0 && b.kind == Kind::Text {
            let mut kept = Vec::new();
            for p in b.text.split("\n\n") {
                if n >= SHOWN && !kept.is_empty() {
                    break;
                }
                n += p.chars().count();
                kept.push(p);
            }
            out.push(Block { text: kept.join("\n\n"), ..b.clone() });
        } else {
            n += b.text.chars().count();
            out.push(b.clone());
        }
    }
    out
}

/// A turn's words: each paragraph as written, `sp.para` between them; Google Drive/Docs links as
/// quiet file rows; inline images where matched; lists, code and anything else as the reader sets it.
fn turn_words<S: Host>(k: &Kit, blocks: &[Block], refs: &[(String, String)], sp: Space, measure: f32, inline: &InlineCtx<'_>) -> El {
    let i = theme::ink(k.dark);
    let mut c = col().w_full().gap(sp.para).selection_group(true).selection_copy(|sel: &rune::TextSelection| Some(sel.text().replace(['\u{2060}', '\u{200b}'], "")));
    let mut idx = 0;
    while idx < blocks.len() {
        let b = &blocks[idx];
        if b.level == 0 && b.kind == Kind::Text {
            let mut els = Vec::new();
            for p in b.text.split("\n\n").filter(|p| !p.trim().is_empty()) {
                els.extend(text_paragraph_els::<S>(k, p, refs, sp.body, i.body, measure, Some(inline)));
            }
            if !els.is_empty() {
                c = c.child(col().w_full().gap(sp.para).children(els));
            }
        } else if b.level == 0 && b.kind == Kind::DriveFile {
            let mut rows = col().w_full().gap(6.0);
            while idx < blocks.len() && blocks[idx].level == 0 && blocks[idx].kind == Kind::DriveFile {
                rows = rows.child(drive_file_row::<S>(k, &blocks[idx].text, idx));
                idx += 1;
            }
            c = c.child(rows);
            continue;
        } else {
            c = c.child(prose::<S>(k, std::slice::from_ref(b), refs, sp.body, reading::QUOTE, 0, measure, Some(inline)));
        }
        idx += 1;
    }
    c
}

/// The "…" under a turn's words when something was left out: the message as it came (O). It
/// shows while the pointer is over the turn (or the keys are on it), so a page of turns isn't a
/// column of dots.
fn show_original<S: Host>(k: &Kit, id: &str, open: bool) -> El {
    let i = theme::ink(k.dark);
    let said = if open { "Show as a turn" } else { "Show original" };
    let target = id.to_owned();
    let glyph = row().h(20.0).w(32.0).center().radius(6.0).child(icon(&MORE, 14.0).color(i.muted).a11y_hidden());
    row().child(k.interactive(
        row()
            .key("show-original")
            .role("button")
            .label(said)
            .help(format!("{said} (O)"))
            .h(28.0)
            .w(40.0)
            .ml(-13.0)
            .my(-4.0)
            .center()
            .radius(8.0)
            .focusable(true)
            .focus_ring(2.0, 1.0, i.accent)
            .cursor(rune::Cursor::Pointer)
            .group_opacity(0.0, 1.0)
            .child(glyph)
            .on_press_tx(move |s: &mut S, tx: &mut Tx| {
                tx.instant();
                s.send(Event::TurnOriginal(target.clone()), tx);
            }),
    ))
}

/// What a turn is drawn from: the conversation, the layout and the people.
struct Ctx<'a> {
    key: &'a Key,
    account: &'a str,
    sp: Space,
    text_w: f32,
    shift: f32,
    newest: String,
    owner: String,
}

/// A person (or the person) for a turn: their name as shown, in full, their address and hue.
fn person_of(mail: &Mail, c: &Ctx, m: &ReaderMessage) -> (String, String, String, f32) {
    let me = is_me(mail, m);
    let name = turn_name(mail, c.account, m);
    let full = if me { c.owner.clone() } else { sender_name(mail, c.account, m) };
    let address = m.header.from.address.clone().unwrap_or_default();
    let hue = hue_of(&if me { m.header.from.address.clone().unwrap_or_else(|| c.owner.clone()).to_lowercase() } else { who(mail, m) });
    (name, full, address, hue)
}

/// One turn: a run of messages from one person (or the part of it on one side of a message
/// shown as it came): the face, name and time (a press shows the first as it came), the
/// newest's own actions at the line's end, then each message's own words, its photos and files.
fn turn<S: Host>(k: &Kit, mail: &Mail, c: &Ctx, run: &[&ReaderMessage]) -> El {
    let i = theme::ink(k.dark);
    let sp = c.sp;
    let first = run[0];
    let me = is_me(mail, first);
    let (name, full, address, hue) = person_of(mail, c, first);
    let fid = first.header.id.clone();
    // Read as "name, time", then the words: a heading-like button that shows the original.
    let who_line = k.interactive(
        row()
            .key(format!("head-{fid}"))
            .min_h(FACE)
            .gap(FACE_GAP)
            .center_y()
            .role("button")
            .label(format!("{name}, {}", mail.clock().full_date(first.header.date)))
            .help("Show original (O)".to_owned())
            .focusable(true)
            .focus_ring(2.0, 1.0, i.accent)
            .cursor(rune::Cursor::Pointer)
            .child(face(k, mail, c.account, &address, &inbox_core::format::initials(&full), hue))
            .child(text(name.clone()).font(sp.name).color(i.text).a11y_hidden())
            .child(text(when(mail, first.header.date)).font(sp.time).color(i.faint).a11y_hidden())
            .on_press_tx(move |s: &mut S, tx: &mut Tx| {
                tx.instant();
                s.send(Event::TurnOriginal(fid.clone()), tx);
            }),
    );
    let last = run.last().copied().unwrap_or(first);
    let head = row().w_full().min_h(FACE).center_y().child(who_line).child(el().grow(1.0)).children((last.header.id == c.newest).then(|| message_actions::<S>(k, mail, c.key, last, false, false)));
    let mut body = col().w(c.text_w).gap(sp.head_gap).child(head);
    for (x, m) in run.iter().enumerate() {
        let id = m.header.id.clone();
        let (blocks, refs, trimmed) = turn_blocks(mail, m);
        let long = !mail.turn_more(&id) && !mail.turns_whole() && chars_of(&blocks) > LONG_TURN;
        let shown = if long { first_of(&blocks) } else { blocks };
        let mut w = col().key(format!("m-{id}")).w_full().gap(sp.para);
        if x > 0 {
            // A second message in the run: its own time, a little air above it.
            w = w.pt(sp.para / 2.0).child(text(when(mail, m.header.date)).font(sp.time).color(i.faint).role("note").label(mail.clock().full_date(m.header.date)));
        }
        let inline_ctx = InlineCtx::new(mail, m);
        if !shown.is_empty() {
            w = w.child(turn_words::<S>(k, &shown, &refs, sp, c.text_w, &inline_ctx));
        }
        if long {
            let target = id.clone();
            w = w.child(k.interactive(
                text("Show more")
                    .key("show-more")
                    .font(ty::UI_MEDIUM)
                    .color(i.accent)
                    .role("button")
                    .label(format!("Show the rest of {name}'s message"))
                    .focusable(true)
                    .focus_ring(2.0, 1.0, i.accent)
                    .cursor(rune::Cursor::Pointer)
                    .on_press_tx(move |s: &mut S, tx: &mut Tx| {
                        tx.instant();
                        s.send(Event::TurnMore(target.clone()), tx);
                    }),
            ));
        } else if trimmed {
            w = w.child(show_original::<S>(k, &id, false));
        }
        let pics: Vec<&FileInfo> = photos(m).into_iter().filter(|a| !inline_ctx.used_file(&a.id)).collect();
        if !pics.is_empty() {
            w = w.child(grid::<S>(k, mail, &id, &pics, c.text_w).mt(4.0));
        }
        let others: Vec<&FileInfo> = m.header.attachments.iter().filter(|a| !a.inline && !pics.iter().any(|p| p.id == a.id) && !(mail.invitation(m).is_some() && is_calendar(&a.mime, &a.name))).collect();
        if !others.is_empty() {
            let names = others.iter().map(|a| file_name(&a.name, a.original_name.as_deref())).collect::<Vec<_>>().join(", ");
            w = w.child(row().gap(6.0).center_y().child(icon(&icons::PAPERCLIP, 12.0).color(i.faint).a11y_hidden()).child(text(names).font(ty::META).color(i.muted).truncate()));
        }
        body = body.child(tracked::<S>(w, &id));
    }
    let mut t = col()
        .key(format!("turn-{}", first.header.id))
        .w(c.text_w + 2.0 * sp.pad)
        .ml(c.shift)
        .px(sp.pad)
        .py(sp.pad)
        .radius(12.0)
        .hover_group()
        // What the pointer brings out ("…", the message as it came) fades in: a conversation
        // opened with a click is under the pointer while the page itself fades in.
        .hover_motion(rune::Anim::new(rune::Curve::tween(0.12, rune::Easing::EASE_OUT)), theme::motion::HOVER_OUT)
        .role("group")
        .label(format!("{full}, {}", if run.len() == 1 { "1 message".to_owned() } else { format!("{} messages", run.len()) }))
        .child(body);
    if me {
        t = t.fill(theme::turn_tint(k.dark, hue));
    }
    t
}

/// "So far": a long conversation's earlier turns, a row each: face, name and time, and two lines
/// of what they said. A press (or Shift O) shows them all.
fn digest<S: Host>(k: &Kit, mail: &Mail, c: &Ctx, runs: &[Vec<&ReaderMessage>]) -> El {
    let i = theme::ink(k.dark);
    let first = runs[0][0].header.id.clone();
    let count: usize = runs.iter().map(Vec::len).sum();
    let mut out = col()
        .key("so-far")
        .w(c.text_w)
        .ml(INSET)
        .gap(2.0)
        .role("group")
        .label(format!("So far, {count} earlier messages"))
        .child(text("So far").font(ty::META).color(i.faint).pb(6.0).a11y_hidden());
    for run in runs {
        let m0 = run[0];
        let (name, full, address, hue) = person_of(mail, c, m0);
        let said = run.iter().map(|m| {
            let (b, _, _) = turn_blocks(mail, m);
            b.iter()
                .map(|x| match x.kind {
                    Kind::DriveFile => x.text.split('\u{0}').next().unwrap_or("").to_owned(),
                    _ => quote::linkify(&quote::strip_image_placeholders(&x.text), &[]).text.split_whitespace().collect::<Vec<_>>().join(" "),
                })
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        }).collect::<Vec<_>>().join(" ");
        let target = first.clone();
        let r = k.interactive(
            row()
                .key(format!("so-far-{}", m0.header.id))
                .w_full()
                .py(7.0)
                .gap(FACE_GAP)
                .items_start()
                .role("button")
                .label(format!("{name}, {}: {said}", mail.clock().full_date(m0.header.date)))
                .help("Show all".to_owned())
                .focusable(true)
                .focus_ring(2.0, 1.0, i.accent)
                .cursor(rune::Cursor::Pointer)
                .child(face(k, mail, c.account, &address, &inbox_core::format::initials(&full), hue))
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0)
                        .gap(2.0)
                        .child(row().min_h(FACE).gap(FACE_GAP).center_y().child(text(name).font(c.sp.name).color(i.text).a11y_hidden()).child(text(when(mail, m0.header.date)).font(c.sp.time).color(i.faint).a11y_hidden()))
                        .child(text(said).font(reading::FOLDED).color(i.muted).wrap().max_lines(2).w_full().a11y_hidden()),
                )
                .on_press_tx(move |s: &mut S, tx: &mut Tx| {
                    tx.instant();
                    s.send(Event::ShowRun(target.clone()), tx);
                }),
        );
        // Every message in the row is where N and P land for it.
        let ids: Vec<String> = run.iter().map(|m| m.header.id.clone()).collect();
        let r = r.on_layout_tx(move |_s: &mut S, rect: [f32; 4], tx: &mut Tx| {
            TOPS.with_borrow_mut(|tops| {
                if tops.len() > 512 {
                    tops.clear();
                }
                for id in &ids {
                    tops.insert(id.clone(), rect[1]);
                }
            });
            tx.live_only();
        });
        out = out.child(r);
    }
    out
}

/// A message shown as it came (O, "Show original", or one with no words of its own but its
/// formatting), as the reader draws a message.
fn original<S: Host>(k: &Kit, mail: &Mail, html: &Html, key: &Key, m: &ReaderMessage, look: ReaderLook) -> El {
    let id = &m.header.id;
    let drawn = shield::failed(id).is_none().then(|| shield::run(id, "draw", || message::<S>(k, mail, html, key, m, look))).flatten();
    let shown = drawn.unwrap_or_else(|| unshowable::<S>(k, mail, m, look));
    let wide = html.view(id).filter(|_| shows_html(mail, m)).map(|v| message_widths(look, None)(v.design_width_pt()));
    let reach = bleed(look, wide.map_or(0.0, |w| ((w - look.measure) / 2.0).max(0.0)));
    full_card(k, id, look, reach, None, shown, false)
}

/// A message with nothing of its own to show as words but its formatting (HTML only).
/// The element a reveal of message `id` brings to the reader's focus line (`super::FOCUS_AT`): the
/// turn it starts, so its name line shows with the end of the turn before it above, or the
/// message itself where it's further into a turn (its own time line heads it) or shown as it came.
/// Turns are split as `messages` splits them: by run, and around a message shown as it came.
pub(crate) fn reveal_key(mail: &Mail, page: &ReaderPage, id: &str) -> String {
    let people: Vec<&ReaderMessage> = page.messages.iter().filter(|m| !is_draft(mail, m)).collect();
    for run in runs(mail, &people) {
        let mut starts = true;
        for m in run {
            let mine = m.header.id == id;
            if mail.turn_original(&m.header.id) != formatted_only(m) {
                if mine {
                    break;
                }
                starts = true;
                continue;
            }
            if mine {
                return if starts { format!("turn-{id}") } else { format!("m-{id}") };
            }
            starts = false;
        }
    }
    format!("m-{id}")
}
fn formatted_only(m: &ReaderMessage) -> bool {
    m.content == ContentState::Loaded && m.header.text.as_deref().is_none_or(|t| t.trim().is_empty()) && has_html(m)
}

/// The conversation's messages as turns, under its title: "So far" in a long one, each run's
/// turn, a message the person asked to see as it came in its place, and the person's draft as
/// the reader draws it.
pub(super) fn messages<S: Host>(k: &Kit, mail: &Mail, html: &Html, key: &Key, page: &ReaderPage, look: ReaderLook) -> El {
    let i = theme::ink(k.dark);
    let sp = space(look);
    let (_, col_w) = column_edges(look, pane());
    let composing = matches!(mail.reply(), Reply::Open { thread } if thread == key);
    let people: Vec<&ReaderMessage> = page.messages.iter().filter(|m| !is_draft(mail, m)).collect();
    let c = Ctx {
        key,
        account: key.account.as_str(),
        sp,
        text_w: (col_w - 2.0 * INSET).min(640.0),
        shift: INSET - sp.pad,
        newest: people.last().map(|m| m.header.id.clone()).unwrap_or_default(),
        owner: mail.directory().account(&key.account).map(|a| a.info.owner.clone()).unwrap_or_default(),
    };
    let first_new = mail.first_new().and_then(|x| page.messages.get(x)).map(|m| m.header.id.clone());
    let all = runs(mail, &people);
    // A long conversation: the runs before the last KEEP and before what's new, unless one of
    // them shows a message as it came, gather under "So far".
    let gathered = if all.len() >= DIGEST_AT && !mail.turns_whole() && !mail.run_shown(&all[0][0].header.id) {
        let new_at = first_new.as_ref().and_then(|id| all.iter().position(|r| r.iter().any(|m| &m.header.id == id))).unwrap_or(all.len());
        let n = new_at.min(all.len() - KEEP);
        let n = all[..n].iter().position(|r| r.iter().any(|m| mail.turn_original(&m.header.id))).unwrap_or(n);
        if n >= 2 { n } else { 0 }
    } else {
        0
    };
    let mut doc = col().key("conversation-messages").w_full().gap(sp.between);
    if gathered > 0 {
        doc = doc.child(digest::<S>(k, mail, &c, &all[..gathered]));
    }
    for run in &all[gathered..] {
        if run.iter().any(|m| first_new.as_deref() == Some(m.header.id.as_str())) {
            doc = doc.child(row().key("new-marker").w_full().pl(INSET).mb(-sp.between + 6.0).a11y_hidden().child(text("New").font(ty::META).color(i.faint)));
        }
        // A message shown as it came splits its run around it.
        let mut part: Vec<&ReaderMessage> = Vec::new();
        for m in run {
            if mail.turn_original(&m.header.id) != formatted_only(m) {
                if !part.is_empty() {
                    doc = doc.child(turn::<S>(k, mail, &c, &std::mem::take(&mut part)));
                }
                doc = doc.child(original::<S>(k, mail, html, key, m, look));
            } else {
                part.push(m);
            }
        }
        if !part.is_empty() {
            doc = doc.child(turn::<S>(k, mail, &c, &part));
        }
    }
    // The person's draft here (not while the composer has it), as the reader draws one.
    for (idx, m) in page.messages.iter().enumerate().filter(|(_, m)| is_draft(mail, m) && !composing && !super::set_aside(mail, m)) {
        let parent = page.messages[..idx].iter().rev().find(|x| !is_draft(mail, x)).map(|x| x.header.id.clone());
        let id = m.header.id.clone();
        let drawn = shield::failed(&id).is_none().then(|| shield::run(&id, "draw", || draft_message::<S>(k, mail, m, look, parent).mx(0.0).px(0.0))).flatten();
        doc = doc.child(full_card(k, &id, look, bleed(look, 0.0), None, drawn.unwrap_or_else(|| unshowable::<S>(k, mail, m, look)), true));
    }
    doc.pt(8.0).pb(8.0)
}
