#!/usr/bin/env python3
"""Private single-page JPDB kanji keyword comparison (see docs/jpdb-keywords.md).

Compares the keyword JPDB shows for one kanji page, and the keywords of that
page's immediate "Composed of" components, with the exact first nonempty
KANJIDIC meaning in a read-only jpdbalt lexicon (schema 8). Results go into a
private state directory: one atomically replaced JSON record (authoritative)
and a derived TSV export.

Privacy rules this file enforces: the session cookie is read from a captured
"Copy as cURL" request file as inert data (never executed), sent only to
https://jpdb.io in the single request of a --live run, and never printed;
page labels are never printed; errors are static codes; no page HTML is saved.
Only stdlib is used.
"""

import argparse
import copy
import datetime
import fcntl
import hashlib
import html.parser
import http.client
import json
import os
import re
import secrets
import shlex
import socket
import sqlite3
import ssl
import stat
import sys
import unicodedata
import urllib.parse
from pathlib import Path

HOST = "jpdb.io"
SCHEMA_VERSION = "8"
TIMEOUT_S = 20
MAX_PAGE_BYTES = 2 * 1024 * 1024
MAX_CAPTURE_BYTES = 64 * 1024
MAX_NODES = 200_000
MAX_LABEL_CHARS = 200
SESSION_COOKIE = "sid"
STATE_FORMAT = "jpdbalt-keywords"
STATE_VERSION = 3
STATE_NAME = "state.json"
TSV_NAME = "differences.tsv"
LOCK_NAME = "lock"
CHECKOUT = Path(__file__).resolve().parent.parent

# Fixed site UI strings whose presence may be reported (never page content).
UI_LABELS = (
    "Keyword", "Composed of", "Radical", "Radicals", "Used in kanji", "Used in vocabulary",
    "Kanji used", "Frequency", "Readings", "Meanings", "Mnemonic", "Type",
)
COMPONENT_SECTIONS = ("Composed of",)
VOID = {"area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track", "wbr"}
NO_TEXT = {"script", "style", "button", "textarea", "select", "option", "template", "noscript"}


class Fail(Exception):
    """Static, content-free error code."""

    def __init__(self, code, detail=None):
        super().__init__(code)
        self.code = code
        self.detail = detail  # only ever a non-sensitive integer (HTTP status)


def is_han(c):
    o = ord(c)
    return (0x3400 <= o <= 0x4DBF or 0x4E00 <= o <= 0x9FFF or 0xF900 <= o <= 0xFAFF
            or 0x20000 <= o <= 0x323AF)


def single_han(s):
    return isinstance(s, str) and len(s) == 1 and is_han(s)


def valid_glyph(s):
    """One visible character (components may be radicals or kana-like shapes)."""
    if not isinstance(s, str) or len(s) != 1:
        return False
    return not unicodedata.category(s).startswith(("C", "Z"))


def clean_label(raw):
    """Whitespace-collapsed visible text, or Fail for empty/control/oversized."""
    label = " ".join(raw.split())
    if not label or len(label) > MAX_LABEL_CHARS:
        raise Fail("label-invalid")
    if any(unicodedata.category(c) in ("Cc", "Cf", "Cs", "Co", "Cn") for c in label):
        raise Fail("label-invalid")
    return label


# ---------- captured request (inert data) ----------

VALUE_OPTS_DISCARD = {"-A", "--user-agent", "-e", "--referer"}
FLAG_OPTS_DISCARD = {
    "--compressed", "-s", "--silent", "-S", "--show-error", "-i", "--include", "-L", "--location",
    "-k", "--insecure", "--http1.1", "--http2", "--http2-prior-knowledge", "-g", "--globoff",
    "--no-buffer", "-v", "--verbose",
}
FORBIDDEN_OPTS = {
    "-d", "--data", "--data-raw", "--data-binary", "--data-urlencode", "--data-ascii", "-F", "--form",
    "-T", "--upload-file", "-u", "--user", "-I", "--head", "-G", "--get", "-x", "--proxy", "-K", "--config",
    "-o", "--output", "-O", "--remote-name", "--json",
}


def read_private_input(path, limit):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    except OSError:
        raise Fail("input-unreadable") from None
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode) or st.st_uid != os.getuid() or st.st_size > limit:
            raise Fail("input-unsafe")
        data = b""
        while len(data) <= limit:
            chunk = os.read(fd, 65536)
            if not chunk:
                break
            data += chunk
        if len(data) > limit:
            raise Fail("input-unsafe")
        return data
    finally:
        os.close(fd)


# Operator-authorized pilot: the capture may come from another jpdb.io page and is
# used only for its `sid` pair; the single request goes to this glyph's page.
PILOT_GLYPH = "彼"


def parse_capture_text(text, auth_only=False):
    """(glyph, cookie header value) from a bash-flavor "Copy as cURL" capture.
    With auth_only (pilot), any single https://jpdb.io URL is accepted and discarded
    (glyph None), and only the `sid` pair is returned."""
    text = text.replace("\\\r\n", " ").replace("\\\n", " ").strip()
    if "\n" in text or "\r" in text or "$'" in text or '^"' in text:
        raise Fail("capture-shape")
    try:
        tokens = shlex.split(text, comments=False, posix=True)
    except ValueError:
        raise Fail("capture-shape") from None
    if not tokens or tokens[0] != "curl":
        raise Fail("capture-shape")
    urls, cookies, method = [], [], None
    it = iter(tokens[1:])
    for tok in it:
        if tok in ("-H", "--header"):
            value = next(it, None)
            if value is None:
                raise Fail("capture-shape")
            name, sep, rest = value.partition(":")
            if sep and name.strip().lower() == "cookie":
                cookies.append(rest.strip())
        elif tok in ("-b", "--cookie"):
            value = next(it, None)
            if value is None or "=" not in value:
                raise Fail("capture-cookie")
            cookies.append(value.strip())
        elif tok in ("-X", "--request"):
            method = next(it, None)
        elif tok == "--url":
            value = next(it, None)
            if value is None:
                raise Fail("capture-shape")
            urls.append(value)
        elif tok in VALUE_OPTS_DISCARD:
            if next(it, None) is None:
                raise Fail("capture-shape")
        elif tok in FLAG_OPTS_DISCARD:
            pass
        elif tok in FORBIDDEN_OPTS:
            raise Fail("capture-method")
        elif tok.startswith("-"):
            raise Fail("capture-shape")
        else:
            urls.append(tok)
    if method is not None and method != "GET":
        raise Fail("capture-method")
    if len(urls) != 1:
        raise Fail("capture-url")
    glyph = None if auth_only else parse_kanji_url(urls[0])
    if auth_only:
        check_origin_url(urls[0])
    if len(cookies) != 1:
        raise Fail("capture-cookie")
    cookie = validate_cookie(cookies[0])
    return glyph, (sid_pair(cookie) if auth_only else cookie)


def check_origin_url(url):
    """Pilot: the captured URL must be one https URL with authority exactly jpdb.io."""
    if any(not (0x21 <= ord(c) < 0x7F) for c in url):
        raise Fail("capture-url")
    try:
        u = urllib.parse.urlsplit(url)
    except ValueError:
        raise Fail("capture-url") from None
    if u.scheme != "https" or u.netloc != HOST or not u.path.startswith("/"):
        raise Fail("capture-url")


