use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Parser, Debug, Clone)]
#[command(
    name = "brakecheck",
    version,
    about = "Brake-check your tests before you ship. Fast polyglot diff mutation testing & whole-repo test-integrity audit.",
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

    /// Audit specific file(s), directories, or globs instead of a git diff (repeatable or comma-separated)
    #[arg(long)]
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
    /// Scan the entire repository (or given paths/globs) for hollow, skipped, tautological, and self-mocking tests (<1s, no test execution)
    Audit {
        /// Optional paths, directories, or globs to restrict the audit (defaults to entire repository)
        #[arg(value_name = "PATHS")]
        paths: Vec<String>,
        /// Repository root directory
        #[arg(short = 'C', long, default_value = ".")]
        dir: PathBuf,
        /// Output format
        #[arg(short = 'f', long, value_enum, default_value_t = OutputFormat::Terminal)]
        format: OutputFormat,
        /// Write formatted report to a file instead of stdout
        #[arg(short = 'o', long, value_name = "PATH")]
        output: Option<PathBuf>,
        /// Fail (exit 1) if any high-severity test-integrity finding is detected
        #[arg(long)]
        fail_on_hollow: bool,
        /// Minimum test health score percentage required to pass (exit 1 if below)
        #[arg(long)]
        fail_under: Option<f64>,
        /// Emit GitHub Actions inline annotations
        #[arg(long)]
        github_annotations: bool,
        /// Disable ANSI color output
        #[arg(long)]
        no_color: bool,
        /// Show every finding instead of capping terminal output
        #[arg(long)]
        all: bool,
        /// Include existing inline/file suppression directives as low-severity findings
        #[arg(long)]
        include_suppressions: bool,
    },
    /// Accept an equivalent or intentional surviving mutant in .brakecheck-accept.toml with a documented reason
    Accept {
        /// 8-character stable mutant key shown in brakecheck output (e.g. 439733fc)
        key: String,
        /// Required reason explaining why this surviving mutant is equivalent or intentionally accepted
        #[arg(short = 'r', long)]
        reason: String,
        /// Optional relative file path for clarity in .brakecheck-accept.toml
        #[arg(long)]
        file: Option<String>,
        /// Repository root directory
        #[arg(short = 'C', long, default_value = ".")]
        dir: PathBuf,
    },
    /// Start stdio JSON-RPC 2.0 MCP server for coding agents (Claude Code, Codex, Cursor, T3 Code)
    Mcp,
    /// Generate starter configuration (GitHub Action, .brakecheck.toml, agent SKILL.md, hooks, or MCP snippet)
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
    pub const FILENAME: &'static str = ".brakecheck.toml";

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcceptedMutant {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AcceptedSurvivorsFile {
    #[serde(default)]
    pub accept: Vec<AcceptedMutant>,
}

impl AcceptedSurvivorsFile {
    pub const FILENAME: &'static str = ".brakecheck-accept.toml";

    pub fn load(repo_dir: &Path) -> Result<Self> {
        let path = repo_dir.join(Self::FILENAME);
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        toml::from_str(&raw).with_context(|| format!("parse {}", path.display()))
    }

    pub fn is_accepted(&self, key: &str, rel_file: &str) -> bool {
        let k_low = key.trim().to_ascii_lowercase();
        if k_low.len() != 8 {
            return false;
        }
        self.accept.iter().any(|entry| {
            let ek = entry.key.trim().to_ascii_lowercase();
            let key_ok = ek.len() == 8 && ek == k_low;
            let file_ok = entry
                .file
                .as_deref()
                .map(|f| f.trim().is_empty() || f.trim().replace('\\', "/") == rel_file)
                .unwrap_or(true);
            let reason_ok = !entry.reason.trim().is_empty();
            key_ok && file_ok && reason_ok
        })
    }

    pub fn add_entry(
        repo_dir: &Path,
        key: &str,
        file: Option<String>,
        reason: &str,
    ) -> Result<PathBuf> {
        let k = key.trim().to_ascii_lowercase();
        if k.len() != 8 || !k.chars().all(|c| c.is_ascii_hexdigit()) {
            anyhow::bail!(
                "invalid mutant key '{key}': expected an exact 8-character hex key shown in brakecheck output"
            );
        }
        let r = reason.trim();
        if r.is_empty() {
            anyhow::bail!("--reason cannot be empty when accepting a surviving mutant");
        }
        let path = repo_dir.join(Self::FILENAME);
        let mut cur = Self::load(repo_dir)?;
        if let Some(existing) = cur
            .accept
            .iter_mut()
            .find(|e| e.key.trim().eq_ignore_ascii_case(&k))
        {
            existing.reason = r.to_string();
            if file.is_some() {
                existing.file = file;
            }
        } else {
            cur.accept.push(AcceptedMutant {
                key: k,
                file,
                reason: r.to_string(),
            });
        }
        let mut out = String::from(
            "# Accepted equivalent or intentional surviving mutants.\n# Managed by `brakecheck accept <key> --reason \"...\"`.\n\n",
        );
        out.push_str(&toml::to_string_pretty(&cur)?);
        std::fs::write(&path, out).with_context(|| format!("write {}", path.display()))?;
        Ok(path)
    }
}

/// Verdict-relevant settings given on the command line (or by the MCP caller). They are kept
/// apart from `.brakecheck.toml` values so the file's share can be re-read from a trusted
/// revision without losing what the caller asked for.
#[derive(Debug, Clone, Default)]
pub struct GateOverrides {
    pub cmds: Vec<String>,
    pub max_mutants: Option<usize>,
    pub default_max_mutants: usize,
    pub fail_under: Option<f64>,
    pub fail_on_hollow: bool,
    pub all_tests: bool,
    pub no_default_ignore: bool,
    pub timeout_factor: Option<f64>,
    pub min_timeout_ms: Option<u64>,
    pub baseline_timeout_secs: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub repo_dir: PathBuf,
    /// Diff range given explicitly by the caller. `base` from the config file is `config_base`.
    pub range: Option<String>,
    /// `base` from `.brakecheck.toml`: the branch base for auto-detection, never an override of
    /// `--staged`, `--uncommitted` or an explicit range.
    pub config_base: Option<String>,
    pub gate_overrides: GateOverrides,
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

fn collect_source_files_under_dir(
    dir: &Path,
    repo_canon: &Path,
    ignore_globs: &[String],
    no_default_ignore: bool,
    out: &mut BTreeSet<String>,
) -> Result<()> {
    fn walk(
        cur: &Path,
        repo_canon: &Path,
        ignore_globs: &[String],
        no_default_ignore: bool,
        out: &mut BTreeSet<String>,
    ) {
        let Ok(rd) = std::fs::read_dir(cur) else {
            return;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if p.is_dir() {
                if matches!(
                    name.as_str(),
                    ".git"
                        | ".brakecheck"
                        | "node_modules"
                        | ".venv"
                        | "venv"
                        | "target"
                        | "dist"
                        | "build"
                        | ".next"
                        | ".nuxt"
                        | "__pycache__"
                ) {
                    continue;
                }
                walk(&p, repo_canon, ignore_globs, no_default_ignore, out);
            } else if p.is_file()
                && let Ok(canon) = std::fs::canonicalize(&p)
                && let Ok(rel_p) = canon.strip_prefix(repo_canon)
            {
                let rel = rel_p.to_string_lossy().replace('\\', "/");
                if crate::mutant::LanguageId::from_path(&rel).is_none()
                    || crate::git::is_test_file(&rel)
                {
                    continue;
                }
                if ignore_globs.iter().any(|g| crate::glob_matches(g, &rel)) {
                    continue;
                }
                if !no_default_ignore && crate::is_default_ignored_path(&rel) {
                    continue;
                }
                out.insert(rel);
            }
        }
    }
    walk(dir, repo_canon, ignore_globs, no_default_ignore, out);
    Ok(())
}

/// Split comma-separated `--files` values ONLY outside `{...}` brace groups so brace globs like
/// `src/**/*.{ts,py}` stay intact while `--files a.ts,b.ts` continues to work.
fn split_commas_outside_braces(raw_files: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for raw in raw_files {
        let mut depth = 0usize;
        let mut cur = String::new();
        for ch in raw.chars() {
            match ch {
                '{' => {
                    depth += 1;
                    cur.push(ch);
                }
                '}' => {
                    depth = depth.saturating_sub(1);
                    cur.push(ch);
                }
                ',' if depth == 0 => {
                    let t = cur.trim();
                    if !t.is_empty() {
                        out.push(t.to_string());
                    }
                    cur.clear();
                }
                _ => cur.push(ch),
            }
        }
        let t = cur.trim();
        if !t.is_empty() {
            out.push(t.to_string());
        }
    }
    out
}

/// Resolve explicit `--files` entries supporting regular files, directories (recursively expanded),
/// and glob patterns (including cwd-relative globs and brace globs like `src/**/*.{ts,py}`).
fn resolve_explicit_files(
    start_dir: &Path,
    repo_root: &Path,
    raw_files: &[String],
    ignore_globs: &[String],
    no_default_ignore: bool,
) -> Result<Vec<String>> {
    let repo_canon = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let start_canon = std::fs::canonicalize(start_dir).unwrap_or_else(|_| start_dir.to_path_buf());
    let start_rel = start_canon
        .strip_prefix(&repo_canon)
        .ok()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .filter(|s| !s.is_empty());
    let mut resolved = BTreeSet::new();
    let mut all_repo_source_files: Option<BTreeSet<String>> = None;

    for trimmed in split_commas_outside_braces(raw_files) {
        if trimmed.contains('*') || trimmed.contains('?') || trimmed.contains('{') {
            let norm_pat = trimmed
                .replace('\\', "/")
                .trim_start_matches("./")
                .to_string();
            let pool = match &all_repo_source_files {
                Some(p) => p,
                None => {
                    let mut s = BTreeSet::new();
                    collect_source_files_under_dir(
                        &repo_canon,
                        &repo_canon,
                        ignore_globs,
                        no_default_ignore,
                        &mut s,
                    )?;
                    all_repo_source_files = Some(s);
                    all_repo_source_files.as_ref().unwrap()
                }
            };
            // Try cwd-relative glob first when run from a subdirectory, then fall back to repo-root-relative.
            let mut matched_any = false;
            if let Some(ref sub) = start_rel
                && !norm_pat.starts_with(&format!("{sub}/"))
                && norm_pat != *sub
            {
                let sub_pat = format!("{sub}/{norm_pat}");
                for rel in pool {
                    if crate::glob_matches(&sub_pat, rel) {
                        resolved.insert(rel.clone());
                        matched_any = true;
                    }
                }
            }
            if !matched_any {
                for rel in pool {
                    if crate::glob_matches(&norm_pat, rel) {
                        resolved.insert(rel.clone());
                        matched_any = true;
                    }
                }
            }
            if !matched_any {
                anyhow::bail!(
                    "glob pattern '{}' matched 0 supported source files",
                    trimmed
                );
            }
            continue;
        }

        let p = Path::new(&trimmed);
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
            anyhow::bail!("file or directory not found: {}", candidate.display());
        }
        let canon = std::fs::canonicalize(&candidate)
            .with_context(|| format!("resolve {}", candidate.display()))?;
        let rel = canon.strip_prefix(&repo_canon).map_err(|_| {
            anyhow::anyhow!(
                "path '{}' is outside repository root '{}'",
                trimmed,
                repo_canon.display()
            )
        })?;
        if canon.is_dir() {
            let before = resolved.len();
            collect_source_files_under_dir(
                &canon,
                &repo_canon,
                ignore_globs,
                no_default_ignore,
                &mut resolved,
            )?;
            if resolved.len() == before {
                anyhow::bail!("directory '{}' contains 0 supported source files", trimmed);
            }
        } else {
            resolved.insert(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(resolved.into_iter().collect())
}

impl RunOptions {
    pub fn from_cli(cli: &Cli) -> Result<Self> {
        let start_dir = std::fs::canonicalize(&cli.dir).unwrap_or_else(|_| cli.dir.clone());
        let repo_root =
            crate::git::find_repo_root(&start_dir).unwrap_or_else(|_| start_dir.clone());
        let fc = FileConfig::load(&repo_root)?;
        let no_default_ignore = cli.no_default_ignore || fc.no_default_ignore.unwrap_or(false);
        let files = resolve_explicit_files(
            &start_dir,
            &repo_root,
            &cli.files,
            &fc.ignore,
            no_default_ignore,
        )?;

        let default_workers = std::thread::available_parallelism()
            .map(|n| n.get().saturating_sub(1).clamp(1, 6))
            .unwrap_or(4);

        let workers_explicit =
            cli.workers.is_some_and(|w| w > 0) || fc.workers.is_some_and(|w| w > 0);
        let workers = match cli.workers {
            Some(0) | None => fc.workers.unwrap_or(default_workers).max(1),
            Some(w) => w,
        };

        let no_color_env = no_color_env_set();
        let is_tty = std::io::IsTerminal::is_terminal(&std::io::stdout());
        let use_color = !cli.no_color && !no_color_env && is_tty && cli.output.is_none();

        for c in &cli.cmd {
            if c.trim().is_empty() {
                anyhow::bail!("--cmd cannot be empty");
            }
        }

        let isolated = if cli.in_place {
            false
        } else if cli.isolated {
            true
        } else if let Some(ip) = fc.in_place {
            !ip
        } else {
            fc.isolated.unwrap_or(true)
        };

        let mut opts = Self {
            repo_dir: repo_root,
            range: cli.range.clone(),
            config_base: fc.base.clone(),
            gate_overrides: GateOverrides {
                cmds: cli.cmd.clone(),
                max_mutants: cli.max_mutants,
                default_max_mutants: 40,
                fail_under: cli.fail_under,
                fail_on_hollow: cli.fail_on_hollow,
                all_tests: cli.all_tests,
                no_default_ignore: cli.no_default_ignore,
                timeout_factor: cli.timeout_factor,
                min_timeout_ms: cli.min_timeout_ms,
                baseline_timeout_secs: cli.baseline_timeout_secs,
            },
            files,
            staged: cli.staged,
            uncommitted: cli.uncommitted,
            only: cli.only.clone(),
            max_mutants: 0,
            workers,
            workers_explicit,
            fail_under: None,
            fail_on_hollow: false,
            cmds: Vec::new(),
            all_tests: false,
            dry_run: cli.dry_run,
            timeout_factor: 0.0,
            min_timeout_ms: 0,
            baseline_timeout_secs: 0,
            format: cli.format,
            output_path: cli.output.clone(),
            github_annotations: cli.github_annotations,
            use_color,
            show_all: cli.all,
            isolated,
            no_default_ignore: false,
            no_cache: cli.no_cache || fc.no_cache.unwrap_or(false),
            no_hollow: cli.no_hollow,
            ignore_globs: Vec::new(),
        };
        opts.apply_gate_config(&fc);
        Ok(opts)
    }

    /// Fill every verdict-relevant setting from `fc`, with caller overrides on top. Called once
    /// with the working-tree config, and again with the base revision's config when the diff
    /// under test edits `.brakecheck.toml` itself.
    pub fn apply_gate_config(&mut self, fc: &FileConfig) {
        let ov = &self.gate_overrides;
        self.cmds = if !ov.cmds.is_empty() {
            ov.cmds.clone()
        } else if !fc.cmds.is_empty() {
            fc.cmds.clone()
        } else {
            fc.cmd.clone().into_iter().collect()
        };
        self.max_mutants = ov
            .max_mutants
            .or(fc.max_mutants)
            .unwrap_or(ov.default_max_mutants);
        self.fail_under = ov.fail_under.or(fc.fail_under);
        self.fail_on_hollow = ov.fail_on_hollow || fc.fail_on_hollow.unwrap_or(false);
        self.all_tests = ov.all_tests || fc.all_tests.unwrap_or(false);
        self.no_default_ignore = ov.no_default_ignore || fc.no_default_ignore.unwrap_or(false);
        self.timeout_factor = ov.timeout_factor.or(fc.timeout_factor).unwrap_or(5.0);
        self.min_timeout_ms = ov.min_timeout_ms.or(fc.min_timeout_ms).unwrap_or(4000);
        self.baseline_timeout_secs = ov
            .baseline_timeout_secs
            .or(fc.baseline_timeout_secs)
            .unwrap_or(120);
        self.ignore_globs = fc.ignore.clone();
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
        let no_default_ignore = fc.no_default_ignore.unwrap_or(false);
        let files = resolve_explicit_files(
            &start_dir,
            &repo_root,
            &files,
            &fc.ignore,
            no_default_ignore,
        )?;

        let default_workers = std::thread::available_parallelism()
            .map(|n| n.get().saturating_sub(1).clamp(1, 6))
            .unwrap_or(4);
        let isolated = if let Some(ip) = fc.in_place {
            !ip
        } else {
            fc.isolated.unwrap_or(true)
        };

        let mut opts = Self {
            repo_dir: repo_root,
            range,
            config_base: fc.base.clone(),
            gate_overrides: GateOverrides {
                max_mutants,
                default_max_mutants: 30,
                fail_under,
                ..GateOverrides::default()
            },
            files,
            staged: false,
            uncommitted: false,
            only,
            max_mutants: 0,
            workers: fc.workers.unwrap_or(default_workers).max(1),
            workers_explicit: fc.workers.is_some_and(|w| w > 0),
            fail_under: None,
            fail_on_hollow: false,
            cmds: Vec::new(),
            all_tests: false,
            dry_run,
            timeout_factor: 0.0,
            min_timeout_ms: 0,
            baseline_timeout_secs: 0,
            format: OutputFormat::Json,
            output_path: None,
            github_annotations: false,
            use_color: false,
            show_all: true,
            isolated,
            no_default_ignore: false,
            no_cache: fc.no_cache.unwrap_or(false),
            no_hollow: false,
            ignore_globs: Vec::new(),
        };
        opts.apply_gate_config(&fc);
        Ok(opts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_options_take_gate_settings_from_the_config_file_under_caller_overrides() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join(FileConfig::FILENAME),
            "base = \"develop\"\nfail_under = 70\nmax_mutants = 5\ncmd = \"make test\"\nignore = [\"gen/**\"]\nmin_timeout_ms = 9000\n",
        )
        .unwrap();
        let dir = tmp.path().to_path_buf();

        let from_file =
            RunOptions::for_mcp(dir.clone(), None, Vec::new(), Vec::new(), None, None, true)
                .unwrap();
        assert_eq!(from_file.range, None, "`base` is not an explicit range");
        assert_eq!(from_file.config_base.as_deref(), Some("develop"));
        assert_eq!(from_file.fail_under, Some(70.0));
        assert_eq!(from_file.max_mutants, 5);
        assert_eq!(from_file.cmds, vec!["make test".to_string()]);
        assert_eq!(from_file.ignore_globs, vec!["gen/**".to_string()]);
        assert_eq!(from_file.min_timeout_ms, 9000);
        assert_eq!(from_file.timeout_factor, 5.0);

        let overridden = RunOptions::for_mcp(
            dir,
            None,
            Vec::new(),
            Vec::new(),
            Some(12),
            Some(90.0),
            true,
        )
        .unwrap();
        assert_eq!(overridden.max_mutants, 12);
        assert_eq!(overridden.fail_under, Some(90.0));

        // Re-reading the file's share from another revision keeps the caller's overrides.
        let mut reapplied = overridden.clone();
        reapplied.apply_gate_config(&FileConfig::default());
        assert_eq!(reapplied.max_mutants, 12);
        assert_eq!(reapplied.fail_under, Some(90.0));
        assert!(reapplied.cmds.is_empty());
        assert!(reapplied.ignore_globs.is_empty());
        assert_eq!(reapplied.min_timeout_ms, 4000);

        let empty = tempfile::tempdir().unwrap();
        let defaults = RunOptions::for_mcp(
            empty.path().to_path_buf(),
            None,
            Vec::new(),
            Vec::new(),
            None,
            None,
            true,
        )
        .unwrap();
        assert_eq!(defaults.max_mutants, 30);
        assert_eq!(defaults.fail_under, None);
    }

    #[test]
    fn cmds_list_wins_over_single_cmd_and_cli_cmd_wins_over_both() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join(FileConfig::FILENAME),
            "cmd = \"make unit\"\ncmds = [\"make fast\", \"make slow\"]\n",
        )
        .unwrap();
        let dir = tmp.path().to_str().unwrap();

        let from_file = RunOptions::from_cli(&Cli::parse_from(["brakecheck", "-C", dir])).unwrap();
        assert_eq!(from_file.cmds, vec!["make fast", "make slow"]);
        assert_eq!(from_file.max_mutants, 40);

        let from_cli = RunOptions::from_cli(&Cli::parse_from([
            "brakecheck",
            "-C",
            dir,
            "--cmd",
            "make mine",
        ]))
        .unwrap();
        assert_eq!(from_cli.cmds, vec!["make mine"]);

        let blank = RunOptions::from_cli(&Cli::parse_from(["brakecheck", "-C", dir, "--cmd", " "]));
        assert!(
            blank.is_err_and(|e| e.to_string().contains("--cmd cannot be empty")),
            "a blank --cmd must be rejected"
        );
    }
}
