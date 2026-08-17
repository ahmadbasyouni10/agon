//! Configuration: flags > repo `.agon.toml` > global config > built-in defaults.
//!
//! More specific always wins. Every knob has a default so `agon race "task"`
//! works with zero setup. `agon init` writes the repo file by detecting the
//! project type.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_AGENTS: &str = "claude,ollama:qwen3.5:9b";
pub const DEFAULT_TEST_CMD: &str = "cargo test";
pub const DEFAULT_TIMEOUT_SECS: u64 = 300;
pub const DEFAULT_ROUNDS: u32 = 1;

/// A user-defined agent (`[providers.<name>]`). Any CLI coding agent
/// (gemini, aider, a script) becomes a named, rateable racer without a
/// code change, instead of an unnamed `custom:` one-off.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderDef {
    /// Shell command to run the agent. `{task}` or `{prompt}` is replaced
    /// with the task (shell-quoted); if neither appears, the task is appended.
    pub command: String,
    /// Whether results feed the per-repo leaderboard. Defaults to true:
    /// a named provider has a stable identity, like claude/codex.
    #[serde(default = "default_rateable")]
    pub rateable: bool,
}

fn default_rateable() -> bool {
    true
}

/// What a config file may contain. Every field is optional: a file that
/// sets only `test_cmd` is valid, and the rest falls through. `Option` +
/// merge is the whole layering mechanism.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct FileConfig {
    /// Comma-separated agent specs, same syntax as `--agents`.
    pub agents: Option<String>,
    pub test_cmd: Option<String>,
    pub lint_cmd: Option<String>,
    pub timeout_secs: Option<u64>,
    pub rounds: Option<u32>,
    /// What happens to a green winner's patch: "never" (save only),
    /// "green-only" (auto-apply when green). The CLI --apply flag overrides.
    pub apply: Option<String>,
    /// Tie rubric: "off", "claude", or "ollama:<model>".
    pub rubric: Option<String>,
    /// User-defined agents, keyed by name. A name here can override a
    /// built-in (e.g. point `claude` at a different model), since the
    /// registry is consulted first.
    #[serde(default)]
    pub providers: Option<BTreeMap<String, ProviderDef>>,
}

impl FileConfig {
    /// Load a config layer. A missing file is `Ok(None)` (that layer is
    /// absent). A present but unparseable file is `Err`: a typo should fail
    /// loudly, not silently run with surprise defaults.
    fn load(path: &Path) -> Result<Option<Self>> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("could not read {}", path.display())),
        };
        toml::from_str(&text)
            .map(Some)
            .with_context(|| format!("invalid TOML in {}", path.display()))
    }

    /// Overlay `other` on top of `self`: any field `other` sets, wins.
    fn or(self, other: Self) -> Self {
        // Providers merge per-key (a repo file adds to / overrides the global
        // registry), unlike scalars which replace wholesale.
        let providers = match (self.providers, other.providers) {
            (Some(mut base), Some(over)) => {
                base.extend(over);
                Some(base)
            }
            (base, over) => over.or(base),
        };
        Self {
            agents: other.agents.or(self.agents),
            test_cmd: other.test_cmd.or(self.test_cmd),
            lint_cmd: other.lint_cmd.or(self.lint_cmd),
            timeout_secs: other.timeout_secs.or(self.timeout_secs),
            rounds: other.rounds.or(self.rounds),
            apply: other.apply.or(self.apply),
            rubric: other.rubric.or(self.rubric),
            providers,
        }
    }
}

/// The fully-resolved settings a race actually runs with.
#[derive(Debug)]
pub struct Resolved {
    pub agents: String,
    pub test_cmd: String,
    pub lint_cmd: Option<String>,
    pub timeout_secs: u64,
    pub rounds: u32,
    pub auto_apply_green: bool,
    pub rubric: agon_core::rubric::Rubric,
    /// User-defined agents, merged across config layers. Consulted when
    /// resolving an agent name before the built-ins.
    pub providers: BTreeMap<String, ProviderDef>,
}

