"""Offline smoke test by default. Explicit --agent runs use the provider account."""
import argparse
import datetime
import json
from pathlib import Path
import shutil
import sqlite3
import subprocess
import tempfile
import time


def incidents(folder):
    with sqlite3.connect(":memory:") as db:
        db.execute("create table orders (receipt text not null)")
        try:
            db.execute("insert into orders values (NULL)")
        except sqlite3.IntegrityError as error:
            yield "sqlite", "Order creation failed", str(error), "orders.receipt"
    subprocess.run(["git", "init", "-q"], cwd=folder, check=True)
    result = subprocess.run(["git", "checkout", "release-missing"], cwd=folder,
                            capture_output=True, text=True, check=False)
    if result.returncode == 0 or "release-missing" not in result.stderr:
        raise RuntimeError("Unexpected Git fixture")
    yield "git", "Deployment failed", result.stderr.strip(), "release-missing"


def diagnose(binary, folder, raw):
    path = folder / "service.log"
    path.write_text(raw, encoding="utf8")
    subprocess.run([binary, "ingest", "--no-config", path.name], cwd=folder, check=True)
    p = subprocess.Popen([binary, "mcp", "--no-config", "--stdio"], cwd=folder,
                         stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, encoding="utf8")

    def call(number, method, params):
        message = dict(jsonrpc="2.0", method=method, params=params)
        if number:
            message["id"] = number
        print(json.dumps(message), file=p.stdin, flush=True)
        if number:
            for line in p.stdout:
                reply = json.loads(line)
                if reply.get("id") == number:
                    return reply["result"]
            raise RuntimeError("MCP session closed early")

    try:
        call(1, "initialize", dict(protocolVersion="2025-06-18", capabilities={},
                                   clientInfo=dict(name="bench", version="1")))
        call(None, "notifications/initialized", {})
        result = call(2, "tools/call", dict(name="diagnose", arguments={"window": "1h"}))
        if result.get("isError"):
            raise RuntimeError(result["content"])
        return result["content"][0]["text"]
    finally:
        p.stdin.close()
        try:
            p.wait(timeout=5)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--agent", action="append", choices=["codex", "claude"], default=[])
    args = parser.parse_args()
    commands = {
        "codex": ["exec", "--ephemeral", "--ignore-user-config", "--sandbox", "read-only",
                  "--skip-git-repo-check", "-"],
        "claude": ["-p", "--tools", "", "--no-session-persistence"],
    }
    for agent in args.agent:
        if not shutil.which(agent):
            parser.error(f"Missing {agent}")
    with tempfile.TemporaryDirectory() as work:
        for app, symptom, error, clue in incidents(work):
            folder = Path(work) / app
            folder.mkdir()
            now = datetime.datetime.now(datetime.timezone.utc)
            lines = []
            for i in range(120):
                ts = (now - datetime.timedelta(seconds=120-i)).isoformat(timespec="seconds")
                event = "ERROR " + error if i in (45, 78, 100) else f"INFO health check {i} ok"
                lines.append(f"{ts} {event}\n")
            raw = "".join(lines)
            summary = diagnose(str(args.binary.resolve()), folder, raw)
            if clue not in summary:
                raise RuntimeError(f"{app} diagnostic clue missing")
            for arm, evidence in [("raw", raw), ("starlist", summary)]:
                row = dict(app=app, arm=arm, evidence_chars=len(evidence))
                if not args.agent:
                    print(json.dumps(row))
                for agent in args.agent:
                    prompt = (f"{symptom}. Based only on the evidence below, identify the exact "
                              "failing identifier and propose a remedy in two sentences. "
                              "Do not use tools.\n" + evidence)
                    start = time.monotonic()
                    with tempfile.TemporaryDirectory() as empty:
                        run = subprocess.run([shutil.which(agent), *commands[agent]], input=prompt,
                                             cwd=empty, capture_output=True, text=True,
                                             encoding="utf8", timeout=180, check=True)
                    print(json.dumps(dict(row, agent=agent, seconds=round(time.monotonic()-start, 2),
                                          named_clue=clue in run.stdout, answer=run.stdout.strip())))


if __name__ == "__main__":
    main()
