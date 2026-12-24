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
        self.redproof_with(&[])
    }

    /// As typed in that folder, with nothing named.
    fn redproof_in(&self, folder: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_redproof"))
            .current_dir(self.root().join(folder))
            .env("REDPROOF_HOME", self.0.join("home"))
            .output()
            .expect("redproof")
    }

    fn redproof_with(&self, extra: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_redproof"))
            .arg(self.root())
            .args(["--base", "HEAD", "--least-timeout", "2", "--home"])
            .arg(self.0.join("home"))
            .args(extra)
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
    assert!(line(&report, " proven:").starts_with("PROVEN"));
    assert!(line(&report, " proven:").contains("proven_adds_one"));
    assert!(line(&report, " Counter::bump:").starts_with("PROVEN"));
    assert!(line(&report, " endless:").starts_with("TIMEOUT"));
    assert!(line(&report, " unproven:").starts_with("UNPROVEN"));
    assert!(line(&report, " unreached:").starts_with("UNREACHED"));
    assert!(line(&report, "NEW ").contains("1 functions"));
    let unchecked = |needle: &str| line(&report, needle).starts_with("UNCHECKED src/lib.rs | ");
    assert!(unchecked("signature changed: not_alone, signature"));
    assert!(unchecked("goes back only in calls_gone: gone"));
    assert!(line(&report, "redproof against")
        .ends_with("; 2 functions that no test notices; 4 changes without a check"));
    let first = report.lines().nth(1).expect("a second line");
    assert!(first.contains(" unproven:"), "{report}");
    let saved = std::fs::read_to_string(repo.0.join("home/report.txt")).expect("saved");
    assert_eq!(saved.as_bytes(), output.stdout);
    assert!(line(&report, "lib.rs calls_gone:").starts_with("PROVEN"));
    assert!(line(&report, "lib.rs calls_gone:").contains("(with gone)"));
    assert!(report.contains("NEVER RED unproven_keeps_small_values"));
    assert!(line(&report, "NOT RUN").contains("tests/it.rs"));
    assert!(line(&report, "NOT RUN").ends_with("ignored or left out by a cfg: skipped"));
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
    assert!(line(&report, "item changed: struct Rate").starts_with("UNCHECKED"));
    assert!(!report.contains("UNCLEAR"), "{report}");
}

/// Passes and fails in turns, whatever `speed` does.
const TAKES_TURNS: &str = "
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
";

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
    repo.write(
        "tests/it.rs",
        &format!("#[test] fn five_is_small() {{ assert!(demo::small(5)); }}\n{TAKES_TURNS}"),
    );
    let output = repo.redproof();
    let report = text(&output);
    assert!(
        line(&report, "lib.rs small:").starts_with("PROVEN"),
        "{report}"
    );
    assert!(line(&report, "lib.rs small:").contains("(with const LIMIT)"));
    assert!(
        line(&report, "UNCHECKED").contains("item changed, goes back only in small: const LIMIT")
    );
    // With one flag the runs take turns, which is the worst case for telling them apart.
    assert!(line(&report, " speed:").starts_with("UN"), "{report}");
    assert!(line(&report, "FLAKY").contains("every_other_run_fails"));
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
    assert!(line(&report, " a:").starts_with("UNREACHED"));
    assert_eq!(before, state());

    // A second run starts from the first one's folder.
    repo.write("src/lib.rs", "pub fn a() -> u8 { 1 }\npub fn b() {}\n");
    let report = text(&repo.redproof());
    assert!(line(&report, " b:").starts_with("UNREACHED"), "{report}");
    assert!(!report.contains(" a:"));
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

/// Files at the base, files after the change, and what the lines about them say.
fn check(
    tag: &str,
    old: &[(&str, &str)],
    new: &[(&str, &str)],
    expected: &[(&str, &str)],
) -> String {
    let repo = Repo::new(tag);
    for (path, content) in old {
        repo.write(path, content);
    }
    repo.commit();
    for (path, content) in new {
        if content.is_empty() {
            std::fs::remove_file(repo.root().join(path)).expect("remove");
        } else {
            repo.write(path, content);
        }
    }
    let report = text(&repo.redproof());
    for (needle, start) in expected {
        assert!(
            line(&report, needle).starts_with(start),
            "{needle}:\n{report}"
        );
    }
    report
}

