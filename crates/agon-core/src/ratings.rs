//! Persistent skill ratings — "which agent actually wins on YOUR codebase?"
//!
//! The model is classic Elo, applied pairwise down the podium: the winner
//! "beat" everyone ranked below it, second place beat everyone below it, and so
//! on. Simple, battle-tested, and easy to reason about. A future upgrade to
//! OpenSkill (Weng-Lin, tracks mu/sigma with better uncertainty handling) would
//! slot in at `update_from_ranking` with the same signature.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const STARTING_RATING: f64 = 1000.0;
/// Elo K-factor: how hard one result moves a rating. 32 is the classic
/// "responsive but not twitchy" chess value.
const K: f64 = 32.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRating {
    pub rating: f64,
    pub races: u32,
    pub wins: u32,
}

impl Default for AgentRating {
    fn default() -> Self {
        Self {
            rating: STARTING_RATING,
            races: 0,
            wins: 0,
        }
    }
}

/// All ratings, scoped PER REPO. The whole pitch is "which model wins on YOUR
/// codebase", so ratings from one repo must never bleed into another's — a
/// model that's great at your Rust service tells you nothing about your Python
/// scripts. The outer key is a repo identity (its canonical path); the inner
/// map is that repo's agent → rating. BTreeMaps keep the JSON file and the
/// leaderboard in a stable, diff-friendly order.
///
/// Concurrency: the update is load → modify → atomic-save (temp + rename), NOT
/// locked. The atomic save means a reader never sees a half-written file, but
/// two agon processes racing the SAME repo at once can still last-writer-wins
/// away one race's rating delta. That's an accepted trade: ratings are a
/// derived cache (a lost Elo nudge self-corrects over the next race), not user
/// data worth a lockfile's stale-lock failure modes.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub repos: BTreeMap<String, BTreeMap<String, AgentRating>>,
}

