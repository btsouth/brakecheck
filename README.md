# brakecheck

Brake-check your tests before you ship.

![brakecheck live terminal demo](assets/demo.gif)

`brakecheck` is a fast, single-binary, zero-config diff mutation tester and test-integrity gate for **TypeScript / JavaScript**, **Python**, **Go**, and **Rust**.

When a coding agent (or a teammate) opens a PR with "all tests pass", `brakecheck` deliberately breaks only the logic changed in the git diff, re-runs the affected tests in seconds, and shows you every guard, return value, side-effect call, or boundary check whose removal left the test suite green.

In the same pass, it audits changed test files and configs for coverage theater and tampering: zero-assertion tests, weak-only assertions (`toBeDefined`, `not.toThrow`), mock-only tests, empty `catch` blocks, newly skipped or focused tests (`.skip`, `.only`, `#[ignore]`, `t.Skip`), deleted tests or test files, newly added `brakecheck:ignore-file` directives, and `.brakecheck.toml` gate edits.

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
# Auto-detects git diff, language, and affected test runner
brakecheck

# Preview planned mutants and hollow-test findings without touching files or running tests
brakecheck --dry-run

# Check a specific PR range and enforce an 80% score gate
brakecheck main...HEAD --fail-under 80 --fail-on-hollow

# Audit specific critical files directly (no git diff needed)
brakecheck --files src/auth.ts,src/billing.ts

# Re-verify a single fixed survivor by its 8-char stable key
brakecheck --only a1b2c3d4

# Output Markdown, SARIF, or GitHub Actions inline diff annotations
brakecheck main...HEAD --format markdown -o brakecheck-report.md --github-annotations
brakecheck main...HEAD --format sarif -o brakecheck.sarif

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

`brakecheck mcp` runs a stdio JSON-RPC 2.0 MCP server exposing `verify_diff_tests` and `audit_tests`.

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

## Suppressing intentional or equivalent mutants

`brakecheck` respects inline suppression comments on the same line or the immediately preceding line across all 4 languages (plus existing `#[mutants::skip]` and `# pragma: no mutate` pragmas):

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

## Honest comparison

| Capability | `brakecheck` | StrykerJS / `mutmut` | `cargo-mutants` | Static linters |
|---|---|---|---|---|
| **Languages** | TS/JS, Python, Go, Rust | Single language | Rust only | Varies |
| **Scope** | Git diff or `--files` (seconds) | Full repo or incremental | Full crate or `--in-diff` | Static only |
| **Hollow-test & skip/delete tampering audit** | Yes | No | No | Partial |
| **Closed-loop agent MCP + Skill** | Yes | No | No | No |
| **Where alternatives win** | Fast diff & PR feedback loop | Deeper whole-repo operator catalog for one language | Deep Rust-specific type/trait mutators across whole crates | Millisecond static checks without running tests |

## GitHub Actions

```bash
brakecheck init --github-action
```

Posts a Markdown PR summary comment and emits inline `::error` / `::warning` annotations directly on the changed lines in the PR diff.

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

## License

MIT
