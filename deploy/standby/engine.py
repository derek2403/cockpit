"""Reads a home folder into a copy, and keeps copies. docs/FALLBACK.md describes the formats."""
import calendar
import contextlib
import fcntl
import hashlib
import json
import os
import re
import shutil
import sqlite3
import stat
import subprocess
import tempfile
import time
import unicodedata
from concurrent.futures import ThreadPoolExecutor

import rules

COPY_ID = re.compile(r"\d{8}T\d{6}\.\d{3}Z-(mac|server)-[0-9a-f]{6}")
BLOCK = 1 << 20
BIG = 256 << 20
KEEP_LAST, KEEP_DAYS = 3, 14
MIN_FREE = 5 << 30


class Stop(Exception):
    """An expected reason to end, told in one line."""


def now():
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


def new_id(host):
    t = time.time()
    return "%s.%03dZ-%s-%s" % (time.strftime("%Y%m%dT%H%M%S", time.gmtime(t)), t % 1 * 1000, host, os.urandom(3).hex())


def read_json(path, default=None):
    try:
        with open(path) as f:
            return json.load(f)
    except FileNotFoundError:
        return default


def write_json(path, value):
    tmp = "%s.new-%d" % (path, os.getpid())
    with open(tmp, "w") as f:
        json.dump(value, f, indent=None if len(value.get("files", value.get("have", ()))) else 1)
        f.write("\n")
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, path)
    folder = os.open(os.path.dirname(path), os.O_RDONLY)
    try:
        os.fsync(folder)  # Or a power cut could bring the old file back.
    finally:
        os.close(folder)


def read_role(folder):
    """role.json as cockpit writes it. Without the file the Mac is active."""
    try:
        role = read_json(os.path.join(folder, "role.json"))
        if role is None:
            return {"active": "mac", "phase": "active", "switch": None, "base": None}
        if role["active"] not in ("mac", "server") or role.get("phase") not in ("active", "returning", "split"):
            raise ValueError
        return role
    except (ValueError, KeyError, TypeError, AttributeError):
        raise Stop("role.json in %s is not valid, so nothing is changed" % folder)


def lock(path, wait):
    f = open(path, "a")
    end = time.time() + wait
    while True:
        try:
            fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return f
        except OSError:
            if time.time() >= end:
                raise Stop("%s is locked by another run" % path)
            time.sleep(0.2)


def file_hash(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(BLOCK), b""):
            h.update(block)
    return h.hexdigest()


def by_part(entries):
    parts = {}
    for rel, e in entries.items():
        parts.setdefault(rules.part_of(rel, e[0]), {})[rel] = e
    return parts


def digest(entries):
    h = hashlib.sha256()
    for rel in sorted(entries):
        h.update(json.dumps([rel, entries[rel]]).encode())
    return h.hexdigest()


# An entry is [kind, mode, mtime in ns, size, sha256 or link target]. Folders and links have no times.


