#!/usr/bin/env python3
"""claude-rotate switches BEFORE the current account hits its limit, and takes
workers parked on Claude's limit prompt back to work (owner, 2026-10-15:
"workers shouldn't never be rate limited, u needs to switch login before then";
amux-app sat on the weekly-limit prompt while three switches failed). Loads the
shipped script as a module; no network, no CLI."""
import importlib.util
import json
import os
import shutil
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
os.environ["CLAUDE_ROTATE_DIR"] = tempfile.mkdtemp()
os.environ["CLAUDE_ROTATE_USAGE_LOG"] = "off"
os.environ["CLAUDE_ROTATE_LOG"] = os.path.join(os.environ["CLAUDE_ROTATE_DIR"], "log")
spec = importlib.util.spec_from_file_location("rot", os.path.join(ROOT, "scripts", "claude-rotate.py"))
rot = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rot)

PASS = FAIL = 0


def expect(cond, label):
    global PASS, FAIL
    if cond:
        PASS += 1
    else:
        FAIL += 1
        print("FAIL:", label)


def row(email, five, week, resets="2026-10-20T00:00:00-04:00"):
    head = min(rot.SWITCH_AT - five, rot.SWITCH_AT - week)
    return {"email": email, "known": True, "usable": head > rot.MIN_HEADROOM, "headroom": head,
            "five_hour": five, "weekly": week, "weekly_resets": resets}


old = {"switched_at": 0}
# 12-15, owner: a pinned account does not rotate. On it, stay; off it, go back to it.
# 12-27, owner: a pin on a spent account stopped every worker, so it yields from 95%
# and the login returns to it once it has room.
_spent = dict(row("a", 99, 100), observed_at=rot.now().isoformat())
_room = row("a", 5, 60)
expect(rot.decide("a", [row("a", 5, 90), row("b", 0, 20)], old, pinned="a") == (None, "pinned"), "a pinned account at 90% is kept")
expect(rot.decide("a", [dict(row("a", 5, 96), observed_at=rot.now().isoformat()), row("b", 0, 20)], old, pinned="a")[0] == "b",
       "a pinned account at 96% yields before it stops the workers")
expect(rot.decide("a", [_spent, row("b", 0, 20)], old, pinned="a")[0] == "b", "a pinned, spent account yields")
expect(rot.decide("b", [_spent, row("b", 0, 20)], old, pinned="a")[0] is None, "off a pinned, spent account: not back to it")
expect(rot.decide("b", [_spent, row("b", 0, 99), row("c", 0, 10)], old, pinned="a")[0] == "c",
       "with the pinned account spent, a second spent account rotates to a third")
expect(rot.decide("b", [_room, row("b", 0, 20)], old, pinned="a") == ("a", "pinned_account"), "the pinned account has room: back to it")
expect(rot.decide("b", [_room, row("b", 0, 20)], old, unreachable={"a"}, pinned="a") == (None, "pinned_unreachable"),
       "a pinned account that cannot be reached is waited for while the current one has room")
expect(rot.decide("b", [_room, row("b", 0, 99), row("c", 0, 10)], old, unreachable={"a"}, pinned="a")[0] == "c",
       "and not waited for once the current one is spent")
expect(rot.decide("a", [_spent, row("b", 0, 20)], old, pinned=None)[0] == "b", "unpinned, a spent account still rotates")
# A pin that is set and not followed says so, with nowhere to go too.
for _t, _why in (("b", "current_exhausted"), (None, "no_usable_account")):
    _line = str(rot.pin_yielded("a", [_spent, row("b", 0, 20)], "a", _t, _why))
    expect("claude_rotate_pin_yielded" in _line and '"pinned": "a"' in _line and '"used": 100' in _line and _why in _line,
           "a yielding pin is logged with its account and usage (%s): %s" % (_why, _line))
expect("claude_rotate_pin_yielded" in open(os.environ["CLAUDE_ROTATE_LOG"]).read(), "and it reaches the log file")
expect(rot.pin_yielded("a", [_room], "a", None, "pinned") is None and rot.pin_yielded("a", [_spent], None, "b", "x") is None,
       "a pin with room, or no pin, logs nothing")
# 12-27: a reset in the next year names it, and parsed as None.
import datetime as _dt27
_at27 = _dt27.datetime(2026, 12, 27, 1, 24, tzinfo=_dt27.timezone(_dt27.timedelta(hours=-5)))
for _txt, _want in (("Resets Jan 2, 2027 at 1am (America/New_York)", "2027-01-02T01:00:00-05:00"),
                    ("Resets Jan 2 at 1am (America/New_York)", "2027-01-02T01:00:00-05:00"),
                    ("Resets Dec 30, 10am (America/New_York)", "2026-12-30T10:00:00-05:00")):
    expect(rot.parse_reset(_txt, _at27) == _want, "reads %r (got %s)" % (_txt, rot.parse_reset(_txt, _at27)))
_full, _ = rot.merge_window({"used_percentage": 96, "resets_at": "2027-01-02T01:00:00-05:00"}, 100, None, "usage-probe", _at27)
expect(_full == {"used_percentage": 100, "resets_at": "2027-01-02T01:00:00-05:00"}, "a probe that names no reset keeps the known one")
# A reset that cannot be read announces itself, with the words on the screen; a read one does not.
def _unread(fn):
    n = len(open(os.environ["CLAUDE_ROTATE_LOG"]).readlines())
    fn()
    return [json.loads(l) for l in open(os.environ["CLAUDE_ROTATE_LOG"]).readlines()[n:] if "claude_rotate_reset_unread" in l]
_week = "Current week (all models)\n100%% used\n%s\n"
_got = _unread(lambda: rot.parse_usage(_week % "Resets the 2nd of January", _at27))
expect(len(_got) == 1 and _got[0]["text"] == "Resets the 2nd of January" and _got[0]["window"] == "seven_day",
       "an unread reset is logged with its words: %s" % _got)
expect(_unread(lambda: rot.parse_usage(_week % "Resets Jan 2, 2027 at 1am (America/New_York)", _at27)) == [], "a read one logs nothing")
_got = _unread(lambda: rot.merge_window({"used_percentage": 96, "resets_at": "2027-01-02T01:00:00-05:00"}, 100, None, "usage-api", _at27))
expect(len(_got) == 1 and _got[0]["used"] == 100 and _got[0]["kept"] == "2027-01-02T01:00:00-05:00" and _got[0]["source"] == "usage-api",
       "a used window with no reset is logged with what was kept: %s" % _got)
expect(_unread(lambda: rot.merge_window(None, 0, None, "usage-api", _at27)) == [], "an unused window has none to name")
expect(rot.merge_window(_full, 84, "2027-01-01T07:00:00-05:00", "statusline", _at27) == (None, "other_account_window"),
       "so an older session's 84% cannot replace the 100%")
