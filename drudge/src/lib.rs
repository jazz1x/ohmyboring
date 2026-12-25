#![recursion_limit = "256"]

//! ohmyboring personal RAG — library surface.
//!
//! The binary (`src/main.rs`) uses this library. Integration tests under
//! `tests/` also link against it so they can exercise the Storage Layer and
//! other kernel contracts directly against a live Postgres backend.
pub mod advice_write;
pub mod anchor;
pub mod anchor_backfill;
pub mod anchor_hash;
pub mod approved;
pub mod ask;
pub mod audit;
pub mod briefing;
pub mod card;
pub mod card_run;
pub mod claim_priors;
pub mod claim_source;
pub mod code_index;
pub mod concept_name;
pub mod concept_similar;
pub mod concept_variants;
pub mod config;
pub mod curate;
pub mod distill;
pub mod doctor_probe;
pub mod entity;
pub mod entity_apply;
pub mod events_cli;
pub mod frontmatter;
pub mod gap;
pub mod graph;
pub mod hook;
pub mod hook_registrations;
pub mod ingest;
pub mod ingest_probe;
pub mod label_judge;
pub mod ledger_probe;
pub mod llm;
mod lock_file;
pub mod midpoint_probe;
pub mod named_recall;
pub mod pg_detail;
pub mod pii;
pub mod projects;
pub mod redact;
pub mod repair_judge;
pub mod report;
pub mod retention;
pub mod retrieve;
pub mod rules;
pub mod serve;
pub mod slack;
pub mod slice_history;
pub mod split_card;
pub mod split_reread;
pub mod split_subjects;
pub mod steward;
pub mod store;
pub mod uptake_probe;
pub mod vault;
pub mod vector;
pub mod verdict_window;
pub mod weekly;
pub mod wiki_recall;
pub mod worker;
pub mod workflow;
