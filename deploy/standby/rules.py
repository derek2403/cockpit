"""What the standby copies, and what never leaves a computer. Used by both directions."""
import hashlib
import json
import os
import re
import sqlite3
import stat

VERSION = 3  # Raise this when a rule changes, so that every file is read again.

PROJECT_ROOTS = ("Developer", "Cockpit Worktrees", "Cockpit Returned")
SKIP_NAMES = {"node_modules", "target", ".next", ".venv", "__pycache__"}
SKIP_PATHS = set()  # More folders to leave out, from settings.json.
CLAUDE = ("projects", "file-history", "plans")
CODEX = ("sessions", "archived_sessions", "session_index.jsonl", "config.toml")
CODEX_DBS = tuple(
    n + ".sqlite"
    for n in ("state_5", "thread_history_1", "queue_1", "goals_1", "memories_1", "turn_metadata_1")
)
STATE_NEVER = {
    "devices.json", "push.json", "push-key.json", "awake.json", "wake.json",
    "previews.json", "usage.json", "source",
}  # fmt: skip
TRUSTED = ".cockpit/standby/trusted-folders.txt"


class Unreadable(Exception):
    pass


def part_of(rel, kind):
    """The part that is judged as one: a project, or the Claude, Codex or cockpit data."""
    a = rel.split("/")
    if a[0] in PROJECT_ROOTS:
        return a[0] if len(a) == 1 or (len(a) == 2 and kind != "d") else a[0] + "/" + a[1]
    return {".claude": "claude", ".codex": "codex", ".cockpit": "cockpit"}[a[0]]


def state_never(name):
    # Also while it is written, as push-key.json.tmp.
    return name.split(".")[0] in {n.split(".")[0] for n in STATE_NEVER} or name.startswith("brain-mcp")


def wallet_name(name):
    """Signer key shares."""
    return name.endswith(".json") and (
        name.startswith("share-p") or (name.startswith("keyshare") and not name.endswith(".example.json"))
    )


def allowed(rel):
    """The receiving side checks every name again and trusts nobody."""
    a = rel.split("/")
    if "\0" in rel or any(x in ("", ".", "..") for x in a):
        return False
    if a[0] in PROJECT_ROOTS:
        return not wallet_name(a[-1])
    if len(a) == 1:
        return rel in (".claude", ".codex", ".cockpit")
    if a[-1].endswith(".lock"):
        return False
    if a[0] == ".claude":
        return a[1] in CLAUDE
    if a[0] == ".codex":
        return a[1] in CODEX or (len(a) == 2 and a[1] in CODEX_DBS)
    if a[0] == ".cockpit":
        if a[1] == "state":
            return len(a) == 2 or not state_never(a[2])
        return rel in (".cockpit/standby", TRUSTED)
    return False


def kind_of(path):
    """d, f or l, or None for what is gone or is a socket and the like."""
    try:
        m = os.lstat(path).st_mode
    except (FileNotFoundError, NotADirectoryError):
        return None
    return "d" if stat.S_ISDIR(m) else "l" if stat.S_ISLNK(m) else "f" if stat.S_ISREG(m) else None


def walk(home, rel, skip=lambda rel, name, kind: False, last=None):
    try:
        names = sorted(os.listdir(os.path.join(home, rel)), key=lambda n: (n == last, n))
    except (FileNotFoundError, NotADirectoryError):
        return
    except OSError as e:
        raise Unreadable("%s: %s" % (rel, e.strerror))
    for name in names:
        r = rel + "/" + name
        kind = kind_of(os.path.join(home, r))
        if kind is None or skip(r, name, kind):
            continue
        yield r, kind
        if kind == "d":
            yield from walk(home, r, skip, last)


def left_out(rel, name, kind):
    if kind == "f":
        return wallet_name(name)
    return name in SKIP_NAMES or rel in SKIP_PATHS


def is_objects(home, rel):
    """A git directory's object store, and not a branch that is called objects."""
    return rel.endswith("/objects") and os.path.exists(os.path.join(home, os.path.dirname(rel), "HEAD"))


