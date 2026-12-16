//! A note's current claims with what each replaced (`card_live._live_pairs`): the engine's
//! `GET /claim-priors` through the door.
//!
//! An unreachable door or a body that does not parse is not a refusal: the row says it could not
//! read the prior ([`Pairs::Unread`]) and one stderr line says why. It is never drawn as an absent
//! prior.

use super::Stop;
use super::door::{Door, quote};
use super::py::{Exc, Py};
use super::pyd::{self, FieldError};
use super::types::{Pairs, SealedValue, ValuePair};
use crate::hook::Outcome;
use crate::verdict_window::py_repr;

/// `str(e)` of what `_live_pairs` catches: its `KeyError`s, `TypeError`s, `ValueError`s.
fn said(e: Exc) -> String {
    e.text
}

fn string_field(object: &Py, name: &str, errors: &mut Vec<FieldError>) -> Option<String> {
    let loc = [name.to_owned()];
    if let Some(v) = object.get(name).ok().flatten() {
        pyd::string(&loc, v, 0).map_err(|e| errors.push(e)).ok()
    } else {
        errors.push(pyd::missing(&loc, object));
        None
    }
}

/// `SealedValue(**prior)`.
fn sealed_of(prior: &Py) -> Result<SealedValue, String> {
    if !matches!(prior, Py::Dict(_)) {
        return Err(format!(
            "card_types.SealedValue() argument after ** must be a mapping, not {}",
            prior.type_name()
        ));
    }
    let mut errors = Vec::new();
    let value = string_field(prior, "value", &mut errors);
    let note = string_field(prior, "note", &mut errors);
    let superseded_at = string_field(prior, "superseded_at", &mut errors);
    match (value, note, superseded_at) {
        (Some(value), Some(note), Some(superseded_at)) => Ok(SealedValue {
            value,
            note,
            superseded_at,
        }),
        _ => Err(pyd::render("SealedValue", &errors)),
    }
}

/// One claim of the answer as `ValuePair(subject=…, predicate=…, value=…, prior=…)`.
fn pair_of(c: &Py) -> Result<ValuePair, String> {
    let subject = c.item("subject").map_err(said)?;
    let predicate = c.item("predicate").map_err(said)?;
    let value = c.item("value").map_err(said)?;
    let prior = if c.item("state").map_err(said)?.as_str() == Some("prior") {
        Some(sealed_of(c.item("prior").map_err(said)?)?)
    } else {
        None
    };
    let mut errors = Vec::new();
    let mut text = |name: &str, v: &Py| {
        pyd::string(&[name.to_owned()], v, 0)
            .map_err(|e| errors.push(e))
            .ok()
    };
    let (subject, predicate, value) = (
        text("subject", subject),
        text("predicate", predicate),
        text("value", value),
    );
    match (subject, predicate, value) {
        (Some(subject), Some(predicate), Some(value)) => Ok(ValuePair {
            subject,
            predicate,
            value,
            prior,
        }),
        _ => Err(pyd::render("ValuePair", &errors)),
    }
}

fn claims(payload: &Py) -> Result<Vec<ValuePair>, String> {
    payload
        .item("claims")
        .and_then(Py::iterate)
        .map_err(said)?
        .iter()
        .map(pair_of)
        .collect()
}

/// `_live_pairs(note)`.
pub async fn read(door: &Door, note: &str, out: &mut Outcome) -> Result<Pairs, Stop> {
    let path = format!("/claim-priors?source={}", quote(note));
    let why = match door.json(&path).await {
        Ok(payload) => match claims(&payload) {
            Ok(found) => return Ok(Pairs::Found(found)),
            Err(why) => why,
        },
        Err(Stop::Refused(why)) => why,
        Err(crashed @ Stop::Crashed(_)) => return Err(crashed),
    };
    out.warn(&format!(
        "[card] claim-priors for {} unreadable: {why}",
        py_repr(note)
    ));
    Ok(Pairs::Unread)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(extra: &[(&str, Py)]) -> Py {
        let mut fields = vec![
            ("subject".to_owned(), Py::str("배포")),
            ("predicate".to_owned(), Py::str("주기")),
            ("value".to_owned(), Py::str("주 1회")),
            ("state".to_owned(), Py::str("current")),
        ];
        fields.extend(extra.iter().map(|(k, v)| ((*k).to_owned(), v.clone())));
        Py::Dict(fields)
    }

    #[test]
    fn a_current_claim_has_no_prior_and_a_prior_state_carries_its_sealed_value() {
        let plain = pair_of(&claim(&[])).ok();
        assert_eq!(plain.map(|p| p.prior), Some(None));
        let sealed = Py::Dict(vec![
            ("value".to_owned(), Py::str("주 2회")),
            ("note".to_owned(), Py::str("/vault/wiki/wiki-1.md")),
            ("superseded_at".to_owned(), Py::str("2026-10-05T00:00:00Z")),
        ]);
        let mut with_prior = claim(&[("prior", sealed)]);
        if let Py::Dict(fields) = &mut with_prior {
            fields.retain(|(k, _)| k != "state");
            fields.push(("state".to_owned(), Py::str("prior")));
        }
        assert_eq!(
            pair_of(&with_prior)
                .ok()
                .and_then(|p| p.prior)
                .map(|s| s.value),
            Some("주 2회".to_owned())
        );
    }

    #[test]
    fn what_does_not_rebuild_reads_like_python_says_it() {
        assert_eq!(
            pair_of(&Py::Dict(Vec::new())).err().as_deref(),
            Some("'subject'")
        );
        let mut bad = claim(&[]);
        if let Py::Dict(fields) = &mut bad {
            fields[2].1 = Py::Int(5);
        }
        let why = pair_of(&bad).err().unwrap_or_default();
        assert!(why.starts_with("1 validation error for ValuePair\nvalue\n"));
        let mut prior_none = claim(&[("prior", Py::None)]);
        if let Py::Dict(fields) = &mut prior_none {
            fields[3].1 = Py::str("prior");
        }
        assert_eq!(
            pair_of(&prior_none).err().as_deref(),
            Some("card_types.SealedValue() argument after ** must be a mapping, not NoneType")
        );
    }
}
