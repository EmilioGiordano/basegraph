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
            .args(["--base", "HEAD", "--least-timeout", "2", "--home"])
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
pub fn endless(n: u32) -> u32 { let mut i = 0; while i != n { i = (i + 2) % 8; } i }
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
    assert!(line(&report, " endless ").starts_with("TIMEOUT"));
    assert!(line(&report, " unproven ").starts_with("UNPROVEN"));
    assert!(line(&report, " unreached ").starts_with("UNREACHED"));
    assert!(line(&report, " added ").starts_with("NEW"));
    assert!(line(&report, " signature ").starts_with("UNCHECKED"));
    assert!(line(&report, " calls_gone ").starts_with("PROVEN"));
    assert!(line(&report, " calls_gone ").contains("(with gone)"));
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
    assert_eq!(output.status.code(), Some(2));
    assert!(
        text(&output).contains("does not compile"),
        "{}",
        text(&output)
    );
}

#[test]
fn what_no_switch_can_revert_is_checked_on_the_old_code() {
    let repo = Repo::new("old_code");
    repo.write("src/lib.rs", "pub mod calc;\npub mod user;\n");
    repo.write(
        "src/calc.rs",
        "pub struct Rate { pub percent: u32 }\nimpl Rate { pub fn of(&self, x: u32) -> u32 { x * self.percent } }\n",
    );
    repo.write(
        "src/user.rs",
        "use crate::calc::Rate;\npub fn price(x: u32) -> u32 { Rate { percent: 2 }.of(x) }\n",
    );
    repo.commit();
    // The field changes its type, so the old body of `price` cannot live next to it.
    repo.write(
        "src/calc.rs",
        "pub struct Rate { pub percent: Option<u32> }\nimpl Rate { pub fn of(&self, x: u32) -> u32 { x * self.percent.unwrap_or(1) } }\n",
    );
    repo.write(
        "src/user.rs",
        "use crate::calc::Rate;\npub fn price(x: u32) -> u32 { Rate { percent: None }.of(x) }
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn price_is_plain() { assert_eq!(price(3), 3); }
    #[test]
    fn zero_is_free() { assert_eq!(price(0), 0); }
    #[test]
    fn a_rate_can_be_missing() { assert_eq!(Rate { percent: None }.of(1), 1); }
}
",
    );
    let output = repo.redproof();
    let report = text(&output);
    assert!(
        report.contains("3 new tests, 1 fail on the old code, 1 do not compile on it"),
        "{report}"
    );
    assert!(line(&report, "NEVER RED").contains("user::tests::zero_is_free"));
    assert!(line(&report, " struct Rate ").starts_with("UNCHECKED"));
    assert!(!report.contains("UNCLEAR"), "{report}");
}

#[test]
fn a_flaky_test_and_a_constant_get_the_right_verdict() {
    let repo = Repo::new("flaky");
    repo.write(
        "src/lib.rs",
        "const LIMIT: u32 = 1;\npub fn small(x: u32) -> bool { x < LIMIT }\npub fn speed(x: u32) -> u32 { x + x }\n",
    );
    repo.commit();
    repo.write(
        "src/lib.rs",
        "const LIMIT: u32 = 9;\npub fn small(x: u32) -> bool { x < LIMIT }\npub fn speed(x: u32) -> u32 { x * 2 }\n",
    );
    // Fails whenever two of its runs overlap or follow a failure, never because of `speed`.
    repo.write(
        "tests/it.rs",
        "#[test] fn five_is_small() { assert!(demo::small(5)); }
#[test]
fn every_other_run_fails() {
    assert_eq!(demo::speed(2), 4);
    let flag = concat!(env!(\"CARGO_TARGET_TMPDIR\"), \"/flag\");
    if std::path::Path::new(flag).exists() {
        std::fs::remove_file(flag).unwrap();
        panic!(\"flaky\");
    }
    std::fs::write(flag, \"\").unwrap();
}
",
    );
    let output = repo.redproof();
    let report = text(&output);
    assert!(line(&report, " small ").starts_with("PROVEN"), "{report}");
    assert!(line(&report, " small ").contains("(with const LIMIT)"));
    assert!(!report.contains("UNCHECKED"), "{report}");
    // With one flag the runs alternate, which is the worst case for telling them apart.
    assert!(!line(&report, " speed ").contains("five_is_small"));
}

#[test]
fn the_repository_is_left_as_it_was() {
    let repo = Repo::new("untouched");
    repo.write("src/lib.rs", "pub fn a() -> u8 { 1 }\n");
    repo.commit();
    repo.write("src/lib.rs", "pub fn a() -> u8 { 2 }\n");
    repo.write("staged.txt", "x\n");
    repo.git(&["add", "staged.txt"]);
    let state = || {
        let run = |args: &[&str]| {
            let mut git = Command::new("git");
            text(
                &git.args(args)
                    .current_dir(repo.root())
                    .output()
                    .expect("git"),
            )
        };
        let index = std::fs::read(repo.root().join(".git/index")).expect("index");
        (run(&["count-objects", "-v"]), index)
    };
    let before = state();
    let report = text(&repo.redproof());
    assert!(line(&report, " a ").starts_with("UNREACHED"));
    assert_eq!(before, state());

    // A second run starts from the first one's folder.
    repo.write("src/lib.rs", "pub fn a() -> u8 { 1 }\npub fn b() {}\n");
    let report = text(&repo.redproof());
    assert!(
        line(&report, " b ").contains("new, no test runs it"),
        "{report}"
    );
    assert!(!report.contains(" a "));
}

#[test]
fn new_code_is_judged_on_the_old_code_and_not_broken_on_purpose() {
    let repo = Repo::new("new_code");
    repo.write(
        "src/lib.rs",
        "pub struct Guard;\npub fn open() -> u8 { let _g = Guard; 1 }\n",
    );
    repo.commit();
    repo.write(
        "src/lib.rs",
        "pub struct Guard;\nimpl Drop for Guard { fn drop(&mut self) {} }
pub fn open() -> u8 { let _g = Guard; 1 }\npub fn extra() -> u8 { 2 }\n",
    );
    repo.write(
        "tests/it.rs",
        "#[test] fn open_gives_one() { assert_eq!(demo::open(), 1); }
#[test] fn extra_gives_two() { assert_eq!(demo::extra(), 2); }\n",
    );
    let report = text(&repo.redproof());
    // The new `drop` runs in this test, and yet the old code passes it.
    assert!(
        line(&report, "NEVER RED").contains("open_gives_one"),
        "{report}"
    );
    assert!(report.contains("0 fail on the old code, 1 do not compile on it"));
}