def worktrees_of(home, git, homes):
    """The worktrees of a repository, as paths below home. homes: where home may also be known as."""
    base = os.path.join(home, git, "worktrees")
    for name in sorted(os.listdir(base)) if os.path.isdir(base) else []:
        try:
            with open(os.path.join(base, name, "gitdir"), errors="surrogateescape") as f:
                p = os.path.dirname(f.read().strip())
        except OSError:
            continue
        if not os.path.isabs(p):
            p = os.path.normpath(os.path.join(base, name, p))
        for h in homes:
            if p.startswith(h.rstrip("/") + "/"):
                yield p[len(h.rstrip("/")) + 1 :]
                break


def list_project(home, top, homes):
    """HEAD, refs and index first, then objects, then files. Lazy, as the order matters for git."""

    def not_git(rel, name, kind):
        return left_out(rel, name, kind) or (name == ".git" and kind == "d")

    tops, gits, i = [top], [], 0
    while i < len(tops):
        found = [tops[i] + "/.git"] if kind_of(os.path.join(home, tops[i], ".git")) == "d" else []
        for rel, kind in walk(home, tops[i], not_git):
            if kind == "d" and kind_of(os.path.join(home, rel, ".git")) == "d":
                found.append(rel + "/.git")
        for git in found:
            for w in worktrees_of(home, git, homes):
                a = w.split("/")
                hidden = any(x in SKIP_NAMES for x in a) or any((w + "/").startswith(s + "/") for s in SKIP_PATHS)
                if hidden and a[0] in PROJECT_ROOTS and w not in tops and os.path.isdir(os.path.join(home, w)):
                    tops.append(w)
        gits += found
        i += 1

    def parents(rel):
        a = rel.split("/")
        return [("/".join(a[:n]), "d") for n in range(1, len(a) + 1)]

    stores = []
    for git in gits:
        yield from parents(git)

        def meta(rel, name, kind):
            if kind == "d" and is_objects(home, rel):
                stores.append(rel)
                return True
            return name.endswith(".lock")

        # Loose refs before packed-refs: git writes the packed file before it drops the loose ones.
        found = list(walk(home, git, meta))
        rank = {"HEAD": 0, "packed-refs": 2, "index": 3}
        yield from (x for x in found if x[1] == "d")
        yield from sorted(
            (x for x in found if x[1] != "d"),
            key=lambda x: 1 if "/refs/" in x[0] else rank.get(x[0].rsplit("/", 1)[1], 4),
        )
    for store in stores:
        yield store, "d"
        # Packs last: git writes a pack before it drops the loose objects.
        yield from walk(home, store, lambda r, n, k: n.startswith("tmp_") or n.endswith(".lock"), "pack")
    for t in tops:
        yield from parents(t)
        yield from walk(home, t, not_git)


def listing(home, homes=()):
    """Every (part, path, kind) to copy, in the order to read them. Kind ! is an unreadable part."""
    homes = [home, os.path.realpath(home), *homes]

    def guard(part, items):
        try:
            for rel, kind in items:
                yield part, rel, kind
        except Unreadable as e:
            yield part, str(e), "!"

    def tree(top, names, skip=lambda r, n, k: n.endswith(".lock")):
        yield top, "d"
        for n in names:
            k = kind_of(os.path.join(home, top, n))
            if k and not skip(top + "/" + n, n, k):
                yield top + "/" + n, k
                if k == "d":
                    yield from walk(home, top + "/" + n, skip)

    def state_skip(rel, name, kind):
        return name.endswith(".lock") or not allowed(rel)

    if kind_of(os.path.join(home, ".cockpit")) == "d":
        yield from guard("cockpit", tree(".cockpit", ["state"], state_skip))
        yield "cockpit", ".cockpit/standby", "d"
        yield "cockpit", TRUSTED, "f"
    if kind_of(os.path.join(home, ".codex")) == "d":
        yield from guard("codex", tree(".codex", CODEX_DBS + CODEX))
    if kind_of(os.path.join(home, ".claude")) == "d":
        yield from guard("claude", tree(".claude", CLAUDE))
    for root in PROJECT_ROOTS:
        kind = kind_of(os.path.join(home, root))
        if kind is None and root != "Developer":
            continue
        if kind != "d":
            raise Unreadable("%s is not a folder" % root)
        yield root, root, "d"
        try:
            names = sorted(os.listdir(os.path.join(home, root)))
        except OSError as e:
            raise Unreadable("%s: %s" % (root, e.strerror))
        for name in names:
            rel = root + "/" + name
            kind = kind_of(os.path.join(home, rel))
            if kind is None or left_out(rel, name, kind):
                continue
            if kind != "d":
                yield root, rel, kind
                continue
            seen = set()
            for part, r, k in guard(rel, list_project(home, rel, homes)):
                if k == "!":
                    yield part, r, k
                elif r not in seen:
                    seen.add(r)
                    yield part_of(r, k), r, k


