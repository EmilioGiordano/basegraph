//! A copy of the working tree, uncommitted changes included, that is safe to rewrite.

use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::git;

type Env = Vec<(&'static str, String)>;

pub struct Snapshot {
    repo: PathBuf,
    git_dir: PathBuf,
    /// Written over and cleaned on every use: always a folder of redproof's own.
    pub dir: PathBuf,
    pub base: String,
    /// The base is the current commit.
    pub no_commits: bool,
    /// The folder asked for, inside the repository.
    pub inside: PathBuf,
    tree: String,
    /// New objects go to redproof's folder, never into the user's repository.
    objects: Env,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ChangedFile {
    /// `None` when the change deleted the file.
    pub path: Option<String>,
    /// `None` when the change added it.
    pub old_path: Option<String>,
}

impl ChangedFile {
    /// Where it is now, or where it was.
    pub fn name(&self) -> &str {
        let name = self.path.as_deref().or(self.old_path.as_deref());
        name.unwrap_or_default()
    }
}

impl Snapshot {
    pub fn take(repo: &Path, base: Option<&str>, home: &Path) -> Result<Self> {
        let top = repo;
        let ask =
            |args: &[&str]| -> Result<String> { Ok(git::run(top, args, &[])?.trim().to_string()) };
        let absolute = "--path-format=absolute";
        let repo = top_of(top)?;
        let inside = PathBuf::from(ask(&["rev-parse", "--show-prefix"])?);
        let base = match base {
            Some(base) => ask(&["merge-base", "HEAD", base])?,
            None => usual_base(top)?,
        };
        let no_commits = ask(&["rev-parse", "HEAD"])? == base;
        let own_objects = home.join("objects");
        std::fs::create_dir_all(&own_objects).context("creating the object folder")?;
        let objects = vec![
            ("GIT_OBJECT_DIRECTORY", text(&own_objects)),
            (
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                ask(&["rev-parse", absolute, "--git-path", "objects"])?,
            ),
        ];
        let index = home.join("scratch-index");
        copy_index(
            Path::new(&ask(&["rev-parse", absolute, "--git-path", "index"])?),
            &index,
        )?;
        let mut env = objects.clone();
        env.push(("GIT_INDEX_FILE", text(&index)));
        git::run(&repo, &["add", "-A", "--", "."], &env)?;
        let tree = git::run(&repo, &["write-tree"], &env)?.trim().to_string();
        let git_dir = PathBuf::from(ask(&["rev-parse", "--absolute-git-dir"])?);
        let snapshot = Self {
            repo,
            git_dir,
            dir: home.join("tree"),
            base,
            no_commits,
            inside,
            tree,
            objects,
        };
        std::fs::create_dir_all(&snapshot.dir).context("creating the checkout")?;
        snapshot.restore()?;
        Ok(snapshot)
    }

    /// Puts every file back as the snapshot has it and removes the rest. Only files that
    /// differ are written, so cargo rebuilds no more than it has to.
    pub fn restore(&self) -> Result<()> {
        self.in_checkout(&["read-tree", "--reset", "-u", &self.tree])?;
        self.in_checkout(&["checkout", "-q", "--", "."])?;
        self.in_checkout(&["clean", "-ffdqx"])
    }

    /// Puts one file as it was before the change, whatever it holds.
    pub fn put_back(&self, file: &ChangedFile) -> Result<()> {
        if let (Some(path), true) = (&file.path, file.path != file.old_path) {
            std::fs::remove_file(self.dir.join(path)).context("removing an added file")?;
        }
        match &file.old_path {
            Some(old) => self.in_checkout(&["checkout", "-q", &self.base, "--", old]),
            None => Ok(()),
        }
    }

    fn in_checkout(&self, args: &[&str]) -> Result<()> {
        let mut env = self.objects.clone();
        env.push(("GIT_DIR", text(&self.git_dir)));
        env.push(("GIT_WORK_TREE", text(&self.dir)));
        env.push(("GIT_INDEX_FILE", text(&self.dir.with_extension("index"))));
        // The user's hooks are not meant for this folder.
        let hooks = format!("core.hooksPath={}", text(&self.dir.with_extension("hooks")));
        let mut all = vec!["--literal-pathspecs", "-c", &hooks];
        all.extend(args);
        git::run(&self.dir, &all, &env)?;
        Ok(())
    }

    pub fn changed_files(&self) -> Result<Vec<ChangedFile>> {
        let (base, tree) = (self.base.as_str(), self.tree.as_str());
        let args = ["diff", "--name-status", "-z", "-M", base, tree];
        Ok(parse_name_status(&git::run(
            &self.repo,
            &args,
            &self.objects,
        )?))
    }

    pub fn base_text(&self, path: &str) -> Result<String> {
        git::run(&self.repo, &["show", &format!("{}:{path}", self.base)], &[])
    }
}

/// Before anything is written to `home`.
pub fn check_apart(repo: &Path, home: &Path) -> Result<()> {
    if home.components().any(|c| c == Component::ParentDir) {
        bail!("--home must be a path without ..");
    }
    let (repo, home) = (resolved(&top_of(repo)?), resolved(home));
    if home.starts_with(&repo) || repo.starts_with(&home) {
        bail!("--home must be a folder apart from the repository");
    }
    Ok(())
}

fn top_of(repo: &Path) -> Result<PathBuf> {
    let top = git::run(repo, &["rev-parse", "--show-toplevel"], &[])?;
    Ok(PathBuf::from(top.trim()))
}

/// One spelling for a path whose last folders may not exist yet.
fn resolved(path: &Path) -> PathBuf {
    let known = |p: &Path| {
        Some((
            p.canonicalize().ok()?,
            path.strip_prefix(p).ok()?.to_owned(),
        ))
    };
    match path.ancestors().find_map(known) {
        Some((start, rest)) => start.join(rest),
        None => path.to_path_buf(),
    }
}

const USUAL_BASES: [&str; 5] = [
    "origin/HEAD",
    "origin/main",
    "origin/master",
    "main",
    "master",
];

/// The merge base with the main branch, by the names it usually has.
fn usual_base(repo: &Path) -> Result<String> {
    let merge_base = |name: &&str| git::run(repo, &["merge-base", "HEAD", name], &[]).ok();
    match USUAL_BASES.iter().find_map(merge_base) {
        Some(commit) => Ok(commit.trim().to_string()),
        None => bail!("no main branch found: name what the change starts from with --base"),
    }
}

/// A copy keeps git's stat cache, which makes `add` fast, and needs the time of the original:
/// git trusts entries older than the index.
fn copy_index(from: &Path, to: &Path) -> Result<()> {
    if !from.exists() {
        let _ = std::fs::remove_file(to);
        return Ok(());
    }
    std::fs::copy(from, to).context("copying the git index")?;
    let time = std::fs::metadata(from).and_then(|m| m.modified());
    let file = std::fs::File::options().write(true).open(to);
    file.and_then(|f| f.set_modified(time?))
        .context("copying the time of the git index")
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn parse_name_status(output: &str) -> Vec<ChangedFile> {
    let mut fields = output
        .split('\0')
        .filter(|f| !f.is_empty())
        .map(str::to_string);
    let mut files = Vec::new();
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        let (path, old_path) = match status.as_bytes().first() {
            Some(b'D') => (None, Some(path)),
            Some(b'A') => (Some(path), None),
            Some(b'R' | b'C') => (fields.next(), Some(path)),
            _ => (Some(path.clone()), Some(path)),
        };
        files.push(ChangedFile { path, old_path });
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_status_reads_every_kind_of_change() {
        let files = parse_name_status("M\0a.rs\0D\0b.rs\0R090\0c.rs\0d.rs\0A\0e.rs\0");
        let pairs: Vec<(Option<&str>, Option<&str>)> = files
            .iter()
            .map(|f| (f.path.as_deref(), f.old_path.as_deref()))
            .collect();
        assert_eq!(
            pairs,
            [
                (Some("a.rs"), Some("a.rs")),
                (None, Some("b.rs")),
                (Some("d.rs"), Some("c.rs")),
                (Some("e.rs"), None)
            ]
        );
    }
}
