//! A copy of the working tree, uncommitted changes included, that is safe to rewrite.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::git;

pub struct Snapshot {
    repo: PathBuf,
    pub dir: PathBuf,
    pub tree: String,
    pub base: String,
}

pub struct ChangedFile {
    pub path: String,
    pub old_path: Option<String>,
}

impl Snapshot {
    /// `dir` is written over: it has to be a checkout that nobody edits.
    pub fn take(repo: &Path, base: &str, dir: &Path, scratch: &Path) -> Result<Self> {
        let repo = PathBuf::from(git::run(repo, &["rev-parse", "--show-toplevel"], &[])?.trim());
        let base = git::run(&repo, &["merge-base", "HEAD", base], &[])?;
        let index = scratch.join(format!("index-{}", std::process::id()));
        let own_index = git::run(
            &repo,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
            &[],
        )?;
        // Starting from a copy reuses its stat cache and leaves the real index alone.
        if Path::new(own_index.trim()).exists() {
            std::fs::copy(own_index.trim(), &index).context("copying the git index")?;
        }
        let env = [("GIT_INDEX_FILE", index.to_string_lossy().into_owned())];
        let written = git::run(&repo, &["add", "-A", "--", "."], &env)
            .and_then(|_| git::run(&repo, &["write-tree"], &env));
        let _ = std::fs::remove_file(&index);
        let snapshot = Self {
            repo,
            dir: dir.to_path_buf(),
            tree: written?.trim().to_string(),
            base: base.trim().to_string(),
        };
        std::fs::create_dir_all(dir).context("creating the checkout")?;
        snapshot.restore()?;
        Ok(snapshot)
    }

    /// Puts every file back as the snapshot has it. Only files that differ are written, so
    /// cargo rebuilds no more than it has to.
    pub fn restore(&self) -> Result<()> {
        let env = self.checkout_env()?;
        self.git_in_checkout(&["read-tree", "--reset", "-u", &self.tree], &env)?;
        self.git_in_checkout(&["checkout", "-q", "--", "."], &env)
    }

    /// The checkout has its own index and is not registered as a worktree of the repository.
    fn checkout_env(&self) -> Result<Vec<(&'static str, String)>> {
        if self.dir.join(".git").exists() {
            return Ok(Vec::new());
        }
        let git_dir = git::run(&self.repo, &["rev-parse", "--absolute-git-dir"], &[])?;
        let index = self.dir.with_extension("index");
        Ok(vec![
            ("GIT_DIR", git_dir.trim().to_string()),
            ("GIT_WORK_TREE", self.dir.to_string_lossy().into_owned()),
            ("GIT_INDEX_FILE", index.to_string_lossy().into_owned()),
        ])
    }

    fn git_in_checkout(&self, args: &[&str], env: &[(&str, String)]) -> Result<()> {
        git::run(&self.dir, args, env).map(|_| ())
    }

    pub fn changed_rust_files(&self) -> Result<Vec<ChangedFile>> {
        let args = [
            "diff",
            "--name-status",
            "-z",
            "-M",
            &self.base,
            &self.tree,
            "--",
            "*.rs",
        ];
        Ok(parse_name_status(&git::run(&self.repo, &args, &[])?))
    }

    pub fn base_text(&self, path: &str) -> Result<String> {
        git::run(&self.repo, &["show", &format!("{}:{path}", self.base)], &[])
    }
}

fn parse_name_status(output: &str) -> Vec<ChangedFile> {
    let mut fields = output.split('\0').filter(|f| !f.is_empty());
    let mut files = Vec::new();
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        let path = path.to_string();
        match status.as_bytes()[0] {
            b'D' => {}
            b'A' => files.push(ChangedFile {
                path,
                old_path: None,
            }),
            b'R' | b'C' => {
                if let Some(new) = fields.next() {
                    files.push(ChangedFile {
                        path: new.to_string(),
                        old_path: Some(path),
                    });
                }
            }
            _ => files.push(ChangedFile {
                old_path: Some(path.clone()),
                path,
            }),
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_status_reads_renames_and_skips_deletions() {
        let files = parse_name_status("M\0a.rs\0D\0b.rs\0R090\0c.rs\0d.rs\0A\0e.rs\0");
        let pairs: Vec<(&str, Option<&str>)> = files
            .iter()
            .map(|f| (f.path.as_str(), f.old_path.as_deref()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("a.rs", Some("a.rs")),
                ("d.rs", Some("c.rs")),
                ("e.rs", None)
            ]
        );
    }
}
