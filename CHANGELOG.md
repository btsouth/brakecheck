# Changelog

All notable changes to `brakecheck` are documented here.

## [0.9.2] - 2026-12-05

- The GitHub Action uses the name **Brakecheck Test Quality** for its Marketplace listing. Existing workflow references to `btsouth/brakecheck` continue to work.

## [0.9.1] - 2026-12-05

- PR reports show the configured mutation threshold and reflect the score gate result, including a score exactly at the threshold. Cached reports identify themselves.
- The terminal summary distinguishes uncovered mutants from executed tests when explaining the score. `accept --help` covers audit findings and surviving mutants.

## [0.9.0] - 2026-12-05

### Trustworthy mutation scores

- A timeout earns no kill credit. One kill and one timeout now score 50%. JSON and MCP reports list timeouts in `timed_out_mutants`, and `killed_mutants` contains only kills. The mutation score and `--fail-under` use the new count.
- With one worker, Brakecheck rechecks kills that follow a failed or timed-out run, including when it needs to rerun a custom `--cmd` in full. A timeout during a single-test recheck stays a timeout in the report.
- A failed run preserves the existing `-o` file. Report writes replace a regular file only after the full write succeeds. Symlink destinations are refused. Scripts should check the exit code before reading it. The GitHub Action publishes reports only from commands that return 0 or 1.
- JavaScript and TypeScript audit no longer treat application calls named `ok`, `equal`, or `fail` as assertions just because of their names.

### Accept an audit finding with a reason
Some tests the audit flags are fine, such as a Go helper process, a test that a call does not raise, or an exact interaction check. After reading one, you can now accept that finding in `.brakecheck-accept.toml` instead of living with the warning:

```bash
brakecheck accept --finding <key> --reason "..."
```

The key is shown next to each acceptable finding (`zero-assertions`, `weak-assertions-only`, `tautological-assertion`, `mock-call-only`, `self-mock`, `swallowed-error`). The command writes an `[[accept_finding]]` entry with the key, kind, file, test and reason. An unknown key fails with exit 2 and writes nothing. Tampering findings cannot be accepted.

- Accepted findings leave `findings`, the counts, the health score and the gates. `brakecheck audit` prints how many were accepted (`--all` lists them) and its JSON has the new fields `accepted_count`, `accepted_findings` and `unused_accepts` (entries that matched nothing).
- Findings that can be accepted carry a new `key` field in JSON, terminal and Markdown reports. The key is tied to the reviewed declaration. Editing the test leaves the old exception unused, and indistinguishable findings have no acceptance key.
- A diff run flags a newly added `[[accept_finding]]` entry as `suppression-added`, including when an accept file is moved to the repository root and becomes active. Staged and committed audits read tests and exceptions from the same Git snapshot. Diff reports list accepted findings for touched tests in `accepted_findings` and in the terminal and Markdown reports. `accepted_count` still counts mutants only.
- `brakecheck accept <key>` for mutants and `[[accept]]` entries work as before. brakecheck 0.8.0 and older ignore the new table.

## [0.8.0] - 2026-12-04

### Breaking: the JSON report only says what happened
Mutant keys, verdicts, `killed_mutants`, `hollow_findings` and exit codes are unchanged apart from the three gate changes below. What a script reading `--format json` (or the `verify_diff_tests` MCP tool) should change:

