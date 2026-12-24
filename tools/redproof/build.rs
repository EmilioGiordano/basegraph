//! Compiling the instrumented checkout and tying compiler errors back to sites.

use std::collections::BTreeSet;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};
use serde_json::Value;

use crate::cargo::cargo_bin;

#[derive(Debug, Clone)]
pub struct Package {
    pub name: String,
    pub dir: PathBuf,
    pub programs: Vec<Program>,
}

/// What Cargo makes one test executable of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub kind: String,
    pub name: String,
    pub source: PathBuf,
    /// Cargo leaves it out without some feature, but fails when it is asked for by name.
    pub conditional: bool,
}

impl Program {
    pub fn is_product(&self) -> bool {
        !matches!(self.kind.as_str(), "test" | "bench" | "example")
    }

    fn arguments(&self) -> Vec<&str> {
        match self.kind.as_str() {
            "test" => vec!["--test", &self.name],
            "bench" => vec!["--bench", &self.name],
            "example" => vec!["--example", &self.name],
            "bin" => vec!["--bin", &self.name],
            _ => vec!["--lib"],
        }
    }
}

#[derive(Debug, Clone)]
pub struct TestBinary {
    pub path: PathBuf,
    pub target: String,
    /// The file at the root of its modules.
    pub source: PathBuf,
    pub package_dir: PathBuf,
}

#[derive(Debug)]
pub struct CompileError {
    /// Absolute files with 1-based line ranges, the primary ones first.
    pub places: Vec<(PathBuf, Range<usize>)>,
    pub text: String,
}

pub enum Build {
    Ready(Vec<TestBinary>),
    Failed(Vec<CompileError>),
}

pub struct Workspace {
    pub root: PathBuf,
    pub packages: Vec<Package>,
}

/// The workspace that `dir` is in.
pub fn workspace(dir: &Path) -> Result<Workspace> {
    let output = Command::new(cargo_bin())
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(dir)
        .output()
        .context("running cargo metadata")?;
    if !output.status.success() {
        let why = String::from_utf8_lossy(&output.stderr);
        bail!("cargo metadata failed in {}: {}", dir.display(), why.trim());
    }
    let meta: Value = serde_json::from_slice(&output.stdout).context("reading cargo metadata")?;
    let packages = meta["packages"].as_array().cloned().unwrap_or_default();
    let package = |p: &Value| {
        Some(Package {
            name: p["name"].as_str()?.to_string(),
            dir: Path::new(p["manifest_path"].as_str()?)
                .parent()?
                .to_path_buf(),
            programs: p["targets"]
                .as_array()?
                .iter()
                .filter_map(program)
                .collect(),
        })
    };
    let root = meta["workspace_root"].as_str();
    Ok(Workspace {
        root: PathBuf::from(root.context("cargo metadata names no workspace")?),
        packages: packages.iter().filter_map(package).collect(),
    })
}

fn program(target: &Value) -> Option<Program> {
    if target["test"] != true {
        return None;
    }
    let needs = target["required-features"].as_array();
    Some(Program {
        kind: target["kind"][0].as_str()?.to_string(),
        name: target["name"].as_str()?.to_string(),
        source: PathBuf::from(target["src_path"].as_str()?),
        conditional: needs.is_some_and(|n| !n.is_empty()),
    })
}

/// `root` is the checkout and `dir` the Cargo workspace in it. Without `programs`, all of them
/// are built.
pub fn build_tests(
    root: &Path,
    dir: &Path,
    target_dir: &Path,
    packages: &[String],
    programs: Option<&[Program]>,
    jobs: Option<usize>,
) -> Result<Build> {
    let mut cmd = Command::new(cargo_bin());
    cmd.args(["test", "--no-run", "--message-format=json", "--quiet"]);
    for package in packages {
        cmd.args(["-p", package]);
    }
    if let Some(programs) = programs {
        // The old code may lack some.
        let mut there = programs.iter().filter(|p| p.source.exists()).peekable();
        if there.peek().is_none() {
            return Ok(Build::Ready(Vec::new()));
        }
        // Cargo refuses to hear `--lib` twice.
        let arguments: BTreeSet<Vec<&str>> = there.map(Program::arguments).collect();
        cmd.args(arguments.into_iter().flatten());
    }
    if let Some(jobs) = jobs {
        cmd.args(["-j", &jobs.to_string()]);
    }
    let output = cmd
        .current_dir(dir)
        .env("CARGO_TARGET_DIR", target_dir)
        .output()
        .context("running cargo test --no-run")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let messages: Vec<Value> = stdout
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    if output.status.success() {
        return Ok(Build::Ready(
            messages.iter().filter_map(test_binary).collect(),
        ));
    }
    let mut errors: Vec<CompileError> = messages
        .iter()
        .filter_map(|m| compile_error(&[dir, root], m))
        .collect();
    if errors.is_empty() {
        // Cargo itself failed, as on a manifest it cannot read.
        errors.push(CompileError {
            places: Vec::new(),
            text: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(Build::Failed(errors))
}

fn test_binary(message: &Value) -> Option<TestBinary> {
    if message["reason"] != "compiler-artifact" || message["profile"]["test"] != true {
        return None;
    }
    let manifest = Path::new(message["manifest_path"].as_str()?);
    Some(TestBinary {
        path: PathBuf::from(message["executable"].as_str()?),
        target: message["target"]["name"].as_str()?.to_string(),
        source: PathBuf::from(message["target"]["src_path"].as_str()?),
        package_dir: manifest.parent()?.to_path_buf(),
    })
}

fn compile_error(roots: &[&Path], message: &Value) -> Option<CompileError> {
    let diagnostic = &message["message"];
    if message["reason"] != "compiler-message" || diagnostic["level"] != "error" {
        return None;
    }
    let package = Path::new(message["manifest_path"].as_str()?).parent()?;
    let mut spans: Vec<&Value> = diagnostic["spans"].as_array()?.iter().collect();
    if spans.is_empty() {
        // "aborting due to 3 previous errors" and its kind.
        return None;
    }
    spans.sort_by_key(|s| s["is_primary"] != true);
    let places = spans
        .iter()
        .filter_map(|s| {
            let name = s["file_name"].as_str()?;
            // rustc names files from the workspace root, or from the package outside of it.
            let path = roots
                .iter()
                .chain([&package])
                .map(|r| r.join(name))
                .find(|p| p.exists())?;
            let first = s["line_start"].as_u64()? as usize;
            let last = s["line_end"].as_u64()? as usize;
            Some((path, first..last + 1))
        })
        .collect();
    let text = diagnostic["message"].as_str().unwrap_or_default();
    Some(CompileError {
        places,
        text: text.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_test_executables_are_kept() {
        let artifact = |test: bool| {
            json!({"reason": "compiler-artifact", "profile": {"test": test},
                "executable": "/t/a", "target": {"name": "a", "src_path": "/w/a/src/lib.rs"}, "manifest_path": "/w/a/Cargo.toml"})
        };
        assert!(test_binary(&artifact(false)).is_none());
        assert_eq!(
            test_binary(&artifact(true)).unwrap().package_dir,
            Path::new("/w/a")
        );
    }

    #[test]
    fn a_summary_without_spans_is_not_an_error_of_its_own() {
        let message = json!({"reason": "compiler-message", "manifest_path": "/w/Cargo.toml",
            "message": {"level": "error", "message": "aborting", "spans": []}});
        assert!(compile_error(&[Path::new("/w")], &message).is_none());
    }
}