# --- Wallet keys and sign-ins. They stay on the Mac, also where a chat or an .env file quotes one. ---

NUMBERS = rb"\[(?:\s|\\n)*(?:\d{1,3}(?:\s|\\n)*,(?:\s|\\n)*){63}\d{1,3}(?:\s|\\n)*,?(?:\s|\\n)*\]"
ARRAY = re.compile(NUMBERS)
B58 = rb"[1-9A-HJ-NP-Za-km-z]"
BREAK = rb"(?:\\+[nrt\"']|[\"' \t:=\n]){1,14}"
TO = rb"\w{0,12}(?:: ?[\w.]{1,20} ?=)?" + BREAK  # What stands between a name and its value.
VALUE = rb"(?:0x)?([0-9a-fA-F]{64}(?![0-9a-fA-F])|" + B58 + rb"{86,88}(?!" + B58 + rb")|suiprivkey1[0-9a-z]{50,70})"
SIGNERS = rb"priv(?:ate)?[_ -]?key|secret[_ -]?key|(?:deployer|wallet|signer|keeper|owner|funder|operator|minter|payer|authority)[_-]?(?:pk|key|secret|keypair)"
# In code only what is surely a key: a constant that is changed would break the program.
IN_CODE = re.compile(rb"(?:(?i:" + SIGNERS + rb")|\bPK)" + TO + VALUE)
NAMED = re.compile(rb"(?:(?i:" + SIGNERS + rb"|\bpk)|(?<!PUBLIC)(?<!API)_KEY)" + TO + VALUE)
NAMED_ARRAY = re.compile(rb"(?i:secret|priv|keypair|wallet|signer|payer)[\w.\"'\\ \t:=(]{1,60}?(" + NUMBERS + rb")")
GAP = rb"(?: |\n|\\n)+"
PHRASE = re.compile(
    rb"(?i:mnemonic|(?:seed|recovery|secret)[ _-]?phrase|new keypair)\w{0,8}" + BREAK + rb"((?:[a-z]{3,8}" + GAP + rb"){11,23}[a-z]{3,8})(?![a-z])"
)
PEM = re.compile(rb"-----BEGIN [A-Z ]{0,30}PRIVATE KEY-----([A-Za-z0-9+/=\s\\]{60,12000})-----END")
# Sign-ins, by the marks of those who hand them out.
TOKEN = re.compile(
    rb"(?:\bsk-ant-[a-z]{3}\d\d-|\bgh[pousr]_|\bgithub_pat_|\bnpm_|\btskey-[a-z]+-|\bglpat-|\bxox[abprs]-|_authToken=|"
    rb"\b(?:refresh|access|id)_token[\"'\\ :=]{1,8})([\w.-]{24,})"
)
URL_PASSWORD = re.compile(rb"://[^/\s\"'@]{0,100}?:([^/\s\"'@]+)@|://([^/\s\"'@:]{20,})@")
LOOSE = re.compile(rb"\\[nrt]|([0-9a-fA-F]{64}(?![0-9a-fA-F])|" + B58 + rb"{86,88}(?!" + B58 + rb"))")
# What a match of these begins with, in lower case. Looking for the words first is ten times faster.
STARTS = {
    TOKEN: (
        b"sk-ant-", b"ghp_", b"gho_", b"ghu_", b"ghs_", b"ghr_", b"github_pat_", b"npm_", b"tskey-", b"glpat-",
        b"xoxa-", b"xoxb-", b"xoxp-", b"xoxr-", b"xoxs-", b"_authtoken=", b"refresh_token", b"access_token", b"id_token",
    ),
    PHRASE: (b"mnemonic", b"seed", b"recovery", b"secret", b"new keypair"),
    IN_CODE: (
        b"priv", b"secret", b"deployer", b"wallet", b"signer", b"keeper", b"owner", b"funder", b"operator", b"minter",
        b"payer", b"authority", b"pk",
    ),
}  # fmt: skip
STARTS[NAMED] = (*STARTS[IN_CODE], b"_key")
PUBLISHED = (b"ac0974bec39a17e3", b"59c6995e998f97a5", b"5de4111afa1a4b94")  # The test keys of Anvil and Hardhat.
ENV_LINE = re.compile(r"(\s*(?:export\s+)?([A-Za-z_]\w*)\s*=\s*)(.*?)(\s*)$")
KEY_NAME = re.compile(
    r"KEY|PRIV|SEED|MNEMONIC|WALLET|SIGNER|DEPLOYER|AUTHORITY|PAYER|KEEPER|FUNDER|OWNER|OPERATOR|MINTER|(?:^|_)PK\d*(?:_|$)", re.I
)
NOT_WALLET = re.compile(r"API_?KEY|PUBLIC|PUBKEY|ENCRYPTION|SESSION(?!_?SIGNER)|AUTH(?!ORITY)", re.I)
NO_KEY = re.compile(r"HASH|SIGNATURE|PUBLIC|PUBKEY|(?:^|_)(?:TX|SIG)(?:_|$)", re.I)
SECRET_NAME = re.compile(r"PRIV|SECRET|SEED", re.I)
HEX = re.compile(r"(?:0x)?([0-9a-fA-F]{64})")
BASE58 = re.compile(r"[1-9A-HJ-NP-Za-km-z]{86,88}")
SHORT58 = re.compile(r"[1-9A-HJ-NP-Za-km-z]{43,44}")
MARKED = re.compile(r"suiprivkey1[0-9a-z]{50,70}|[xyz]prv[0-9A-Za-z]{100,112}")
WORDS = re.compile(r"(?:[a-z]{3,8}\s+){11,23}[a-z]{3,8}")
KEY_FILE = re.compile(r"key|secret|priv|wallet|mnemonic|seed", re.I)


