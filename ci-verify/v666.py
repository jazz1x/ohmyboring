import os
import pathlib
import re
import subprocess
import sys

R = "drudge/src/store/vector_surreal/reads.rs"
HINT = "WITH INDEX code_relation_source "
CALL = "let sql = Self::code_relations_query(&symbol.repository_id, &symbol.id);"
INLINE = (
    'let sql = format!("SELECT kind, target_symbol_id, target_name, start_byte, end_byte '
    'FROM code_relation WHERE repository_id = {} AND source_symbol_id = {};", '
    "text(&symbol.repository_id), text(&symbol.id));"
)
MUTATIONS = [
    ("old statement (no hint)", HINT, ""),
    ("hint repo index", HINT, "WITH INDEX code_relation_repo "),
    ("hint absent index", HINT, "WITH INDEX code_relation_nothing "),
    ("hint noindex", HINT, "WITH NOINDEX "),
    ("repository condition dropped", "WHERE repository_id = {} AND", "WHERE {} != NONE AND"),
    ("call site keeps old statement", CALL, INLINE),
]


def parts(line):
    head, _, tail = line.partition("relations: [")
    rows = [r.rstrip(" ,]}") for r in tail.split("CodeRelation {")[1:]]
    keys = [
        (
            re.search(r"start_byte: (\d+)", r).group(1),
            re.search(r'kind: "(\w+)"', r).group(1),
            re.search(r"target_name: (.*?), start_byte", r).group(1),
        )
        for r in rows
    ]
    return head, rows, keys


def sets(x, y):
    a, b = parts(x), parts(y)
    return (
        f"same symbol {a[0] == b[0]}, same rows {sorted(a[1]) == sorted(b[1])} "
        f"({len(a[1])}/{len(b[1])}), same sort-key order {a[2] == b[2]}"
    )


def compare():
    out = pathlib.Path(os.environ["V666_OUT"])
    for old in sorted(out.glob("old_*.txt")):
        state = old.name[4:]
        a = old.read_text().splitlines()
        b = (out / f"new_{state}").read_text().splitlines()
        bad = [(x, y) for x, y in zip(a, b) if x != y]
        print(f"{state}: lines {len(a)}/{len(b)} differing {len(bad)}")
        for x, y in bad:
            print(f"  {x.split()[0]}: {sets(x, y)}")
        for x, y in bad[:4]:
            at = next((i for i, (p, q) in enumerate(zip(x, y)) if p != q), 0)
            print("  old:", x[:30], "...", x[max(0, at - 80) : at + 160])
            print("  new:", y[:30], "...", y[max(0, at - 80) : at + 160])


def mutate():
    file = pathlib.Path(R)
    text = file.read_text()
    cmd = "cargo test --manifest-path drudge/Cargo.toml --no-fail-fast --test code_index_surreal"
    cmd = cmd.split() + ["--", "--ignored", "--test-threads=1"]
    for name, old, new in [("control", "", "")] + MUTATIONS:
        if old and old not in text:
            print(f"{name}: NOT APPLIED", flush=True)
            continue
        file.write_text(text.replace(old, new) if old else text)
        r = subprocess.run(cmd, capture_output=True, text=True)
        failed = [ln.split()[1] for ln in r.stdout.splitlines() if ln.endswith("... FAILED")]
        passed = sum(ln.endswith("... ok") for ln in r.stdout.splitlines())
        built = "test result:" in r.stdout
        verdict = f"ok {passed} failed {failed}" if built else "BUILD FAILED"
        print(f"{name}: exit {r.returncode} {verdict}", flush=True)
        if not built:
            print(r.stderr[-2000:])
        file.write_text(text)


{"compare": compare, "mutate": mutate}[sys.argv[1]]()