/// Merge all layers. `flag_*` params are the CLI flags (`None` = not passed).
/// Errors only if a config file exists but is malformed; a missing file is
/// fine (that layer is absent).
pub fn resolve(
    repo: &Path,
    flag_agents: Option<String>,
    flag_test_cmd: Option<String>,
    flag_lint_cmd: Option<String>,
    flag_timeout: Option<u64>,
    flag_rounds: Option<u32>,
    flag_rubric: Option<String>,
) -> Result<Resolved> {
    let global = match global_config_path() {
        Some(p) => FileConfig::load(&p)?.unwrap_or_default(),
        None => FileConfig::default(),
    };
    let repo_cfg = FileConfig::load(&repo.join(".agon.toml"))?.unwrap_or_default();
    let flags = FileConfig {
        agents: flag_agents,
        test_cmd: flag_test_cmd,
        lint_cmd: flag_lint_cmd,
        timeout_secs: flag_timeout,
        rounds: flag_rounds,
        apply: None,
        rubric: flag_rubric,
        providers: None,
    };
    let merged = global.or(repo_cfg).or(flags);

    // Validate the apply vocabulary instead of silently defaulting a typo to
    // "never" (e.g. apply = "always" would have quietly disabled auto-apply).
    let auto_apply_green = match merged.apply.as_deref() {
        Some("green-only") => true,
        None | Some("never") => false,
        Some(other) => {
            eprintln!(
                "warning: unrecognized apply = {other:?} (expected \"never\" or \"green-only\"); auto-apply off"
            );
            false
        }
    };

    Ok(Resolved {
        agents: merged.agents.unwrap_or_else(|| DEFAULT_AGENTS.into()),
        test_cmd: merged.test_cmd.unwrap_or_else(|| DEFAULT_TEST_CMD.into()),
        lint_cmd: merged.lint_cmd,
        timeout_secs: merged.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS),
        rounds: merged.rounds.unwrap_or(DEFAULT_ROUNDS),
        auto_apply_green,
        rubric: match merged.rubric.as_deref() {
            None => agon_core::rubric::Rubric::Off,
            Some(s) => agon_core::rubric::Rubric::parse(s)?,
        },
        providers: merged.providers.unwrap_or_default(),
    })
}

/// Load only the merged provider registry (for `doctor` and similar).
/// Repo file is cwd-relative.
pub fn providers(repo: &Path) -> BTreeMap<String, ProviderDef> {
    let global = global_config_path()
        .and_then(|p| FileConfig::load(&p).ok().flatten())
        .unwrap_or_default();
    let repo_cfg = FileConfig::load(&repo.join(".agon.toml"))
        .ok()
        .flatten()
        .unwrap_or_default();
    global.or(repo_cfg).providers.unwrap_or_default()
}

fn global_config_path() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    Some(PathBuf::from(home).join(".config/agon/agon.toml"))
}

/// Sniff the project type and propose test/lint commands for `agon init`.
///
/// Marker files, most specific first. Returns (test_cmd, lint_cmd, what).
pub fn detect(repo: &Path) -> (String, Option<String>, &'static str) {
    if repo.join("Cargo.toml").exists() {
        (
            "cargo test".into(),
            Some("cargo clippy --all-targets".into()),
            "Rust (Cargo)",
        )
    } else if repo.join("package.json").exists() {
        // npm test is the convention; lint scripts vary too much to guess.
        ("npm test --silent".into(), None, "Node (package.json)")
    } else if repo.join("pyproject.toml").exists()
        || repo.join("pytest.ini").exists()
        || repo.join("setup.py").exists()
    {
        ("pytest -q".into(), None, "Python (pytest)")
    } else if repo.join("go.mod").exists() {
        ("go test ./...".into(), Some("go vet ./...".into()), "Go")
    } else {
        // Honest fallback: a check script the user writes. Better than
        // guessing wrong and judging every race against a broken command.
        ("sh check.sh".into(), None, "unknown - edit .agon.toml")
    }
}

