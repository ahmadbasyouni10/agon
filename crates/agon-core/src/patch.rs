//! Apply a local model's reply to a worktree as whole-file `<file>` blocks.
//!
//! Small local models botch unified diffs (wrong line numbers), but they can
//! usually rewrite a small file. Agent output is untrusted: every path is
//! checked so it cannot escape the worktree (`../../.ssh/authorized_keys`).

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
/// Prose outside the blocks is ignored. Line-by-line so we don't need a regex crate.
pub fn parse_file_blocks(reply: &str) -> Result<Vec<FileBlock>> {
    let mut blocks = Vec::new();
    // None = outside a block, Some = accumulating lines until </file>.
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
            // Trailing newline by convention (rustfmt, POSIX).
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
/// String checks already reject `..`, but a symlink inside the worktree can
/// still resolve outside. Canonicalize the parent and refuse symlink targets.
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
        // Final component can be a symlink even if the parent dir is contained.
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

/// Reject paths that could escape the worktree.
///
/// Check `Component`s, not the raw string, so `foo/../../etc/passwd` is caught.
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
        // Worktree has `link -> outside`. A block for `link/pwned` must not write there.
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
