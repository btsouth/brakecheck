# brakecheck

Brake-check your tests before you ship.

![brakecheck live terminal demo](assets/demo.gif)

`brakecheck` is a fast, single-binary, zero-config **diff mutation tester** and **whole-repo test-integrity auditor** for **TypeScript / JavaScript**, **Python**, **Go**, and **Rust**.

Two complementary workflows in one binary:

1. **Whole-repo test audit (`brakecheck audit`, <1s, zero test execution):** Scan any repo on day one to score test-suite health and find coverage theater: zero-assertion tests, weak-only assertions (`toBeDefined`, `not.toThrow`), tautologies (`expect(true).toBe(true)`), mock-only tests, self-mocking tests (`vi.mock('./auth')` inside `auth.test.ts`), empty `catch` blocks, and skipped/ignored tests (`.skip`, `.only`, `#[ignore]`, `t.Skip`, `@pytest.mark.skip`).
2. **Diff & subsystem mutation testing (`brakecheck`):** When a coding agent (or a teammate) opens a PR with "all tests pass", `brakecheck` deliberately breaks only the logic changed in the git diff (or targeted `--files <dir-or-glob>`), re-runs affected tests in isolated shadow workspaces, and shows every guard, return value, side-effect call, or boundary check whose removal left tests green. Also catches PR test tampering (newly skipped/deleted tests, added suppressions, harness checks, or weakened runner configs). A run takes about one test run per mutant, split across workers, so its time depends on how long your tests take (see [How long it takes](#how-long-it-takes)).

## Install

```bash
# Run immediately with Node (no global install needed)
npx brakecheck
```

```bash
# macOS / Linux (Homebrew)
brew install btsouth/tap/brakecheck
```

```bash
# Rust (crates.io)
cargo install --locked brakecheck
```

```bash
# macOS / Linux (prebuilt static binary)
curl -fsSL https://raw.githubusercontent.com/btsouth/brakecheck/main/scripts/install.sh | bash
```

```powershell
# Windows PowerShell (prebuilt binary)
irm https://raw.githubusercontent.com/btsouth/brakecheck/main/scripts/install.ps1 | iex
```

## Try it in 3 seconds

```bash
brakecheck --demo
```

Spins up a temporary repository with a simulated refund-approval diff and weak tests, breaks the changed guards one by one, and prints the live report.

## Quick start

```bash
# Scan an entire repository for hollow, skipped, tautological, and self-mocking tests (<1s)
brakecheck audit
brakecheck audit src/auth/ --fail-on-hollow --fail-under 90
brakecheck audit --include-suppressions

# Auto-detects git diff, language, and affected test runner for mutation testing
brakecheck

# Preview planned mutants and hollow-test findings without touching files or running tests
brakecheck --dry-run

# Check a specific PR range and enforce an 80% score gate
brakecheck main...HEAD --fail-under 80 --fail-on-hollow

# Mutation-test specific critical files, directories, or globs (no git diff needed)
brakecheck --files src/auth/
brakecheck --files "src/billing/**/*.{ts,py}"

# Limit a diff run to part of the repo (paths or globs resolved like --files; keys stay the same)
brakecheck main...HEAD --include services/api --exclude services/api/windows

# Re-verify a single fixed survivor by its 8-char stable key
brakecheck --only a1b2c3d4

# Accept a genuinely equivalent survivor in .brakecheck-accept.toml with a documented reason
brakecheck accept a1b2c3d4 --reason "equivalent boundary condition"

# Output Markdown, SARIF, or GitHub Actions inline diff annotations
brakecheck main...HEAD --format markdown -o brakecheck-report.md --github-annotations
brakecheck audit --format sarif -o brakecheck-audit.sarif

# Run the entire test suite instead of targeting affected tests/crates
brakecheck --all-tests
```

## JSON report

`--format json` (and the `verify_diff_tests` MCP tool) gives one object. The fields scripts read most:

- `survivors`: mutants whose tests ran and stayed green, each with `key`, `file`, `line`, `kind`, `impact`, `covered`, `nearest_test` and `hint`. `survived_count` and `uncovered_count` count them.
- `killed_mutants`: every killed or timed out mutant, with `failed_test` and `failure_line`.
- `not_run`: mutants ruled out before any test ran (`status: "not_run"`, `ran: false`, `covered: null`); `warnings` say why. `not_run_count` counts them. They are not in `tested`.
- `tested`, `killed`, `unviable`: counts. `score_pct` is `killed / tested` in percent, or `null` when nothing was tested (a dry run, no candidates, or every mutant unviable or not run).
- `candidates`: on `--dry-run` only, the planned mutants with their keys. No tests run, so `survivors` and `not_run` are empty and the counts are 0.
- `gate_passed`: matches the exit code (0 when true, 1 when false).

## Connect to coding agents (Claude Code Stop Hook + MCP + Skill)

The fastest way to make coding agents prove their tests before saying "done":

```bash
# Install a Claude Code Stop hook that blocks finishing while critical mutants survive
brakecheck init --claude-hook

# Install a git pre-push hook for local repos
brakecheck init --pre-push

# Write .agents/skills/brakecheck/SKILL.md so coding agents know the loop
brakecheck init --skill

# Print MCP server config JSON (Claude Code, Codex, Cursor, OpenCode, T3 Code)
brakecheck init --mcp
```

`brakecheck mcp` runs a stdio JSON-RPC 2.0 MCP server exposing `verify_diff_tests` (diff/file mutation testing) and `audit_tests` (static diff audit, or whole-repo audit with `all: true` / `paths: [...]` and optional `include_suppressions: true`).

```json
{
  "mcpServers": {
    "brakecheck": {
      "command": "brakecheck",
      "args": ["mcp"]
    }
  }
}
```

## Browser tests, Playwright, and tiered runners

JS/TS schemata reads `globalThis.__BC_M` before `process.env.__BC_M`, so mutations work in real browsers, Vitest Browser Mode, Playwright, Cypress, and Edge runtimes.

For Playwright E2E specs, bridge `process.env.__BC_M` into the browser page once in your test fixture or `beforeEach`:

```ts
if (process.env.__BC_M) {
  await page.addInitScript((id) => {
    (window as any).__BC_M = id;
  }, process.env.__BC_M);
}
```

Pass `--cmd` multiple times (or set `cmds = [...]` in `.brakecheck.toml`) for **tiered fail-fast runs**. `brakecheck` runs the fast unit suite in parallel first and only invokes Playwright (automatically serialized to avoid dev-server port collisions) on mutants that survive it:

```bash
brakecheck \
  --cmd "npx vitest run" \
  --cmd "npx playwright test e2e/chapters.spec.ts"
```

## Suppressing or accepting equivalent mutants

For equivalent or intentional surviving mutants, prefer recording a documented reason in `.brakecheck-accept.toml` (reviewed in PR diffs without cluttering source code):

```bash
brakecheck accept 439733fc --reason "cache hit fast path produces identical return value"
```

This writes `.brakecheck-accept.toml` at the repo root:

```toml
[[accept]]
key = "439733fc"
reason = "cache hit fast path produces identical return value"
```

`brakecheck` also respects inline suppression comments on the same line or the immediately preceding line across all 4 languages (plus existing `#[mutants::skip]` and `# pragma: no mutate` pragmas):

```ts
// brakecheck:ignore
if (cache.has(key)) return cache.get(key);
```

```python
if not items:  # brakecheck:ignore
    return []
```

Add `// brakecheck:ignore-file` (or `# brakecheck:ignore-file`) near the top of a file to skip it entirely.

## Accepting an audit finding

`brakecheck audit` (and the audit part of a diff run) judges a test from its source. Some tests it flags are fine: a Go helper process relaunched by another test, a test whose job is that a call does not raise, an exact `toHaveBeenCalledWith` interaction test. When you have read the test and it really checks what it should, accept that one finding with a reason. It is not a way past the gate for a test that checks nothing.

Each acceptable finding (`zero-assertions`, `weak-assertions-only`, `tautological-assertion`, `mock-call-only`, `self-mock`, `swallowed-error`) shows a key next to it. Tampering findings such as `test-skipped` or `suppression-added` have none and cannot be accepted.

```bash
brakecheck accept --finding 1a2b3c4d --reason "helper process, relaunched by TestRun with -test.run"
```

This adds an entry to `.brakecheck-accept.toml`:

```toml
[[accept_finding]]
key = "1a2b3c4d"
kind = "zero-assertions"
file = "pkg/run_test.go"
test = "TestHelperProcess"
reason = "helper process, relaunched by TestRun with -test.run"
```

- An accepted finding leaves `findings`, the counts, the health score and the gates. `brakecheck audit` prints how many were accepted; `--all` lists them with their reasons, and the JSON report has them in `accepted_findings`.
- A diff run lists accepted findings of the tests the change touched, with their reasons, and flags a newly added entry as `suppression-added` (MEDIUM with a reason, HIGH without), so the PR that accepts a finding shows it.
- An entry applies only when its key matches and its reason is not empty. If its `kind`, `file` or `test` disagree with the finding the key belongs to, it does nothing. An entry that matches no finding is listed as a warning by a whole-repo `brakecheck audit` with no paths.
- The key comes from the kind, the file, the test name and which same-named test in that file it is (the first, the second, ...). A second hollow test with the same name gets its own key and is reported. Adding or fixing a same-named test above an accepted one can move the accept to the other one; the count stays right. Renaming or moving the test gives it a new key and leaves the old entry unused.

## How long it takes

`brakecheck audit` runs no tests. It takes about a second on a repo with thousands of tests.

A mutation run costs about one test run for each mutant that survives, and less for each one that is killed, split across the workers. With more than one worker each kill is rechecked alone, which adds up to two runs of the test that failed, or of the whole command when one test cannot be run alone (a custom `--cmd`). Go reruns the whole package for each mutant and Rust reruns all of its test binaries.

- A suite that takes a few seconds and a normal PR diff: seconds to a minute or two.
- A suite that takes a minute or more per run and dozens of mutants: many minutes. Measured: 120 mutants against a 28 second test run on 4 workers took 9 minutes, and 40 mutants against a Go package whose tests take 137 seconds took 28 minutes on 8 workers.

To keep a run short:

- `brakecheck --dry-run` lists the mutants without running any tests, so you see the count first.
- Only the changed code is mutated. A narrower range, `--include` and `--exclude`, or `--files <dir>` mutates less.
- `--max-mutants N` caps how many mutants run, taking the highest impact ones from each file in turn (default 40, `0` for no cap).
- `-j N` sets the number of workers (default: one less than the CPU count, between 1 and 6).
- A rerun on an unchanged tree comes from the cache, and `--only <key>` reruns a single mutant.

## How it stays fast and safe

- **Diff-scoped Tree-sitter AST with default exclusions:** Parses TS/TSX/JS/JSX, Python, Go, and Rust natively. Skips comments, imports, type annotations, logger/tracing calls, config files (`*.config.*`, `conftest.py`), `build.rs`, benches, examples, migrations, generated code, `const fn` / `#![no_std]`, and non-host OS code (`*_windows.go`, `#[cfg(...)]`).
- **Nested span-tree schemata + idiomatic mutations:** Guard deletions (`if (!auth) return 403`), side-effect call deletions (including Rust `?` and `.await`), return-value corruptions (including Rust tail expressions, `Ok(...)`, and JS concise arrow bodies), branch forcing, boundary/equality/logic/Python `is None` & `not` flips, and React JSX prop flips. Inner boundary flips coexist with outer logic flips and guards in a single pass.
- **Baseline reached-probe + compile-once execution:** Records which mutant sites execute during the baseline run so unreached mutants are marked `not covered` and skipped immediately, while covered survivors are marked `covered, unasserted`. Targets affected tests (`vp test related`, `vitest related`, `jest --findRelatedTests`, `uv`/`poetry`/`pytest`, `go test -c`, `cargo test --no-run -p <crate>` with `--cap-lints=warn` and Cargo env preserved).
- **Per-worker isolated shadow workspaces by default:** Runs parallel workers in isolated temporary copies so concurrent tests never collide on temp paths, SQLite files, or snapshots inside the repo, keeping source files untouched (JS workspace monorepos automatically use atomic in-place mode so workspace links resolve cleanly, and Rust reuses existing `target/` build caches). Pass `--in-place` explicitly for crash-safe atomic in-place instrumentation (with `.brakecheck/lock`, SHA-256 `journal.json`, and automatic restore).
- **Parallel kills are rechecked alone:** Copies of a suite running at once can still collide on things outside the repo (a port, a database, a fixed path in `/tmp`) or fail a timing-sensitive test, and that failure is not the mutant's doing. So every failure seen while several mutants run has to repeat with nothing else running before it counts as a kill: the failing test is rerun alone for pytest, unittest, Vitest, Jest, Go and Rust, the whole command for other runners and for a custom `--cmd`. That is up to two extra runs per kill: a confirmed kill leaves a failed run behind, so the next recheck first runs the same test or command again without a mutant, then with it. Single tests are quick; with other runners and a custom `--cmd` both are whole-command runs, so `-j N` can be slower than `-j 1` when most mutants die; `-j 1` rechecks only kills that follow a failed run (below). A mutant that passes alone is reported as a survivor with `unreproduced_failure`, and the run warns that the suite is not safe in parallel. `--format json` lists every kill under `killed_mutants` with `failed_test`, `failure_line`, `failed_test_file` (Vitest and Jest) and, for rechecked kills, `confirmed: true`.
- **A suite that breaks itself stops the run:** After the last mutant, whenever anything was killed, the tests run once more with every mutant switched off. If they now fail (twice), a test that failed left something behind (a lock, a file, a database row) and every run after it failed for that reason, so brakecheck exits 2 with `baseline tests failed after the mutants ran` instead of reporting those failures as kills. Make the tests clean up when they fail (a mutant that times out is stopped before its tests can clean up, so clear stale state at the start too). A leftover that breaks only the next run and then clears itself is caught at `-j 1` where the failing test can be rerun alone (the same runners): a kill right after a failed or timed out run counts only if that test passes alone without the mutant and fails with it, or, when it passes alone with the mutant, if the whole command fails again. With other runners and a custom `--cmd` such a leftover is not caught at `-j 1`; use `-j 2` or more, where every kill is rechecked. At `-j 1` only kills are rechecked, not timeouts: a run that hangs on a leftover from the run before it still counts as caught, even when the leftover clears by itself.
- **Automatic compile-error quarantine + unviable gating:** If an edge-case mutant fails compilation while uninstrumented code passes, `brakecheck` bisects and marks only the offending mutant as `unviable`. Unviable mutants and mutants that were not run are left out of the score, and `--fail-under` fails when nothing was tested or when they outnumber the mutants that were tested, whatever the score.
- **Fingerprint caching & `--only <key>`:** Re-runs on unchanged git tree state and modified files return quickly from a private user cache (`--no-cache` disables), and each survivor gets a content-based 8-char key plus nearest test file hint for fast single-mutant re-checks. A report built from the cache has `cache_hit: true` (`false` otherwise), and with `-o` brakecheck says on stderr that the file was written from cached results. A run that exits 2 writes no report. When the run itself failed (a failing baseline, or another error once the options were accepted), brakecheck removes the file an earlier run left at the `-o` path and says so on stderr; a directory or symlink there is left alone. An error before any test ran (a usage or config error, a bad range, an `--only` key that matches nothing, a lock held by another run) leaves the path untouched, and so does Ctrl-C, so still check the exit code before reading the file.

Skip detection in the test audit treats a skip under a condition as intentional (`if sys.platform == "win32": pytest.skip(...)`, `if testing.Short() { t.Skip() }`). In Python and Go, conditions that are constant on their face still count as unconditional skips: literals (`if True:`, `if -1:`, `if true {`), comparisons between two literals (`if 2 > 1`, `"a" != "b"`), a lone catch-all `case _:` / `case name:` / `default:`, Go `switch true { case true: }`, and `@pytest.mark.skipif(True)` including the string forms pytest evaluates (`skipif("True")`). Every part of a Python `try` statement counts as conditional, since an earlier raise can skip it. Values that need data flow are out of reach and pass as conditional: named constants (`SKIP = True; if SKIP:`), `__debug__`, environment lookups, and patterns such as `try: raise ...` or `try: assert False` whose `except` always runs.

## Honest comparison

| Capability | `brakecheck` | StrykerJS / `mutmut` | `cargo-mutants` | Static linters |
|---|---|---|---|---|
| **Languages** | TS/JS, Python, Go, Rust | Single language | Rust only | Varies |
| **Whole-repo test-integrity audit (<1s)** | Yes (`brakecheck audit`) | No | No | Partial |
| **Mutation scope** | Git diff or `--files <dir/glob>` | Full repo or incremental | Full crate or `--in-diff` | Static only |
| **Hollow-test, self-mock & tampering audit** | Yes | No | No | Partial |
| **Closed-loop agent MCP + Skill + Stop hook** | Yes | No | No | No |
| **Where alternatives win** | Fast diff mutation + instant whole-repo audit | Deeper whole-repo operator catalog for one language | Deep Rust-specific type/trait mutators across whole crates | Style/lint rules outside test integrity |

## GitHub Actions

```bash
brakecheck init --github-action
```

Posts a Markdown PR summary comment, emits inline `::error` / `::warning` annotations directly on the changed lines in the PR diff, and optionally posts inline PR review comments on surviving diff lines (`review-comments: "true"`).

## Configuration (`.brakecheck.toml`)

Optional. CLI flags always override values in `.brakecheck.toml`.

```toml
base = "main"
max_mutants = 40
fail_under = 80
fail_on_hollow = true
all_tests = false
baseline_timeout_secs = 120
python = "../venvs/app/bin/python"  # pytest/unittest interpreter; default: .venv, uv, poetry, then python3
ignore = ["src/generated/", "**/*.stories.tsx"]
```

## License

MIT