def is_env(rel):
    name = rel.rsplit("/", 1)[-1]
    return name.startswith(".env") or name.endswith(".env") or name == ".dev.vars"


def is_private(rel):
    """An .env file with real values, which gets mode 600."""
    return is_env(rel) and not rel.endswith((".example", ".sample", ".template"))


def wallet_values(name, value):
    """The wallet keys in the value of an .env line."""
    value = re.sub(r"\s+#.*$", "", value).strip().strip("\"'").strip()
    raw = value.encode("utf-8", "surrogateescape")
    if ARRAY.fullmatch(raw) or ARRAY.fullmatch(b"[" + raw + b"]") or WORDS.fullmatch(value):
        return [value]
    if NAMED.search(raw) or NAMED_ARRAY.search(raw):  # Inside JSON, for example.
        return [value]
    found = []
    for item in re.split(r"[\s,;]+", value):
        item = item.strip("\"'")
        m = HEX.fullmatch(item)
        if MARKED.fullmatch(item) or (BASE58.fullmatch(item) and not NO_KEY.search(name)):
            found.append(item)
        elif NO_KEY.search(name) or NOT_WALLET.search(name):
            continue
        elif m and KEY_NAME.search(name):
            found.append(m[1])
        elif SHORT58.fullmatch(item) and SECRET_NAME.search(name):
            found.append(item)
    return found


def blank_env(data):
    """An .env file without its wallet keys, the names it lost, and the keys."""
    out, names, secrets = [], [], []
    for line in data.decode("utf-8", "surrogateescape").split("\n"):
        m = ENV_LINE.match(line)
        found = wallet_values(m[2], m[3]) if m else []
        if found:
            names.append(m[2])
            secrets += [s.encode("utf-8", "surrogateescape") for s in found]
            line = m[1]
        out.append(line)
    data = "\n".join(out).encode("utf-8", "surrogateescape")
    rest = hide_text(data)  # What goes over several lines.
    return rest, names + ["a key in the text"] * (rest != data), secrets