#[test]
fn a_constant_used_from_another_file_keeps_its_line() {
    let other = "pub fn g(x: u32) -> bool { x < crate::LIMIT }\n";
    let lib = |n: u8| {
        format!("pub const LIMIT: u32 = {n};\npub fn f(x: u32) -> bool {{ x < LIMIT }}\npub mod other;\n")
    };
    let report = check(
        "constant",
        &[("src/lib.rs", &lib(1)), ("src/other.rs", other)],
        &[
            ("src/lib.rs", &lib(9)),
            (
                "tests/it.rs",
                "#[test] fn five() { assert!(demo::other::g(5)); }\n",
            ),
        ],
        &[(": const LIMIT", "UNCHECKED"), (" f:", "UNREACHED")],
    );
    assert!(
        report.contains("1 new tests, 1 fail on the old code"),
        "{report}"
    );
}

#[test]
fn a_shared_import_does_not_hide_a_test_that_proves_nothing() {
    let report = check(
        "imports",
        &[("src/lib.rs", "pub mod p { pub fn kept() -> u8 { 1 } }\n")],
        &[
            (
                "src/lib.rs",
                "pub mod p {
    pub fn kept() -> u8 { 1 }
    pub fn fresh() -> u8 { 2 }
    #[cfg(test)]
    mod tests {
        use super::{fresh, kept};
        #[test]
        fn inner_old() { assert_eq!(kept(), 1); }
        #[test]
        fn inner_new() { assert_eq!(fresh(), 2); }
    }
}
pub mod added;
",
            ),
            (
                "src/added.rs",
                "#[cfg(test)] mod tests { #[test] fn homeless() { assert_eq!(crate::p::kept(), 1); } }\n",
            ),
            (
                "tests/it.rs",
                "use demo::p::{fresh, kept};
#[test]
fn outer_old() { assert_eq!(kept(), 1); }
#[test]
fn outer_new() { assert_eq!(fresh(), 2); }
",
            ),
        ],
        &[
            ("inner_old", "NEVER RED"),
            ("outer_old", "NEVER RED"),
            ("homeless", "UNCLEAR"),
        ],
    );
    assert!(
        report.contains("0 fail on the old code, 2 do not compile on it"),
        "{report}"
    );
}

#[test]
fn data_files_go_back_too() {
    let lib = "pub fn rules() -> &'static str { include_str!(\"../data/rules.json\") }\n";
    let report = check(
        "data",
        &[
            ("src/lib.rs", lib),
            ("data/rules.json", "[]\n"),
            ("data/unused.json", "[]\n"),
        ],
        &[
            ("src/lib.rs", &format!("{lib}pub fn b() {{}}\n")),
            ("data/rules.json", "[1]\n"),
            ("data/unused.json", ""),
            (
                "tests/it.rs",
                "#[test] fn one() { assert_eq!(demo::rules().trim(), \"[1]\"); }\n",
            ),
        ],
        &[("rules.json", "UNCHECKED"), ("unused.json", "UNCHECKED")],
    );
    assert!(
        report.contains("1 new tests, 1 fail on the old code"),
        "{report}"
    );
}

#[test]
fn a_test_is_looked_up_in_its_own_target() {
    let tests = |attribute: &str| {
        format!("#[cfg(test)] mod tests {{ #[test] {attribute} fn t() {{ assert_eq!(super::a(), 2); }} }}\n")
    };
    let lib = "pub fn a() -> u8 { 2 }\n";
    let main = format!("fn a() -> u8 {{ 2 }}\nfn main() {{ a(); }}\n{}", tests(""));
    let report = check(
        "targets",
        &[
            ("src/lib.rs", "pub fn a() -> u8 { 1 }\n"),
            ("src/main.rs", &main),
        ],
        &[("src/lib.rs", &format!("{lib}{}", tests("#[ignore]")))],
        &[("tests::t", "NOT RUN"), (" a:", "UNREACHED")],
    );
    assert!(!report.contains("PROVEN"), "{report}");
}

