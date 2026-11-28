# Changelog

All notable changes to `brakecheck` are documented here.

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
