#!/usr/bin/env python3
"""Tests of the standby copy with fake files, in temporary folders: deploy/standby/test.py"""
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest
from concurrent.futures import ThreadPoolExecutor

HERE = os.path.dirname(os.path.realpath(__file__))
sys.path.insert(0, HERE)
sys.dont_write_bytecode = True
import engine  # noqa: E402
import rules  # noqa: E402

HEXKEY = "ab" * 31 + "c1"
ARRAY = "[" + ",".join(str(200 + i % 50) for i in range(64)) + "]"
FORBIDDEN = [
    ".cockpit/env", ".cockpit/signing/key.pem", ".cockpit/state/devices.json", ".cockpit/state/push.json",
    ".cockpit/state/push-key.json", ".cockpit/state/brain-mcp-1.json", ".cockpit/state/awake.json",
    ".cockpit/state/wake.json", ".cockpit/state/previews.json", ".cockpit/state/usage.json", ".cockpit/state/source",
    ".cockpit/state/push.peer.json", ".cockpit/state/push.storage.json", ".cockpit/state/source.git-hooks/pre-commit",
    ".cockpit/state/brain.json.lock", ".claude/sessions/1.json", ".claude/.credentials.json", ".claude/settings.json",
    ".claude/projects/p/x.lock", ".codex/auth.json", ".codex/auth.json.lock", ".codex/logs_2.sqlite",
    ".codex/history.jsonl", ".config/gh/hosts.yml", ".config/solana/id.json", ".git-credentials", ".ssh/id_ed25519",
    "Developer/app/node_modules/m/i.js", "Developer/app/target/t.o", "Developer/app/web/.next/n",
    "Developer/app/.venv/v", "Developer/app/__pycache__/p.pyc", "Developer/lib/.big-node/big",
    "Developer/app/.git/index.lock", "Developer/app/keyshare1.json", "Developer/app/share-p1.json", "Documents/d.txt",
]  # fmt: skip


def write(home, rel, text="x"):
    p = os.path.join(home, rel)
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, "w") as f:
        f.write(text)
    return p


def tree(root):
    out = {}
    for d, ds, fs in os.walk(root):
        for n in ds + fs:
            p = os.path.join(d, n)
            st = os.lstat(p)
            body = os.readlink(p) if os.path.islink(p) else None if os.path.isdir(p) else open(p, "rb").read()
            out[os.path.relpath(p, root)] = (st.st_mode, st.st_mtime_ns, st.st_ino, body)
    return out


def git(folder, *args):
    who = ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"]
    return subprocess.run(["git", "-C", folder, *who, *args], check=True, capture_output=True, text=True).stdout.strip()


