import base64
import json
import os
import statistics
import subprocess
import sys
import time
import urllib.request

URL = "http://127.0.0.1:8000"
NS, DB = "v648_0", "d"
NOT_NOTES = r'"(^|/)(eval-|daily-brief-|weekly-brief-)[^/]*\\.md$"'
TAUT = r'"(?i)^(incident|decision|status|state|상태|결정|next[-_ ]?(step|action)|action|다음 작업)$"'
ORDER = "ORDER BY rank ASC, valid_from_us DESC, subject ASC, predicate ASC"
RULE = "kind = 'rule' AND superseded_us = NONE"
DEFINE = "DEFINE INDEX IF NOT EXISTS claim_row_kind ON claim_row FIELDS kind CONCURRENTLY;"


def run(sql, check=True):
    req = urllib.request.Request(
        URL + "/sql",
        data=sql.encode(),
        headers={
            "Accept": "application/json",
            "surreal-ns": NS,
            "surreal-db": DB,
            "Authorization": "Basic " + base64.b64encode(b"root:root").decode(),
        },
    )
    with urllib.request.urlopen(req, timeout=900) as res:
        out = json.load(res)
    if check:
        for s in out:
            if s["status"] != "OK":
                raise SystemExit(f"{s['result']} :: {sql[:300]}")
    return out


def last(sql):
    return run(sql)[-1]["result"]


def count(cond, noindex=False):
    hint = "WITH NOINDEX " if noindex else ""
    r = last(f"SELECT count() AS n FROM claim_row {hint}WHERE {cond} GROUP ALL;")
    return r[0]["n"] if r else 0


def load(total):
    step = 2000
    for start in range(0, total, step):
        run(
            "LET $e = array::map(<array>(0..1024), |$j| rand::float());"
            f"FOR $i IN {start}..{min(total, start + step)} {{"
            " LET $m = $i % 100;"
            " LET $k = IF $m < 70 { 'fact' } ELSE IF $m < 80 { 'decision' }"
            " ELSE IF $m < 85 { 'next' } ELSE IF $m < 88 { 'blocked' }"
            " ELSE IF $m < 93 { 'risk' } ELSE IF $m < 94 { 'rule' } ELSE { 'term' };"
            " LET $c = 'c' + <string>$i;"
            " CREATE type::record('claim_row', $c) SET cid = $c,"
            " subject = 's' + <string>math::floor($i / 3), predicate = 'p' + <string>($i % 3),"
            " value = 'a long enough invented value number ' + <string>$i,"
            " source_path = '/v/' + <string>($i % 50000) + '.md',"
            " valid_from_us = time::micros(time::now()) - ($i % 960) * 3600000000,"
            " superseded_us = IF $i % 7 = 0 { 1 } ELSE { NONE },"
            " kind = $k, confidence = 'certain', era = 'unanchored', origin = 'personal',"
            " project = IF $i % 2 = 0 { 'p' } ELSE { 'q' }, embedding = $e;"
            " };"
        )
        if start % 20000 == 0:
            print("loaded", start, flush=True)
    print("claim_row", count("true"), "open", count("superseded_us = NONE"))


def pid():
    cmd = ["docker", "inspect", "-f", "{{.State.Pid}}", "surreal"]
    return subprocess.check_output(cmd, text=True).strip()


def mem(field):
    out = subprocess.check_output(["sudo", "cat", f"/proc/{pid()}/status"], text=True)
    line = next(ln for ln in out.splitlines() if ln.startswith(field))
    return int(line.split()[1]) // 1024


def timed(sqls, reps=3):
    times, deltas, out = [], [], None
    for _ in range(reps):
        subprocess.run(["sudo", "sh", "-c", f"echo 5 > /proc/{pid()}/clear_refs"], check=True)
        before = mem("VmRSS")
        t = time.time()
        out = [run(s) for s in sqls]
        times.append((time.time() - t) * 1000)
        deltas.append(mem("VmHWM") - before)
    return statistics.median(times), max(deltas), out


def conds(kinds):
    c = (
        "superseded_us = NONE AND origin != NONE AND !(origin IN []) "
        f"AND !string::matches(source_path, <regex> {NOT_NOTES})"
    )
    if kinds is not None:
        c += f" AND kind IN {json.dumps(kinds)}"
    return c


def matching(kinds, hint):
    return (
        "SELECT cid, subject, predicate, value, kind, confidence, valid_from_us,"
        " project ?? '' AS project, source_path,"
        " (IF string::len(value) < 25 { 1 } ELSE { 0 })"
        f" + (IF string::matches(predicate, <regex> {TAUT}) {{ 1 }} ELSE {{ 0 }}) AS rank"
        f" FROM claim_row {hint}WHERE {conds(kinds)}"
    )


def new_register(kinds, k, hint):
    return (
        f"LET $matched = ({matching(kinds, hint)});"
        " RETURN { total: array::len($matched), rows:"
        f" (SELECT * FROM $matched {ORDER}, cid ASC LIMIT {k}) }};"
    )


def old_register(kinds, k):
    return [
        f"{matching(kinds, 'WITH NOINDEX ')} {ORDER} LIMIT {k};",
        f"SELECT count() AS n FROM claim_row WITH NOINDEX WHERE {conds(kinds)} GROUP ALL;",
    ]


