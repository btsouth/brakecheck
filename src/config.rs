use anyhow::{Context, Result};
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

    /// Repository root (or subdirectory inside a git repo)
    #[arg(short = 'C', long, default_value = ".")]
    pub dir: PathBuf,

    /// Audit specific file(s) directly instead of using a git diff (repeatable or comma-separated)
    #[arg(long, value_delimiter = ',')]
    pub files: Vec<String>,

    /// Diff only staged changes (--cached)
    #[arg(long)]
    pub staged: bool,

    /// Diff uncommitted working tree changes against HEAD
    #[arg(long)]
    pub uncommitted: bool,

    /// Run only specific mutant(s) by stable key (e.g. a1b2c3d4) or numeric id (repeatable or comma-separated)
    #[arg(long, value_delimiter = ',')]
    pub only: Vec<String>,

    /// Maximum number of mutants to execute (0 = unlimited, default: 40)
    #[arg(long)]
    pub max_mutants: Option<usize>,

    /// Number of parallel test workers (0 = auto)
    #[arg(short = 'j', long, alias = "jobs")]
    pub workers: Option<usize>,

    /// Minimum mutation score percentage required to pass (exit 1 if below)
    #[arg(long)]
    pub fail_under: Option<f64>,

    /// Fail if any test-tampering or high-severity hollow-test finding is detected
    #[arg(long)]
    pub fail_on_hollow: bool,

    /// Override the test command (repeatable for tiered fail-fast suites, e.g. Vitest then Playwright)
    #[arg(long)]
    pub cmd: Vec<String>,

    /// Run the full test suite instead of targeting affected test files/crates
    #[arg(long)]
    pub all_tests: bool,

    /// List AST mutant candidates and hollow-test findings without modifying files or running tests
    #[arg(long, alias = "list")]
    pub dry_run: bool,

    /// Timeout multiplier relative to baseline test duration (default: 5.0)
    #[arg(long)]
    pub timeout_factor: Option<f64>,

    /// Minimum per-mutant timeout in milliseconds (default: 4000)
    #[arg(long)]
    pub min_timeout_ms: Option<u64>,

    /// Baseline test timeout in seconds (default: 120)
    #[arg(long)]
    pub baseline_timeout_secs: Option<u64>,

    /// Output format
    #[arg(short = 'f', long, value_enum, default_value_t = OutputFormat::Terminal)]
    pub format: OutputFormat,

    /// Write formatted report to a file instead of stdout
    #[arg(short = 'o', long, value_name = "PATH")]
    pub output: Option<PathBuf>,

    /// Emit GitHub Actions inline diff annotations (::error / ::warning) for survivors and findings
    #[arg(long)]
    pub github_annotations: bool,

    /// Disable ANSI color output (also respects NO_COLOR and non-TTY stdout)
    #[arg(long)]
    pub no_color: bool,

    /// Show all surviving mutants instead of capping terminal output
    #[arg(long)]
    pub all: bool,

    /// Run in an isolated temporary shadow workspace (default behavior; kept for compatibility)
    #[arg(long)]
    pub isolated: bool,

    /// Instrument files atomically in-place instead of using isolated shadow workspaces
    #[arg(long)]
    pub in_place: bool,

    /// Disable built-in default ignore rules (config files, build.rs, benches, examples, migrations, conftest.py)
    #[arg(long)]
    pub no_default_ignore: bool,

    /// Disable result caching across identical source/test states
    #[arg(long)]
    pub no_cache: bool,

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
    /// Generate starter configuration (GitHub Action, .brakecheck.toml, agent SKILL.md, or MCP snippet)
    Init {
        /// Generate .github/workflows/brakecheck.yml
        #[arg(long)]
        github_action: bool,
        /// Print MCP server configuration JSON for coding agents
        #[arg(long)]
        mcp: bool,
        /// Write .brakecheck.toml in repository root
        #[arg(long)]
        config: bool,
        /// Write .agents/skills/brakecheck/SKILL.md for coding agents
        #[arg(long)]
        skill: bool,
        /// Install a Claude Code Stop hook (.claude/hooks/brakecheck-stop.sh + .claude/settings.json)
        #[arg(long)]
        claude_hook: bool,
        /// Install a git pre-push hook (.git/hooks/pre-push)
        #[arg(long)]
        pre_push: bool,
        /// Overwrite existing files if they already exist
        #[arg(long)]
        force: bool,
    },
    /// Recover original files if a previous in-place run was killed hard (SIGKILL / power loss)
    Recover {
        /// Repository root directory
        #[arg(short = 'C', long, default_value = ".")]
        dir: PathBuf,
        /// Force restoration even if files were modified externally or a lock PID appears active
        #[arg(long)]
        force: bool,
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
    Github,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    pub base: Option<String>,
    pub max_mutants: Option<usize>,
    pub workers: Option<usize>,
    pub fail_under: Option<f64>,
    pub fail_on_hollow: Option<bool>,
    pub cmd: Option<String>,
    #[serde(default)]
    pub cmds: Vec<String>,
    pub all_tests: Option<bool>,
    pub timeout_factor: Option<f64>,
    pub min_timeout_ms: Option<u64>,
    pub baseline_timeout_secs: Option<u64>,
    pub isolated: Option<bool>,
    pub in_place: Option<bool>,
    pub no_default_ignore: Option<bool>,
    pub no_cache: Option<bool>,
    #[serde(default)]
    pub ignore: Vec<String>,
}

