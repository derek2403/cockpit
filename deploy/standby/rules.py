"""What the standby copies, and what never leaves a computer. Used by both directions."""
import json
import os
import re
import sqlite3
import stat

VERSION = 2  # Raise this when a rule changes, so that every file is read again.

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
    return name in STATE_NEVER or name.startswith("brain-mcp")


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


# --- Wallet keys. They stay on the Mac, also where a chat or an .env file quotes one. ---

ARRAY = re.compile(rb"\[(?:\s|\\n)*(?:\d{1,3}(?:\s|\\n)*,(?:\s|\\n)*){63}\d{1,3}(?:\s|\\n)*,?(?:\s|\\n)*\]")
QUOTE = rb"[\"'\\ ]{0,6}[:=][\"'\\ ]{0,6}"
NAMED = re.compile(
    rb"(?:[Pp]riv(?:ate)?_?[Kk]ey|secretKey|(?<!PUBLIC)(?<!API)_KEY)\w{0,12}" + QUOTE + rb"(?:0x)?([0-9a-fA-F]{64})(?![0-9a-fA-F])"
)
PHRASE = re.compile(rb"(?:mnemonic|MNEMONIC)\w{0,8}" + QUOTE + rb"((?:[a-z]{3,8} ){11,23}[a-z]{3,8})")
ENV_LINE = re.compile(r"(\s*(?:export\s+)?([A-Za-z_]\w*)\s*=\s*)(.*?)(\s*)$")
KEY_NAME = re.compile(r"KEY|PRIV|SEED|MNEMONIC|WALLET|SIGNER", re.I)
NOT_WALLET = re.compile(r"API_?KEY|PUBLIC|PUBKEY|ENCRYPTION|SESSION|AUTH", re.I)
HEX = re.compile(r"(?:0x)?([0-9a-fA-F]{64})")
BASE58 = re.compile(r"[1-9A-HJ-NP-Za-km-z]{86,88}")
WORDS = re.compile(r"(?:[a-z]{3,8} ){11,23}[a-z]{3,8}")


def is_env(rel):
    name = rel.rsplit("/", 1)[-1]
    return name.startswith(".env") or name.endswith(".env") or name == ".dev.vars"


def is_private(rel):
    """An .env file with real values, which gets mode 600."""
    return is_env(rel) and not rel.endswith((".example", ".sample", ".template"))


def wallet_value(name, value):
    """The secret in the value of an .env line, or None when it is no wallet key."""
    value = re.sub(r"\s+#.*$", "", value).strip().strip("\"'").strip()
    if ARRAY.fullmatch(value.encode("utf-8", "surrogateescape")) or WORDS.fullmatch(value):
        return value
    if KEY_NAME.search(name) and not NOT_WALLET.search(name):
        m = HEX.fullmatch(value)
        return m[1] if m else value if BASE58.fullmatch(value) else None
    return None


def blank_env(data):
    """An .env file without its wallet keys, the names it lost, and the keys."""
    out, names, secrets = [], [], []
    for line in data.decode("utf-8", "surrogateescape").split("\n"):
        m = ENV_LINE.match(line)
        secret = m and wallet_value(m[2], m[3])
        if secret:
            names.append(m[2])
            secrets.append(secret.encode("utf-8", "surrogateescape"))
            line = m[1]
        out.append(line)
    return "\n".join(out).encode("utf-8", "surrogateescape"), names, secrets


def mask(data, secrets, patterns=True):
    """Wallet keys overwritten in place, so that lengths, JSON and database pages stay valid."""

    def group(m):
        a, b = m.start(1) - m.start(), m.end(1) - m.start()
        return m[0][:a] + b"0" * (b - a) + m[0][b:]

    if patterns:
        data = ARRAY.sub(lambda m: re.sub(rb"\d", b"1", m[0].replace(b"\\n", b"\\\0")).replace(b"\\\0", b"\\n"), data)
        data = PHRASE.sub(group, NAMED.sub(group, data))
    low = None
    for s in secrets:
        low = data.lower() if low is None else low
        s = s.lower()
        if s in low:
            data = re.sub(re.escape(s), lambda m: re.sub(rb"[0-9A-Za-z]", b"1", m[0]), data, flags=re.I)
            low = None
    return data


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


def known_secrets(home, paths):
    """The wallet keys in the .env files, to find them again in other files."""
    found = set()
    for rel in paths:
        try:
            with open(os.path.join(home, rel), "rb") as f:
                found.update(blank_env(f.read())[2])
        except OSError:
            pass
    return sorted(found)


def clean(rel, data, secrets):
    """What may be copied of a file: (data or None, what was withheld)."""
    if rel == ".codex/config.toml":
        return clean_toml(data.decode("utf-8", "replace")).encode(), []
    if rel.split("/")[0] not in PROJECT_ROOTS:
        return mask(data, secrets), []
    if "/.git/" in rel:
        return data, []
    if is_wallet(data):
        return None, ["the whole file"]
    if is_env(rel):
        data, names, _ = blank_env(data)
        return mask(data, secrets), names
    masked = mask(data, secrets, False) if len(data) < 5_000_000 else data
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
