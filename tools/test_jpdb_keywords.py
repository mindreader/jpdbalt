"""Synthetic, offline tests for tools/jpdb_keywords.py (stdlib unittest).

Run: python3 -m unittest discover -s tools -p 'test_*.py'
No test touches the network: HTTPSConnection is replaced for the whole module.
All labels and cookies below are invented.
"""

import contextlib
import http.client
import io
import json
import os
import sqlite3
import stat
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import jpdb_keywords as jk  # noqa: E402

GLYPH = "待"
ENC = "%E5%BE%85"
COOKIE = "sid=synthetic0123; theme=dark"


class NoNetwork:
    def __init__(self, *a, **k):
        raise AssertionError("network used in tests")


def setUpModule():
    global _real
    _real = http.client.HTTPSConnection
    http.client.HTTPSConnection = NoNetwork


def tearDownModule():
    http.client.HTTPSConnection = _real


def page(keyword="synthetic-wait", components=(("彳", "synthetic-step"), ("寺", "synthetic-temple")),
         nav='<a href="/settings">Settings</a><a href="/logout">Logout</a>', extra="", glyph=GLYPH,
         ident="title"):
    items = "".join(
        f'<div><div class="spelling"><a class="plain" href="/kanji/{g}#a">{g}</a></div>'
        f'<div class="description">{d}</div></div>' for g, d in (components or ()))
    comp = (f'<div class="subsection-composed-of-kanji"><h6 class="subsection-label">Composed of</h6>'
            f'<div class="subsection">{items}</div></div>') if components is not None else ""
    head = {"title": f"<title>{glyph} – synthetic</title>",
            "canonical": f'<title>x</title><link rel="canonical" href="https://jpdb.io{jk.kanji_path(glyph)}">',
            "none": "<title>x</title>"}[ident]
    return (f"<!DOCTYPE html><html><head>{head}<script>var x='<b>';</script></head><body>"
            f'<div class="nav">{nav}</div><div class="kanji">'
            f'<h6 class="subsection-label">Keyword</h6><div class="subsection">{keyword}</div>'
            f"{comp}{extra}</div></body></html>")


def capture(url=f"https://jpdb.io/kanji/{ENC}", cookie_opt=f"-b '{COOKIE}'", extra=""):
    return (f"curl '{url}' \\\n  -H 'accept: text/html' \\\n  {cookie_opt} \\\n"
            f"  -H 'user-agent: Synthetic/1.0' {extra}\\\n  --compressed\n")


def make_db(path, schema="8"):
    c = sqlite3.connect(path)
    c.executescript("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);"
                    "CREATE TABLE kanji (ch TEXT PRIMARY KEY, meanings TEXT);")
    c.execute("INSERT INTO meta VALUES ('schema_version', ?)", (schema,))
    c.executemany("INSERT INTO kanji VALUES (?, ?)", [
        ("待", json.dumps(["wait", "depend on"])),
        ("寺", json.dumps(["Buddhist temple"])),
        ("彳", json.dumps(["", "step"])),
        ("小", json.dumps(["little", "small"])),
    ])
    c.commit()
    c.close()


class FakeResp:
    def __init__(self, status=200, body=b"", headers=None):
        self.status, self.body = status, body
        self.headers = {"content-type": "text/html; charset=utf-8", **(headers or {})}

    def getheader(self, name, default=None):
        return self.headers.get(name.lower(), default)

    def read(self, n):
        return self.body[:n]


class FakeSock:
    def getpeercert(self):
        return {"subject": ((("commonName", "jpdb.io"),),)}


class FakeConn:
    """Stand-in for HTTPSConnection. `connect_exc` fails the handshake; `request_exc` /
    `response_exc` fail after it. A request without a connected socket is an error,
    like http.client with auto_open=0."""

    def __init__(self, resp, connect_exc=None, request_exc=None, response_exc=None):
        self.resp, self.requests, self.connects = resp, [], 0
        self.connect_exc, self.request_exc, self.response_exc = connect_exc, request_exc, response_exc
        self.sock, self.auto_open = None, 1

    def connect(self):
        self.connects += 1
        if self.connect_exc is not None:
            raise self.connect_exc
        self.sock = FakeSock()

    def request(self, method, path, headers):
        if self.sock is None:
            raise AssertionError("implicit reconnect")
        self.requests.append((method, path, dict(headers)))
        if self.request_exc is not None:
            raise self.request_exc

    def getresponse(self):
        if self.response_exc is not None:
            raise self.response_exc
        return self.resp

    def close(self):
        pass


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.db = self.root / "lexicon.sqlite"
        make_db(self.db)
        self.state = self.root / "state"
        self.cap = self.root / "req.txt"
        self.cap.write_text(capture())

    def tearDown(self):
        self.tmp.cleanup()

    def write_page(self, text, name="page.html"):
        p = self.root / name
        p.write_text(text)
        return p

    def run_cli(self, *argv, conn_factory=None):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                code = jk.run(list(argv), conn_factory)
            except jk.Fail as f:
                code, out_err = 1, f.code
                err.write(out_err)
        return code, out.getvalue(), err.getvalue()

    def replay(self, text, glyph=GLYPH):
        return self.run_cli("replay", "--glyph", glyph, "--page", str(self.write_page(text)),
                            "--state-dir", str(self.state), "--db", str(self.db))

    def load(self):
        return json.loads((self.state / "state.json").read_text())


class CaptureTests(Base):
    def parse(self, text):
        return jk.parse_capture_text(text)

    def test_chrome_and_firefox_flavors(self):
        self.assertEqual(self.parse(capture()), (GLYPH, COOKIE))
        self.assertEqual(self.parse(capture(cookie_opt=f"-H 'Cookie: {COOKIE}'")), (GLYPH, COOKIE))
        self.assertEqual(self.parse(capture(url=f"https://jpdb.io/kanji/{GLYPH}", extra="-X GET ")), (GLYPH, COOKIE))

    def test_fail_closed(self):
        bad = {
            "capture-cookie": [capture(cookie_opt=""),
                               capture(extra=f"-H 'cookie: {COOKIE}' "),
                               capture(cookie_opt="-b 'theme=dark'"),
                               capture(cookie_opt="-b 'sid=a; sid=b'"),
                               capture(cookie_opt="-b cookies.txt")],
            "capture-method": [capture(extra="-X POST "), capture(extra="--data-raw 'x=1' "), capture(extra="-I ")],
            "capture-url": [capture(url="https://jpdb.io/kanji/%E5%BE%85?x=1"),
                            capture(url="http://jpdb.io/kanji/%E5%BE%85"),
                            capture(url="https://evil.example/kanji/%E5%BE%85"),
                            capture(url="https://jpdb.io/vocabulary/1/x"),
                            capture(url="https://jpdb.io/kanji/%E5%BE%85%E5%BE%85"),
                            capture(url="https://jpdb.io/kanji/a"),
                            capture(url="https://jpdb.io/kanji/%E5%BE%85#a")],
            "capture-shape": [capture(extra="--unknown-flag "), "wget https://jpdb.io/kanji/x",
                              capture(cookie_opt="-b $'sid=x'"), capture() + "curl https://jpdb.io/\n",
                              "curl 'unterminated"],
        }
        for code, texts in bad.items():
            for t in texts:
                with self.subTest(code=code, t=t[:60]):
                    with self.assertRaises(jk.Fail) as cm:
                        self.parse(t)
                    self.assertEqual(cm.exception.code, code)

    def test_never_executes_or_prints(self):
        self.cap.write_text(capture(extra="-H 'x: $(touch pwned)' "))
        code, out, err = self.run_cli("check-capture", "--capture", str(self.cap))
        self.assertEqual(code, 0)
        self.assertFalse((Path.cwd() / "pwned").exists())
        self.assertNotIn("synthetic0123", out + err)
        self.assertIn("U+5F85", out)


