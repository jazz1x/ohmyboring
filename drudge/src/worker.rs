//! The ingest worker (`agents/hermes/ingest-worker.py`): every tick it offers finished sessions to
//! the queue and distills the queued ones into notes. It runs in two places — inside the hermes
//! container, where the host's home is mounted under `/host`, and on the host.

pub mod knobs;
pub mod log;
pub mod mirror;
pub mod offer;
pub mod queue_files;

use crate::hook::{Env, Outcome, markers};

/// One tick of the worker, `main()` of the Python script. The exit code is 0 unless the worker
/// could not start (a config it refuses) or the tick itself crashed.
pub async fn tick(env: &Env, drain_only: bool, out: &mut Outcome) -> i32 {
    let env = mirror::view_of(env);
    let env = &env;
    let knobs = match knobs::Knobs::load(env, &mut out.stderr) {
        Ok(k) => k,
        Err(why) => {
            out.warn(&why.line());
            return 1;
        }
    };
    if let Err(e) = std::fs::create_dir_all(markers::mark_dir(env)) {
        out.warn(&format!("[ingest-worker] crashed: {e}"));
        return 1;
    }
    if drain_only {
        return 0;
    }
    match offer::run(env, &knobs, out).await {
        Ok(scan) => {
            offer::log_idle(env, scan, out).await;
            0
        }
        Err(crash) => {
            out.warn(&format!("[ingest-worker] crashed: {crash}"));
            1
        }
    }
}