def sid_pair(cookie):
    """The single `sid=value` pair of an already validated Cookie value."""
    pairs = [p.strip() for p in cookie.split(";")]
    sid = [p for p in pairs if p.partition("=")[0] == SESSION_COOKIE]
    if len(sid) != 1:
        raise Fail("capture-cookie")
    return sid[0]


def parse_kanji_url(url):
    try:
        u = urllib.parse.urlsplit(url)
    except ValueError:
        raise Fail("capture-url") from None
    if (u.scheme != "https" or u.netloc != HOST or u.query or u.fragment
            or not u.path.startswith("/kanji/")):
        raise Fail("capture-url")
    seg = u.path[len("/kanji/"):]
    try:
        glyph = urllib.parse.unquote(seg, errors="strict")
    except UnicodeDecodeError:
        raise Fail("capture-url") from None
    if not single_han(glyph) or seg not in (glyph, kanji_path(glyph)[len("/kanji/"):]):
        raise Fail("capture-url")
    return glyph


def validate_cookie(value):
    if not value or len(value) > 8192 or any(not (0x20 <= ord(c) < 0x7F) for c in value):
        raise Fail("capture-cookie")
    names = []
    for pair in value.split(";"):
        name, sep, val = pair.strip().partition("=")
        if not sep or not name or not re.fullmatch(r"[!#$%&'*+.^_`|~0-9A-Za-z-]+", name):
            raise Fail("capture-cookie")
        if name == SESSION_COOKIE and not val:
            raise Fail("capture-cookie")
        names.append(name)
    if len(names) != len(set(names)) or names.count(SESSION_COOKIE) != 1:
        raise Fail("capture-cookie")
    return value


def load_capture(path, auth_only=False):
    try:
        text = read_private_input(path, MAX_CAPTURE_BYTES).decode("utf-8")
    except UnicodeDecodeError:
        raise Fail("capture-shape") from None
    return parse_capture_text(text, auth_only)


def kanji_path(glyph):
    return "/kanji/" + urllib.parse.quote(glyph, safe="")


# ---------- the single request ----------

# System CA bundles tried when OpenSSL's defaults hold no certificates (e.g. NixOS,
# where /etc/ssl/certs has bundles but no hashed links).
CA_BUNDLES = ("/etc/ssl/certs/ca-certificates.crt", "/etc/ssl/certs/ca-bundle.crt", "/etc/pki/tls/certs/ca-bundle.crt")


def has_hashed_capath(path):
    try:
        return any(re.fullmatch(r"[0-9a-f]{8}\.[0-9]+", n) for n in os.listdir(path))
    except OSError:
        return False


def tls_context(bundles=CA_BUNDLES):
    """Verifying context with trust anchors proven present before any connection."""
    ctx = ssl.create_default_context()
    paths = ssl.get_default_verify_paths()
    if ctx.get_ca_certs() or (paths.capath and has_hashed_capath(paths.capath)):
        return ctx
    for b in bundles:
        if os.path.isfile(b):
            try:
                ctx.load_verify_locations(cafile=b)
            except (ssl.SSLError, OSError):
                continue
            if ctx.get_ca_certs():
                return ctx
    raise Fail("tls-no-ca")


TRANSIENT = {"network-timeout", "network-reset", "network-connect-timeout", "network-connect-reset"}


def classify_post_connect(e):
    """After a verified handshake only a plain timeout or a plain connection reset is
    transient. TLS errors, server disconnects without a response, truncation,
    protocol errors and any other OSError stay fatal ("network")."""
    if isinstance(e, (ssl.SSLError, ssl.CertificateError)):
        return "network"
    if isinstance(e, (http.client.RemoteDisconnected, http.client.IncompleteRead, http.client.HTTPException)):
        return "network"
    if type(e) in (TimeoutError, socket.timeout):
        return "network-timeout"
    if type(e) is ConnectionResetError:
        return "network-reset"
    return "network"


def classify_connect(e):
    if type(e) in (TimeoutError, socket.timeout):
        return "network-connect-timeout"
    if type(e) is ConnectionResetError:
        return "network-connect-reset"
    return "network-connect"


def fetch_page(glyph, cookie, conn_factory=None):
    """One GET to https://jpdb.io/kanji/<glyph>; no redirects, retries or proxies."""
    if conn_factory is None:
        ctx = tls_context()  # fails before network when no CA is available

        def conn_factory():
            return http.client.HTTPSConnection(HOST, 443, timeout=TIMEOUT_S, context=ctx)
    conn = conn_factory()
    try:
        # Explicit connect: TCP + verified TLS handshake. Only an exact TimeoutError /
        # socket.timeout or ConnectionResetError gets its own (tolerable) code; SSL and
        # certificate errors, refusal, DNS and anything else are "network-connect".
        try:
            conn.connect()
            peer = conn.sock.getpeercert() if conn.sock is not None else None
        except (OSError, http.client.HTTPException, ValueError) as e:
            raise Fail(classify_connect(e)) from None
        if not peer:
            raise Fail("network-connect")
        conn.auto_open = 0  # never reconnect implicitly for this single request
        conn.request("GET", kanji_path(glyph), headers={
            "Cookie": cookie,
            "User-Agent": "jpdbalt-keywords/1",
            "Accept": "text/html",
            "Accept-Encoding": "identity",
            "Connection": "close",
        })
        resp = conn.getresponse()
        if resp.status != 200:
            raise Fail("http-status", resp.status)
        ctype = (resp.getheader("Content-Type") or "").lower().replace(" ", "")
        if not ctype.startswith("text/html") or ("charset=" in ctype and "charset=utf-8" not in ctype):
            raise Fail("http-content-type")
        if (resp.getheader("Content-Encoding") or "identity").lower() != "identity":
            raise Fail("http-content-type")
        body = resp.read(MAX_PAGE_BYTES + 1)
        if len(body) > MAX_PAGE_BYTES:
            raise Fail("http-too-large")
    except Fail:
        raise
    except Exception as e:  # noqa: BLE001 - classified, details never shown
        raise Fail(classify_post_connect(e)) from None
    finally:
        conn.close()
    try:
        return body.decode("utf-8")
    except UnicodeDecodeError:
        raise Fail("page-encoding") from None


# ---------- page parsing (in memory only) ----------

class Node:
    __slots__ = ("tag", "classes", "id", "href", "children", "parent", "meta")

    def __init__(self, tag, classes=(), id_=None, href=None, parent=None, meta=None):
        self.tag, self.classes, self.id, self.href = tag, tuple(classes), id_, href
        self.children, self.parent, self.meta = [], parent, meta or {}

    def elements(self):
        return [c for c in self.children if isinstance(c, Node)]

    def walk(self):
        stack = [self]
        while stack:
            n = stack.pop()
            yield n
            stack.extend(reversed(n.elements()))

    def text(self):
        parts, stack = [], [self]
        while stack:
            n = stack.pop()
            if isinstance(n, str):
                parts.append(n)
            elif n.tag not in NO_TEXT:
                stack.extend(reversed(n.children))
        return " ".join("".join(parts).split())