class Reader:
    """Reads a home folder and hands on what differs from `have`, which the receiver has already."""

    def __init__(self, home, homes, seen, tmp, known=None):
        """known: a file with the fingerprints of all wallet keys so far. One that has left its .env
        file is still in chats and code."""
        self.home, self.homes, self.tmp = home, homes, tmp
        self.old_seen, self.seen = seen, {}
        self.entries, self.problems, self.withheld = {}, {}, {}
        items = [r for p, r, k in rules.listing(home, homes) if k == "f" and "/.git/" not in r and rules.is_env(r)]
        self.secrets = rules.known_secrets(home, [r for r in items if r.split("/")[0] in rules.PROJECT_ROOTS])
        if known:
            before = set(read_json(known, {}).get("sha256", []))
            now_ = {rules.fingerprint(s) for s in self.secrets}
            self.secrets.gone = frozenset(before - now_)
            if now_ - before:
                write_json(known, {"sha256": sorted(before | now_)})
        marks = [m.encode() for m in sorted(self.secrets.gone)]
        self.rule = hashlib.sha256(b"\0".join([str(rules.VERSION).encode(), *self.secrets, *marks])).hexdigest()[:16]
        if self.old_seen.get("rule") != self.rule:
            self.old_seen = {"rule": self.rule, "files": {}}

    def content(self, rel, st):
        """(bytes or None for a big file, sha, size, withheld) of what may be copied."""
        path = os.path.join(self.home, rel)
        if st.st_size > BIG and rel.split("/")[0] in rules.PROJECT_ROOTS:
            return None, file_hash(path), st.st_size, []
        with open(path, "rb") as f:
            data = f.read()
        data, held = rules.clean(rel, data, self.secrets)
        if data is None:
            return None, None, 0, held
        return data, hashlib.sha256(data).hexdigest(), len(data), held

    def database(self, rel):
        fd, tmp = tempfile.mkstemp(dir=self.tmp)
        os.close(fd)
        try:
            rules.backup_db(os.path.join(self.home, rel), tmp)
            with open(tmp, "rb") as f:
                data = rules.mask(f.read(), self.secrets)
        finally:
            for end in ("", "-wal", "-shm", "-journal"):
                if os.path.exists(tmp + end):
                    os.unlink(tmp + end)
        return data, hashlib.sha256(data).hexdigest(), len(data), []

    def run(self, have, blobs):
        """Yields (message, data or None or a path). Fills entries, problems and withheld."""
        at = {}
        for rel, e in have.items():
            if e[0] == "f":
                at.setdefault(e[4], rel)
        blobs = set(blobs)
        for part, rel, kind in rules.listing(self.home, self.homes):
            if kind == "!":
                self.problems[part] = rel
                continue
            try:
                item = self.entry(rel, kind, have)
            except FileNotFoundError:
                continue  # Deleted meanwhile.
            except (OSError, sqlite3.Error) as err:
                self.problems[part] = "%s: %s" % (rel, getattr(err, "strerror", None) or err)
                continue
            if item is None:
                continue
            e, load = item
            self.entries[rel] = e
            old = have.get(rel)
            if old == e:
                continue
            msg = {"t": "e", "p": rel, "e": e}
            if e[0] != "f" or e[4] in at or e[4] in blobs:
                yield msg, None
                continue
            data = load()
            if data is None:
                msg["n"] = e[3]
                yield msg, os.path.join(self.home, rel)
            else:
                if hashlib.sha256(data).hexdigest() != e[4]:  # It changed since; take the newer content.
                    e = self.entries[rel] = msg["e"] = [e[0], e[1], e[2], len(data), hashlib.sha256(data).hexdigest()]
                    self.seen.pop(rel, None)
                if old and old[0] == "f" and 0 < old[3] < e[3] and hashlib.sha256(data[: old[3]]).hexdigest() == old[4]:
                    msg["from"], data = old[3], data[old[3] :]
                msg["n"] = len(data)
                yield msg, data
            blobs.add(e[4])
        for folder in (".claude/projects", ".cockpit/state"):
            if folder in have and folder not in self.entries:
                self.problems.setdefault(rules.part_of(folder, "d"), "%s is gone" % folder)
        gone = [r for r, e in have.items() if r not in self.entries and rules.part_of(r, e[0]) not in self.problems]
        if gone:
            yield {"t": "gone", "p": gone}, None

    def entry(self, rel, kind, have):
        path = os.path.join(self.home, rel)
        if rel == rules.TRUSTED:
            data = rules.trusted_folders(self.home)
            if data is not None:
                sha, old = hashlib.sha256(data).hexdigest(), have.get(rel)
                mtime = old[2] if old and old[4] == sha else time.time_ns()
                return ["f", 0o600, mtime, len(data), sha], lambda: data
        st = os.lstat(path)
        if kind == "l":
            return ["l", 0, 0, 0, os.readlink(path)], None
        if kind == "d":
            return ["d", st.st_mode & 0o777 | 0o700, 0, 0, ""], None
        db = rel.startswith(".codex/") and rel[7:] in rules.CODEX_DBS
        key = [st.st_size, st.st_mtime_ns, st.st_ctime_ns, st.st_ino]
        mtime = st.st_mtime_ns
        if db:
            try:
                wal = os.lstat(path + "-wal")
                key += [wal.st_size, wal.st_mtime_ns if wal.st_size else 0]
                mtime = max(mtime, wal.st_mtime_ns if wal.st_size else 0)
            except FileNotFoundError:
                pass
        read = (lambda: self.database(rel)) if db else (lambda: self.content(rel, st))
        old = self.old_seen["files"].get(rel)
        data, again = None, st
        if old and old[0] == key:
            _, sha, size, held = old
            self.seen[rel] = old
        else:
            for _ in range(3):
                if again is not st:
                    st = again
                    key, mtime = [st.st_size, st.st_mtime_ns, st.st_ctime_ns, st.st_ino], st.st_mtime_ns
                data, sha, size, held = read()
                again = os.lstat(path)
                if db or [again.st_size, again.st_mtime_ns] == [st.st_size, st.st_mtime_ns]:
                    self.seen[rel] = [key, sha, size, held]
                    break
            # Still being written: not remembered, so the next copy reads it again.
        if held:
            self.withheld[rel] = held
        if sha is None:
            return None
        mode = 0o600 if db or rules.is_private(rel) else st.st_mode & 0o777
        return ["f", mode, mtime, size, sha], lambda: data if data is not None else read()[0]

    def parts(self):
        out = {p: {"digest": digest(e)} for p, e in by_part(self.entries).items()}
        for p, why in self.problems.items():
            out[p] = {"problem": why}
        return out


def send(out, msg, data=None):
    out.write(json.dumps(msg).encode() + b"\n")
    if isinstance(data, str):
        left = msg["n"]
        with open(data, "rb") as f:
            while left:
                block = f.read(min(BLOCK, left)) or b"\0" * min(BLOCK, left)  # It shrank; the hash will tell.
                out.write(block)
                left -= len(block)
    elif data is not None:
        out.write(data)


def receive(inp):
    """The messages of a stream as (message, function that reads its data in blocks)."""
    while True:
        line = inp.readline()
        if not line.endswith(b"\n"):
            raise Stop("the connection ended half way")
        msg = json.loads(line)
        left = [msg.get("n", 0)]

        def blocks():
            while left[0]:
                block = inp.read(min(BLOCK, left[0]))
                if not block:
                    raise Stop("the connection ended half way")
                left[0] -= len(block)
                yield block

        yield msg, blocks
        for _ in blocks():
            pass
        if msg["t"] == "end":
            return


def place(root, rel, e, write):
    """Creates one entry below root, whose parent exists."""
    path = os.path.join(root, rel)
    if e[0] == "d":
        os.makedirs(path, exist_ok=True)
        os.chmod(path, e[1])
    elif e[0] == "l":
        os.symlink(e[4], path)
    else:
        write(path)
        os.chmod(path, e[1])
        os.utime(path, ns=(e[2], e[2]))


def remove_tree(path):
    if os.path.lexists(path):
        shutil.rmtree(path)


