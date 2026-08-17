//! Emergency cleanup for Ctrl-C and other signals that skip Drop.
//!
//! Agents run in their own process groups, so a terminal Ctrl-C never reaches
//! them and they keep burning credits. Live groups and worktrees register here;
//! the handler calls [`reap_all`]. Safe to lock: this runs from
//! `tokio::signal::ctrl_c()`, not a raw signal handler.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

// Vec::new() is const, so no lazy_static needed.
static LIVE_GROUPS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static LIVE_WORKTREES: Mutex<Vec<(PathBuf, PathBuf, String)>> = Mutex::new(Vec::new());

/// Recover from a poisoned mutex instead of panicking again. Cleanup has to be robust.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Record a live child process group (the leader's pid). Call right after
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
/// Best effort and idempotent, safe to call once from a Ctrl-C handler.
pub fn reap_all() {
    for pgid in lock(&LIVE_GROUPS).drain(..) {
        crate::agent::kill_process_group(pgid);
    }
    for (repo, path, branch) in lock(&LIVE_WORKTREES).drain(..) {
        crate::worktree::cleanup(&repo, &path, &branch);
    }
}

/// How many process groups are currently registered. For tests.
pub fn live_group_count() -> usize {
    lock(&LIVE_GROUPS).len()
}
