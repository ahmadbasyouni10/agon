//! Per-repo Elo ratings: which agent actually wins on this codebase.
//!
//! Pairwise down the podium: winner beat everyone below, second beat everyone
//! below that, and so on. A later OpenSkill swap would go in `update_from_ranking`.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const STARTING_RATING: f64 = 1000.0;
/// Elo K-factor: how hard one result moves a rating. 32 is the usual chess value.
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

/// Per-repo ratings so one codebase never bleeds into another.
///
/// Load-modify-atomic-save, no lockfile. A lost Elo nudge self-corrects; ratings are a cache, not user data.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub repos: BTreeMap<String, BTreeMap<String, AgentRating>>,
}

impl Store {
    /// Load the store. Corrupt or old-format files reset to empty rather than
    /// error: ratings are a cache, and a hard error here would brick `agon race`.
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
                    "(ratings file was an old/corrupt format - starting a fresh leaderboard)"
                );
                Ok(Self::default())
            }
        }
    }

    /// Write atomically via temp file + rename so a reader never sees a half-written file.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let text = serde_json::to_string_pretty(self).context("could not serialize ratings")?;
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        std::fs::write(&tmp, text).with_context(|| format!("could not write {}", tmp.display()))?;
        std::fs::rename(&tmp, path).with_context(|| format!("could not replace {}", path.display()))
    }

    /// Record one race on `repo`. `ranked` is agent names, winner first.
    ///
    /// Every pair (i beats j for i < j) is an Elo match. Pass deduped names or
    /// an agent plays itself and corrupts its rating.
    pub fn update_from_ranking(&mut self, repo: &str, ranked: &[&str]) {
        // Snapshot ratings first so earlier pairs in this race don't skew later ones.
        let before: Vec<f64> = ranked
            .iter()
            .map(|name| self.entry(repo, name).rating)
            .collect();
        let mut delta = vec![0.0; ranked.len()];

        for i in 0..ranked.len() {
            for j in (i + 1)..ranked.len() {
                let expected_i = 1.0 / (1.0 + 10f64.powf((before[j] - before[i]) / 400.0));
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
        // A race on repo A must not touch repo B's ratings.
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
        // Old flat format {"agents": {...}} must not hard-error.
        std::fs::write(
            &path,
            r#"{"agents":{"claude":{"rating":1200,"races":5,"wins":4}}}"#,
        )
        .unwrap();
        let loaded = Store::load(&path).unwrap();
        assert!(loaded.repos.is_empty(), "old format resets to fresh");
    }
}