impl FileConfig {
    pub fn load(repo_dir: &Path) -> Result<Self> {
        let path = repo_dir.join(".brakecheck.toml");
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        toml::from_str(&raw).with_context(|| format!("parse {}", path.display()))
    }
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub repo_dir: PathBuf,
    pub range: Option<String>,
    pub files: Vec<String>,
    pub staged: bool,
    pub uncommitted: bool,
    pub only: Vec<String>,
    pub max_mutants: usize,
    pub workers: usize,
    pub workers_explicit: bool,
    pub fail_under: Option<f64>,
    pub fail_on_hollow: bool,
    pub cmds: Vec<String>,
    pub all_tests: bool,
    pub dry_run: bool,
    pub timeout_factor: f64,
    pub min_timeout_ms: u64,
    pub baseline_timeout_secs: u64,
    pub format: OutputFormat,
    pub output_path: Option<PathBuf>,
    pub github_annotations: bool,
    pub use_color: bool,
    pub show_all: bool,
    pub isolated: bool,
    pub no_default_ignore: bool,
    pub no_cache: bool,
    pub no_hollow: bool,
    pub ignore_globs: Vec<String>,
}

/// Per https://no-color.org/, NO_COLOR disables color only when present AND non-empty.
pub fn no_color_env_set() -> bool {
    std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty())
}

fn resolve_explicit_files(
    start_dir: &Path,
    repo_root: &Path,
    raw_files: &[String],
) -> Result<Vec<String>> {
    let repo_canon = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let mut resolved = Vec::new();
    for raw in raw_files {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let p = Path::new(trimmed);
        let candidate = if p.is_absolute() {
            p.to_path_buf()
        } else {
            let from_start = start_dir.join(p);
            if from_start.exists() {
                from_start
            } else {
                repo_root.join(p)
            }
        };
        if !candidate.exists() {
            anyhow::bail!("file not found: {}", candidate.display());
        }
        let canon = std::fs::canonicalize(&candidate)
            .with_context(|| format!("resolve {}", candidate.display()))?;
        let rel = canon.strip_prefix(&repo_canon).map_err(|_| {
            anyhow::anyhow!(
                "file '{}' is outside repository root '{}'",
                trimmed,
                repo_canon.display()
            )
        })?;
        resolved.push(rel.to_string_lossy().replace('\\', "/"));
    }
    Ok(resolved)
}