class TreeBuilder(html.parser.HTMLParser):
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.root = Node("#root")
        self.stack = [self.root]
        self.count = 0

    def handle_starttag(self, tag, attrs):
        self.count += 1
        if self.count > MAX_NODES:
            raise Fail("page-too-complex")
        a = {}
        for k, v in attrs:
            if k in ("class", "id", "href", "action", "rel", "property", "content", "name") and k not in a:
                a[k] = v or ""
        meta = {k: a[k] for k in ("rel", "property", "content", "name") if k in a} if tag in ("link", "meta") else None
        node = Node(tag, a.get("class", "").split(), a.get("id"), a.get("href", a.get("action")), self.stack[-1], meta)
        self.stack[-1].children.append(node)
        if tag not in VOID:
            self.stack.append(node)

    def handle_startendtag(self, tag, attrs):
        self.handle_starttag(tag, attrs)
        if tag not in VOID and self.stack[-1].tag == tag:
            self.stack.pop()

    def handle_endtag(self, tag):
        for i in range(len(self.stack) - 1, 0, -1):
            if self.stack[i].tag == tag:
                del self.stack[i:]
                return

    def handle_data(self, data):
        self.stack[-1].children.append(data)


def build_tree(page):
    b = TreeBuilder()
    b.feed(page)
    b.close()
    return b.root


def auth_flags(root):
    hrefs = {n.href for n in root.walk() if n.href is not None}
    return {"login": "/login" in hrefs, "settings": "/settings" in hrefs, "logout": "/logout" in hrefs}


def next_element(node):
    sibs = node.parent.elements()
    i = sibs.index(node)
    return sibs[i + 1] if i + 1 < len(sibs) else None


def label_matches(n, label):
    """Section label text is `label`. Besides plain text, JPDB may append a marker
    span holding exactly "*" (seen on a kanji page whose keyword is marked) and an
    icon-only link; nothing else is accepted."""
    if n.text() == label:
        return True
    own = " ".join("".join(c for c in n.children if isinstance(c, str)).split())
    if own != label:
        return False
    marker = False
    for c in n.elements():
        if c.tag == "span" and not c.elements() and c.text() == "*" and not marker:
            marker = True
        elif c.tag == "a" and c.text() == "":
            continue
        else:
            return False
    return marker


def section_labels(root, label):
    return [n for n in root.walk() if "subsection-label" in n.classes and label_matches(n, label)]


def _same_kanji_url(href, glyph):
    try:
        u = urllib.parse.urlsplit(href)
    except ValueError:
        return False
    if u.netloc not in ("", HOST) or (u.scheme not in ("", "https")):
        return False
    return u.path in (kanji_path(glyph), "/kanji/" + glyph)


def identity_signals(root, glyph):
    """Independent markup evidence that this page is `glyph`'s kanji page."""
    titles = [n for n in root.walk() if n.tag == "title"]
    title = titles[0].text() if len(titles) == 1 else ""
    canon = [n for n in root.walk() if n.tag == "link" and "canonical" in n.meta.get("rel", "").split()]
    og = [n for n in root.walk() if n.tag == "meta" and n.meta.get("property") == "og:url"]
    return {
        "title": bool(title) and title.split()[0] == glyph if title.split() else False,
        "canonical": len(canon) == 1 and _same_kanji_url(canon[0].href or "", glyph),
        "og_url": len(og) == 1 and _same_kanji_url(og[0].meta.get("content", ""), glyph),
    }


IDENTITY_SIGNALS = ("title", "canonical", "og_url")


def require_identity(root, glyph):
    sig = identity_signals(root, glyph)
    if not any(sig[k] for k in IDENTITY_SIGNALS):
        raise Fail("identity-unproven")


def check_auth(root):
    a = auth_flags(root)
    if a["login"] or not (a["settings"] or a["logout"]):
        raise Fail("auth-unproven")


def parse_page(page, glyph):
    """[(glyph, label, role)] for the page keyword and immediate components."""
    root = build_tree(page)
    check_auth(root)
    require_identity(root, glyph)
    heads = section_labels(root, "Keyword")
    if len(heads) != 1:
        raise Fail("page-shape")
    body = next_element(heads[0])
    if body is None:
        raise Fail("page-shape")
    obs = [(glyph, clean_label(body.text()), "head")]
    for title in COMPONENT_SECTIONS:
        labels = section_labels(root, title)
        if len(labels) > 1:
            raise Fail("page-shape")
        if not labels:
            continue
        container = labels[0].parent
        items = [n for n in container.walk()
                 if any("spelling" in c.classes for c in n.elements())
                 and any("description" in c.classes for c in n.elements())]
        if not items:
            raise Fail("page-shape")
        for item in items:
            sp = [c for c in item.elements() if "spelling" in c.classes]
            de = [c for c in item.elements() if "description" in c.classes]
            if len(sp) != 1 or len(de) != 1:
                raise Fail("page-shape")
            g = sp[0].text()
            if len(g) == 1 and unicodedata.category(g) == "Co":
                # JPDB draws some components with a private-use code point (its own
                # font, no Unicode/KANJIDIC identity): nothing comparable to record.
                continue
            if not valid_glyph(g):
                raise Fail("component-glyph")
            obs.append((g, clean_label(de[0].text()), "component"))
    seen = {}
    for g, label, _ in obs:
        if seen.setdefault(g, label) != label:
            raise Fail("label-conflict")
    return obs


# Only these fixed tokens ever appear in structure output; anything else is "x".
TAG_ALLOW = {
    "html", "head", "body", "div", "span", "a", "p", "h1", "h2", "h3", "h4", "h5", "h6", "ul", "ol", "li",
    "table", "thead", "tbody", "tr", "td", "th", "form", "input", "button", "img", "svg", "br", "hr",
    "script", "style", "link", "meta", "title", "nav", "section", "header", "footer", "main", "label",
    "select", "option", "ruby", "rt", "rp", "i", "b", "strong", "em", "small", "sup", "sub",
}
CLASS_ALLOW = {
    "subsection-label", "subsection", "spelling", "description", "plain", "kanji", "radical", "nav",
    "container", "result", "vocabulary", "hbox", "vbox", "kind", "keyword", "mnemonic", "composed",
    "subsection-composed-of-kanji", "subsection-used-in-kanji", "subsection-used-in-vocabulary",
    "subsection-meanings", "subsection-readings", "subsection-keyword", "subsection-mnemonic",
    "kanji-component", "kanji-plain", "used-in", "icon-link", "menu", "logo", "nav-item", "nav-items",
}


def token(tag, classes):
    t = tag if tag in TAG_ALLOW else "x"
    cls = [c for c in classes if c in CLASS_ALLOW]
    other = len(classes) - len(cls)
    return t + "".join("." + c for c in cls) + (f".x{other}" if other else "")


def skeleton(node, depth=0, limit=60, out=None):
    """Allowlisted tag/class outline of a subtree; text appears only as '#text'."""
    out = [] if out is None else out
    for c in node.children:
        if len(out) >= limit:
            break
        if isinstance(c, str):
            if c.strip():
                out.append("  " * min(depth, 12) + "#text")
        elif depth < 12:
            out.append("  " * depth + token(c.tag, c.classes))
            skeleton(c, depth + 1, limit, out)
    return out


