use clap::{Parser, Subcommand, ValueEnum};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Parser, Debug, Clone)]
#[command(
    name = "brakecheck",
    version,
    about = "Brake-check your tests before you ship. Fast polyglot diff-only mutation testing & hollow-test audit.",
    long_about = None
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,

    /// Git diff range (e.g. main...HEAD, HEAD~1..HEAD). Auto-detected if omitted.
    #[arg(value_name = "RANGE")]
    pub range: Option<String>,

    /// Repository root directory
    #[arg(short = 'C', long, default_value = ".")]
    pub dir: PathBuf,

    /// Diff only staged changes (--cached)
    #[arg(long)]
    pub staged: bool,

    /// Diff uncommitted working tree changes against HEAD
    #[arg(long)]
    pub uncommitted: bool,

    /// Maximum number of mutants to execute (0 = unlimited)
    #[arg(long, default_value_t = 40)]
    pub max_mutants: usize,

    /// Number of parallel test workers (0 = auto)
    #[arg(short = 'j', long, default_value_t = 0)]
    pub workers: usize,

    /// Minimum mutation score percentage required to pass (exit 1 if below)
    #[arg(long)]
    pub fail_under: Option<f64>,

    /// Fail if any test-tampering or high-severity hollow-test finding is detected
    #[arg(long)]
    pub fail_on_hollow: bool,

    /// Override the test command (e.g. "pytest -q" or "npx vitest run")
    #[arg(long)]
    pub cmd: Option<String>,

    /// Timeout multiplier relative to baseline test duration
    #[arg(long, default_value_t = 5.0)]
    pub timeout_factor: f64,

    /// Minimum per-mutant timeout in milliseconds
    #[arg(long, default_value_t = 4000)]
    pub min_timeout_ms: u64,

    /// Output format
    #[arg(short = 'f', long, value_enum, default_value_t = OutputFormat::Terminal)]
    pub format: OutputFormat,

    /// Show all surviving mutants instead of capping terminal output
    #[arg(long)]
    pub all: bool,

    /// Run in an isolated temporary shadow workspace instead of in-place atomic instrumentation
    #[arg(long)]
    pub isolated: bool,

    /// Run a 3-second self-contained demo in a temporary repo
    #[arg(long)]
    pub demo: bool,

    /// Skip the static hollow-test & test-tampering audit
    #[arg(long)]
    pub no_hollow: bool,
}

#[derive(Subcommand, Debug, Clone)]
pub enum Commands {
    /// Start stdio JSON-RPC 2.0 MCP server for coding agents (Claude Code, Codex, Cursor, T3 Code)
    Mcp,
    /// Generate starter configuration (.github/workflows/brakecheck.yml, .brakecheck.toml, or MCP snippet)
    Init {
        /// Generate GitHub Actions workflow
        #[arg(long)]
        github_action: bool,
        /// Print MCP server configuration JSON for coding agents
        #[arg(long)]
        mcp: bool,
        /// Write .brakecheck.toml in repository root
        #[arg(long)]
        config: bool,
    },
    /// Recover original files if a previous run was killed hard (SIGKILL / power loss)
    Recover {
        /// Repository root directory
        #[arg(short = 'C', long, default_value = ".")]
        dir: PathBuf,
    },
    /// Run a 3-second self-contained demo
    Demo,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Terminal,
    Json,
    Markdown,
    Sarif,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct FileConfig {
    pub base: Option<String>,
    pub max_mutants: Option<usize>,
    pub workers: Option<usize>,
    pub fail_under: Option<f64>,
    pub fail_on_hollow: Option<bool>,
    pub cmd: Option<String>,
    pub timeout_factor: Option<f64>,
    pub min_timeout_ms: Option<u64>,
    pub isolated: Option<bool>,
    #[serde(default)]
    pub ignore: Vec<String>,
}

impl FileConfig {
    pub fn load(repo_dir: &Path) -> Self {
        let path = repo_dir.join(".brakecheck.toml");
        if let Ok(raw) = std::fs::read_to_string(path) {
            toml::from_str(&raw).unwrap_or_default()
        } else {
            Self::default()
        }
    }
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub repo_dir: PathBuf,
    pub range: Option<String>,
    pub staged: bool,
    pub uncommitted: bool,
    pub max_mutants: usize,
    pub workers: usize,
    pub fail_under: Option<f64>,
    pub fail_on_hollow: bool,
    pub cmd: Option<String>,
    pub timeout_factor: f64,
    pub min_timeout_ms: u64,
    pub format: OutputFormat,
    pub show_all: bool,
    pub isolated: bool,
    pub no_hollow: bool,
    pub ignore_globs: Vec<String>,
}

impl RunOptions {
    pub fn from_cli(cli: &Cli) -> Self {
        let repo_dir = std::fs::canonicalize(&cli.dir).unwrap_or_else(|_| cli.dir.clone());
        let fc = FileConfig::load(&repo_dir);

        let default_workers = std::thread::available_parallelism()
            .map(|n| n.get().saturating_sub(1).clamp(1, 8))
            .unwrap_or(4);

        let workers = if cli.workers > 0 {
            cli.workers
        } else if let Some(w) = fc.workers {
            w.max(1)
        } else {
            default_workers
        };

        Self {
            repo_dir,
            range: cli.range.clone().or(fc.base),
            staged: cli.staged,
            uncommitted: cli.uncommitted,
            max_mutants: fc.max_mutants.unwrap_or(cli.max_mutants),
            workers,
            fail_under: cli.fail_under.or(fc.fail_under),
            fail_on_hollow: cli.fail_on_hollow || fc.fail_on_hollow.unwrap_or(false),
            cmd: cli.cmd.clone().or(fc.cmd),
            timeout_factor: fc.timeout_factor.unwrap_or(cli.timeout_factor),
            min_timeout_ms: fc.min_timeout_ms.unwrap_or(cli.min_timeout_ms),
            format: cli.format,
            show_all: cli.all,
            isolated: cli.isolated || fc.isolated.unwrap_or(false),
            no_hollow: cli.no_hollow,
            ignore_globs: fc.ignore,
        }
    }
}
