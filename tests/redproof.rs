//! redproof end to end, on a small crate with a known answer for every change.

use std::path::PathBuf;
use std::process::{Command, Output};

struct Repo(PathBuf);

impl Repo {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("redproof_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("repo/src")).expect("temp repo");
        let repo = Self(dir);
        repo.git(&["init", "-q", "-b", "main"]);
        repo.git(&["config", "core.autocrlf", "false"]);
        repo.write(
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
        );
        repo.write(".gitignore", "target\n");
        repo
    }

    fn root(&self) -> PathBuf {
        self.0.join("repo")
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.root().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
        std::fs::write(path, text).expect("write");
    }

    fn git(&self, args: &[&str]) {
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        let output = Command::new("git")
            .args(identity)
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(self.root())
            .output()
            .expect("git");
        assert!(output.status.success(), "git {args:?}: {}", text(&output));
    }

    fn commit(&self) {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "x"]);
    }

    fn redproof(&self) -> Output {
        Command::new(env!("CARGO_BIN_EXE_redproof"))
            .arg(self.root())
            .args(["--base", "HEAD", "--timeout", "60", "--home"])
            .arg(self.0.join("home"))
            .output()
            .expect("redproof")
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn line<'a>(report: &'a str, needle: &str) -> &'a str {
    report
        .lines()
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("no line with {needle} in:\n{report}"))
}

const OLD: &str = "
pub struct Counter(pub i32);
pub fn proven(x: i32) -> i32 { x }
pub fn unproven(x: i32) -> i32 { x / 1 }
pub fn unreached() -> i32 { 1 }
pub fn endless(n: u32) -> u32 { let mut i = 0; while i != n { i += 2; } i }
fn gone() -> i32 { 7 }
pub fn calls_gone() -> i32 { gone() }
pub fn not_alone(c: &Counter) -> i32 { c.gone_too() }
pub fn signature(x: i32) -> i32 { x }
pub fn untouched() {}
impl Counter { pub fn bump(&mut self) { self.0 += 1; } fn gone_too(&self) -> i32 { 7 } }
";

const NEW: &str = "
pub struct Counter(pub i32);
pub fn proven(x: i32) -> i32 { x + 1 }
pub fn unproven(x: i32) -> i32 { if x > 1000 { 0 } else { x } }
pub fn unreached() -> i32 { 2 }
pub fn endless(n: u32) -> u32 { let mut i = 0; while i < n { i += 2; } i }
pub fn calls_gone() -> i32 { 8 }
pub fn not_alone(_: &Counter) -> i32 { 8 }
pub fn signature(x: i64) -> i64 { x }
pub fn untouched() {}
pub fn added() -> i32 { 3 }
impl Counter { pub fn bump(&mut self) { self.0 += 2; } }
";

const NEW_TESTS: &str = "
use demo::*;
#[test] fn proven_adds_one() { assert_eq!(proven(1), 2); }
#[test] fn unproven_keeps_small_values() { assert_eq!(unproven(5), 5); }
#[test] fn endless_stops() { assert_eq!(endless(3), 4); }
#[test] fn added_is_three() { assert_eq!(added(), 3); }
#[test] fn bump_adds_two() { let mut c = Counter(0); c.bump(); assert_eq!(c.0, 2); }
#[test] fn calls_gone_is_eight() { assert_eq!(calls_gone(), 8); }
#[test] fn not_alone_is_eight() { assert_eq!(not_alone(&Counter(0)), 8); }
#[test] #[ignore] fn skipped() {}
";

#[test]
fn every_change_gets_its_verdict() {
    let repo = Repo::new("verdicts");
    repo.write("src/lib.rs", OLD);
    repo.commit();
    // Not committed: the working tree is what gets checked.
    repo.write("src/lib.rs", NEW);
    repo.write("tests/it.rs", NEW_TESTS);

    let output = repo.redproof();
    let report = text(&output);
    assert_eq!(output.status.code(), Some(1), "{report}");
    assert!(line(&report, " proven ").starts_with("PROVEN"));
    assert!(line(&report, " proven ").contains("proven_adds_one"));
    assert!(line(&report, " Counter::bump ").starts_with("PROVEN"));
    assert!(line(&report, " endless ").starts_with("PROVEN"));
    assert!(line(&report, " unproven ").starts_with("UNPROVEN"));
    assert!(line(&report, " unreached ").starts_with("UNREACHED"));
    assert!(line(&report, " added ").starts_with("NEW"));
    assert!(line(&report, " signature ").starts_with("UNCHECKED"));
    assert!(line(&report, " calls_gone ").starts_with("PROVEN"));
    assert!(line(&report, " not_alone |").starts_with("UNCHECKED"));
    assert!(report.contains("NEVER RED unproven_keeps_small_values"));
    assert!(line(&report, "NOT RUN").contains("skipped"));
    assert!(!report.contains("untouched"));

    let source = std::fs::read_to_string(repo.root().join("src/lib.rs")).expect("source");
    assert_eq!(source, NEW, "the user's file is never touched");
    let copy = std::fs::read_to_string(repo.0.join("home/tree/src/lib.rs")).expect("copy");
    assert_eq!(copy, NEW, "the checkout is left clean");
}

#[test]
fn a_well_tested_change_exits_with_zero() {
    let repo = Repo::new("clean");
    repo.write("src/lib.rs", "pub fn a() -> u8 { 1 }\n");
    repo.commit();
    repo.write(
        "src/lib.rs",
        "pub fn a() -> u8 { 2 }\n#[cfg(test)] mod tests { #[test] fn two() { assert_eq!(super::a(), 2); } }\n",
    );
    let output = repo.redproof();
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
}

#[test]
fn a_change_that_does_not_compile_is_an_error() {
    let repo = Repo::new("broken");
    repo.write("src/lib.rs", "pub fn a() -> u8 { 1 }\n");
    repo.commit();
    repo.write(
        "src/lib.rs",
        "pub fn a() -> u8 { 2 }\npub struct B(Missing);\n",
    );
    let output = repo.redproof();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        text(&output).contains("does not compile"),
        "{}",
        text(&output)
    );
}
