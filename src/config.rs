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

    /// Diff mode: only mutate changed files under this path or glob, resolved like --files (repeatable). Changed tests are audited wherever they are
    #[arg(long, value_name = "PATH", conflicts_with = "files")]
    pub include: Vec<String>,

    /// Diff mode: skip changed files under this path or glob, resolved like --files (repeatable)
    #[arg(long, value_name = "PATH", conflicts_with = "files")]
    pub exclude: Vec<String>,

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
        #[arg(required_unless_present = "finding")]
        key: Option<String>,
        /// Accept an audit finding by the key `brakecheck audit` shows next to it, instead of a mutant
        #[arg(long, value_name = "KEY", conflicts_with_all = ["key", "file"])]
        finding: Option<String>,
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
    /// Python interpreter for pytest/unittest runs (absolute, repo-relative, or a name on PATH)
    pub python: Option<String>,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcceptedMutant {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    pub reason: String,
}

/// An accepted audit finding (`[[accept_finding]]`). `kind`, `file` and `test` are written for
/// the reader; when present they must agree with the finding the key matches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptedFindingEntry {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AcceptedSurvivorsFile {
    #[serde(default)]
    pub accept: Vec<AcceptedMutant>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accept_finding: Vec<AcceptedFindingEntry>,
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
        cur.write(&path)?;
        Ok(path)
    }

    /// Write (or update the reason of) the `[[accept_finding]]` entry for a keyed finding.
    pub fn add_finding_entry(
        repo_dir: &Path,
        finding: &crate::hollow::HollowFinding,
        reason: &str,
    ) -> Result<PathBuf> {
        let Some(key) = finding
            .key
            .as_deref()
            .filter(|_| finding.kind.is_acceptable())
        else {
            anyhow::bail!(
                "finding kind `{}` cannot be accepted",
                finding.kind.as_str()
            );
        };
        let r = reason.trim();
        if r.is_empty() {
            anyhow::bail!("--reason cannot be empty when accepting a finding");
        }
        let path = repo_dir.join(Self::FILENAME);
        let mut cur = Self::load(repo_dir)?;
        let entry = AcceptedFindingEntry {
            key: key.to_string(),
            kind: Some(finding.kind.as_str().to_string()),
            file: Some(finding.file.replace('\\', "/")),
            test: Some(finding.test_name.clone()),
            reason: r.to_string(),
        };
        if let Some(existing) = cur
            .accept_finding
            .iter_mut()
            .find(|e| e.key.trim().eq_ignore_ascii_case(key))
        {
            *existing = entry;
        } else {
            cur.accept_finding.push(entry);
        }
        cur.write(&path)?;
        Ok(path)
    }

    fn write(&self, path: &Path) -> Result<()> {
        let mut out = String::from(
            "# Accepted equivalent or intentional surviving mutants.\n# Managed by `brakecheck accept <key> --reason \"...\"`.\n",
        );
        if !self.accept_finding.is_empty() {
            out.push_str(
                "# Accepted audit findings: `brakecheck accept --finding <key> --reason \"...\"`.\n",
            );
        }
        out.push('\n');
        out.push_str(&toml::to_string_pretty(self)?);
        std::fs::write(path, out).with_context(|| format!("write {}", path.display()))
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
    pub(crate) no_default_ignore_cli: bool,
    pub no_cache: bool,
    pub no_hollow: bool,
    pub ignore_globs: Vec<String>,
    /// Diff-mode path filters (`--include` / `--exclude`), resolved to repo-relative paths/globs.
    pub include_paths: Vec<String>,
    pub exclude_paths: Vec<String>,
    /// `python` from `.brakecheck.toml`.
    pub python: Option<String>,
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
        named_dir_is_benchmarks: bool,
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
                        | ".tox"
                        | "site-packages"
                ) {
                    continue;
                }
                walk(
                    &p,
                    repo_canon,
                    ignore_globs,
                    no_default_ignore,
                    named_dir_is_benchmarks,
                    out,
                );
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
                if !no_default_ignore
                    && crate::is_default_ignored_in_dir(&rel, named_dir_is_benchmarks)
                {
                    continue;
                }
                out.insert(rel);
            }
        }
    }
    let named_dir_is_benchmarks = std::fs::canonicalize(dir)
        .ok()
        .and_then(|c| {
            c.strip_prefix(repo_canon)
                .ok()
                .map(|r| crate::is_benchmark_dir(&r.to_string_lossy()))
        })
        .unwrap_or(false);
    walk(
        dir,
        repo_canon,
        ignore_globs,
        no_default_ignore,
        named_dir_is_benchmarks,
        out,
    );
    Ok(())
}