def structure_report(page):
    """Allowlisted structure only (no text, labels, hrefs or site names) for parser work."""
    try:
        root = build_tree(page)
    except Fail as f:
        return ["structure: " + f.code]
    counts = {}
    for n in root.walk():
        if n is root:
            continue
        t = n.tag if n.tag in TAG_ALLOW else "x"
        counts[t] = counts.get(t, 0) + 1
        for c in n.classes:
            if c in CLASS_ALLOW:
                counts["." + c] = counts.get("." + c, 0) + 1
    lines = ["auth: " + " ".join(f"{k}={int(v)}" for k, v in auth_flags(root).items())]
    lines.append("ui-labels: " + " ".join(
        f"{lab!r}={len(section_labels(root, lab))}" for lab in UI_LABELS if section_labels(root, lab)))
    lines.append("counts: " + " ".join(f"{k}={v}" for k, v in sorted(counts.items())))
    for lab in ("Keyword",) + COMPONENT_SECTIONS:
        for n in section_labels(root, lab)[:1]:
            lines.append(f"section {lab!r} parent outline:")
            lines.extend("  " + x for x in skeleton(n.parent))
    return lines


# ---------- lexicon (read-only) ----------

def open_lexicon(path):
    p = Path(path).expanduser().resolve()
    if not p.is_file():
        raise Fail("db-missing")
    try:
        conn = sqlite3.connect(p.as_uri() + "?mode=ro", uri=True)
        row = conn.execute("SELECT value FROM meta WHERE key = 'schema_version'").fetchone()
    except sqlite3.Error:
        raise Fail("db-unreadable") from None
    if not row or row[0] != SCHEMA_VERSION:
        conn.close()
        raise Fail("db-schema")
    return conn


def kanjidic_keyword(conn, glyph):
    """First nonempty KANJIDIC meaning of exactly `glyph` (no variant fallback)."""
    try:
        row = conn.execute("SELECT meanings FROM kanji WHERE ch = ?", (glyph,)).fetchone()
        meanings = json.loads(row[0]) if row else []
    except (sqlite3.Error, ValueError, TypeError):
        raise Fail("db-unreadable") from None
    return next((m for m in meanings if isinstance(m, str) and m), None)


# ---------- private state ----------

def state_dir_path(raw):
    if not raw:
        raise Fail("state-dir-required")
    p = os.path.abspath(os.path.expanduser(raw))
    if os.path.realpath(p) != p:
        raise Fail("state-dir-unsafe")
    if p == str(CHECKOUT) or p.startswith(str(CHECKOUT) + os.sep):
        raise Fail("state-dir-unsafe")
    return p


def check_dir(p, create):
    try:
        st = os.lstat(p)
    except FileNotFoundError:
        if not create:
            raise Fail("state-missing") from None
        parent = os.path.dirname(p)
        if not os.path.isdir(parent) or os.path.islink(parent):
            raise Fail("state-dir-unsafe") from None
        os.mkdir(p, 0o700)
        os.chmod(p, 0o700, follow_symlinks=False)
        st = os.lstat(p)
    if not stat.S_ISDIR(st.st_mode) or st.st_uid != os.getuid() or stat.S_IMODE(st.st_mode) != 0o700:
        raise Fail("state-dir-unsafe")


def preflight_state_dir(p):
    """Validate without creating anything (used before the network request)."""
    if os.path.lexists(p):
        check_dir(p, create=False)
    elif not os.path.isdir(os.path.dirname(p)):
        raise Fail("state-dir-unsafe")


class StateDir:
    def __init__(self, p, create):
        check_dir(p, create)
        self.dfd = os.open(p, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        st = os.fstat(self.dfd)
        if st.st_uid != os.getuid() or stat.S_IMODE(st.st_mode) != 0o700:
            os.close(self.dfd)
            raise Fail("state-dir-unsafe")
        self.lockfd = None

    def close(self):
        if self.lockfd is not None:
            os.close(self.lockfd)
        os.close(self.dfd)

    def _check_file(self, fd):
        st = os.fstat(fd)
        if (not stat.S_ISREG(st.st_mode) or st.st_uid != os.getuid()
                or stat.S_IMODE(st.st_mode) != 0o600 or st.st_nlink != 1):
            raise Fail("state-file-unsafe")

    def lock(self, create=True):
        """Exclusive non-blocking lock; with create=False a missing lock file is
        left alone (nothing to serialize against yet) and returns False."""
        if self.lockfd is not None:
            return True
        flags = os.O_RDWR | os.O_NOFOLLOW | (os.O_CREAT if create else 0)
        try:
            fd = os.open(LOCK_NAME, flags, 0o600, dir_fd=self.dfd)
        except FileNotFoundError:
            if create:
                raise Fail("state-file-unsafe") from None
            return False
        except OSError:
            raise Fail("state-file-unsafe") from None
        try:
            self._check_file(fd)
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            os.close(fd)
            raise Fail("state-locked") from None
        except BaseException:
            os.close(fd)
            raise
        self.lockfd = fd
        return True

    def read(self, name):
        try:
            fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW, dir_fd=self.dfd)
        except FileNotFoundError:
            return None
        except OSError:
            raise Fail("state-file-unsafe") from None
        try:
            self._check_file(fd)
            chunks = []
            while True:
                b = os.read(fd, 65536)
                if not b:
                    break
                chunks.append(b)
            return b"".join(chunks)
        finally:
            os.close(fd)

    def replace(self, name, data):
        """Same-directory atomic replacement with fsync of file and directory."""
        tmp = f".{name}.{os.getpid()}.{secrets.token_hex(6)}.tmp"
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600, dir_fd=self.dfd)
        try:
            try:
                os.fchmod(fd, 0o600)
                view = memoryview(data)
                while view:
                    view = view[os.write(fd, view):]
                os.fsync(fd)
            finally:
                os.close(fd)
            os.replace(tmp, name, src_dir_fd=self.dfd, dst_dir_fd=self.dfd)
        except BaseException:
            try:
                os.unlink(tmp, dir_fd=self.dfd)
            except OSError:
                pass
            raise
        os.fsync(self.dfd)


TIME_FMT = "%Y-%m-%dT%H:%M:%SZ"
STATE_KEYS = {"format", "version", "checked", "differences", "known", "attempts", "last_attempt_at", "progress",
              "skipped", "operations"}
OP_NAME = re.compile(r"^[a-z0-9-]{1,32}$")
HEX = re.compile(r"^[0-9a-f]+$")


def empty_state():
    return {"format": STATE_FORMAT, "version": STATE_VERSION, "checked": {}, "differences": {},
            "known": {}, "attempts": {}, "last_attempt_at": None, "progress": {"slots": 0},
            "skipped": {}, "operations": {}}


def parse_time(v):
    try:
        return datetime.datetime.strptime(v, TIME_FMT).replace(tzinfo=datetime.timezone.utc).timestamp()
    except (TypeError, ValueError):
        raise Fail("state-invalid") from None


def fmt_time(epoch):
    return datetime.datetime.fromtimestamp(epoch, datetime.timezone.utc).strftime(TIME_FMT)


def _label_ok(v, nullable=False):
    if v is None:
        return nullable
    try:
        return isinstance(v, str) and clean_label(v) == v
    except Fail:
        return False


def _at_ok(v):
    return isinstance(v, dict) and set(v) == {"at"} and isinstance(v["at"], str) and parse_time(v["at"]) is not None


