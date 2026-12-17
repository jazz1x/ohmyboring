//! The ingest worker (`agents/hermes/ingest-worker.py`): every tick it offers finished sessions to
//! the queue and distills the queued ones into notes. It runs in two places — inside the hermes
//! container, where the host's home is mounted under `/host`, and on the host.

pub mod mirror;
pub mod queue_files;
