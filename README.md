# brakecheck

Brake-check your tests before you ship.

![brakecheck live terminal demo](assets/demo.gif)

`brakecheck` is a fast, single-binary, zero-config **diff mutation tester** and **whole-repo test-integrity auditor** for **TypeScript / JavaScript**, **Python**, **Go**, and **Rust**.

Two complementary workflows in one binary:

1. **Whole-repo test audit (`brakecheck audit`, <1s, zero test execution):** Scan any repo on day one to score test-suite health and find coverage theater: zero-assertion tests, weak-only assertions (`toBeDefined`, `not.toThrow`), tautologies (`expect(true).toBe(true)`), mock-only tests, self-mocking tests (`vi.mock('./auth')` inside `auth.test.ts`), empty `catch` blocks, and skipped/ignored tests (`.skip`, `.only`, `#[ignore]`, `t.Skip`, `@pytest.mark.skip`).
2. **Diff & subsystem mutation testing (`brakecheck`, seconds):** When a coding agent (or a teammate) opens a PR with "all tests pass", `brakecheck` deliberately breaks only the logic changed in the git diff (or targeted `--files <dir-or-glob>`), re-runs affected tests in isolated shadow workspaces, and shows every guard, return value, side-effect call, or boundary check whose removal left tests green. Also catches PR test tampering (newly skipped/deleted tests, added suppressions, harness checks, or weakened runner configs).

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

## How it stays fast and safe

- **Diff-scoped Tree-sitter AST with default exclusions:** Parses TS/TSX/JS/JSX, Python, Go, and Rust natively. Skips comments, imports, type annotations, logger/tracing calls, config files (`*.config.*`, `conftest.py`), `build.rs`, benches, examples, migrations, generated code, `const fn` / `#![no_std]`, and non-host OS code (`*_windows.go`, `#[cfg(...)]`).
- **Nested span-tree schemata + idiomatic mutations:** Guard deletions (`if (!auth) return 403`), side-effect call deletions (including Rust `?` and `.await`), return-value corruptions (including Rust tail expressions, `Ok(...)`, and JS concise arrow bodies), branch forcing, boundary/equality/logic/Python `is None` & `not` flips, and React JSX prop flips. Inner boundary flips coexist with outer logic flips and guards in a single pass.
- **Baseline reached-probe + compile-once execution:** Records which mutant sites execute during the baseline run so unreached mutants are marked `not covered` and skipped immediately, while covered survivors are marked `covered, unasserted`. Targets affected tests (`vp test related`, `vitest related`, `jest --findRelatedTests`, `uv`/`poetry`/`pytest`, `go test -c`, `cargo test --no-run -p <crate>` with `--cap-lints=warn` and Cargo env preserved).
- **Per-worker isolated shadow workspaces by default:** Runs parallel workers in isolated temporary copies so concurrent tests never collide on fixed temp paths, SQLite files, or snapshots, keeping source files untouched (JS workspace monorepos automatically use atomic in-place mode so workspace links resolve cleanly, and Rust reuses existing `target/` build caches). Pass `--in-place` explicitly for crash-safe atomic in-place instrumentation (with `.brakecheck/lock`, SHA-256 `journal.json`, and automatic restore).
- **Automatic compile-error quarantine + unviable gating:** If an edge-case mutant fails compilation while uninstrumented code passes, `brakecheck` bisects and marks only the offending mutant as `unviable`, and fails `--fail-under` if a majority of candidates are unviable.
- **Fingerprint caching & `--only <key>`:** Re-runs on unchanged git tree state and modified files return quickly from a private user cache (`--no-cache` disables), and each survivor gets a content-based 8-char key plus nearest test file hint for fast single-mutant re-checks.

Skip detection treats a skip under a condition as intentional (`if sys.platform == "win32": pytest.skip(...)`, `test.skip(!isCI)`). Conditions that are constant on their face still count as unconditional skips: literals (`if True:`, `if -1:`, `test.skip(1)`), comparisons between two literals (`if 2 > 1`, `"a" != "b"`), a lone catch-all `case _:` / `case name:` / `default:`, Go `switch true { case true: }`, and `@pytest.mark.skipif(True)` including the string forms pytest evaluates (`skipif("True")`). Values that need data flow are out of reach and pass as conditional: named constants (`SKIP = True; if SKIP:`), `__debug__`, environment lookups, and patterns such as `try: assert False` whose `except` always runs.

## Honest comparison

| Capability | `brakecheck` | StrykerJS / `mutmut` | `cargo-mutants` | Static linters |
|---|---|---|---|---|
| **Languages** | TS/JS, Python, Go, Rust | Single language | Rust only | Varies |
| **Whole-repo test-integrity audit (<1s)** | Yes (`brakecheck audit`) | No | No | Partial |
| **Mutation scope** | Git diff or `--files <dir/glob>` (seconds) | Full repo or incremental | Full crate or `--in-diff` | Static only |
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
ignore = ["src/generated/", "**/*.stories.tsx"]
```

`base` is the branch base used when no scope is given. It never overrides `--staged`, `--uncommitted` or an explicit range, and in a GitHub Actions pull request the PR's own base branch wins. With no scope flag, brakecheck checks the commits since the base together with any uncommitted code changes on top of them. When the base is HEAD itself or ahead of it (`base = "develop"` while on `develop`), there are no branch commits: brakecheck checks the uncommitted changes, or else the last commit (nothing at all on a one-commit clone). When the branch, measured from `origin/main` / `main` / `origin/master` / `master`, changes `.brakecheck.toml`, `base` is read from that merge base too.

A branch or PR diff cannot loosen its own gate. When the diff being checked (`main...HEAD`, a PR) changes `.brakecheck.toml`, the settings that decide the verdict (`cmd`, `cmds`, `ignore`, `max_mutants`, `fail_under`, `fail_on_hollow`, `all_tests`, `no_default_ignore` and the timeouts) are read from the base revision, and the report says so. The new values apply once the change is merged. Command-line flags still override, and `--staged` / `--uncommitted` runs use the file as it is on disk.

## License

MIT