/// `agon init`: write a starter `.agon.toml` into the repo.
pub fn init_repo(repo: &Path, force: bool) -> Result<PathBuf> {
    let path = repo.join(".agon.toml");
    if path.exists() && !force {
        anyhow::bail!(
            "{} already exists (use --force to overwrite)",
            path.display()
        );
    }
    let (test_cmd, lint_cmd, what) = detect(repo);
    let mut body = format!(
        "# agon config for this repo (flags override; see `agon race --help`)\n\
         # detected project type: {what}\n\
         test_cmd = {test_cmd:?}\n"
    );
    if let Some(lint) = &lint_cmd {
        body.push_str(&format!("lint_cmd = {lint:?}\n"));
    }
    body.push_str(&format!(
        "\n# agents = {DEFAULT_AGENTS:?}\n# rounds = 3\n# apply = \"green-only\"\n\
         # rubric = \"off\"  # or claude / ollama:qwen3.5:9b\n\
         \n# Bring ANY CLI coding agent. It becomes a first-class, rated racer.\n\
         # {{task}} is replaced with the task (shell-quoted); omit it to append.\n\
         # [providers.gemini]\n\
         # command = \"gemini --yolo {{task}}\"\n\
         # [providers.aider]\n\
         # command = \"aider --yes-always --message {{task}}\"\n"
    ));
    std::fs::write(&path, body).with_context(|| format!("could not write {}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_beat_repo_file_beats_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join(".agon.toml"),
            "test_cmd = \"sh check.sh\"\nrounds = 5\n",
        )
        .unwrap();

        // Flag set → flag wins; flag unset → repo file wins; nothing → default.
        let r = resolve(
            tmp.path(),
            None,
            Some("pytest -q".into()),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!(r.test_cmd, "pytest -q"); // flag beat the file
        assert_eq!(r.rounds, 5); // file beat the default
        assert_eq!(r.agents, DEFAULT_AGENTS); // default
        assert_eq!(r.timeout_secs, DEFAULT_TIMEOUT_SECS);
    }

    #[test]
    fn provider_registry_parses_and_merges_across_layers() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join(".agon.toml"),
            "agents = \"claude,gemini\"\n\
             [providers.gemini]\n\
             command = \"gemini --yolo {task}\"\n\
             [providers.aider]\n\
             command = \"aider --message {task}\"\n\
             rateable = false\n",
        )
        .unwrap();
        let r = resolve(tmp.path(), None, None, None, None, None, None).unwrap();
        assert_eq!(r.providers.len(), 2);
        assert_eq!(r.providers["gemini"].command, "gemini --yolo {task}");
        assert!(r.providers["gemini"].rateable, "defaults to rateable");
        assert!(
            !r.providers["aider"].rateable,
            "explicit rateable=false honored"
        );
    }

    #[test]
    fn malformed_config_errors_instead_of_silently_defaulting() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(".agon.toml"), "test_cmd = \"unterminated").unwrap();
        assert!(resolve(tmp.path(), None, None, None, None, None, None).is_err());
    }

    #[test]
    fn detect_recognizes_cargo_and_falls_back_honestly() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(detect(tmp.path()).2.starts_with("unknown"));
        std::fs::write(tmp.path().join("Cargo.toml"), "[package]").unwrap();
        let (test, lint, what) = detect(tmp.path());
        assert_eq!(test, "cargo test");
        assert!(lint.unwrap().contains("clippy"));
        assert!(what.contains("Rust"));
    }

    #[test]
    fn init_writes_and_refuses_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[package]").unwrap();
        let path = init_repo(tmp.path(), false).unwrap();
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("cargo test"));
        assert!(init_repo(tmp.path(), false).is_err());
        assert!(init_repo(tmp.path(), true).is_ok());
    }
}