def _attempt_ok(v):
    """{"at"} plus optional reservation binding: operation, reservation id, response sha256."""
    if not isinstance(v, dict) or "at" not in v or not set(v) <= {"at", "operation", "reservation", "sha256"}:
        return False
    if not (isinstance(v["at"], str) and parse_time(v["at"]) is not None):
        return False
    if "operation" in v and not (isinstance(v["operation"], str) and OP_NAME.match(v["operation"])):
        return False
    if "reservation" in v and not (isinstance(v["reservation"], str) and HEX.match(v["reservation"])
                                   and len(v["reservation"]) == 24):
        return False
    if "sha256" in v and not (isinstance(v["sha256"], str) and HEX.match(v["sha256"]) and len(v["sha256"]) == 64
                              and "reservation" in v):
        return False
    return ("operation" in v) == ("reservation" in v)


def _op_ok(v):
    return (isinstance(v, dict) and set(v) == {"limit", "used", "diagnostic_used"}
            and type(v["limit"]) is int and type(v["used"]) is int and 0 <= v["used"] <= v["limit"]
            and isinstance(v["diagnostic_used"], bool))


def validate_state(s):
    """State v2. `checked`: fetched pages; `differences`: glyph → JPDB vs KANJIDIC;
    `known`: every observed glyph → JPDB label (None = matched KANJIDIC, label not
    retained, only from v1 migration); `attempts`: requested but unresolved pages
    (never retried automatically); `last_attempt_at`: wall time of the last request;
    `progress.slots`: batch requests made (drives the every-fifth rare slot)."""
    ok = (isinstance(s, dict) and set(s) == STATE_KEYS and s["format"] == STATE_FORMAT
          and s["version"] == STATE_VERSION
          and all(isinstance(s[k], dict)
                  for k in ("checked", "differences", "known", "attempts", "progress", "skipped", "operations")))
    if ok:
        ok = (set(s["progress"]) == {"slots"} and type(s["progress"]["slots"]) is int and s["progress"]["slots"] >= 0
              and (s["last_attempt_at"] is None or (isinstance(s["last_attempt_at"], str)
                                                   and parse_time(s["last_attempt_at"]) is not None)))
    if ok:
        for g, v in s["checked"].items():
            ok = ok and single_han(g) and _at_ok(v)
        for g, v in s["attempts"].items():
            ok = ok and single_han(g) and _attempt_ok(v) and g not in s["checked"]
        for g, v in s["skipped"].items():
            ok = (ok and single_han(g) and isinstance(v, dict) and set(v) == {"at", "reason"}
                  and v["reason"] == "keyword-absent" and _at_ok({"at": v["at"]})
                  and g not in s["checked"] and g not in s["attempts"])
        for name, v in s["operations"].items():
            ok = ok and isinstance(name, str) and bool(OP_NAME.match(name)) and _op_ok(v)
        for g, v in s["known"].items():
            ok = ok and valid_glyph(g) and isinstance(v, dict) and set(v) == {"jpdb"} and _label_ok(v["jpdb"], True)
        for g, v in s["differences"].items():
            ok = (ok and valid_glyph(g) and isinstance(v, dict) and set(v) == {"jpdb", "kanjidic"}
                  and _label_ok(v["jpdb"]) and _label_ok(v["kanjidic"], True) and g in s["known"])
    if not ok:
        raise Fail("state-invalid")
    return s


def migrate_v2(s):
    """v2 → v3: adds empty `skipped` and `operations`; v2 attempts carry only `at`."""
    if not isinstance(s, dict) or s.get("version") != 2:
        raise Fail("state-invalid")
    new = dict(s, version=STATE_VERSION, skipped={}, operations={})
    return validate_state(new)


def migrate_v1(s):
    """v1 → v2: differences become known labels; checked pages without a difference
    matched KANJIDIC (label not retained). Equal v1 components are unrecoverable."""
    ok = (isinstance(s, dict) and set(s) == {"format", "version", "checked", "differences"}
          and s["format"] == STATE_FORMAT and s["version"] == 1
          and isinstance(s["checked"], dict) and isinstance(s["differences"], dict))
    if not ok:
        raise Fail("state-invalid")
    new = empty_state()
    new["version"] = STATE_VERSION
    new["checked"] = s["checked"]
    new["differences"] = s["differences"]
    for g in s["checked"]:
        new["known"][g] = {"jpdb": None}
    for g, v in s["differences"].items():
        if not isinstance(v, dict):
            raise Fail("state-invalid")
        new["known"][g] = {"jpdb": v.get("jpdb")}
    return validate_state(new)


def load_state(sd):
    raw = sd.read(STATE_NAME)
    if raw is None:
        return empty_state()
    try:
        s = json.loads(raw.decode("utf-8"))
    except (ValueError, UnicodeDecodeError):
        raise Fail("state-invalid") from None
    if isinstance(s, dict) and s.get("version") == 1:
        return migrate_v1(s)
    if isinstance(s, dict) and s.get("version") == 2:
        return migrate_v2(s)
    return validate_state(s)


def encode_state(s):
    return (json.dumps(validate_state(s), ensure_ascii=False, sort_keys=True, indent=1) + "\n").encode("utf-8")


def render_tsv(s):
    lines = ["glyph\tjpdb\tkanjidic"]
    for g in sorted(s["differences"], key=ord):
        d = s["differences"][g]
        lines.append(f"{g}\t{d['jpdb']}\t{d['kanjidic'] or ''}")
    return ("\n".join(lines) + "\n").encode("utf-8")


def apply_observations(state, glyph, obs, keyword_of, now):
    """New state: requested glyph checked; each observed glyph's difference set or cleared."""
    new = copy.deepcopy(state)
    new["checked"].setdefault(glyph, {"at": now})
    new["attempts"].pop(glyph, None)
    stats = {"observed": len(obs), "differences": 0}
    for g, label, _role in obs:
        new["known"][g] = {"jpdb": label}
        k = keyword_of(g)
        if label != k:
            new["differences"][g] = {"jpdb": label, "kanjidic": k}
            stats["differences"] += 1
        else:
            new["differences"].pop(g, None)
    return new, stats


def commit(state_dir, glyph, obs, conn, sd=None):
    """Validate, then under the lock reload, apply and atomically replace state; export TSV.
    `sd` is an already-open (possibly already locked) state directory owned by the caller."""
    kd = {g: kanjidic_keyword(conn, g) for g, _, _ in obs}
    now = fmt_time(datetime.datetime.now(datetime.timezone.utc).timestamp())
    own = sd is None
    if own:
        sd = StateDir(state_dir, create=True)
    try:
        sd.lock()
        old = load_state(sd)
        new, stats = apply_observations(old, glyph, obs, kd.__getitem__, now)
        changed = new != old or sd.read(STATE_NAME) is None
        if changed:
            sd.replace(STATE_NAME, encode_state(new))
        tsv = render_tsv(new)
        if changed or sd.read(TSV_NAME) != tsv:
            sd.replace(TSV_NAME, tsv)
        stats.update(changed=changed, checked_total=len(new["checked"]), differences_total=len(new["differences"]))
        return stats
    finally:
        if own:
            sd.close()