def sync(path):
    subprocess.run(["sync"] if os.uname().sysname == "Darwin" else ["sync", "-f", path], check=False)


def check_names(entries):
    for rel, e in entries.items():
        if not rules.allowed(rel) or e[0] not in ("d", "f", "l"):
            raise Stop("this name may not be copied: %s" % rel)
        parent = os.path.dirname(rel)
        if parent and entries.get(parent, "-")[0] != "d":
            raise Stop("this name has no folder: %s" % rel)


@contextlib.contextmanager
def without_config(git_dir):
    """The shared part of a git folder with a config of our own. The repository's config can name
    programs that git runs, and whoever works in home can write it."""

    def setting(key):
        cmd = ["git", "config", "--no-includes", "--file", os.path.join(git_dir, "config"), "--get", key]
        return subprocess.run(cmd, cwd="/", stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=60).stdout.strip()

    with tempfile.TemporaryDirectory() as tmp:
        for name in ("objects", "reftable", "logs", "shallow", "worktrees"):
            if os.path.lexists(os.path.join(git_dir, name)):
                os.symlink(os.path.join(git_dir, name), os.path.join(tmp, name))
        # Copied, as git fsck does not accept links for these.
        if rules.kind_of(os.path.join(git_dir, "refs")) == "d":
            shutil.copytree(os.path.join(git_dir, "refs"), os.path.join(tmp, "refs"), symlinks=True)
        if rules.kind_of(os.path.join(git_dir, "packed-refs")) == "f":
            shutil.copyfile(os.path.join(git_dir, "packed-refs"), os.path.join(tmp, "packed-refs"))
        lines = ["[core]", "repositoryformatversion = 1", "bare = false", "[extensions]"]
        for key, known in (("objectFormat", ("sha1", "sha256")), ("refStorage", ("files", "reftable"))):
            if setting("extensions." + key) in known:
                lines.append("%s = %s" % (key, setting("extensions." + key)))
        if setting("extensions.partialClone"):  # Objects may be missing; the remote has no address here.
            lines.append("partialClone = none")
        with open(os.path.join(tmp, "config"), "w") as f:
            f.write("\n".join(lines) + "\n")
        yield tmp


