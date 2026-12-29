"""The command line of copy.sh (on the Mac) and receive.sh (on the server)."""
import argparse
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.realpath(__file__))
sys.path.insert(0, HERE)
sys.dont_write_bytecode = True

import engine  # noqa: E402
import rules  # noqa: E402
from engine import Stop  # noqa: E402

SPARE = 5 * 10**9  # Bytes to leave free on this disk.


def settings(path):
    """Names and paths that are nobody else's business: hosts, base, history and skip."""
    try:
        value = engine.read_json(path)
        if value is None:
            raise Stop("%s is missing; docs/FALLBACK.md says what belongs in it" % path)
        rules.SKIP_PATHS.update(value["skip"])
        value["hosts"], value["base"], value["history"]
        return value
    except (ValueError, KeyError, TypeError):
        raise Stop("%s is not valid" % path)


def version_of(tool):
    try:
        p = subprocess.run([tool, "--version"], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=20)
        m = re.search(r"\d+\.\d+\.\d+\S*", p.stdout.decode("utf-8", "replace"))
        return m[0] if m else None
    except (OSError, subprocess.TimeoutExpired):
        return None


class Link:
    """receive.sh on the server, or on this computer in tests."""

    def __init__(self, args, command):
        tail = [*(["--base", args.base] if args.base else []), *(["--history", args.history] if args.history else []), *command]
        if args.local:
            if not args.base or not args.history:
                raise Stop("--local needs --base and --history")
            tries = [["/bin/sh", os.path.join(HERE, "receive.sh"), "--settings", args.settings, *tail]]
        else:
            remote = " ".join(shlex.quote(x) for x in [args.set["base"] + "/receive.sh", *tail])
            options = ["-C", "-o", "BatchMode=yes", "-o", "ConnectTimeout=20", "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=8"]
            tries = [["ssh", *options, h, remote] for h in args.set["hosts"]]
        for cmd in tries:
            self.process = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE)
            line = self.process.stdout.readline()
            if line.endswith(b"\n"):
                self.hello = json.loads(line)
                if self.hello.get("error"):
                    self.close()
                    raise Stop("the server says: " + self.hello["error"])
                return
            self.close()
        raise Stop("no connection to the server")

    def close(self):
        for f in (self.process.stdin, self.process.stdout):
            try:
                f.close()
            except OSError:
                pass
        self.process.wait()

    def answer(self):
        line = self.process.stdout.readline()
        if not line.endswith(b"\n"):
            raise Stop("the connection ended half way")
        value = json.loads(line)
        if value.get("error"):
            raise Stop("the server says: " + value["error"])
        return value


def may_send(folder, last):
    journal = engine.read_json(os.path.join(folder, "return.json"), {})
    # Take over asks for the last copy. The work of the server that came back is safe in the history.
    if not last and journal and not journal.get("confirmed"):
        raise Stop("confirm the return to the Mac before sending another copy")
    role = engine.read_role(folder)
    if not last and (role["active"] == "server" or role["phase"] == "split"):
        raise Stop("nothing sent: " + ("the server is active" if role["active"] == "server" else "the two sides are split"))
    return role


def copy(args):
    os.umask(0o077)
    home = os.path.abspath(args.home)
    folder = os.path.join(home, ".cockpit/standby")
    os.makedirs(folder, exist_ok=True)
    with engine.lock(os.path.join(folder, "copy.lock"), 300 if args.last else 0):
        status_file = os.path.join(folder, "status.json")
        tried = engine.now()
        try:
            status = send_copy(args, home, folder)
        except (Stop, rules.Unreadable, OSError, ValueError) as e:
            try:
                status = engine.read_json(status_file) or {}
            except ValueError:
                status = {}
            engine.write_json(status_file, {**status, "tried_at": tried, "error": str(e)})
            raise Stop(str(e))
        engine.write_json(status_file, {**status, "tried_at": tried, "error": None})
    bad = {p: s["problem"] for p, s in status["parts"].items() if not s["ok"]}
    line = "%s %s: %d of %d parts good, home %s" % (engine.now(), status["copy"], len(status["parts"]) - len(bad), len(status["parts"]), status["home"])
    print(line + (", kept aside: " + status["late"] if status.get("late") else ""))
    for p, why in bad.items():
        print("  %s: %s" % (p, why))


