//! Session distillation, ported from `src/ohmyboring/distill/` and `adapters/llm.py` as plain
//! functions: the Python graph had branches only (no checkpoint, no reducer).
//!
//! The queue folder, markers and cron are the next slice; nothing here writes a marker or deletes
//! a queue file. `tests/distill_parity.rs` runs the real Python flow against this one.

pub mod budget;
pub mod chunks;
pub mod door;
pub mod model;
pub mod note;
pub mod one;
pub mod polish;
pub mod prompts;
pub mod readability;
pub mod resolution;
pub mod resolution_event;
pub mod run;
pub mod settings;
pub mod text;
pub mod verify;
