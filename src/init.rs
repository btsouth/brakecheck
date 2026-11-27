use anyhow::{Context, Result};
use std::path::Path;

const GITHUB_WORKFLOW: &str = r#"name: brakecheck

on:
  pull_request:

permissions:
  contents: read
  pull-requests: write

jobs:
  brakecheck:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0

      # Install your project's dependencies first (e.g. npm ci / pip install -e .)
      # - uses: actions/setup-node@v4
      # - run: npm ci

      - uses: btsouth/brakecheck@v1
        with:
          fail-under: "80"
          comment: "true"
"#;

const STARTER_CONFIG: &str = r#"# brakecheck configuration
# All settings are optional. CLI flags always override values here.

# base = "main"
# max_mutants = 40
# fail_under = 80
# fail_on_hollow = true
# all_tests = false
# baseline_timeout_secs = 120
# cmd = "npx vitest run"
# ignore = ["src/generated/", "**/*.stories.tsx"]
"#;

const MCP_SNIPPET: &str = r#"{
  "mcpServers": {
    "brakecheck": {
      "command": "brakecheck",
      "args": ["mcp"]
    }
  }
}
"#;

const AGENT_SKILL: &str = r#"---
name: brakecheck
description: Verify that newly written or modified tests actually catch logic bugs before finishing a task or opening a PR.
---

# brakecheck Verification Loop

Before declaring a code change done, run `brakecheck` on the diff to prove your tests catch real regressions and contain no coverage theater.

## Workflow

1. Run `brakecheck --format json` (or call the `verify_diff_tests` MCP tool).
2. Inspect `hollow_findings` first. Fix any `zero-assertions`, `weak-assertions-only`, `swallowed-error`, or `test-skipped` finding immediately.
3. Inspect `survivors` ranked by `impact` (`critical` then `high`). Each survivor is a concrete line of changed code that was deleted or inverted while all tests still passed.
4. For every genuine gap, add a focused test asserting the broken behavior (not a tautological mock check).
5. Only use `// brakecheck:ignore` (or `# brakecheck:ignore`) on an equivalent/untestable line after confirming it cannot be observed in tests.
6. Re-run `brakecheck` until critical survivors are resolved and tests stay green.
"#;

fn write_init_file(path: &Path, content: &str, force: bool) -> Result<()> {
    if path.exists() && !force {
        anyhow::bail!(
            "refusing to overwrite existing {} (pass --force to overwrite)",
            path.display()
        );
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create {}", parent.display()))?;
    }
    std::fs::write(path, content).with_context(|| format!("write {}", path.display()))?;
    println!("Wrote {}", path.display());
    Ok(())
}

pub fn run_init(
    repo_dir: &Path,
    github_action: bool,
    mcp: bool,
    config: bool,
    skill: bool,
    force: bool,
) -> Result<()> {
    if !github_action && !mcp && !config && !skill {
        println!("MCP server config (paste into Toolport, Claude Code, Codex, or Cursor):\n");
        println!("{MCP_SNIPPET}");
        println!("Other generators:");
        println!("  brakecheck init --github-action   Write .github/workflows/brakecheck.yml");
        println!("  brakecheck init --config          Write .brakecheck.toml");
        println!("  brakecheck init --skill           Write .agents/skills/brakecheck/SKILL.md");
        return Ok(());
    }

    if mcp {
        print!("{MCP_SNIPPET}");
    }

    if github_action {
        write_init_file(
            &repo_dir.join(".github/workflows/brakecheck.yml"),
            GITHUB_WORKFLOW,
            force,
        )?;
    }

    if config {
        write_init_file(&repo_dir.join(".brakecheck.toml"), STARTER_CONFIG, force)?;
    }

    if skill {
        write_init_file(
            &repo_dir.join(".agents/skills/brakecheck/SKILL.md"),
            AGENT_SKILL,
            force,
        )?;
    }

    Ok(())
}
