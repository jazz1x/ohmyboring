import base64
import collections
import json
import os
import pathlib
import subprocess
import urllib.request

from mutate import M648

SURVIVED = (
    "declared keeps no origin",
    "declared no cid sort",
    "north star no hint",
    "fact slots no hint",
    "unseal no hint",
)
OUT = os.environ["V648_OUT"]


def sql(statement):
    req = urllib.request.Request(
        "http://127.0.0.1:8000/sql",
        data=statement.encode(),
        headers={
            "Accept": "application/json",
            "surreal-ns": "v648_5",
            "surreal-db": "d",
            "Authorization": "Basic " + base64.b64encode(b"root:root").decode(),
        },
    )
    out = json.load(urllib.request.urlopen(req, timeout=60))
    assert out[-1]["status"] == "OK", out
    return out[-1]["result"]


def driver():
    cmd = "cargo test --manifest-path drudge/Cargo.toml --no-run --test zz_v648_diff"
    got = subprocess.run(cmd.split() + ["--message-format=json"], capture_output=True, text=True)
    for line in got.stdout.splitlines():
        m = json.loads(line)
        if m.get("executable") and m["target"]["name"] == "zz_v648_diff":
            return m["executable"]
    raise SystemExit("no driver")


def read(tag, state):
    return pathlib.Path(f"{OUT}/{tag}_{state}.txt").read_text().split("\n")


for name, path, old, new in M648:
    if name not in SURVIVED:
        continue
    file = pathlib.Path(path)
    text = file.read_text()
    assert old in text, name
    file.write_text(text.replace(old, new))
    env = dict(os.environ, V648_MODE="query", V648_TAG="mut")
    subprocess.run(
        [driver(), "v648_diff", "--ignored", "--exact"],
        env=env,
        check=True,
        capture_output=True,
    )
    file.write_text(text)
    bad = collections.Counter()
    for state in range(6):
        for x, y in zip(read("old", state), read("mut", state)):
            if x != y and x.split()[0] != "pairs-order":
                bad[x.split()[0]] += 1
    print(f"mutant [{name}] answers differing from old code: {dict(bad)}", flush=True)

notes = sql("SELECT VALUE source_path FROM claim_row WHERE kind = 'fact'")
notes = sorted(set(notes))[:200]
slots = sql(
    "SELECT subject, predicate, valid_from_us FROM claim_row "
    "WHERE kind = 'fact' AND superseded_us != NONE LIMIT 200"
)
differing = collections.Counter()
for note in notes:
    q = (
        "SELECT VALUE [subject, predicate] FROM claim_row{} WHERE source_path = "
        f"{json.dumps(note)} AND kind = 'fact'"
    )
    a = sql(q.format(" WITH INDEX claim_row_path"))
    b = sql(q.format(""))
    differing["fact slots"] += sorted(map(json.dumps, a)) != sorted(map(json.dumps, b))
for s in slots:
    q = (
        f"SELECT VALUE id FROM claim_row{{}} WHERE (subject = {json.dumps(s['subject'])} "
        f"AND predicate = {json.dumps(s['predicate'])}) AND kind = 'fact' "
        f"AND superseded_us != NONE AND valid_from_us = {s['valid_from_us']}"
    )
    a = sql(q.format(" WITH INDEX claim_row_slot"))
    b = sql(q.format(""))
    differing["unseal"] += sorted(a) != sorted(b)
print(f"notes {len(notes)} slots {len(slots)} hinted vs unhinted {dict(differing)}")
for label, q in (
    (
        "fact slots",
        "SELECT VALUE [subject, predicate] FROM claim_row WHERE source_path = 'x' AND kind = 'fact'",
    ),
    (
        "unseal",
        "SELECT VALUE id FROM claim_row WHERE (subject = 'x' AND predicate = 'p') AND kind = 'fact' AND superseded_us != NONE AND valid_from_us = 1",
    ),
):
    plan = json.dumps(sql(q + " EXPLAIN"))
    print(f"unhinted {label}: {plan[:500]}")
