import pathlib
import subprocess
import sys

VS = "drudge/src/store/vector_surreal"
TOP = "drudge/src/store/vector_surreal.rs"
CR = f"{VS}/claim_reads.rs"
TX = f"{VS}/claim_tx.rs"
DR = f"{VS}/doc_reads.rs"
PD = f"{VS}/projection_dirty.rs"
RC = f"{VS}/recurrences.rs"
DEDUP = ".collect::<BTreeSet<_>>()\n        .into_iter()\n        .cloned()"
OPEN = " AND superseded_us = NONE AND origin != NONE"
ORDER = "ORDER BY valid_from_us DESC, predicate ASC"

M648 = [
    ("no kind index in DDL", TOP, "DEFINE INDEX claim_row_kind ON claim_row FIELDS kind;", ""),
    ("catch_up skips kind index", TOP, "self.ensure_claim_kind_index().await?;", ""),
    ("total off by one", TOP, "total: array::len($matched)", "total: array::len($matched) + 1"),
    ("limit off by one", TOP, "k = ask.k.max(0),", "k = ask.k.max(0) + 1,"),
    ("rules order flipped", CR, ORDER, "ORDER BY valid_from_us ASC, predicate ASC"),
    ("declared keeps closed", CR, "({slot}) AND superseded_us = NONE AND", "({slot}) AND"),
    ("declared keeps no origin", CR, OPEN + ";", " AND superseded_us = NONE;"),
    ("declared first colon only", CR, ".match_indices(':')", ".match_indices(':').take(1)"),
    ("declared no cid sort", CR, "held.sort_by(|a, b| a.cid.cmp(&b.cid));", ""),
    ("declared edges one list", CR, ".chunks(CLAIM_BATCH)", ".chunks(4096)"),
    ("north star no hint", CR, "claim_row WITH INDEX claim_row_slot", "claim_row"),
    ("fact slots no hint", TX, "WITH INDEX claim_row_path ", ""),
    ("unseal no hint", TX, "WITH INDEX claim_row_slot ", ""),
]
M653 = [
    ("edge batch 500", DR, "EDGE_IN_BATCH: usize = 32;", "EDGE_IN_BATCH: usize = 500;"),
    ("dirty batch 500", PD, "const BATCH: usize = 32;", "const BATCH: usize = 500;"),
    ("edges_by no cid sort", DR, "found.sort_by(|a, b| a.cid.cmp(&b.cid));", ""),
    ("edge_reads no dedup", DR, DEDUP, ".cloned()"),
    ("edge pairs no dedup", PD, DEDUP, ".cloned()"),
    ("chunk count last batch only", PD, "chunks += usize::try_from", "chunks = usize::try_from"),
    ("recurrences no cid sort", RC, "cids.sort();", ""),
    ("recurrences first page only", RC, "in cids.chunks(PAGE) {", "in cids.chunks(PAGE).take(1) {"),
    ("recurrences keeps closed", RC, OPEN, " AND origin != NONE"),
]
ER = "drudge/src/store/entity_reads.rs"
ONE = "[paths.to_vec()]"
M655 = [
    ("index batch 500", TOP, "INDEX_IN_BATCH: usize = 32;", "INDEX_IN_BATCH: usize = 500;"),
    ("index batches no dedup", TOP, DEDUP, ".cloned()"),
    ("index batches first only", TOP, ".chunks(INDEX_IN_BATCH)", ".chunks(INDEX_IN_BATCH).take(1)"),
    ("about pairs no cid sort", ER, "rows.sort_by(|a, b| a.cid.cmp(&b.cid));", ""),
    ("about pairs one list", ER, "index_batches(paths)", ONE),
    ("authors one list", CR, "index_batches(paths)", ONE),
    ("documents and chunks one list", DR, "index_batches(paths)", ONE),
]
SUITES = {
    "653": (M653[2:], [["surreal_batch_read_plans"]]),
    "655": (M655, [["surreal_batch_read_plans", "--skip", "recurrences_past"]]),
}


def test(args):
    cmd = ["cargo", "test", "--manifest-path", "drudge/Cargo.toml", "--test", args[0], "--"]
    cmd += args[1:] + ["--ignored", "--test-threads=1"]
    return subprocess.run(cmd, capture_output=True, text=True)


def main(which):
    mutations, suites = SUITES[which]
    for suite in suites:
        verdict = "green" if test(suite).returncode == 0 else "RED"
        print("control", suite[0], verdict, flush=True)
    for name, path, old, new in mutations:
        file = pathlib.Path(path)
        text = file.read_text()
        if old not in text:
            print(f"{name}: NOT APPLIED", flush=True)
            continue
        file.write_text(text.replace(old, new))
        verdict = "survived"
        for suite in suites:
            r = test(suite)
            if r.returncode != 0:
                ran = "test result:" in r.stdout
                failed = [ln.split()[0] for ln in r.stdout.splitlines() if ln.endswith("--- FAILED")]
                failed += [ln.split()[1] for ln in r.stdout.splitlines() if ln.endswith("... FAILED")]
                verdict = f"red {sorted(set(failed))}" if ran else "BUILD FAILED"
                break
        print(f"{name}: {verdict}", flush=True)
        file.write_text(text)


if __name__ == "__main__":
    main(sys.argv[1])