class PageTests(Base):
    def test_positive(self):
        self.assertEqual(jk.parse_page(page(), GLYPH), [
            (GLYPH, "synthetic-wait", "head"), ("彳", "synthetic-step", "component"),
            ("寺", "synthetic-temple", "component")])
        self.assertEqual(jk.parse_page(page(components=None), GLYPH), [(GLYPH, "synthetic-wait", "head")])
        # Entities decode; whitespace collapses; buttons are not label text.
        p = page(keyword="  synthetic &amp; wait <button>Edit</button>\n")
        self.assertEqual(jk.parse_page(p, GLYPH)[0][1], "synthetic & wait")

    def test_negative(self):
        cases = {
            "auth-unproven": [page(nav='<a href="/login">Login</a>'), page(nav=""),
                              page(nav='<a href="/settings">S</a><a href="/login">L</a>')],
            "page-shape": [page().replace("Keyword", "Keywords"),
                           page(extra='<h6 class="subsection-label">Keyword</h6><div>x</div>'),
                           page(components=())],
            "label-invalid": [page(keyword=""), page(keyword="bad\u0007label"), page(keyword="x" * 201),
                              page(components=(("寺", "  "),))],
            "label-conflict": [page(components=(("寺", "a"), ("寺", "b"))),
                               page(keyword="a", components=((GLYPH, "b"),))],
            "component-glyph": [page(components=(("寺寺", "a"),)), page(components=(("<img src=x>", "a"),))],
        }
        for code, pages in cases.items():
            for p in pages:
                with self.subTest(code=code):
                    with self.assertRaises(jk.Fail) as cm:
                        jk.parse_page(p, GLYPH)
                    self.assertEqual(cm.exception.code, code)

    def test_structure_report_is_sanitized(self):
        custom = page(keyword="secret-label-xyz", extra='<div class="user-secret-class"><custom-tag id="me">t</custom-tag></div>')
        text = "\n".join(jk.structure_report(custom))
        self.assertNotIn("user-secret-class", text)
        self.assertNotIn("custom-tag", text)
        self.assertIn("x=1", text)
        # Every outline token is built from the fixed allowlists.
        for line in text.splitlines():
            if line.startswith("    "):
                for part in line.strip().split("."):
                    self.assertTrue(part in jk.TAG_ALLOW or part in jk.CLASS_ALLOW or part == "#text"
                                    or part == "x" or part.startswith("x"), part)
        self.assertNotIn("secret-label-xyz", text)
        self.assertNotIn("synthetic", text)
        self.assertIn("auth: login=0 settings=1 logout=1", text)
        self.assertIn("'Keyword'=1", text)


class StateTests(Base):
    def test_replay_commit_export_and_idempotence(self):
        code, out, err = self.replay(page())
        self.assertEqual(code, 0, err)
        self.assertIn("observed=3 differences=3 changed=1 checked_total=1 differences_total=3", out)
        s = self.load()
        self.assertEqual(set(s["checked"]), {GLYPH})
        self.assertEqual(s["differences"]["彳"], {"jpdb": "synthetic-step", "kanjidic": "step"})
        for name in ("state.json", "differences.tsv", "lock"):
            self.assertEqual(stat.S_IMODE((self.state / name).stat().st_mode), 0o600, name)
        self.assertEqual(stat.S_IMODE(self.state.stat().st_mode), 0o700)
        tsv = (self.state / "differences.tsv").read_bytes()
        self.assertEqual(tsv.decode().splitlines()[0], "glyph\tjpdb\tkanjidic")
        # Unchanged replay leaves files untouched.
        before = {n: (self.state / n).stat().st_ino for n in ("state.json", "differences.tsv")}
        code, out, _ = self.replay(page())
        self.assertIn("changed=0", out)
        self.assertEqual(before, {n: (self.state / n).stat().st_ino for n in before})
        # Offline export regenerates identical TSV from committed state alone.
        (self.state / "differences.tsv").unlink()
        code, out, _ = self.run_cli("export", "--state-dir", str(self.state))
        self.assertEqual((code, out.strip()), (0, "checked_total=1 differences_total=3"))
        self.assertEqual((self.state / "differences.tsv").read_bytes(), tsv)

    def test_equal_labels_record_check_and_clear_differences(self):
        self.replay(page())
        code, out, _ = self.replay(page(keyword="wait", components=(("寺", "Buddhist temple"),)))
        s = self.load()
        self.assertEqual(set(s["checked"]), {GLYPH})
        self.assertEqual(set(s["differences"]), {"彳"}, "unobserved 彳 preserved, matching ones cleared")
        # A component is never marked checked; an equal page still records the requested glyph.
        self.assertNotIn("寺", s["checked"])
        code, out, _ = self.replay(page(keyword="little", components=None, glyph="小"), glyph="小")
        self.assertIn("differences=0 changed=1 checked_total=2", out)

    def test_preserves_unrelated_and_rejects_bad_state(self):
        self.replay(page())
        s = self.load()
        s["differences"]["小"] = {"jpdb": "other", "kanjidic": "little"}
        s["known"]["小"] = {"jpdb": "other"}
        (self.state / "state.json").write_text(json.dumps(s))
        self.replay(page(keyword="synthetic-wait-2"))
        s2 = self.load()
        self.assertEqual(s2["differences"]["小"], {"jpdb": "other", "kanjidic": "little"})
        self.assertEqual(s2["differences"][GLYPH]["jpdb"], "synthetic-wait-2")
        (self.state / "state.json").write_text('{"format": "x"}')
        before = (self.state / "state.json").read_bytes()
        code, _, err = self.replay(page(keyword="z"))
        self.assertEqual((code, err), (1, "state-invalid"))
        self.assertEqual((self.state / "state.json").read_bytes(), before)

    def test_failed_parse_writes_nothing(self):
        code, _, err = self.replay(page(nav=""))
        self.assertEqual((code, err), (1, "auth-unproven"))
        self.assertFalse(self.state.exists())

    def test_unsafe_state_paths(self):
        real = self.root / "real"
        real.mkdir(mode=0o700)
        link = self.root / "link"
        link.symlink_to(real)
        loose = self.root / "loose"
        loose.mkdir(mode=0o755)
        loose.chmod(0o755)
        inside = jk.CHECKOUT / "tools" / "state-should-not-exist"
        for d, code in ((link, "state-dir-unsafe"), (loose, "state-dir-unsafe"), (inside, "state-dir-unsafe")):
            with self.subTest(d=d.name):
                r = self.run_cli("replay", "--glyph", GLYPH, "--page", str(self.write_page(page())),
                                 "--state-dir", str(d), "--db", str(self.db))
                self.assertEqual(r[0], 1)
                self.assertEqual(r[2], code)
        self.assertFalse(inside.exists())
        # Symlinked or loose state file is refused.
        self.replay(page())
        (self.state / "state.json").chmod(0o644)
        self.assertEqual(self.replay(page(keyword="q"))[2], "state-file-unsafe")
        (self.state / "state.json").chmod(0o600)
        os.replace(self.state / "state.json", self.root / "elsewhere.json")
        (self.state / "state.json").symlink_to(self.root / "elsewhere.json")
        self.assertEqual(self.replay(page(keyword="q"))[2], "state-file-unsafe")

    def test_lock_serializes_writers(self):
        self.replay(page())
        sd = jk.StateDir(str(self.state), create=False)
        try:
            sd.lock()
            self.assertEqual(self.replay(page(keyword="q"))[2], "state-locked")
        finally:
            sd.close()

    def test_schema_must_match(self):
        other = self.root / "old.sqlite"
        make_db(other, schema="7")
        r = self.run_cli("replay", "--glyph", GLYPH, "--page", str(self.write_page(page())),
                         "--state-dir", str(self.state), "--db", str(other))
        self.assertEqual(r[2], "db-schema")

    def test_schema_constant_matches_importer(self):
        lib = (jk.CHECKOUT / "src" / "lib.rs").read_text()
        self.assertIn(f'pub const SCHEMA_VERSION: &str = "{jk.SCHEMA_VERSION}";', lib)


