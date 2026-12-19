"""Runs the real pure parts of `src/ohmyboring/distill/` over a list of cases and prints the results.

argv[1] is a JSON list of {"op": ..., ...}. Output is one JSON list, one entry per case: what the
function returned, or {"crash": <exception name>} where Python raised.
"""

import contextlib
import io
import json
import sys

from ohmyboring.distill import chunks, polish, readability, settings
from ohmyboring.distill import resolution as res
from ohmyboring.distill.nodes import claims, evidence
from ohmyboring.distill.nodes import note as note_node
from ohmyboring.distill.nodes import verify as verify_node
from ohmyboring.distill.prompts.correction import LANGUAGE_CORRECTION
from ohmyboring.distill.prompts.draft import build_prompt
from ohmyboring.distill.prompts.polish import build_polish_prompt
from ohmyboring.distill.prompts.repair import build_repair_prompt
from ohmyboring.distill.prompts.sections import body_format_contract


def report_of(report):
    return {
        "resolution": report.resolution,
        "ok": report.ok,
        "missing": list(report.missing),
        "claim_count": report.claim_count,
        "seen": list(report.evidence_tokens_seen),
        "kept": list(report.evidence_tokens_kept),
    }


def polish_of(result):
    if isinstance(result, polish.Polished):
        return {"kind": "Polished", "body": result.body}
    return {"kind": type(result).__name__, "reason": result.reason}


def prepared(parsed):
    return note_node.prepare_note(parsed)


def op_draft(c):
    return build_prompt(c["text"], c["origin"], c["repo"], note_lang=c["lang"], resolution=c["resolution"])


def op_repair(c):
    note = prepared(c["parsed"])
    report = res.verify_note_resolution(note, c["transcript"], c["resolution"])
    return build_repair_prompt(c["text"], c["origin"], c["repo"], note, report, c["resolution"])


def op_polish_prompt(c):
    return build_polish_prompt(c["body"], c["lang"], retry_reason=c.get("retry_reason"))


def op_contract(c):
    return [res.resolution_prompt_contract(c["resolution"]), body_format_contract(c["lang"], c["resolution"])]


def op_split(c):
    return chunks.split(c["text"], c["limit"])


def op_pick(c):
    return chunks.pick(c["total"], c["cap"])


def op_merge(c):
    parts = [(i, prepared(p)) for i, p in c["parts"]]
    return chunks.merge(parts, c["total"])


def op_tokens(c):
    return list(res._evidence_tokens(c["text"]))


def op_verify(c):
    return report_of(res.verify_note_resolution(c["note"], c["transcript"], c["resolution"]))


def op_unreachable(c):
    return res.evidence_tokens_unreachable(c["transcript"], c["resolution"])


def op_survives(c):
    return res.body_survives_storage_normalize(c["body"])


def op_prepare(c):
    return prepared(c["parsed"])


def op_verified(c):
    note = prepared(c["parsed"])
    state = {"resolution": c["resolution"], "repo": c["repo"], "text": c["transcript"]}
    note, report = verify_node.verified(note, state)
    return {"note": note, "report": report_of(report)}


def op_claims(c):
    return claims.ensure_required_claim_kinds(prepared(c["parsed"]), c["resolution"], c["repo"])


def op_evidence(c):
    note = prepared(c["parsed"])
    return evidence.ensure_required_evidence_tokens(note, c["transcript"], c["resolution"])


def op_judge(c):
    return polish_of(polish.judge(c["original"], c["rewritten"]))


def op_facts(c):
    return sorted(polish.facts(c["text"]))


def op_signals(c):
    return readability.body_signals(c["body"])


def op_as_prose(c):
    return chunks._as_prose(c["body"])


def op_correction(_c):
    return LANGUAGE_CORRECTION


OPS = {name[3:]: fn for name, fn in globals().items() if name.startswith("op_")}


def run(case):
    settings.NOTE_LANG = case.get("lang", "auto")
    # read from the environment at import; a case that names its own value sets it the same way
    res.SECTION_MIN_CONTENT_CHARS = case.get("section_min", 1)
    with contextlib.redirect_stderr(io.StringIO()):
        try:
            return OPS[case["op"]](case)
        except Exception as e:  # noqa: BLE001 - the scene compares the name
            return {"crash": type(e).__name__}


cases = json.load(open(sys.argv[1], encoding="utf-8"))
print(json.dumps([run(c) for c in cases], ensure_ascii=False))