# pin / unpin write and clear the one file the server reads too.
rot.cli_email = lambda: "b"
expect(rot.main(["x", "pin", "A@Example.com"]) == 0 and rot.pinned_account() == "a@example.com", "pin stores the email, lowercased")
expect(rot.main(["x", "unpin"]) == 0 and rot.pinned_account() is None, "unpin clears it")
# 12-10: a 3-day-old 98% reading of the current account is not "spent": wait for a fresh one.
import datetime as _dt
_stale = dict(row("a", 22, 98.1), observed_at=(rot.now() - _dt.timedelta(days=3)).isoformat())
t, why = rot.decide("a", [_stale, row("b", 0, 20)], old)
expect((t, why) == (None, "current_reading_stale"), f"a stale spent reading holds, got {(t, why)}")
_fresh = dict(row("a", 22, 98.1), observed_at=rot.now().isoformat())
t, why = rot.decide("a", [_fresh, row("b", 0, 20)], old)
expect(t == "b", f"a fresh spent reading still switches, got {(t, why)}")
# Under the preempt line: stay.
t, why = rot.decide("a", [row("a", 10, 70), row("b", 0, 20, "2026-10-25T00:00:00-04:00")], old)
expect(t is None, f"70% weekly holds ({why})")
# Over the preempt line, another account has more headroom: switch now, before the limit.
rows = [row("a", 10, 88, "2026-10-17T00:00:00-04:00"), row("b", 0, 20, "2026-10-25T00:00:00-04:00")]
rows.sort(key=lambda r: (not r["usable"], r["weekly_resets"]))
t, why = rot.decide("a", rows, old)
expect((t, why) == ("b", "preempt_limit"), f"88% weekly switches early, got {(t, why)}")
# The five-hour window counts too.
rows = [row("a", 90, 30, "2026-10-17T00:00:00-04:00"), row("b", 0, 20, "2026-10-25T00:00:00-04:00")]
t, why = rot.decide("a", rows, old)
expect((t, why) == ("b", "preempt_limit"), f"90% five-hour switches early, got {(t, why)}")
# Over the line but nothing better: hold rather than flap to a worse account.
rows = [row("a", 10, 88, "2026-10-17T00:00:00-04:00"), row("b", 0, 95, "2026-10-25T00:00:00-04:00")]
t, why = rot.decide("a", rows, old)
expect(t is None, f"no account with more headroom: hold, got {(t, why)}")

# Past HOT_AT with nothing cool(): take the roomiest usable account now, even
# inside the switch gap (2026-10-17: 97% five-hour held as "current_is_fine").
rows = [row("a", 95, 49, "2026-10-24T00:00:00-04:00"), row("b", 0, 94, "2026-10-21T00:00:00-04:00"),
        row("c", 38, 85, "2026-10-23T00:00:00-04:00")]
t, why = rot.decide("a", rows, {"switched_at": __import__("time").time() - 60})
expect((t, why) == ("c", "preempt_hot"), f"95% five-hour takes the roomiest account, got {(t, why)}")
t, why = rot.decide("c", [row("c", 40, 86), row("a", 97, 49)], old)
expect(t is None, f"the hot account just left is not a target, got {(t, why)}")

# A target that failed FAIL_BACKOFF_N switches inside the window is skipped
# (2026-10-16: 98 of 101 switches to one account failed, ~4 min each, every 5 min).
import time as _t
rows = [row("a", 10, 30, "2026-10-25T00:00:00-04:00"), row("b", 0, 20, "2026-10-17T00:00:00-04:00"),
        row("c", 0, 25, "2026-10-18T00:00:00-04:00")]
rows.sort(key=lambda r: (not r["usable"], r["weekly_resets"]))  # rank()'s order
t, why = rot.decide("a", rows, old)
expect(t == "b", f"without failures the soonest-expiring account is picked, got {(t, why)}")
nowt = _t.time()
failed = {"switched_at": 0, "switch_failures": {"b": [nowt - 60, nowt - 400, nowt - 700]}}
t, why = rot.decide("a", rows, failed)
expect(t == "c", f"a backed-off account is skipped for the next one, got {(t, why)}")
stale = {"switched_at": 0, "switch_failures": {"b": [nowt - 7 * 3600] * 3}}
t, why = rot.decide("a", rows, stale)
expect(t == "b", f"failures outside the window do not count, got {(t, why)}")
two = {"switched_at": 0, "switch_failures": {"b": [nowt - 60, nowt - 400]}}
# A target whose sign-in mailbox token is dead is skipped on the FIRST tick, not
# after FAIL_BACKOFF_N four-minute failures (2026-10-17: hello@amux.io needs_reauth).
t, why = rot.decide("a", rows, old, unreachable={"B"})
expect(t == "c", f"an account whose sign-in link cannot be read is skipped, got {(t, why)}")
t, why = rot.decide("b", rows, old, unreachable={"b"})
expect(t != "b", f"the current account is never its own target, got {(t, why)}")
expect(rot.decide("a", rows, two)[0] == "b", "two failures are not yet a backoff")
expect(rot.backed_off(failed) == {"b"}, "backed_off names the account")

# The soonest-expiring account is not picked when it is already over the
# preempt line and another is under it: the next tick would switch back out.
rows = [row("v", 0, 93, "2026-10-21T11:00:00-04:00"), row("j", 0, 27, "2026-10-23T02:59:00-04:00"),
        row("m", 70, 18, "2026-10-23T08:00:00-04:00")]
t, why = rot.decide("m", rows, old)
expect(t == "j", f"an account over the preempt line is not a switch target, got {(t, why)}")

# The sign-in link search covers spam (every link to one account landed there).
seen = []
rot.amux_get = lambda path: seen.append(path) or []
rot.magic_link("x@example.com", 0)
expect(seen and "in%3Aanywhere" in seen[0], f"magic-link search includes spam, got {seen[:1]}")

# Stranded workers: running, rate limited, not isolated.
names, iso = rot.stranded([
    {"name": "w1", "running": True, "status": "rate_limited"},
    {"name": "w2", "running": True, "status": "active"},
    {"name": "w3", "running": True, "status": "rate_limited", "isolated": True},
    {"name": "w4", "running": False, "status": "rate_limited"},
])
expect(names == ["w1"] and iso == ["w3"], f"stranded {names} isolated {iso}")
# Only Claude's own limit prompt gets a keypress.
expect(rot.resume_action("What do you want to do?\n 1. Stop and wait for limit to reset\n 2. Wait here") == "1",
       "the limit prompt is answered with 1")
expect(rot.resume_action("❯ fix the deploy gate") is None, "a composer gets no stray keypress")


# A status line far above a recent /usage probe is another process's stale
# number (2026-10-17: probe 13% weekly, status lines 100%, the account ranked
# spent and four browser switches away from it failed).
import time as _t
acct = {"probed": {"seven_day": {"used": 13, "at": _t.time()}}}
expect(rot.contradicts_probe(acct, "seven_day", 100), "100% status line vs 13% probe is rejected")
expect(not rot.contradicts_probe(acct, "seven_day", 18), "a small rise over the probe is kept")
acct_old = {"probed": {"seven_day": {"used": 13, "at": _t.time() - rot.PROBE_TRUST_S - 5}}}
expect(not rot.contradicts_probe(acct_old, "seven_day", 100), "an old probe no longer outranks status lines")
rot.record("p@x", 47, "2026-10-17T23:50:00-04:00", 13, "2026-10-17T21:00:00-04:00", source="usage-probe")
expect(rot.record("p@x", 45, "2026-10-17T23:50:00-04:00", 100, "2026-10-17T20:59:00-04:00") is False,
       "record() refuses the contradicting status line")