/// The error for a named folder with nothing to mutate. When its source files are only skipped by
/// the default ignore list (a top-level `benches/` or `examples/`), it says so instead of
/// claiming the folder holds none.
fn empty_dir_error(
    canon: &Path,
    repo_canon: &Path,
    ignore_globs: &[String],
    no_default_ignore: bool,
    named: &str,
) -> anyhow::Error {
    let mut skipped = BTreeSet::new();
    if !no_default_ignore {
        let _ = collect_source_files_under_dir(canon, repo_canon, ignore_globs, true, &mut skipped);
    }
    if skipped.is_empty() {
        anyhow::anyhow!("directory '{named}' contains 0 supported source files")
    } else {
        let (files, them) = if skipped.len() == 1 {
            ("1 source file".to_string(), "it")
        } else {
            (format!("{} source files", skipped.len()), "them")
        };
        anyhow::anyhow!(
            "directory '{named}' has {files}, but the default ignore list skips {them}; pass --no-default-ignore to include {them}"
        )
    }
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

/// One `--files` / `--include` / `--exclude` entry resolved against the repo root.
enum ScopeEntry {
    /// Repo-relative glob (a leading `./` stripped), already known to match a source file.
    Glob(String),
    /// Existing file or directory inside the repo; `rel` is repo-relative (empty for the root).
    Path {
        canon: PathBuf,
        rel: String,
        is_dir: bool,
    },
}

/// Shared resolution for path arguments given on the command line: globs are tried relative to
/// the start directory (`-C` or the cwd) first and then to the repo root; plain paths resolve from
/// the start directory first, then the repo root. Errors name the entry that matched nothing.
struct ScopeResolver<'a> {
    start_dir: &'a Path,
    repo_root: &'a Path,
    repo_canon: PathBuf,
    start_rel: Option<String>,
    ignore_globs: &'a [String],
    no_default_ignore: bool,
    pool: Option<BTreeSet<String>>,
}

impl<'a> ScopeResolver<'a> {
    fn new(
        start_dir: &'a Path,
        repo_root: &'a Path,
        ignore_globs: &'a [String],
        no_default_ignore: bool,
    ) -> Self {
        let repo_canon =
            std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
        let start_canon =
            std::fs::canonicalize(start_dir).unwrap_or_else(|_| start_dir.to_path_buf());
        let start_rel = start_canon
            .strip_prefix(&repo_canon)
            .ok()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .filter(|s| !s.is_empty());
        Self {
            start_dir,
            repo_root,
            repo_canon,
            start_rel,
            ignore_globs,
            no_default_ignore,
            pool: None,
        }
    }

    /// Every supported source file in the repo (computed once).
    fn pool(&mut self) -> Result<&BTreeSet<String>> {
        if self.pool.is_none() {
            let mut s = BTreeSet::new();
            collect_source_files_under_dir(
                &self.repo_canon,
                &self.repo_canon,
                self.ignore_globs,
                self.no_default_ignore,
                &mut s,
            )?;
            self.pool = Some(s);
        }
        Ok(self.pool.as_ref().unwrap())
    }

    fn resolve(&mut self, trimmed: &str) -> Result<ScopeEntry> {
        if trimmed.contains('*') || trimmed.contains('?') || trimmed.contains('{') {
            let norm_pat = trimmed
                .replace('\\', "/")
                .trim_start_matches("./")
                .to_string();
            let sub_pat = self
                .start_rel
                .as_ref()
                .filter(|sub| !norm_pat.starts_with(&format!("{sub}/")) && norm_pat != **sub)
                .map(|sub| format!("{sub}/{norm_pat}"));
            let pool = self.pool()?;
            // Try cwd-relative glob first when run from a subdirectory, then fall back to repo-root-relative.
            for pat in sub_pat.into_iter().chain([norm_pat]) {
                if pool.iter().any(|rel| crate::glob_matches(&pat, rel)) {
                    return Ok(ScopeEntry::Glob(pat));
                }
            }
            anyhow::bail!(
                "glob pattern '{}' matched 0 supported source files",
                trimmed
            );
        }

        let p = Path::new(trimmed);
        let candidate = if p.is_absolute() {
            p.to_path_buf()
        } else {
            let from_start = self.start_dir.join(p);
            if from_start.exists() {
                from_start
            } else {
                self.repo_root.join(p)
            }
        };
        if !candidate.exists() {
            anyhow::bail!("file or directory not found: {}", candidate.display());
        }
        let canon = std::fs::canonicalize(&candidate)
            .with_context(|| format!("resolve {}", candidate.display()))?;
        let rel = canon
            .strip_prefix(&self.repo_canon)
            .map_err(|_| {
                anyhow::anyhow!(
                    "path '{}' is outside repository root '{}'",
                    trimmed,
                    self.repo_canon.display()
                )
            })?
            .to_string_lossy()
            .replace('\\', "/");
        let is_dir = canon.is_dir();
        Ok(ScopeEntry::Path { canon, rel, is_dir })
    }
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
    let mut resolver = ScopeResolver::new(start_dir, repo_root, ignore_globs, no_default_ignore);
    let mut resolved = BTreeSet::new();

