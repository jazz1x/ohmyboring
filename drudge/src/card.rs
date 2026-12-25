//! What the Slack cards share, ported from `agents/slack/card_*.py`: the registers the engine
//! keeps, the past approvals a card confirms, the card's own judged history, what it rests and
//! suppresses, and the clients for `/search` and `/claim-source`.
//!
//! The pre-card advice step ([`crate::advice_write`]) is the first caller. The morning card's
//! render-only half ([`morning`]) reads the same things and adds its own lanes (`repairs`,
//! `review`, `score`, `posted`), the words in three languages (`i18n`, `config`) and the
//! block-building and fitting (`view`); the posting half ([`post`]) adds the stored advice
//! (`stored`), the claim pairs (`pairs`) and the Slack post, the events and the handover. Each
//! piece keeps Python's order of reads and its refusals: [`Stop`] says whether `main()` catches
//! what went wrong (exit 3) or nothing does (exit 1) — and a render-only run has no `main()`
//! catch, so both are exit 1.

pub mod config;
pub mod cross_check;
pub mod door;
pub mod history;
pub mod i18n;
pub mod morning;
pub mod mt;
pub mod pairs;
pub mod post;
pub mod posted;
pub mod press;
pub mod py;
pub mod pyd;
pub mod pyjson;
pub mod pytime;
pub mod registers;
pub mod repairs;
pub mod resolve;
pub mod review;
pub mod score;
pub mod search;
pub mod stored;
pub mod types;
pub mod vault;
pub mod verdicts;
pub mod view;
pub mod wire;

use crate::hook::Env;
use crate::hook::pyfmt::strip;
use crate::llm::ollama::{OllamaError, one_line};

/// What `ChatOllama.invoke` raising ends a run as: a reply that is empty or not an object is a
/// `ValueError` (`main` catches it), anything the transport raises is not.
pub fn stop_of(error: &OllamaError) -> Stop {
    let text = one_line(error);
    match error {
        OllamaError::NoData | OllamaError::BadLine(_) | OllamaError::Invalid(_) => {
            Stop::Refused(text)
        }
        _ => Stop::Crashed(text),
    }
}

/// How a run ends early. `Refused` is what `main` catches (`ValueError`, `OSError`): one line,
/// exit 3. `Crashed` is what nothing catches (a traceback in Python): exit 1.
#[derive(Debug, Clone)]
pub enum Stop {
    Refused(String),
    Crashed(String),
}

/// What a failed event write ends a run as: `OSError`, which `main` catches.
pub fn write_failed(e: &std::io::Error) -> Stop {
    let text = e.to_string();
    Stop::Refused(
        text.strip_prefix("ValueError: ")
            .unwrap_or(&text)
            .to_owned(),
    )
}

/// `float(os.environ.get(name) or default)`, which Python does when the module is imported.
pub fn env_float(env: &Env, name: &str, default: f64) -> Result<f64, String> {
    let Some(raw) = env.nonempty(name) else {
        return Ok(default);
    };
    strip(raw).parse::<f64>().map_err(|_| {
        format!(
            "ValueError: could not convert string to float: {}",
            crate::verdict_window::py_repr(raw)
        )
    })
}