def already_checked(state_dir, glyph):
    """Pre-request check of an existing state directory. Returns (StateDir, stats):
    stats is set when `glyph` is already checked (no request needed). The returned
    StateDir holds the lock when a lock file exists, so a second run against the
    same directory cannot request concurrently; nothing is created or written."""
    if not os.path.lexists(state_dir):
        return None, None
    sd = StateDir(state_dir, create=False)
    try:
        sd.lock(create=False)
        s = load_state(sd)
    except BaseException:
        sd.close()
        raise
    if glyph in s["checked"]:
        return sd, {"already_checked": True, "checked_total": len(s["checked"]),
                    "differences_total": len(s["differences"])}
    return sd, None


def export(state_dir):
    sd = StateDir(state_dir, create=False)
    try:
        sd.lock()
        s = load_state(sd)
        sd.replace(TSV_NAME, render_tsv(s))
        return {"checked_total": len(s["checked"]), "differences_total": len(s["differences"])}
    finally:
        sd.close()


# ---------- batch ----------

BATCH_MAX = 25
BATCH_DEFAULT = 5
SPACING_S = 30.0
DROP_WAIT_S = 60.0
MAX_TRANSIENT_STREAK = 3
RARE_EVERY = 5
RARE_FROM_RANK = 3001  # kanji_freq score_rank of the "rare" band; unranked counts as rare


class RealClock:
    monotonic = staticmethod(__import__("time").monotonic)
    time = staticmethod(__import__("time").time)
    sleep = staticmethod(__import__("time").sleep)


def load_candidates(conn):
    """{glyph: (direct components, score_rank or None)} for single-Han KANJIDIC glyphs."""
    try:
        rows = conn.execute("SELECT k.ch, f.score_rank FROM kanji k LEFT JOIN kanji_freq f ON f.ch = k.ch").fetchall()
        comps = conn.execute("SELECT ch, element FROM kanjivg_group WHERE depth = 1 AND element IS NOT NULL "
                             "ORDER BY ch, ord").fetchall()
    except sqlite3.Error:
        raise Fail("db-unreadable") from None
    direct = {}
    for ch, el in comps:
        if valid_glyph(el) and el != ch and el not in direct.setdefault(ch, []):
            direct[ch].append(el)
    return {ch: (tuple(direct.get(ch, ())), rank) for ch, rank in rows if single_han(ch)}


def plan_batch(state, cands, limit):
    """Greedy coverage-first order: most unseen glyphs among self + direct components,
    then local frequency (score_rank, unranked last), then code point. Slot numbers
    continue from persisted progress; every fifth slot takes a rare/unranked glyph
    when one is available. Checked and unresolved glyphs are never selected."""
    seen = set(state["known"])
    excluded = set(state["checked"]) | set(state["attempts"]) | set(state["skipped"])
    pool = {g: c for g, c in cands.items() if g not in excluded}
    plan = []
    slot = state["progress"]["slots"]
    while pool and len(plan) < limit:
        slot += 1
        rare_slot = slot % RARE_EVERY == 0
        def key(item):
            g, (comps, rank) = item
            gain = len({g, *comps} - seen)
            return (-gain, rank is None, rank or 0, ord(g))
        items = pool.items()
        if rare_slot:
            rare = [it for it in items if it[1][1] is None or it[1][1] >= RARE_FROM_RANK]
            items = rare or items
        g, (comps, rank) = min(items, key=key)
        gain = len({g, *comps} - seen)
        plan.append({"glyph": g, "slot": slot, "rare_slot": rare_slot and (rank is None or rank >= RARE_FROM_RANK),
                     "gain": gain})
        seen |= {g, *comps}
        del pool[g]
    return plan


def candidate_universe(cands):
    """Candidate glyphs plus their direct components (the preview's glyphs_total)."""
    out = set(cands)
    for comps, _ in cands.values():
        out |= set(comps)
    return out


def usable_label(v):
    return isinstance(v, str) and v.strip() != "" and v.strip().casefold() not in ("missing", "???")


def usable_count(state, universe):
    """Universe glyphs whose known JPDB label is usable (non-null, nonblank, not a placeholder)."""
    return sum(1 for g, v in state["known"].items() if g in universe and usable_label(v["jpdb"]))


def batch_preview(state, cands, plan):
    all_targets = candidate_universe(cands)
    lines = [
        f"candidates={len(cands)} glyphs_total={len(all_targets)} "
        f"usable={usable_count(state, all_targets)} known={len(state['known'])} "
        f"checked={len(state['checked'])} unresolved={len(state['attempts'])} slots_used={state['progress']['slots']}",
        f"planned={len(plan)} new_glyphs={sum(p['gain'] for p in plan)} rare_slots={sum(p['rare_slot'] for p in plan)}",
    ]
    lines += [f"  {p['slot']:>4} {p['glyph']} U+{ord(p['glyph']):04X} +{p['gain']}{' rare' if p['rare_slot'] else ''}"
              for p in plan]
    return lines


def run_batch(args, state_dir, conn, conn_factory, clock):
    if not 1 <= args.limit <= BATCH_MAX:
        raise Fail("batch-limit")
    cands = load_candidates(conn)
    if not args.live:
        # Offline preview: no capture, no network, no writes.
        if os.path.lexists(state_dir):
            sd = StateDir(state_dir, create=False)
            try:
                sd.lock(create=False)
                state = load_state(sd)
            finally:
                sd.close()
        else:
            state = empty_state()
        print("\n".join(batch_preview(state, cands, plan_batch(state, cands, args.limit))))
        return 0
    op, op_limit = op_args(args)
    _ignored, sid = load_capture(args.capture, auth_only=True)
    conn_factory = conn_factory or real_transport()
    tolerate = args.tolerate_transient
    if not tolerate and args.segments != 1:
        raise Fail("segments-need-tolerance")
    if not 1 <= args.segments <= 100:
        raise Fail("batch-limit")
    goal = args.goal_usable
    if goal is not None and goal < 1:
        raise Fail("goal-invalid")
    universe = candidate_universe(cands)
    stats = {"attempted": 0, "succeeded": 0, "new_differences": 0, "transient": 0}
    sd = StateDir(state_dir, create=True)
    error = None
    goal_reached = False
    try:
        sd.lock()  # held for the whole run, across segments
        state = load_state(sd)
        # Optional stop goal: usable labels over the candidate universe; checked before
        # any request and after every committed page.
        if goal is not None and usable_count(state, universe) >= goal:
            goal_reached = True
        elif budget_left(state, op, op_limit) == 0:
            raise Fail("budget-exhausted")
        last_mono = None    # start of the previous request (>= SPACING_S apart)
        not_before = None   # >= DROP_WAIT_S after a tolerated drop
        streak = 0          # consecutive transient failures; reset only by a checkpoint
        for seg in range(1, args.segments + 1):
            if goal_reached:
                break
            left = budget_left(state, op, op_limit)
            plan = plan_batch(state, cands, min(args.limit, left)) if left else []
            if not plan:
                if seg == 1:
                    raise Fail("nothing-to-do")
                break
            seg_stats = {"attempted": 0, "succeeded": 0, "transient": 0}
            for p in plan:
                g = p["glyph"]
                wait_spacing(state, clock, last_mono)
                if not_before is not None and clock.monotonic() < not_before:
                    clock.sleep(not_before - clock.monotonic())
                state, rid = reserve(sd, state, g, op, op_limit, clock, slot=p["slot"])
                last_mono = clock.monotonic()
                stats["attempted"] += 1
                seg_stats["attempted"] += 1
                try:
                    page = fetch_page(g, sid, conn_factory)
                except Fail as f:
                    if tolerate and f.code in TRANSIENT:
                        # Reservation stays unresolved and counted; next planned glyph differs.
                        streak += 1
                        stats["transient"] += 1
                        seg_stats["transient"] += 1
                        if streak >= MAX_TRANSIENT_STREAK:
                            error = Fail("transient-limit")
                            break
                        not_before = clock.monotonic() + DROP_WAIT_S
                        continue
                    error = f
                    break
                try:
                    obs = parse_page(page, g)
                except Fail as f:
                    error = f
                    if f.code in RETAINABLE:
                        state = retain(sd, state, g, rid, page, args.retain_dir)
                        print("\n".join(structure_report(page)))
                    break
                del page
                r = commit(state_dir, g, obs, conn, sd)
                state = load_state(sd)
                streak, not_before = 0, None
                stats["succeeded"] += 1
                seg_stats["succeeded"] += 1
                stats["new_differences"] += r["differences"]
                if goal is not None and usable_count(state, universe) >= goal:
                    goal_reached = True
                    break
            if args.segments > 1:
                print(f"segment {seg} " + " ".join(f"{k}={v}" for k, v in seg_stats.items())
                      + f" streak={streak} budget_used={state['operations'][op]['used']}", flush=True)
            if error is not None:
                break
        stats.update(known_total=len(state["known"]), checked_total=len(state["checked"]),
                     differences_total=len(state["differences"]), unresolved_total=len(state["attempts"]),
                     budget_used=state["operations"].get(op, {}).get("used", 0), budget_limit=op_limit)
        if goal is not None:
            stats.update(usable=usable_count(state, universe), goal=goal, goal_reached=goal_reached)
    finally:
        sd.close()
    report(stats)
    if error is not None:
        raise error
    return 0