def send_copy(args, home, folder):
    role = may_send(folder, args.last)
    cache_file = os.path.join(folder, "cache.json")
    try:
        cache = engine.read_json(cache_file) or {}
    except ValueError:
        cache = {}
    with tempfile.TemporaryDirectory(dir=folder, prefix="tmp-") as tmp:
        reader = engine.Reader(home, [], cache.get("seen", {}), tmp, os.path.join(folder, "known-keys.json"))
        link = Link(args, ["take"])
        try:
            out, latest = link.process.stdin, link.hello["latest"]
            if latest and latest != cache.get("copy"):
                engine.send(out, {"t": "list"})
                out.flush()
                have = link.answer()["files"]
            else:
                have = cache.get("have", {}) if latest else {}
            for msg, data in reader.run(have, link.hello["blobs"]):
                engine.send(out, msg, data)
            if may_send(folder, args.last).get("switch") != role.get("switch"):
                raise Stop("nothing sent: the active side changed meanwhile")
            source = []
            try:
                with open(os.path.join(home, ".cockpit/state/source")) as f:
                    source = f.read().split("\n")
            except OSError:
                pass
            meta = {
                "id": engine.new_id("mac"), "host": "mac", "home": home, "at": engine.now(),
                "switch": role.get("switch"), "last": args.last, "withheld": reader.withheld,
                "commit": source[1] if len(source) > 1 else None,
                "claude": version_of("claude"), "codex": version_of("codex"),
            }  # fmt: skip
            engine.send(out, {"t": "end", "meta": meta, "parts": reader.parts()})
            out.flush()
            status = link.answer()
        except BrokenPipeError:
            raise Stop("the connection ended half way")
        finally:
            link.close()
    good = {p for p, s in status["parts"].items() if s["ok"]}
    have = {r: e for r, e in have.items() if rules.part_of(r, e[0]) not in good and rules.part_of(r, e[0]) in status["parts"]}
    have.update({r: e for r, e in reader.entries.items() if rules.part_of(r, e[0]) in good})
    engine.write_json(cache_file, {"copy": status["copy"], "have": have, "seen": {"rule": reader.rule, "files": reader.seen}})
    return status


def fetch(args):
    os.umask(0o077)
    if not args.to:
        raise Stop("--fetch needs --to")
    dest = os.path.abspath(args.to)
    if os.path.exists(dest) and os.listdir(dest):
        raise Stop("%s is not empty" % dest)
    os.makedirs(dest, exist_ok=True)
    link = Link(args, ["give", args.fetch, *[x for o in args.only for x in ("--only", o)]])
    try:
        count = engine.unpack(link.process.stdout, dest)
        if count != link.hello["count"]:
            raise Stop("the copy did not arrive whole")
    finally:
        link.close()
    print("%s: %d files and folders in %s" % (link.hello["id"], count, dest))