def zeros(m):
    """The match with its one group overwritten."""
    n = m.lastindex
    if m[n][:16].lower() in PUBLISHED:
        return m[0]
    a, b = m.start(n) - m.start(), m.end(n) - m.start()
    return m[0][:a] + b"0" * (b - a) + m[0][b:]


def sub_near(pattern, data):
    """pattern.sub(zeros, data)"""
    low, found = data.lower(), []
    for word in STARTS[pattern]:
        at = low.find(word)
        while at >= 0:
            m = pattern.match(data, at)
            if m:
                found.append(m)
            at = low.find(word, at + 1)
    if not found:
        return data
    out = bytearray(data)
    for m in found:
        out[m.start() : m.end()] = zeros(m) if out[m.start() : m.end()] == m[0] else out[m.start() : m.end()]
    return bytes(out)


def ones(text):
    return re.sub(rb"\d", b"1", text.replace(b"\\n", b"\\\0")).replace(b"\\\0", b"\\n")


def hide_text(data):
    """Recovery phrases and PEM keys."""
    data = sub_near(PHRASE, data)
    if b"PRIVATE KEY-----" in data:
        body = lambda m: re.sub(rb"(\\[nr])|[A-Za-z0-9+/=]", lambda c: c[1] or b"0", m[1])  # noqa: E731
        data = PEM.sub(lambda m: m[0].replace(m[1], body(m)), data)
    return data


def mask(data, secrets, code=False):
    """Keys and sign-ins overwritten in place, so that lengths, JSON and database pages stay valid."""
    if code:
        data = NAMED_ARRAY.sub(lambda m: m[0].replace(m[1], ones(m[1])), data)
    else:
        data = ARRAY.sub(lambda m: ones(m[0]), data)
    data = sub_near(TOKEN, hide_text(sub_near(IN_CODE if code else NAMED, data)))
    return hide_known(data, secrets)


def hide_known(data, secrets):
    low = None
    for s in secrets:
        low = data.lower() if low is None else low
        s = s.lower()
        if s in low:
            data = re.sub(re.escape(s), lambda m: re.sub(rb"[0-9A-Za-z]", b"1", m[0]), data, flags=re.I)
            low = None
    gone = getattr(secrets, "gone", None)
    if gone:
        data = LOOSE.sub(lambda m: b"1" * len(m[0]) if m[1] and fingerprint(m[1]) in gone else m[0], data)
    return data


def fingerprint(secret):
    return hashlib.sha256(secret.lower()).hexdigest()


def is_wallet(data):
    """A whole file that is a Solana keypair or an encrypted Ethereum keystore."""
    if len(data) > 20000 or data.strip()[:1] not in (b"[", b"{"):
        return False
    if ARRAY.fullmatch(data.strip()):
        return True
    try:
        box = json.loads(data)
        return isinstance(box, dict) and "ciphertext" in {k.lower(): v for k, v in box.items()}.get("crypto", ())
    except (ValueError, TypeError):
        return False


TOML_KEY = re.compile(r"\s*((?:[\w-]+|\"[^\"]*\"|'[^']*')(?:\s*\.\s*(?:[\w-]+|\"[^\"]*\"|'[^']*'))*)\s*=\s*(.*)$")
TOML_SECRET = re.compile(r"token|secret|passw|credential|bearer|authorization|headers|(^|[_.\-\"'])(env|key|auth)($|[_.\-\"'])|api_?key", re.I)
LOOKS_SECRET = re.compile(r"://[^/\s\"']*:[^/\s\"']*@|[?&](?:key|token|secret)=|--?[\w-]*(?:token|key|secret|password)|bearer |\b(?:sk|pk|ghp|gho|github_pat|xox[a-z]|glpat)[-_]|eyJ|[A-Za-z0-9_\-+]{32,}", re.I)


