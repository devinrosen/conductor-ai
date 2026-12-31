//! Dispatch that waits for its hooks, for the events that fire from short-lived CLI processes
//! (`worktree.created`, `worktree.removed`, `server_key.created`).
//!
//! [`HookRunner::fire`](runkon_notify::HookRunner::fire) runs hooks on detached threads, which a
//! CLI exit would kill. [`dispatch_and_wait`] runs them on threads the caller waits for, bounded
//! by the hooks' own timeouts. A failing hook is logged and never propagated.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use runkon_notify::Event;

use super::sources::{runner_from, EffectiveHook};
use super::{NotifyHooks, NotifyHooksExt as _};

const DEFAULT_HOOK_TIMEOUT_MS: u64 = 10_000;
const WAIT_GRACE: Duration = Duration::from_secs(2);

/// Run every hook matching `event` (the user's, and those of `repo_slug` when it is trusted; `None`
/// gets the user's only) on its own thread and wait for them, up to the longest
/// `timeout_ms` plus a grace period. Failures and stragglers are logged with `context`, which
/// says what the event is about (for example `repo/worktree (id)`).
pub(crate) fn dispatch_and_wait(
    conn: &rusqlite::Connection,
    hooks: NotifyHooks<'_>,
    event: &Event,
    repo_slug: Option<&str>,
    context: &str,
) {
    let hooks: Vec<EffectiveHook> = hooks.effective(conn, repo_slug.unwrap_or(""), &event.kind);
    let (tx, rx) = mpsc::channel::<(usize, Result<(), String>)>();
    let mut max_timeout = DEFAULT_HOOK_TIMEOUT_MS;
    for (i, hook) in hooks.iter().enumerate() {
        max_timeout = max_timeout.max(hook.hook.timeout_ms.unwrap_or(DEFAULT_HOOK_TIMEOUT_MS));
        // One runner per hook: `run_test` stops after the first matching hook.
        let runner = runner_from(std::slice::from_ref(hook));
        let event = event.clone();
        let tx = tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send((i, runner.run_test(&event)));
        });
    }
    drop(tx);

    let deadline = Instant::now() + Duration::from_millis(max_timeout) + WAIT_GRACE;
    let mut pending = hooks.len();
    while pending > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok((i, result)) => {
                pending -= 1;
                if let Err(msg) = result {
                    tracing::warn!(
                        event = %event.kind,
                        repo = ?repo_slug,
                        context,
                        hook_index = i,
                        on = %hooks[i].on,
                        source = %hooks[i].source,
                        error = %msg,
                        "notify hook failed"
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                tracing::warn!(
                    event = %event.kind,
                    repo = ?repo_slug,
                    context,
                    still_running = pending,
                    "notify hooks still running at the deadline; not waiting"
                );
                return;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}
