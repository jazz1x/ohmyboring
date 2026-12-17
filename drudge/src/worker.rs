//! The ingest worker (`agents/hermes/ingest-worker.py`): every tick it offers finished sessions to
//! the queue and distills the queued ones into notes. It runs in two places — inside the hermes
//! container, where the host's home is mounted under `/host`, and on the host.

pub mod drain;
pub mod knobs;
pub mod lock;
pub mod log;
pub mod mirror;
pub mod offer;
pub mod queue_files;

use crate::hook::{Env, Outcome, markers};

/// One tick of the worker, `main()` of the Python script. The exit code is 0 unless the worker
/// could not start (a config it refuses) or the tick itself crashed. A tick that finds another one
/// running does nothing, says so, and exits 0: it is not a failure to have been early.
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
    // Held until the function returns; the kernel lets go of it when the process ends.
    let _held = match lock::acquire(env) {
        Ok(Ok(held)) => held,
        Ok(Err(reason)) => {
            out.warn(&format!("[ingest-worker] {reason}; nothing done this tick"));
            log::queue(
                env,
                "deferred",
                &format!("tick lock: {reason}"),
                vec![],
                out,
            )
            .await;
            return 0;
        }
        Err(crash) => {
            out.warn(&format!("[ingest-worker] crashed: {crash}"));
            return 1;
        }
    };
    locked_tick(env, &knobs, drain_only, out).await
}

async fn locked_tick(env: &Env, knobs: &knobs::Knobs, drain_only: bool, out: &mut Outcome) -> i32 {
    let scan = if drain_only {
        None
    } else {
        match offer::run(env, knobs, out).await {
            Ok(scan) => Some(scan),
            Err(crash) => {
                out.warn(&format!("[ingest-worker] crashed: {crash}"));
                return 1;
            }
        }
    };
    if let Err(crash) = drain::run(env, knobs, out).await {
        out.warn(&format!("[ingest-worker] crashed: {crash}"));
        return 1;
    }
    if let Some(scan) = scan {
        offer::log_idle(env, scan, out).await;
    }
    0
}
