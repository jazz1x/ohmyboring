"""Apply one mutation to the checkout. Each old text must occur exactly once."""

import pathlib
import sys

GUARD = "drudge/src/store/vector_surreal/fill_guard.rs"
FILL = "drudge/src/store/vector_surreal.rs"
DOC = "drudge/src/store/vector_surreal/doc_tx.rs"

MUTATIONS = {
    "base": [],
    "empty-fill-ignores-pg-notes": [(GUARD, "if !has_notes && !", "if !")],
    "empty-fill-ignores-wipe-loss": [
        (GUARD, "if !has_notes && !self.wipe_loss(store).await?.blocks() {", "if !has_notes {")
    ],
    "sync-not-checked": [
        ("drudge/src/main.rs", "matches!(cmd, Cmd::Serve | Cmd::Sync)", "matches!(cmd, Cmd::Serve)")
    ],
    "sha-not-held-back": [
        (
            "drudge/src/ingest.rs",
            "let sha_waits = store.surreal_client().is_some();",
            "let sha_waits = false;",
        )
    ],
    "name-merge-not-counted": [(GUARD, "if merges > 0 {", "if false && merges > 0 {")],
    "done-before-compare": [
        (
            FILL,
            "if filled.iter().all(FillTable::same) {\n            self.run_retrying(FILL_DONE).await?;",
            "self.run_retrying(FILL_DONE).await?;\n        if filled.iter().all(FillTable::same) {",
        )
    ],
    "empty-fill-mismatch-accepted": [(GUARD, "tables.iter().all(FillTable::same),", "!tables.is_empty(),")],
    "chunk-always-rewritten": [
        (
            DOC,
            "(SELECT cid, source_path, project, doc_updated_us, \\\n         content, origin, "
            "embedding FROM array::map($keep, |$c| type::record('chunk', $c))));",
            "[]);",
        )
    ],
    "chunk-compared-by-id-only": [
        (
            DOC,
            "LET $new = array::complement([{rows}], (SELECT cid, source_path, project, "
            "doc_updated_us, \\\n         content, origin, embedding FROM array::map($keep, "
            "|$c| type::record('chunk', $c))));",
            "LET $have = (SELECT VALUE cid FROM array::map($keep, "
            "|$c| type::record('chunk', $c)));\n         "
            "LET $new = array::filter([{rows}], |$r| $r.cid NOTINSIDE $have);",
        )
    ],
}


def main() -> None:
    for path, old, new in MUTATIONS[sys.argv[1]]:
        file = pathlib.Path(path)
        text = file.read_text(encoding="utf-8")
        found = text.count(old)
        if found != 1:
            sys.exit(f"{path}: expected 1 match, found {found}")
        file.write_text(text.replace(old, new), encoding="utf-8")
        print(f"mutated {path}")


main()