def git(git_dir, common, *args):
    """common comes from without_config()."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(GIT_DIR=git_dir, GIT_COMMON_DIR=common, GIT_NO_LAZY_FETCH="1", GIT_OPTIONAL_LOCKS="0", GIT_CONFIG_NOSYSTEM="1", LC_ALL="C")
    cmd = ["git", "-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "protocol.allow=never", *args]
    p = subprocess.run(cmd, env=env, cwd="/", stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=600)
    return p.returncode, p.stdout.decode("utf-8", "surrogateescape"), p.stderr.decode("utf-8", "replace")


def staged(git_dir, common, has_head):
    if has_head:
        _, out, _ = git(git_dir, common, "diff-index", "--cached", "--raw", "--no-renames", "--abbrev=64", "-z", "HEAD")
        a = out.split("\0")
        return [a[i][1:] + "\t" + a[i + 1] for i in range(0, len(a) - 1, 2)]
    return [x for x in git(git_dir, common, "ls-files", "-s", "-z")[1].split("\0") if x]


def describe_repo(git_dir, common):
    def head(d):
        code, out, _ = git(d, common, "rev-parse", "--verify", "-q", "HEAD")
        return out.strip() if code == 0 else None

    def refs(prefix):
        lines = git(git_dir, common, "for-each-ref", "--format=%(objectname) %(refname)", prefix)[1].splitlines()
        return {x.split(" ", 1)[1][len(prefix) :]: x.split(" ", 1)[0] for x in lines}

    with open(os.path.join(git_dir, "HEAD")) as f:
        info = {"head": head(git_dir), "head_ref": f.read().strip()}
    info["branches"], info["tags"] = refs("refs/heads/"), refs("refs/tags/")
    code, out, _ = git(git_dir, common, "log", "-g", "--format=%H", "refs/stash", "--")
    info["stashes"] = out.split() if code == 0 else []
    info["staged"] = staged(git_dir, common, info["head"])
    info["worktrees"] = {}
    base = os.path.join(git_dir, "worktrees")
    for name in sorted(os.listdir(base)) if os.path.isdir(base) else []:
        d = os.path.join(base, name)
        try:
            with open(os.path.join(d, "gitdir")) as f:
                where = os.path.dirname(f.read().strip())
            with open(os.path.join(d, "HEAD")) as f:
                ref = f.read().strip()
        except OSError:
            continue
        h = head(d)
        info["worktrees"][name] = {"path": where, "head": h, "head_ref": ref, "staged": staged(d, common, h)}
    return info


class Store:
    """The history of copies, the working copy in home, and the control folder."""

    def __init__(self, home, control, history):
        self.home, self.control, self.history = (os.path.abspath(p) for p in (home, control, history))
        self.incoming = os.path.join(self.history, "incoming")
        self.blobs = os.path.join(self.incoming, "blobs")

    def open(self, wait=300):
        os.umask(0o077)
        for d in (self.home, self.control, self.history, self.blobs):
            os.makedirs(d, exist_ok=True)
        self.locked = lock(os.path.join(self.history, "lock"), wait)
        for name in os.listdir(self.incoming):
            if name != "blobs":
                remove_tree(os.path.join(self.incoming, name))
        for name in os.listdir(self.blobs):  # Of a transfer that broke off, perhaps with the power.
            if file_hash(os.path.join(self.blobs, name)) != name:
                os.unlink(os.path.join(self.blobs, name))
        for place_ in (self.history, self.home):
            if shutil.disk_usage(place_).free < MIN_FREE:
                raise Stop("less than 5 GB is free on the disk of %s" % place_)

    def copies(self, kind="copies"):
        try:
            return sorted(n for n in os.listdir(os.path.join(self.history, kind)) if COPY_ID.fullmatch(n))
        except FileNotFoundError:
            return []

    def path(self, copy):
        for kind in ("copies", "late"):
            p = os.path.join(self.history, kind, copy)
            if COPY_ID.fullmatch(copy) and os.path.isfile(os.path.join(p, "manifest.json")):
                return p
        return None

    def find(self, name):
        if name == "latest":
            name = (self.copies() or [""])[-1]
        p = self.path(name.rsplit("/", 1)[-1])
        if not p:
            raise Stop("there is no copy %s" % name)
        return p

    def newest(self, host):
        return max((c for k in ("copies", "late") for c in self.copies(k) if "-%s-" % host in c), default=None)

    # --- Taking a copy in ---

    def take(self, inp, host, base_id, base):
        """Reads a stream that was made against the copy base_id, and publishes what is good."""
        new = dict(base)
        for msg, blocks in receive(inp):
            if msg["t"] == "e":
                new[msg["p"]] = msg["e"]
                if "n" in msg:
                    self.blob(msg, blocks, base_id, base)
            elif msg["t"] == "gone":
                for rel in msg["p"]:
                    new.pop(rel, None)
        meta = msg["meta"]
        if not COPY_ID.fullmatch(meta["id"]) or meta["host"] != host or self.path(meta["id"]):
            raise Stop("the copy has no valid id")
        return self.publish(meta, msg["parts"], new, base_id, base)

    def blob(self, msg, blocks, base_id, base):
        """Stores the content under its hash. A wrong hash is not stored, and spoils its part later."""
        want = msg["e"][4]
        if not re.fullmatch(r"[0-9a-f]{64}", want):
            raise Stop("a file has no valid hash")
        tmp, h = os.path.join(self.incoming, "blob"), hashlib.sha256()
        with open(tmp, "wb") as out:
            if "from" in msg:
                with open(os.path.join(self.path(base_id), "files", msg["p"]), "rb") as old:
                    left = msg["from"]
                    while left:
                        block = old.read(min(BLOCK, left))
                        if not block:
                            break
                        h.update(block)
                        out.write(block)
                        left -= len(block)
            for block in blocks():
                h.update(block)
                out.write(block)
        if h.hexdigest() == want:
            os.replace(tmp, os.path.join(self.blobs, want))
        else:
            os.unlink(tmp)

    def publish(self, meta, parts, new, base_id, base):
        base_dir = self.path(base_id) if base_id else None
        old = read_json(os.path.join(base_dir, "manifest.json")) if base_dir else {"parts": {}, "projects": {}}
        work = os.path.join(self.incoming, meta["id"])
        tree = os.path.join(work, "files")
        os.makedirs(tree)
        shas = {}
        for rel, e in base.items():
            if e[0] == "f":
                shas.setdefault(e[4], os.path.join(base_dir, "files", rel))
        mine, theirs = by_part(new), by_part(base)
        final, state, projects, unchecked = {}, {}, {}, []

        def build(entries):
            for rel in sorted(entries):
                e = entries[rel]
                if e[0] == "f" and base.get(rel) == e:
                    os.makedirs(os.path.dirname(os.path.join(tree, rel)), exist_ok=True)
                    os.link(os.path.join(base_dir, "files", rel), os.path.join(tree, rel))
                    continue

                def write(path):
                    blob = os.path.join(self.blobs, e[4])
                    if e[4] in shas:
                        shutil.copyfile(shas[e[4]], path)
                    elif os.path.exists(blob):
                        os.replace(blob, path)
                        shas[e[4]] = path
                    else:
                        raise Stop("%s did not arrive whole" % rel)

                os.makedirs(os.path.dirname(os.path.join(tree, rel)), exist_ok=True)
                place(tree, rel, e, write)

        def unbuild(entries):
            for rel in sorted(entries, reverse=True):
                p = os.path.join(tree, rel)
                kind = rules.kind_of(p)
                if kind == "d":
                    try:
                        os.rmdir(p)
                    except OSError:
                        pass
                elif kind:
                    sha = entries[rel][4]
                    if kind == "f" and shas.get(sha) == p:  # Another part may hold the same content.
                        os.replace(p, os.path.join(self.blobs, sha))
                        del shas[sha]
                    else:
                        os.unlink(p)

        def judge(part):
            entries, told = mine.get(part, {}), parts[part]
            if told.get("problem"):
                return told["problem"], None
            if digest(entries) != told["digest"]:
                return "it did not arrive as it was sent", None
            try:
                check_names({**entries, **{r: e for r, e in new.items() if e[0] == "d" and "/" not in r}})
                build(entries)
                changed = [r for r in entries if entries[r] != base.get(r)]
                gone = [r for r in theirs.get(part, ()) if r not in entries]
                problem, info = self.check(tree, part, entries, changed, gone, old, meta["host"] == "server")
                if problem and meta["host"] == "server" and part.split("/")[0] in rules.PROJECT_ROOTS:
                    # The only version of this work. It is kept as it is, and never installed by itself.
                    unchecked.append(part)
                    return None, None
                return problem, info
            except Stop as err:
                return str(err), None

        for part in sorted(parts):
            problem, info = judge(part)
            was = old["parts"].get(part)
            if problem:
                unbuild(mine.get(part, {}))
                if not was or not was.get("copy"):
                    state[part] = {"ok": False, "problem": problem, "copy": None, "good_at": None}
                    continue
                build(theirs.get(part, {}))
                final.update(theirs.get(part, {}))
                state[part] = {"ok": False, "problem": problem, "copy": was["copy"], "good_at": was["good_at"]}
                info = old["projects"].get(part)
            else:
                final.update(mine.get(part, {}))
                state[part] = {"ok": True, "copy": meta["id"], "good_at": meta["at"]}
            if info is not None:
                projects[part] = info
        if not any(s["ok"] for s in state.values()):
            raise Stop("no part is good: " + "; ".join("%s: %s" % (p, s["problem"]) for p, s in state.items()))
        meta = {**meta, "unchecked": unchecked}
        write_json(os.path.join(work, "manifest.json"), {**meta, "parts": state, "projects": projects, "files": final})
        sync(work)
        if meta["host"] == "server":
            os.makedirs(os.path.join(self.history, "copies"), exist_ok=True)
            os.rename(work, os.path.join(self.history, "copies", meta["id"]))
            return {"copy": meta["id"], "at": meta["at"], "host": "server", "parts": state}
        return self.settle(work, meta, state, final)

    def check(self, tree, part, entries, changed, gone, old, ours):
        """(problem or None, what git says about a project)"""
        if part in ("claude", "codex", "cockpit"):
            for rel in changed:
                path = os.path.join(tree, rel)
                if entries[rel][0] != "f":
                    continue
                if rel.endswith(".sqlite"):
                    try:
                        db = sqlite3.connect("file:%s?immutable=1" % path.replace("%", "%25").replace("?", "%3f"), uri=True)
                        try:
                            answer = db.execute("PRAGMA quick_check").fetchone()[0]
                        finally:
                            db.close()
                    except sqlite3.Error as e:
                        answer = str(e)
                    if answer != "ok":
                        return "%s: %s" % (rel, answer), None
                elif ours and rel.endswith(".jsonl"):
                    continue  # A turn that was cut off leaves half a line, which Claude and Codex skip.
                elif rel.endswith((".json", ".jsonl")) and not rel.startswith((".claude/file-history/", ".cockpit/state/uploads/")):
                    problem = bad_json(path, rel.endswith(".jsonl"))
                    if problem:
                        return "%s: %s" % (rel, problem), None
            return None, None
        dirs = []
        for rel, e in entries.items():
            if rel.endswith("/HEAD") and "/.git/" in rel and entries.get(rel[:-4] + "objects", "-")[0] == "d":
                dirs.append(rel[:-5])
        touched = [r for r in changed + gone if "/.git/" in r + "/"]
        known = old["projects"].get(part)
        if known is not None and not touched and set(known) == {os.path.relpath(d, part) for d in dirs}:
            return None, known

        def look(d):
            path = os.path.join(tree, d)
            with without_config(path) as common:
                code, _, err = git(path, common, "fsck", "--connectivity-only", "--no-dangling", "--no-progress")
                if code:
                    return "%s: git fsck: %s" % (d, (err.strip().splitlines() or ["exit %d" % code])[0]), None
                return None, describe_repo(path, common)

        with ThreadPoolExecutor(4) as pool:
            answers = list(pool.map(look, dirs))
        for problem, _ in answers:
            if problem:
                return problem, None
        return None, {os.path.relpath(d, part): info for d, (_, info) in zip(dirs, answers)}

    # --- Publishing, home and status ---

    def settle(self, work, meta, state, entries):
        """The role decides, under the lock that cockpit takes to switch, where the copy goes."""
        with lock(os.path.join(self.control, "lock"), 120):
            late = why = None
            try:
                role = read_role(self.control)
                if role["active"] == "server" or role["phase"] == "split":
                    late = why = "the server is active" if role["active"] == "server" else "the two sides are split"
            except Stop as e:
                role, late, why = None, True, str(e)
            kind = "late" if late else "copies"
            os.makedirs(os.path.join(self.history, kind), exist_ok=True)
            os.rename(work, os.path.join(self.history, kind, meta["id"]))
            status = self.publish_home(meta, state, entries, why if late else None)
            for name in os.listdir(self.blobs):
                os.unlink(os.path.join(self.blobs, name))
            if role is not None:
                self.prune(role)
            return status

    def publish_home(self, meta, state, entries, late=None):
        status = {"copy": meta["id"], "at": meta["at"], "host": meta["host"], "home": "unchanged"}
        status.update(parts=state, withheld=meta.get("withheld", {}))
        if late:
            status["late"] = late
        else:
            try:
                status["home_problems"], status["put_aside"] = self.apply(meta, entries)
                status["home"] = "partly updated" if status["home_problems"] else "up to date"
            except (OSError, Stop, rules.Unreadable) as e:
                status["home"] = "not updated: %s" % e
        status["error"] = None
        try:  # What the container has found out about itself stays.
            status["checks"] = read_json(os.path.join(self.control, "status.json"))["checks"]
        except (OSError, ValueError, KeyError, TypeError):
            pass
        write_json(os.path.join(self.control, "status.json"), status)
        return status

    def finish(self):
        """Completes a copy into home that was cut off, from the history. The Mac may be down for good."""
        with lock(os.path.join(self.control, "lock"), 120):
            role, note = read_role(self.control), read_json(os.path.join(self.control, "home.json")) or {}
            path = self.path(note.get("copy") or "")
            if note.get("state") != "applying" or not path or (role["active"], role["phase"]) != ("mac", "active"):
                return None
            manifest = read_json(os.path.join(path, "manifest.json"))
            return self.publish_home(manifest, manifest["parts"], manifest["files"])

    def no_links(self):
        """The top folders must be real, or a change to home would land where a link leads."""
        for top in (*rules.PROJECT_ROOTS, ".claude", ".codex", ".cockpit", ".cockpit/standby"):
            if os.path.islink(os.path.join(self.home, top)):
                raise Stop("%s in home is a link" % top)

    def apply(self, meta, entries):
        self.no_links()
        note = os.path.join(self.control, "home.json")
        was = read_json(note) or {}
        done = was.get("state") == "complete" and self.path(was.get("copy") or "")
        before = read_json(os.path.join(done, "manifest.json"))["files"] if done else None
        there = {}
        if rules.kind_of(os.path.join(self.home, "Developer")) == "d":
            for part, rel, kind in rules.listing(self.home, [meta["home"]]):
                if kind == "!":
                    raise Stop(rel)
                there[rel] = kind
        there = {r: k for r, k in there.items() if os.path.lexists(os.path.join(self.home, r))}

        def same(rel, e):
            p = os.path.join(self.home, rel)
            if there.get(rel) != e[0]:
                return False
            if e[0] == "l":
                return os.readlink(p) == e[4]
            st = os.lstat(p)
            return st.st_mode & 0o777 == e[1] and (e[0] == "d" or [st.st_mtime_ns, st.st_size] == [e[2], e[3]])

        if before is not None:
            drift = [r for r, k in there.items() if k != "d" and (r not in before or not same(r, before[r]))]
            if drift:  # Somebody worked in home. Nothing is overwritten before that is in the history.
                self.keep([meta["home"]], {"why": "home had changed before %s" % meta["id"]})
        elif there and was:  # Half written, perhaps with work of somebody in between.
            self.keep([meta["home"]], {"why": "home was incomplete before %s" % meta["id"]})
        put_aside, kept = [], os.path.join(self.control, "kept", meta["id"])

        def aside(rel, move):
            to = os.path.join(kept, rel)
            os.makedirs(os.path.dirname(to), exist_ok=True)
            while os.path.lexists(to):  # From a run that was cut off.
                to += "~"
            if move:
                shutil.move(os.path.join(self.home, rel), to)
            else:
                shutil.copyfile(os.path.join(self.home, rel), to)
            put_aside.append(rel)

        def holds_key(rel, e):
            """A wallet key that somebody entered here. No copy has it."""
            p = os.path.join(self.home, rel)
            if there.get(rel) != "f" or rel.split("/")[0] not in rules.PROJECT_ROOTS or "/.git/" in rel:
                return False
            old = before.get(rel) if before else None
            if (old and same(rel, old)) or (e and same(rel, e)) or os.path.getsize(p) >= 5_000_000:
                return False
            with open(p, "rb") as f:
                return bool(rules.clean(rel, f.read(), [])[1])

        info = {k: meta.get(k) for k in ("commit", "claude", "codex")}
        info.update(copy=meta["id"], home=meta["home"])
        write_json(note, {**info, "state": "applying", "at": now()})
        tmp = os.path.join(self.control, "tmp")
        remove_tree(tmp)
        os.makedirs(tmp)
        problems = []
        for rel in sorted(there, reverse=True):
            p = os.path.join(self.home, rel)
            if rel in entries and entries[rel][0] == there[rel]:
                continue
            if there[rel] == "d":
                try:
                    os.rmdir(p)
                except OSError:
                    pass  # It still holds something that is not on the list.
            elif not (there[rel] == "f" and rel not in entries and "/.git/" not in rel and os.path.getsize(p) < 20000 and self.wallet(p)):
                if rel not in entries and holds_key(rel, None):
                    aside(rel, False)
                os.unlink(p)
        files = os.path.join(self.path(meta["id"]), "files")
        for rel in sorted(entries):
            e, p, new = entries[rel], os.path.join(self.home, rel), os.path.join(tmp, "new")
            if same(rel, e) and (e[0] != "f" or (before and before.get(rel) == e) or file_hash(p) == e[4]):
                continue
            try:
                if e[0] == "d":
                    if rules.kind_of(p) != "d":
                        os.mkdir(p)
                    os.chmod(p, e[1])
                    continue
                if rules.kind_of(p) == "d":  # It still holds something that is not on the list.
                    aside(rel, True)
                elif holds_key(rel, e):
                    aside(rel, False)
                place(tmp, "new", e, lambda q: shutil.copyfile(os.path.join(files, rel), q))
                os.replace(new, p)
                if rel.endswith(".sqlite") and rel.startswith(".codex/"):
                    for end in ("-wal", "-shm", "-journal"):  # They belong to the replaced database.
                        if os.path.exists(p + end):
                            os.unlink(p + end)
            except OSError as err:
                problems.append("%s: %s" % (rel, err.strerror))
                remove_tree(new) if rules.kind_of(new) == "d" else os.path.lexists(new) and os.unlink(new)
        remove_tree(tmp)
        sync(self.home)
        write_json(note, {**info, "state": "applying" if problems else "complete", "at": now(), "problems": problems[:20]})
        return problems[:20], put_aside

    @staticmethod
    def wallet(path):
        with open(path, "rb") as f:
            return rules.is_wallet(f.read())

    def keep(self, homes=(), extra=None):
        """Puts home itself into the history, by the same rules. Cockpit may hold control/lock meanwhile."""
        self.no_links()
        base_id = self.newest("server") or self.newest("mac")
        base = read_json(os.path.join(self.path(base_id), "manifest.json")) if base_id else {"files": {}}
        homes = [*homes, *([base["home"]] if base.get("home") else [])]
        reader = Reader(self.home, homes, {}, self.incoming)
        done = read_json(os.path.join(self.control, "home.json")) or {}
        try:
            switch = read_role(self.control).get("switch")
        except Stop:
            switch = None
        new = dict(base["files"])
        for msg, data in reader.run(base["files"], os.listdir(self.blobs)):
            if msg["t"] == "gone":
                for rel in msg["p"]:
                    new.pop(rel, None)
                continue
            new[msg["p"]] = msg["e"]
            if data is not None:
                if isinstance(data, str):
                    with open(data, "rb") as f:
                        self.blob(msg, lambda: iter(lambda: f.read(BLOCK), b""), base_id, base["files"])
                else:
                    self.blob(msg, lambda: iter([data]), base_id, base["files"])
        meta = {"id": new_id("server"), "host": "server", "home": homes[0] if homes else self.home, "at": now()}
        meta.update(switch=switch, last=False, withheld=reader.withheld, from_home=done.get("copy"))
        meta.update({k: done.get(k) for k in ("commit", "claude", "codex")}, **(extra or {}))
        status = self.publish(meta, reader.parts(), new, base_id, base["files"])
        if extra and any(not p["ok"] for p in status["parts"].values()):
            raise Stop("home had changed and could not be kept whole: see copy %s" % meta["id"])
        return status

    def prune(self, role):
        """The last 3 of each side and one a day for 14 days; never a base, nor what home was made from."""
        fixed = {role.get("base"), (read_json(os.path.join(self.control, "home.json")) or {}).get("copy")}
        fixed.update(read_json(os.path.join(self.history, "case-conflicts.json"), {}))
        for entry in read_json(os.path.join(self.history, "returns.json"), {}).values():
            fixed.update((entry["base"], entry["final"]))
        today = calendar.timegm(time.gmtime()) // 86400
        for kind in ("copies", "late"):
            for host in ("mac", "server"):
                names = [c for c in self.copies(kind) if "-%s-" % host in c]
                keep = set(names[-KEEP_LAST:]) | fixed
                days = {}
                for c in names:
                    day = calendar.timegm(time.strptime(c[:8], "%Y%m%d")) // 86400
                    if today - day < KEEP_DAYS:
                        days[day] = c
                keep |= set(days.values())
                for c in names:
                    if c in keep:
                        continue
                    p = os.path.join(self.history, kind, c)
                    about = read_json(os.path.join(p, "manifest.json"), {})
                    if (kind == "late" and about.get("last")) or (about.get("why") or "").startswith("home had changed"):
                        continue  # The Mac's final copy, or what was found in home, may hold work that is nowhere else.
                    os.rename(p, os.path.join(self.incoming, c))
                    remove_tree(os.path.join(self.incoming, c))

    def confirm_return(self, copy):
        path = os.path.join(self.history, "returns.json")
        pins = read_json(path, {})
        with lock(os.path.join(self.control, "lock"), 60):
            role = read_role(self.control)
            if role["active"] != "mac" or role["phase"] != "active":
                raise Stop("the Mac is not active")
            final = read_json(os.path.join(self.control, "final.json"), {})
            note = read_json(os.path.join(self.control, "home.json"), {})
            if (final.get("switch"), final.get("copy")) == (role.get("parent"), copy) and note.get("copy") == final["base"]:
                write_json(os.path.join(self.control, "home.json"), {**note, "copy": copy})
            if pins.get(role.get("parent"), {}).get("final") == copy:
                del pins[role["parent"]]
                write_json(path, pins)
            elif copy in [p["final"] for p in pins.values()]:
                raise Stop("the switch changed")

    def return_home(self, switch, base, inp, out):
        # History lock first, then control, exactly as for a normal copy.
        path = os.path.join(self.history, "returns.json")
        with lock(os.path.join(self.control, "lock"), 60):
            role = read_role(self.control)
            if (role["active"], role["phase"], role["switch"], role["base"]) != ("server", "returning", switch, base):
                raise Stop("the return is no longer current")
            if read_json(os.path.join(self.control, "drained.json")) != switch:
                raise Stop("the server has not confirmed shutdown")
            pins = read_json(path, {})
            if switch not in pins:
                status = self.keep(extra={"why": "return to the Mac"})
                pins[switch] = {"base": base, "final": status["copy"]}
                write_json(path, pins)
            # Once the Mac is active, home is as this copy has it. Cockpit cannot see the history.
            write_json(os.path.join(self.control, "final.json"), {"switch": switch, "base": base, "copy": pins[switch]["final"]})
            roots = {name: self.find(copy) for name, copy in pins[switch].items()}
            manifests = {name: read_json(os.path.join(root, "manifest.json")) for name, root in roots.items()}
            if manifests["final"]["from_home"] != base:
                raise Stop("the server was made from another copy")
            # A case-sensitive server can hold a tree the Mac cannot even
            # stage. Keep its only complete version beyond confirmation.
            collisions = case_conflicts(manifests["final"]["files"])
            if collisions:
                index = os.path.join(self.history, "case-conflicts.json")
                saved = read_json(index, {})
                saved[manifests["final"]["id"]] = collisions
                write_json(index, saved)
        send(out, manifests)
        out.flush()
        for name, rel in json.loads(inp.readline())["need"]:
            e = manifests[name]["files"][rel]
            if e[0] != "f" or not rules.allowed(rel) or (excluded(rel) and name != "final"):
                raise Stop("invalid request for file content")
            send(out, {"t": "e", "key": [name, rel], "n": e[3]}, os.path.join(roots[name], "files", rel))
        send(out, {"t": "end"})

    def give(self, name, only, out):
        path = self.find(name)
        manifest = read_json(os.path.join(path, "manifest.json"))
        files = manifest.pop("files")
        if only:
            only = [o.strip("/") for o in only]
            for o in only:
                if o not in files:
                    raise Stop("%s is not in this copy" % o)
            files = {
                r: e for r, e in files.items()
                if any(r == o or r.startswith(o + "/") or o.startswith(r + "/") for o in only)
            }  # fmt: skip
        send(out, {"t": "hello", "id": manifest["id"], "count": len(files)})
        for rel in sorted(files):
            e = files[rel]
            msg = {"t": "e", "p": rel, "e": e}
            if e[0] == "f":
                msg["n"] = e[3]
            send(out, msg, os.path.join(path, "files", rel) if e[0] == "f" else None)
        send(out, {"t": "end"})


def bad_json(path, lines):
    with open(path, "rb") as f:
        if not lines:
            try:
                json.loads(f.read())
                return None
            except ValueError as e:
                return "no valid JSON (%s)" % type(e).__name__
        for n, line in enumerate(f, 1):
            try:
                if line.strip():
                    json.loads(line)
            except ValueError:
                if line.endswith(b"\n"):
                    return "line %d is no valid JSON" % n
    return None


def unpack(inp, dest):
    """Writes a handed-out copy into an empty folder, and checks every hash."""
    entries, names = {}, {}
    for msg, blocks in receive(inp):
        if msg["t"] != "e":
            continue
        rel, e = msg["p"], msg["e"]
        entries[rel] = e
        name = same_name(rel)
        if "l" in (e[0], entries[names.setdefault(name, rel)][0]) and names[name] != rel:
            raise Stop("the copy holds a link and a second name like it: %s" % rel)
        if not rules.allowed(rel) or ("/" in rel and entries.get(os.path.dirname(rel), "-")[0] != "d"):
            raise Stop("the copy holds a name that is not allowed: %s" % rel)

        def write(path):
            h = hashlib.sha256()
            with open(path, "xb") as f:
                for block in blocks():
                    h.update(block)
                    f.write(block)
            if h.hexdigest() != e[4]:
                raise Stop("%s is damaged in the copy" % rel)

        place(dest, rel, e, write)
    return len(entries)


def same_name(rel):
    """Names that a Mac takes for the same one."""
    return unicodedata.normalize("NFD", rel).casefold()


def check_links(entries):
    """On a disk that ignores case, a link A would send what belongs into a folder a anywhere."""
    links = {same_name(rel): rel for rel, e in entries.items() if e[0] == "l"}
    for rel in entries:
        if links.get(same_name(rel), rel) != rel:
            raise Stop("the copy holds a link and a second name like it: %s" % rel)


def case_conflicts(files):
    """Check before creating even the first directory on a case-insensitive volume."""
    names, blocked = {}, set()
    for rel, entry in files.items():
        if rel.split("/", 1)[0] not in rules.PROJECT_ROOTS:
            continue
        key = same_name(rel)
        other = names.setdefault(key, rel)
        if other != rel:
            blocked.add(rules.part_of(rel, entry[0]))
            blocked.add(rules.part_of(other, files[other][0]))
    return sorted(blocked)


def excluded(rel):
    parts = rel.split("/")
    if parts[0] not in rules.PROJECT_ROOTS:
        return False
    for name in parts:
        if name == ".git":
            break
        if name in rules.SKIP_NAMES:
            return True
    return False


def semantic(rel, entry):
    return rel.split("/")[0] in (".cockpit", ".claude", ".codex") and (
        entry[0] == "d" or rel.endswith((".json", ".jsonl"))
    )


def reuse(home, dest, rel, e):
    """Only reuse a regular file reached without traversing links, even during a rename."""
    parts = rel.split("/")
    folder = os.open(home, os.O_DIRECTORY | os.O_RDONLY)
    try:
        for part in parts[:-1]:
            sub = os.open(part, os.O_DIRECTORY | os.O_RDONLY | os.O_NOFOLLOW, dir_fd=folder)
            os.close(folder)
            folder = sub
        source = os.open(parts[-1], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=folder)
    except OSError:
        return False
    finally:
        os.close(folder)
    with os.fdopen(source, "rb") as f:
        st = os.fstat(f.fileno())
        if not stat.S_ISREG(st.st_mode) or st.st_size != e[3]:
            return False
        h = hashlib.sha256()

        def write(path):
            with open(path, "xb") as out:
                for block in iter(lambda: f.read(BLOCK), b""):
                    out.write(block)
                    h.update(block)

        place(dest, rel, e, write)
        if h.hexdigest() == e[4]:
            return True
        os.unlink(os.path.join(dest, rel))
        return False


def verify_entry(root, rel, e):
    path = os.path.join(root, rel)
    if rules.kind_of(path) != e[0]:
        raise Stop("wrong file type for %s" % rel)
    if e[0] == "l":
        if os.readlink(path) != e[4]:
            raise Stop("wrong link for %s" % rel)
        return
    st = os.stat(path)
    if (st.st_mode & 0o777) != e[1] or (e[0] == "f" and (st.st_size != e[3] or st.st_mtime_ns != e[2] or file_hash(path) != e[4])):
        raise Stop("the copy of %s failed verification" % rel)
