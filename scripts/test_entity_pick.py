#!/usr/bin/env python3
"""Guardrails for entity_pick.py, offline (MCP and model stubbed).

1. Only isolated notes are sampled, and the same seed gives the same sample.
2. A model pick outside the candidate list never reaches the picks file.
3. The judge file is blind (no picked flag), mixes picked and unpicked, and its key agrees.
"""

import json
import os
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import entity_pick  # noqa: E402


def note(title, concepts):
    cs = "".join(f"- {c}\n" for c in concepts) if concepts else ""
    return (
        f"---\ntitle: {title}\nconcepts:\n{cs}---\nbody of {title}\n"
        if concepts
        else f"---\ntitle: {title}\nconcepts: []\n---\nbody of {title}\n"
    )


class EntityPick(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        wiki = self.root / "wiki"
        wiki.mkdir()
        (wiki / "a.md").write_text(note("a", ["solo1"]))
        (wiki / "b.md").write_text(note("b", []))
        (wiki / "c.md").write_text(note("c", ["shared"]))
        (wiki / "d.md").write_text(note("d", ["shared"]))

    def tearDown(self):
        self.tmp.cleanup()

    def test_isolated_excludes_shared_concepts(self):
        names = sorted(p.name for p in entity_pick.isolated_notes(self.root))
        self.assertEqual(names, ["a.md", "b.md"])
        s1 = entity_pick.sample(entity_pick.isolated_notes(self.root), 2, 7)
        self.assertEqual(s1, entity_pick.sample(entity_pick.isolated_notes(self.root), 2, 7))

    def test_run_with_stubs_filters_and_writes_blind_judge(self):
        cands = [{"slug": "alpha"}, {"slug": "beta"}, {"slug": "gamma"}]
        seen = []

        def propose(sp):
            seen.append(sp)
            return cands

        def ask(prompt):
            self.assertIn("CANDIDATES:", prompt)
            return 'sure {"picks": ["beta", "notacandidate", "beta"]}'

        out, judge = self.root / "picks.jsonl", self.root / "judge.jsonl"
        rc = entity_pick.main(
            [
                "--base-url",
                "http://stub",
                "--vault-root",
                str(self.root),
                "--sample",
                "2",
                "--seed",
                "20261210",
                "--out",
                str(out),
                "--judge-input",
                str(judge),
            ],
            propose=propose,
            ask=ask,
        )
        self.assertEqual(rc, 0)
        self.assertTrue(all(sp.startswith("/vault/wiki/") for sp in seen))
        lines = [json.loads(x) for x in out.read_text().splitlines()]
        self.assertEqual(len(lines), 2)
        for line in lines:
            self.assertEqual(line["picked"], ["beta"])  # off-list slug dropped, dupe collapsed
            self.assertTrue(Path(line["file"]).exists())
        rows = [json.loads(x) for x in judge.read_text().splitlines()]
        key = json.loads(Path(str(judge) + ".key.json").read_text())
        self.assertEqual(len(rows), 6)
        self.assertTrue(all("picked" not in r for r in rows))
        self.assertEqual(sum(key.values()), 2)
        self.assertEqual({r["id"] for r in rows}, set(key))
        picked_ids = [r["id"] for r in rows if key[r["id"]]]
        self.assertTrue(all(r["concept"] == "beta" for r in rows if r["id"] in picked_ids))
        self.assertTrue({r["concept"] for r in rows} >= {"alpha", "gamma"})


if __name__ == "__main__":
    unittest.main()