class TlsTests(Base):
    def test_no_ca_fails_before_network(self):
        real_default, real_paths = jk.ssl.create_default_context, jk.ssl.get_default_verify_paths

        class Empty:
            def get_ca_certs(self):
                return []

            def load_verify_locations(self, cafile=None):
                raise jk.ssl.SSLError("no")
        jk.ssl.create_default_context = lambda: Empty()
        jk.ssl.get_default_verify_paths = lambda: real_paths()._replace(capath=str(self.root))
        try:
            with self.assertRaises(jk.Fail) as cm:
                jk.tls_context(bundles=(str(self.db),))
            self.assertEqual(cm.exception.code, "tls-no-ca")
            # fetch_page with the real transport stops there too (NoNetwork would raise otherwise).
            with self.assertRaises(jk.Fail) as cm:
                jk.fetch_page("彼", "sid=x")
            self.assertEqual(cm.exception.code, "tls-no-ca")
        finally:
            jk.ssl.create_default_context, jk.ssl.get_default_verify_paths = real_default, real_paths

    def test_real_system_context_has_trust_anchors(self):
        self.assertTrue(jk.tls_context().get_ca_certs())


class LiveTests(Base):
    def live(self, resp, glyph=GLYPH, flag=True):
        conn = FakeConn(resp)
        argv = ["live", "--glyph", glyph, "--capture", str(self.cap), "--state-dir", str(self.state),
                "--db", str(self.db)] + (["--live"] if flag else [])
        return self.run_cli(*argv, conn_factory=lambda: conn), conn

    def test_single_canonical_request(self):
        (code, out, err), conn = self.live(FakeResp(body=page().encode()))
        self.assertEqual(code, 0, err)
        self.assertEqual(len(conn.requests), 1)
        method, path, headers = conn.requests[0]
        self.assertEqual((method, path), ("GET", f"/kanji/{ENC}"))
        self.assertEqual(headers["Cookie"], COOKIE)
        self.assertNotIn("user-agent: Synthetic", json.dumps(headers))
        self.assertNotIn("synthetic0123", out + err)
        self.assertIn("observed=3", out)

    def test_no_request_or_write_on_preflight_failures(self):
        for kwargs, code in (({"flag": False}, "live-flag-required"), ({"glyph": "小"}, "glyph-mismatch")):
            (r, conn) = self.live(FakeResp(body=page().encode()), **kwargs)
            self.assertEqual((r[2], conn.requests), (code, []))
        self.cap.write_text(capture(cookie_opt=""))
        (r, conn) = self.live(FakeResp(body=page().encode()))
        self.assertEqual((r[2], conn.requests), ("capture-cookie", []))
        self.assertFalse(self.state.exists())

    def test_checked_glyph_skips_capture_and_transport(self):
        (r, conn) = self.live(FakeResp(body=page().encode()))
        self.assertEqual((r[0], len(conn.requests)), (0, 1))
        snapshot = {n: (self.state / n).read_bytes() for n in ("state.json", "differences.tsv", "lock")}
        # Second live run: no capture needed (even missing/bad), transport never built.
        for cap in (None, "garbage"):
            if cap is None:
                self.cap.unlink(missing_ok=True)
            else:
                self.cap.write_text(cap)
            built = []
            argv = ["live", "--live", "--glyph", GLYPH, "--capture", str(self.cap), "--state-dir", str(self.state),
                    "--db", str(self.db)]
            code, out, err = self.run_cli(*argv, conn_factory=lambda: built.append(1))
            self.assertEqual((code, err, built), (0, "", []))
            self.assertEqual(out.strip(), "already_checked=1 checked_total=1 differences_total=3")
        self.assertEqual(snapshot, {n: (self.state / n).read_bytes() for n in snapshot})

    def test_unchecked_glyph_with_bad_state_or_held_lock_never_requests(self):
        self.replay(page(keyword="little", components=None, glyph="小"), glyph="小")
        sd = jk.StateDir(str(self.state), create=False)
        try:
            sd.lock()
            (r, conn) = self.live(FakeResp(body=page().encode()))
            self.assertEqual((r[2], conn.requests), ("state-locked", []))
        finally:
            sd.close()
        (self.state / "state.json").write_text("{}")
        before = (self.state / "state.json").read_bytes()
        (r, conn) = self.live(FakeResp(body=page().encode()))
        self.assertEqual((r[2], conn.requests), ("state-invalid", []))
        self.assertEqual((self.state / "state.json").read_bytes(), before)

    def pilot(self, resp, glyph="彼", cap=None):
        if cap is not None:
            self.cap.write_text(cap)
        conns = []

        def factory():
            c = FakeConn(resp)
            conns.append(c)
            return c
        argv = ["live", "--live", "--pilot-auth-only", "--glyph", glyph, "--capture", str(self.cap),
                "--state-dir", str(self.state), "--db", str(self.db)]
        return self.run_cli(*argv, conn_factory=factory), conns

    def test_pilot_sends_only_sid_to_fixed_target_once(self):
        cap = capture(url="https://jpdb.io/vocabulary/1234567/abc/defg?lang=english#a",
                      cookie_opt="-b 'theme=dark; sid=synthetic0123; other=zz'",
                      extra="-H 'x-secret: keepme' -H 'referer: https://jpdb.io/elsewhere' ")
        (code, out, err), conns = self.pilot(FakeResp(body=page(components=None, glyph="彼").encode()), cap=cap)
        self.assertEqual(code, 0, err)
        self.assertEqual(len(conns), 1)
        self.assertEqual(len(conns[0].requests), 1)
        method, path, headers = conns[0].requests[0]
        self.assertEqual((method, path), ("GET", "/kanji/%E5%BD%BC"))
        self.assertEqual(headers["Cookie"], "sid=synthetic0123")
        sent = json.dumps(headers)
        for leaked in ("theme", "other=zz", "keepme", "vocabulary", "lang=", "elsewhere", "1234567"):
            self.assertNotIn(leaked, sent)
        self.assertNotIn("synthetic0123", out + err)
        self.assertEqual(set(self.load()["checked"]), {"彼"})

    def test_pilot_fails_closed_before_network(self):
        resp = FakeResp(body=page().encode())
        cases = [
            ("pilot-glyph", "待", capture()),
            ("capture-url", "彼", capture(url="https://evil.example/kanji/%E5%BD%BC")),
            ("capture-url", "彼", capture(url="https://jpdb.io.evil/x")),
            ("capture-url", "彼", capture(url="https://user@jpdb.io/x")),
            ("capture-url", "彼", capture(url="https://jpdb.io:444/x")),
            ("capture-url", "彼", capture(url="http://jpdb.io/x")),
            ("capture-cookie", "彼", capture(cookie_opt="-b 'theme=dark'")),
            ("capture-cookie", "彼", capture(cookie_opt="")),
            ("capture-method", "彼", capture(extra="-X POST ")),
        ]
        for code, glyph, cap in cases:
            with self.subTest(code=code, cap=cap[:50]):
                (r, conns) = self.pilot(resp, glyph=glyph, cap=cap)
                self.assertEqual((r[0], r[2], conns), (1, code, []))
        self.assertFalse(self.state.exists())

    def test_pilot_failure_single_attempt_no_write(self):
        for resp, code in ((FakeResp(302, headers={"location": "/login"}), "http-status"),
                           (FakeResp(body=page(nav='<a href="/login">x</a>').encode()), "auth-unproven"),
                           (FakeResp(body=page(glyph="彼").replace("Keyword", "Other").encode()), "page-shape")):
            with self.subTest(code=code):
                cap = capture(url="https://jpdb.io/vocabulary/1/a/b?lang=english#a")
                (r, conns) = self.pilot(resp, cap=cap)
                self.assertEqual(r[2], code)
                self.assertEqual(sum(len(c.requests) for c in conns), 1)
                self.assertFalse(self.state.exists())
                self.assertNotIn("synthetic", r[1])

    def test_bad_responses_write_nothing(self):
        for resp, code in ((FakeResp(302, headers={"location": "/login"}), "http-status"),
                           (FakeResp(403), "http-status"),
                           (FakeResp(body=b"{}", headers={"content-type": "application/json"}), "http-content-type"),
                           (FakeResp(body=b"x" * (jk.MAX_PAGE_BYTES + 1)), "http-too-large"),
                           (FakeResp(body=page(nav='<a href="/login">x</a>').encode()), "auth-unproven")):
            with self.subTest(code=code):
                (r, conn) = self.live(resp)
                self.assertEqual(r[2], code)
                self.assertEqual(len(conn.requests), 1)
                self.assertFalse(self.state.exists())
                self.assertNotIn("synthetic", r[1])


