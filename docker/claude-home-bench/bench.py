#!/usr/bin/env python3
"""Claude home on mindmount: one multi-turn Claude Code run per arm, arms rotated.

Each run starts a long-lived `claude -p --input-format stream-json` process with CLAUDE_CONFIG_DIR
in the arm's root, sends the initialize control request and five turns, then resumes the session in
a second process for one more turn, as an agent platform drives Claude Code. Every stdout event is
timestamped. The OAuth token is read from $CLAUDE_TOKEN_FILE into the child's environment only;
it is never printed or written anywhere.

Usage: bench.py --arm NAME=ROOT [--arm ...] --runs N --out results.jsonl [--status NAME=MOUNT]
"""
import argparse, json, os, shutil, subprocess, sys, threading, time, uuid, queue
from pathlib import Path

TOKEN_FILE = Path(os.environ["CLAUDE_TOKEN_FILE"])
WORK_ROOT = Path(os.environ.get("WORK_ROOT", "/tmp/claude-home-bench/work"))   # local disk in every arm
MODEL = "claude-haiku-5-5"
ALLOWED_TOOLS = ["Read", "Write", "Edit", "Bash(mv:*)", "Bash(wc:*)", "Bash(ls:*)", "Bash(cat:*)"]
TURNS = [
    "Create a file notes.md in the current directory with the heading '# Spike notes'. Reply 'done' only.",
    "Append three short bullet points about file systems to notes.md. Reply 'done' only.",
    "Read notes.md and tell me how many lines it has. Reply with the number only.",
    "Rename notes.md to fs-notes.md. Reply 'done' only.",
    "Summarise fs-notes.md in one line.",
]
RESUME_TURN = "What is the file called now? Reply with the name only."
TURN_TIMEOUT_S = 180
SETTINGS = {"permissions": {"deny": []}, "includeCoAuthoredBy": False}
CLAUDE_MD = "# Spike agent\n\nYou are a test agent. Keep replies to one line. Work only in the current directory.\n"


def child_env(config_dir: Path) -> dict:
    keep = ("PATH", "HOME", "USER", "SHELL", "LANG", "TERM", "TMPDIR")
    env = {k: os.environ[k] for k in keep if k in os.environ}
    env.update({k: v for k, v in os.environ.items() if k.startswith("LC_")})
    env["CLAUDE_CONFIG_DIR"] = str(config_dir)
    env["DISABLE_AUTOUPDATER"] = "1"
    env["CLAUDE_CODE_OAUTH_TOKEN"] = TOKEN_FILE.read_text().strip()
    return env


class Proc:
    """A claude process; stdout lines land in a queue as (monotonic time, parsed event)."""

    def __init__(self, args, env, cwd, log_path):
        self.t0 = time.monotonic()
        self.p = subprocess.Popen(args, env=env, cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=open(log_path.with_suffix(".stderr"), "w"), text=True, bufsize=1)
        self.q = queue.Queue()
        self.log = open(log_path, "w")
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        for line in self.p.stdout:
            t = time.monotonic() - self.t0
            self.log.write(f"{t:.4f}\t{line}")
            try:
                ev = json.loads(line)
            except json.JSONDecodeError:
                continue
            self.q.put((t, ev))
        self.q.put((time.monotonic() - self.t0, None))

    def send(self, obj):
        self.p.stdin.write(json.dumps(obj) + "\n")
        self.p.stdin.flush()
        return time.monotonic() - self.t0

    def wait_for(self, pred, timeout=TURN_TIMEOUT_S):
        deadline = time.monotonic() + timeout
        while True:
            t, ev = self.q.get(timeout=max(0.01, deadline - time.monotonic()))
            if ev is None:
                raise RuntimeError("claude exited early")
            if pred(ev):
                return t, ev

    def close(self):
        try:
            self.p.stdin.close()
        except BrokenPipeError:
            pass
        try:
            self.p.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.p.terminate()
            self.p.wait(timeout=5)
        end = time.monotonic() - self.t0
        self.log.close()
        return end


def is_result(ev):
    return ev.get("type") == "result"


def initialize(proc):
    rid = str(uuid.uuid4())
    proc.send({"type": "control_request", "request_id": rid, "request": {"subtype": "initialize"}})
    t, _ = proc.wait_for(lambda e: e.get("type") == "control_response")
    return t