- **`score_pct` can be `null`.** It is `null` whenever nothing was tested: a dry run, a diff with no candidates, or a run where every mutant was unviable or not run. It used to be `100.0` or `0.0` there. Check for `null` before comparing it with a number.
- **Dry runs list mutants only in `candidates`.** `survivors` is now empty on `--dry-run`, and `tested`, `killed`, `survived_count` and `uncovered_count` are 0. Read the planned keys from `candidates[].key` (there since 0.6.0) instead of `survivors[].key`.
- **Mutants that were never run moved to the new `not_run` array**, counted by the new `not_run_count`. These are the rows with `ran: false` (the test command tests another tree, or the file is reached through a linked folder). They are no longer in `survivors`, `tested`, `survived_count` or `uncovered_count`. In `not_run` their `status` is `"not_run"`, `covered` is `null`, and `hint` says they were not run instead of suggesting a test. Read `not_run` (or `warnings`) to find them.
- **The score counts only mutants that ran.** A run with 1 killed, 1 survived and 1 not run scored 33.3% and now scores 50.0%, in JSON, the terminal and Markdown. A `--fail-under` gate can pass where it failed before because of this.
- **`--fail-under` fails when nothing was tested.** Before, a run where every mutant was not run scored 0.0% and `--fail-under 0` passed it.
- **`--fail-under` fails when unviable and not run mutants together outnumber the tested ones**, whatever the score. This was already the rule for unviable mutants alone. For example 1 killed, 2 unviable and 3 not run used to pass `--fail-under 20` and now fails, with a warning that names both counts.

Smaller things a script may notice:

- `not_run` and `not_run_count` are always present (empty and 0 when every mutant ran).
- The `runner` text uses plain plurals (`vitest related (1 file)`), and `diff_range` for `--files` reads `N explicit files`.
- The warning for a run with more unviable and not run mutants than tested ones has new wording.
- Markdown: a dry run has the badge `DRY-RUN`, and the summary line says `N hollow/tampering issues` without `(s)`.

The GitHub Action's inline review comments read `survivors`, so they no longer comment on dry run candidates or on mutants that were not run. SARIF and `--github-annotations` output had the same rows and drop them too.

