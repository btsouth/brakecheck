# brakecheck

Brake-check your tests before you ship.

`brakecheck` is a fast, single-binary, zero-config diff mutation tester and test-integrity gate for **TypeScript / JavaScript**, **Python**, **Go**, and **Rust**.

When a coding agent (or a human) opens a PR with "all tests pass", `brakecheck` deliberately breaks only the logic changed in the git diff, re-runs your tests in seconds, and shows you every guard, return value, side-effect call, or boundary check whose removal left the test suite green.

In the same pass, it audits changed test files for coverage theater and test tampering: zero-assertion tests, weak-only assertions (`toBeDefined`, `not.toThrow`), mock-only tests, empty `catch` blocks, newly skipped/focused tests (`.skip`, `.only`, `#[ignore]`, `t.Skip`), and deleted tests or deleted test files.

## Install from source

```bash
cargo install --locked --path .
```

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
brakecheck HEAD~1..HEAD --cmd "python3 -m pytest -q"
```

## Connect to coding agents (MCP)

`brakecheck mcp` runs a stdio JSON-RPC 2.0 MCP server exposing `verify_diff_tests` and `audit_tests`, so Claude Code, Codex, Cursor, OpenCode, and T3 Code can check their own tests and fix surviving gaps before handing work back.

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

## How it stays fast and safe

- **Diff-scoped Tree-sitter AST:** Only executable logic on changed lines is mutated. Comments, imports, type annotations, and logger/tracing calls are skipped deterministically.
- **High-impact mutations plus boundary/logic flips:** Prioritizes guard deletions (`if (!auth) return 403`), side-effect call deletions, return-value corruptions, branch forcing, boundary/equality/logic flips, and React JSX prop flips. Same-span and nested expression mutants coexist in a single schemata pass.
- **Compile-once mutant schemata:** Instruments changed files once behind an environment switch (`__BC_M`). Rust (`cargo test --no-run`) and Go (`go test -c`) compile once and run the prebuilt test binary per mutant in parallel. Multi-language repos and workspace monorepos run each changed file against its own sub-project runner.
- **Crash-safe in-place restore:** Acquires an exclusive lock (`.brakecheck/lock`), saves backups in `.brakecheck/backups/` with content hashes in `.brakecheck/journal.json`, restores atomically on normal exit, panic, `SIGINT`, `SIGTERM`, and `SIGHUP`, and refuses to clobber files edited externally during a run. Pass `--isolated` to run in a temp shadow workspace instead.

## GitHub Actions

```bash
brakecheck init --github-action
```

## Configuration (`.brakecheck.toml`)

Optional. CLI flags always override values in `.brakecheck.toml`.

```toml
base = "main"
max_mutants = 40
fail_under = 80
fail_on_hollow = true
baseline_timeout_secs = 120
ignore = ["src/generated/", "**/*.stories.tsx"]
```

## License

MIT