def return_home(args):
    """Request only missing content. No hard links to live files or to the base."""
    os.umask(0o077)
    if args.confirm_return:
        link = Link(args, ["confirm-return", args.confirm_return])
        link.close()
        return
    if os.path.realpath(args.to) != os.path.abspath(args.to) or os.path.lexists(args.to):
        raise Stop("the incoming folder must be new and have no links in its path")
    link = Link(args, ["return-home", args.return_home, args.base_copy])
    try:
        base, final = link.hello["base"], link.hello["final"]
        if base["id"] != args.base_copy or final["switch"] != args.return_home or final["host"] != "server":
            raise Stop("wrong return copy")
        engine.check_names(base["files"])
        engine.check_names(final["files"])
        engine.check_links(base["files"])
        engine.check_links(final["files"])
        # It is written beside the live data first, and stays there until the user has confirmed.
        need = sum(e[3] for m in (base, final) for e in m["files"].values() if e[0] == "f")
        free = shutil.disk_usage(args.home).free
        if free < need + SPARE:
            raise Stop("the return needs %d GB of free disk space, and there are %d" % ((need + SPARE) // 10**9 + 1, free // 10**9))
        # A sanitized file can be shorter than the Mac original. When its
        # copied bytes are unchanged, retain the original (including secrets).
        # Clean the original once more to see whether it is still the same.
        sizes = {}
        with tempfile.TemporaryDirectory(dir=os.path.join(args.home, ".cockpit/standby"), prefix="tmp-") as tmp:
            reader = engine.Reader(args.home, [], {}, tmp, os.path.join(args.home, ".cockpit/standby/known-keys.json"))
            for rel in [".codex/config.toml", *base.get("withheld", {})]:
                old, new = base["files"].get(rel), final["files"].get(rel)
                if old and new and old[0] == new[0] == "f" and old[4] == new[4]:
                    try:
                        entry = reader.entry(rel, "f", {})
                        size = os.lstat(os.path.join(args.home, rel)).st_size
                    except OSError:
                        continue
                    if entry and entry[0][2] == old[2] and entry[0][4] == old[4]:
                        sizes[rel] = size
        os.makedirs(args.to)
        engine.write_json(os.path.join(args.to, "local.json"), sizes)
        # The verified manifest is also how the daemon knows these are
        # conflicts rather than deletions. Do not create either spelling.
        blocked = set(engine.case_conflicts(final["files"]))
        final["case_conflicts"] = sorted(blocked)
        # The only entries the copy engine includes below an excluded build
        # directory are linked worktrees and their parents. Stage separately.
        def destination(name, rel, e):
            if rules.part_of(rel, e[0]) in blocked:
                return None
            if name == "base" and not engine.semantic(rel, e):
                return None
            area = "linked" if engine.excluded(rel) else "files"
            return os.path.join(args.to, name, area)

        # The base only needs original JSON and log bytes for semantic comparisons.
        missing = {}
        for name, manifest in (("final", final), ("base", base)):
            folder = os.path.join(args.to, name)
            root = os.path.join(folder, "files")
            os.makedirs(root)
            engine.write_json(os.path.join(folder, "manifest.json"), manifest)
            for rel, e in sorted(manifest["files"].items()):
                root = destination(name, rel, e)
                if root is None:
                    continue
                if e[0] == "f":
                    if engine.reuse(args.home, root, rel, e):
                        continue
                    if name == "base" and rel in final["files"] and final["files"][rel] == e:
                        if engine.reuse(os.path.join(args.to, "final/files"), root, rel, e):
                            continue
                    missing[(name, rel)] = e
                else:
                    engine.place(root, rel, e, None)
        engine.send(link.process.stdin, {"need": list(missing)})
        link.process.stdin.flush()
        for msg, blocks in engine.receive(link.process.stdout):
            if msg["t"] == "end":
                break
            name, rel = msg["key"]
            e = missing.pop((name, rel))
            def write(path):
                with open(path, "xb") as f:
                    for block in blocks():
                        f.write(block)
            engine.place(destination(name, rel, e), rel, e, write)
        if missing:
            raise Stop("the return copy did not arrive whole")
        for name, manifest in (("final", final), ("base", base)):
            for rel, e in manifest["files"].items():
                root = destination(name, rel, e)
                if root is not None:
                    engine.verify_entry(root, rel, e)
    finally:
        link.close()


def main_copy(argv):
    p = argparse.ArgumentParser(prog="copy.sh", description="Sends a copy of this Mac to the standby server, or fetches one.")
    p.add_argument("--return-home", metavar="SWITCH")
    p.add_argument("--base-copy")
    p.add_argument("--confirm-return", metavar="COPY")
    p.add_argument("--last", action="store_true", help="the Mac's final copy: send it also when the server is active")
    p.add_argument("--list", action="store_true", help="show the copies on the server")
    p.add_argument("--fetch", metavar="COPY", help="fetch a copy by its id, or latest")
    p.add_argument("--to", metavar="DIR", help="an empty or new folder for --fetch")
    p.add_argument("--only", metavar="PATH", action="append", default=[], help="only this path of the copy, such as Developer/project")
    p.add_argument("--home", default=os.path.expanduser("~"), help="another home folder")
    p.add_argument("--local", action="store_true", help="receive on this computer, into --base and --history")
    p.add_argument("--base", help="the folder that holds home and control on the receiving side")
    p.add_argument("--history", help="another history folder on the receiving side")
    p.add_argument("--settings", default=os.path.join(HERE, "settings.json"))
    args = p.parse_args(argv)
    args.set = settings(args.settings)
    if args.return_home or args.confirm_return:
        return_home(args)
    elif args.list:
        link = Link(args, ["list"])
        link.close()
        for c in link.hello["copies"]:
            print(c)
    elif args.fetch:
        fetch(args)
    else:
        copy(args)


def main_receive(argv):
    p = argparse.ArgumentParser(prog="receive.sh", description="Keeps the copies of the Mac on the standby server.")
    p.add_argument("--base", help="the folder that holds home and control")
    p.add_argument("--home", help="another working copy than BASE/home")
    p.add_argument("--history", help="another history folder")
    p.add_argument("--settings", default=os.path.join(HERE, "settings.json"))
    sub = p.add_subparsers(dest="do", required=True)
    sub.add_parser("take", help="take a copy in from standard input; copy.sh calls this")
    sub.add_parser("finish", help="complete a copy into the home folder that was cut off")
    sub.add_parser("keep", help="put this server's own home folder into the history")
    sub.add_parser("list", help="name the copies")
    back = sub.add_parser("return-home")
    back.add_argument("switch")
    back.add_argument("base_copy")
    sub.add_parser("confirm-return").add_argument("copy")
    give = sub.add_parser("give", help="hand a copy out on standard output; copy.sh --fetch calls this")
    give.add_argument("copy")
    give.add_argument("--only", action="append", default=[])
    args = p.parse_args(argv)
    out = sys.stdout.buffer
    try:
        given = settings(args.settings)
        base = args.base or given["base"]
        store = engine.Store(args.home or os.path.join(base, "home"), os.path.join(base, "control"), args.history or given["history"])
        if args.do == "finish":
            store.open()
            engine.send(out, store.finish() or {"home": "nothing to finish"})
        elif args.do == "return-home":
            store.open()
            store.return_home(args.switch, args.base_copy, sys.stdin.buffer, out)
        elif args.do == "confirm-return":
            store.open()
            store.confirm_return(args.copy)
            engine.send(out, {"confirmed": args.copy})
        elif args.do == "list":
            engine.send(out, {"copies": store.copies() + ["late/" + c for c in store.copies("late")]})
        elif args.do == "give":
            store.give(args.copy, args.only, out)
        elif args.do == "keep":
            store.open()
            status = store.keep()
            try:
                store.prune(engine.read_role(store.control))
            except Stop:
                pass  # Without a valid role nobody knows which copy is the base.
            engine.send(out, status)
        else:
            store.open()
            latest = store.newest("mac")
            files = engine.read_json(os.path.join(store.path(latest), "manifest.json"))["files"] if latest else {}
            engine.send(out, {"t": "hello", "latest": latest, "blobs": os.listdir(store.blobs)})
            out.flush()
            inp = sys.stdin.buffer
            if inp.peek(12)[:12] == b'{"t": "list"':
                inp.readline()
                engine.send(out, {"files": files})
                out.flush()
            engine.send(out, store.take(inp, "mac", latest, files))
        out.flush()
    except (Stop, rules.Unreadable) as e:
        engine.send(out, {"error": str(e)})
        out.flush()
        raise


if __name__ == "__main__":
    try:
        {"copy": main_copy, "receive": main_receive}[sys.argv[1]](sys.argv[2:])
    except (Stop, rules.Unreadable) as e:
        print("%s error: %s" % (engine.now(), e), file=sys.stderr)
        sys.exit(1)