rot.record("q@x", 45, "2026-10-17T23:50:00-04:00", 100, "2026-10-17T20:59:00-04:00")
rot.record("q@x", 47, "2026-10-17T23:50:00-04:00", 13, "2026-10-17T21:00:00-04:00", source="usage-probe")
q = rot.load(rot.ACCOUNTS, {})["accounts"]["q@x"]["seven_day"]["used_percentage"]
expect(q == 13, f"a probe lower than a status line's number corrects it, got {q}")
stored = rot.load(rot.ACCOUNTS, {})["accounts"]["p@x"]["seven_day"]["used_percentage"]
expect(stored == 13, f"the probe's 13% stands, got {stored}")

# A switch to an account with a stored login never opens the browser, and a
# failed swap puts the previous login back.
kc = {(rot.CRED_SVC, rot.CRED_ACCT): '{"claudeAiOauth": {"refreshToken": "old"}, "mcpOAuth": {"m": 1}}'}
rot._kc_read = lambda s, a: kc.get((s, a))
shared_writes = []
def _w(s, a, v):
    if s == rot.CRED_SVC:
        shared_writes.append(v)
    kc[(s, a)] = v
    return True
rot._kc_write = _w
rot.USE_KEYCHAIN = False  # the scratch login of a trial goes to a file, never the real Keychain
rot.capture_login = lambda: None
rot.resume_stranded = lambda force=False: None
rot.resume_auth_lost = lambda: None
rot.CLAUDE_JSON = os.path.join(os.environ["CLAUDE_ROTATE_DIR"], "claude.json")
rot.save(rot.CLAUDE_JSON, {"oauthAccount": {"emailAddress": "a@x"}})
expect(rot.stored_switch("b@x", "a@x", "preempt_limit", _t.time()) is None, "no stored login: browser fallback")
kc[(rot.STORE_SVC, "b@x")] = '{"claudeAiOauth": {"refreshToken": "new"}, "oauthAccount": {"emailAddress": "b@x"}}'
rot.cli_email = lambda: rot.load(rot.CLAUDE_JSON, {})["oauthAccount"]["emailAddress"]
rot.probe = lambda config_dir=None: {"seven_day": {}}
expect(rot.stored_switch("b@x", "a@x", "preempt_limit", _t.time()) == 0, "stored login switches by CLI")
import json as _j
cred = _j.loads(kc[(rot.CRED_SVC, rot.CRED_ACCT)])
expect(cred["claudeAiOauth"]["refreshToken"] == "new" and cred["mcpOAuth"] == {"m": 1},
       "the swap replaces only claudeAiOauth and keeps MCP logins")
rot.probe = lambda config_dir=None: None
kc[(rot.STORE_SVC, "a@x")] = '{"claudeAiOauth": {"refreshToken": "a"}, "oauthAccount": {"emailAddress": "a@x"}}'
before = kc[(rot.CRED_SVC, rot.CRED_ACCT)]
shared_writes.clear()
expect(rot.stored_switch("a@x", "b@x", "preempt_limit", _t.time()) is None, "an unproven swap falls back")
expect(kc[(rot.CRED_SVC, rot.CRED_ACCT)] == before and rot.current_email() == "b@x",
       "and the previous login is restored")
# 2026-11-03: a dead saved login is tried in a scratch folder and never written
# to the credential every running session reads (mixpeek-meta-worker was left
# on the dead login by a swap-and-restore).
expect(shared_writes == [], f"a dead saved login never touches the shared credential: {len(shared_writes)} write(s)")
expect("a@x" in (rot.load(rot.STATE, {}).get("unproven") or {}), "and is marked unproven for the next pick")
# A trial that fails after the CLI refreshed the token keeps the newest token:
# the old one no longer works, and the folder holding the new one is deleted.
def _probe_refresh_then_fail(config_dir=None):
    rot._file_write(rot._cli_cred_file(config_dir), '{"claudeAiOauth": {"refreshToken": "a-refreshed"}}')
    return None
rot.probe = _probe_refresh_then_fail
expect(rot.stored_switch("a@x", "b@x", "preempt_limit", _t.time()) is None, "the failed trial falls back")
expect(_j.loads(kc[(rot.STORE_SVC, "a@x")])["claudeAiOauth"]["refreshToken"] == "a-refreshed",
       "and the refreshed token is kept in the saved login")
expect(shared_writes == [], "still with no write to the shared credential")
# A login that proves itself in the trial is installed as the trial left it
# (the CLI may have refreshed its token there).
def _probe_refreshing(config_dir=None):
    if config_dir:
        rot._file_write(rot._cli_cred_file(config_dir), '{"claudeAiOauth": {"refreshToken": "a2"}}')
    return {"seven_day": {}}
rot.probe = _probe_refreshing
expect(rot.stored_switch("a@x", "b@x", "preempt_limit", _t.time()) == 0, "a proven login switches")
expect(_j.loads(kc[(rot.CRED_SVC, rot.CRED_ACCT)])["claudeAiOauth"]["refreshToken"] == "a2",
       "with the refreshed token from the trial, not the stale saved one")

# 2026-12-20 23:37: a login moved to an account pair nobody had approved yet, and
# three background agents died on "This session belongs to another account"
# (an agent has no screen for the dialog). The approval must be on file at the
# moment the shared credential changes, not after a dialog is answered.
_id = lambda n: "%08d-0000-4000-8000-%012d" % (n, n)
_side = lambda n: "login:%s:%s" % (_id(n), _id(n + 100))
_acct = lambda n, e: {"emailAddress": e, "accountUuid": _id(n), "organizationUuid": _id(n + 100)}
_known = {_id(n): {"emailAddress": e, "organizations": {_id(n + 100): "org"}}
          for n, e in ((1, "a@x"), (2, "b@x"), (3, "c@x"), (9, "stranger@y"))}
rot.save(rot.ACCOUNTS, {"accounts": {"a@x": {}, "b@x": {}, "c@x": {}}})
_old_key = f"{_side(2)}>{_side(1)}"
_cfg0 = {"oauthAccount": _acct(1, "a@x"), "knownAccounts": _known, "approvedAccountMoves": {_old_key: True}, "other": 7}
rot.probe = lambda config_dir=None: {"seven_day": {}}
_at_swap = []
def _w_seen(s, a, v):
    if s == rot.CRED_SVC and a == rot.CRED_ACCT:
        _at_swap.append(dict(rot.load(rot.CLAUDE_JSON, {}).get("approvedAccountMoves") or {}))
    return _w(s, a, v)
def _switch_to_b():
    rot.save(rot.CLAUDE_JSON, _j.loads(_j.dumps(_cfg0)))
    kc[(rot.STORE_SVC, "b@x")] = _j.dumps({"claudeAiOauth": {"refreshToken": "nb"}, "oauthAccount": _acct(2, "b@x")})
    _at_swap.clear()
    return rot.stored_switch("b@x", "a@x", "preempt_limit", _t.time())
rot._kc_write = _w_seen
expect(_switch_to_b() == 0 and len(_at_swap) == 1, "the switch writes the shared credential once")
expect(set(_at_swap[0]) == {_old_key, f"{_side(1)}>{_side(2)}", f"{_side(3)}>{_side(2)}"},
       f"every owner account -> the target is approved BEFORE the login changes: {sorted(_at_swap[0])}")
expect(not any(_id(9) in k for k in _at_swap[0]), "an account the rotator does not manage is never approved")
_after = rot.load(rot.CLAUDE_JSON, {})
expect(_after["other"] == 7 and _after["oauthAccount"]["emailAddress"] == "b@x" and _old_key in _after["approvedAccountMoves"],
       "and the rest of the Claude config is kept")
