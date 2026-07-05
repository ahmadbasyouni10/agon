//! Applying a local model's answer to the worktree.
//!
//! A chat model can only return *text*, so we need a contract for how that text
//! becomes file edits. We use the simplest possible one — whole-file blocks:
//!
//! ```text
//! <file path="src/lib.rs">
//! ...the complete new contents of that file...
//! </file>
//! ```
//!
//! Whole-file replacement (instead of unified diffs) is deliberate: small local
//! models frequently emit diffs with wrong line numbers/context that `git apply`
//! rejects, but they can usually reproduce a full small file correctly. The
//! trade-off (documented in DECISIONS.md): this protocol suits small tasks and
//! small files, which is exactly Agon's starting scope.
//!
//! SECURITY: agent output is untrusted (CLAUDE.md rule). A malicious or confused
//! model could say `path="../../.ssh/authorized_keys"` — so every path is
//! validated to stay inside the worktree before we write anything.

use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};

/// One file the model wants to write: a worktree-relative path + full contents.
#[derive(Debug, PartialEq)]
pub struct FileBlock {
    pub path: PathBuf,
    pub contents: String,
}

/// Extract every `<file path="...">...</file>` block from a model reply.
///
/// Anything outside the blocks (the model's prose, its "Sure! Here's the fix:")
/// is ignored on purpose — models love to narrate, and fighting that with
/// prompting alone is a losing game. Parsing line-by-line keeps this dependency
/// -free and easy to reason about (no regex crate needed).
pub fn parse_file_blocks(reply: &str) -> Result<Vec<FileBlock>> {
    let mut blocks = Vec::new();
    // `Option<(path, lines)>` is a tiny state machine: `None` = outside a block,
    // `Some` = inside one, accumulating lines until the closing tag.
    let mut open: Option<(PathBuf, Vec<&str>)> = None;

    for line in reply.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("<file path=\"") {
            if open.is_some() {
                bail!("model opened a <file> block inside another <file> block");
            }
            let Some(path) = rest.strip_suffix("\">") else {
                bail!("malformed <file> tag: {trimmed}");
            };
            open = Some((validate_relative(Path::new(path))?, Vec::new()));
        } else if trimmed == "</file>" {
            let Some((path, lines)) = open.take() else {
                bail!("</file> without a matching <file> tag");
            };
            // Files end with a trailing newline by convention (rustfmt, POSIX).
            let mut contents = lines.join("\n");
            contents.push('\n');
            blocks.push(FileBlock { path, contents });
        } else if let Some((_, lines)) = open.as_mut() {
            lines.push(line);
        }
    }

    if open.is_some() {
        bail!("model never closed its last <file> block");
    }
    if blocks.is_empty() {
        bail!("model reply contained no <file> blocks");
    }
    Ok(blocks)
}

/// Write the blocks into `workdir`, creating parent directories as needed.
///
/// `validate_relative` already rejects `..`/absolute paths as STRINGS, but a
/// pre-existing symlink inside the worktree (`link -> /etc`, then a block for
/// `link/passwd`) would resolve outside the worktree at write time. So we also
/// enforce containment against the REAL filesystem: canonicalize the parent
/// after creating it and confirm it's still under the worktree, and never
/// clobber a path whose final component is itself a symlink.
pub fn apply_file_blocks(workdir: &Path, blocks: &[FileBlock]) -> Result<()> {
    let root = workdir
        .canonicalize()
        .with_context(|| format!("worktree {} does not exist", workdir.display()))?;
    for block in blocks {
        let target = root.join(&block.path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
            let real_parent = parent
                .canonicalize()
                .with_context(|| format!("could not resolve {}", parent.display()))?;
            if !real_parent.starts_with(&root) {
                bail!(
                    "refusing write that resolves outside the worktree via a symlink: {}",
                    block.path.display()
                );
            }
        }
        // Refuse to write THROUGH a symlink at the final component too (it
        // could point anywhere even if its parent dir is contained).
        if let Ok(meta) = std::fs::symlink_metadata(&target) {
            if meta.file_type().is_symlink() {
                bail!("refusing to overwrite a symlink: {}", block.path.display());
            }
        }
        std::fs::write(&target, &block.contents)
            .with_context(|| format!("could not write {}", target.display()))?;
    }
    Ok(())
}

/// Reject any path that could escape the worktree.
///
/// `Component` is how Rust decomposes a path (`ParentDir` is `..`, `RootDir` is
/// a leading `/`). Checking components — not the raw string — means tricks like
/// `foo/../../etc/passwd` are caught even though the string doesn't *start*
/// with anything suspicious.
fn validate_relative(path: &Path) -> Result<PathBuf> {
    if path.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        bail!(
            "refusing path that could escape the worktree: {}",
            path.display()
        );
    }
    Ok(path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_blocks_and_ignores_prose() {
        let reply = r#"Sure! Here is my fix:

<file path="src/greeting.txt">
hello agon
</file>

I also updated the docs:
<file path="docs/note.md">
# note
done
</file>

Hope that helps!"#;

        let blocks = parse_file_blocks(reply).unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].path, PathBuf::from("src/greeting.txt"));
        assert_eq!(blocks[0].contents, "hello agon\n");
        assert_eq!(blocks[1].contents, "# note\ndone\n");
    }

    #[test]
    fn rejects_escaping_paths() {
        for evil in ["../evil.txt", "/etc/passwd", "ok/../../evil.txt"] {
            let reply = format!("<file path=\"{evil}\">\nx\n</file>");
            assert!(
                parse_file_blocks(&reply).is_err(),
                "{evil} should have been rejected"
            );
        }
    }

    #[test]
    fn rejects_unclosed_and_empty_replies() {
        assert!(parse_file_blocks("<file path=\"a.txt\">\nx").is_err());
        assert!(parse_file_blocks("no blocks here at all").is_err());
    }

    #[test]
    fn applies_blocks_to_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let blocks = vec![FileBlock {
            path: PathBuf::from("deep/dir/file.txt"),
            contents: "written\n".into(),
        }];
        apply_file_blocks(tmp.path(), &blocks).unwrap();
        let read = std::fs::read_to_string(tmp.path().join("deep/dir/file.txt")).unwrap();
        assert_eq!(read, "written\n");
    }

    #[test]
    #[cfg(unix)]
    fn refuses_to_escape_via_a_symlink() {
        // Worktree contains `link -> outside`. A block for `link/pwned` must
        // NOT write into the outside dir (string validation can't catch this).
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, work.join("link")).unwrap();

        let blocks = vec![FileBlock {
            path: PathBuf::from("link/pwned.txt"),
            contents: "escaped\n".into(),
        }];
        assert!(apply_file_blocks(&work, &blocks).is_err());
        assert!(!outside.join("pwned.txt").exists(), "must not have escaped");
    }
}