class FakeClock:
    def __init__(self, start=1_800_000_000.0):
        self.wall, self.mono, self.sleeps = start, 1000.0, []

    def time(self):
        return self.wall

    def monotonic(self):
        return self.mono

    def sleep(self, s):
        self.sleeps.append(s)
        self.wall += s
        self.mono += s


def batch_db(path):
    """Synthetic lexicon: 10 glyphs with frequency ranks and KanjiVG direct components."""
    make_db(path)
    c = sqlite3.connect(path)
    c.executescript(
        "CREATE TABLE kanji_freq (ch TEXT PRIMARY KEY, score_rank INTEGER);"
        "CREATE TABLE kanjivg_group (ch TEXT, ord INTEGER, depth INTEGER, element TEXT);")
    glyphs = {"明": 10, "日": 1, "月": 2, "林": 30, "木": 5, "森": 40, "休": 50, "人": 3, "鬱": 4000, "丙": None}
    for g, r in glyphs.items():
        c.execute("INSERT OR IGNORE INTO kanji VALUES (?, ?)", (g, json.dumps([f"kd-{g}"])))
        if r is not None:
            c.execute("INSERT INTO kanji_freq VALUES (?, ?)", (g, r))
    comps = {"明": "日月", "林": "木木", "森": "木林", "休": "亻木", "鬱": "林缶"}
    for g, parts in comps.items():
        c.execute("INSERT INTO kanjivg_group VALUES (?, 0, 0, ?)", (g, g))
        for i, el in enumerate(parts, 1):
            c.execute("INSERT INTO kanjivg_group VALUES (?, ?, 1, ?)", (g, i, el))
    c.commit()
    c.close()


class BatchBase(Base):
    def setUp(self):
        super().setUp()
        self.db = self.root / "batch.sqlite"
        batch_db(self.db)
        self.cap.write_text(capture(url="https://jpdb.io/vocabulary/1/a/b?lang=english#a",
                                    cookie_opt="-b 'theme=dark; sid=synthetic0123'"))
        self.clock = FakeClock()
        self.conns = []

    def respond(self, fail_at=None, fail=None):
        """Factory serving a valid page for whatever glyph is requested."""
        def factory():
            test = self

            class Conn(FakeConn):
                def request(self, method, path, headers):
                    super().request(method, path, headers)
                    g = jk.urllib.parse.unquote(path[len("/kanji/"):])
                    test.clock.wall += 1
                    test.clock.mono += 1
                    if fail_at is not None and len(test.conns) == fail_at:
                        self.resp = fail
                    else:
                        self.resp = FakeResp(body=page(keyword=f"kw-{g}", components=None, glyph=g).encode())
            c = Conn(None)
            self.conns.append(c)
            return c
        return factory

    OP = ("--operation", "test-op", "--operation-limit", "100")

    def batch(self, *extra, factory=None, op=True):
        argv = ["batch", "--state-dir", str(self.state), "--db", str(self.db), *extra]
        if "--live" in extra and op:
            argv += [*self.OP, "--retain-dir", str(self.root / "retain")]
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                code = jk.run(argv, factory, self.clock)
            except jk.Fail as f:
                code = 1
                err.write(f.code)
        return code, out.getvalue(), err.getvalue()

    def requested(self):
        return [jk.urllib.parse.unquote(c.requests[0][1][len("/kanji/"):]) for c in self.conns]