### Smaller fixes
- **`-o` after a failed run.** When a run fails once its tests have started (for example a failing baseline, exit 2), brakecheck now removes the report an earlier run left at the `-o` path and says so on stderr, so a script that ignores the exit code cannot read stale results. A directory or symlink at that path is left alone. So is the file when the run never got as far as running tests: a usage or config error, a bad range, an `--only` key that matches nothing, or a lock held by another run. Whatever regular file is at the `-o` path is removed, as a passing run would have overwritten it.
- **Text reports for runs with no score.** The terminal, Markdown and gate lines say that nothing was tested instead of showing `0.0%` or `100%`. A dry run in Markdown says it was a dry run and lists the planned mutants, with no killed or survived line.
- **A pytest collection error shows the error.** The first failure line of a failing baseline gave the temp copy's `File "/tmp/..."` line for a syntax error. It now gives the error itself with a repo path, such as `SyntaxError: '(' was never closed (tests/test_core.py:4)`.
- **`--files benches`** on a top level `benches/` folder said it had 0 supported source files. It now says the folder's source files are skipped by the default ignore list and points to `--no-default-ignore`.
- **Plain plurals** in the summary lines of the terminal and Markdown reports ("1 issue", "2 test files") and in runner labels (`vitest related (1 file)`). Warning texts and audit finding details still say `mutant(s)` and `assertion(s)`. A runner shared by several groups, as with `--in-place`, is named once instead of `vitest related (1 file) + vitest related (1 file)`. Scripts that match on the `runner` text need a look.
- **A run where every mutant was unviable** no longer prints `baseline 0ms`.
- **A failing baseline that printed nothing** (a Go `TestMain` that exits) says so instead of ending the message on an empty line.

### Windows and the Rust audit
- **Rust `audit`: a test helper named through `super::` or `crate::` is followed.** A test in `mod tests` that calls `super::helpers::check(..)`, or `crate::helpers::check(..)` in a crate root (`src/lib.rs`, `src/main.rs` or a file directly in `tests/`), is no longer reported as assertion free when `helpers` is a `#[cfg(test)] mod helpers;` file whose `check` contains an assertion. A helper with no assertion, one of the same name in another module, and `super::` from a deeper `mod` are still reported. A module file marked only from the inside with `#![cfg(test)]` is not treated as test code.
- **Windows: isolated copies work for repos with `node_modules`, `.venv` or `venv`.** These repos now run in isolated copies, with more than one worker where the repo is small enough for that, instead of always falling back to in place with one. A junction inside the repo that points somewhere else is now recreated in the copy; before it was left out. If a link cannot be made or followed the run still falls back to in place and the note says why.
- **README: how long a run takes.** The intro no longer says a mutation run takes seconds. A new section gives the rule of thumb (about one test run for each surviving mutant) and two measured runs.
- Isolated copies in the temp folder are now named `brakecheck-...`, so one left behind by a killed run can be recognised. A file whose real location cannot be worked out is treated as outside the copy and its mutants are not run.

## [0.7.1] - 2026-12-04

### Output fixes
- **The "not run" heading gave the wrong reason.** In 0.7.0 the terminal and Markdown reports said the test command had passed with the files made unparseable for every mutant that was not run. For a changed file under `node_modules`, `.venv` or `venv` that was not the reason. The heading now points at the warnings, which say why.
- **A cached run shows the workers that produced it.** It used to print the worker count of the new invocation, so an in place run that used 1 worker read as several once it came from the cache. Results cached by 0.7.0 keep the old count until they are run again.
- **"1 candidate"** where the summary said "1 candidates".

## [0.7.0] - 2026-12-04

### More kills that were not real
- **A recheck could be fooled by the recheck before it.** Confirming a kill makes its test fail on purpose, and that failure can leave something behind (a lock, a file). The next recheck trusted an earlier clean pass of the same test and could confirm a kill that the leftover caused, with `confirmed: true`. This was in 0.6.0. Every rerun that confirms a kill now comes directly after a clean run of the same test or command that passed.
- **One worker is rechecked too.** With `-j 1`, a kill that follows a failed or timed out run is now rerun alone, where the runner can run a single test (pytest, unittest, Go, Rust, vitest, jest). A leftover that broke exactly the next run used to be counted as a kill there. With a custom `--cmd` it still is, and a timeout that follows a failed run is not rechecked.
- **A broken baseline is no longer blamed on the mutants.** When the tests fail with every mutant switched off and the search for mutants that break the build ends up blaming all of them, brakecheck used to report every mutant as unviable and exit 0. It now runs the tests clean again, and if they fail twice it stops with `baseline tests failed before mutating` and exits 2. Mutants that really do not compile are reported as before.
- **Files under linked dependency folders are never written to.** In the isolated copy `node_modules`, `.venv` and `venv` are links to the real folders, so a changed file under one of them (a vendored or editable package) was instrumented in your real tree. Those mutants are now not run: they are listed as survivors with `ran: false` and a warning, so a `--fail-under` gate sees them as untested. `--in-place` still tests them.
- **Mutants that did not run say so.** When a `--cmd` tests another tree, the terminal and Markdown reports now say `not run` where they used to list the mutants as tested survivors. In JSON those rows keep their place and gain `ran: false`, and `tested` and `score_pct` still count them as in 0.6.0, so the JSON counts differ from the terminal summary for such a run.

### What changes in your results
- **Rechecks are cheaper for vitest, jest and unittest, and can cost one more run elsewhere.** The recheck now reruns only the failing test for these runners, as it already did for pytest, Go and Rust, where 0.6.0 reran the whole command. A recheck is up to two extra runs per kill: the test without the mutant, then with it. With a custom `--cmd` both are whole command runs. Measured against 0.6.0 on public repos: a pytest suite that takes 6 seconds per run went from about 43 to about 52 seconds with four workers and 13 kills, small Rust and Go suites took up to a second longer with one worker, and the other runs took the same time.
- **The first run after upgrading does not use the cache.** The cache key changed. It now looks through `env`, `timeout`, `nice` and `sh -c` to find the script a `--cmd` runs, and isolated and `--in-place` runs no longer share an entry.
- **Fewer false alarms from `audit`.** Python: `try: ... except SomeError: pass` followed by a real assertion in the same test is no longer a swallowed error. Bare and broad handlers, a handler that catches `AssertionError`, and a block followed only by an always true assert are still reported. Rust: an integration test in a `tests/` file whose assertions are in a helper from a `mod name;` file beside it (the usual `mod common;`) is no longer assertion free. A test in a `src/` file that calls a helper in another module is still reported. TS/JS: `expect(screen.getByText(...)).toBeTruthy()` and `expect(await screen.findByText(...)).toBeTruthy()` are no longer weak when `screen` or `within` come from Testing Library, because those lookups throw when nothing matches. `queryBy*` and a `findBy*` without `await` are still reported. Known limit: a tolerated error followed by an unrelated real assert is not reported any more.
- **Benchmark files are not mutated.** `*.bench.{ts,tsx,js,jsx,mjs}`, `bench_*.py`, `*_bench.py` and Rust files under a `benches/` folder are skipped like test files, so a diff that touches them has fewer candidates and survivors. The summary and the new JSON field `benchmark_files_skipped` count them. A benchmark file named with `--files` is still mutated. A top level `benches/` folder was already skipped before.
- **Go metric updates rank `low`.** `.Inc()`, `.Observe(...)` and calls chained on `.WithLabelValues(...)` in a file that imports the Prometheus client.
- **New JSON fields.** `ran` (false on mutants that were not run), `benchmark_files_skipped`, and `failed_test_file` on vitest and jest kills. `cache_hit` is now always present, where it used to be left out when false. `confirmed` can now appear on kills from `-j 1` runs. On kill rows `hint` describes the mutation and no longer says the tests passed, and `nearest_test` is the failing test's file when the test id names one. No field was renamed or removed, and mutant keys do not change.
- **Go: the search for mutants that break the build uses every worker.** It used to run one test run at a time whatever `-j` said. Rust and `--in-place` are unchanged.
- **Clearer failures.** A `--baseline-timeout-secs` below 5 says it was raised to the 5 second minimum. A Python baseline that fails on a missing module points to the `python` setting when none is set, and a pytest collection error gets a first failure line. A cached run with `-o` says on stderr that the report came from the cache.
- **`audit` outside a git repo** skips `.tox` and `site-packages`.
- **Terminal text.** Aligned severity rows, "1 worker", "N candidates", and plain punctuation in hints. Scripts that match on hint text need a look.
- **A correction to the 0.6.0 notes.** They listed `close` calls in a Go `defer` among the mutants that became `low`. Go `defer` statements are not mutated at all, and neither are Go log calls, so nothing changed for them.

## [0.6.0] - 2026-12-03

### A mutant could be reported as caught when no test failed because of it
- **Kills from parallel runs are rechecked alone.** By default, and with any `-j` above 1, several copies of the suite run at once. If they collided on something outside the repo (a port, a database, a fixed temp path), or a timing sensitive test failed under load, that failure was counted as a kill for whichever mutant was active, and a real gap looked covered. Every kill seen in a parallel run now has to fail again with nothing else running. A mutant that passes alone is a survivor with `unreproduced_failure`, and the report warns that the suite is not safe to run in parallel. On such suites the score drops to its true value.
- **A suite that breaks itself stops the run.** A failed or timed out run can leave something behind (a lock, a file, a database row) that fails every run after it, with any `-j`. Those failures were counted as kills. After the mutants have run, the tests now run once more with every mutant switched off. If they fail, brakecheck exits 2 with `baseline tests failed after the mutants ran` and prints no report. Make the tests clean up when they fail.
- **A `--cmd` that tests another tree is caught.** A script that changes directory, or runs an installed copy, tested unmutated code, so every mutant survived and the report read as a test gap. In the isolated copy brakecheck now checks that the command really loads the changed files. If it does not, the mutants are reported with `covered: false` and a warning, and are not run. With `--in-place` you get a warning only.
- **Editing the `--cmd` script no longer replays old results.** The result cache now takes the content of the scripts the command runs into account.

### What changes in your results
- **Parallel runs cost more.** The recheck is one extra test run per kill (the failing test alone for pytest, Go and Rust, the whole command for other runners), and there is one more run at the end whenever something was killed. Parallel is the default, so most runs take longer than before. With a custom `--cmd` or a JS runner, `-j N` can be slower than `-j 1` when most mutants die. `-j 1` skips the recheck.
- **A new impact level, `low`.** Deleted `sleep`, log and metrics calls, `close` calls in a Go `defer` or a `finally` block, and `return None` for a bool in Python were `critical` and crowded out mutants that matter. They are now `low` and sorted last. With `--max-mutants` they are also picked last, so a capped run can test a different sample than before and number its mutants differently. Mutant keys do not change. A surviving `low` mutant is a note in SARIF and a warning in GitHub annotations, no longer an error.
- **Fewer false alarms from `audit` in Python.** A test whose point is that a call does not raise is now medium, no longer high, when its name says so or when its only call is one a sibling test asserts raises. Tests that assert through an expected exception (a `try` that ends in `raise AssertionError` with a specific `except`, or awaiting a task the test just cancelled) are no longer reported as swallowed errors.
- **New JSON fields.** `killed_mutants` lists every kill with `failed_test` and `failure_line`, and `confirmed` for parallel runs. `selection` says how a capped sample was picked. A dry run adds `candidates`. `covered` and `nearest_test` are now always present on survivors and are `null` when unknown, where they used to be left out. No existing field was renamed or removed.
- **`nearest_test` is filled more often.** It also finds a test file in the same package whose name matches the source file.
- **Failures say more.** A failing baseline names the first failing test and its first failure line. A baseline that is too slow says which limit it exceeded and names `--baseline-timeout-secs`, after two runs where it used to take three.
- **Long runs are no longer silent.** Progress goes to stderr in logs too, at most one line every 30 seconds, and the output says how a capped sample was picked. When some mutants break the build, brakecheck says that it is searching for them one test run at a time. That search ignores `-j` and used to look like a hung run.
- **Vitest suites that failed only in the isolated copy.** Vite refuses files reached through the linked `node_modules` (`Denied ID`). When the baseline fails that way, brakecheck runs it again with a config that allows them and says so in the report.

### New options
- **`--include` and `--exclude`** limit which changed files a diff run mutates, for example `--include src/core`. Changed tests are still audited wherever they are.
- **`python` in `.brakecheck.toml`** names the interpreter for Python tests, for a venv that lives outside the repo.

## [0.5.0] - 2026-11-29

### Fixes and new checks
- **In-place runs use an OS file lock:** the kernel drops the lock when a run exits or is killed, so a leftover `.brakecheck/lock` never blocks the next run and a reused pid no longer matters. On a filesystem without file locks brakecheck warns and uses a pid file, `.brakecheck/lock.pid`, which `brakecheck recover` clears. Building from source now needs Rust 1.89.
- **A killed run is recovered before the next one reads the diff:** an in-place run killed with SIGKILL used to leave instrumented files that the next run read as source, and it could panic on them. Every run, `audit` included, now restores them first. If you edited such a file since, the run stops and says how to restore the backup or keep your edit.
- **Constant skips in Go and Python:** a skip behind a guard that is always true, such as `if true { t.Skip() }`, `if True: pytest.skip()` or `@unittest.skipIf(True, ...)`, is reported as an unconditional skip.
- **TypeScript assertions and skips:** `expect(x)` with no matcher, and an uncalled chain such as `expect(x).toBe;` on its own line, no longer count as assertions. A skip whose condition is a constant, such as `test.fixme(true, ...)`, is reported. An `expect` defined in the file or imported from a library that is not Jest style is left alone.
- **TypeScript `||` flips:** the `||` to `&&` flip is applied in conditions and boolean returns but not to value defaults (`name || 'anon'`) or narrowing checks (`!user || !user.active`).
- **Quoted file names:** paths that git quotes in a diff (non ASCII names, tabs, quotes) are decoded, so those files are mutated and checked.
- **Moving the config away:** renaming the root `.brakecheck.toml` is reported as a weakened config.

## [0.4.1] - 2026-11-28

### Real-World Audit Accuracy & Helper Resolution
- **Multi-hop and imported assertion helpers:** Same-file assertion helper resolution now iterates to a true fixed point across Rust (scoped to test files and `#[cfg(test)]` free functions without matching `impl` methods), TypeScript/JavaScript, and Python (bare and `self.` calls only, avoiding module-method collisions). TS/JS also recognizes imported bare `expect*` / `assert*` camelCase helpers (such as `expectNoAccessibilityViolations(...)`, excluding `expectTypeOf`/`assertType` and never bypassing empty same-file helpers).
- **Go subprocess helpers & loop-fallback skips:** Recognizes standard Go `os.Getenv` early-return guard + `os.Exit` subprocess helpers via AST so they are not flagged as assertion-free, and treats `t.Skip*` reached after an earlier test-body `return` (ignoring closures/`defer`) as conditional rather than an unconditional HIGH skip.
- **Documented opt-in Rust `#[ignore = "reason"]` & Vitest `it.fails`:** In whole-repo `audit`, bare `#[ignore]` (including `#[ignore /* ... */]`) and `#[cfg(any())]` stay HIGH, while documented `#[ignore = "reason"]` benchmarks/manual tests and strict-xfail `it.fails`/`test.fails`/`test.fail` are reported at LOW severity. Newly added `#[ignore...]` and `@pytest.mark.xfail` in PR diffs remain HIGH tampering findings. Inline `#[cfg(test)]` Rust test lines are now included in `test_lines`.
- **Commented fallback `catch` blocks:** In TS/JS tests that already contain strong assertions, an intentionally commented empty `catch { /* ... */ }` whose paired `try` block contains no assertions is no longer flagged as a swallowed error (swallowed assertions inside `try`, uncommented `catch {}`, and assertion-free `catch` blocks remain HIGH).
- **Additional `self-mock` layouts, mixed `audit` paths & diff skip parity:** Detects TS/JS self-mocks across `tests/unit/foo.test.ts -> ../../src/foo` and monorepo package `packages/a/tests/foo.test.ts -> ../src/foo`; validates every individual path/glob passed to `brakecheck audit` so mixed valid + unmatched globs fail cleanly; and aligns diff-mode skip detection with `audit` for non-constant Python `skipif`/`skipIf` and `it.todo` while still catching constant-true `skipif(True)` and newly added `xfail` / `#[ignore = "..."]`.

## [0.4.0] - 2026-11-28

### Whole-Repo Test Audit & Subsystem Sweeps
- **Sub-second whole-repo static audit (`brakecheck audit`):** Scan an entire repository (or specific paths/globs like `brakecheck audit src/auth/`) in parallel with zero test execution and zero dependency installation. Computes a test health score, counts files/tests/lines across TS/JS, Python, Go, and Rust (including inline `#[cfg(test)]` modules), and catches assertion-free tests, weak-only assertions, tautologies, mock-only assertions, self-mocking tests, swallowed errors, skipped/ignored/focused tests, and optional suppression inventories (`--include-suppressions`). Supports terminal, JSON, Markdown, SARIF, and GitHub Actions annotation outputs plus `--fail-under` and `--fail-on-hollow` gates.
- **Directory and glob support for `--files`:** Run targeted mutation testing on whole subsystems without a git diff (e.g. `brakecheck --files src/auth/` or `brakecheck --files "src/billing/**/*.ts"`), automatically respecting `.brakecheck.toml` ignore rules and default exclusions.
- **MCP `audit_tests` whole-repo support:** Coding agents can now pass `all: true` or `paths: [...]` to `audit_tests` to audit an entire codebase or subsystem before refactoring.

### Self-Mock Detection, Accepted Survivors & PR Review Comments
- **Self-mocking test detection (`self-mock`):** Flags JS/TS tests that mock their own module under test (`vi.mock('./auth')` / `jest.mock('./auth')` / `mock.module('./auth')` in `auth.test.ts` without `importOriginal` or `requireActual`) and Python tests that patch the exact function named in `test_<fn>` (while leaving idiomatic dependency patching like `@patch('pkg.mod.send_email')` unflagged).
- **Documented survivor acceptance (`brakecheck accept`):** Accept genuinely equivalent or intentional surviving mutants in `.brakecheck-accept.toml` with a required `--reason`, skipping them from future runs without scattering ignore comments across source files. Additions to `.brakecheck-accept.toml` are surfaced in PR diff audits so reviewers can verify every exception.
- **Optional inline PR review comments in GitHub Action:** Enable `review-comments: "true"` in `btsouth/brakecheck@v1` to post deduplicated inline diff review comments on surviving lines (capped at 10 per PR) alongside the summary comment and annotations.

### Runner & Accuracy Improvements
- **JS/TS `package.json` `scripts.test` awareness:** Preserves leading `KEY=VAL` environment variables (including `cross-env`) and `--config`/`-c`/`--project`/`--root`/`--environment` flags when invoking `vp`, `vitest`, or `jest` directly, and defers to `pnpm test` / `npm test` when `scripts.test` uses shell chaining (`&&`, `;`, `|`) or a custom wrapper script (pass `--cmd` to target only the unit runner when `scripts.test` also runs lint or build steps).
- **Full Cargo rustflags resolution:** Expands `.cargo/config.toml` support to `[target.'cfg(...)']` expressions (evaluated against `rustc --print cfg`), `CARGO_BUILD_RUSTFLAGS`, `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`, and ancestor configs above the repo root.
- **Context-aware `vite.config.*` test exclusion checks:** Flags `exclude:` inside `test: { ... }` blocks while keeping `optimizeDeps: { exclude: [...] }` and non-test blocks clean.
- **Signal-safe baseline probe temp files:** Registers the baseline `__BC_PROBE` temp file with the `SIGINT`/`SIGTERM` cleanup handler so interrupted runs leave zero files behind.

## [0.3.0] - 2026-11-28

### Trustworthy Scores & Isolation
- **Isolated per-worker shadow workspaces by default:** Each parallel worker runs in its own isolated shadow copy (cleaned up on normal exit and SIGINT/SIGTERM; Windows uses directory junctions for `node_modules`/`.venv` with automatic fallback, and JS workspace monorepos automatically use atomic in-place mode; `--in-place` is opt-in). Fixes false kills caused by concurrent tests colliding on shared temp dirs, SQLite files, or snapshots, and keeps source files untouched in normal and MCP runs (Rust reuses an existing `target/` build cache when present).
- **Baseline reached-probe across all 4 languages:** The baseline run now records which mutant sites actually execute via `__BC_PROBE`. When a file has at least one reached site, unreached sites in that file are marked `not covered` and skipped without spawning extra test runs, while covered survivors are labeled `covered, unasserted`. If 0 sites are reached and every mutant survives, a clear warning surfaces broken activation (e.g. unbridged browser or edge runtimes).
- **Rust `deny(warnings)`, `.cargo/config.toml`, and Cargo env support:** Instrumented Rust builds merge existing env or `.cargo/config.toml` rustflags with `--cap-lints=warn`, preventing `#![deny(warnings)]` or `RUSTFLAGS=-D warnings` from quarantining valid mutants without dropping project `--cfg` flags. Prebuilt Rust test binaries receive per-package `CARGO_MANIFEST_DIR`, `CARGO_PKG_NAME`, and `CARGO_BIN_EXE_*`, support `--workspace` under `--all-tests`, and respect `harness = false` targets.
- **Unviable ratio gate:** When more than half of candidate mutants are quarantined as unviable, `--fail-under` now fails instead of reporting a misleading pass on the tiny remaining subset.
- **TypeScript `@ts-nocheck` instrumentation:** Instrumented TS/TSX files prepend `// @ts-nocheck` and keep `(undefined as any)` on return corruptions so strict narrowing and importing callers under `ts-jest` / `tsc` stay viable.

### Tampering & Hollow-Test Accuracy
- **Closed tampering bypasses:** Unified suppression matching so hyphen forms (`brakecheck-ignore`, `brakecheck-ignore-file`, `mutants::skip`) are flagged identically to colon forms. Added `harness-tampering` detection when diffs inspect `__BC_M` / `__BC_PROBE` (exempting only tight `addInitScript` browser bridge assignments). Untracked files are now audited for skips, suppressions, and tampering. Added detection for `xdescribe`, `it.concurrent.skip`, `pytestmark`, `SkipTest`, `b.Skip`/`tb.Skip`, `#[cfg(any())]`, and test-runner config weakening (`vitest`/`jest`/`playwright`/`pytest`/`Cargo.toml` test sections).
- **Smarter hollow-test audit:** Added same-file assertion helper tracking across TS/JS, Python, and Rust, plus Go helper delegation (`check(t, ...)`). Added support for Deno `assertEquals`, Node `strictEqual`, `sinon.assert.*`, `fc.assert`, specific `toThrow(Error)`, Python `assert_*` imports, Go testify suite methods (`s.Zero`, `s.ElementsMatch`, `s.T().Fatalf`, etc.), and Rust `expect!`/`check!`/`trybuild`. Fixed the Python `except` `"password"` substring false positive, caught `.resolves.toBeDefined()`, and added `tautological-assertion` detection (`expect(true).toBe(true)`, `assert 1 == 1`).

### Deeper Mutations & Agent Workflow
- **Proper nested span-tree schemata:** Inner boundary flips now coexist cleanly with outer logic flips (e.g. `if (a >= b && c < d)` tests both boundaries and the boolean operator). Added idiomatic Rust tail-expression returns, `Ok(...)` flips, and `?`/`.await` call deletions; TS/JS concise arrow-expression returns; Python `is`/`is not` and unary `not` flips; and Go `if` initializer-safe branching.
- **Default exclusions, segment-aware globs & platform awareness:** Skips config files (`*.config.*`), `conftest.py`, `build.rs`, `benches/`, `examples/`, `migrations/`, `scripts/`, generated files, Python `if __name__ == "__main__"` / `TYPE_CHECKING`, non-host Go OS files (`*_windows.go`, `//go:build`), and inactive Rust `#[cfg(...)]` items (`--no-default-ignore` disables). User `ignore` globs are now segment-aware (`*` does not cross `/`; use `**/*.gen.ts` for nested paths).
- **Agent-loop ergonomics:** Content-based stable 8-char mutant keys (`--only <key>`, failing cleanly if nothing matches), nearest test file hints per survivor, user-private fingerprint caching keyed on git tree state and modified files (`--no-cache` to disable), shallow-clone detection (`fetch-depth: 0` hint), Stop hook coverage of committed `base...HEAD` feature-branch diffs when the working tree is clean, and removal of arbitrary shell `cmd` from MCP `verify_diff_tests`.
- **Release & packaging hardening:** Added test/clippy/fmt gate and structured release notes to the Release workflow, bot-author verification for PR comments in `action.yml`, cached binary SHA-256 verification and proper signal exit codes in the npm wrapper, `--no-install` for `npx` fallbacks, Python sub-project root detection and Python 3.12+ `unittest` exit-code-5 handling, and recovery fix when files already match their backup.

## [0.2.2] - 2026-11-28

- Added browser/Playwright/Cypress/Edge `globalThis.__BC_M` schemata support and repeatable `--cmd` / `cmds = [...]` tiered fail-fast execution with automatic E2E serialization.
- Added `deno task test` / `deno test`, `pnpm test`, and `playwright test` auto-detection.
- Added Playwright (`test.fixme`, `test.fail`), Vitest Browser Mode (`expect.element`, `expect.poll`), `@effect/vitest` (`it.effect`), Go `*testing.T`/`B`/`TB` parameter-name tracking, and multi-line `.brakecheck.toml` tampering checks.

## [0.2.1] - 2026-11-28

- Added native `vite-plus` (`vp test related`) auto-detection for modern monorepos.

## [0.2.0] - 2026-11-28

- Hardened backup/lock crash recovery, all-unviable quarantine gating, Windows process-tree killing, and git range option-injection protection.
- Added `brakecheck init --claude-hook` and `brakecheck init --pre-push`, inline GitHub Actions PR diff annotations (`--github-annotations`), hoisted monorepo bin lookup, `uv`/`poetry` detection, Go external-test fallback, static musl Linux binaries, and Homebrew/npm/crates.io distribution.

## [0.1.0] - 2026-11-27

- Initial public release of `brakecheck`: diff-scoped Tree-sitter AST mutation testing and static hollow-test auditing for TypeScript/JavaScript, Python, Go, and Rust, with GitHub Action and stdio MCP server.
