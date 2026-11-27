# brakecheck

Brake-check your tests before you ship.

`brakecheck` is a fast, single-binary, zero-config diff mutation tester and test-integrity gate for **TypeScript / JavaScript**, **Python**, **Go**, and **Rust**.

When a coding agent (or a human) opens a PR with "all tests pass", `brakecheck` deliberately breaks only the logic changed in the git diff, re-runs your tests in seconds, and shows you every guard, return value, side-effect call, or boundary check whose removal left the test suite green.

In the same pass, it audits changed test files for coverage theater: zero-assertion tests, weak-only assertions (`toBeDefined`, `not.toThrow`), mock-only tests, empty `catch` blocks, newly skipped tests (`.skip`, `#[ignore]`, `t.Skip`), and deleted tests.

## Try it in 3 seconds

```bash
brakecheck --demo
```

Spins up a temporary repository with a simulated refund-approval diff and weak tests, breaks the changed guards one by one, and prints the live report.

## Quick start

```bash
# Auto-detects git diff, language, and test runner
brakecheck

# Check a specific PR range and enforce an 80% score gate
brakecheck main...HEAD --fail-under 80 --fail-on-hollow

# Output Markdown for a PR comment or SARIF for GitHub Code Scanning
brakecheck main...HEAD --format markdown
brakecheck main...HEAD --format sarif > brakecheck.sarif

# Override the test runner explicitly
brakecheck HEAD~1..HEAD --cmd "pytest -q"
```

## Connect to coding agents (MCP)

`brakecheck mcp` runs a stdio MCP server exposing `verify_diff_tests` and `audit_tests`, so Claude Code, Codex, Cursor, OpenCode, and T3 Code can check their own tests and fix surviving gaps before handing work back.

```bash
brakecheck init --mcp
```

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

## How it stays fast and low-noise

- **Diff-scoped Tree-sitter AST:** Only executable logic on changed lines is mutated. Comments, imports, type annotations, and logger/tracing calls are skipped deterministically.
- **High-impact mutations first:** Prioritizes guard deletions (`if (!auth) return 403`), side-effect call deletions, return-value corruptions, branch forcing, boundary/logic flips, and React JSX prop flips.
- **Compile-once mutant schemata:** Instruments changed files once behind an environment switch (`__BC_M`). Rust (`cargo test --no-run`) and Go (`go test -c`) compile once and run the prebuilt test binary per mutant in parallel.
- **Crash-safe in-place restore:** Backs up only touched files to `.brakecheck/journal.json` before instrumenting and restores byte-for-byte on exit, panic, or `Ctrl-C` (or run `--isolated` for a temp shadow workspace).

## GitHub Actions

```bash
brakecheck init --github-action
```

## Configuration (`.brakecheck.toml`)

Optional. Zero-config works out of the box.

```toml
max_mutants = 40
fail_under = 80
fail_on_hollow = true
ignore = ["src/generated/"]
```

## License

MIT