class BatchTests(BatchBase):
    def test_offline_preview_is_coverage_first_and_touches_nothing(self):
        self.cap.unlink()
        code, out, err = self.batch("--limit", "5")
        self.assertEqual(code, 0, err)
        lines = out.splitlines()
        self.assertIn("candidates=14", lines[0])
        self.assertIn("planned=5", lines[1])
        order = [l.split()[1] for l in lines[2:]]
        # Greedy unseen gain (self + direct components), ties by local rank; slot 5 is rare.
        self.assertEqual(order, ["明", "森", "休", "鬱", "丙"])
        self.assertIn("rare", lines[2 + 4])
        self.assertFalse(self.state.exists())
        self.assertEqual(self.conns, [])

    def test_live_batch_spacing_checkpoints_and_resume(self):
        code, out, err = self.batch("--live", "--capture", str(self.cap), "--limit", "3", factory=self.respond())
        self.assertEqual(code, 0, err)
        self.assertIn("attempted=3 succeeded=3", out)
        self.assertEqual(self.clock.sleeps, [29.0, 29.0], "≥30 s between request starts")
        s = self.load()
        first = self.requested()
        self.assertEqual(set(s["checked"]), set(first))
        self.assertEqual((s["attempts"], s["progress"]["slots"]), ({}, 3))
        for g in first:
            self.assertEqual(s["known"][g], {"jpdb": f"kw-{g}"})
        for c in self.conns:
            self.assertEqual(c.requests[0][2]["Cookie"], "sid=synthetic0123")
        self.assertNotIn("synthetic0123", out + err)
        # Restart soon after: waits out the persisted cooldown; never re-requests checked glyphs.
        self.clock.wall += 10
        self.clock.sleeps.clear()
        code, out, err = self.batch("--live", "--capture", str(self.cap), "--limit", "2", factory=self.respond())
        self.assertEqual(code, 0, err)
        self.assertAlmostEqual(self.clock.sleeps[0], 19.0)
        self.assertEqual(len(set(self.requested())), 5)
        self.assertEqual(self.load()["progress"]["slots"], 5)
        # Fifth slot overall went to a rare/unranked glyph.
        self.assertIn(self.requested()[4], ("鬱", "丙"))
        tsv = (self.state / "differences.tsv").read_bytes()
        (self.state / "differences.tsv").unlink()
        self.assertEqual(self.run_cli("export", "--state-dir", str(self.state))[0], 0)
        self.assertEqual((self.state / "differences.tsv").read_bytes(), tsv)

    def test_failure_halts_keeps_unresolved_and_never_retries(self):
        code, out, err = self.batch("--live", "--capture", str(self.cap), "--limit", "5",
                                    factory=self.respond(fail_at=2, fail=FakeResp(403)))
        self.assertEqual((code, err), (1, "http-status"))
        self.assertIn("attempted=2 succeeded=1", out)
        self.assertEqual(len(self.conns), 2)
        s = self.load()
        failed = self.requested()[1]
        self.assertEqual(set(s["attempts"]), {failed})
        self.assertNotIn(failed, s["checked"])
        # Next run (preview and live) skips both the checked and the unresolved glyph.
        self.conns.clear()
        self.batch("--live", "--capture", str(self.cap), "--limit", "3", factory=self.respond())
        self.assertNotIn(failed, self.requested())
        self.assertEqual(set(self.load()["attempts"]), {failed})

    def test_parse_failure_and_auth_failure_halt(self):
        bad = FakeResp(body=page(nav='<a href="/login">x</a>').encode())
        code, out, err = self.batch("--live", "--capture", str(self.cap), "--limit", "4",
                                    factory=self.respond(fail_at=1, fail=bad))
        self.assertEqual((code, err, len(self.conns)), (1, "auth-unproven", 1))
        self.assertEqual(self.load()["checked"], {})
        self.assertEqual(len(self.load()["attempts"]), 1)

    def test_attempt_is_durable_before_request_and_write_failure_blocks_network(self):
        seen = []
        test = self

        def factory():
            seen.append(json.loads((test.state / "state.json").read_text())["attempts"].copy())
            return self.respond()()
        self.batch("--live", "--capture", str(self.cap), "--limit", "2", factory=factory)
        self.assertEqual([len(a) for a in seen], [1, 1])
        self.conns.clear()
        real = jk.StateDir.replace

        def broken(self_, name, data):
            raise OSError("disk full")
        jk.StateDir.replace = broken
        try:
            code, out, err = self.batch("--live", "--capture", str(self.cap), "--limit", "2", factory=self.respond())
        finally:
            jk.StateDir.replace = real
        self.assertEqual(self.conns, [])
        self.assertEqual((code, err), (1, "state-write"))

    def test_limits_capture_and_lock(self):
        self.assertEqual(self.batch("--limit", "26")[2], "batch-limit")
        self.assertEqual(self.batch("--limit", "0")[2], "batch-limit")
        self.assertEqual(self.batch("--live")[2], "capture-required")
        self.cap.write_text(capture(cookie_opt="-b 'theme=dark'"))
        self.assertEqual(self.batch("--live", "--capture", str(self.cap), factory=self.respond())[2], "capture-cookie")
        self.assertEqual(self.conns, [])
        self.assertFalse(self.state.exists())
        self.cap.write_text(capture(cookie_opt="-b 'sid=synthetic0123'"))
        self.batch("--live", "--capture", str(self.cap), "--limit", "1", factory=self.respond())
        sd = jk.StateDir(str(self.state), create=False)
        try:
            sd.lock()
            self.conns.clear()
            self.assertEqual(self.batch("--live", "--capture", str(self.cap), factory=self.respond())[2], "state-locked")
            self.assertEqual(self.conns, [])
        finally:
            sd.close()

    def test_v1_migration(self):
        self.state.mkdir(mode=0o700)
        self.state.chmod(0o700)
        v1 = {"format": "jpdbalt-keywords", "version": 1, "checked": {"彼": {"at": "2026-11-29T10:14:00Z"}},
              "differences": {"彼": {"jpdb": "he", "kanjidic": "he"}, "皮": {"jpdb": "skin-x", "kanjidic": "pelt"}}}
        v1["differences"].pop("彼")
        f = self.state / "state.json"
        f.write_text(json.dumps(v1))
        f.chmod(0o600)
        code, out, _ = self.batch("--limit", "3")
        self.assertIn("known=2 checked=1 unresolved=0", out)
        self.batch("--live", "--capture", str(self.cap), "--limit", "1", factory=self.respond())
        s = self.load()
        self.assertEqual(s["version"], 3)
        self.assertEqual(s["known"]["彼"], {"jpdb": None})
        self.assertEqual(s["known"]["皮"], {"jpdb": "skin-x"})
        self.assertNotIn("彼", self.requested())


