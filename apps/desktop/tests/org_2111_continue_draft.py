"""Replay: python3 apps/desktop/tests/org_2111_continue_draft.py target/debug/inbox.

Set ORG_2111_EVIDENCE to an existing directory to retain the newly made evidence
folder (screenshots, Rune trees, scripts, and the fictional profile).
"""

import contextlib
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time


ACCOUNT = "org-2111"
THREAD = "observatory"
OWNER = "me@observatory.example"
BODY = "Saved reply: reserve the blue telescope.\nThe second line is part of the draft."
TO = "telescope@observatory.example"
CC = "roster@observatory.example"
BCC = "log@observatory.example"
SUBJECT = "Re: Blue telescope reservation"
REFERENCE = "<original@observatory.example>"


def seed(db):
    """Seed two offline identities and one cached provider draft; no logins."""
    now = int(time.time() * 1000)
    with contextlib.closing(sqlite3.connect(db)) as conn, conn:
        assert conn.execute("SELECT fixture FROM profile").fetchone() == (1,)
        assert conn.execute("SELECT count(*) FROM accounts").fetchone() == (0,)
        for account, owner in ((ACCOUNT, OWNER), ("other", "other@observatory.example")):
            conn.execute(
                "INSERT INTO accounts(id,name,kind,identity_name,endpoint,hue,filing,archivable)"
                " VALUES(?,?,'imap','Me',?,0.4,'folders',0)",
                (account, account, owner),
            )
            conn.execute(
                "INSERT INTO imap_accounts(a,host,port,tls,username,credential,fixture_file,server_caps)"
                " VALUES(?,'imap.observatory.example',993,'implicit',?,?,1,'')",
                (account, owner, f"{account}-fictional"),
            )
            conn.execute("INSERT INTO collections(a,id,name,role) VALUES(?,?,?,'inbox')",
                         (account, f"{account}-inbox", "Inbox"))
        conn.execute(
            "INSERT INTO smtp_settings(a,host,port,starttls,username,sent,append_copy)"
            " VALUES(?,'smtp.observatory.example',465,0,?,'',0)",
            (ACCOUNT, OWNER),
        )
        conn.execute("INSERT INTO collections(a,id,name,role) VALUES(?,'drafts','Drafts','drafts')",
                     (ACCOUNT,))
        conn.execute("INSERT INTO conversations(a,id,title,last_ms,category,team) VALUES(?,?,?,?,?,0)",
                     (ACCOUNT, THREAD, "Observatory booking", now, "people"))
        for entry, from_, body, to, role, date in (
            ("original", "sender@observatory.example", "Which telescope should I reserve?", OWNER, f"{ACCOUNT}-inbox", now),
            ("draft-blue", OWNER, BODY, TO, "drafts", now + 1000),
        ):
            conn.execute(
                "INSERT INTO entries(a,id,conversation,author,endpoint,date_ms,preview,unread,starred)"
                " VALUES(?,?,?,?,?,?,?,0,0)", (ACCOUNT, entry, THREAD, from_, from_, date, body),
            )
            conn.execute("INSERT INTO memberships(a,entry,box) VALUES(?,?,?)", (ACCOUNT, entry, role))
            conn.execute(
                "INSERT INTO parts(a,entry,id,mime,size,downloadable,original,readable)"
                " VALUES(?,?,'1','text/plain',?,0,?,?)", (ACCOUNT, entry, len(body), body.encode(), body),
            )
            conn.execute("INSERT INTO recipients(a,entry,role,ordinal,name,endpoint) VALUES(?,?,'to',0,'',?)",
                         (ACCOUNT, entry, to))
        conn.execute("INSERT INTO recipients(a,entry,role,ordinal,name,endpoint) VALUES(?,'draft-blue','cc',0,'',?)",
                     (ACCOUNT, CC))
        for entry, mid, refs, subject, bcc in (
            ("original", REFERENCE, [], "Observatory booking", []),
            ("draft-blue", "<blue@observatory.example>", [REFERENCE], SUBJECT, [BCC]),
        ):
            conn.execute(
                "INSERT INTO compose_headers(a,entry,mid,refs,reply_to,subject,bcc) VALUES(?,?,?,?,'[]',?,?)",
                (ACCOUNT, entry, mid, json.dumps(refs), subject, json.dumps(bcc)),
            )