expect("claude_rotate_moves_approved" in open(rot.LOG).read(), "with a verdict in the log")
expect(rot.approve_moves("b@x", _acct(2, "b@x")) == 0, "a pair already on file is not written again")
# Another CLI rewrites the file from its older copy during the switch.
_real_write = rot._write_oauth_account
def _clobber(acct):
    rot.save(rot.CLAUDE_JSON, dict(_j.loads(_j.dumps(_cfg0)), oauthAccount=acct))
rot._write_oauth_account = _clobber
expect(_switch_to_b() == 0 and f"{_side(1)}>{_side(2)}" in rot.load(rot.CLAUDE_JSON, {})["approvedAccountMoves"],
       "an approval lost to another writer during the switch is put back")
rot._write_oauth_account = _real_write
for _pol in ("off", "copy", "typo"):
    os.environ["AMUX_ACCOUNT_SWITCH_ACTION"] = _pol
    expect(_switch_to_b() == 0 and set(_at_swap[0]) == {_old_key}, f"the owner's `{_pol}` policy approves nothing")
del os.environ["AMUX_ACCOUNT_SWITCH_ACTION"]
_cfg0["approvedAccountMoves"] = {"v2/a/b": True}
expect(_switch_to_b() == 0 and _at_swap[0] == {"v2/a/b": True}, "an unknown key format is left alone, and the switch still happens")
expect("claude_rotate_moves_unapproved" in open(rot.LOG).read(), "and the log says agents may stop")
rot._kc_write = _w

# A login whose /usage is rate limited still answered, so the trial passes it.
# The probe itself runs on tmux: drive the shipped function with a fake pane.
_fresh = importlib.util.module_from_spec(spec)
spec.loader.exec_module(_fresh)
_panes = []
def _fake_tmux(*args):
    class R: stdout = _panes[0] if args[0] == "capture-pane" else ""
    return R()
_fresh.tmux = _fake_tmux
_sleep = _fresh.time.sleep
_fresh.time.sleep = lambda _s: None
_cfg = tempfile.mkdtemp()
_fresh.save(os.path.join(_cfg, ".claude.json"), {"oauthAccount": {"emailAddress": "t@x"}})
_panes[:] = ["\u276f\nError: Usage endpoint is rate limited until 1am.\n"]
expect(_fresh.probe(config_dir=_cfg) == {"rate_limited": True}, "a rate-limited /usage proves the login answered")
_panes[:] = ["\u23fa Login expired \u00b7 Please run /login\n\u276f\n"]
expect(_fresh.probe(config_dir=_cfg) is None, "an expired login fails the trial")
_fresh.time.sleep = _sleep

# The expired-login wording strands a worker the same way as "Not logged in",
# with the footer lines below it (mixpeek-meta-worker, 2026-11-03).
_expired_pane = """\u23fa Login expired \u00b7 Please run /login

\u273b Churned for 3m 14s \u00b7 done 11:48 PM

\u2500\u2500\u2500 mixpeek-meta-worker \u2500
\u276f
\u2500\u2500\u2500
  getmixpeek \u00b7 wk 95%
  bypass permissions on (shift+tab to cycle) \u00b7 5 agents
                                 Update installed \u00b7 /restart to apply
"""
expect(rot.auth_lost(_expired_pane), "an expired login on screen counts as a lost login")
expect(not rot.auth_lost("we discussed logins\n\u276f\n"), "a pane with no login error does not")


# mixpeek-dev, 2026-11-04 06:13Z: the current account at 100%, every other at
# 96% or more (so none "usable"), and the one with room left had an unproven
# login. The fleet stopped on the weekly limit. Now an account with anything
# left beats one with nothing, and an unproven login is never a target.
spent_rows = [row("vectors", 0, 100), row("join", 0, 96), row("mixpeek", 0, 97), row("try", 0, 85)]
st = {"switched_at": 0, "unproven": {"try": _t.time()}}
t3, why3 = rot.decide("vectors", spent_rows, st)
expect((t3, why3) == ("join", "current_exhausted_last_headroom"), f"spent current takes the last headroom, got {(t3, why3)}")
t4, why4 = rot.decide("vectors", [row("vectors", 0, 100), row("try", 0, 20)], {"switched_at": 0, "unproven": {"try": _t.time()}})
expect(t4 is None, f"an unproven login is not a target even with room, got {(t4, why4)}")
t5, _ = rot.decide("vectors", [row("vectors", 0, 100), row("try", 0, 20)], {"switched_at": 0, "unproven": {"try": _t.time() - rot.FAIL_BACKOFF_S - 5}})
expect(t5 == "try", "an old unproven mark expires")
t6, _ = rot.decide("join", [row("join", 0, 50), row("mixpeek", 0, 97)], {"switched_at": 0})
expect(t6 is None, "a working account is not left for one at 97%")

# A held account is not ranked until its hold passes (2026-11-04: this Mac
# moved onto the one account the mixpeek-dev VM could still use).
_saved_accounts = rot.load(rot.ACCOUNTS, {"accounts": {}})
_fut = (rot.now() + rot.dt.timedelta(days=2)).isoformat()
_past = (rot.now() - rot.dt.timedelta(minutes=1)).isoformat()
rot.save(rot.ACCOUNTS, {"accounts": {
    "held@x": {"seven_day": {"used_percentage": 2}, "hold_until": _fut},
    "free@x": {"seven_day": {"used_percentage": 40}},
    "lapsed@x": {"seven_day": {"used_percentage": 10}, "hold_until": _past}}})
_ranked = [r["email"] for r in rot.rank()]
expect("held@x" not in _ranked and "free@x" in _ranked, f"a held account is not ranked: {_ranked}")
expect("lapsed@x" in _ranked, "a hold that has passed no longer applies")
_t7, _w7 = rot.decide("held@x", rot.rank(), {"switched_at": 0})
expect(_t7 in ("free@x", "lapsed@x"), f"holding the current account moves off it, got {(_t7, _w7)}")
rot.save(rot.ACCOUNTS, _saved_accounts)

# mixpeek-dev, 2026-12-01: a reading taken before its window reset is unknown,
# not 0% (another machine may be spending the new window); one taken after
# the reset still reads as it was. Unknown ranks after every known account.
_saved_accounts = rot.load(rot.ACCOUNTS, {"accounts": {}})
_now = rot.now()
_reset_past = (_now - rot.dt.timedelta(days=1)).isoformat()
rot.save(rot.ACCOUNTS, {"accounts": {
    "stale@x": {"seven_day": {"used_percentage": 96, "resets_at": _reset_past},
                "observed_at": (_now - rot.dt.timedelta(days=20)).isoformat(timespec="seconds")},
    "fresh@x": {"seven_day": {"used_percentage": 96, "resets_at": _reset_past},
                "observed_at": (_now - rot.dt.timedelta(hours=1)).isoformat(timespec="seconds")},
    "known@x": {"seven_day": {"used_percentage": 50}}}})
_r = {r["email"]: r for r in rot.rank()}
expect(_r["stale@x"]["weekly"] is None and not _r["stale@x"]["known"], f"a reading from before its reset is unknown: {_r['stale@x']}")
expect(_r["fresh@x"]["weekly"] == 0.0, f"a reset after its reading counts as 0: {_r['fresh@x']}")
expect([r["email"] for r in rot.rank()].index("stale@x") > [r["email"] for r in rot.rank()].index("known@x"), "unknown ranks after known")
rot.save(rot.ACCOUNTS, _saved_accounts)