class Standby(unittest.TestCase):
    def setUp(self):
        self.tmp = os.path.realpath(tempfile.mkdtemp(prefix="standby-test-"))
        self.home, self.base, self.history = (os.path.join(self.tmp, n) for n in ("mac", "server", "history"))
        self.settings = write(self.tmp, "settings.json", json.dumps({"hosts": [], "base": "/none", "history": "/none", "skip": ["Developer/lib/.big-node"]}))
        self.app = os.path.join(self.home, "Developer/app")
        for rel in FORBIDDEN:
            if ".git/" not in rel:
                write(self.home, rel, "FORBIDDEN")
        write(self.home, "Developer/loose.txt")
        write(self.home, "Developer/lib/readme")
        write(self.home, ".cockpit/state/brain.json", "[1]")
        write(self.home, ".cockpit/state/uploads/a.png")
        write(self.home, ".cockpit/state/source", "/src\nc0ffee\n/prefix\n")
        write(self.home, ".claude/projects/p/chat.jsonl", '{"a":1}\n{"unfini')
        write(self.home, ".claude/plans/p.md")
        write(self.home, ".claude/file-history/1/x@v1")
        write(self.home, ".codex/session_index.jsonl", "{}\n")
        write(self.home, ".codex/sessions/2026/r.jsonl", "{}\n")
        write(self.home, ".codex/config.toml", 'model = "m"\napi_key = "TOPSECRET"\n[mcp_servers.x]\ncommand = "c"\n[mcp_servers.x.env]\nA = "TOPSECRET"\n')
        write(self.home, ".claude.json", json.dumps({"projects": {self.app: {"hasTrustDialogAccepted": True}, "/no": {}}}))
        db = sqlite3.connect(os.path.join(self.home, ".codex/state_5.sqlite"))
        db.execute("PRAGMA journal_mode=wal")
        db.execute("CREATE TABLE t (x)")
        db.execute("INSERT INTO t VALUES (7)")
        db.commit()
        self.db = db  # Left open, so that the newest rows are only in the WAL.
        write(self.app, "a.txt", "one")
        write(self.app, ".gitignore", "target\nnode_modules\n.next\nkeyshare1.json\nshare-p1.json\n.env\n__pycache__\n.venv\n")
        git(self.home, "init", "-q", "-b", "main", self.app)
        git(self.app, "add", "a.txt", ".gitignore")
        git(self.app, "commit", "-qm", "one")
        git(self.app, "tag", "v1")
        git(self.app, "branch", "target/side")
        git(self.app, "worktree", "add", "-q", os.path.join(self.app, "target/wt"), "-b", "wt")
        write(self.app, "target/wt/new.txt", "uncommitted")
        write(self.app, "a.txt", "stashed")
        git(self.app, "stash")
        write(self.app, "b.txt", "staged")
        git(self.app, "add", "b.txt")
        write(self.app, ".git/index.lock", "FORBIDDEN")
        os.chmod(write(self.app, ".env", "URL=http://x\nDEPLOYER_PRIVATE_KEY=0x%s\nTX_HASH=%s\n" % (HEXKEY, "cd" * 32)), 0o644)
        os.chmod(write(self.app, ".env.example", "URL="), 0o644)
        os.symlink("a.txt", os.path.join(self.app, "link"))

    def tearDown(self):
        self.db.close()
        shutil.rmtree(self.tmp)

    def run_(self, *args, ok=True):
        cmd = [os.path.join(HERE, "copy.sh"), "--home", self.home, "--local", "--base", self.base, "--history", self.history, "--settings", self.settings, *args]
        p = subprocess.run(cmd, capture_output=True, text=True)
        self.assertEqual(p.returncode == 0, ok, p.stdout + p.stderr)
        return p.stdout + p.stderr

    def keep(self):
        cmd = [os.path.join(HERE, "receive.sh"), "--base", self.base, "--history", self.history, "--settings", self.settings, "keep"]
        return json.loads(subprocess.run(cmd, capture_output=True, text=True, check=True).stdout)

    def status(self):
        return engine.read_json(os.path.join(self.home, ".cockpit/standby/status.json"))

    def role(self, side, **role):
        role = {"active": "mac", "switch": "s1", "parent": None, "base": None, "phase": "active", **role}
        write({"mac": os.path.join(self.home, ".cockpit/standby"), "server": os.path.join(self.base, "control")}[side], "role.json", json.dumps(role))

    def copies(self, kind="copies"):
        p = os.path.join(self.history, kind)
        return sorted(os.listdir(p)) if os.path.isdir(p) else []

    def in_home(self, rel):
        return os.path.join(self.base, "home", rel)

    def test_pinned_return_and_confirmation(self):
        self.run_()
        base = self.status()["copy"]
        self.role("server", active="server", phase="returning", base=base)
        args = ["--return-home", "s1", "--base-copy", base, "--to"]
        self.run_(*args, os.path.join(self.tmp, "failed"), ok=False)
        write(self.base, "control/drained.json", '"s1"')
        write(self.in_home(""), "Developer/app/new", "server")
        dest = os.path.join(self.tmp, "incoming")
        self.run_(*args, dest)
        final = engine.read_json(os.path.join(dest, "final/manifest.json"))["id"]
        self.assertFalse(os.path.exists(os.path.join(dest, "final/files/Developer/app/target")))
        self.assertEqual(open(os.path.join(dest, "final/files/Developer/app/new")).read(), "server")
        # A damaged pinned blob must fail verification on a retry.
        write(self.history, "copies/" + final + "/files/Developer/app/new", "broken")
        self.run_(*args, dest + "-again", ok=False)
        write(self.home, ".cockpit/standby/return.json", '{"confirmed":false}')
        self.run_(ok=False)
        self.run_("--confirm-return", final, ok=False)
        self.role("server", parent="s1", switch="s2")
        self.run_("--confirm-return", final)
        self.assertEqual(engine.read_json(os.path.join(self.history, "returns.json")), {})
        write(self.home, ".cockpit/standby/return.json", '{"confirmed":true}')
        self.run_()

    def back(self, base, dest, **args):
        """Return to the Mac, as far as the scripts go."""
        self.role("server", active="server", phase="returning", base=base)
        write(self.base, "control/drained.json", '"s1"')
        self.run_("--return-home", "s1", "--base-copy", base, "--to", os.path.join(self.tmp, dest), **args)
        return engine.read_json(os.path.join(self.tmp, dest, "final/manifest.json"))

    def finish(self):
        cmd = [os.path.join(HERE, "receive.sh"), "--base", self.base, "--history", self.history, "--settings", self.settings, "finish"]
        return subprocess.run(cmd, capture_output=True, text=True)

    def control(self, name):
        return engine.read_json(os.path.join(self.base, "control", name))

    def test_last_copy_is_sent_before_the_return_is_confirmed(self):
        self.run_()
        write(self.home, ".cockpit/standby/return.json", '{"confirmed":false}')
        self.run_(ok=False)
        write(self.app, "a.txt", "after the return")
        self.run_("--last")
        self.assertEqual(open(self.in_home("Developer/app/a.txt")).read(), "after the return")

    def test_last_copy_waits_for_the_one_that_runs(self):
        os.makedirs(os.path.join(self.home, ".cockpit/standby"), exist_ok=True)
        held = engine.lock(os.path.join(self.home, ".cockpit/standby/copy.lock"), 0)
        self.assertIn("locked", self.run_(ok=False))
        with ThreadPoolExecutor(1) as pool:
            last = pool.submit(self.run_, "--last")
            time.sleep(1)
            self.assertFalse(last.done())
            held.close()
            last.result()

    def test_a_file_that_grows_while_it_is_read_is_read_again(self):
        path = write(self.home, ".claude/projects/p/busy.jsonl", "{}\n")
        tmp = os.path.join(self.tmp, "reader")
        os.makedirs(tmp)

        class Busy(engine.Reader):
            def content(self, rel, st):
                answer = super().content(rel, st)
                if rel.endswith("busy.jsonl"):
                    with open(path, "a") as f:
                        f.write("{}\n")
                return answer

        first = Busy(self.home, [], {}, tmp)
        list(first.run({}, []))
        again = engine.Reader(self.home, [], {"rule": first.rule, "files": first.seen}, tmp)
        list(again.run(first.entries, []))
        self.assertEqual(again.entries[".claude/projects/p/busy.jsonl"][3], os.path.getsize(path))

    def test_leftovers_of_a_broken_transfer_are_checked(self):
        write(self.app, "big.txt", "content that matters")
        sha = engine.file_hash(os.path.join(self.app, "big.txt"))
        write(self.history, "incoming/blobs/" + sha, "")  # What a power cut can leave behind.
        self.run_()
        self.assertEqual(open(self.in_home("Developer/app/big.txt")).read(), "content that matters")

    def test_an_interrupted_copy_into_home_is_finished_without_the_mac(self):
        self.run_()
        note = self.control("home.json")
        write(self.in_home(""), "Developer/app/a.txt", "half")
        engine.write_json(os.path.join(self.base, "control/home.json"), {**note, "state": "applying"})
        os.unlink(os.path.join(self.base, "control/status.json"))
        self.role("server", active="server")
        self.finish()
        self.assertEqual(self.control("home.json")["state"], "applying")
        self.role("server")
        self.assertEqual(self.finish().returncode, 0)
        self.assertEqual(self.control("home.json")["state"], "complete")
        self.assertEqual(self.control("status.json")["copy"], note["copy"])
        self.assertEqual(open(self.in_home("Developer/app/a.txt")).read(), "one")

    def test_a_broken_chat_line_or_repository_does_not_stop_a_return(self):
        self.run_()
        base = self.status()["copy"]
        chat = '{"a":1}\n{"unfini\n{"b":2}\n'
        write(self.in_home(""), ".claude/projects/p/chat.jsonl", chat)
        head = git(self.app, "rev-parse", "HEAD")
        os.unlink(self.in_home("Developer/app/.git/objects/%s/%s" % (head[:2], head[2:])))
        write(self.in_home(""), "Developer/app/a.txt", "server")
        final = self.back(base, "incoming")
        self.assertEqual(final["unchecked"], ["Developer/app"])
        files = os.path.join(self.tmp, "incoming/final/files")
        self.assertEqual(open(files + "/.claude/projects/p/chat.jsonl").read(), chat)
        self.assertEqual(open(files + "/Developer/app/a.txt").read(), "server")

    def test_a_confirmed_return_leaves_home_at_its_final_copy(self):
        self.run_()
        base = self.status()["copy"]
        write(self.in_home(""), "Developer/app/a.txt", "server")
        final = self.back(base, "incoming")["id"]
        self.assertEqual(self.control("final.json"), {"switch": "s1", "base": base, "copy": final})
        self.assertEqual(self.control("home.json")["copy"], base)
        self.role("server", parent="s1", switch="s2")
        self.run_("--confirm-return", final)
        self.assertEqual(self.control("home.json")["copy"], final)
        before = [c for c in self.copies() if "server" in c]
        self.run_()  # Home is as the history has it, so nothing needs keeping again.
        self.assertEqual([c for c in self.copies() if "server" in c], before)

    def test_sizes_of_cleaned_files_do_not_need_the_cache(self):
        self.run_()
        base = self.status()["copy"]
        os.unlink(os.path.join(self.home, ".cockpit/standby/cache.json"))
        self.back(base, "incoming")
        sizes = engine.read_json(os.path.join(self.tmp, "incoming/local.json"))
        for rel in (".codex/config.toml", "Developer/app/.env"):
            self.assertEqual(sizes[rel], os.path.getsize(os.path.join(self.home, rel)))
        write(self.home, "Developer/app/.env", "OTHER=1\n")
        self.back(base, "again")
        self.assertNotIn("Developer/app/.env", engine.read_json(os.path.join(self.tmp, "again/local.json")))

    def test_a_wallet_key_made_on_the_server_is_put_aside(self):
        self.run_()
        made = "URL=http://x\nDEPLOYER_PRIVATE_KEY=0x%s\n" % ("de" * 32)
        write(self.in_home(""), "Developer/app/.env", made)
        self.run_()
        kept = os.path.join(self.base, "control/kept", self.status()["copy"], "Developer/app/.env")
        self.assertEqual(open(kept).read(), made)
        self.assertEqual(os.stat(kept).st_mode & 0o777, 0o600)
        self.assertEqual(self.control("status.json")["put_aside"], ["Developer/app/.env"])
        for c in self.copies():
            for rel, (_, _, _, body) in tree(os.path.join(self.history, "copies", c, "files")).items():
                self.assertFalse(isinstance(body, bytes) and b"de" * 32 in body, rel)

    def test_a_folder_that_became_a_file(self):
        write(self.app, "web/page.js")
        self.run_()
        write(self.in_home(""), "Developer/app/web/node_modules/m.js", "server's own")
        shutil.rmtree(os.path.join(self.app, "web"))
        write(self.app, "web", "a file now")
        self.run_()
        self.assertEqual(self.control("home.json")["state"], "complete")
        self.assertEqual(open(self.in_home("Developer/app/web")).read(), "a file now")
        self.assertTrue(os.path.exists(os.path.join(self.base, "control/kept", self.status()["copy"], "Developer/app/web/node_modules/m.js")))

    def test_work_found_in_home_is_never_pruned(self):
        self.run_()
        write(self.in_home(""), "Developer/app/a.txt", "of a split")
        self.run_()
        kept = [c for c in self.copies() if "server" in c][-1]
        old = "20200101T000000.000Z-server-00000a"
        os.rename(os.path.join(self.history, "copies", kept), os.path.join(self.history, "copies", old))
        for n in range(4):
            os.mkdir(os.path.join(self.history, "copies", time.strftime("%Y%m%dT%H%M%S") + ".00%dZ-server-00000b" % n))
        self.run_()
        self.assertIn(old, self.copies())

    def test_forbidden_names_and_secrets(self):
        write(self.home, "Developer/app/wallet.json", ARRAY)
        write(self.home, ".claude/projects/p/keys.jsonl", json.dumps({"t": "key 0x%s and %s" % (HEXKEY.upper(), ARRAY)}) + "\n")
        write(self.home, "Developer/app/notes.md", "it is " + HEXKEY)
        self.run_()
        self.assertTrue(all(p["ok"] for p in self.status()["parts"].values()), self.status())
        roots = [self.in_home(""), os.path.join(self.history, "copies", self.copies()[0], "files")]
        for root in roots:
            for rel in FORBIDDEN + ["Developer/app/wallet.json", ".claude.json"]:
                self.assertFalse(os.path.lexists(os.path.join(root, rel)), rel)
            for rel, (_, _, _, body) in tree(root).items():
                for secret in (b"forbidden", b"topsecret", HEXKEY.encode(), ARRAY.encode()):
                    self.assertFalse(isinstance(body, bytes) and secret in body.lower(), rel)
        env = self.in_home("Developer/app/.env")
        self.assertEqual(open(env).read(), "URL=http://x\nDEPLOYER_PRIVATE_KEY=\nTX_HASH=%s\n" % ("cd" * 32))
        self.assertEqual(os.stat(env).st_mode & 0o777, 0o600)
        self.assertEqual(os.stat(env + ".example").st_mode & 0o777, 0o644)
        self.assertEqual(open(self.in_home(rules.TRUSTED)).read(), self.app + "\n")
        json.loads(open(self.in_home(".claude/projects/p/keys.jsonl")).read())
        self.assertIn('command = "c"', open(self.in_home(".codex/config.toml")).read())
        self.assertEqual(self.status()["withheld"]["Developer/app/.env"], ["DEPLOYER_PRIVATE_KEY"])

    def test_keys_in_common_forms(self):
        b58, phrase = "5" + "Kd3NBUAdUnhyzenEwVLy9pBKxSwXvE9FMPyR4UKZvpe6E3AgLr" + "Jz" * 18, " ".join(["abandon", "ability", "able"] * 4)
        self.assertEqual(len(b58), 87)
        for name in ("MINT_AUTHORITY_PRIVATE_KEY", "AUTHORITY_KEYPAIR", "SESSION_SIGNER_KEY", "DEPLOYER_SECRET", "FEE_PAYER", "ANYTHING"):
            self.assertEqual(rules.wallet_values(name, b58), [b58], name)
        for name in ("DEPLOYER_PK", "DEPLOYER_SECRET", "OWNER", "PK", "KEEPER_KEY"):
            self.assertEqual(rules.wallet_values(name, "'0x%s' # mine" % HEXKEY), [HEXKEY], name)
        self.assertEqual(rules.wallet_values("KEEPER_KEYS", "0x%s,%s" % (HEXKEY, "ef" * 32)), [HEXKEY, "ef" * 32])
        for name, value in (("K", ARRAY[1:-1]), ("A", "suiprivkey1" + "q" * 59), ("SEED", phrase.replace(" ", "  ")), ("SOLANA_PRIVATE_KEY", b58[:44]), ("W", '{"secretKey":%s}' % ARRAY)):
            self.assertEqual(len(rules.wallet_values(name, value)), 1, name)
        for name, value in (("TX_HASH", HEXKEY), ("INIT_TX", b58), ("OPENAI_API_KEY", HEXKEY), ("SESSION_SECRET", HEXKEY), ("PROGRAM_ID", b58[:44]), ("URL", "https://x.y/z")):
            self.assertEqual(rules.wallet_values(name, value), [], name)
        token = "sk-ant-" + "ort01-" + "Ab1_" * 12
        pem = "-----BEGIN PRIVATE KEY-----\n" + "MIIEvQIB" * 12 + "\n-----END PRIVATE KEY-----"
        texts = [
            ("Private key: 0x" + HEXKEY, HEXKEY), ("cast send --private-key 0x" + HEXKEY, HEXKEY), ("PK=0x" + HEXKEY, HEXKEY),
            ("PRIVATE_KEY=" + b58, b58), ("Save this seed phrase to recover your new keypair:\n" + phrase, phrase),
            ("token " + token, token[14:]), (pem, "MIIEvQIB"), ('{"refresh_token":"%s"}' % ("rT5" * 20), "rT5" * 20),
        ]  # fmt: skip
        for text, secret in texts:
            for form in (text, json.dumps({"t": text})):
                for rel in (".claude/projects/p/c.jsonl", "Developer/a/log.txt"):
                    out, _ = rules.clean(rel, form.encode(), [])
                    self.assertEqual(len(out), len(form))
                    self.assertNotIn(json.dumps(secret)[1:-1].encode(), out, text[:20])
                    self.assertNotIn(secret.encode(), out, text[:20])
                    if form != text:
                        json.loads(out)
        code = ["privateKey: '0x%s'," % HEXKEY, "const privateKey: Hex = '0x%s'" % HEXKEY, '{"secretKey": %s}' % ARRAY, "Keypair.fromSecretKey(Uint8Array.from(%s))" % ARRAY]
        for text in code:
            out, held = rules.clean("Developer/a/x.ts", text.encode(), [])
            self.assertEqual((len(out), held), (len(text), ["a key in the text"]), text[:30])
            self.assertNotIn(HEXKEY.encode(), out)
            self.assertNotIn(ARRAY.encode(), out)
            self.assertEqual(rules.clean("Developer/a/x.ts", out, []), (out, []))
        plain = ["ROLE_KEY = 0x" + HEXKEY, "sha256:" + HEXKEY, "const S = " + ARRAY, "private key of the user", "privateKey: 0xac0974bec39a17e3" + "6b" * 24, open(os.path.join(HERE, "rules.py")).read()]
        for text in plain:
            self.assertEqual(rules.clean("Developer/a/x.ts", text.encode(), []), (text.encode(), []), text[:30])
        for name, text in ((".secret", phrase), ("deployer.key", HEXKEY), ("k.txt", b58)):
            self.assertIsNone(rules.clean("Developer/a/" + name, text.encode(), [])[0], name)
        config = b"[remote]\n\turl = https://me:hunter22@example.com/x.git\n"
        self.assertNotIn(b"hunter22", rules.clean("Developer/a/.git/config", config, [])[0])
        for name in ("push-key.json.tmp", "devices.unreadable.json"):
            self.assertFalse(rules.allowed(".cockpit/state/" + name), name)

    def test_a_key_that_left_its_env_file_stays_hidden(self):
        write(self.home, ".claude/projects/p/k.jsonl", json.dumps({"t": "it was " + HEXKEY}) + "\n")
        write(self.home, "Developer/app/notes.md", "it is " + HEXKEY)
        self.run_()
        known = os.path.join(self.home, ".cockpit/standby/known-keys.json")
        self.assertNotIn(HEXKEY, open(known).read())
        self.assertEqual(os.stat(known).st_mode & 0o777, 0o600)
        env = os.path.join(self.app, ".env")
        os.chmod(env, 0)
        self.assertIn(".env", self.run_(ok=False))
        os.chmod(env, 0o600)
        os.unlink(env)
        self.run_()
        for rel in (".claude/projects/p/k.jsonl", "Developer/app/notes.md"):
            self.assertNotIn(HEXKEY, open(self.in_home(rel)).read())

    def test_a_link_beside_a_folder_of_the_same_name(self):
        link, folder = ["l", 0, 0, 0, "/tmp"], ["d", 0o700, 0, 0, ""]
        with self.assertRaises(engine.Stop):
            engine.check_links({".claude/projects/A": link, ".claude/projects/a": folder})
        engine.check_links({"Developer/A": folder, "Developer/a": folder, "Developer/l": link})
        stream = os.path.join(self.tmp, "stream")
        with open(stream, "wb") as f:
            for rel, e in ((".claude", folder), (".claude/projects", folder), (".claude/projects/A", link), (".claude/projects/a", folder)):
                engine.send(f, {"t": "e", "p": rel, "e": e})
            engine.send(f, {"t": "end"})
        os.mkdir(os.path.join(self.tmp, "to"))
        with open(stream, "rb") as f, self.assertRaises(engine.Stop):
            engine.unpack(f, os.path.join(self.tmp, "to"))

    def test_whole_wallet_files(self):
        self.assertTrue(rules.is_wallet(ARRAY.encode() + b"\n"))
        self.assertTrue(rules.is_wallet(b'{"crypto": {"ciphertext": "00", "kdf": "scrypt", "mac": "00"}, "version": 3}'))
        for text in (b'{"crypto": "library"}', b"[1, 2]", b"[]", b'x = ["ciphertext", "kdf", "mac"]', open(os.path.join(HERE, "rules.py"), "rb").read()):
            self.assertFalse(rules.is_wallet(text), text[:40])

    def test_receiver_refuses_forbidden_names(self):
        for rel in [r for r in FORBIDDEN if not r.startswith("Developer/")] + ["../x", "/etc/x", "Developer/../.ssh/x", "Developer//x"]:
            self.assertFalse(rules.allowed(rel), rel)

    def test_copy_and_restore_are_equal(self):
        self.run_()
        self.run_("--fetch", "latest", "--to", os.path.join(self.tmp, "back"), "--only", "Developer/app", "--only", ".codex", "--only", ".claude")
        back = os.path.join(self.tmp, "back/Developer/app")
        for rel in ("a.txt", "b.txt", "target/wt/new.txt", "target/wt/.git", ".git/HEAD", ".git/index", ".git/refs/heads/target/side"):
            a, b = os.path.join(self.app, rel), os.path.join(back, rel)
            self.assertEqual(open(a, "rb").read(), open(b, "rb").read(), rel)
            self.assertEqual(os.lstat(a).st_mtime_ns, os.lstat(b).st_mtime_ns)
        self.assertEqual(os.readlink(os.path.join(back, "link")), "a.txt")
        self.assertEqual(git(back, "status", "--porcelain"), git(self.app, "--no-optional-locks", "status", "--porcelain"))
        db = sqlite3.connect(os.path.join(self.tmp, "back/.codex/state_5.sqlite"))
        self.assertEqual(db.execute("SELECT x FROM t").fetchall(), [(7,)])
        db.close()
        m = engine.read_json(os.path.join(self.history, "copies", self.copies()[0], "manifest.json"))
        repo = m["projects"]["Developer/app"][".git"]
        self.assertEqual(repo["head"], git(self.app, "rev-parse", "HEAD"))
        self.assertEqual(sorted(repo["branches"]), ["main", "target/side", "wt"])
        self.assertEqual(list(repo["tags"]), ["v1"])
        self.assertEqual(repo["stashes"], [git(self.app, "rev-parse", "refs/stash")])
        self.assertEqual(len(repo["staged"]), 1)
        self.assertTrue(repo["staged"][0].endswith("A\tb.txt"), repo["staged"])
        self.assertEqual(repo["worktrees"]["wt"]["head"], repo["head"])
        self.assertEqual((m["commit"], m["host"], m["switch"]), ("c0ffee", "mac", None))
        self.run_("--fetch", "latest", "--to", os.path.join(self.tmp, "back"), ok=False)

    def test_active_server_keeps_home(self):
        self.run_()
        for role in ({"active": "server"}, {"active": "server", "phase": "returning"}, {"phase": "split"}):
            self.role("server", **role)
            before, late = tree(self.in_home("")), len(self.copies("late"))
            write(self.app, "a.txt", "newer %s" % role)
            out = self.run_()
            self.assertIn("kept aside", out)
            self.assertEqual(tree(self.in_home("")), before)
            self.assertEqual(len(self.copies("late")), late + 1)
        write(os.path.join(self.base, "control"), "role.json", "{broken")
        before = tree(self.in_home(""))
        self.run_()
        self.assertEqual(tree(self.in_home("")), before)
        self.role("server", switch="s2")
        status = os.path.join(self.base, "control/status.json")
        engine.write_json(status, {**engine.read_json(status), "checks": {"at": "then"}})
        self.run_()
        self.assertEqual(engine.read_json(status)["checks"], {"at": "then"})
        self.assertIn("newer", open(self.in_home("Developer/app/a.txt")).read())

    def test_mac_sends_nothing_when_not_active(self):
        for role in ({"active": "server"}, {"phase": "split"}):
            self.role("mac", **role)
            self.assertIn("nothing sent", self.run_(ok=False))
        self.assertEqual(self.copies(), [])
        self.run_("--last")
        self.assertEqual(len(self.copies()), 1)

    def test_bad_parts_keep_the_last_good_version(self):
        self.run_()
        first = self.copies()[0]
        write(self.home, ".cockpit/state/brain.json", "[1")
        write(self.home, ".claude/projects/p/chat.jsonl", '{"a":1}\n{"unfini\n{"b":2}\n')
        head = git(self.app, "rev-parse", "HEAD")
        obj = os.path.join(self.app, ".git/objects", head[:2], head[2:])
        os.rename(obj, obj + "x")
        write(self.app, "a.txt", "changed")
        write(self.home, "Developer/loose.txt", "changed")
        self.run_()
        parts = self.status()["parts"]
        for p in ("cockpit", "claude", "Developer/app"):
            self.assertEqual((parts[p]["ok"], parts[p]["copy"]), (False, first), p)
        for p in ("codex", "Developer", "Developer/lib"):
            self.assertTrue(parts[p]["ok"], p)
        self.assertEqual(open(self.in_home(".cockpit/state/brain.json")).read(), "[1]")
        self.assertEqual(open(self.in_home("Developer/app/a.txt")).read(), "one")
        self.assertEqual(open(self.in_home("Developer/loose.txt")).read(), "changed")
        write(self.home, ".cockpit/state/brain.json", "[2]")
        write(self.home, ".claude/projects/p/chat.jsonl", '{"a":1}\n{"b":2}\n')
        os.rename(obj + "x", obj)
        self.run_()
        self.assertTrue(all(p["ok"] for p in self.status()["parts"].values()), self.status())
        self.assertEqual(open(self.in_home("Developer/app/a.txt")).read(), "changed")

    def test_home_keeps_what_is_not_on_the_list(self):
        self.run_()
        for rel in ("Developer/app/node_modules/m.js", "Developer/lib/node_modules/m.js", ".claude/.credentials.json", ".codex/auth.json", ".cockpit/state/devices.json"):
            write(self.in_home(""), rel, "server's own")
        write(self.in_home(""), ".codex/state_5.sqlite-wal", "old")
        self.db.execute("INSERT INTO t VALUES (8)")
        self.db.commit()
        shutil.rmtree(os.path.join(self.home, "Developer/lib"))
        os.unlink(os.path.join(self.home, "Developer/loose.txt"))
        self.run_()
        for rel in ("Developer/app/node_modules/m.js", "Developer/lib/node_modules/m.js", ".claude/.credentials.json", ".codex/auth.json", ".cockpit/state/devices.json"):
            self.assertEqual(open(self.in_home(rel)).read(), "server's own")
        for rel in ("Developer/lib/readme", "Developer/loose.txt", ".codex/state_5.sqlite-wal"):
            self.assertFalse(os.path.exists(self.in_home(rel)), rel)
        note = engine.read_json(os.path.join(self.base, "control/home.json"))
        self.assertEqual((note["state"], note["copy"], note["commit"]), ("complete", self.copies()[-1], "c0ffee"))

    def test_home_of_the_server_is_kept(self):
        self.run_()
        write(self.in_home(""), "Developer/app/server.txt", "made on the server")
        write(self.in_home(""), ".codex/auth.json", "FORBIDDEN")
        kept = self.keep()
        files = os.path.join(self.history, "copies", kept["copy"], "files")
        self.assertEqual(open(os.path.join(files, "Developer/app/server.txt")).read(), "made on the server")
        self.assertTrue(os.path.exists(os.path.join(files, "Developer/app/target/wt/new.txt")))
        self.assertFalse(os.path.exists(os.path.join(files, ".codex/auth.json")))
        self.assertTrue(all(p["ok"] for p in kept["parts"].values()), kept)
        write(self.in_home(""), "Developer/app/later.txt", "not yet kept")
        self.run_()  # It overwrites home, so it keeps the change first.
        self.assertFalse(os.path.exists(self.in_home("Developer/app/later.txt")))
        newest = [c for c in self.copies() if "server" in c][-1]
        self.assertTrue(os.path.exists(os.path.join(self.history, "copies", newest, "files/Developer/app/later.txt")))

    def test_case_collisions_are_decided_before_writing_files(self):
        files = {
            "Developer/app/config": ["f"],
            "Developer/app/Config": ["f"],
            "Developer/other/config": ["f"],
            "Developer/Lib": ["d"],
            "Developer/lib": ["d"],
        }
        self.assertEqual(engine.case_conflicts(files), ["Developer/Lib", "Developer/app", "Developer/lib"])

    def test_history_is_linked_and_pruned(self):
        self.run_()
        first = self.copies()[0]
        old = {n: time.strftime("%Y%m%dT%H%M%S.000Z", time.gmtime(time.time() - n * 86400)) + "-mac-00000%x" % (n % 16) for n in (1, 2, 13, 15, 20)}
        pinned = old[15].replace("-mac-", "-server-")
        for c in [*old.values(), pinned]:
            shutil.copytree(os.path.join(self.history, "copies", first), os.path.join(self.history, "copies", c), symlinks=True)
        write(self.history, "case-conflicts.json", json.dumps({pinned: ["Developer/app"]}))
        # Enough newer server copies to age the conflicted one out of the normal retention window.
        for n in (1, 2, 13, 20):
            os.mkdir(os.path.join(self.history, "copies", old[n].replace("-mac-", "-server-")))
        self.role("server", base=old[20])
        for n in range(4):
            write(self.home, ".claude/projects/p/chat.jsonl", '{"a":1}\n' * (n + 2))
            self.run_()
        have = self.copies()
        for n in (1, 2, 13, 20):
            self.assertIn(old[n], have)
        self.assertNotIn(old[15], have)
        self.assertIn(pinned, have)
        self.assertNotIn(old[20].replace("-mac-", "-server-"), have)
        self.assertEqual(len([c for c in have if c[:8] == first[:8] and c not in old.values()]), 3)
        a, b = (os.path.join(self.history, "copies", c, "files") for c in have[-2:])
        self.assertEqual(os.stat(a + "/Developer/app/a.txt").st_ino, os.stat(b + "/Developer/app/a.txt").st_ino)
        self.assertEqual(open(b + "/.claude/projects/p/chat.jsonl").read(), '{"a":1}\n' * 5)
        self.assertEqual(open(a + "/.claude/projects/p/chat.jsonl").read(), '{"a":1}\n' * 4)

    def test_a_repository_cannot_run_commands(self):
        marker = os.path.join(self.tmp, "ran")
        run = write(self.tmp, "run.sh", "#!/bin/sh\ntouch '%s'\nexit 1\n" % marker)
        os.chmod(run, 0o755)
        g = os.path.join(self.app, ".git")
        raw = git(self.app, "cat-file", "commit", "HEAD")
        head, _, text = raw.partition("\n\n")
        sig = "gpgsig -----BEGIN PGP SIGNATURE-----\n \n x\n -----END PGP SIGNATURE-----"
        signed = subprocess.run(["git", "-C", self.app, "hash-object", "-t", "commit", "-w", "--stdin"], input="%s\n%s\n\n%s\n" % (head, sig, text), check=True, capture_output=True, text=True).stdout.strip()
        git(self.app, "update-ref", "--create-reflog", "-m", "x", "refs/stash", signed)
        for k, v in {"log.showSignature": "true", "gpg.program": run, "core.fsmonitor": run, "core.sshCommand": run, "core.pager": run}.items():
            git(self.app, "config", k, v)
        git(self.app, "log", "-g", "-1", "--format=%H", "refs/stash")
        self.assertTrue(os.path.exists(marker), "the trap itself does not work")
        os.unlink(marker)
        self.run_()
        self.assertFalse(os.path.exists(marker))
        manifest = engine.read_json(os.path.join(self.history, "copies", self.copies()[-1], "manifest.json"))
        self.assertEqual(manifest["projects"]["Developer/app"][".git"]["stashes"][0], signed)
        self.assertIn("showSignature", open(self.in_home("Developer/app/.git/config")).read())

    def test_a_link_in_place_of_a_top_folder(self):
        self.run_()
        away = os.path.join(self.tmp, "away")
        for top in (".claude", "Developer"):
            os.rename(self.in_home(top), away)
            os.symlink(away, self.in_home(top))
            before = tree(away)
            write(self.home, ".claude/plans/p.md", "new " + top)
            self.run_()
            self.assertIn("not updated", engine.read_json(os.path.join(self.base, "control/status.json"))["home"])
            self.assertEqual(tree(away), before)
            os.unlink(self.in_home(top))
            os.rename(away, self.in_home(top))
        self.run_()
        self.assertEqual(open(self.in_home(".claude/plans/p.md")).read(), "new Developer")


if __name__ == "__main__":
    if len(sys.argv) > 1:
        unittest.main(warnings="ignore")
    # Each test has its own folders, so they run side by side.
    names = ["Standby." + n for n in unittest.TestLoader().getTestCaseNames(Standby)]
    with ThreadPoolExecutor(5) as pool:
        runs = list(pool.map(lambda n: subprocess.run([sys.executable, __file__, n], capture_output=True, text=True), names))
    for name, r in zip(names, runs):
        print("ok    " + name if r.returncode == 0 else "FAIL  %s\n%s" % (name, r.stderr))
    sys.exit(any(r.returncode for r in runs))
