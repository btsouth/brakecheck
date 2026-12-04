# Changelog

All notable changes to `brakecheck` are documented here.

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