def clean_toml(text):
    """Codex's config.toml with only the settings that surely hold no secret."""
    out, secret_table, lines = [], False, iter(text.split("\n"))
    for line in lines:
        if re.match(r"\s*\[", line):
            header = line.split("#")[0]
            # A folder's own name may contain such a word; it is no setting.
            secret_table = not header.strip().startswith("[projects.") and bool(TOML_SECRET.search(header.strip(" []")))
            if not secret_table:
                out.append(line)
            continue
        m = TOML_KEY.match(line)
        if not m:
            if not line.strip():
                out.append(line)
            continue
        name, value = m[1], m[2]
        for q in ('"""', "'''"):
            if value.startswith(q):
                while value.count(q) < 2:
                    value += "\n" + next(lines, q)
        while value.startswith("[") and value.count("[") > value.count("]"):
            value += "\n" + next(lines, "]")
        if not (secret_table or TOML_SECRET.search(name) or TOML_SECRET.search(value) or LOOKS_SECRET.search(value)):
            out.append("%s = %s" % (name, value))
    return "\n".join(out)


class Secrets(list):
    """The wallet keys of now, and the fingerprints of those that have left their .env file."""

    gone = frozenset()


def known_secrets(home, paths):
    """The wallet keys in the .env files, to find them again in other files."""
    found = set()
    for rel in paths:
        try:
            with open(os.path.join(home, rel), "rb") as f:
                found.update(blank_env(f.read())[2])
        except FileNotFoundError:
            pass
        except OSError as e:  # Its keys could then not be found elsewhere.
            raise Unreadable("%s: %s" % (rel, e.strerror))
    return Secrets(sorted(found))


def key_alone(rel, data):
    """A small file with nothing but a key or a recovery phrase in it."""
    if len(data) > 2000:
        return False
    text = data.decode("utf-8", "replace").strip()
    named = HEX.fullmatch(text) and KEY_FILE.search(rel.rsplit("/", 1)[-1])
    return bool(named or BASE58.fullmatch(text) or MARKED.fullmatch(text) or WORDS.fullmatch(text))


def clean(rel, data, secrets):
    """What may be copied of a file: (data or None, what was withheld)."""
    if rel == ".codex/config.toml":
        return clean_toml(data.decode("utf-8", "replace")).encode(), []
    if rel.split("/")[0] not in PROJECT_ROOTS:
        return mask(data, secrets), []
    if "/.git/" in rel:
        masked = URL_PASSWORD.sub(zeros, data) if rel.endswith("/config") else data
        return masked, ["a password in an address"] if masked != data else []
    if "/forge-std/" in rel:  # Its tests hold published keys.
        return data, []
    if is_wallet(data) or key_alone(rel, data):
        return None, ["the whole file"]
    if is_env(rel):
        data, names, _ = blank_env(data)
        rest = hide_known(sub_near(IN_CODE, data), secrets)  # Comments, for example.
        return rest, names + ["a key in the text"] * (rest != data and "a key in the text" not in names)
    masked = mask(data, secrets, True) if len(data) < 5_000_000 else data
    return masked, ["a key in the text"] if masked != data else []


def trusted_folders(home):
    """The folders Claude Code trusts, or None where it has no settings."""
    try:
        with open(os.path.join(home, ".claude.json")) as f:
            projects = json.load(f).get("projects") or {}
    except (OSError, ValueError):
        return None
    paths = sorted(p for p, v in projects.items() if v.get("hasTrustDialogAccepted") and os.path.isdir(p))
    return "".join(p + "\n" for p in paths).encode("utf-8", "surrogateescape")


def backup_db(src, dst):
    """What `sqlite3 src .backup` does: a consistent copy while Codex keeps writing."""
    for mode in ("ro", "rw"):
        try:
            a = sqlite3.connect("file:%s?mode=%s" % (src.replace("%", "%25").replace("?", "%3f"), mode), uri=True, timeout=20)
            b = sqlite3.connect(dst)
            try:
                a.backup(b)
            finally:
                a.close()
                b.close()
            return
        except sqlite3.OperationalError:
            if mode == "rw":
                raise