# A routine preempt never retries a backed-off target (mixpeek-dev: 70 failed
# preempt_limit switches to `mixpeek` while getmixpeek still had room); a spent
# current account still may, so the fleet is never left with nothing.
_t = __import__("time").time()
_off = {"switched_at": 0, "switch_failures": {"mixpeek": [_t - 60, _t - 120, _t - 180]}}
_rows = [row("getmixpeek", 10, 90), row("mixpeek", 0, 0)]
t, why = rot.decide("getmixpeek", _rows, _off)
expect(t is None, f"preempt holds rather than retrying a backed-off account, got {(t, why)}")
_rows = [row("getmixpeek", 0, 100), row("mixpeek", 0, 0)]
t, why = rot.decide("getmixpeek", _rows, _off)
expect(t == "mixpeek", f"a spent current account still tries the backed-off one, got {(t, why)}")
# no_route_accounts: backed off and no live stored login.
_orig = rot.has_live_login
rot.has_live_login = lambda e: e == "withlogin"
_st = {"switch_failures": {"mixpeek": [_t] * 3, "withlogin": [_t] * 3}}
expect(rot.no_route_accounts("cur", [row("mixpeek", 0, 0), row("withlogin", 0, 0), row("cur", 0, 50)], _st) == {"mixpeek"},
       "no route: backed off with no live login, not one that has a login")
rot.has_live_login = _orig

# Nothing under the preempt line: the roomiest account wins over the
# soonest-resetting nearly full one.
rows = [row("a", 99, 26, "2026-10-17T21:00:00-04:00"), row("b", 53, 95, "2026-10-23T03:00:00-04:00"),
        row("c", 0, 90, "2026-10-24T02:00:00-04:00")]
rows.sort(key=lambda r: (not r["usable"], r["weekly_resets"]))
t2, why = rot.decide("a", rows, {"switched_at": 0})
expect(t2 == "c", f"spent current takes the roomiest target, got {(t2, why)}")

# A working browser sign-in clears backoffs caused by the browser, and keeps
# the one caused by an unreadable sign-in link.
st = {"switch_failures": {"h@x": [1, 2, 3], "m@x": [4, 4, 4], "t@x": [5]}, "account_failures": ["m@x"]}
cleared = rot.forgive_browser_failures(st, "t@x")
expect(cleared == ["h@x"] and list(st["switch_failures"]) == ["m@x"], f"browser failures forgiven, got {st}")


# 4% remaining is the latest switch point: 96% used is spent, 95% is not.
expect(not row("a", 96, 10)["usable"] and row("a", 95, 10)["usable"], "96% used is spent, 95% is usable")
t3, why = rot.decide("a", [row("a", 10, 96), row("b", 0, 20)], {"switched_at": __import__("time").time()})
expect((t3, why) == ("b", "current_exhausted"), f"96% weekly switches even inside the switch gap, got {(t3, why)}")
# A backed-off account is the last resort, never no account at all; a dead
# mailbox is still skipped.
now_s = __import__("time").time()
st = {"switch_failures": {"h": [now_s, now_s, now_s]}}
t4, why = rot.decide("t", [row("t", 98, 74), row("h", 0, 23)], st)
expect(t4 == "h", f"backed-off h is used when it is the only room, got {(t4, why)}")
t5, why = rot.decide("t", [row("t", 98, 74), row("h", 0, 23)], st, unreachable=["h"])
expect(t5 is None, f"a dead mailbox stays skipped, got {(t5, why)}")


# A five-hour status line well above the last probe is kept: that window can
# climb 15 points between probes (2026-10-17 22:17, 86% rejected against 73%).
rot.record("f@x", 73, "2099-01-01T05:00:00-04:00", 20, "2099-01-05T00:00:00-04:00", source="usage-probe")
expect(rot.record("f@x", 86, "2099-01-01T05:00:00-04:00", 21, "2099-01-05T00:00:00-04:00") is True,
       "a fast-rising five-hour status line is accepted")


# The timer screen newer Claude Code shows on a limit is resumed with Escape,
# word-by-word colour codes included (studio-plg's pane, 2026-10-17).
timer = "\x1b[38;5;231mContinuing\x1b[39m \x1b[38;5;231mautomatically\x1b[39m at 1:40am \x1b[38;5;231m·\x1b[39m esc to cancel"
expect(rot.resume_action(timer) == "Escape", f"timer screen resumes with Escape, got {rot.resume_action(timer)!r}")
expect(rot.resume_action("Stop and wait for limit to reset") == "1", "the menu still answers 1")
expect(rot.resume_action("working on it") is None, "no keys for a worker that is not parked")
shortly = "  \u26a0 Usage limit reached \u00b7 limit resets 1pm\n    Continuing shortly \u00b7 esc to cancel\n  \u23f5\u23f5 bypass permissions on"
expect(rot.resume_action(shortly) == "Escape", f"the 'Continuing shortly' timer resumes with Escape, got {rot.resume_action(shortly)!r}")


