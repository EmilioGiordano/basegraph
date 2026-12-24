# redproof

Does a test go red when the change is taken out? `redproof` answers it for every function a
branch changed, by running the tests, not by reading them.

Install it from the root of this repository, and again after each change to it:

```
cargo install --path . --bin redproof
```

Then, from any folder of a Rust project under git:

```
redproof --tests-only   # while writing tests: does each new one fail on the old code?
redproof --quick        # at the end: does some changed function lack a test?
redproof                # the same, with the tests that were there before too
```

It checks the working tree, uncommitted changes included, against where the branch left the main
one. For another start, name it: `--base origin/next`. Another folder goes first:
`redproof ../other-worktree --quick`.

## Reading the answer

The first line counts the new tests, the functions that no test notices and the changes that got
no check. New tests that `test new files or modules` run new code from a place the old code does
not have, so they could not be tried on it.

Then one line for each thing to know, `TAG subject | note`, with functions as `name:line`. The
functions without a test come first and what is proven last. `UNCHECKED`, `NO TIME`, `NOT RUN` and `NOT TRIED` list
several in a line.

- `PROVEN`: this test fails when this function alone gets its old body back, and it
  fails on the whole old code too, or uses something the old code does not have. Others may too.
- `LIKELY`: the same, but this test could not be tried on the whole old code, for the reason
  given. It may be a `MIXED`.
- `MIXED`: this test fails when this function alone goes back, but passes on the whole old
  code. Old and new code do not fit together, and that is all it shows.
- `UNPROVEN`: tests run it and all pass without the change. Right for a refactor or a
  speed-up. Otherwise a test is missing.
- `UNREACHED`: no test of its package runs it. When the tests of its package did not run, it is
  `UNCHECKED`, with the options to add.
- `NEW`: how many functions did not exist and are run by tests. That is all it says of them.
- `TIMEOUT`: without the change the test does not finish. An endless loop that was fixed, or
  only slower old code: read it.
- `NOT TRIED`, only with `--tests-only`: new tests in files or modules that the old code does not
  have. Nothing is known of them.
- `NEVER RED`: a new or changed test that passes on the old code. Right for a guard of
  behaviour that stays. Otherwise it proves nothing.
- `UNCHECKED`: no verdict on this change, for the reason given: no switch takes it out
  everywhere, and then only the run on the whole old code covers it, or the tests of its package
  did not run.
- `UNCLEAR`: the old code cannot judge this new test, for the reason given. `NO BUILD` says why
  the old code does not build next to the new tests.
- `FLAKY`: a new test that fails on some runs with the change in place.
- `NOT RUN`: new tests that did not run, by file, with the options to add for them.
- `NO TIME`: `--limit` was over before the answer. New tests say it as `UNCLEAR`.
- `BROKEN`: a test that is new or runs a changed function fails with the change in place.

`(with x, y)` after a function: those changes went back together with it.

The exit code is 0 when every line is `PROVEN` or `NEW`, 1 when some line needs a look and 2
when there is no report, with the reason on stderr.

## Options that matter

- `-p <package>`: the tests to run. By default, those of the packages the diff touches. Tests
  of dependents count only when named.
- `--quick`: builds and runs only the new and changed tests. For a fix with its tests, in a
  package whose other tests are slow or many.
- `--tests-only`: only whether each new test fails on the old code, with one build instead of
  two. For the time when the tests are being written. It takes for granted that they pass with
  the change, and does not say which functions lack a test: run `--quick` for that at the end.
- `--limit <seconds>`: time for running tests in each workspace, 600 by default. Builds come
  on top. What has no answer by then is reported as such.
- `--cargo-dir <folder>`: the Cargo workspace, from the top of the repository. By default, the
  one that holds the folder where it runs.
  For a change over several, name each one, `--cargo-dir . --cargo-dir vendor/x`: they run one
  after the other and give one report, with the best answer for each function.
- `-j`, `--test-threads`: cores for the build and tests at the same time.
- `--home <folder>`: where it builds, as a path without `..`. By default one folder in the user cache for all the
  worktrees of a repository. Runs in the same folder wait for each other.
- `--timings`: where the time went.

## When it is stopped

Answers are saved as they come in `<home>/report.txt`, which stderr names at the start. It says
`UNFINISHED` until the run ends, and a `PROVEN` in it was not tried on the old code yet.

## How it works

1. Copies the working tree to its own folder. The repository, its index and its objects are
   never written.
2. Writes each changed function with both bodies and a switch. Old constants, imports and
   free functions the old body needs go inside it. An old body that does not compile there is
   dropped and reported.
3. Builds the tests once, runs each in its own process and notes which changes it runs.
4. For each change, runs only the tests that reach it, with that switch off: the new tests
   first, and the rest only if some change is still not proven. A failure counts after five
   more runs of the test alone: two with the change, two without it, one with it.
5. Unless the diff only changes bodies of functions, also builds the whole old code with the
   new tests, as a revert by hand would leave it. That run decides about the new tests.

## Limits

- `PROVEN` means that a test notices this change. The old body runs next to the other new
  code, so the failure need not be the bug of the issue.
- A clean report does not mean well tested. It takes this change out and nothing else, so it
  cannot tell that no test joins two features, such as two branches that were tested alone.
- With `--quick` and `--tests-only`, a test that runs an example of the package by its path may
  find none or an old one, and a file that one test program declares with `mod` and another
  through a macro runs only in the first.
- Doctests are not run. Property tests run with one fixed seed.
- A test that fails at random can still count as red on the old code: it takes two passes with
  the change and three failures without it.
- Changes inside macro calls, in build scripts and in files that are not Rust are `UNCHECKED`.
- No line for changed test helpers and fixtures, `.md` files, files with a leading dot and
  saved seeds of property tests.
- A change of `pub` alone gets no line.
- When it is killed, its children live on. Stop by hand the `cargo` or the test executable
  that has `<home>/target` in its path or command line, or that has the dead process as parent.
- Code that no test build compiles, such as another platform's, is `UNREACHED`.
