//! Emergency cleanup registries for abrupt exits (Ctrl-C, signals).
//!
//! Normally RAII handles everything: `WorktreeGuard::drop` removes worktrees,
//! and a timed-out agent's process group is killed on the timeout path. But on
//! a SIGINT (Ctrl-C) the process can exit WITHOUT running any `Drop`, and
//! because agents are spawned into their OWN process groups, the terminal's
//! Ctrl-C never reaches them — they keep running and, for `claude`/`codex`,
//! keep spending the user's subscription. That's the exact footgun this file
//! closes.
//!
//! So every in-flight child process group and worktree registers itself here
//! while alive and unregisters when cleaned up normally. A Ctrl-C handler calls
//! [`reap_all`] to kill and remove whatever is still registered.
//!
//! Concurrency note: these run from `tokio::signal::ctrl_c()` — a normal async
//! task, NOT a raw signal handler — so taking a `Mutex` here is safe (we are
//! not inside an async-signal-unsafe context).

use std::path::{Path, PathBuf};
use std::sync::Mutex;

// `Vec::new()` is a const fn, so these initialize without lazy machinery.
static LIVE_GROUPS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static LIVE_WORKTREES: Mutex<Vec<(PathBuf, PathBuf, String)>> = Mutex::new(Vec::new());

/// Lock helper that recovers from a poisoned mutex (a thread panicked while
/// holding it) instead of panicking again — cleanup must be robust.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Record a live child process group (== the leader's pid). Call right after
/// spawning a `process_group(0)` child.
pub fn register_group(pgid: u32) {
    lock(&LIVE_GROUPS).push(pgid);
}

/// Forget a process group once it has been reaped normally.
pub fn unregister_group(pgid: u32) {
    lock(&LIVE_GROUPS).retain(|&g| g != pgid);
}

/// Record a live worktree so a signal can remove it if `Drop` never runs.
pub fn register_worktree(repo: &Path, path: &Path, branch: &str) {
    lock(&LIVE_WORKTREES).push((repo.to_path_buf(), path.to_path_buf(), branch.to_string()));
}

/// Forget a worktree once its guard has cleaned it up normally.
pub fn unregister_worktree(path: &Path) {
    lock(&LIVE_WORKTREES).retain(|(_, p, _)| p != path);
}

/// Kill every live child process group and remove every live worktree.
/// Best-effort and idempotent; safe to call once from a Ctrl-C handler.
pub fn reap_all() {
    for pgid in lock(&LIVE_GROUPS).drain(..) {
        crate::agent::kill_process_group(pgid);
    }
    for (repo, path, branch) in lock(&LIVE_WORKTREES).drain(..) {
        crate::worktree::cleanup(&repo, &path, &branch);
    }
}

/// How many process groups are currently registered (for tests/diagnostics).
pub fn live_group_count() -> usize {
    lock(&LIVE_GROUPS).len()
}
