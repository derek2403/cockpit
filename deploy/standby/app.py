#!/usr/bin/env -S python3 -I
"""Runs cockpit in the standby container and keeps it at the Mac's version. docs/FALLBACK.md

  standby-app run      build, test and run cockpit; the main process of the work service
  standby-app keeper   while the server is active, keep its home folder in the history
  standby-app check    look at sign-ins, space and versions now
  standby-app health   for Docker's health check
"""
import calendar
import contextlib
import fcntl
import json
import os
import re
import secrets
import shutil
import signal
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request

HOME = os.environ.get("HOME", "/")
CONTROL = os.environ.get("STANDBY_CONTROL", "/control")
APP = os.environ.get("STANDBY_APP", "/app")
HISTORY = "/history"
REPO = os.path.join(HOME, "Developer/cockpit")
CURRENT, PREVIOUS = os.path.join(APP, "current"), os.path.join(APP, "previous")
ADDRESS, TEST_ADDRESS = "127.0.0.1:4123", "127.0.0.1:4199"
# As files and not in the environment, which every docker exec would hand to whatever it starts.
SECRETS = os.environ.get("STANDBY_SECRETS", "/run/secrets")
OURS = ("AGENT_AUTH_TOKEN", "COCKPIT_PEER_URL", "COCKPIT_PEER_KEY", "COCKPIT_PEER_SEND_KEY")
BUILD_CPUS = 4
DAY, HOUR = 86400, 3600
LOW = 20 << 30
stopping = threading.Event()


class Failed(Exception):
    """Told in one line."""


def say(text):
    print("standby: " + text, flush=True)


def now():
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


def age(stamp):
    try:
        return time.time() - calendar.timegm(time.strptime(stamp, "%Y-%m-%dT%H:%M:%SZ"))
    except (TypeError, ValueError):
        return float("inf")


def read_json(path):
    try:
        with open(path) as f:
            return json.load(f)
    except FileNotFoundError:
        return None


def write_json(path, value):
    tmp = "%s.%d.new" % (path, os.getpid())
    with open(os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as f:
        json.dump(value, f, indent=1)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, path)


def secret(name):
    try:
        with open(os.path.join(SECRETS, name)) as f:
            return f.read().strip()
    except FileNotFoundError:
        return ""


# --- What the two sides share, under control/lock ---