impl RunOptions {
    pub fn from_cli(cli: &Cli) -> Result<Self> {
        let start_dir = std::fs::canonicalize(&cli.dir).unwrap_or_else(|_| cli.dir.clone());
        let repo_root =
            crate::git::find_repo_root(&start_dir).unwrap_or_else(|_| start_dir.clone());
        let fc = FileConfig::load(&repo_root)?;
        let files = resolve_explicit_files(&start_dir, &repo_root, &cli.files)?;

        let default_workers = std::thread::available_parallelism()
            .map(|n| n.get().saturating_sub(1).clamp(1, 6))
            .unwrap_or(4);

        let workers_explicit =
            cli.workers.is_some_and(|w| w > 0) || fc.workers.is_some_and(|w| w > 0);
        let workers = match cli.workers {
            Some(0) | None => fc.workers.unwrap_or(default_workers).max(1),
            Some(w) => w,
        };

        let config_range = fc.base.map(|b| {
            if b.contains("..") {
                b
            } else {
                format!("{b}...HEAD")
            }
        });

        let no_color_env = no_color_env_set();
        let is_tty = std::io::IsTerminal::is_terminal(&std::io::stdout());
        let use_color = !cli.no_color && !no_color_env && is_tty && cli.output.is_none();

        let cmds: Vec<String> = if !cli.cmd.is_empty() {
            for c in &cli.cmd {
                if c.trim().is_empty() {
                    anyhow::bail!("--cmd cannot be empty");
                }
            }
            cli.cmd.clone()
        } else if !fc.cmds.is_empty() {
            fc.cmds
        } else {
            fc.cmd.into_iter().collect()
        };

        // Isolation is ON by default; `--in-place` (or `in_place = true` / `isolated = false` in config) opts into in-place.
        let isolated = if cli.in_place {
            false
        } else if cli.isolated {
            true
        } else if let Some(ip) = fc.in_place {
            !ip
        } else {
            fc.isolated.unwrap_or(true)
        };

        Ok(Self {
            repo_dir: repo_root,
            range: cli.range.clone().or(config_range),
            files,
            staged: cli.staged,
            uncommitted: cli.uncommitted,
            only: cli.only.clone(),
            max_mutants: cli.max_mutants.or(fc.max_mutants).unwrap_or(40),
            workers,
            workers_explicit,
            fail_under: cli.fail_under.or(fc.fail_under),
            fail_on_hollow: cli.fail_on_hollow || fc.fail_on_hollow.unwrap_or(false),
            cmds,
            all_tests: cli.all_tests || fc.all_tests.unwrap_or(false),
            dry_run: cli.dry_run,
            timeout_factor: cli.timeout_factor.or(fc.timeout_factor).unwrap_or(5.0),
            min_timeout_ms: cli.min_timeout_ms.or(fc.min_timeout_ms).unwrap_or(4000),
            baseline_timeout_secs: cli
                .baseline_timeout_secs
                .or(fc.baseline_timeout_secs)
                .unwrap_or(120),
            format: cli.format,
            output_path: cli.output.clone(),
            github_annotations: cli.github_annotations,
            use_color,
            show_all: cli.all,
            isolated,
            no_default_ignore: cli.no_default_ignore || fc.no_default_ignore.unwrap_or(false),
            no_cache: cli.no_cache || fc.no_cache.unwrap_or(false),
            no_hollow: cli.no_hollow,
            ignore_globs: fc.ignore,
        })
    }

    pub fn for_mcp(
        dir: PathBuf,
        range: Option<String>,
        files: Vec<String>,
        only: Vec<String>,
        max_mutants: Option<usize>,
        fail_under: Option<f64>,
        dry_run: bool,
    ) -> Result<Self> {
        let start_dir = std::fs::canonicalize(&dir).unwrap_or(dir);
        let repo_root =
            crate::git::find_repo_root(&start_dir).unwrap_or_else(|_| start_dir.clone());
        let fc = FileConfig::load(&repo_root)?;
        let files = resolve_explicit_files(&start_dir, &repo_root, &files)?;

        let default_workers = std::thread::available_parallelism()
            .map(|n| n.get().saturating_sub(1).clamp(1, 6))
            .unwrap_or(4);
        let config_range = fc.base.map(|b| {
            if b.contains("..") {
                b
            } else {
                format!("{b}...HEAD")
            }
        });

        // MCP intentionally does NOT accept arbitrary shell `cmd` arguments; only repo `.brakecheck.toml` or auto-detection.
        let cmds = if !fc.cmds.is_empty() {
            fc.cmds
        } else {
            fc.cmd.into_iter().collect()
        };

        let isolated = if let Some(ip) = fc.in_place {
            !ip
        } else {
            fc.isolated.unwrap_or(true)
        };

        Ok(Self {
            repo_dir: repo_root,
            range: range.or(config_range),
            files,
            staged: false,
            uncommitted: false,
            only,
            max_mutants: max_mutants.or(fc.max_mutants).unwrap_or(30),
            workers: fc.workers.unwrap_or(default_workers).max(1),
            workers_explicit: fc.workers.is_some_and(|w| w > 0),
            fail_under: fail_under.or(fc.fail_under),
            fail_on_hollow: fc.fail_on_hollow.unwrap_or(false),
            cmds,
            all_tests: fc.all_tests.unwrap_or(false),
            dry_run,
            timeout_factor: fc.timeout_factor.unwrap_or(5.0),
            min_timeout_ms: fc.min_timeout_ms.unwrap_or(4000),
            baseline_timeout_secs: fc.baseline_timeout_secs.unwrap_or(120),
            format: OutputFormat::Json,
            output_path: None,
            github_annotations: false,
            use_color: false,
            show_all: true,
            isolated,
            no_default_ignore: fc.no_default_ignore.unwrap_or(false),
            no_cache: fc.no_cache.unwrap_or(false),
            no_hollow: false,
            ignore_globs: fc.ignore,
        })
    }
}