class MarkedKeywordTests(Base):
    """Regression for the a40 diagnosis: the Keyword label carried a "*" marker span
    and an icon-only edit link (shape mirrors the observed page; text is synthetic)."""

    MARKED = ('<h6 class="subsection-label">Keyword<span>*</span><a href="/edit-x">'
              '<svg class="icon"><path d="M0"/></svg></a></h6>')

    def test_marked_keyword_parses(self):
        p = page(keyword="synthetic-wait").replace('<h6 class="subsection-label">Keyword</h6>', self.MARKED)
        self.assertEqual(jk.parse_page(p, GLYPH)[0], (GLYPH, "synthetic-wait", "head"))

    def test_other_label_decorations_still_rejected(self):
        for deco in ("<span>**</span>", "<span>*</span><span>*</span>", "<span>x</span>", "<a href='/a'>edit</a>",
                     "<b>*</b>", "<span><i>*</i></span>"):
            with self.subTest(deco=deco):
                p = page().replace('<h6 class="subsection-label">Keyword</h6>',
                                   f'<h6 class="subsection-label">Keyword{deco}</h6>')
                with self.assertRaises(jk.Fail) as cm:
                    jk.parse_page(p, GLYPH)
                self.assertEqual(cm.exception.code, "page-shape")
        p = page().replace('<h6 class="subsection-label">Keyword</h6>', '<h6 class="subsection-label">Keywords<span>*</span></h6>')
        with self.assertRaises(jk.Fail):
            jk.parse_page(p, GLYPH)


class PrivateUseComponentTests(Base):
    """Regression for the second a40 stop: a "Composed of" item whose spelling is one
    private-use character (JPDB's own component glyph) is skipped, not recorded."""

    def test_private_use_component_skipped(self):
        p = page(components=(("彳", "synthetic-step"), ("\ue123", "synthetic-pua"), ("寺", "synthetic-temple")))
        self.assertEqual([g for g, _, _ in jk.parse_page(p, GLYPH)], [GLYPH, "彳", "寺"])

    def test_other_invalid_components_still_rejected(self):
        for g in ("\ue123\ue124", "\u200b", " ", "\x07"):
            with self.subTest(g=repr(g)):
                with self.assertRaises(jk.Fail):
                    jk.parse_page(page(components=((g, "x"),)), GLYPH)