# ---------- operation budget, reservations and retained responses ----------

# Parse failures whose response is kept privately for offline repair. Auth failures
# and transport errors are never retained.
RETAINABLE = {"page-shape", "identity-unproven", "label-invalid", "label-conflict", "component-glyph"}


def op_args(args):
    op, limit = args.operation, args.operation_limit
    if not op or not OP_NAME.match(op) or limit is None or not 1 <= limit <= 10_000:
        raise Fail("operation-required")
    if not args.retain_dir:
        raise Fail("retain-dir-required")
    return op, limit


def real_transport():
    ctx = tls_context()  # fails before network when no CA is available

    def factory():
        return http.client.HTTPSConnection(HOST, 443, timeout=TIMEOUT_S, context=ctx)
    return factory


def budget_left(state, op, limit):
    cur = state["operations"].get(op)
    if cur is not None and cur["limit"] != limit:
        raise Fail("operation-mismatch")
    return limit - (cur["used"] if cur else 0)


def wait_spacing(state, clock, last_mono):
    """>= SPACING_S between request starts: monotonic within a process, persisted wall
    time across processes (a backwards clock waits the full period)."""
    if last_mono is not None:
        wait = SPACING_S - (clock.monotonic() - last_mono)
    elif state["last_attempt_at"] is not None:
        gap = clock.time() - parse_time(state["last_attempt_at"])
        wait = SPACING_S - gap if gap >= 0 else SPACING_S
    else:
        wait = 0.0
    if wait > 0:
        clock.sleep(wait)


def reserve(sd, state, g, op, limit, clock, slot=None, diagnostic=False):
    """Durably count one request against the operation budget before it is sent. The
    attempt stays unresolved until a successful checkpoint; a reservation is never
    reissued, whatever the outcome."""
    if budget_left(state, op, limit) < 1:
        raise Fail("budget-exhausted")
    new = copy.deepcopy(state)
    cur = new["operations"].setdefault(op, {"limit": limit, "used": 0, "diagnostic_used": False})
    if diagnostic:
        if cur["diagnostic_used"]:
            raise Fail("diagnostic-used")
        cur["diagnostic_used"] = True
    cur["used"] += 1
    now = fmt_time(clock.time())
    rid = secrets.token_hex(12)
    prev = new["attempts"].get(g, {})
    new["attempts"][g] = {"at": prev.get("at", now), "operation": op, "reservation": rid}
    new["last_attempt_at"] = now
    if slot is not None:
        new["progress"]["slots"] = slot
    try:
        sd.replace(STATE_NAME, encode_state(new))
    except OSError:
        raise Fail("state-write") from None
    return new, rid


def retain(sd, state, g, rid, page, retain_dir):
    """Keep the response privately (0600 in a 0700 dir outside the checkout), bound in
    state to operation, reservation, glyph and sha256."""
    body = page.encode("utf-8")
    rd = StateDir(state_dir_path(retain_dir), create=True)
    try:
        rd.replace(f"{rid}.html", body)
    except OSError:
        raise Fail("retain-write") from None
    finally:
        rd.close()
    new = copy.deepcopy(state)
    att = new["attempts"][g]
    if att.get("reservation") != rid:
        raise Fail("retain-binding")
    att["sha256"] = hashlib.sha256(body).hexdigest()
    try:
        sd.replace(STATE_NAME, encode_state(new))
    except OSError:
        raise Fail("state-write") from None
    return new


def run_diagnose(args, state_dir, conn, conn_factory, clock):
    """The one authorized diagnostic re-fetch of an original unresolved attempt."""
    if not args.live:
        raise Fail("live-flag-required")
    op, op_limit = op_args(args)
    g = args.glyph
    _ignored, sid = load_capture(args.capture, auth_only=True)
    conn_factory = conn_factory or real_transport()
    sd = StateDir(state_dir, create=False)
    try:
        sd.lock()
        state = load_state(sd)
        att = state["attempts"].get(g)
        if att is None or "reservation" in att:
            raise Fail("diagnostic-target")
        if state["operations"].get(op, {}).get("diagnostic_used"):
            raise Fail("diagnostic-used")
        budget_left(state, op, op_limit)
        wait_spacing(state, clock, None)
        state, rid = reserve(sd, state, g, op, op_limit, clock, diagnostic=True)
        page = fetch_page(g, sid, conn_factory)
        try:
            obs = parse_page(page, g)
        except Fail as f:
            if f.code in RETAINABLE:
                retain(sd, state, g, rid, page, args.retain_dir)
                print("\n".join(structure_report(page)))
            raise
        r = commit(state_dir, g, obs, conn, sd)
        r["budget_used"] = load_state(sd)["operations"][op]["used"]
        report(r)
        return 0
    finally:
        sd.close()