    for trimmed in split_commas_outside_braces(raw_files) {
        match resolver.resolve(&trimmed)? {
            ScopeEntry::Glob(pat) => {
                for rel in resolver.pool()? {
                    if crate::glob_matches(&pat, rel) {
                        resolved.insert(rel.clone());
                    }
                }
            }
            ScopeEntry::Path {
                canon,
                is_dir: true,
                ..
            } => {
                let before = resolved.len();
                collect_source_files_under_dir(
                    &canon,
                    &resolver.repo_canon,
                    ignore_globs,
                    no_default_ignore,
                    &mut resolved,
                )?;
                if resolved.len() == before {
                    return Err(empty_dir_error(
                        &canon,
                        &resolver.repo_canon,
                        ignore_globs,
                        no_default_ignore,
                        &trimmed,
                    ));
                }
            }
            ScopeEntry::Path { rel, .. } => {
                resolved.insert(rel);
            }
        }
    }
    Ok(resolved.into_iter().collect())
}

/// Resolve `--include` / `--exclude` entries the same way `--files` resolves its entries, into
/// repo-relative paths or globs for matching changed files (a directory matches everything below it).
fn resolve_path_filters(
    start_dir: &Path,
    repo_root: &Path,
    raw: &[String],
    ignore_globs: &[String],
    no_default_ignore: bool,
    must_hold_sources: bool,
) -> Result<Vec<String>> {
    let mut resolver = ScopeResolver::new(start_dir, repo_root, ignore_globs, no_default_ignore);
    let mut out = Vec::new();
    for trimmed in split_commas_outside_braces(raw) {
        out.push(match resolver.resolve(&trimmed)? {
            ScopeEntry::Glob(pat) => pat,
            // `--include docs` must fail like `--files docs`, not pass as an empty scope.
            ScopeEntry::Path {
                canon,
                is_dir: true,
                ..
            } if must_hold_sources && {
                let mut found = BTreeSet::new();
                collect_source_files_under_dir(
                    &canon,
                    &resolver.repo_canon,
                    ignore_globs,
                    no_default_ignore,
                    &mut found,
                )?;
                found.is_empty()
            } =>
            {
                return Err(empty_dir_error(
                    &canon,
                    &resolver.repo_canon,
                    ignore_globs,
                    no_default_ignore,
                    &trimmed,
                ));
            }
            ScopeEntry::Path { rel, .. } if rel.is_empty() => "**".to_string(),
            ScopeEntry::Path { rel, .. } => rel,
        });
    }
    Ok(out)
}