def turn(proc, text):
    sent = proc.send({"type": "user", "message": {"role": "user", "content": text}})
    t, ev = proc.wait_for(is_result)
    return {"wall_ms": round((t - sent) * 1000, 1), "duration_ms": ev.get("duration_ms"),
            "duration_api_ms": ev.get("duration_api_ms"), "is_error": ev.get("is_error"),
            "num_turns": ev.get("num_turns"), "reply": str(ev.get("result", ""))[:80]}


def mount_status(mount):
    try:
        return (Path(mount) / ".mindmount" / "status").read_text()
    except OSError as e:
        return f"unavailable: {e}"


def one_run(arm, root, run_id, logs, status_mount):
    config = Path(root) / f"cc-{run_id}"
    work = WORK_ROOT / f"{arm}-{run_id}"
    for d in (config, work):
        if d.exists():
            shutil.rmtree(d)
        d.mkdir(parents=True)
    t_seed = time.monotonic()
    (config / "settings.json").write_text(json.dumps(SETTINGS, indent=2))
    (config / "CLAUDE.md").write_text(CLAUDE_MD)
    seed_ms = (time.monotonic() - t_seed) * 1000
    env = child_env(config)
    base = ["claude", "-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
            "--include-partial-messages", "--model", MODEL, "--allowedTools", *ALLOWED_TOOLS]
    rec = {"arm": arm, "run": run_id, "seed_ms": round(seed_ms, 1), "status_before": mount_status(status_mount) if status_mount else None}

    p = Proc(base, env, work, logs / f"{arm}-{run_id}-main.jsonl")
    rec["init_ms"] = round(initialize(p) * 1000, 1)
    rec["turns"] = [turn(p, t) for t in TURNS]
    rec["main_total_ms"] = round(p.close() * 1000, 1)
    sid = next((json.loads(l.split("\t", 1)[1]).get("session_id")
                for l in open(logs / f"{arm}-{run_id}-main.jsonl") if '"subtype":"init"' in l.replace(" ", "")), None)
    rec["session_id"] = sid

    r = Proc(base + ["--resume", sid], env, work, logs / f"{arm}-{run_id}-resume.jsonl")
    rec["resume_init_ms"] = round(initialize(r) * 1000, 1)
    rec["resume_turn"] = turn(r, RESUME_TURN)
    rec["resume_total_ms"] = round(r.close() * 1000, 1)
    rec["status_after"] = mount_status(status_mount) if status_mount else None
    files = [f for f in config.rglob("*") if f.is_file()]
    rec["config_files"] = len(files)
    rec["config_bytes"] = sum(f.stat().st_size for f in files)
    rec["work_ok"] = (work / "fs-notes.md").exists()
    return rec


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--arm", action="append", required=True, help="NAME=ROOT")
    ap.add_argument("--status", action="append", default=[], help="NAME=MOUNT for /.mindmount/status")
    ap.add_argument("--runs", type=int, default=10)
    ap.add_argument("--out", required=True)
    a = ap.parse_args()
    arms = [tuple(s.split("=", 1)) for s in a.arm]
    status = dict(s.split("=", 1) for s in a.status)
    out = Path(a.out)
    logs = out.parent / "logs"
    logs.mkdir(parents=True, exist_ok=True)
    stamp = time.strftime("%H%M%S")
    with open(out, "a") as f:
        for i in range(a.runs):
            order = arms[i % len(arms):] + arms[:i % len(arms)]   # rotate so no arm always goes first
            for arm, root in order:
                run_id = f"{stamp}-{i:02d}"
                try:
                    rec = one_run(arm, root, run_id, logs, status.get(arm))
                except Exception as e:   # record and keep going; one bad run must not end the benchmark
                    rec = {"arm": arm, "run": run_id, "error": repr(e)}
                f.write(json.dumps(rec) + "\n")
                f.flush()
                turns = rec.get("turns", [])
                print(f"run {i} {arm}: init {rec.get('init_ms')} ms, turns {[t['wall_ms'] for t in turns]}, "
                      f"resume {rec.get('resume_init_ms')} ms, error {rec.get('error')}", flush=True)


if __name__ == "__main__":
    sys.exit(main())
