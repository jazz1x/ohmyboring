import base64
import json
import sys
import urllib.request

URL, NS, DB = sys.argv[1], sys.argv[2], sys.argv[3]


def run(sql):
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
    try:
        return json.load(urllib.request.urlopen(req, timeout=60))
    except urllib.error.HTTPError as e:
        return [{"status": "ERR", "result": e.read().decode()}]


def q(items):
    return json.dumps(items, ensure_ascii=False)


many = [f"/v/{i}.md" for i in range(40)]
few = many[:32]
docs = [f"doc:{p}" for p in many]
subs = [f"s{i}" for i in range(40)]
slots = " OR ".join(f'(subject = "s{i}" AND predicate = "p")' for i in range(3))

CLAIM = {
    "rules": "SELECT cid FROM claim_row WHERE kind = 'rule' AND superseded_us = NONE ORDER BY valid_from_us DESC",
    "register kinds": "SELECT cid FROM claim_row WHERE superseded_us = NONE AND origin != NONE AND kind IN ['decision']",
    "register no kind (weekly_brief recent_claims)": "SELECT cid FROM claim_row WHERE superseded_us = NONE AND origin != NONE",
    "stalled kinds": "SELECT cid FROM claim_row WHERE superseded_us = NONE AND kind IN ['next','blocked'] AND valid_from_us < 1 AND valid_from_us >= 0",
    "north star": "SELECT cid FROM claim_row WITH INDEX claim_row_slot WHERE superseded_us = NONE AND kind = 'decision' AND subject = 'x' AND predicate IN ['goal','check']",
    "declared claims (slot batch)": f"SELECT cid FROM claim_row WHERE ({slots}) AND superseded_us = NONE AND origin != NONE",
    "claim_source_rows subject=": "SELECT value FROM claim_row WHERE subject = 'x' AND superseded_us = NONE",
    "claim_source_list_rows predicate=": "SELECT value FROM claim_row WHERE predicate = 'x' AND superseded_us = NONE",
    "claim_priors current source_path=": "SELECT value FROM claim_row WHERE source_path = 'x' AND superseded_us = NONE",
    "claim_priors sealed subject IN(1)": "SELECT value FROM claim_row WHERE superseded_us != NONE AND subject IN ['x']",
    "claim_priors sealed subject IN(40)": f"SELECT value FROM claim_row WHERE superseded_us != NONE AND subject IN {q(subs)}",
    "split_subject_rows": "SELECT subject, source_path FROM claim_row WHERE superseded_us = NONE",
    "split_samples subject IN(3)": "SELECT predicate FROM claim_row WHERE subject IN ['a','b','c'] AND superseded_us = NONE",
    "said_by_owner_counts source_path IN(3)": "SELECT source_path, count() AS n FROM claim_row WHERE source_path IN ['a','b','c'] AND said_by = 'owner' AND superseded_us = NONE GROUP BY source_path",
    "said_by_owner_counts source_path IN(40)": f"SELECT source_path, count() AS n FROM claim_row WHERE source_path IN {q(many)} AND said_by = 'owner' AND superseded_us = NONE GROUP BY source_path",
    "claim_era_counts": "SELECT count() AS n FROM claim_row WHERE superseded_us = NONE GROUP ALL",
    "claim_stale_count": "SELECT count() AS n FROM claim_row WHERE stale_us != NONE GROUP ALL",
    "claim_node_keys (gc)": "SELECT subject, predicate, kind FROM claim_row",
    "anchor due": "SELECT subject FROM claim_row WHERE anchor_hash != NONE AND stale_us = NONE ORDER BY valid_from_us ASC LIMIT 10",
    "claims_without_anchor_hash": "SELECT subject FROM claim_row WHERE anchor != NONE AND anchor_hash = NONE AND superseded_us = NONE AND stale_us = NONE",
    "slice_run_rows predicate=": "SELECT subject FROM claim_row WHERE predicate = 'run' AND string::starts_with(subject, 'k') AND origin != NONE",
    "measure closed claims": "SELECT count() AS n FROM claim_row WHERE string::starts_with(value, 'x') AND valid_from_us >= 0 AND valid_from_us < 1 GROUP ALL",
    "measure closed claims kind": "SELECT count() AS n FROM claim_row WHERE string::starts_with(value, 'x') AND valid_from_us >= 0 AND valid_from_us < 1 AND kind INSIDE ['next','decision'] GROUP ALL",
    "recurrence keys": "SELECT VALUE cid FROM claim_row WHERE kind IN ['risk','blocked'] AND superseded_us = NONE AND origin != NONE",
    "retired paths (slot)": f"SELECT VALUE source_path FROM claim_row WHERE ({slots})",
    "spellings_read (seal_note)": "SELECT subject, predicate FROM claim_row GROUP BY subject, predicate",
    "slot mx": "SELECT VALUE valid_from_us FROM claim_row WHERE subject = 's' AND predicate = 'p' AND source_path = 'x' ORDER BY valid_from_us DESC LIMIT 1",
    "fact slots": "SELECT VALUE [subject,predicate] FROM claim_row WITH INDEX claim_row_path WHERE source_path = 'x' AND kind = 'fact'",
    "unseal": f"SELECT VALUE id FROM claim_row WITH INDEX claim_row_slot WHERE ({slots}) AND kind = 'fact' AND superseded_us != NONE AND valid_from_us = 1",
    "split live": "SELECT subject FROM claim_row WHERE superseded_us = NONE",
    "split planned subject INSIDE(3)": "SELECT subject, predicate FROM claim_row WHERE subject INSIDE ['a','b','c']",
    "split now subject INSIDE(40)": f"SELECT VALUE cid FROM claim_row WHERE subject INSIDE {q(subs)} AND superseded_us = NONE",
    "split DELETE cid INSIDE": "DELETE claim_row WHERE cid INSIDE ['a','b']",
    "restated sealed": "SELECT VALUE cid FROM claim_row WHERE source_path = 'x' AND superseded_us = NONE AND [subject, predicate] INSIDE [['a','b']]",
    "delete_claims DELETE source_path=": "DELETE claim_row WHERE source_path = 'x'",
    "slot UPDATE": "UPDATE claim_row SET superseded_us = NONE WHERE subject = 's' AND predicate = 'p' AND superseded_us != NONE AND valid_from_us = 1",
}