#[test]
fn a_folder_that_is_not_its_own_is_never_emptied() {
    let repo = Repo::new("foreign");
    repo.write("src/lib.rs", "pub fn a() {}\n");
    repo.commit();
    let precious = repo.0.join("home/tree/precious.txt");
    std::fs::create_dir_all(precious.parent().expect("parent")).expect("folder");
    std::fs::write(&precious, "x").expect("write");
    let output = repo.redproof();
    assert_eq!(output.status.code(), Some(2), "{}", text(&output));
    assert!(precious.exists());
}

#[test]
fn a_test_that_fails_in_turns_proves_nothing() {
    check(
        "turns",
        &[
            ("src/lib.rs", "pub fn speed(x: u32) -> u32 { x + x }\n"),
            ("tests/it.rs", TAKES_TURNS),
        ],
        &[("src/lib.rs", "pub fn speed(x: u32) -> u32 { x * 2 }\n")],
        &[(" speed:", "UNPROVEN")],
    );
}

/// Their names. Where Cargo puts what it builds depends on its version.
fn files_below(folder: &std::path::Path) -> Vec<String> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(folder).expect("folder").flatten() {
        if entry.path().is_dir() {
            names.extend(files_below(&entry.path()));
        } else {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    names
}

#[test]
fn quick_runs_only_the_new_tests() {
    let repo = Repo::new("quick");
    repo.write(
        "src/lib.rs",
        "pub fn a() -> u8 { 1 }\npub fn b() -> u8 { 1 }\n",
    );
    repo.write(
        "tests/old.rs",
        "#[test] fn b_is_small() { assert!(demo::b() < 9); }\n",
    );
    repo.commit();
    repo.write(
        "src/lib.rs",
        "pub fn a() -> u8 { 2 }\npub fn b() -> u8 { 2 }\n",
    );
    repo.write(
        "tests/new.rs",
        "#[path = \"deep/more.rs\"] mod more;\n#[test] fn two() { assert_eq!(demo::a(), 2); }\n",
    );
    repo.write("tests/deep/more.rs", "");
    let built = |name: &str| {
        let names = files_below(&repo.0.join("home/target"));
        names.iter().any(|f| f.starts_with(name))
    };
    let report = text(&repo.redproof_with(&["--quick"]));
    assert!(built("new-") && !built("old-"), "{report}");
    assert!(report.contains(" 1 tests run;"), "{report}");
    assert!(line(&report, " a:").starts_with("PROVEN"));
    assert!(line(&report, " b:").starts_with("UNREACHED"));
    assert!(line(&text(&repo.redproof()), " b:").starts_with("UNPROVEN"));
}

#[test]
fn tests_only_tells_what_the_new_tests_do_on_the_old_code() {
    let repo = Repo::new("tests_only");
    repo.write("src/lib.rs", "pub fn a() -> u8 { 1 }\n");
    repo.commit();
    repo.write(
        "src/lib.rs",
        "pub fn a() -> u8 { 2 }\npub fn b() -> u8 { 3 }\npub mod fresh;\n",
    );
    let none = repo.redproof_with(&["--tests-only"]);
    assert_eq!(none.status.code(), Some(1));
    assert!(text(&none).contains("No test was added or changed."));

    repo.write(
        "tests/it.rs",
        "#[test] fn two() { assert_eq!(demo::a(), 2); }\n#[test] fn three() { assert_eq!(demo::b(), 3); }\n",
    );
    let good = repo.redproof_with(&["--tests-only"]);
    let report = text(&good);
    assert_eq!(good.status.code(), Some(0), "{report}");
    assert!(
        report.contains(
            "new tests only; 2 new tests, 1 fail on the old code, 1 do not compile on it\n"
        ),
        "{report}"
    );

    repo.write(
        "src/fresh.rs",
        "#[cfg(test)] mod tests { #[test] fn homeless() { assert_eq!(crate::a(), 2); } }\n",
    );
    let new_place = repo.redproof_with(&["--tests-only"]);
    let report = text(&new_place);
    assert_eq!(new_place.status.code(), Some(1), "{report}");
    assert!(
        report.contains("3 new tests, 1 fail on the old code, 1 do not compile on it, 1 not tried"),
        "{report}"
    );
    assert!(line(&report, "homeless").starts_with("NOT TRIED"));
    assert!(!report.contains("PROVEN"), "{report}");

    repo.write(
        "tests/more.rs",
        "#[test] fn small() { assert!(demo::a() < 9); }\n#[test] #[ignore] fn skipped() {}\n",
    );
    let bad = repo.redproof_with(&["--tests-only"]);
    let report = text(&bad);
    assert_eq!(bad.status.code(), Some(1), "{report}");
    assert!(
        line(&report, " small |").starts_with("NEVER RED"),
        "{report}"
    );
    assert!(line(&report, "skipped").starts_with("NOT RUN"), "{report}");
    assert!(!report.contains("UNCLEAR"), "{report}");

    repo.write("tests/ui/bad.rs", "fn main( {\n");
    let report = text(&repo.redproof_with(&["--tests-only"]));
    assert!(line(&report, "bad.rs").starts_with("UNCHECKED"), "{report}");
}

#[test]
fn it_finds_the_main_branch_and_the_workspace_from_any_folder() {
    let repo = Repo::new("anywhere");
    std::fs::remove_file(repo.root().join("Cargo.toml")).expect("remove");
    repo.write(
        "app/Cargo.toml",
        "[workspace]\nmembers = [\"one\"]\nresolver = \"2\"\n",
    );
    repo.write(
        "app/one/Cargo.toml",
        "[package]\nname = \"one\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    repo.write("app/one/src/lib.rs", "pub fn a() -> u8 { 1 }\n");
    repo.commit();
    repo.git(&["branch", "-m", "master"]);
    repo.git(&["checkout", "-q", "-b", "fix"]);
    repo.write("app/one/src/lib.rs", "pub fn a() -> u8 { 2 }\n");
    repo.write(
        "app/one/tests/it.rs",
        "#[test] fn two() { assert_eq!(one::a(), 2); }\n",
    );
    // Committed, so only the main branch tells what changed.
    repo.commit();
    for folder in ["app", "app/one/src"] {
        let output = repo.redproof_in(folder);
        let report = text(&output);
        assert_eq!(output.status.code(), Some(0), "{folder}: {report}");
        assert!(line(&report, " a:").starts_with("PROVEN"), "{report}");
    }
    let above = repo.redproof_in("");
    assert_eq!(above.status.code(), Some(2));
    assert!(text(&above).contains("name the one that has it with --cargo-dir"));

    repo.git(&["branch", "-m", "master", "trunk"]);
    let output = repo.redproof_in("app");
    assert_eq!(output.status.code(), Some(2));
    assert!(text(&output).contains("no main branch found"));
}

#[test]
fn quick_finds_a_test_in_a_module_that_a_macro_declares() {
    let repo = Repo::new("quick_macro");
    let hidden = "macro_rules! file { ($name:ident) => { mod $name; } }\nfile!(hidden);\n";
    repo.write("src/lib.rs", "pub fn a() -> u8 { 1 }\n");
    repo.write("tests/it/main.rs", hidden);
    repo.write("tests/it/hidden.rs", "");
    repo.commit();
    repo.write("src/lib.rs", "pub fn a() -> u8 { 2 }\n");
    let unreached = text(&repo.redproof_with(&["--quick"]));
    assert!(line(&unreached, " a:").starts_with("UNREACHED"));
    repo.write(
        "tests/it/hidden.rs",
        "#[test] fn two() { assert_eq!(demo::a(), 2); }\n",
    );
    let report = text(&repo.redproof_with(&["--quick"]));
    assert!(line(&report, " a:").starts_with("PROVEN"), "{report}");
}

#[test]
fn a_new_file_that_only_a_test_reads_proves_nothing() {
    let report = check(
        "expected",
        &[("src/lib.rs", "pub fn a() -> u8 { 1 }\npub fn b() {}\n")],
        &[
            (
                "src/lib.rs",
                "pub fn a() -> u8 { 1 }
pub fn b() { a(); }
#[cfg(test)]
mod tests {
    #[test]
    fn as_expected() {
        let expected = std::fs::read_to_string(\"src/expected.txt\").unwrap();
        assert_eq!(super::a().to_string(), expected.trim());
    }
}
",
            ),
            ("src/expected.txt", "1\n"),
        ],
        &[("as_expected", "NEVER RED")],
    );
    assert!(
        report.contains("1 new tests, 0 fail on the old code"),
        "{report}"
    );
}

#[test]
fn one_broken_test_in_a_macro_leaves_the_others() {
    let suite = "macro_rules! suite { ($($t:tt)*) => { $($t)* } }\n";
    let report = check(
        "suite",
        &[(
            "src/lib.rs",
            &format!("{suite}pub fn kept() -> u8 {{ 1 }}\n"),
        )],
        &[(
            "src/lib.rs",
            &format!(
                "{suite}pub fn kept() -> u8 {{ 1 }}
pub fn fresh() -> u8 {{ 2 }}
suite! {{
    #[test]
    fn old_one() {{ assert_eq!(kept(), 1); }}
    #[test]
    fn new_one() {{ assert_eq!(fresh(), 2); }}
}}
"
            ),
        )],
        &[("old_one", "NEVER RED")],
    );
    assert!(
        report.contains("0 fail on the old code, 1 do not compile on it"),
        "{report}"
    );
}

#[test]
fn a_test_in_a_file_with_a_path_attribute_is_found() {
    let report = check(
        "path",
        &[
            ("src/lib.rs", "pub mod calc;\n"),
            (
                "src/calc.rs",
                "pub fn a() -> u8 { 1 }\n#[cfg(test)]\n#[path = \"calc_checks.rs\"]\nmod tests;\n",
            ),
            ("src/calc_checks.rs", "fn helper() {}\n"),
            ("tests/it.rs", "#[path = \"it/values.rs\"]\nmod numbers;\n"),
            ("tests/it/values.rs", "\n"),
        ],
        &[
            (
                "src/calc.rs",
                "pub fn a() -> u8 { 2 }\n#[cfg(test)]\n#[path = \"calc_checks.rs\"]\nmod tests;\n",
            ),
            (
                "src/calc_checks.rs",
                "fn helper() -> u8 { 2 }\n#[test] fn two() { assert_eq!(super::a(), helper()); }\n",
            ),
            (
                "tests/it/values.rs",
                "#[test] fn small() { assert!(demo::calc::a() < 9); }\n",
            ),
        ],
        &[(" a:", "PROVEN"), ("numbers::small", "NEVER RED")],
    );
    assert!(
        report.contains("1 functions to check, 2 tests run; 2 new tests, 1 fail"),
        "{report}"
    );
}

#[test]
fn a_test_that_only_fails_on_a_mix_of_old_and_new_is_no_proof() {
    let lib = |by: u32, more: &str| {
        format!("pub fn write(x: u32) -> u32 {{ x * {by} }}\npub fn read(x: u32) -> u32 {{ x / {by} }}\n{more}")
    };
    let comes_back = "#[test] fn comes_back() { assert_eq!(demo::read(demo::write(8)), 8); }\n";
    let mixed = [(" write:", "MIXED"), (" read:", "MIXED")];
    check(
        "mixed",
        &[("src/lib.rs", &lib(1, ""))],
        &[("src/lib.rs", &lib(2, "")), ("tests/it.rs", comes_back)],
        &mixed,
    );
    // The same with the old code in a build of its own and a test that did not change.
    let report = check(
        "mixed_old",
        &[("src/lib.rs", &lib(1, "")), ("tests/it.rs", comes_back)],
        &[
            ("src/lib.rs", &lib(2, "pub fn extra() {}\n")),
            ("tests/new.rs", "#[test] fn runs() { demo::extra(); }\n"),
        ],
        &mixed,
    );
    assert!(!report.contains("PROVEN"), "{report}");
    // The same with no new test at all.
    let more = lib(2, "pub fn extra() {}\n");
    check(
        "mixed_no_tests",
        &[("src/lib.rs", &lib(1, "")), ("tests/it.rs", comes_back)],
        &[("src/lib.rs", &more)],
        &mixed,
    );
    // With another manifest the old code cannot tell.
    let manifest =
        "[package]\nname = \"demo\"\nversion = \"0.2.0\"\nedition = \"2021\"\n[workspace]\n";
    let report = check(
        "mixed_manifest",
        &[("src/lib.rs", &lib(1, "")), ("tests/it.rs", comes_back)],
        &[("src/lib.rs", &more), ("Cargo.toml", manifest)],
        &[(" write:", "LIKELY"), (" read:", "LIKELY")],
    );
    assert!(!report.contains("PROVEN"), "{report}");
    // Its test runs new code, and would pass on the old one all the same.
    let by_factor = |rest: &str| {
        format!("pub fn write(x: u32) -> u32 {{ x * factor() }}\npub fn read(x: u32) -> u32 {{ x / factor() }}\n{rest}")
    };
    let factor = "pub fn factor() -> u32 { 2 }\n";
    let roundtrip = "#[test] fn comes_back() { assert_eq!(crate::read(crate::write(8)), 8); }\n";
    check(
        "mixed_new_module",
        &[("src/lib.rs", &lib(1, ""))],
        &[
            (
                "src/lib.rs",
                &by_factor(&format!("{factor}#[cfg(test)]\nmod roundtrip;\n")),
            ),
            ("src/roundtrip.rs", roundtrip),
        ],
        &mixed,
    );
    // Product code that the old crate has no module for, so the test has no place there.
    let report = check(
        "mixed_new_place",
        &[("src/lib.rs", &lib(1, ""))],
        &[
            ("src/lib.rs", &by_factor("mod fresh;\nuse fresh::factor;\n")),
            (
                "src/fresh.rs",
                &format!("{factor}#[cfg(test)]\nmod tests {{ {roundtrip} }}\n"),
            ),
        ],
        &[(" write:", "LIKELY"), (" read:", "LIKELY")],
    );
    assert!(!report.contains("PROVEN"), "{report}");
}

#[test]
fn files_that_do_not_parse_do_not_stop_the_old_build() {
    let test = "#[test] fn two() { assert!(demo::a() != 1); }\n";
    check(
        "unparsable",
        &[
            ("src/lib.rs", "pub fn a() -> u8 { 1 }\n"),
            ("src/sample.rs", "fn {\n"),
        ],
        &[
            ("src/lib.rs", "pub fn a() -> u8 { 2 }\npub fn extra() {}\n"),
            ("src/sample.rs", "fn { {\n"),
            ("tests/ui/bad.rs", "fn main( {\n"),
            ("tests/it.rs", test),
        ],
        &[(" a:", "PROVEN"), ("src/sample.rs", "UNCHECKED")],
    );
}

#[test]
fn a_home_inside_the_repository_is_refused_before_anything_is_written() {
    let repo = Repo::new("home_inside");
    repo.write("src/lib.rs", "pub fn a() {}\n");
    repo.write("lock", "mine\n");
    repo.commit();
    let output = Command::new(env!("CARGO_BIN_EXE_redproof"))
        .current_dir(repo.root())
        .args(["--home", "."])
        .output()
        .expect("redproof");
    assert_eq!(output.status.code(), Some(2));
    assert!(
        text(&output).contains("a folder apart"),
        "{}",
        text(&output)
    );
    let lock = std::fs::read_to_string(repo.root().join("lock")).expect("lock");
    assert_eq!(lock, "mine\n");
    assert!(!repo.root().join("scratch").exists());
}

#[test]
fn a_run_with_nothing_to_check_or_that_fails_leaves_no_report() {
    let repo = Repo::new("nothing");
    repo.write("src/lib.rs", "pub fn a() -> u8 { 1 }\n");
    repo.commit();
    let nothing = repo.redproof();
    assert_eq!(nothing.status.code(), Some(2));
    assert!(text(&nothing).contains("nothing changed since"));

    repo.write("src/lib.rs", "pub fn a() -> u8 { 2 }\n");
    let report = text(&repo.redproof());
    assert!(report.contains("only uncommitted changes were checked"));
    let saved = repo.0.join("home/report.txt");
    assert!(saved.exists());

    repo.write("src/lib.rs", "pub fn a() -> u8 { missing }\n");
    assert_eq!(repo.redproof().status.code(), Some(2));
    assert!(!saved.exists());
}

#[test]
fn a_run_that_takes_too_long_still_gives_a_report() {
    let repo = Repo::new("limit");
    repo.write("src/lib.rs", "pub fn a() -> u8 { 1 }\n");
    repo.commit();
    repo.write(
        "src/lib.rs",
        "pub fn a() -> u8 { 2 }\npub(crate) const B: u8 = 1;\n",
    );
    repo.write(
        "tests/it.rs",
        "#[test] fn slow() { std::thread::sleep(std::time::Duration::from_secs(60)); demo::a(); }\n",
    );
    let output = repo.redproof_with(&["--limit", "2"]);
    let report = text(&output);
    assert_eq!(output.status.code(), Some(1), "{report}");
    assert!(line(&report, " a:").starts_with("NO TIME"), "{report}");
    assert!(line(&report, " slow |").starts_with("UNCLEAR"), "{report}");
    assert!(report.contains("raise --limit"), "{report}");
}

#[test]
fn answers_are_saved_while_the_run_goes_on() {
    let repo = Repo::new("saved");
    let lib = |n: u8| format!("pub fn a() -> u8 {{ {n} }}\npub fn b() -> u8 {{ {n} }}\n");
    let slow =
        "#[test] fn slow() { std::thread::sleep(std::time::Duration::from_secs(4)); demo::b(); }\n";
    repo.write("src/lib.rs", &lib(1));
    repo.write("tests/old.rs", slow);
    repo.commit();
    repo.write("src/lib.rs", &lib(2));
    repo.write(
        "tests/new.rs",
        "#[test] fn two() { assert_eq!(demo::a(), 2); }\n",
    );
    let saved = repo.0.join("home/report.txt");
    let (early, last) = std::thread::scope(|s| {
        let run = s.spawn(|| repo.redproof());
        let mut early = String::new();
        while !run.is_finished() && !early.contains(" b:") {
            std::thread::sleep(std::time::Duration::from_millis(50));
            early = std::fs::read_to_string(&saved).unwrap_or_default();
        }
        (early, run.join().expect("run"))
    });
    assert!(line(&early, "UNFINISHED").contains("2 functions"));
    assert!(line(&early, " a:").starts_with("PROVEN"), "{early}");
    let last = text(&last);
    assert!(!last.contains("UNFINISHED"), "{last}");
    assert!(line(&last, " b:").starts_with("UNPROVEN"), "{last}");
}

#[test]
fn two_workspaces_give_one_report() {
    let repo = Repo::new("workspaces");
    let crate_at = |name: &str, more: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{more}")
    };
    let depends = "[dependencies]\ninner = { path = \"vendor/inner\" }\n[workspace]\nexclude = [\"vendor\"]\n";
    repo.write("Cargo.toml", &crate_at("demo", depends));
    repo.write(
        "vendor/inner/Cargo.toml",
        &crate_at("inner", "[workspace]\n"),
    );
    let inner = |n: u8| {
        format!("pub fn by_outer() -> u8 {{ {n} }}\npub fn by_inner() -> u8 {{ {n} }}\npub fn by_none() -> u8 {{ {n} }}\n")
    };
    let outer = |n: u8| format!("pub fn outer() -> u8 {{ inner::by_outer() + {n} }}\n");
    repo.write("vendor/inner/src/lib.rs", &inner(1));
    repo.write("src/lib.rs", &outer(1));
    repo.commit();
    repo.write("vendor/inner/src/lib.rs", &inner(2));
    repo.write("src/lib.rs", &outer(2));
    repo.write(
        "tests/it.rs",
        "#[test] fn four() { assert_eq!(demo::outer(), 4); }\n",
    );
    repo.write(
        "vendor/inner/tests/it.rs",
        "#[test] fn two() { assert_eq!(inner::by_inner(), 2); }\n",
    );

    let alone = text(&repo.redproof_with(&["-p", "demo"]));
    assert!(
        line(&alone, "NOT RUN").contains("add -p inner --cargo-dir vendor/inner: two"),
        "{alone}"
    );
    let apart = line(&alone, "vendor/inner/src/lib.rs |");
    assert!(apart.starts_with("UNCHECKED"), "{alone}");
    assert!(
        apart.contains("add -p inner --cargo-dir vendor/inner for them: by_inner:2, by_none:3"),
        "{alone}"
    );
    assert!(line(&alone, " by_outer:").starts_with("PROVEN"), "{alone}");
    assert!(!alone.contains("UNREACHED"), "{alone}");

    let dirs = ["--cargo-dir", ".", "--cargo-dir", "vendor/inner"];
    let both = [&dirs[..], &["-p", "demo", "-p", "inner"]].concat();
    for options in [&dirs[..], &both] {
        let report = text(&repo.redproof_with(options));
        assert!(
            report.contains("4 functions to check, 2 tests run; 2 new tests, 2 fail"),
            "{report}"
        );
        for name in [" outer:", " by_outer:", " by_inner:"] {
            assert!(line(&report, name).starts_with("PROVEN"), "{report}");
        }
        assert!(
            line(&report, " by_none:").starts_with("UNREACHED"),
            "{report}"
        );
        assert!(!report.contains("NOT RUN"), "{report}");
    }

    let tests = text(&repo.redproof_with(&[&dirs[..], &["--tests-only"]].concat()));
    assert!(
        tests.contains("new tests only; 2 new tests, 2 fail on the old code\n"),
        "{tests}"
    );

    let wrong = repo.redproof_with(&[&dirs[..], &["-p", "demo"]].concat());
    assert_eq!(wrong.status.code(), Some(2));
    assert!(text(&wrong).contains("no -p names a package in the workspace vendor/inner"));
}

#[test]
fn a_new_workspace_crate_does_not_stop_the_old_build() {
    let root = |members: &str, needs: &str| {
        format!("[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{needs}[workspace]\nmembers = [{members}]\n")
    };
    let report = check(
        "crate",
        &[
            ("Cargo.toml", &root("", "")),
            ("src/lib.rs", "pub fn a() -> u8 { 1 }\n"),
        ],
        &[
            (
                "Cargo.toml",
                &root("\"extra\"", "[dependencies]\nextra = { path = \"extra\" }\n"),
            ),
            (
                "extra/Cargo.toml",
                "[package]\nname = \"extra\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "extra/src/lib.rs",
                "pub fn two() -> u8 { 2 }\n#[cfg(test)] mod tests { #[test] fn t() { assert_eq!(super::two(), 2); } }\n",
            ),
            ("src/lib.rs", "pub fn a() -> u8 { extra::two() }\n"),
            ("tests/it.rs", "#[test] fn a_is_two() { assert_eq!(demo::a(), 2); }\n"),
        ],
        &[(" a:", "PROVEN"), ("extra/Cargo.toml", "UNCHECKED")],
    );
    assert!(
        report.contains("2 new tests, 1 fail on the old code, 1 test new files or modules"),
        "{report}"
    );
}
