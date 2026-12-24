# redproof

Does a test go red when the change is taken out? `redproof` answers it for every function a
branch changed, by running the tests, not by reading them.

```
redproof <repo or worktree> --base origin/next
```

It checks the working tree, uncommitted changes included, against the merge base with `--base`.

## Reading the answer

One line for each thing to know, `TAG subject | note`:

- `PROVEN`: these tests fail when this function alone gets its old body back.
- `UNPROVEN`: tests run it and all pass without the change. Right for a refactor or a
  speed-up. Otherwise a test is missing.
- `UNREACHED`: no test runs it.
- `NEW`: the function did not exist. Says how many of the tests it had to run go through it.
- `TIMEOUT`: without the change the test does not finish. An endless loop that was fixed, or
  only slower old code: read it.
- `NEVER RED`: a new or changed test that passes on the old code. Right for a guard of
  behaviour that stays. Otherwise it proves nothing.
- `UNCHECKED`: this change could not be taken out alone. The new tests are then also run on
  the whole old code, so `NEVER RED` still holds.
- `UNCLEAR`: the old code does not build next to the new tests, so the answer for this new
  test only covers the changes that are not `UNCHECKED`. `NO BUILD` says why.
- `NOT RUN`: a new test that is ignored or outside the tested packages.
- `BROKEN`: a test that is new or runs a changed function fails with the change in place.

`(with x, y)` after a function: those changes went back together with it.

The exit code is 0 when every line is `PROVEN` or `NEW`, 1 when some line needs a look and 2
when there is no report, with the reason on stderr.

## Options that matter

- `-p <package>`: the tests to run. By default, those of the packages the diff touches. Tests
  of dependents count only when named.
- `--cargo-dir <folder>`: the Cargo workspace, when it is not at the root of the repository.
- `-j`, `--test-threads`: cores for the build and tests at the same time.
- `--home <folder>`: where it builds. By default one folder in the user cache for all the
  worktrees of a repository. Runs in the same folder wait for each other.
- `--timings`: where the time went.

## How it works

1. Copies the working tree to its own folder. The repository, its index and its objects are
   never written.
2. Writes each changed function with both bodies and a switch. Old constants, imports and
   free functions the old body needs go inside it. An old body that does not compile there is
   dropped and reported.
3. Builds the tests once, runs each in its own process and notes which changes it runs.
4. For each change, runs only the tests that reach it, with that switch off: the new tests
   first, and the rest only if some change is still not proven. A failure counts after the test passes with the change and fails without it twice more, alone.
5. If something was `UNCHECKED`, or a new test calls new code and still passes, builds the old code with the new tests, as a revert by hand.

## Limits

- `PROVEN` means that a test notices this change. The old body runs next to the other new
  code, so the failure need not be the bug of the issue.
- Doctests are not run. Property tests run with one fixed seed.
- Changes inside macro calls, in build scripts and in files that are not Rust are `UNCHECKED`.
- Code that no test build compiles, such as another platform's, is `UNREACHED`.