impl RunOptions {
    pub fn from_cli(cli: &Cli) -> Result<Self> {
        let start_dir = std::fs::canonicalize(&cli.dir).unwrap_or_else(|_| cli.dir.clone());
        let repo_root =
            crate::git::find_repo_root(&start_dir).unwrap_or_else(|_| start_dir.clone());
        let fc: FileConfig = if cli.staged && cli.range.is_none() && cli.files.is_empty() {
            crate::git::DiffSnapshot::Index.read_toml(&repo_root, ".brakecheck.toml")?
        } else {
            FileConfig::load(&repo_root)?
        };
        let no_default_ignore = cli.no_default_ignore || fc.no_default_ignore.unwrap_or(false);
        let files = resolve_explicit_files(
            &start_dir,
            &repo_root,
            &cli.files,
            &fc.ignore,
            no_default_ignore,
        )?;
        let include_paths = resolve_path_filters(
            &start_dir,
            &repo_root,
            &cli.include,
            &fc.ignore,
            no_default_ignore,
            true,
        )?;
        let exclude_paths = resolve_path_filters(
            &start_dir,
            &repo_root,
            &cli.exclude,
            &fc.ignore,
            no_default_ignore,
            false,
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
            range: cli.range.clone().or(if cli.staged || cli.uncommitted {
                None
            } else {
                config_range
            }),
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
            no_default_ignore,
            no_default_ignore_cli: cli.no_default_ignore,
            no_cache: cli.no_cache || fc.no_cache.unwrap_or(false),
            no_hollow: cli.no_hollow,
            ignore_globs: fc.ignore,
            include_paths,
            exclude_paths,
            python: fc.python,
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
        let config_range = fc.base.map(|b| {
            if b.contains("..") {
                b
            } else {
                format!("{b}...HEAD")
            }
        });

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
            no_default_ignore,
            no_default_ignore_cli: false,
            no_cache: fc.no_cache.unwrap_or(false),
            no_hollow: false,
            ignore_globs: fc.ignore,
            include_paths: Vec::new(),
            exclude_paths: Vec::new(),
            python: fc.python,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hollow::{FindingKind, FindingSeverity, HollowFinding};

    fn keyed(kind: FindingKind, key: Option<&str>) -> HollowFinding {
        HollowFinding {
            file: "tests\\test_a.py".to_string(),
            line: 3,
            test_name: "test_runs".to_string(),
            severity: FindingSeverity::High,
            kind,
            detail: "d".to_string(),
            hint: "h".to_string(),
            key: key.map(str::to_string),
        }
    }

    #[test]
    fn both_writers_keep_both_tables_and_the_header() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        AcceptedSurvivorsFile::add_entry(root, "aaaa0001", None, "equivalent").unwrap();
        let only_mutants =
            std::fs::read_to_string(root.join(AcceptedSurvivorsFile::FILENAME)).unwrap();
        assert!(!only_mutants.contains("accept_finding"), "{only_mutants}");
        AcceptedSurvivorsFile::add_finding_entry(
            root,
            &keyed(FindingKind::ZeroAssertions, Some("bbbb0002")),
            "helper process",
        )
        .unwrap();
        AcceptedSurvivorsFile::add_entry(root, "aaaa0003", None, "equivalent too").unwrap();
        // Same key again updates the reason instead of adding an entry.
        AcceptedSurvivorsFile::add_finding_entry(
            root,
            &keyed(FindingKind::ZeroAssertions, Some("bbbb0002")),
            "helper process, relaunched",
        )
        .unwrap();
        let raw = std::fs::read_to_string(root.join(AcceptedSurvivorsFile::FILENAME)).unwrap();
        assert!(raw.starts_with("# Accepted equivalent or intentional surviving mutants.\n"));
        assert!(raw.contains("brakecheck accept --finding"), "{raw}");
        assert!(raw.contains("--reason \"...\"`.\n\n["), "{raw}");
        let f = AcceptedSurvivorsFile::load(root).unwrap();
        let mutant_keys: Vec<&str> = f.accept.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(mutant_keys, ["aaaa0001", "aaaa0003"]);
        assert_eq!(
            f.accept_finding,
            vec![AcceptedFindingEntry {
                key: "bbbb0002".to_string(),
                kind: Some("zero-assertions".to_string()),
                file: Some("tests/test_a.py".to_string()),
                test: Some("test_runs".to_string()),
                reason: "helper process, relaunched".to_string(),
            }]
        );
    }

    #[test]
    fn finding_writer_refuses_unacceptable_kinds_and_empty_reasons() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let path = root.join(AcceptedSurvivorsFile::FILENAME);
        let skipped = keyed(FindingKind::SuppressionAdded, Some("cccc0003"));
        assert!(AcceptedSurvivorsFile::add_finding_entry(root, &skipped, "x").is_err());
        let ok = keyed(FindingKind::ZeroAssertions, Some("cccc0004"));
        assert!(AcceptedSurvivorsFile::add_finding_entry(root, &ok, " ").is_err());
        let unkeyed = keyed(FindingKind::ZeroAssertions, None);
        assert!(AcceptedSurvivorsFile::add_finding_entry(root, &unkeyed, "x").is_err());
        assert!(!path.exists());
    }

    #[test]
    fn a_file_with_only_mutant_entries_loads_as_before() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join(AcceptedSurvivorsFile::FILENAME),
            "[[accept]]\nkey = \"aaaa0001\"\nreason = \"eq\"\n",
        )
        .unwrap();
        let f = AcceptedSurvivorsFile::load(tmp.path()).unwrap();
        assert_eq!(f.accept.len(), 1);
        assert!(f.accept_finding.is_empty());
        assert!(f.is_accepted("aaaa0001", "x.py"));
    }
}
