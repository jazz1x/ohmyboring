//! A candidate's past record (`card_live._live_search` over `agents/memory/retriever.py`): the
//! door's `POST /search`, three hits with up to three of each note's claims, in the engine's own
//! order. A failure raises — a dead gauge must not read as no past record.

use super::Stop;
use super::door::Door;
use super::py::{Exc, Py};
use super::pyd::{self, FieldError};
use crate::hook::pyfmt::{J, dumps};

/// How many hits, and how many claims per hit, the card asks for.
const MAX_RESULTS: i64 = 3;
const CLAIMS: i64 = 3;

/// The engine's own keys a hit must carry (`_hit_to_document` reads each, in this order).
const REQUIRED: [&str; 6] = [
    "source_path",
    "project",
    "origin",
    "used_count",
    "contested_count",
    "said_by_owner",
];
/// The keys it hands over only when the engine sent them.
const OPTIONAL: [&str; 6] = [
    "superseded_by",
    "dist",
    "dist_kind",
    "claims",
    "claims_total",
    "related",
];

/// `_hit_to_document(hit)` then `{"id": doc.id, "snippet": doc.page_content, **doc.metadata}`.
fn hit_dict(hit: &Py) -> Result<Py, Stop> {
    let mut metadata: Vec<(String, Py)> = Vec::new();
    for key in REQUIRED {
        metadata.push((key.to_owned(), hit.item(key).map_err(Exc::crash)?.clone()));
    }
    // `"superseded_by" in hit` and the `for key in (...)` loop are one pass over the optional keys
    if let Py::Dict(pairs) = hit {
        for key in OPTIONAL {
            if let Some((_, v)) = pairs.iter().find(|(k, _)| k == key) {
                metadata.push((key.to_owned(), v.clone()));
            }
        }
    }
    let id = hit.item("id").map_err(Exc::crash)?;
    let snippet = hit.item("snippet").map_err(Exc::crash)?;
    let mut errors: Vec<FieldError> = Vec::new();
    // `Document.id` is `str | None` and takes numbers as their text
    let shown_id = match id {
        Py::Str(_) | Py::None => id.clone(),
        Py::Int(_) | Py::Float(_) => Py::Str(id.text()),
        other => {
            errors.push(FieldError::new(
                &["id".to_owned()],
                "string_type",
                "Input should be a valid string",
                other,
            ));
            Py::None
        }
    };
    let page_content = match pyd::string(&["page_content".to_owned()], snippet, 0) {
        Ok(s) => Py::Str(s),
        Err(e) => {
            errors.push(e);
            Py::None
        }
    };
    if !errors.is_empty() {
        return Err(Stop::Refused(pyd::render("Document", &errors)));
    }
    let mut dict = vec![
        ("id".to_owned(), shown_id),
        ("snippet".to_owned(), page_content),
    ];
    dict.extend(metadata);
    Ok(Py::Dict(dict))
}

/// `collabs.search(query)`.
pub async fn search(door: &Door, query: &str) -> Result<Vec<Py>, Stop> {
    let body = dumps(
        &J::obj([
            ("query", J::str(query)),
            ("max_results", J::Int(MAX_RESULTS)),
            ("claims", J::Int(CLAIMS)),
        ]),
        true,
        false,
    );
    let payload =
        super::wire::engine_post(door.search_wire(), &format!("{}/search", door.base()), body)
            .await
            .map_err(|stop| match stop {
                Stop::Refused(text) => Stop::Refused(format!("engine /search failed: {text}")),
                crashed @ Stop::Crashed(_) => crashed,
            })?;
    let hits = payload
        .item("hits")
        .and_then(Py::iterate)
        .map_err(Exc::crash)?;
    hits.iter().map(hit_dict).collect()
}
