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

      - uses: btsouth/brakecheck@v1
        with:
          range: origin/${{ github.base_ref }}...HEAD
          fail-under: "80"
          comment: "true"
"#;

const STARTER_CONFIG: &str = r#"# brakecheck configuration
# All settings are optional — zero-config works out of the box.

# max_mutants = 40
# fail_under = 80
# fail_on_hollow = true
# cmd = "npx vitest run"
# ignore = ["src/generated/", "scripts/"]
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

pub fn run_init(repo_dir: &Path, github_action: bool, mcp: bool, config: bool) -> Result<()> {
    // If no flags passed, print MCP snippet and explain all init targets
    if !github_action && !mcp && !config {
        println!("MCP server config (paste into Toolport, Claude Code, Codex, or Cursor):\n");
        println!("{MCP_SNIPPET}");
        println!("Other generators:");
        println!("  brakecheck init --github-action   Write .github/workflows/brakecheck.yml");
        println!("  brakecheck init --config          Write .brakecheck.toml");
        return Ok(());
    }

    if mcp {
        print!("{MCP_SNIPPET}");
    }

    if github_action {
        let wf_dir = repo_dir.join(".github/workflows");
        std::fs::create_dir_all(&wf_dir).context("create .github/workflows")?;
        let wf_path = wf_dir.join("brakecheck.yml");
        std::fs::write(&wf_path, GITHUB_WORKFLOW).context("write brakecheck.yml")?;
        println!("Wrote {}", wf_path.display());
    }

    if config {
        let cfg_path = repo_dir.join(".brakecheck.toml");
        std::fs::write(&cfg_path, STARTER_CONFIG).context("write .brakecheck.toml")?;
        println!("Wrote {}", cfg_path.display());
    }

    Ok(())
}