class OperationTests(BatchBase):
    """a40: operation-wide budget, durable reservations, diagnostic re-fetch, retained
    responses bound to reservation + glyph + sha256, offline reconcile."""

    def setUp(self):
        super().setUp()
        self.retain = self.root / "retain"

    def state_with_unresolved(self, g="休"):
        self.state.mkdir(mode=0o700)
        self.state.chmod(0o700)
        s = jk.empty_state()
        s["version"] = 2
        del s["skipped"], s["operations"]
        s["attempts"][g] = {"at": "2026-11-29T14:00:00Z"}
        s["last_attempt_at"] = jk.fmt_time(self.clock.time() - 5)
        s["progress"]["slots"] = 3
        f = self.state / "state.json"
        f.write_text(json.dumps(s))
        f.chmod(0o600)

    def op_args(self, limit="100"):
        return ["--operation", "test-op", "--operation-limit", limit, "--retain-dir", str(self.retain)]

    def diagnose(self, g="休", factory=None, limit="100"):
        argv = ["diagnose", "--live", "--glyph", g, "--capture", str(self.cap), "--state-dir", str(self.state),
                "--db", str(self.db), *self.op_args(limit)]
        return self._run(argv, factory)

    def reconcile(self, g="休", *extra):
        argv = ["reconcile", "--glyph", g, "--state-dir", str(self.state), "--db", str(self.db),
                "--operation", "test-op", "--retain-dir", str(self.retain), *extra]
        return self._run(argv, None)

    def _run(self, argv, factory):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                code = jk.run(argv, factory, self.clock)
            except jk.Fail as f:
                code = 1
                err.write(f.code)
        return code, out.getvalue(), err.getvalue()

    def serve(self, body):
        def factory():
            c = FakeConn(FakeResp(body=body.encode()))
            self.conns.append(c)
            return c
        return factory

    def test_budget_is_operation_wide_and_counts_failures(self):
        code, out, err = self.batch("--live", "--capture", str(self.cap), "--limit", "3",
                                    factory=self.respond(fail_at=2, fail=FakeResp(500)), op=False)
        self.assertEqual(err, "operation-required")
        self.assertEqual(self.conns, [])
        argv = ("--live", "--capture", str(self.cap), "--limit", "3")
        self._run(["batch", "--state-dir", str(self.state), "--db", str(self.db), *argv, *self.op_args("4")],
                  self.respond(fail_at=2, fail=FakeResp(500)))
        s = self.load()
        self.assertEqual(s["operations"]["test-op"], {"limit": 4, "used": 2, "diagnostic_used": False})
        self.conns.clear()
        r = self._run(["batch", "--state-dir", str(self.state), "--db", str(self.db), *argv, *self.op_args("4")],
                      self.respond())
        self.assertEqual((r[0], len(self.conns)), (0, 2))
        self.assertIn("budget_used=4 budget_limit=4", r[1])
        self.conns.clear()
        r = self._run(["batch", "--state-dir", str(self.state), "--db", str(self.db), *argv, *self.op_args("4")],
                      self.respond())
        self.assertEqual((r[2], self.conns), ("budget-exhausted", []))
        r = self._run(["batch", "--state-dir", str(self.state), "--db", str(self.db), *argv, *self.op_args("9")],
                      self.respond())
        self.assertEqual((r[2], self.conns), ("operation-mismatch", []))

    def test_interrupted_reservation_is_counted_and_never_reissued(self):
        def crash():
            raise KeyboardInterrupt
        with self.assertRaises(KeyboardInterrupt):
            jk.run(["batch", "--state-dir", str(self.state), "--db", str(self.db), "--live", "--capture",
                    str(self.cap), "--limit", "3", *self.op_args()], crash, self.clock)
        s = self.load()
        (g, att), = s["attempts"].items()
        self.assertEqual((att["operation"], s["operations"]["test-op"]["used"]), ("test-op", 1))
        self.batch("--live", "--capture", str(self.cap), "--limit", "2", factory=self.respond())
        self.assertNotIn(g, self.requested())
        self.assertEqual(self.load()["operations"]["test-op"]["used"], 3)

    def test_diagnostic_refetch_once_success(self):
        self.state_with_unresolved()
        code, out, err = self.diagnose(factory=self.serve(page(keyword="kw", components=None, glyph="休")))
        self.assertEqual(code, 0, err)
        self.assertEqual(self.clock.sleeps, [25.0], "spacing from persisted last attempt")
        self.assertEqual(self.conns[0].requests[0][1], jk.kanji_path("休"))
        self.assertEqual(self.conns[0].requests[0][2]["Cookie"], "sid=synthetic0123")
        s = self.load()
        self.assertIn("休", s["checked"])
        self.assertEqual(s["attempts"], {})
        self.assertEqual(s["operations"]["test-op"], {"limit": 100, "used": 1, "diagnostic_used": True})
        self.conns.clear()
        self.assertEqual(self.diagnose()[2], "diagnostic-target")
        self.assertEqual(self.conns, [])

    def test_diagnostic_variant_retained_bound_and_reconciled_offline(self):
        self.state_with_unresolved()
        variant = page(keyword="kw", components=None, glyph="休").replace("subsection-label", "variant-label")
        code, out, err = self.diagnose(factory=self.serve(variant))
        self.assertEqual((code, err), (1, "page-shape"))
        self.assertNotIn("kw", out)
        s = self.load()
        att = s["attempts"]["休"]
        self.assertEqual(att["operation"], "test-op")
        f = self.retain / f"{att['reservation']}.html"
        self.assertEqual(att["sha256"], jk.hashlib.sha256(f.read_bytes()).hexdigest())
        self.assertEqual(stat.S_IMODE(f.stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(self.retain.stat().st_mode), 0o700)
        self.assertTrue(s["operations"]["test-op"]["diagnostic_used"])
        # No second diagnostic, ever.
        self.conns.clear()
        self.assertEqual(self.diagnose()[2], "diagnostic-target")
        self.assertEqual(self.conns, [])
        # Unrepaired parser: reconcile still fails, nothing changes.
        self.assertEqual(self.reconcile()[2], "page-shape")
        self.assertTrue(f.exists())
        # "Repair" (here: parser that understands the variant) → offline checkpoint, file removed.
        real = jk.section_labels
        jk.section_labels = lambda root, label: [n for n in root.walk()
                                                 if "variant-label" in n.classes and n.text() == label]
        try:
            code, out, err = self.reconcile()
        finally:
            jk.section_labels = real
        self.assertEqual(code, 0, err)
        s = self.load()
        self.assertIn("休", s["checked"])
        self.assertEqual((s["attempts"], f.exists()), ({}, False))
        self.assertEqual(s["known"]["休"], {"jpdb": "kw"})

    def test_reconcile_rejects_tampered_spoofed_and_unbound(self):
        self.state_with_unresolved()
        self.assertEqual(self.reconcile()[2], "retain-binding", "original attempt has no retained response")
        spoof = page(keyword="kw", components=None, glyph="人").replace("subsection-label", "variant-label")
        self.diagnose(factory=self.serve(spoof))
        att = self.load()["attempts"]["休"]
        f = self.retain / f"{att['reservation']}.html"
        # Identity of another glyph is rejected even with a repaired parser.
        real = jk.section_labels
        jk.section_labels = lambda root, label: [n for n in root.walk()
                                                 if "variant-label" in n.classes and n.text() == label]
        try:
            self.assertEqual(self.reconcile()[2], "identity-unproven")
            self.assertEqual(self.reconcile("人")[2], "retain-binding")
            data = f.read_bytes()
            f.write_bytes(data.replace(b"\xe4\xba\xba", "休".encode()))
            self.assertEqual(self.reconcile()[2], "retain-binding", "content hash mismatch")
        finally:
            jk.section_labels = real
        self.assertIn("休", self.load()["attempts"])

    def test_identity_required_on_live_pages(self):
        body = page(keyword="kw", components=None, glyph="人")  # another glyph's page
        code, out, err = self.batch("--live", "--capture", str(self.cap), "--limit", "1",
                                    factory=self.respond(fail_at=1, fail=FakeResp(body=body.encode())))
        self.assertEqual(err, "identity-unproven")
        att = next(iter(self.load()["attempts"].values()))
        self.assertIn("sha256", att, "first variant response retained for offline diagnosis")
        self.assertEqual(jk.parse_page(page(glyph="待", ident="canonical"), "待")[0][0], "待")
        with self.assertRaises(jk.Fail) as cm:
            jk.parse_page(page(glyph="待", ident="none"), "待")
        self.assertEqual(cm.exception.code, "identity-unproven")

    def test_skip_absent_only_when_proven(self):
        self.state_with_unresolved()
        no_kw = page(keyword="kw", components=None, glyph="休").replace(">Keyword<", ">Other<")
        self.diagnose(factory=self.serve(no_kw))
        code, out, err = self.reconcile("休", "--skip-absent")
        self.assertEqual(code, 0, err)
        s = self.load()
        self.assertEqual(s["skipped"]["休"]["reason"], "keyword-absent")
        self.assertNotIn("休", s["checked"])
        self.assertNotIn("休", [p["glyph"] for p in jk.plan_batch(s, jk.load_candidates(sqlite3.connect(self.db)), 25)])


class TransientTests(BatchBase):
    """a41 rev 2: only a post-handshake timeout or reset is tolerated."""

    def script(self, *behaviours):
        """One behaviour per connection: "ok", ("connect", exc), ("response", exc), or a FakeResp."""
        self.starts, self.kinds = [], []
        test = self
        seq = iter(behaviours)

        def factory():
            b = next(seq)
            test.starts.append(test.clock.monotonic())
            test.kinds.append(b if isinstance(b, str) else (b[0] if isinstance(b, tuple) else "resp"))

            class Conn(FakeConn):
                def request(self, method, path, headers):
                    super().request(method, path, headers)
                    if b == "ok":
                        g = jk.urllib.parse.unquote(path[len("/kanji/"):])
                        self.resp = FakeResp(body=page(keyword=f"kw-{g}", components=None, glyph=g).encode())
                    elif isinstance(b, FakeResp):
                        self.resp = b
            kw = {}
            if isinstance(b, tuple):
                kw = {"connect": {"connect_exc": b[1]}, "response": {"response_exc": b[1]}}[b[0]]
            c = Conn(None, **kw)
            test.conns.append(c)
            return c
        return factory

    def tolerant(self, *extra, factory):
        return self.batch("--live", "--capture", str(self.cap), "--tolerate-transient", *extra, factory=factory)

    def test_classification(self):
        cases = [
            (FakeConn(FakeResp(), connect_exc=TimeoutError()), "network-connect-timeout"),
            (FakeConn(FakeResp(), connect_exc=jk.socket.timeout()), "network-connect-timeout"),
            (FakeConn(FakeResp(), connect_exc=ConnectionResetError()), "network-connect-reset"),
            (FakeConn(FakeResp(), connect_exc=jk.ssl.SSLError()), "network-connect"),
            (FakeConn(FakeResp(), connect_exc=jk.ssl.SSLEOFError()), "network-connect"),
            (FakeConn(FakeResp(), connect_exc=jk.ssl.SSLZeroReturnError()), "network-connect"),
            (FakeConn(FakeResp(), connect_exc=jk.ssl.CertificateError()), "network-connect"),
            (FakeConn(FakeResp(), connect_exc=ConnectionAbortedError()), "network-connect"),
            (FakeConn(FakeResp(), connect_exc=OSError()), "network-connect"),
            (FakeConn(FakeResp(), connect_exc=jk.ssl.SSLCertVerificationError()), "network-connect"),
            (FakeConn(FakeResp(), connect_exc=jk.socket.gaierror()), "network-connect"),
            (FakeConn(FakeResp(), connect_exc=ConnectionRefusedError()), "network-connect"),
            (FakeConn(FakeResp(), response_exc=TimeoutError()), "network-timeout"),
            (FakeConn(FakeResp(), response_exc=jk.socket.timeout()), "network-timeout"),
            (FakeConn(FakeResp(), request_exc=ConnectionResetError()), "network-reset"),
            (FakeConn(FakeResp(), response_exc=ConnectionResetError()), "network-reset"),
            (FakeConn(FakeResp(), response_exc=jk.http.client.RemoteDisconnected()), "network"),
            (FakeConn(FakeResp(), response_exc=jk.http.client.IncompleteRead(b"")), "network"),
            (FakeConn(FakeResp(), response_exc=jk.http.client.BadStatusLine("x")), "network"),
            (FakeConn(FakeResp(), response_exc=jk.ssl.SSLError()), "network"),
            (FakeConn(FakeResp(), response_exc=jk.ssl.SSLEOFError()), "network"),
            (FakeConn(FakeResp(), response_exc=BrokenPipeError()), "network"),
            (FakeConn(FakeResp(), response_exc=ConnectionAbortedError()), "network"),
            (FakeConn(FakeResp(), response_exc=OSError()), "network"),
        ]
        for conn, code in cases:
            with self.subTest(code=code, exc=type(conn.connect_exc or conn.request_exc or conn.response_exc).__name__):
                with self.assertRaises(jk.Fail) as cm:
                    jk.fetch_page("待", "sid=x", lambda: conn)
                self.assertEqual(cm.exception.code, code)
                self.assertEqual(conn.connects, 1, "no implicit reconnect")
                if code.startswith("network-connect"):
                    self.assertEqual(conn.requests, [], "nothing sent when setup failed")
                else:
                    self.assertEqual(conn.auto_open, 0)
        # Unverified handshake (no peer certificate) is fatal before any request.
        conn = FakeConn(FakeResp())
        conn.connect = lambda: setattr(conn, "sock", type("S", (), {"getpeercert": lambda self: {}})())
        with self.assertRaises(jk.Fail) as cm:
            jk.fetch_page("待", "sid=x", lambda: conn)
        self.assertEqual((cm.exception.code, conn.requests), ("network-connect", []))

    def test_tolerated_drops_spacing_streak_reset_no_repeats(self):
        f = self.script("ok", ("response", ConnectionResetError()), "ok", ("response", TimeoutError()),
                        ("response", TimeoutError()), "ok", "ok")
        code, out, err = self.tolerant("--limit", "7", factory=f)
        self.assertEqual(code, 0, err)
        self.assertIn("attempted=7 succeeded=4 new_differences=4 transient=3", out)
        s = self.load()
        self.assertEqual(len(s["attempts"]), 3)
        self.assertEqual(len(s["checked"]), 4)
        self.assertEqual(s["operations"]["test-op"]["used"], 7)
        got = self.requested()
        self.assertEqual(len(got), len(set(got)), "no glyph requested twice")
        for i in range(1, len(self.starts)):
            gap = self.starts[i] - self.starts[i - 1]
            self.assertGreaterEqual(gap, 60 if self.kinds[i - 1] == "response" else 30, (i, gap))

    def test_connect_drops_tolerated_like_post_connect_drops(self):
        f = self.script(("connect", TimeoutError()), "ok", ("connect", ConnectionResetError()),
                        ("response", TimeoutError()), "ok")
        code, out, err = self.tolerant("--limit", "5", factory=f)
        self.assertEqual(code, 0, err)
        self.assertIn("attempted=5 succeeded=2 new_differences=2 transient=3", out)
        s = self.load()
        self.assertEqual((len(s["attempts"]), s["operations"]["test-op"]["used"]), (3, 5))
        self.assertEqual([len(c.requests) for c in self.conns], [0, 1, 0, 1, 1], "no send after failed setup")
        self.assertEqual(len(s["checked"]) + len(s["attempts"]), 5, "5 reservations, 5 distinct glyphs")
        for i in range(1, len(self.starts)):
            gap = self.starts[i] - self.starts[i - 1]
            self.assertGreaterEqual(gap, 60 if self.kinds[i - 1] in ("connect", "response") else 30, (i, gap))
        # Three setup drops in a row across a segment boundary stop the run.
        self.conns.clear()
        f = self.script(("connect", TimeoutError()), ("connect", ConnectionResetError()), ("connect", TimeoutError()), "ok")
        r = self.tolerant("--limit", "2", "--segments", "3", factory=f)
        self.assertEqual((r[2], len(self.conns)), ("transient-limit", 3))

    def test_three_in_a_row_stops_across_segment_boundary(self):
        f = self.script("ok", ("response", TimeoutError()), ("response", ConnectionResetError()),
                        ("response", TimeoutError()), "ok")
        code, out, err = self.tolerant("--limit", "2", "--segments", "3", factory=f)
        self.assertEqual((code, err), (1, "transient-limit"))
        self.assertEqual(len(self.conns), 4)
        self.assertIn("segment 1 attempted=2 succeeded=1 transient=1 streak=1", out)
        self.assertIn("segment 2 attempted=2 succeeded=0 transient=2 streak=3", out)
        self.assertNotIn("segment 3", out)
        self.assertEqual(len(self.load()["attempts"]), 3)

    def test_fatal_cases_stop_immediately_even_when_tolerant(self):
        for b, code in ((("connect", ConnectionRefusedError()), "network-connect"),
                        (("connect", jk.ssl.SSLCertVerificationError()), "network-connect"),
                        (("connect", jk.ssl.SSLEOFError()), "network-connect"),
                        (("response", jk.http.client.RemoteDisconnected()), "network"),
                        (("response", jk.ssl.SSLError()), "network"),
                        (FakeResp(429), "http-status"),
                        (FakeResp(body=page(nav='<a href="/login">x</a>').encode()), "auth-unproven")):
            with self.subTest(code=code):
                self.tearDown()
                self.setUp()
                r = self.tolerant("--limit", "5", "--segments", "2", factory=self.script("ok", b, "ok"))
                self.assertEqual(r[2], code)
                self.assertEqual(len(self.conns), 2)

    def test_without_tolerance_reset_stops_and_segments_rejected(self):
        r = self.batch("--live", "--capture", str(self.cap), "--limit", "3",
                       factory=self.script("ok", ("response", ConnectionResetError()), "ok"))
        self.assertEqual((r[2], len(self.conns)), ("network-reset", 2))
        self.conns.clear()
        r = self.batch("--live", "--capture", str(self.cap), "--segments", "2", factory=self.script("ok"))
        self.assertEqual((r[2], self.conns), ("segments-need-tolerance", []))

    def test_existing_ledger_cap_and_unresolved_exclusion(self):
        self.batch("--live", "--capture", str(self.cap), "--limit", "2",
                   factory=self.script("ok", ("response", ConnectionResetError())))
        s = self.load()
        old_unresolved = set(s["attempts"])
        self.assertEqual(len(old_unresolved), 1)
        s["operations"]["test-op"]["used"] = 97
        (self.state / "state.json").write_text(json.dumps(s))
        self.conns.clear()
        code, out, err = self.tolerant("--limit", "25", "--segments", "4", factory=self.script("ok", "ok", "ok"))
        self.assertEqual(code, 0, err)
        self.assertEqual(len(self.conns), 3)
        self.assertIn("budget_used=100 budget_limit=100", out)
        self.assertTrue(old_unresolved.isdisjoint(self.requested()))
        self.assertEqual(old_unresolved, set(self.load()["attempts"]))
        r = self.tolerant("--limit", "25", factory=self.script("ok"))
        self.assertEqual(r[2], "budget-exhausted")


if __name__ == "__main__":
    unittest.main()