def replay(inbox, root):
    print(f"ORG-2111 evidence: {root}", flush=True)
    profile = root / "profile"
    db = profile / "inbox.sqlite"
    home = root / "home"
    home.mkdir()

    def frame(name, events, at, profile=profile):
        prefs = root / name / "ly.anoma.inbox"
        prefs.mkdir(parents=True)
        (prefs / "prefs.json").write_text(json.dumps({
            "settings": {"signatures": {OWNER: {"text": "Observatory desk"}},
                         "spellcheck": False, "auto_images": False},
            "frame": {"welcomed": True, "coached": True},
            "session": {"mailbox": "@inboxes", "reading": False, "scroll": 0.0},
        }))
        # Do not inherit profile, account, proxy, fixture or debug flags from the parent.
        env = {"PATH": os.defpath, "HOME": str(home), "TMPDIR": str(root),
               "RUNE_DIRS_ROOT": str(root / name / "dirs"),
               "RUNE_PREFS_DIR": str(prefs.parent), "INBOX_PROFILE": str(profile),
               "INBOX_DEMO": "0", "INBOX_TEST_OFFLINE": "1",
               "INBOX_FIXTURE_NETWORK": "offline", "INBOX_HTML_OFF": "1"}
        script = prefs.parent / "script.json"
        script.write_text(json.dumps({"events": events}))
        tree = prefs.parent / "tree.json"
        sandbox = ["/usr/bin/sandbox-exec", "-p", "(version 1) (allow default) (deny network*)"] if sys.platform == "darwin" else []
        with (prefs.parent / "run.log").open("wb") as log:
            subprocess.run(sandbox + [inbox, "--script", str(script), "--tree", str(tree),
                            "--snap", str(prefs.parent / "frame.png"), "--at", str(at),
                            "--theme", "light", "--size", "1440x1000", "--scale", "1"],
                           env=env, stdout=log, stderr=subprocess.STDOUT, check=True, timeout=35)
        return json.loads(tree.read_text())

    def tap(t, element):
        return {"t": t, "type": "tap", "key": element}

    def key(t, name, **options):
        return {"t": t, "type": "key", "name": name, **options}

    def body_editor(tree):
        return next((e for e in tree["elements"] if e.get("key") == "compose-body"), None)

    frame("initialize", [], 0.1)
    seed(db)
    open_thread = [tap(0.35, f"{ACCOUNT}:{THREAD}")]
    press = tap(1.4, "m-draft-blue/continue")
    card = frame("card", open_thread, 1.3)
    assert any(e.get("label", "").startswith("Continue writing your draft: Saved reply:")
               for e in card["elements"]), "the fictional provider draft card is not visible"
    opened = frame("opened", open_thread + [press], 2.3)
    editor = body_editor(opened)
    assert editor is not None, "pressing Continue writing did not open the composer"
    assert editor.get("text") == BODY, f"draft body missing from editor: {editor.get('text')!r}"
    elements = json.dumps(opened["elements"])
    for address in (TO, CC, BCC):
        assert address in elements, f"missing saved recipient: {address}"

    def saved():
        with contextlib.closing(sqlite3.connect(db)) as conn:
            assert not conn.execute("SELECT 1 FROM discarded_draft").fetchone(), "ordinary close discarded a draft"
            row = conn.execute(
                "SELECT d.id,d.data FROM compose_draft d JOIN draft_continues c ON c.id=d.id"
                " WHERE c.a=? AND c.entry='draft-blue'", (ACCOUNT,),
            ).fetchone()
            assert row, "the exact provider entry has no saved continuation"
            return row[0], json.loads(row[1])

    draft_id, draft = saved()
    assert draft["fields"] == {"body": BODY, "to": [TO], "cc": [CC], "bcc": [BCC], "subject": SUBJECT}
    assert draft["thread"] == THREAD and draft["refs"] == [REFERENCE] and draft["parent_id"] == REFERENCE
    # Loaded last, this would win a conversation-first lookup; it must remain untouched.
    decoy = dict(draft, id="different-draft", fields=dict(draft["fields"], body="Reserve the red telescope."))
    with contextlib.closing(sqlite3.connect(db)) as conn, conn:
        conn.execute("INSERT INTO compose_draft(id,a,revision,data) VALUES(?,?,?,?)",
                     (decoy["id"], ACCOUNT, decoy["revision"], json.dumps(decoy)))

    closed = frame("closed", open_thread + [press, key(2.2, "Escape")], 2.8)
    assert body_editor(closed) is None, "ordinary close left the editor open"
    assert "Draft discarded" not in json.dumps(closed)
    assert saved() == (draft_id, draft), "ordinary close changed the saved draft"
    reopened = frame("reopened", open_thread + [tap(1.4, "m-draft-blue/header")], 2.3)
    assert (body_editor(reopened) or {}).get("text") == BODY, "card header did not open the same draft body"
    assert saved() == (draft_id, draft)

    # Discard, on a copy of the profile so the send below starts from the same saved draft:
    # the continued draft goes, and its provider copy is queued for removal after the undo
    # window, so the card does not come back with a new empty reply in its place.
    spare = root / "discard-profile"
    shutil.copytree(profile, spare)
    gone = frame("discarded", open_thread + [press, tap(2.0, "compose-discard")], 2.6, profile=spare)
    assert body_editor(gone) is None, "Discard left the editor open"
    assert not any(e.get("label", "").startswith("Continue writing your draft")
                   for e in gone["elements"]), "the discarded draft's card came back"
    with contextlib.closing(sqlite3.connect(spare / "inbox.sqlite")) as conn:
        assert not conn.execute("SELECT 1 FROM compose_draft WHERE id=?", (draft_id,)).fetchone(), "Discard kept the draft"
        assert conn.execute("SELECT 1 FROM discarded_draft WHERE id=?", (draft_id,)).fetchone(), "Discard did not discard the continued draft"
        assert conn.execute("SELECT 1 FROM draft_cleanup WHERE a=? AND entry='draft-blue'", (ACCOUNT,)).fetchone(), \
            "Discard did not queue the provider draft's removal"
        assert json.loads(conn.execute("SELECT data FROM compose_draft WHERE id=?", (decoy["id"],)).fetchone()[0]) == decoy

    # Undo right after Discard brings the same draft back, text and all.
    spare_undo = root / "undo-profile"
    shutil.copytree(profile, spare_undo)
    back = frame("undone", open_thread + [press, tap(2.0, "compose-discard"), key(2.4, "z")], 3.0, profile=spare_undo)
    assert (body_editor(back) or {}).get("text") == BODY, "Undo did not bring the discarded draft back"

    # Send ends at the real engine's outbox hold, with all networking disabled both in the
    # engine and (on macOS) by the sandbox. No delivery is attempted.
    edited = BODY + "\nEdited only in the offline fixture."
    frame("held", open_thread + [
        press, key(1.9, "a", cmd=True), {"t": 2.0, "paste": edited}, tap(2.2, "compose-send"),
    ], 2.9)
    with contextlib.closing(sqlite3.connect(db)) as conn:
        rows = conn.execute("SELECT state,draft,envelope FROM submission WHERE a=?", (ACCOUNT,)).fetchall()
        assert len(rows) == 1, "the edited reply did not reach the offline send hold"
        state, frozen, envelope = rows[0]
        frozen = json.loads(frozen)
        assert state == "held" and frozen["id"] == draft_id and frozen["fields"]["body"] == edited
        assert set(json.loads(envelope)) == {TO, CC, BCC}
        assert frozen["parent_id"] == REFERENCE and frozen["refs"] == [REFERENCE]
        assert json.loads(conn.execute("SELECT data FROM compose_draft WHERE id=?", (decoy["id"],)).fetchone()[0]) == decoy
    print("Opened, closed without changes, reopened the same draft, discarded it with its provider copy queued for removal, and held the edited reply offline.")


if __name__ == "__main__":
    inbox = str(Path(sys.argv[1]).resolve(strict=True))
    keep = os.environ.get("ORG_2111_EVIDENCE")
    if keep:
        replay(inbox, Path(tempfile.mkdtemp(prefix="org-2111-", dir=keep)).resolve())
    else:
        with tempfile.TemporaryDirectory(prefix="org-2111-") as target:
            replay(inbox, Path(target).resolve())