impl Store {
    /// Load the store. A corrupt or OLD-FORMAT file resets to empty rather than
    /// erroring — ratings are a derived cache, not user data, and a hard error
    /// here would brick `agon race` over a throwaway file. (The pre-per-repo
    /// flat format lands here and is discarded, which is the intended upgrade.)
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("could not read {}", path.display()))?;
        match serde_json::from_str(&text) {
            Ok(store) => Ok(store),
            Err(_) => {
                eprintln!(
                    "(ratings file was an old/corrupt format — starting a fresh leaderboard)"
                );
                Ok(Self::default())
            }
        }
    }

    /// Write atomically: serialize to a temp file in the same directory, then
    /// `rename` it over the target. Rename is atomic on the same filesystem, so
    /// a concurrent reader (or a crash mid-write) never sees a half-written or
    /// truncated ratings file — it sees either the old file or the new one.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let text = serde_json::to_string_pretty(self).context("could not serialize ratings")?;
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        std::fs::write(&tmp, text).with_context(|| format!("could not write {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("could not replace {}", path.display()))
    }

    /// Record one race on `repo`: `ranked` is agent names, WINNER FIRST.
    ///
    /// Every ordered pair (i beats j for i < j) is an Elo match. Expected
    /// score uses the logistic curve: an agent 400 points stronger is a 10:1
    /// favorite; upsets therefore move ratings much harder than expected wins
    /// — which is exactly why a local model beating claude on your repo would
    /// show up fast. Callers must pass DEDUPED names (one entry per agent), or
    /// an agent would play itself and corrupt its own rating.
    pub fn update_from_ranking(&mut self, repo: &str, ranked: &[&str]) {
        // Read all current ratings first, then apply updates from that frozen
        // snapshot — updating in place mid-loop would let earlier pairs skew
        // later ones within the same race.
        let before: Vec<f64> = ranked
            .iter()
            .map(|name| self.entry(repo, name).rating)
            .collect();
        let mut delta = vec![0.0; ranked.len()];

        for i in 0..ranked.len() {
            for j in (i + 1)..ranked.len() {
                let expected_i = 1.0 / (1.0 + 10f64.powf((before[j] - before[i]) / 400.0));
                // i actually won this pair: score 1 for i, 0 for j.
                delta[i] += K * (1.0 - expected_i);
                delta[j] += K * (0.0 - (1.0 - expected_i));
            }
        }

        for (ix, name) in ranked.iter().enumerate() {
            let entry = self.entry(repo, name);
            entry.rating += delta[ix];
            entry.races += 1;
            if ix == 0 && ranked.len() > 1 {
                entry.wins += 1;
            }
        }
    }

    fn entry(&mut self, repo: &str, name: &str) -> &mut AgentRating {
        self.repos
            .entry(repo.to_string())
            .or_default()
            .entry(name.to_string())
            .or_default()
    }

    /// One repo's ratings, sorted best-first, for `agon leaderboard`.
    pub fn leaderboard(&self, repo: &str) -> Vec<(&str, &AgentRating)> {
        let Some(agents) = self.repos.get(repo) else {
            return Vec::new();
        };
        let mut rows: Vec<_> = agents.iter().map(|(n, r)| (n.as_str(), r)).collect();
        rows.sort_by(|a, b| {
            b.1.rating
                .partial_cmp(&a.1.rating)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        rows
    }

    /// Repo keys that have any ratings (for a global/all view).
    pub fn repo_keys(&self) -> Vec<&str> {
        self.repos.keys().map(|s| s.as_str()).collect()
    }

    /// Forget one repo's ratings (`agon leaderboard --reset` in that repo).
    pub fn reset(&mut self, repo: &str) {
        self.repos.remove(repo);
    }

    /// Forget everything.
    pub fn reset_all(&mut self) {
        self.repos.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: &str = "/repo/a";

    #[test]
    fn winner_gains_loser_drops_upsets_move_harder() {
        let mut store = Store::default();
        store.update_from_ranking(R, &["a", "b"]);
        let (a1, b1) = (store.repos[R]["a"].rating, store.repos[R]["b"].rating);
        assert!(a1 > STARTING_RATING && b1 < STARTING_RATING);
        // Equal ratings → expected 0.5 → each moves exactly K/2.
        assert!((a1 - STARTING_RATING - K / 2.0).abs() < 1e-9);

        // Now the upset: b (weaker on paper) beats a. b must gain MORE than
        // the K/2 a favorite would have gained.
        store.update_from_ranking(R, &["b", "a"]);
        let b_gain = store.repos[R]["b"].rating - b1;
        assert!(b_gain > K / 2.0, "upsets move ratings harder");
    }

    #[test]
    fn three_way_podium_updates_every_pair() {
        let mut store = Store::default();
        store.update_from_ranking(R, &["gold", "silver", "bronze"]);
        let g = store.repos[R]["gold"].rating;
        let s = store.repos[R]["silver"].rating;
        let b = store.repos[R]["bronze"].rating;
        assert!(g > s && s > b);
        // silver beat one and lost to one from equal footing → net zero.
        assert!((s - STARTING_RATING).abs() < 1e-9);
        assert_eq!(store.repos[R]["gold"].wins, 1);
        assert_eq!(store.repos[R]["silver"].wins, 0);
    }

    #[test]
    fn ratings_are_isolated_per_repo() {
        // The whole point: a race on repo A must not touch repo B's ratings.
        let mut store = Store::default();
        store.update_from_ranking("/repo/a", &["claude", "qwen"]);
        assert!(store.repos.contains_key("/repo/a"));
        assert!(!store.repos.contains_key("/repo/b"));
        assert!(store.leaderboard("/repo/b").is_empty());
        assert_eq!(store.leaderboard("/repo/a").len(), 2);

        store.reset("/repo/a");
        assert!(store.leaderboard("/repo/a").is_empty());
    }

    #[test]
    fn store_round_trips_through_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ratings.json");
        let mut store = Store::default();
        store.update_from_ranking(R, &["x", "y"]);
        store.save(&path).unwrap();
        let loaded = Store::load(&path).unwrap();
        assert_eq!(loaded.repos[R]["x"].races, 1);
        assert!((loaded.repos[R]["x"].rating - store.repos[R]["x"].rating).abs() < 1e-9);
    }

    #[test]
    fn corrupt_or_old_format_resets_instead_of_erroring() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ratings.json");
        // The OLD flat format {"agents": {...}} — must not hard-error.
        std::fs::write(
            &path,
            r#"{"agents":{"claude":{"rating":1200,"races":5,"wins":4}}}"#,
        )
        .unwrap();
        let loaded = Store::load(&path).unwrap();
        assert!(loaded.repos.is_empty(), "old format resets to fresh");
    }
}