EDGE = {
    "declared edges claims src IN(32)": f"SELECT src, dst FROM edge WHERE kind = 'claims' AND src IN {q(docs[:32])}",
    "edges_by src batch(32) kind about": f"SELECT cid FROM edge WHERE src IN {q(docs[:32])} AND (kind = 'about')",
    "edges_by dst batch(32) supersedes": f"SELECT cid FROM edge WHERE dst IN {q(docs[:32])} AND (kind = 'supersedes')",
    "edges_by dst batch(32) used/contested": f"SELECT cid FROM edge WHERE dst IN {q(docs[:32])} AND (kind IN ['used','contested'])",
    "edges_by src batch(32) kind IN": f"SELECT cid FROM edge WHERE src IN {q(docs[:32])} AND (kind IN ['about','claims','uses'])",
    "edges_by dst starts_with": f"SELECT cid FROM edge WHERE dst IN {q(docs[:32])} AND (src != 'doc:x' AND string::starts_with(src,'doc:') AND kind != 'mentions')",
    "shared_reach src": f"SELECT src, dst FROM edge WHERE src IN {q(docs[:32])} AND (kind != 'mentions')",
    "about_statements": f"SELECT src, dst FROM edge WHERE kind = 'about' AND dst IN {q(docs[:32])}",
    "entity_docs_about": "SELECT src, dst FROM edge WHERE dst IN ['concept:x'] AND kind = 'about'",
    "entity_about_pairs src IN(500)": f"SELECT src, dst FROM edge WHERE kind = 'about' AND string::starts_with(dst, 'concept:') AND src IN {q(docs)}",
    "approved_edges": "SELECT src FROM edge WHERE string::starts_with(src, 'session:slack:') AND kind IN ['used', 'contested']",
    "link_edges src=": "SELECT dst FROM edge WHERE src = 'doc:x' AND kind INSIDE ['mentions','supersedes']",
    "link_edges dst=": "SELECT src FROM edge WHERE dst = 'doc:x' AND kind INSIDE ['mentions','supersedes']",
    "handed_paths": "SELECT VALUE dst FROM edge WHERE src = 'session:x' AND kind = 'handed'",
    "supersedes_edges": "SELECT src, dst FROM edge WHERE kind = 'supersedes'",
    "delete_edges_of_kind select": "SELECT VALUE id FROM edge WHERE kind = 'similar' LIMIT 500",
    "replace_edges_of_kind select": "SELECT src, dst FROM edge WHERE kind = 'similar'",
    "replace_edges stale DELETE cid INSIDE": "DELETE edge WHERE cid INSIDE ['a','b']",
    "F4 DeleteEdgesFrom DELETE src= kind INSIDE": "DELETE edge WHERE src = 'doc:x' AND kind INSIDE ['claims','about']",
    "F4 DeleteEdgesAt DELETE src= OR dst=": "DELETE edge WHERE src = 'doc:x' OR dst = 'doc:x'",
    "gc used(kind!=)": "SELECT VALUE src FROM edge WHERE kind != 'similar'",
    "gc DELETE similar": "DELETE edge WHERE kind = 'similar' AND (src INSIDE ['a'] OR dst INSIDE ['a'])",
    "delete_nodes_with_edges SELECT": f"SELECT VALUE cid FROM edge WHERE src INSIDE {q(docs)} OR dst INSIDE {q(docs)}",
    "delete_nodes_with_edges DELETE": f"DELETE edge WHERE src INSIDE {q(docs)} OR dst INSIDE {q(docs)}",
    "uptake handed src INSIDE(40)": f"SELECT src, dst FROM edge WHERE kind = 'handed' AND src INSIDE {q(docs)}",
    "uptake supersedes": "SELECT dst FROM edge WHERE kind = 'supersedes' AND string::starts_with(dst, 'doc:')",
    "uptake handed count": "SELECT count() AS n FROM edge WHERE kind = 'handed' GROUP ALL",
    "edge_kind_count/stats": "SELECT count() AS n FROM edge WHERE kind = 'claims' GROUP ALL",
    "stats claims group": "SELECT count() AS n FROM (SELECT dst FROM edge WHERE kind = 'claims' GROUP BY dst) GROUP ALL",
    "retired_lets dst INSIDE(3)": "SELECT VALUE src FROM edge WHERE kind = 'supersedes' AND dst INSIDE ['a','b','c']",
    "retired_lets dst INSIDE(40)": f"SELECT VALUE src FROM edge WHERE kind = 'supersedes' AND dst INSIDE {q(docs)}",
}


def scan_of(plan):
    s = json.dumps(plan)
    return "SCAN" if ("TableScan" in s or "Iterate Table" in s or "DynamicScan" in s) else "index"


for title, group in (("claim_row", CLAIM), ("edge", EDGE)):
    print("==", title, len(group))
    for name, sql in group.items():
        out = run(sql + " EXPLAIN;")
        if out[0]["status"] != "OK":
            out = run("EXPLAIN " + sql + ";")
        res = out[0]["result"]
        text = json.dumps(res)
        import re

        ix = sorted(set(re.findall(r"(claim_row_\w+|edge_\w+)", text)))
        print(f"{scan_of(res):5} {name} {ix if ix else ''} {out[0]['status']}")
        if "F4" in name:
            print("      ", text[:700])