# An installed copy that differs from origin/main says so; the shipped script
# agrees with itself through a repo whose origin/main holds the same bytes.
import subprocess as _sp
_repo = tempfile.mkdtemp()
_sp.run(["git", "init", "-q", "-b", "main", _repo]); os.makedirs(os.path.join(_repo, "scripts"))
open(os.path.join(_repo, "scripts", "claude-rotate.py"), "w").write("different\n")
_sp.run(["git", "-C", _repo, "add", "."]); _sp.run(["git", "-C", _repo, "-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "x"])
_sp.run(["git", "-C", _repo, "update-ref", "refs/remotes/origin/main", "HEAD"])
rot.REPO = _repo
d = rot.install_drift()
expect(d is not None and d["lines_differing"] > 0, f"drift from origin/main is reported, got {d}")
open(os.path.join(_repo, "scripts", "claude-rotate.py"), "w").write(open(os.path.join(ROOT, "scripts", "claude-rotate.py")).read())
_sp.run(["git", "-C", _repo, "-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qam", "y"])
_sp.run(["git", "-C", _repo, "update-ref", "refs/remotes/origin/main", "HEAD"])
expect(rot.install_drift() is None, "an install equal to origin/main reports nothing")

# A mailbox that recovers forgives the switch failures it caused while dead
# (2026-10-17: hello@amux.io sat in a 6h backoff after its mailbox came back).
st = {"switch_failures": {"h@x": [100.0, 200.0], "o@x": [150.0]}}
expect(rot.forgive_recovered_mailboxes(st, {"h@x"}, at_s=300.0) == [], "nothing is forgiven while the mailbox is dead")
expect(st["switch_failures"]["h@x"] == [100.0, 200.0], "failures are kept while dead")
expect(rot.forgive_recovered_mailboxes(st, None, at_s=400.0) == [], "an unmeasured health read forgives nothing")
expect("h@x" in st["mailbox_dead_seen"], "an unmeasured read keeps the dead record")
st["switch_failures"]["h@x"].append(350.0)  # failed after it was last seen dead: not the mailbox's fault
expect(rot.forgive_recovered_mailboxes(st, set(), at_s=500.0) == ["h@x"], "recovery clears the account")
expect(st["switch_failures"]["h@x"] == [350.0], f"only failures from while dead are dropped, got {st['switch_failures']}")
expect(st["switch_failures"]["o@x"] == [150.0], "an account that was never dead keeps its failures")
expect("h@x" not in st["mailbox_dead_seen"], "the dead record is consumed")

# The weekly reset as the CLI prints it now (mixpeek-dev, 2026-11-05): a comma
# and no "at", in the zone in the parentheses. Before this parsed, every weekly
# reset was None and a full account was never tried again.
_at = rot.dt.datetime(2026, 11, 5, 10, 0, tzinfo=rot.dt.timezone(rot.dt.timedelta(hours=-5)))
_r = rot.parse_reset("Resets Nov 7, 6am (UTC)", _at)
expect(_r is not None and rot.dt.datetime.fromisoformat(_r) == rot.dt.datetime(2026, 11, 7, 6, 0, tzinfo=rot.dt.timezone.utc),
       f"'Resets Nov 7, 6am (UTC)' is 06:00 UTC on Nov 7, got {_r}")
_r = rot.parse_reset("Resets Oct 16 at 3am (America/New_York)", rot.dt.datetime(2026, 10, 14, 9, 0, tzinfo=rot.dt.timezone.utc))
expect(_r is not None and rot.dt.datetime.fromisoformat(_r) == rot.dt.datetime(2026, 10, 16, 7, 0, tzinfo=rot.dt.timezone.utc),
       f"the 'at' form still parses, in its own zone, got {_r}")
_r = rot.parse_reset("Resets 4:20pm (UTC)", _at)
expect(_r is not None and rot.dt.datetime.fromisoformat(_r) == rot.dt.datetime(2026, 11, 5, 16, 20, tzinfo=rot.dt.timezone.utc),
       f"a time-only reset is read in its zone, got {_r}")
_screen = "Current week (all models)\n████ 100% used\nResets Nov 7, 6am (UTC)\n"
_wk = rot.parse_usage(_screen, _at).get("seven_day") or {}
expect(_wk.get("used_percentage") == 100 and _wk.get("resets_at"), f"the /usage screen keeps the weekly reset, got {_wk}")

# A stale reading heals itself: a full account with no reset, or one whose
# week has ended, is re-read through trial_login at most once per HEAL_EVERY_S.
_saved_accounts = rot.load(rot.ACCOUNTS, {"accounts": {}})
_saved_state = rot.load(rot.STATE, {})
_past = (rot.now() - rot.dt.timedelta(hours=1)).isoformat()
_fut = (rot.now() + rot.dt.timedelta(days=2)).isoformat()
rot.save(rot.ACCOUNTS, {"accounts": {
    "full@x": {"seven_day": {"used_percentage": 100, "resets_at": None}},
    "ended@x": {"seven_day": {"used_percentage": 100, "resets_at": _past}},
    "fine@x": {"seven_day": {"used_percentage": 100, "resets_at": _fut}},
    "low@x": {"seven_day": {"used_percentage": 40, "resets_at": None}},
    "me@x": {"seven_day": {"used_percentage": 100, "resets_at": None}}}})
rot.save(rot.STATE, {})
_stale = dict(rot.stale_accounts("me@x", {}))
expect(_stale == {"full@x": "full_no_reset", "ended@x": "weekly_reset_passed"},
       f"only a full account with no reset and an ended week are stale, got {_stale}")
_trials = []
_real_trial, _real_candidates = rot.trial_login, rot.login_candidates
rot.login_candidates = lambda e: [("stored_login", {"claudeAiOauth": {"refreshToken": e}})]
rot.trial_login = lambda e, s: _trials.append(e) or {"claudeAiOauth": {}}
expect(len(rot.heal_stale("me@x")) == 1 and len(_trials) == 1, f"one trial per tick, got {_trials}")
rot.heal_stale("me@x")
expect(sorted(_trials) == ["ended@x", "full@x"], f"the next tick takes the other one, got {_trials}")
rot.heal_stale("me@x")
expect(len(_trials) == 2, f"neither is tried again inside HEAL_EVERY_S, got {_trials}")
_old = rot.load(rot.STATE, {})
_old["heal_tried"] = {e: t - rot.HEAL_EVERY_S - 5 for e, t in _old["heal_tried"].items()}
rot.save(rot.STATE, _old)
rot.heal_stale("me@x")
expect(len(_trials) == 3, f"and is tried again after it, got {_trials}")
# An account with no saved login does not hold the one slot (2026-12-02: every tick
# since 04:58Z went to usemixpeek, which has none, and nothing else was healed).
rot.save(rot.STATE, {})
_trials.clear()
rot.login_candidates = lambda e: [] if e == "full@x" else [("stored_login", {"claudeAiOauth": {"refreshToken": e}})]
rot.heal_stale("me@x")
expect(_trials == ["ended@x"], f"the dead account is passed over and the next stale one is healed, got {_trials}")
expect("full@x" not in (rot.load(rot.STATE, {}).get("heal_tried") or {}), "a passed-over account is not marked tried")
rot.trial_login, rot.login_candidates = _real_trial, _real_candidates
rot.save(rot.ACCOUNTS, _saved_accounts)
rot.save(rot.STATE, _saved_state)

# A refused subscription (2026-11-07: hello@amux.io, payment past due) is caught
# on screen, in the trial and in tick, and the account is held off.
_ref = ("\x1b[38;5;220m⏺\x1b[39m \x1b[38;5;220mClaude\x1b[39m \x1b[38;5;220mCode\x1b[39m "
        "\x1b[38;5;220mcan't\x1b[39m \x1b[38;5;220muse\x1b[39m \x1b[38;5;220myour\x1b[39m "
        "\x1b[38;5;220mClaude\x1b[39m \x1b[38;5;220msubscription,\x1b[39m usually because a payment is past due")
expect(rot.refused_text(_ref), "the refusal is read through the per-word colour codes")
expect(rot.auth_lost(_ref + "\n❯\n"), "a worker stopped on the refusal is resumed after a switch")
_saved_accounts = rot.load(rot.ACCOUNTS, {"accounts": {}})
_saved_state = rot.load(rot.STATE, {})
rot.save(rot.ACCOUNTS, {"accounts": {"cur@x": {"seven_day": {"used_percentage": 3}},
                                     "other@x": {"seven_day": {"used_percentage": 40}}}})
rot.save(rot.STATE, {})
_real_probe, _real_check = rot.probe, rot.prompt_check
rot.probe = lambda config_dir=None: {"rate_limited": True}
rot.prompt_check = lambda config_dir=None: "refused"
expect(rot.trial_login("other@x", {"claudeAiOauth": {"refreshToken": "o"}}) is None,
       "a trial whose /usage is rate limited and whose prompt is refused fails")
expect(rot.held(rot.load(rot.ACCOUNTS, {})["accounts"]["other@x"], rot.now()), "and holds the account off")
rot.prompt_check = lambda config_dir=None: "ok"
expect(rot.trial_login("cur@x", {"claudeAiOauth": {"refreshToken": "c"}}) is not None,
       "a rate-limited /usage with a prompt that answers still passes")
_panes = {"w1": _ref + "\n❯\n", "w2": "working\n❯\n"}
_real_amux = rot._amux
_reads = []
def _viewport(path):
    _reads.append(path)
    return {"output": _panes[path.split("/")[3]], "history": _ref}
rot._amux = _viewport
expect(rot.refused_workers([{"name": w, "running": True} for w in _panes] +
                           [{"name": "raw", "isolated": True, "running": True}]) == ["w1"],
       "refusal checks read only visible output on managed workers")
expect(len(_reads) == 2 and all("live=1" in path and "notrim=1" in path for path in _reads),
       "polls do not retrieve scrollback or trim the visible frame against the transcript")
rot.status_frame({"name": "w1", "backend": "herdr"})
rot.status_frame({"name": "w2", "provider": "codex"})
expect(all(path.endswith("?lines=12") for path in _reads[-2:]), "other backends keep their capture path")
from unittest.mock import patch
with patch.dict(os.environ, {"AMUX_ROTATE_LIVE_PEEK": "0"}):
    rot.status_frame({"name": "w1"})
expect(_reads[-1].endswith("?lines=12"), "the operator can restore the earlier polling request")
rot._amux = lambda path, body=None: (
    [{"name": n, "running": True} for n in _panes] if path == "/api/sessions"
    else {"output": _panes[path.split("/")[3]]})
rot.prompt_check = lambda config_dir=None: "ok"
expect(rot.check_refusal("cur@x", {}) is False, "a refusal on screen with a shared login that answers holds nothing")
expect(not rot.held(rot.load(rot.ACCOUNTS, {})["accounts"]["cur@x"], rot.now()), "cur@x is not held")
rot.prompt_check = lambda config_dir=None: "refused"
_st = {}
expect(rot.check_refusal("cur@x", _st) is True, "a refused shared login is held")
expect("cur@x" not in [r["email"] for r in rot.rank()], "and drops out of the ranking, so decide() moves off it")
expect(rot.check_refusal("cur@x", _st) is False, "the check runs at most once per REFUSAL_CHECK_GAP_S")
# A target the trial held as refused gets no browser sign-in.
_browser = []
_real_stored, _real_relay, _real_cli, _real_unreach = rot.stored_switch, rot.relay_upstream, rot.cli_email, rot.browser_unreachable
rot.stored_switch = lambda *a: None
rot.relay_upstream = lambda: _browser.append(1) or "awaiting_approval"
rot.browser_unreachable = lambda *a: 1
rot.cli_email = lambda: "cur@x"
expect(rot._switch("other@x", "current_exhausted") == 1 and _browser == [],
       f"a held target stops the switch before the browser, got browser calls {_browser}")
rot.stored_switch, rot.relay_upstream, rot.cli_email, rot.browser_unreachable = _real_stored, _real_relay, _real_cli, _real_unreach
rot._amux, rot.probe, rot.prompt_check = _real_amux, _real_probe, _real_check
rot.save(rot.ACCOUNTS, _saved_accounts)
rot.save(rot.STATE, _saved_state)


# ---- usage API readings and free limit resets (2026-11-11)
import datetime as _dt
_api = rot.parse_api_usage({"five_hour": None,
    "seven_day": {"utilization": 99.0, "resets_at": "2026-11-16T01:59:59.749569+00:00"},
    "weekly_scoped_shares": [{"limit_index": 1, "used_percent_of_weekly": 50, "allowance_percent_of_weekly": 50}]})
expect(_api == {"seven_day": {"used_percentage": 99.0, "resets_at": "2026-11-16T01:59:59+00:00"}, "fable_share": 50.0},
       f"the usage API answer parses to the weekly window and Fable's share, got {_api}")
# utilization_precise wins over the rounded utilization (2026-12-02 14:07Z: 100.0 vs 99.1).
_api = rot.parse_api_usage({"seven_day": {"utilization": 100.0, "utilization_precise": 99.1, "resets_at": "2026-12-02T14:59:00+00:00"},
                            "five_hour": {"utilization": 3.0}})
expect(_api["seven_day"]["used_percentage"] == 99.1 and _api["five_hour"]["used_percentage"] == 3.0,
       f"utilization_precise is read when present, utilization otherwise, got {_api}")
# The API reads the account itself, so it outranks a higher status-line number in the same window.
_m, _why = rot.merge_window({"used_percentage": 99, "resets_at": "2026-11-13T07:00:00-05:00"}, 0.0,
                            "2026-11-13T07:00:00-05:00", "usage-api", at=_dt.datetime.fromisoformat("2026-11-11T10:00:00-05:00"))
expect(_m["used_percentage"] == 0.0 and _why == "probe", f"a usage-API 0% replaces a stale 99%, got {(_m, _why)}")
expect(rot.reset_profile("owner@getmixpeek.com") == "meta-claude-getmixpeek", "profile name from the domain")
_acc = rot.load(rot.ACCOUNTS, {"accounts": {}})
_acc["accounts"]["hello@amux.io"] = dict(_acc["accounts"].get("hello@amux.io") or {}, browser_profile="hello-amux-e2e")
rot.save(rot.ACCOUNTS, _acc)
expect(rot.reset_profile("hello@amux.io") == "hello-amux-e2e", "accounts.json browser_profile wins")

_at = _dt.datetime.fromisoformat("2026-11-11T10:00:00-05:00")
_weekly = {"id": "full-reset-2611", "usable_now": True, "resets_left": 1, "clears": ["seven_day"],
           "percent_used": {"seven_day": 100}, "ends_at": "2026-12-10T22:00:00+00:00", "gives_back_weekly": False}
_fable = {"id": "launch-2610-fable", "usable_now": True, "resets_left": 1, "clears": ["seven_day_overage_included"],
          "percent_used": {"seven_day": 100}, "ends_at": "2027-03-09T07:59:00+00:00", "gives_back_weekly": True}
_far = {"seven_day": {"used_percentage": 100, "resets_at": "2026-11-17T10:00:00-05:00"}, "fable_share": 50}
_near = {"seven_day": {"used_percentage": 100, "resets_at": "2026-11-12T10:00:00-05:00"}, "fable_share": 50}
expect(rot.grant_value(_weekly, _far, _at) > rot.grant_value(_fable, _far, _at) > 0,
       "a weekly reset wins back more than a Fable reset that returns half the week")
expect(rot.grant_value(_weekly, _far, _at) > rot.grant_value(_weekly, _near, _at),
       "the same reset is worth more on an account that renews later")
expect(rot.grant_value(dict(_weekly, usable_now=False), _far, _at) == 0, "a grant that is not usable now is worth nothing")
expect(rot.grant_value(dict(_weekly, resets_left=0), _far, _at) == 0, "a used grant is worth nothing")
_pick = rot.best_grant({"near@x": {"eligible": True, "grants": [_weekly]}, "far@x": {"eligible": True, "grants": [_weekly, _fable]},
                        "off@x": {"eligible": False, "grants": [_weekly]}},
                       {"near@x": _near, "far@x": _far, "off@x": _far}, _at)
expect(_pick and _pick[0] == "far@x" and _pick[1]["id"] == "full-reset-2611",
       f"best_grant takes the weekly reset on the account that renews last, got {_pick and _pick[:2]}")
_tie = rot.best_grant({"far@x": {"eligible": True, "grants": [dict(_weekly, id="late", ends_at="2027-01-01T00:00:00+00:00"),
                                                              dict(_weekly, id="early")]}}, {"far@x": _far}, _at)
expect(_tie and _tie[1]["id"] == "early", "between equal grants the one that expires first goes first")

def _r(email, usable, avail, weekly=100):
    return {"email": email, "usable": usable, "available_at": avail, "weekly": weekly, "weekly_resets": avail}
_soon = (_at + _dt.timedelta(hours=1)).isoformat()
_late = (_at + _dt.timedelta(hours=20)).isoformat()
_real_time = rot.time.time
expect(rot.reset_trigger([_r("a", False, _late), _r("b", False, _late)], "a", {}, _at) == "no_usable_account",
       "every account spent and the next one 20h out: a reset is due")
expect(rot.reset_trigger([_r("a", False, _soon), _r("b", False, _late)], "a", {}, _at) is None,
       "an account frees up within RESET_WAIT_S: wait instead")
expect(rot.reset_trigger([_r("a", True, "now", 10), _r("b", False, _late)], "a", {}, _at) is None,
       "a usable account means no reset")
expect(rot.reset_trigger([_r("a", False, _late)], "a", {"reset_used_at": _real_time()}, _at) is None,
       "at most one reset per RESET_GAP_S")
_exp = {"b": {"grants": [dict(_weekly, ends_at=(_at + _dt.timedelta(hours=5)).isoformat())]}}
expect(rot.reset_trigger([_r("a", True, "now", 10), _r("b", False, _late, 60)], "a", {"reset_grants": _exp}, _at) == "grant_expiring",
       "a grant expiring within a day on a half-spent account is used rather than lost")
expect(rot.reset_trigger([_r("a", True, "now", 10), _r("b", True, "now", 20)], "a", {"reset_grants": _exp}, _at) is None,
       "an expiring grant on an account barely used is left alone")

# use_reset never posts as the wrong account, and reports the server's word.
_real_cai = rot.claude_ai
rot.claude_ai = lambda email, js: {"email": "someone@else"}
expect(rot.use_reset("far@x", "full-reset-2611", "org") == "wrong_account", "a profile signed in elsewhere spends nothing")
rot.claude_ai = lambda email, js: {"email": "far@x", "status": 200, "body": '{"result":"reset","reset":true}'}
expect(rot.use_reset("far@x", "full-reset-2611", "org") == "reset", "a 200 with result reset is a reset")
rot.claude_ai = lambda email, js: {"email": "far@x", "status": 429, "body": ""}
expect(rot.use_reset("far@x", "full-reset-2611", "org") == "rate_limited", "a 429 is reported, not taken as a reset")
_js = []
rot.claude_ai = lambda email, js: _js.append(js) or {"email": "far@x", "status": 200, "body": '{"result":"reset"}'}
rot.use_reset("far@x", "full-reset-2611", "org-1")
expect('"far@x"' in _js[0] and '"full-reset-2611"' in _js[0] and "/api/organizations/org-1/reset_rate_limits" in _js[0]
       and '"cedar_ember"' in _js[0], "the POST names the account, the grant, the org and the program")
rot.claude_ai = _real_cai


# After a reset whose API re-read failed, the 0% must land, not be dropped as stale.
_m2, _why2 = rot.merge_window({"used_percentage": 100, "resets_at": "2026-11-16T02:00:00+00:00"}, 0.0,
                              "2026-11-16T02:00:00+00:00", "limit-reset", at=_at)
expect(_m2["used_percentage"] == 0.0, f"a limit-reset 0% replaces the known 100%, got {(_m2, _why2)}")
# A machine without the profiles opens no browser and says why.
_real_pd, _real_rs = rot.PROFILES_DIR, rot.reset_status
rot.PROFILES_DIR = tempfile.mkdtemp()
_opened = []
rot.reset_status = lambda e: _opened.append(e) or (None, "x")
rot.save(rot.STATE, {})
expect(rot.maybe_reset([_r("far@x", False, _late)], "far@x", _at) is None and _opened == [],
       f"no browser profile here: no status read, got {_opened}")
os.makedirs(os.path.join(rot.PROFILES_DIR, "meta-claude-x"))
rot.maybe_reset([_r("far@x", False, _late)], "far@x", _at)
expect(_opened == ["far@x"], f"with the profile present the grants are read, got {_opened}")
rot.PROFILES_DIR, rot.reset_status = _real_pd, _real_rs

# script(1)'s argv per platform, and a real run of THIS host's script with it
# (CI runs on Linux, so util-linux's -c form is exercised there): the BSD form
# on Linux exited at once with "unexpected number of arguments" (2026-12-01).
import shutil, subprocess  # noqa: E401
_cmd = ["printf", "%s", "it's on"]
expect(rot.script_argv("/o", _cmd, "darwin") == ["script", "-q", "/o", "printf", "%s", "it's on"],
       f"BSD form: {rot.script_argv('/o', _cmd, 'darwin')}")
_lx = rot.script_argv("/o", _cmd, "linux")
expect(_lx[:3] == ["script", "-q", "-c"] and _lx[-1] == "/o" and len(_lx) == 5,
       f"util-linux form takes one -c string and the file last: {_lx}")
if shutil.which("script"):
    _d = tempfile.mkdtemp()
    _out = os.path.join(_d, "log")
    _p = subprocess.run(rot.script_argv(_out, _cmd), stdin=subprocess.DEVNULL,
                        stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=30)
    _log = open(_out, errors="replace").read() if os.path.exists(_out) else ""
    expect(_p.returncode == 0 and "it's on" in _log,
           f"this host's script ran the command ({sys.platform}): rc {_p.returncode}, "
           f"stderr {_p.stderr.decode(errors='replace')[:200]!r}, log {_log[:200]!r}")

# 12-02 mixpeek-dev: today's limit dialog, and a trial whose /usage screen is
# covered by a startup modal (mixpeek-meta-worker; every VM worker stopped ~4 h).
_opts = ("/rate-limit-options\n  You've hit your limit\n\n  ❯ 1. Adjust monthly spend limit: unavailable\n"
         "    2. Wait for limit to reset · resets 3pm\n\n  Enter to confirm · Esc to cancel")
expect(rot.resume_action(_opts) == "Escape", f"the /rate-limit-options dialog resumes with Escape, got {rot.resume_action(_opts)!r}")
expect(rot.resume_action("❯ can you Wait for limit to reset first") is None,
       "the words alone in a composer get no keys")
import time
_real_api, _real_probe = rot.api_usage_with, rot.probe
_probed = []
rot.probe = lambda config_dir=None: _probed.append(config_dir) or None   # the modal covers /usage
rot.api_usage_with = lambda tok: ({"seven_day": {"used_percentage": 12.0, "resets_at": None}}, None)
_fresh = {"accessToken": "t", "expiresAt": (time.time() + 3600) * 1000}
_got = rot.trial_api_proof("vec@x", _fresh)
expect(_got and _got["seven_day"]["used_percentage"] == 12.0 and _probed == [],
       f"a stored login with a live token is proven by the usage API, no screen read: {_got} {_probed}")
expect(rot.trial_api_proof("vec@x", {"accessToken": "t", "expiresAt": 1}) is None,
       "an expired token falls back to the screen")
rot.api_usage_with = lambda tok: (None, "http 401")
expect(rot.trial_api_proof("vec@x", _fresh) is None, "a refused token falls back to the screen")
rot.api_usage_with, rot.probe = _real_api, _real_probe
import inspect as _insp
_tl = _insp.getsource(rot.trial_login)
expect(_tl.find("trial_api_proof(") >= 0 and _tl.find("trial_api_proof(") < _tl.find("probe(config_dir=folder)"),
       "trial_login asks the API before the screen")
_pt = _insp.getsource(rot.profile_tab)
expect('sys.platform == "darwin"' in _pt and 'cdp("open", marker' in _pt,
       "off macOS the tab opens through amux cdp, not open -na")

print(f"test-claude-rotate: {PASS} passed, {FAIL} failed")
sys.exit(1 if FAIL else 0)