def run_reconcile(args, state_dir, conn):
    """Offline: re-parse a retained response after verifying its binding, then
    checkpoint it (or mark the glyph skipped when its page provably has no keyword)."""
    g = args.glyph
    if not args.operation or not OP_NAME.match(args.operation) or not args.retain_dir:
        raise Fail("operation-required")
    sd = StateDir(state_dir, create=False)
    try:
        sd.lock()
        state = load_state(sd)
        att = state["attempts"].get(g)
        if (att is None or att.get("operation") != args.operation or "reservation" not in att
                or "sha256" not in att):
            raise Fail("retain-binding")
        name = f"{att['reservation']}.html"
        rd = StateDir(state_dir_path(args.retain_dir), create=False)
        try:
            body = rd.read(name)
            if body is None or hashlib.sha256(body).hexdigest() != att["sha256"]:
                raise Fail("retain-binding")
            try:
                page = body.decode("utf-8")
            except UnicodeDecodeError:
                raise Fail("retain-binding") from None
            if args.skip_absent:
                root = build_tree(page)
                check_auth(root)
                require_identity(root, g)
                if section_labels(root, "Keyword"):
                    raise Fail("keyword-present")
                new = copy.deepcopy(state)
                new["attempts"].pop(g)
                new["skipped"][g] = {"at": fmt_time(datetime.datetime.now(datetime.timezone.utc).timestamp()),
                                     "reason": "keyword-absent"}
                sd.replace(STATE_NAME, encode_state(new))
                r = {"skipped": 1, "skipped_total": len(new["skipped"])}
            else:
                obs = parse_page(page, g)
                r = commit(state_dir, g, obs, conn, sd)
            os.unlink(name, dir_fd=rd.dfd)
            os.fsync(rd.dfd)
        finally:
            rd.close()
        s2 = load_state(sd)
        r.update(checked_total=len(s2["checked"]), unresolved_total=len(s2["attempts"]))
        report(r)
        return 0
    finally:
        sd.close()


# ---------- CLI ----------

def report(stats):
    print(" ".join(f"{k}={int(v) if isinstance(v, bool) else v}" for k, v in stats.items()))


def run(argv, conn_factory=None, clock=None):
    ap = argparse.ArgumentParser(prog="jpdb_keywords.py", description="Private JPDB kanji keyword comparison.")
    sub = ap.add_subparsers(dest="cmd", required=True)
    cc = sub.add_parser("check-capture", help="validate the captured request offline")
    cc.add_argument("--capture", required=True)
    lv = sub.add_parser("live", help="one GET for one kanji page")
    lv.add_argument("--live", action="store_true", help="required confirmation for the single request")
    lv.add_argument("--glyph", required=True)
    lv.add_argument("--capture", required=True)
    lv.add_argument("--pilot-auth-only", action="store_true",
                    help=f"operator pilot: use the capture only for its sid; glyph must be {PILOT_GLYPH}")
    rp = sub.add_parser("replay", help="same comparison from a local synthetic page file")
    rp.add_argument("--glyph", required=True)
    rp.add_argument("--page", required=True)
    rp.add_argument("--structure", action="store_true", help="print sanitized structure only")
    for p in (lv, rp):
        p.add_argument("--state-dir", required=True)
        p.add_argument("--db", required=True)
    bt = sub.add_parser("batch", help="coverage-first preview; with --live, a small serial batch")
    bt.add_argument("--live", action="store_true", help="make the requests (otherwise offline preview)")
    bt.add_argument("--limit", type=int, default=BATCH_DEFAULT, help=f"pages this run (1-{BATCH_MAX})")
    bt.add_argument("--capture", help="auth source (sid only); required with --live")
    bt.add_argument("--tolerate-transient", action="store_true",
                    help="continue past a post-handshake timeout/reset (60 s pause, stop on 3 in a row)")
    bt.add_argument("--segments", type=int, default=1, help="segments of --limit in this one process")
    bt.add_argument("--goal-usable", type=int, help="stop once this many candidate-universe glyphs have usable labels")
    for p in (bt,):
        p.add_argument("--state-dir", required=True)
        p.add_argument("--db", required=True)
    dg = sub.add_parser("diagnose", help="one diagnostic re-fetch of an original unresolved glyph")
    dg.add_argument("--live", action="store_true")
    dg.add_argument("--glyph", required=True)
    dg.add_argument("--capture", required=True)
    rc = sub.add_parser("reconcile", help="offline: checkpoint a retained response after verifying its binding")
    rc.add_argument("--glyph", required=True)
    rc.add_argument("--skip-absent", action="store_true", help="mark skipped: page proven to have no keyword")
    for p in (bt, dg, rc):
        p.add_argument("--operation", help="operation-wide request budget name")
        p.add_argument("--retain-dir", help="private dir (outside the checkout) for retained responses")
    for p in (bt, dg):
        p.add_argument("--operation-limit", type=int, help="hard request cap for the operation")
    for p in (dg, rc):
        p.add_argument("--state-dir", required=True)
        p.add_argument("--db", required=True)
    ex = sub.add_parser("export", help="regenerate the TSV from committed state (offline)")
    ex.add_argument("--state-dir", required=True)
    args = ap.parse_args(argv)

    if args.cmd == "check-capture":
        glyph, _cookie = load_capture(args.capture)
        print(f"capture ok: glyph U+{ord(glyph):04X} {glyph}")
        return 0
    if args.cmd == "export":
        report(export(state_dir_path(args.state_dir)))
        return 0
    if args.cmd in ("batch", "diagnose", "reconcile"):
        if args.cmd == "batch" and args.live and not args.capture:
            raise Fail("capture-required")
        if args.cmd != "batch" and not single_han(args.glyph):
            raise Fail("glyph-invalid")
        state_dir = state_dir_path(args.state_dir)
        preflight_state_dir(state_dir)
        conn = open_lexicon(args.db)
        try:
            if args.cmd == "batch":
                return run_batch(args, state_dir, conn, conn_factory, clock or RealClock())
            if args.cmd == "diagnose":
                return run_diagnose(args, state_dir, conn, conn_factory, clock or RealClock())
            return run_reconcile(args, state_dir, conn)
        finally:
            conn.close()
    if not single_han(args.glyph):
        raise Fail("glyph-invalid")
    state_dir = state_dir_path(args.state_dir)
    preflight_state_dir(state_dir)
    conn = open_lexicon(args.db)
    sd = None
    try:
        if args.cmd == "live":
            # Skip redundant requests: a checked glyph never needs the capture or network.
            sd, done = already_checked(state_dir, args.glyph)
            if done:
                report(done)
                return 0
        if args.cmd == "replay":
            try:
                page = read_private_input(args.page, MAX_PAGE_BYTES).decode("utf-8")
            except UnicodeDecodeError:
                raise Fail("page-encoding") from None
            if args.structure:
                print("\n".join(structure_report(page)))
                return 0
        else:
            if not args.live:
                raise Fail("live-flag-required")
            if args.pilot_auth_only:
                if args.glyph != PILOT_GLYPH:
                    raise Fail("pilot-glyph")
                _ignored, cookie = load_capture(args.capture, auth_only=True)
                glyph = PILOT_GLYPH
            else:
                glyph, cookie = load_capture(args.capture)
            if glyph != args.glyph:
                raise Fail("glyph-mismatch")
            page = fetch_page(glyph, cookie, conn_factory)
            del cookie
        try:
            obs = parse_page(page, args.glyph)
        except Fail:
            if args.cmd == "live":
                print("\n".join(structure_report(page)))
            raise
        del page
        report(commit(state_dir, args.glyph, obs, conn, sd))
        return 0
    finally:
        if sd is not None:
            sd.close()
        conn.close()


def main():
    try:
        return run(sys.argv[1:])
    except Fail as f:
        print(f"error: {f.code}" + (f" {f.detail}" if isinstance(f.detail, int) else ""), file=sys.stderr)
        return 1
    except Exception:  # never echo details: they may contain request or page data
        print("error: internal", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