def times():
    print("kind index:", "claim_row_kind" in json.dumps(last("INFO FOR TABLE claim_row;")))
    print("case | old ms/MiB | new+index ms/MiB | new noindex ms/MiB | same")
    for label, kinds, k in [
        ("no kind (weekly_brief recent_claims)", None, 12),
        ("fact", ["fact"], 8),
        ("decision", ["decision"], 8),
        ("next+blocked", ["next", "blocked"], 8),
        ("risk+assumption+blocked", ["risk", "assumption", "blocked"], 8),
    ]:
        ot, om, o = timed(old_register(kinds, k))
        nt, nm, n = timed([new_register(kinds, k, "")])
        xt, xm, _ = timed([new_register(kinds, k, "WITH NOINDEX ")])
        ans = n[0][-1]["result"]
        same = ans["total"] == o[1][0]["result"][0]["n"] and [r["value"] for r in ans["rows"]] == [
            r["value"] for r in o[0][0]["result"]
        ]
        print(f"{label} (total {ans['total']}) | {ot:.0f}/{om} | {nt:.0f}/{nm} | {xt:.0f}/{xm} | {same}")
    week = "time::micros(time::now()) - 604800000000"
    for label, sql in [
        ("rules", "FROM claim_row {h}WHERE kind = 'rule' AND superseded_us = NONE"),
        (
            "stalled next+blocked",
            "FROM claim_row {h}WHERE superseded_us = NONE AND origin != NONE"
            f" AND kind IN ['next','blocked'] AND valid_from_us < {week}",
        ),
    ]:
        base = "SELECT cid, subject, value, source_path, valid_from_us " + sql
        ot, om, _ = timed([base.replace("{h}", "WITH NOINDEX ") + " ORDER BY valid_from_us DESC;"])
        nt, nm, _ = timed([base.replace("{h}", "") + " ORDER BY valid_from_us DESC, cid ASC;"])
        print(f"{label} | {ot:.0f}/{om} | {nt:.0f}/{nm}")
    nodes = [(f"s{i * 7}", "p1") for i in range(200)]
    dsts = json.dumps([f"claim:{s}:{p}" for s, p in nodes])
    head = "SELECT cid, subject, value FROM claim_row "
    tail = " AND superseded_us = NONE AND origin != NONE;"
    old = [head + f"WHERE string::concat('claim:', subject, ':', predicate) IN {dsts}" + tail]
    new = "".join(
        head
        + "WHERE ("
        + " OR ".join(f'(subject = "{s}" AND predicate = "{p}")' for s, p in nodes[i : i + 24])
        + ")"
        + tail
        for i in range(0, len(nodes), 24)
    )
    ot, om, _ = timed(old)
    nt, nm, _ = timed([new])
    print(f"declared claims 200 slots | {ot:.0f}/{om} | {nt:.0f}/{nm}")


def info():
    r = run("INFO FOR INDEX claim_row_kind ON claim_row;", check=False)[0]
    return r["result"].get("building", r["result"]) if r["status"] == "OK" else r["result"]


def probe(tag):
    want = count(RULE, noindex=True)
    t = time.time()
    got = count(RULE)
    read_ms = (time.time() - t) * 1000
    t = time.time()
    r = run(
        f"CREATE type::record('claim_row', '{tag}') SET cid = '{tag}', subject = 'w',"
        " predicate = 'p', value = 'w', source_path = '/v/w.md', valid_from_us = 1,"
        " kind = 'rule', confidence = 'certain', era = 'unanchored';",
        check=False,
    )
    write_ms = (time.time() - t) * 1000
    return want, got, read_ms, write_ms, r[0]["status"]


def build():
    run("REMOVE INDEX IF EXISTS claim_row_kind ON claim_row;")
    t = time.time()
    run(DEFINE)
    print(f"define returned after {(time.time() - t) * 1000:.0f} ms")
    seen = []
    while True:
        status = info().get("status")
        seen.append((status, *probe(f"b{len(seen)}")))
        if status == "ready" or time.time() - t > 600:
            break
    during = [s for s in seen if s[0] != "ready"]
    print(f"ready after {time.time() - t:.1f}s; probes while not ready: {len(during)}")
    if during:
        print("  statuses", sorted({str(s[0]) for s in during}))
        print("  read mismatches", sum(s[1] != s[2] for s in during))
        print(f"  max read ms {max(s[3] for s in during):.0f}")
        print(f"  max write ms {max(s[4] for s in during):.0f}")
        print("  write errors", sum(s[5] != "OK" for s in during))
    print("after ready: index", count(RULE), "noindex", count(RULE, noindex=True))


def interrupted():
    run("REMOVE INDEX IF EXISTS claim_row_kind ON claim_row;")
    run(DEFINE)
    time.sleep(1)
    print("before kill:", info())
    subprocess.run(["docker", "kill", "surreal"], check=True, stdout=subprocess.DEVNULL)
    subprocess.run(["docker", "start", "surreal"], check=True, stdout=subprocess.DEVNULL)
    for _ in range(120):
        try:
            with urllib.request.urlopen(URL + "/health", timeout=3):
                break
        except OSError:
            time.sleep(1)
    print("after restart:", info())
    time.sleep(10)
    print("10s later:", info())
    for i in range(3):
        want, got, read_ms, _, status = probe(f"k{i}")
        print(f"unready read index={got} noindex={want} {read_ms:.0f}ms write {status}")
    env = dict(os.environ, V648_MODE="catchup", V648_FROM="0", V648_TO="1")
    t = time.time()
    subprocess.run([os.environ["V648_BIN"], "v648_diff", "--ignored", "--exact"], env=env, check=True)
    print(f"catch_up took {time.time() - t:.1f}s; status {info()}")
    print("after catch_up: index", count(RULE), "noindex", count(RULE, noindex=True))


if __name__ == "__main__":
    load(int(sys.argv[1]))
    times()
    build()
    interrupted()