@contextlib.contextmanager
def control(how):
    fd = os.open(os.path.join(CONTROL, "lock"), os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        fcntl.flock(fd, how)
        yield
    finally:
        os.close(fd)


def side():
    """mac, server or split. A role file that is not valid counts as split: hands off."""
    try:
        role = read_json(os.path.join(CONTROL, "role.json"))
        if role is None:
            return "mac"
        if role["phase"] == "split" or role["active"] not in ("mac", "server"):
            return "split"
        return role["active"]
    except (OSError, ValueError, KeyError, TypeError):
        return "split"


def report(**news):
    """Puts results under checks in status.json, which every copy carries on."""
    path = os.path.join(CONTROL, "status.json")
    with control(fcntl.LOCK_EX):
        try:
            status = read_json(path) or {}
        except ValueError:
            status = {}
        status["checks"] = {**(status.get("checks") or {}), **news}
        write_json(path, status)


def wanted():
    """The versions of the Mac, or None while a copy is being applied."""
    try:
        note = read_json(os.path.join(CONTROL, "home.json")) or {}
    except ValueError:
        return None
    want = {k: note.get(k) for k in ("commit", "claude", "codex")}
    if note.get("state") != "complete" or not re.fullmatch(r"[0-9a-f]{40}", want["commit"] or ""):
        return None
    if not all(re.fullmatch(r"\d+\.\d+\.\d+[0-9A-Za-z.-]*", want[k] or "") for k in ("claude", "codex")):
        return None
    return want


# --- Building ---


def plain_env(home):
    """Without the token and the keys, for everything but cockpit itself."""
    env = {k: os.environ[k] for k in ("PATH", "RUSTUP_HOME", "LANG", "TZ", "SHELL") if k in os.environ}
    return {**env, "HOME": home, "DISABLE_AUTOUPDATER": "1"}


def few_cpus():
    os.sched_setaffinity(0, sorted(os.sched_getaffinity(0))[:BUILD_CPUS])
    os.nice(10)


def step(what, cmd, cwd, log, **more):
    log.write("\n== %s\n" % what)
    log.flush()
    home = os.path.join(APP, "home")  # Caches of cargo, npm and trunk.
    env = {**plain_env(home), "GIT_OPTIONAL_LOCKS": "0", "GIT_TERMINAL_PROMPT": "0", **more}
    p = subprocess.Popen(cmd, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=log, preexec_fn=few_cpus, start_new_session=True)
    end = time.time() + 2 * HOUR
    while p.poll() is None:
        if stopping.wait(0.5) or time.time() > end:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(p.pid, signal.SIGKILL)
            p.wait()
            raise Failed("%s: interrupted" % what)
    if p.returncode:
        raise Failed("%s failed; see %s/build.log" % (what, APP))


def build(want):
    """Makes a release folder, without touching what runs. Returns its path."""
    name = "%s_%s_%s" % (want["commit"][:12], want["claude"], want["codex"])
    release, fresh = os.path.join(APP, "releases", name), os.path.join(APP, "fresh")
    if os.path.isdir(release):
        return release
    if shutil.disk_usage(APP).free < LOW:
        raise Failed("less than %d GB is free, so nothing is built" % (LOW >> 30))
    for d in ("home", "releases", "tools"):
        os.makedirs(os.path.join(APP, d), exist_ok=True)
    src, commit = os.path.join(APP, "src"), want["commit"]
    with open(os.path.join(APP, "build.log"), "w") as log:
        log.write("%s %s\n" % (now(), name))
        shutil.rmtree(src, ignore_errors=True)  # Made anew, as an interrupted git leaves locks behind.
        step("git init", ["git", "init", "-q", src], APP, log)
        with control(fcntl.LOCK_SH):  # No copy changes home meanwhile.
            step("git fetch", ["git", "fetch", "-q", "--no-tags", "file://" + REPO, "+refs/heads/*:refs/remotes/home/*"], src, log)
        step("git checkout", ["git", "checkout", "-q", "--detach", commit], src, log)
        target = os.path.join(APP, "target")
        step("the daemon", ["cargo", "build", "--release", "--locked", "-p", "cockpit"], src, log, CARGO_TARGET_DIR=target)
        step("the page", ["trunk", "build", "--release"], src, log, CARGO_TARGET_DIR=os.path.join(target, "ui"))
        tools = os.path.join(APP, "tools", "%s_%s" % (want["claude"], want["codex"]))
        if not os.path.isdir(tools):
            part = os.path.join(APP, "tools.new")
            shutil.rmtree(part, ignore_errors=True)
            packages = ["@anthropic-ai/claude-code@" + want["claude"], "@openai/codex@" + want["codex"]]
            step("claude and codex", ["npm", "install", "-g", "--no-fund", "--no-audit", "--prefix", part, *packages], APP, log)
            for tool in ("claude", "codex"):  # npm is content without the program itself.
                found = version_of(os.path.join(part, "bin", tool), plain_env(os.path.join(APP, "home")))
                if found != want[tool]:
                    raise Failed("%s is %s instead of %s" % (tool, found, want[tool]))
            os.rename(part, tools)
    shutil.rmtree(fresh, ignore_errors=True)
    os.makedirs(fresh)
    shutil.copy2(os.path.join(target, "release/cockpit"), os.path.join(fresh, "cockpit"))
    shutil.copytree(os.path.join(src, "dist"), os.path.join(fresh, "ui"))
    os.symlink(tools, os.path.join(fresh, "tools"))
    write_json(os.path.join(fresh, "versions.json"), want)
    subprocess.run(["sync", "-f", fresh], check=False)
    os.rename(fresh, release)
    return release


# --- Starting ---


def settings(release, home, role_file, address):
    """The settings of cockpit without its secrets."""
    env = plain_env(home)
    tools = os.path.join(release, "tools/bin")
    env.update(
        PATH=tools + ":" + env["PATH"], COCKPIT_HOST="server", COCKPIT_ROLE_FILE=role_file, BIND_ADDR=address,
        WATCH_ROOT=os.path.join(home, "Developer"), COCKPIT_STATE_DIR=os.path.join(home, ".cockpit/state"),
        UI_DIR=os.path.join(release, "ui"), CLAUDE_BIN=os.path.join(tools, "claude"), CODEX_BIN=os.path.join(tools, "codex"),
    )  # fmt: skip
    if os.environ.get("CLAUDE_PERMISSION_MODE"):
        env["CLAUDE_PERMISSION_MODE"] = os.environ["CLAUDE_PERMISSION_MODE"]
    return env


def ask(address, path, token=None):
    """(status, body)"""
    req = urllib.request.Request("http://" + address + path, headers={"Authorization": "Bearer " + token} if token else {})
    try:
        with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(req, timeout=5) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()
    except (OSError, urllib.error.URLError):
        return 0, b""


def is_up(address):
    code, body = ask(address, "/api/health")
    try:
        return code == 200 and json.loads(body).get("host") == "server"
    except ValueError:
        return False


def version_of(tool, env):
    try:
        p = subprocess.run([tool, "--version"], env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=30)
        m = re.search(r"\d+\.\d+\.\d+[0-9A-Za-z.-]*", p.stdout.decode("utf-8", "replace"))
        return m[0] if m else None
    except (OSError, subprocess.TimeoutExpired):
        return None


def start_test(release):
    """With folders and a port of its own. A version that does not know the role file would start
    to work beside the Mac, so it must say itself that it is a server on standby."""
    place = os.path.join(APP, "test")
    shutil.rmtree(place, ignore_errors=True)
    os.makedirs(os.path.join(place, "home/Developer"))
    env = settings(release, os.path.join(place, "home"), os.path.join(place, "control/role.json"), TEST_ADDRESS)
    token = secrets.token_hex(32)
    with open(os.path.join(APP, "test.log"), "w") as log:
        p = subprocess.Popen([os.path.join(release, "cockpit")], cwd=place, env={**env, "AGENT_AUTH_TOKEN": token}, stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        try:
            end = time.time() + 40
            while ask(TEST_ADDRESS, "/api/health")[0] != 200:
                if p.poll() is not None or time.time() > end or stopping.is_set():
                    raise Failed("the new build does not start; see %s/test.log" % APP)
                time.sleep(0.3)
            if not is_up(TEST_ADDRESS):
                raise Failed("this version of cockpit does not know the standby")
            code, body = ask(TEST_ADDRESS, "/api/host", token)
            told = json.loads(body) if code == 200 else {}
            if (told.get("host"), told.get("active")) != ("server", "mac") or ask(TEST_ADDRESS, "/api/usage", token)[0] != 409:
                raise Failed("the new build does not stay on standby")
            code, body = ask(TEST_ADDRESS, "/")
            if code != 200 or b"<html" not in body.lower():
                raise Failed("the new build does not serve its page")
        finally:
            p.terminate()
            try:
                p.wait(20)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait()
    shutil.rmtree(place, ignore_errors=True)


def link(path, to):
    tmp = path + ".new"
    with contextlib.suppress(FileNotFoundError):
        os.unlink(tmp)
    os.symlink(to, tmp)
    os.replace(tmp, path)


def target_of(path):
    with contextlib.suppress(OSError):
        p = os.path.join(APP, os.readlink(path))
        if os.path.isdir(p):
            return p
    return None


class Daemon:
    """cockpit itself."""

    def __init__(self):
        self.process, self.lock = None, threading.RLock()

    def tick(self):
        """False once cockpit has ended by itself, as it does when the role changes. What its chats
        started may still run then, so the whole container starts again and nothing is left."""
        with self.lock:
            if self.process is None and target_of(CURRENT):
                self.start(target_of(CURRENT))
            if self.process and self.process.poll() is not None:
                say("cockpit ended with status %s" % self.process.returncode)
                return False
            return True

    def start(self, release):
        env = settings(release, HOME, os.path.join(CONTROL, "role.json"), ADDRESS)
        if os.environ.get("COCKPIT_TAKE_OVER") == "on":
            env["COCKPIT_TAKE_OVER"] = "on"
        env.update({k: secret(k) for k in OURS if secret(k)})
        say("starting cockpit %s" % os.path.basename(release))
        self.process = subprocess.Popen([os.path.join(release, "cockpit")], cwd=release, env=env, stdin=subprocess.DEVNULL, umask=0o022)

    def stop(self):
        with self.lock:
            if self.process and self.process.poll() is None:
                self.process.terminate()
                try:
                    self.process.wait(40)
                except subprocess.TimeoutExpired:
                    self.process.kill()
                    self.process.wait()
            self.process = None

    def change(self, release):
        """The link moves only once the new build is up: whatever happens before, the old one starts."""
        with self.lock:
            old = target_of(CURRENT)
            self.stop()
            try:
                self.start(release)
                end = time.time() + 40
                while time.time() < end and self.process.poll() is None:
                    if is_up(ADDRESS):
                        if old:
                            link(PREVIOUS, os.path.relpath(old, APP))
                        link(CURRENT, os.path.relpath(release, APP))
                        return True
                    time.sleep(0.3)
            except OSError as e:
                say("cannot start: %s" % e)
            self.stop()  # The next tick starts the old one.
            return False


def switch_over(daemon, release):
    old = target_of(CURRENT)
    if old == release:
        return
    with control(fcntl.LOCK_SH):  # Nobody switches sides meanwhile.
        if old and side() != "mac":
            raise Failed("the server is no longer on standby")
        if not daemon.change(release):
            raise Failed("the new build did not come up in its place")
    keep = {release, target_of(PREVIOUS)} - {None}
    for name in os.listdir(os.path.join(APP, "releases")):
        p = os.path.join(APP, "releases", name)
        if p not in keep:
            shutil.rmtree(p)
    tools = {os.path.realpath(os.path.join(p, "tools")) for p in keep}
    for name in os.listdir(os.path.join(APP, "tools")):
        p = os.path.join(APP, "tools", name)
        if os.path.realpath(p) not in tools:
            shutil.rmtree(p)


def follow(daemon):
    """Builds whenever the Mac has another version and the server is on standby."""
    failed, pause, again = None, HOUR, 0
    while not stopping.is_set():
        want, now_is = wanted(), target_of(CURRENT)
        have = now_is and read_json(os.path.join(now_is, "versions.json"))
        may = side() == "mac" or not now_is
        if want and want != have and may and (want != failed or time.time() >= again):
            say("building %s with claude %s and codex %s" % (want["commit"][:12], want["claude"], want["codex"]))
            release = None
            try:
                release = build(want)
                start_test(release)
                switch_over(daemon, release)
                say("now at %s" % want["commit"][:12])
                report(build={"at": now(), **want, "problem": None})
                failed, pause = None, HOUR
            except (Failed, OSError, ValueError, subprocess.SubprocessError) as e:
                if stopping.is_set():
                    return
                say("no change: %s" % e)
                if release and release not in (target_of(CURRENT), target_of(PREVIOUS)):
                    shutil.rmtree(release, ignore_errors=True)
                with contextlib.suppress(OSError):
                    report(build={"at": now(), **want, "problem": str(e)})
                pause = min(pause * 2, DAY) if want == failed else HOUR
                failed, again = want, time.time() + pause
        stopping.wait(20)


# --- The daily look ---


def check():
    release = target_of(CURRENT)
    env = plain_env(HOME)
    if release:
        env["PATH"] = os.path.join(release, "tools/bin") + ":" + env["PATH"]

    def run(*cmd):
        try:
            return subprocess.run(cmd, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=60)
        except (OSError, subprocess.TimeoutExpired):
            return None

    def fine(p):
        return p is not None and p.returncode == 0

    claude = run("claude", "auth", "status")
    signed = {"claude": fine(claude) and b'"loggedIn": true' in claude.stdout, "codex": fine(run("codex", "login", "status")), "github": fine(run("gh", "auth", "status"))}
    versions = {t: version_of(t, env) for t in ("claude", "codex")}
    have, want = (release and read_json(os.path.join(release, "versions.json"))) or {}, wanted() or {}
    versions["commit"] = have.get("commit")
    free = shutil.disk_usage(HOME).free
    problems = ["not signed in to %s" % k for k, ok in signed.items() if not ok]
    problems += ["%s is not at the Mac's version" % k for k, v in want.items() if v != versions.get(k)]
    if free < LOW:
        problems.append("less than %d GB is free" % (LOW >> 30))
    report(at=now(), signed_in=signed, versions=versions, free_bytes=free, problems=problems)
    return problems


def watch():
    while not stopping.is_set():
        try:
            last = ((read_json(os.path.join(CONTROL, "status.json")) or {}).get("checks") or {}).get("at")
            if age(last) >= DAY:
                say("daily check: %s" % ("; ".join(check()) or "all is well"))
        except (OSError, ValueError) as e:
            say("the daily check failed: %s" % e)
        stopping.wait(300)


# --- The services ---


def on_signals():
    for s in (signal.SIGTERM, signal.SIGINT):
        signal.signal(s, lambda *_: stopping.set())


def run():
    on_signals()
    daemon = Daemon()
    threads = [threading.Thread(target=follow, args=(daemon,)), threading.Thread(target=watch)]
    for t in threads:
        t.daemon = True
        t.start()
    lost, ended = 0, False
    while not stopping.wait(0.5):
        if not daemon.tick():
            ended = True
            break
        # The network belongs to the tailscale container. When that starts again, this one is left
        # without, and only a start of its own brings it into the new network. Docker tries that
        # once, and it fails while tailscale is down, so give tailscale time to come back first.
        lost = 0 if os.path.exists("/sys/class/net/eth0") else lost or time.time()
        if lost and time.time() - lost > 30:
            say("the network is gone; starting again")
            stopping.set()
    stopping.set()
    threads[0].join(45)  # A build ends at once; a switch may take its time.
    daemon.stop()
    sys.exit(1 if lost or ended else 0)


def newest_server_copy():
    try:
        ids = [n for n in os.listdir(os.path.join(HISTORY, "copies")) if re.fullmatch(r"\d{8}T\d{6}\.\d{3}Z-server-[0-9a-f]{6}", n)]
        return calendar.timegm(time.strptime(max(ids)[:15], "%Y%m%dT%H%M%S"))
    except (FileNotFoundError, ValueError):
        return 0


RECEIVE = ["/opt/standby/receive.sh", "--base", "/standby", "--home", HOME, "--history", HISTORY]


def cut_off():
    """Whether a copy into the home folder stopped half way, as after a power cut. While one runs, receive.sh waits for it."""
    return (read_json(os.path.join(CONTROL, "home.json")) or {}).get("state") == "applying"


def keeper():
    on_signals()
    tried = told = mended = 0
    while not stopping.is_set():
        if side() == "mac" and time.time() - mended >= HOUR and cut_off():
            mended = time.time()
            with contextlib.suppress(OSError, subprocess.SubprocessError):
                p = subprocess.run([*RECEIVE, "finish"], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, timeout=50 * 60)
                say("finished the copy into the home folder" if p.returncode == 0 and not cut_off() else "could not finish the copy into the home folder")
        if side() == "server" and time.time() - max(newest_server_copy(), tried) >= HOUR:
            tried, problem = time.time(), None
            try:
                p = subprocess.run(
                    [*RECEIVE, "keep"],
                    stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, timeout=50 * 60,
                )  # fmt: skip
                answer = json.loads(p.stdout or b"{}")
                bad = [k for k, v in answer.get("parts", {}).items() if not v["ok"]]
                problem = answer.get("error") or ("not kept whole: " + ", ".join(bad) if bad else None if p.returncode == 0 else "receive.sh failed")
            except (OSError, ValueError, subprocess.SubprocessError) as e:
                problem = type(e).__name__
            say("kept the home folder" if not problem else "could not keep the home folder: %s" % problem)
            with contextlib.suppress(OSError):
                report(kept={"at": now(), "problem": problem})
        if time.time() - told >= DAY:
            with contextlib.suppress(OSError):
                report(history_free_bytes=shutil.disk_usage(HISTORY).free)
                told = time.time()
        stopping.wait(20)


def health():
    if not os.path.exists("/sys/class/net/eth0"):
        sys.exit("no network")
    if not all(os.access(p, os.W_OK) for p in (os.path.join(HOME, ".claude"), CONTROL, APP)):
        sys.exit("a folder cannot be written")
    if not target_of(CURRENT):
        sys.exit("no build of cockpit works here yet; see checks in status.json")
    if not is_up(ADDRESS):
        sys.exit("cockpit does not answer")


if __name__ == "__main__":
    commands = {"run": run, "keeper": keeper, "check": lambda: print("\n".join(check()) or "all is well"), "health": health}
    if len(sys.argv) != 2 or sys.argv[1] not in commands:
        sys.exit(__doc__)
    os.umask(0o077)
    commands[sys.argv[1]]()
