use crate::mutant::{LanguageId, Mutant, MutantOutcome, MutantStatus, clean_snippet};
use crate::schemata::{ENV_VAR, PROBE_ENV_VAR};
use anyhow::{Context, Result};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Captured output keeps the start and the end of a noisy run: runners print the failing test
/// and the summary last, so a head-only capture loses exactly the part that explains a failure.
const HEAD_CAPTURE_BYTES: usize = 64 * 1024;
const TAIL_CAPTURE_BYTES: usize = 192 * 1024;

static ACTIVE_PGIDS: OnceLock<Mutex<BTreeSet<i32>>> = OnceLock::new();
static E2E_SERIAL_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn active_pgids() -> &'static Mutex<BTreeSet<i32>> {
    ACTIVE_PGIDS.get_or_init(|| Mutex::new(BTreeSet::new()))
}

fn e2e_serial_lock() -> &'static Mutex<()> {
    E2E_SERIAL_LOCK.get_or_init(|| Mutex::new(()))
}

fn is_browser_e2e_step(program: &str, args: &[String]) -> bool {
    let matches_kw = |s: &str| {
        let low = s.to_ascii_lowercase();
        low.contains("playwright")
            || low.contains("cypress")
            || low.contains("puppeteer")
            || low.contains("selenium")
            || low.contains("webdriver")
            || low.contains("wdio")
            || low
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|tok| tok == "e2e")
    };
    matches_kw(program) || args.iter().any(|a| matches_kw(a))
}

pub fn kill_active_children() {
    #[cfg(unix)]
    {
        if let Ok(set) = active_pgids().lock() {
            for &pgid in set.iter() {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(-pgid),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
        }
    }
    #[cfg(windows)]
    {
        if let Ok(set) = active_pgids().lock() {
            for &pid in set.iter() {
                let _ = Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}

pub type PrebuiltBinary = (PathBuf, Vec<String>, PathBuf, Vec<(String, String)>);

#[derive(Debug, Clone)]
pub enum ExecPlan {
    Shell {
        label: String,
        program: String,
        args: Vec<String>,
        cwd: PathBuf,
        extra_env: Vec<(String, String)>,
        is_custom_cmd: bool,
        allow_zero_test_fast_path: bool,
    },
    /// Tiered fail-fast sequence of shell commands (e.g. fast Vitest first, then Playwright only on survivors).
    ShellChain {
        label: String,
        steps: Vec<(String, Vec<String>, PathBuf)>,
        extra_env: Vec<(String, String)>,
        is_custom_cmd: bool,
    },
    PrebuiltBinaries {
        label: String,
        /// `(executable_path, args, working_dir, extra_env)`
        binaries: Vec<PrebuiltBinary>,
        _keepalive_dir: Option<PathBuf>,
    },
}

fn rebase_path(p: &Path, from_root: &Path, to_root: &Path) -> PathBuf {
    if let Ok(rel) = p.strip_prefix(from_root) {
        to_root.join(rel)
    } else {
        p.to_path_buf()
    }
}

fn rebase_env_list(
    env: &[(String, String)],
    from_root: &Path,
    to_root: &Path,
) -> Vec<(String, String)> {
    let from_s = from_root.to_string_lossy();
    let to_s = to_root.to_string_lossy();
    env.iter()
        .map(|(k, v)| {
            if k == "CARGO_MANIFEST_DIR" || k == "PYTHONPATH" {
                (k.clone(), v.replace(from_s.as_ref(), to_s.as_ref()))
            } else {
                (k.clone(), v.clone())
            }
        })
        .collect()
}

impl ExecPlan {
    pub fn is_custom_cmd(&self) -> bool {
        match self {
            Self::Shell { is_custom_cmd, .. } | Self::ShellChain { is_custom_cmd, .. } => {
                *is_custom_cmd
            }
            Self::PrebuiltBinaries { .. } => false,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Shell { label, .. } => label,
            Self::ShellChain { label, .. } => label,
            Self::PrebuiltBinaries { label, .. } => label,
        }
    }

    /// A plan that runs only `failed_test` (as the runner printed it), for the runners that can
    /// select one test by name: built-in pytest plans and the precompiled Go and Rust test
    /// binaries. Custom commands and every other runner return `None`.
    pub fn single_test_plan(&self, failed_test: &str) -> Option<Self> {
        let test = failed_test.trim();
        if test.is_empty() {
            return None;
        }
        if let Some(one) = self.unittest_single_test_plan(test) {
            return Some(one);
        }
        match self {
            Self::Shell {
                label,
                program,
                args,
                cwd,
                extra_env,
                is_custom_cmd: false,
                ..
            } => {
                // Built-in pytest plans are `... pytest -q -x [test files]`.
                let pytest_at = args.iter().position(|a| a == "pytest")?;
                let x_at = args.iter().position(|a| a == "-x")?;
                if x_at < pytest_at || !test.contains("::") {
                    return None;
                }
                let mut one = args[..=x_at].to_vec();
                one.push(test.to_string());
                Some(Self::Shell {
                    label: format!("{label} [{test}]"),
                    program: program.clone(),
                    args: one,
                    cwd: cwd.clone(),
                    extra_env: extra_env.clone(),
                    is_custom_cmd: false,
                    allow_zero_test_fast_path: false,
                })
            }
            Self::PrebuiltBinaries {
                label,
                binaries,
                _keepalive_dir,
            } => {
                let one: Vec<String> = if label.starts_with("go test") {
                    // `TestName/subtest` selects by its top-level test.
                    let top = test.split('/').next().unwrap_or(test);
                    if top.is_empty() || !top.chars().all(|c| c.is_alphanumeric() || c == '_') {
                        return None;
                    }
                    vec![
                        "-test.failfast".into(),
                        "-test.run".into(),
                        format!("^{top}$"),
                    ]
                } else if label.starts_with("cargo test") {
                    // Only the standard libtest harness understands `--exact`.
                    if test.contains(char::is_whitespace)
                        || binaries
                            .iter()
                            .any(|(_, a, _, _)| a.as_slice() != ["--quiet"])
                    {
                        return None;
                    }
                    vec!["--quiet".into(), "--exact".into(), test.to_string()]
                } else {
                    return None;
                };
                Some(Self::PrebuiltBinaries {
                    label: format!("{label} [{test}]"),
                    binaries: binaries
                        .iter()
                        .map(|(bin, _, cwd, env)| {
                            (bin.clone(), one.clone(), cwd.clone(), env.clone())
                        })
                        .collect(),
                    _keepalive_dir: _keepalive_dir.clone(),
                })
            }
            _ => None,
        }
    }

    /// A plan that runs only the test that failed for `o`. Built-in Vitest and Jest plans need
    /// the file and the names the runner printed (`failed_test_file`, `failed_test_names`); every
    /// other plan goes by `failed_test` (`single_test_plan`). Custom commands never have one.
    pub fn single_test_plan_for(&self, o: &MutantOutcome) -> Option<Self> {
        if let Some(js) = self.js_runner() {
            let file = o.failed_test_file.as_deref()?;
            return self.js_single_test_plan(js, file, &o.failed_test_names);
        }
        self.single_test_plan(o.failed_test.as_deref()?)
    }

    /// `Some("vitest")` or `Some("jest")` for the built-in plans of those runners.
    fn js_runner(&self) -> Option<&'static str> {
        match self {
            Self::Shell {
                label,
                is_custom_cmd: false,
                ..
            } => {
                if label == "vitest" || label.starts_with("vitest related ") {
                    Some("vitest")
                } else if label == "jest" || label == "jest --findRelatedTests" {
                    Some("jest")
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Built-in Vitest plans are `[--no-install vitest] (related <files> --run | run) <flags>
    /// [--passWithNoTests]`; the single test is `run <file> <flags> -t <name>`. Built-in Jest
    /// plans are `[--no-install jest] --bail --silent --maxWorkers=2 <flags>
    /// [--findRelatedTests --passWithNoTests <files>]`; the single test is `<flags> <file> -t
    /// <name>`. `-t` takes a regex matched against the full name (the `describe` names and the
    /// test's own name joined with spaces), so every name is escaped and the whole is anchored.
    fn js_single_test_plan(&self, runner: &str, file: &str, names: &[String]) -> Option<Self> {
        let Self::Shell {
            label,
            program,
            args,
            cwd,
            extra_env,
            ..
        } = self
        else {
            return None;
        };
        if file.trim().is_empty() || names.is_empty() || names.iter().any(|n| n.is_empty()) {
            return None;
        }
        // The runner prints `a > b` (Vitest) or `a › b` (Jest) between names, and a name can
        // hold that separator itself; either way the full name has a space there.
        let sep = if runner == "vitest" {
            " (?:> )?"
        } else {
            " (?:› )?"
        };
        let name_re = format!(
            "^{}$",
            names
                .iter()
                .map(|n| escape_js_regex(n))
                .collect::<Vec<_>>()
                .join(sep)
        );
        let mut rest = args.as_slice();
        let mut one: Vec<String> = Vec::new();
        if rest.first().map(String::as_str) == Some("--no-install") {
            if rest.get(1).map(String::as_str) != Some(runner) {
                return None;
            }
            one.extend(rest[..2].iter().cloned());
            rest = &rest[2..];
        }
        if runner == "vitest" {
            match rest.first().map(String::as_str) {
                Some("related") => {
                    rest = &rest[1..];
                    while rest.first().is_some_and(|a| !a.starts_with('-')) {
                        rest = &rest[1..];
                    }
                }
                Some("run") => rest = &rest[1..],
                _ => return None,
            }
            one.extend(["run".to_string(), file.to_string()]);
            one.extend(
                rest.iter()
                    .filter(|a| !matches!(a.as_str(), "--run" | "--passWithNoTests"))
                    .cloned(),
            );
        } else {
            let end = rest
                .iter()
                .position(|a| a == "--findRelatedTests")
                .unwrap_or(rest.len());
            one.extend(rest[..end].iter().cloned());
            // A path pattern, matched as a regex against the test file's path.
            one.push(format!("{}$", escape_js_regex(file)));
        }
        one.extend(["-t".to_string(), name_re]);
        Some(Self::Shell {
            label: format!("{label} [{file} > {}]", names.join(" > ")),
            program: program.clone(),
            args: one,
            cwd: cwd.clone(),
            extra_env: extra_env.clone(),
            is_custom_cmd: false,
            allow_zero_test_fast_path: false,
        })
    }

    /// The built-in unittest plan is `python -m unittest discover -f [-s <dir>]`, and it names a
    /// failing test `pkg.module.Class.test` relative to `<dir>` (the current directory without
    /// `-s`). The single test is `discover -f -s <dir of module> -t <dir> -p <module>.py -k
    /// *<name>`: `-t` keeps the names and imports as they were, and a pattern with `*` is
    /// matched against the whole name, so it selects that one test in that one file.
    fn unittest_single_test_plan(&self, test: &str) -> Option<Self> {
        let Self::Shell {
            label,
            program,
            args,
            cwd,
            extra_env,
            is_custom_cmd: false,
            ..
        } = self
        else {
            return None;
        };
        let at = args.iter().position(|a| a == "unittest")?;
        if args.get(at + 1).map(String::as_str) != Some("discover") {
            return None;
        }
        let mut start = ".".to_string();
        let mut kept: Vec<String> = Vec::new();
        let mut it = args[at + 2..].iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "-s" => start = it.next()?.clone(),
                "-p" | "-t" | "-k" => return None,
                _ => kept.push(a.clone()),
            }
        }
        let parts: Vec<&str> = test.split('.').collect();
        if parts.len() < 3
            || parts
                .iter()
                .any(|p| p.is_empty() || !p.chars().all(|c| c.is_alphanumeric() || c == '_'))
        {
            return None;
        }
        // `module.Class.test`: the module is everything before the last two parts.
        let module = &parts[..parts.len() - 2];
        let (file_stem, dirs) = module.split_last()?;
        let mut dir = start.trim_end_matches('/').to_string();
        for d in dirs {
            dir.push('/');
            dir.push_str(d);
        }
        let file_name = format!("{file_stem}.py");
        if !cwd.join(&dir).join(&file_name).is_file() {
            return None;
        }
        let mut one = args[..at + 2].to_vec();
        one.extend(kept);
        one.extend([
            "-s".to_string(),
            dir,
            "-t".to_string(),
            start,
            "-p".to_string(),
            file_name,
            "-k".to_string(),
            format!("*{test}"),
        ]);
        Some(Self::Shell {
            label: format!("{label} [{test}]"),
            program: program.clone(),
            args: one,
            cwd: cwd.clone(),
            extra_env: extra_env.clone(),
            is_custom_cmd: false,
            allow_zero_test_fast_path: false,
        })
    }

    /// True when the command was given the shadow copy's vitest wrapper config.
    pub fn uses_vitest_shadow_config(&self) -> bool {
        match self {
            Self::Shell { args, .. } => args.iter().any(|a| a.contains(VITEST_SHADOW_CONFIG)),
            _ => false,
        }
    }

    pub fn has_browser_e2e(&self) -> bool {
        match self {
            Self::Shell { program, args, .. } => is_browser_e2e_step(program, args),
            Self::ShellChain { steps, .. } => {
                steps.iter().any(|(p, a, _)| is_browser_e2e_step(p, a))
            }
            Self::PrebuiltBinaries { .. } => false,
        }
    }

    /// Rebase working directories and path-bearing env vars to an isolated per-worker workspace copy.
    pub fn rebased(&self, from_root: &Path, to_root: &Path) -> Self {
        match self {
            Self::Shell {
                label,
                program,
                args,
                cwd,
                extra_env,
                is_custom_cmd,
                allow_zero_test_fast_path,
            } => Self::Shell {
                label: label.clone(),
                program: program.clone(),
                args: args.clone(),
                cwd: rebase_path(cwd, from_root, to_root),
                extra_env: rebase_env_list(extra_env, from_root, to_root),
                is_custom_cmd: *is_custom_cmd,
                allow_zero_test_fast_path: *allow_zero_test_fast_path,
            },
            Self::ShellChain {
                label,
                steps,
                extra_env,
                is_custom_cmd,
            } => Self::ShellChain {
                label: label.clone(),
                steps: steps
                    .iter()
                    .map(|(p, a, cwd)| (p.clone(), a.clone(), rebase_path(cwd, from_root, to_root)))
                    .collect(),
                extra_env: rebase_env_list(extra_env, from_root, to_root),
                is_custom_cmd: *is_custom_cmd,
            },
            Self::PrebuiltBinaries {
                label,
                binaries,
                _keepalive_dir,
            } => Self::PrebuiltBinaries {
                label: label.clone(),
                binaries: binaries
                    .iter()
                    .map(|(bin, args, cwd, env)| {
                        (
                            bin.clone(),
                            args.clone(),
                            rebase_path(cwd, from_root, to_root),
                            rebase_env_list(env, from_root, to_root),
                        )
                    })
                    .collect(),
                _keepalive_dir: _keepalive_dir.clone(),
            },
        }
    }
}

/// The unmutated baseline did not finish within `--baseline-timeout-secs`.
#[derive(Debug)]
pub struct BaselineTimeout {
    pub secs: u64,
    pub label: String,
    /// The limit asked for, when the 5 s floor raised it.
    pub raised_from: Option<u64>,
}

impl BaselineTimeout {
    pub(crate) fn new(requested_secs: u64, label: &str) -> Self {
        Self {
            // Same floor as the timeout actually applied to the baseline run.
            secs: requested_secs.max(5),
            label: label.to_string(),
            raised_from: (requested_secs < 5).then_some(requested_secs),
        }
    }
}

impl std::fmt::Display for BaselineTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let raised = match self.raised_from {
            Some(asked) => format!(
                " (the limit of {asked}s was raised to the {}s minimum)",
                self.secs
            ),
            None => String::new(),
        };
        write!(
            f,
            "baseline tests failed before mutating ({}): exceeded {}s{raised}; raise the limit with --baseline-timeout-secs <seconds> (or baseline_timeout_secs in .brakecheck.toml)",
            self.label, self.secs
        )
    }
}

impl std::error::Error for BaselineTimeout {}

/// The unmutated baseline exited with a failure. `Display` is the message shown to the user.
#[derive(Debug)]
pub struct BaselineFailed {
    message: String,
    /// Vite refused a file outside its allowed roots (`Denied ID ...`), which happens in a
    /// shadow copy whose `node_modules` is a symlink into the real repo.
    pub vite_denied_id: bool,
    /// The output names a Python module that could not be imported.
    missing_python_module: bool,
}

impl BaselineFailed {
    /// Adds a pointer to `python` in `.brakecheck.toml` when a Python module was not found: the
    /// tests most likely ran under an interpreter without the project's packages. The caller
    /// decides whether a `python` setting was already given.
    pub fn point_to_python_setting(&mut self) {
        if self.missing_python_module {
            self.message.push_str(
                "\nhint: a Python module was not found, so the tests may have run under the wrong interpreter; set `python = \"path/to/venv/bin/python\"` in .brakecheck.toml to pick the project's environment",
            );
        }
    }
}

impl std::fmt::Display for BaselineFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BaselineFailed {}

/// The error for a baseline run without any mutant that did not pass: `BaselineTimeout` for a
/// timeout, otherwise `BaselineFailed` naming the first failing test and the end of the output.
/// `note` (when not empty) is added as the last line.
pub fn baseline_failure(
    plan: &ExecPlan,
    status: MutantStatus,
    out: &str,
    baseline_timeout_secs: u64,
    note: &str,
) -> anyhow::Error {
    if status == MutantStatus::Timeout {
        return BaselineTimeout::new(baseline_timeout_secs, plan.label()).into();
    }
    let tail: String = out
        .chars()
        .rev()
        .take(1600)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    let deno_hint = if plan.label().starts_with("deno")
        && (tail.contains("Requires env access") || tail.contains("NotCapable"))
    {
        "\nhint: Deno needs env permission to read __BC_M; pass `--allow-env=__BC_M,__BC_PROBE` in your deno test task or --cmd"
    } else {
        ""
    };
    let details = match parse_failure_details(out) {
        (None, _) => pytest_collection_error(out),
        found => found,
    };
    let first_failure = match details {
        (Some(test), line) if status == MutantStatus::Killed => match line {
            Some(line) => format!("first failure: {test}: {line}\n"),
            None => format!("first failure: {test}\n"),
        },
        _ => String::new(),
    };
    let note = if note.is_empty() {
        String::new()
    } else {
        format!("\n{note}")
    };
    // A Go test binary that exits from `TestMain` prints nothing; say so rather than end the
    // message on an empty line.
    let tail = match tail.trim() {
        "" => "(the tests failed without printing anything)",
        t => t,
    };
    BaselineFailed {
        message: format!(
            "baseline tests failed before mutating ({}):\n{first_failure}{tail}{deno_hint}{note}",
            plan.label(),
        ),
        vite_denied_id: output_has_vite_denied_id(out),
        missing_python_module: out.contains("ModuleNotFoundError")
            || out.contains("No module named"),
    }
    .into()
}

/// Vite's refusal to serve a file outside `server.fs.allow`.
fn output_has_vite_denied_id(out: &str) -> bool {
    out.lines()
        .any(|l| l.contains("Denied ID ") && l.contains("node_modules"))
}

/// True when the baseline failed because Vite denied a path under a linked `node_modules`.
pub fn baseline_hit_vite_denied_id(err: &anyhow::Error) -> bool {
    err.downcast_ref::<BaselineFailed>()
        .is_some_and(|b| b.vite_denied_id)
}

fn which_exists(bin: &str) -> bool {
    Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn drain_bounded<R: Read + Send + 'static>(mut reader: R) -> std::sync::mpsc::Receiver<String> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut head: Vec<u8> = Vec::new();
        let mut tail: std::collections::VecDeque<u8> = std::collections::VecDeque::new();
        let mut dropped = false;
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut chunk = &buf[..n];
                    if head.len() < HEAD_CAPTURE_BYTES {
                        let take = chunk.len().min(HEAD_CAPTURE_BYTES - head.len());
                        head.extend_from_slice(&chunk[..take]);
                        chunk = &chunk[take..];
                    }
                    if !chunk.is_empty() {
                        tail.extend(chunk);
                        if tail.len() > TAIL_CAPTURE_BYTES {
                            let excess = tail.len() - TAIL_CAPTURE_BYTES;
                            tail.drain(..excess);
                            dropped = true;
                        }
                    }
                }
            }
        }
        let mut text = String::from_utf8_lossy(&head).to_string();
        if dropped {
            text.push_str("\n[brakecheck: output truncated]\n");
        }
        text.push_str(&String::from_utf8_lossy(tail.make_contiguous()));
        let _ = tx.send(text);
    });
    rx
}

fn kill_process_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pgid = child.id() as i32;
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(-pgid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    #[cfg(windows)]
    {
        let pid = child.id().to_string();
        let _ = Command::new("taskkill")
            .args(["/PID", &pid, "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
}

#[allow(clippy::too_many_arguments)]
fn run_with_timeout(
    program: &Path,
    args: &[String],
    cwd: &Path,
    extra_env: &[(String, String)],
    is_custom_cmd: bool,
    mutant_id: Option<usize>,
    probe_file: Option<&Path>,
    timeout: Duration,
) -> (MutantStatus, Option<i32>, u64, String) {
    let start = Instant::now();
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if program == Path::new("cmd") && args.len() == 2 && args[0] == "/C" {
            cmd.arg("/S").arg("/C").raw_arg(format!("\"{}\"", args[1]));
        } else {
            cmd.args(args);
        }
    }
    #[cfg(not(windows))]
    {
        cmd.args(args);
    }
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Set sensible defaults for built-in runners without overriding user-configured env or breaking custom `--cmd`.
    if !is_custom_cmd {
        if std::env::var_os("CI").is_none() {
            cmd.env("CI", "1");
        }
        if std::env::var_os("RUST_TEST_THREADS").is_none() {
            cmd.env("RUST_TEST_THREADS", "2");
        }
        if std::env::var_os("GOMAXPROCS").is_none() {
            cmd.env("GOMAXPROCS", "2");
        }
    }

    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    if let Some(id) = mutant_id {
        cmd.env(ENV_VAR, id.to_string());
    } else {
        cmd.env_remove(ENV_VAR);
    }

    if let Some(pf) = probe_file {
        cmd.env(PROBE_ENV_VAR, pf);
    } else {
        cmd.env_remove(PROBE_ENV_VAR);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return (
                MutantStatus::CompileError,
                None,
                start.elapsed().as_millis() as u64,
                format!("spawn error: {e}"),
            );
        }
    };

    let pid = child.id() as i32;
    if let Ok(mut set) = active_pgids().lock() {
        set.insert(pid);
    }

    let out_handle = child.stdout.take().map(drain_bounded);
    let err_handle = child.stderr.take().map(drain_bounded);

    let status_res = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(Some(status)),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    kill_process_tree(&mut child);
                    let _ = child.wait();
                    break Ok(None);
                }
                std::thread::sleep(Duration::from_millis(12));
            }
            Err(e) => {
                kill_process_tree(&mut child);
                let _ = child.wait();
                break Err(e);
            }
        }
    };

    if let Ok(mut set) = active_pgids().lock() {
        set.remove(&pid);
    }

    let drain_wait = match &status_res {
        Ok(Some(_)) => Duration::from_secs(2),
        _ => Duration::from_millis(300),
    };
    let stdout_s = out_handle
        .and_then(|rx| rx.recv_timeout(drain_wait).ok())
        .unwrap_or_default();
    let stderr_s = err_handle
        .and_then(|rx| rx.recv_timeout(drain_wait).ok())
        .unwrap_or_default();
    let combined = format!("{stdout_s}{stderr_s}");
    let ms = start.elapsed().as_millis() as u64;

    match status_res {
        Ok(Some(status)) => {
            let st = if status.success() {
                MutantStatus::Survived
            } else {
                MutantStatus::Killed
            };
            (st, status.code(), ms, combined)
        }
        Ok(None) => (MutantStatus::Timeout, None, ms, "timed out".to_string()),
        Err(e) => (
            MutantStatus::CompileError,
            None,
            ms,
            format!("wait error: {e}"),
        ),
    }
}

pub fn execute_plan(
    plan: &ExecPlan,
    mutant_id: Option<usize>,
    timeout: Duration,
) -> (MutantStatus, u64, String) {
    let (st, _code, ms, out) = execute_plan_with_probe(plan, mutant_id, None, timeout);
    (st, ms, out)
}

pub fn execute_plan_with_probe(
    plan: &ExecPlan,
    mutant_id: Option<usize>,
    probe_file: Option<&Path>,
    timeout: Duration,
) -> (MutantStatus, Option<i32>, u64, String) {
    match plan {
        ExecPlan::Shell {
            program,
            args,
            cwd,
            extra_env,
            is_custom_cmd,
            ..
        } => {
            let _serial_guard = if is_browser_e2e_step(program, args) {
                e2e_serial_lock().lock().ok()
            } else {
                None
            };
            run_with_timeout(
                Path::new(program),
                args,
                cwd,
                extra_env,
                *is_custom_cmd,
                mutant_id,
                probe_file,
                timeout,
            )
        }
        ExecPlan::ShellChain {
            steps,
            extra_env,
            is_custom_cmd,
            ..
        } => {
            // Measure only active execution time across steps — never penalize a step for waiting on E2E_SERIAL_LOCK!
            let mut exec_elapsed = Duration::ZERO;
            for (program, args, cwd) in steps {
                let remaining = timeout.saturating_sub(exec_elapsed);
                if remaining.is_zero() {
                    return (
                        MutantStatus::Timeout,
                        None,
                        exec_elapsed.as_millis() as u64,
                        "timed out".to_string(),
                    );
                }
                let _serial_guard = if is_browser_e2e_step(program, args) {
                    e2e_serial_lock().lock().ok()
                } else {
                    None
                };
                let (st, code, step_ms, out) = run_with_timeout(
                    Path::new(program),
                    args,
                    cwd,
                    extra_env,
                    *is_custom_cmd,
                    mutant_id,
                    probe_file,
                    remaining,
                );
                exec_elapsed += Duration::from_millis(step_ms);
                if st != MutantStatus::Survived {
                    return (st, code, exec_elapsed.as_millis() as u64, out);
                }
            }
            (
                MutantStatus::Survived,
                Some(0),
                exec_elapsed.as_millis() as u64,
                String::new(),
            )
        }
        ExecPlan::PrebuiltBinaries { binaries, .. } => {
            let start = Instant::now();
            for (bin, args, cwd, env) in binaries {
                let remaining = timeout.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    return (
                        MutantStatus::Timeout,
                        None,
                        start.elapsed().as_millis() as u64,
                        "timed out".to_string(),
                    );
                }
                let (st, code, _ms, out) =
                    run_with_timeout(bin, args, cwd, env, false, mutant_id, probe_file, remaining);
                if st != MutantStatus::Survived {
                    return (st, code, start.elapsed().as_millis() as u64, out);
                }
            }
            (
                MutantStatus::Survived,
                Some(0),
                start.elapsed().as_millis() as u64,
                String::new(),
            )
        }
    }
}

fn find_project_root(repo_dir: &Path, rel_file: &str, family: &str) -> PathBuf {
    let markers: &[&str] = match family {
        "js" => &["package.json", "deno.json", "deno.jsonc"],
        "python" => &[
            "pyproject.toml",
            "pytest.ini",
            "setup.cfg",
            "setup.py",
            "uv.lock",
            "poetry.lock",
        ],
        "rust" => &["Cargo.toml"],
        "go" => &["go.mod"],
        _ => &[],
    };
    if markers.is_empty() {
        return repo_dir.to_path_buf();
    }
    let full = repo_dir.join(rel_file);
    let mut cur = full.parent();
    while let Some(dir) = cur {
        if markers.iter().any(|m| dir.join(m).exists()) {
            return dir.to_path_buf();
        }
        if dir == repo_dir {
            break;
        }
        cur = dir.parent();
    }
    repo_dir.to_path_buf()
}

pub fn partition_mutant_groups(
    work_dir: &Path,
    mutants: &[Mutant],
    explicit_cmds: &[String],
) -> Vec<(String, PathBuf, Vec<Mutant>)> {
    if !explicit_cmds.is_empty() {
        return vec![(
            "custom".to_string(),
            work_dir.to_path_buf(),
            mutants.to_vec(),
        )];
    }
    let mut groups: BTreeMap<(String, PathBuf), Vec<Mutant>> = BTreeMap::new();
    for m in mutants {
        let fam = m.language.family().to_string();
        let proj_root = find_project_root(work_dir, &m.file, &fam);
        groups.entry((fam, proj_root)).or_default().push(m.clone());
    }
    groups
        .into_iter()
        .map(|((fam, root), list)| (fam, root, list))
        .collect()
}

fn shell_step_for_cmd(cmd_str: &str, cwd: &Path) -> (String, Vec<String>, PathBuf) {
    let program = if cfg!(windows) { "cmd" } else { "sh" }.to_string();
    let args = if cfg!(windows) {
        vec!["/C".into(), cmd_str.into()]
    } else {
        vec!["-c".into(), cmd_str.into()]
    };
    (program, args, cwd.to_path_buf())
}

#[allow(clippy::too_many_arguments)]
pub fn prepare_plan_for_group(
    orig_repo_dir: &Path,
    work_dir: &Path,
    family: &str,
    project_root: &Path,
    mutants: &[Mutant],
    explicit_cmds: &[String],
    all_tests: bool,
    python: Option<&str>,
    vite_fs_allow: bool,
) -> Result<ExecPlan> {
    if explicit_cmds.len() == 1 {
        let cmd_str = &explicit_cmds[0];
        let (program, args, cwd) = shell_step_for_cmd(cmd_str, work_dir);
        return Ok(ExecPlan::Shell {
            label: cmd_str.to_string(),
            program,
            args,
            cwd,
            extra_env: Vec::new(),
            is_custom_cmd: true,
            allow_zero_test_fast_path: false,
        });
    }
    if explicit_cmds.len() > 1 {
        let steps = explicit_cmds
            .iter()
            .map(|c| shell_step_for_cmd(c, work_dir))
            .collect();
        return Ok(ExecPlan::ShellChain {
            label: explicit_cmds.join(" -> "),
            steps,
            extra_env: Vec::new(),
            is_custom_cmd: true,
        });
    }

    let changed_files: Vec<String> = mutants
        .iter()
        .map(|m| m.file.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    match family {
        "js" => detect_js_plan(
            work_dir,
            project_root,
            &changed_files,
            all_tests,
            vite_fs_allow && work_dir != orig_repo_dir,
        ),
        "python" => detect_python_plan(
            orig_repo_dir,
            work_dir,
            project_root,
            &changed_files,
            all_tests,
            python,
        ),
        "go" => prepare_go_compile_once(work_dir, project_root, &changed_files, all_tests),
        "rust" => prepare_rust_compile_once(orig_repo_dir, work_dir, project_root, all_tests),
        _ => detect_python_plan(
            orig_repo_dir,
            work_dir,
            project_root,
            &changed_files,
            all_tests,
            python,
        ),
    }
}

fn bin_name(base: &str) -> String {
    if cfg!(windows) {
        format!("{base}.cmd")
    } else {
        base.to_string()
    }
}

fn rel_to_project(work_dir: &Path, project_root: &Path, changed_files: &[String]) -> Vec<String> {
    changed_files
        .iter()
        .map(|f| {
            let abs = work_dir.join(f);
            abs.strip_prefix(project_root)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| f.clone())
        })
        .collect()
}

/// Walk up from `project_root` to `work_dir` to locate hoisted workspace binaries (pnpm/yarn/npm monorepos).
fn find_hoisted_node_bin(project_root: &Path, work_dir: &Path, tool: &str) -> Option<PathBuf> {
    let bin = bin_name(tool);
    let mut cur = Some(project_root);
    while let Some(dir) = cur {
        let candidate = dir.join("node_modules/.bin").join(&bin);
        if candidate.exists() {
            return Some(candidate);
        }
        if dir == work_dir {
            break;
        }
        cur = dir.parent();
    }
    None
}

#[derive(Debug, Default)]
struct JsTestScriptHints {
    env_vars: Vec<(String, String)>,
    extra_flags: Vec<String>,
    uses_custom_wrapper_or_chain: bool,
}

pub(crate) fn split_simple_shell_tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in s.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn parse_js_test_script(pkg_raw: &str, chosen_runner: &str) -> JsTestScriptHints {
    let mut hints = JsTestScriptHints::default();
    let Ok(val) = serde_json::from_str::<serde_json::Value>(pkg_raw) else {
        return hints;
    };
    let Some(script) = val
        .pointer("/scripts/test")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains("no test specified"))
    else {
        return hints;
    };

    // Chained shell commands or subshells cannot be safely replaced by a direct runner call.
    if script.contains("&&")
        || script.contains("||")
        || script.contains(';')
        || script.contains('|')
        || script.contains("$(")
        || script.contains('`')
    {
        hints.uses_custom_wrapper_or_chain = true;
        return hints;
    }

    let tokens = split_simple_shell_tokens(script);
    if tokens.is_empty() {
        return hints;
    }

    let mut idx = 0;
    while idx < tokens.len() {
        let tok = &tokens[idx];
        if tok == "cross-env" || tok == "env" {
            idx += 1;
            continue;
        }
        if let Some((k, v)) = tok.split_once('=')
            && !k.is_empty()
            && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            hints.env_vars.push((k.to_string(), v.to_string()));
            idx += 1;
            continue;
        }
        break;
    }

    let Some(cmd_tok) = tokens.get(idx) else {
        return hints;
    };
    let cmd_base = Path::new(cmd_tok)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(cmd_tok);

    // Strip optional `npx` / `pnpm exec` / `yarn` wrapper prefix when checking runner name.
    let (runner_tok, flag_start) = if matches!(cmd_base, "npx" | "pnpx") {
        let mut j = idx + 1;
        while j < tokens.len() && tokens[j].starts_with('-') {
            j += 1;
        }
        (tokens.get(j).map(String::as_str).unwrap_or(""), j + 1)
    } else if matches!(cmd_base, "pnpm" | "yarn" | "bunx")
        && tokens.get(idx + 1).is_some_and(|t| t == "exec")
    {
        (
            tokens.get(idx + 2).map(String::as_str).unwrap_or(""),
            idx + 3,
        )
    } else {
        (cmd_base, idx + 1)
    };

    let runner_matches = match chosen_runner {
        "vp" => runner_tok == "vp" || runner_tok == "vite-plus",
        "vitest" => runner_tok == "vitest",
        "jest" => runner_tok == "jest",
        _ => false,
    };

    if !runner_matches {
        // `scripts.test` invokes something else (e.g. custom script, mocha, node --test, playwright).
        // Respect it via pnpm/npm test instead of bypassing it!
        hints.uses_custom_wrapper_or_chain = true;
        return hints;
    }

    // Preserve important configuration/project/environment flags from `scripts.test`.
    let value_flags = [
        "--config",
        "-c",
        "--project",
        "--root",
        "-r",
        "--environment",
        "--env",
        "--setupFiles",
        "--setupFilesAfterEnv",
        "--testEnvironment",
        "--dir",
    ];
    let bool_flags = ["--runInBand", "--globals", "--experimental-vm-modules"];
    let mut i = flag_start;
    while i < tokens.len() {
        let t = &tokens[i];
        if value_flags.contains(&t.as_str()) {
            hints.extra_flags.push(t.clone());
            if let Some(next) = tokens.get(i + 1) {
                hints.extra_flags.push(next.clone());
                i += 2;
                continue;
            }
        } else if value_flags
            .iter()
            .any(|vf| t.starts_with(&format!("{vf}=")))
            || bool_flags.contains(&t.as_str())
        {
            hints.extra_flags.push(t.clone());
        }
        i += 1;
    }

    hints
}

pub const VITEST_SHADOW_CONFIG: &str = ".brakecheck.vitest.config.mjs";

/// The config file vitest would load from `project_root`: an explicit `--config`/`-c`, else the
/// first `vitest.config.*` / `vite.config.*` found walking up to `work_dir` (vitest searches
/// upward the same way). Returns the path relative to `project_root`.
fn vitest_config_rel(work_dir: &Path, project_root: &Path, args: &[String]) -> Option<PathBuf> {
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if let Some(v) = a.strip_prefix("--config=") {
            return Some(PathBuf::from(v));
        }
        if (a == "--config" || a == "-c") && i + 1 < args.len() {
            return Some(PathBuf::from(&args[i + 1]));
        }
        i += 1;
    }
    let mut up = PathBuf::new();
    let mut dir = project_root;
    loop {
        for name in ["vitest.config", "vite.config"] {
            for ext in ["ts", "mts", "cts", "js", "mjs", "cjs"] {
                let file = format!("{name}.{ext}");
                if dir.join(&file).is_file() {
                    return Some(up.join(file));
                }
            }
        }
        if dir == work_dir {
            return None;
        }
        dir = dir.parent()?;
        up.push("..");
    }
}

/// `canonicalize` on Windows returns verbatim paths (`\\?\C:\x`, `\\?\UNC\host\share\x`), which
/// Vite does not match against the ordinary paths it resolves. Give the plain form instead.
fn plain_path_string(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    match path.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.to_string(),
        _ => path.to_string(),
    }
}

/// In a shadow copy `node_modules` is a symlink into the real repo, so Vite resolves packages to
/// real paths outside its allowed root and refuses asset imports such as
/// `Denied ID .../node_modules/pkg/font.woff2?url`. Write a wrapper next to the project's vitest
/// config, in the temporary copy only, that loads that config and adds the copy's root plus the
/// real `node_modules` targets to `server.fs.allow`, then point vitest at the wrapper. The real
/// repo and its config are never written. Only used as a retry after a baseline that Vite denied
/// (`Denied ID`): an `.mjs` wrapper makes Vite load the user's config as ESM, which breaks configs
/// that call `require()`. Leaves `args` alone when nothing needs allowing or the
/// layout is one it does not handle (`--root`, a config outside the copy).
fn add_shadow_vite_fs_allow(work_dir: &Path, project_root: &Path, args: &mut Vec<String>) {
    if args
        .iter()
        .any(|a| a == "--root" || a == "-r" || a.starts_with("--root="))
    {
        return;
    }
    let mut real_node_modules = Vec::new();
    let mut dir = Some(project_root);
    while let Some(d) = dir {
        let nm = d.join("node_modules");
        if std::fs::symlink_metadata(&nm).is_ok_and(|m| m.file_type().is_symlink())
            && let Ok(real) = std::fs::canonicalize(&nm)
        {
            real_node_modules.push(plain_path_string(&real.to_string_lossy()));
        }
        if d == work_dir {
            break;
        }
        dir = d.parent();
    }
    if real_node_modules.is_empty() {
        return;
    }

    let base_rel = vitest_config_rel(work_dir, project_root, args);
    if base_rel.as_ref().is_some_and(|p| p.is_absolute()) {
        return;
    }
    let wrapper_dir_rel = base_rel
        .as_ref()
        .and_then(|p| p.parent())
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let Ok(wrapper_dir) = std::fs::canonicalize(project_root.join(&wrapper_dir_rel)) else {
        return;
    };
    let Ok(work_canon) = std::fs::canonicalize(work_dir) else {
        return;
    };
    let Ok(inside) = wrapper_dir.strip_prefix(&work_canon) else {
        return;
    };
    let to_copy_root = if inside.as_os_str().is_empty() {
        ".".to_string()
    } else {
        vec![".."; inside.components().count()].join("/")
    };

    let import_line = match base_rel.as_ref().and_then(|p| p.file_name()) {
        Some(name) => format!(
            "import base from {};\n",
            serde_json::json!(format!("./{}", name.to_string_lossy()))
        ),
        None => "const base = {};\n".to_string(),
    };
    let wrapper = format!(
        "// Written by brakecheck into a temporary test copy; not part of the project.\n\
         import {{ dirname, resolve }} from \"node:path\";\n\
         import {{ fileURLToPath }} from \"node:url\";\n\
         {import_line}\
         const here = dirname(fileURLToPath(import.meta.url));\n\
         const extra = [resolve(here, {root}), ...{real}];\n\
         const withAllow = (cfg) => {{\n\
         \x20 const c = {{ ...(cfg ?? {{}}) }};\n\
         \x20 const server = {{ ...(c.server ?? {{}}) }};\n\
         \x20 const fs = {{ ...(server.fs ?? {{}}) }};\n\
         \x20 fs.allow = [...(fs.allow ?? []), ...extra];\n\
         \x20 return {{ ...c, server: {{ ...server, fs }} }};\n\
         }};\n\
         export default async (env) =>\n\
         \x20 withAllow(await (typeof base === \"function\" ? base(env) : base));\n",
        root = serde_json::json!(to_copy_root),
        real = serde_json::json!(real_node_modules),
    );
    if std::fs::write(wrapper_dir.join(VITEST_SHADOW_CONFIG), wrapper).is_err() {
        return;
    }

    let mut out = Vec::with_capacity(args.len() + 2);
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a.starts_with("--config=") {
            i += 1;
            continue;
        }
        if (a == "--config" || a == "-c") && i + 1 < args.len() {
            i += 2;
            continue;
        }
        out.push(a.clone());
        i += 1;
    }
    out.push("--config".into());
    out.push(
        wrapper_dir_rel
            .join(VITEST_SHADOW_CONFIG)
            .to_string_lossy()
            .replace('\\', "/"),
    );
    *args = out;
}

fn detect_js_plan(
    work_dir: &Path,
    project_root: &Path,
    changed_files: &[String],
    all_tests: bool,
    vite_fs_allow: bool,
) -> Result<ExecPlan> {
    let pkg_raw = std::fs::read_to_string(project_root.join("package.json")).unwrap_or_default();
    let root_pkg_raw = if project_root != work_dir {
        std::fs::read_to_string(work_dir.join("package.json")).unwrap_or_default()
    } else {
        String::new()
    };

    let own_vp = project_root
        .join("node_modules/.bin")
        .join(bin_name("vp"))
        .exists();
    let own_vitest = project_root
        .join("node_modules/.bin")
        .join(bin_name("vitest"))
        .exists();
    let own_jest = project_root
        .join("node_modules/.bin")
        .join(bin_name("jest"))
        .exists();

    let pkg_declares_vp =
        own_vp || pkg_raw.contains("\"vite-plus\"") || pkg_raw.contains("vp test");
    let pkg_declares_vitest = own_vitest || pkg_raw.contains("\"vitest\"");
    let pkg_declares_jest = own_jest || pkg_raw.contains("\"jest\"");

    let mut chosen_runner = if pkg_declares_vp {
        Some("vp")
    } else if pkg_declares_vitest {
        Some("vitest")
    } else if pkg_declares_jest {
        Some("jest")
    } else if root_pkg_raw.contains("\"vite-plus\"")
        || find_hoisted_node_bin(project_root, work_dir, "vp").is_some()
    {
        Some("vp")
    } else if root_pkg_raw.contains("\"vitest\"")
        || find_hoisted_node_bin(project_root, work_dir, "vitest").is_some()
    {
        Some("vitest")
    } else if root_pkg_raw.contains("\"jest\"")
        || find_hoisted_node_bin(project_root, work_dir, "jest").is_some()
    {
        Some("jest")
    } else {
        None
    };

    let script_hints = chosen_runner
        .map(|r| parse_js_test_script(&pkg_raw, r))
        .unwrap_or_default();
    if script_hints.uses_custom_wrapper_or_chain {
        chosen_runner = None;
    }

    let rel_files = rel_to_project(work_dir, project_root, changed_files);

    if chosen_runner == Some("vp") {
        let local_vp = find_hoisted_node_bin(project_root, work_dir, "vp");
        let use_npx = local_vp.is_none();
        let prog = local_vp
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| bin_name("npx"));

        let (mut args, label, zero_fast) =
            if !all_tests && !rel_files.is_empty() && rel_files.len() <= 25 {
                let mut a = vec!["test".to_string(), "related".to_string()];
                for f in &rel_files {
                    a.push(f.clone());
                }
                a.extend([
                    "--run".into(),
                    "--reporter=dot".into(),
                    "--bail=1".into(),
                    "--maxWorkers=2".into(),
                    "--passWithNoTests".into(),
                ]);
                (
                    a,
                    format!("vp test related ({})", files_label(rel_files.len())),
                    true,
                )
            } else {
                (
                    vec![
                        "test".into(),
                        "run".into(),
                        "--reporter=dot".into(),
                        "--bail=1".into(),
                        "--maxWorkers=2".into(),
                    ],
                    "vp test".to_string(),
                    false,
                )
            };

        args.extend(script_hints.extra_flags.iter().cloned());
        if use_npx {
            args.insert(0, "vite-plus".into());
            args.insert(0, "--no-install".into());
        }
        return Ok(ExecPlan::Shell {
            label,
            program: prog,
            args,
            cwd: project_root.to_path_buf(),
            extra_env: script_hints.env_vars,
            is_custom_cmd: false,
            allow_zero_test_fast_path: zero_fast,
        });
    }

    if chosen_runner == Some("vitest") {
        let local_vitest = find_hoisted_node_bin(project_root, work_dir, "vitest");
        let use_npx = local_vitest.is_none();
        let prog = local_vitest
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| bin_name("npx"));

        let (mut args, label, zero_fast) =
            if !all_tests && !rel_files.is_empty() && rel_files.len() <= 25 {
                let mut a = vec!["related".to_string()];
                for f in &rel_files {
                    a.push(f.clone());
                }
                a.extend([
                    "--run".into(),
                    "--reporter=dot".into(),
                    "--bail=1".into(),
                    "--maxWorkers=2".into(),
                    "--passWithNoTests".into(),
                ]);
                (
                    a,
                    format!("vitest related ({})", files_label(rel_files.len())),
                    true,
                )
            } else {
                (
                    vec![
                        "run".into(),
                        "--reporter=dot".into(),
                        "--bail=1".into(),
                        "--maxWorkers=2".into(),
                    ],
                    "vitest".to_string(),
                    false,
                )
            };

        args.extend(script_hints.extra_flags.iter().cloned());
        if vite_fs_allow {
            add_shadow_vite_fs_allow(work_dir, project_root, &mut args);
        }
        if use_npx {
            args.insert(0, "vitest".into());
            args.insert(0, "--no-install".into());
        }
        return Ok(ExecPlan::Shell {
            label,
            program: prog,
            args,
            cwd: project_root.to_path_buf(),
            extra_env: script_hints.env_vars,
            is_custom_cmd: false,
            allow_zero_test_fast_path: zero_fast,
        });
    }

    if chosen_runner == Some("jest") {
        let local_jest = find_hoisted_node_bin(project_root, work_dir, "jest");
        let use_npx = local_jest.is_none();
        let prog = local_jest
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| bin_name("npx"));
        let mut args = vec!["--bail".into(), "--silent".into(), "--maxWorkers=2".into()];
        args.extend(script_hints.extra_flags.iter().cloned());
        let mut label = "jest".to_string();
        let mut zero_fast = false;
        if !all_tests && !rel_files.is_empty() && rel_files.len() <= 25 {
            args.push("--findRelatedTests".into());
            args.push("--passWithNoTests".into());
            for f in &rel_files {
                args.push(f.clone());
            }
            label = "jest --findRelatedTests".to_string();
            zero_fast = true;
        }
        if use_npx {
            args.insert(0, "jest".into());
            args.insert(0, "--no-install".into());
        }
        return Ok(ExecPlan::Shell {
            label,
            program: prog,
            args,
            cwd: project_root.to_path_buf(),
            extra_env: script_hints.env_vars,
            is_custom_cmd: false,
            allow_zero_test_fast_path: zero_fast,
        });
    }

    if (project_root.join("bun.lockb").exists() || project_root.join("bun.lock").exists())
        && which_exists("bun")
    {
        return Ok(ExecPlan::Shell {
            label: "bun test".into(),
            program: "bun".into(),
            args: vec!["test".into(), "--bail".into()],
            cwd: project_root.to_path_buf(),
            extra_env: Vec::new(),
            is_custom_cmd: false,
            allow_zero_test_fast_path: false,
        });
    }

    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&pkg_raw)
        && let Some(test_script) = val.pointer("/scripts/test").and_then(|v| v.as_str())
        && !test_script.contains("no test specified")
    {
        if (project_root.join("pnpm-lock.yaml").exists()
            || work_dir.join("pnpm-lock.yaml").exists())
            && which_exists(&bin_name("pnpm"))
        {
            return Ok(ExecPlan::Shell {
                label: "pnpm test".into(),
                program: bin_name("pnpm"),
                args: vec!["test".into()],
                cwd: project_root.to_path_buf(),
                extra_env: Vec::new(),
                is_custom_cmd: false,
                allow_zero_test_fast_path: false,
            });
        }
        return Ok(ExecPlan::Shell {
            label: "npm test".into(),
            program: bin_name("npm"),
            args: vec!["test".into(), "--silent".into()],
            cwd: project_root.to_path_buf(),
            extra_env: Vec::new(),
            is_custom_cmd: false,
            allow_zero_test_fast_path: false,
        });
    }

    let deno_cfg_path = ["deno.json", "deno.jsonc"]
        .iter()
        .map(|f| project_root.join(f))
        .find(|p| p.exists());
    if let Some(deno_cfg) = deno_cfg_path
        && which_exists("deno")
    {
        let deno_raw = std::fs::read_to_string(&deno_cfg).unwrap_or_default();
        if deno_raw.contains("\"tasks\"") && deno_raw.contains("\"test\"") {
            return Ok(ExecPlan::Shell {
                label: "deno task test".into(),
                program: "deno".into(),
                args: vec!["task".into(), "test".into()],
                cwd: project_root.to_path_buf(),
                extra_env: Vec::new(),
                is_custom_cmd: false,
                allow_zero_test_fast_path: false,
            });
        }
        return Ok(ExecPlan::Shell {
            label: "deno test".into(),
            program: "deno".into(),
            args: vec!["test".into(), "--allow-env".into(), "--fail-fast".into()],
            cwd: project_root.to_path_buf(),
            extra_env: Vec::new(),
            is_custom_cmd: false,
            allow_zero_test_fast_path: false,
        });
    }

    let has_playwright_cfg = [
        "playwright.config.ts",
        "playwright.config.js",
        "playwright.config.mjs",
        "playwright.config.cjs",
        "playwright.config.mts",
        "playwright.config.cts",
    ]
    .iter()
    .any(|f| project_root.join(f).exists());
    if has_playwright_cfg {
        eprintln!(
            "brakecheck: note: using Playwright (serialized per mutant); bridge `process.env.__BC_M` to `window.__BC_M` via `page.addInitScript` so browser code sees active mutants"
        );
        let local_pw = find_hoisted_node_bin(project_root, work_dir, "playwright");
        let prog = local_pw
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| bin_name("npx"));
        let mut args = vec!["test".into(), "--max-failures=1".into()];
        if local_pw.is_none() {
            args.insert(0, "playwright".into());
            args.insert(0, "--no-install".into());
        }
        return Ok(ExecPlan::Shell {
            label: "playwright test".into(),
            program: prog,
            args,
            cwd: project_root.to_path_buf(),
            extra_env: Vec::new(),
            is_custom_cmd: false,
            allow_zero_test_fast_path: false,
        });
    }

    Ok(ExecPlan::Shell {
        label: "node --test".into(),
        program: "node".into(),
        args: vec!["--test".into()],
        cwd: project_root.to_path_buf(),
        extra_env: Vec::new(),
        is_custom_cmd: false,
        allow_zero_test_fast_path: false,
    })
}

/// Find Python test files matching changed module stems when a repo has a large test suite (>12 test files).
fn find_related_python_tests(project_root: &Path, changed_files: &[String]) -> Option<Vec<String>> {
    let mut all_test_files = Vec::new();
    fn scan(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if depth > 8 {
            return;
        }
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                let name = e.file_name().to_string_lossy().to_string();
                if p.is_dir() {
                    if !matches!(
                        name.as_str(),
                        ".git" | ".venv" | "venv" | "__pycache__" | "node_modules" | "target"
                    ) {
                        scan(&p, depth + 1, out);
                    }
                } else if name.ends_with(".py")
                    && (name.starts_with("test_") || name.ends_with("_test.py"))
                {
                    out.push(p);
                }
            }
        }
    }
    scan(project_root, 0, &mut all_test_files);
    if all_test_files.len() <= 12 {
        return None;
    }

    let stems: Vec<String> = changed_files
        .iter()
        .filter_map(|f| {
            Path::new(f)
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| *s != "__init__")
                .map(String::from)
        })
        .collect();
    if stems.is_empty() {
        return None;
    }

    let mut matched = Vec::new();
    for tf in &all_test_files {
        let fname = tf.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let name_hit = stems.iter().any(|st| fname.contains(st));
        let import_hit = if !name_hit {
            std::fs::read_to_string(tf)
                .map(|body| stems.iter().any(|st| body.contains(st)))
                .unwrap_or(false)
        } else {
            false
        };
        if (name_hit || import_hit)
            && let Ok(rel) = tf.strip_prefix(project_root)
        {
            matched.push(rel.to_string_lossy().to_string());
        }
    }

    if !matched.is_empty() && matched.len() < all_test_files.len() {
        matched.sort();
        Some(matched)
    } else {
        None
    }
}

/// Build `PYTHONPATH` prepending the isolated shadow project root (and `src/` if present)
/// so `.venv` editable `.pth` links resolve instrumented shadow files first!
fn python_shadow_env(
    orig_repo_dir: &Path,
    work_dir: &Path,
    project_root: &Path,
) -> Vec<(String, String)> {
    if work_dir == orig_repo_dir {
        return Vec::new();
    }
    let sep = if cfg!(windows) { ";" } else { ":" };
    let mut parts = Vec::new();
    if project_root.join("src").is_dir() {
        parts.push(project_root.join("src").to_string_lossy().to_string());
    }
    parts.push(project_root.to_string_lossy().to_string());
    if project_root != work_dir {
        parts.push(work_dir.to_string_lossy().to_string());
    }
    if let Ok(existing) = std::env::var("PYTHONPATH")
        && !existing.is_empty()
    {
        parts.push(existing);
    }
    vec![("PYTHONPATH".to_string(), parts.join(sep))]
}

fn detect_python_plan(
    orig_repo_dir: &Path,
    work_dir: &Path,
    project_root: &Path,
    changed_files: &[String],
    all_tests: bool,
    python: Option<&str>,
) -> Result<ExecPlan> {
    let configured_py = python
        .map(|p| resolve_configured_python(orig_repo_dir, p))
        .transpose()?;
    let extra_env = python_shadow_env(orig_repo_dir, work_dir, project_root);
    let related = if all_tests {
        None
    } else {
        find_related_python_tests(project_root, changed_files)
    };

    let build_pytest = |prog: String, base_label: String| -> ExecPlan {
        let mut args = vec!["-m".into(), "pytest".into(), "-q".into(), "-x".into()];
        let label = if let Some(ref rel) = related {
            for f in rel {
                args.push(f.clone());
            }
            format!("{base_label} ({})", matched_files_label(rel.len()))
        } else {
            base_label
        };
        ExecPlan::Shell {
            label,
            program: prog,
            args,
            cwd: project_root.to_path_buf(),
            extra_env: extra_env.clone(),
            is_custom_cmd: false,
            allow_zero_test_fast_path: false,
        }
    };

    // A configured interpreter skips venv/uv/poetry detection entirely.
    if let Some(py) = configured_py {
        return Ok(python_interpreter_plan(
            &py,
            project_root,
            extra_env.clone(),
            build_pytest,
        ));
    }

    for venv_py in [
        ".venv/bin/python",
        ".venv/Scripts/python.exe",
        "venv/bin/python",
        "venv/Scripts/python.exe",
    ] {
        // Check project_root first, then repo work_dir
        for base in [project_root, work_dir] {
            let p = base.join(venv_py);
            if p.exists() {
                let has_pytest = Command::new(&p)
                    .args(["-m", "pytest", "--version"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if has_pytest {
                    return Ok(build_pytest(
                        p.to_string_lossy().to_string(),
                        format!("{venv_py} -m pytest"),
                    ));
                }
            }
        }
    }

    if (project_root.join("uv.lock").exists() || work_dir.join("uv.lock").exists())
        && which_exists("uv")
    {
        let has_uv_pytest = Command::new("uv")
            .args(["run", "--no-sync", "pytest", "--version"])
            .current_dir(project_root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if has_uv_pytest {
            let mut args = vec![
                "run".into(),
                "--no-sync".into(),
                "pytest".into(),
                "-q".into(),
                "-x".into(),
            ];
            let label = if let Some(ref rel) = related {
                for f in rel {
                    args.push(f.clone());
                }
                format!("uv run pytest ({})", matched_files_label(rel.len()))
            } else {
                "uv run pytest".to_string()
            };
            return Ok(ExecPlan::Shell {
                label,
                program: "uv".into(),
                args,
                cwd: project_root.to_path_buf(),
                extra_env,
                is_custom_cmd: false,
                allow_zero_test_fast_path: false,
            });
        }
    }

    if (project_root.join("poetry.lock").exists() || work_dir.join("poetry.lock").exists())
        && which_exists("poetry")
    {
        let has_poetry_pytest = Command::new("poetry")
            .args(["run", "pytest", "--version"])
            .current_dir(project_root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if has_poetry_pytest {
            let mut args = vec!["run".into(), "pytest".into(), "-q".into(), "-x".into()];
            let label = if let Some(ref rel) = related {
                for f in rel {
                    args.push(f.clone());
                }
                format!("poetry run pytest ({})", matched_files_label(rel.len()))
            } else {
                "poetry run pytest".to_string()
            };
            return Ok(ExecPlan::Shell {
                label,
                program: "poetry".into(),
                args,
                cwd: project_root.to_path_buf(),
                extra_env,
                is_custom_cmd: false,
                allow_zero_test_fast_path: false,
            });
        }
    }

    let py = if which_exists("python3") {
        "python3"
    } else {
        "python"
    };
    Ok(python_interpreter_plan(
        py,
        project_root,
        extra_env.clone(),
        build_pytest,
    ))
}

/// `<py> -m pytest` when pytest is importable, else `<py> -m unittest discover`.
fn python_interpreter_plan(
    py: &str,
    project_root: &Path,
    extra_env: Vec<(String, String)>,
    build_pytest: impl Fn(String, String) -> ExecPlan,
) -> ExecPlan {
    let has_pytest = Command::new(py)
        .args(["-m", "pytest", "--version"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if has_pytest {
        return build_pytest(py.into(), format!("{py} -m pytest"));
    }

    let mut args = vec![
        "-m".into(),
        "unittest".into(),
        "discover".into(),
        "-f".into(),
    ];
    if project_root.join("tests").is_dir() {
        args.push("-s".into());
        args.push("tests".into());
    }
    ExecPlan::Shell {
        label: format!("{py} -m unittest"),
        program: py.into(),
        args,
        cwd: project_root.to_path_buf(),
        extra_env,
        is_custom_cmd: false,
        allow_zero_test_fast_path: true,
    }
}

/// Resolve `python = "..."` from `.brakecheck.toml`: absolute paths as given, paths with a
/// separator relative to the real repo root (never the shadow copy, which only links `.venv`),
/// bare names through PATH. Not canonicalized: a venv's `bin/python` must keep its venv path.
fn resolve_configured_python(orig_repo_dir: &Path, raw: &str) -> Result<String> {
    let raw = raw.trim();
    let p = Path::new(raw);
    let found = if p.is_absolute() {
        p.is_file().then(|| p.to_path_buf())
    } else if raw.contains('/') || raw.contains('\\') {
        let joined = orig_repo_dir.join(p);
        joined.is_file().then_some(joined)
    } else {
        (!raw.is_empty() && which_exists(raw)).then(|| PathBuf::from(raw))
    };
    match found {
        Some(path) => Ok(path.to_string_lossy().to_string()),
        None => anyhow::bail!(
            "python = {raw:?} in .brakecheck.toml: interpreter not found (absolute path, path relative to the repo root, or a name on PATH)"
        ),
    }
}

fn prepare_go_compile_once(
    work_dir: &Path,
    project_root: &Path,
    changed_files: &[String],
    all_tests: bool,
) -> Result<ExecPlan> {
    if all_tests {
        return Ok(ExecPlan::Shell {
            label: "go test ./...".into(),
            program: "go".into(),
            args: vec!["test".into(), "-failfast".into(), "./...".into()],
            cwd: project_root.to_path_buf(),
            extra_env: Vec::new(),
            is_custom_cmd: false,
            allow_zero_test_fast_path: false,
        });
    }

    let mut pkg_dirs: BTreeSet<String> = BTreeSet::new();
    for f in changed_files {
        let abs = work_dir.join(f);
        let rel_to_mod = abs.strip_prefix(project_root).unwrap_or(Path::new(f));
        let dir = rel_to_mod.parent().and_then(|p| p.to_str()).unwrap_or("");
        if dir.is_empty() {
            pkg_dirs.insert(".".to_string());
        } else {
            pkg_dirs.insert(format!("./{dir}"));
        }
    }
    if pkg_dirs.is_empty() {
        return Ok(ExecPlan::Shell {
            label: "go test ./...".into(),
            program: "go".into(),
            args: vec!["test".into(), "-failfast".into(), "./...".into()],
            cwd: project_root.to_path_buf(),
            extra_env: Vec::new(),
            is_custom_cmd: false,
            allow_zero_test_fast_path: false,
        });
    }

    let bin_dir = work_dir.join(".brakecheck/go-bins");
    std::fs::create_dir_all(&bin_dir).context("create .brakecheck/go-bins")?;

    let mut binaries = Vec::new();
    for (idx, pkg) in pkg_dirs.iter().enumerate() {
        let out_bin = bin_dir.join(format!("pkg_{idx}.test"));
        let res = Command::new("go")
            .args(["test", "-c", "-o"])
            .arg(&out_bin)
            .arg(pkg)
            .current_dir(project_root)
            .output()
            .context("run go test -c")?;
        if !res.status.success() {
            anyhow::bail!(
                "go test -c {} failed:\n{}{}",
                pkg,
                String::from_utf8_lossy(&res.stdout),
                String::from_utf8_lossy(&res.stderr)
            );
        }
        if out_bin.exists() {
            let pkg_cwd = if pkg == "." {
                project_root.to_path_buf()
            } else {
                project_root.join(pkg.trim_start_matches("./"))
            };
            binaries.push((out_bin, vec!["-test.failfast".into()], pkg_cwd, Vec::new()));
        }
    }

    if binaries.len() < pkg_dirs.len() {
        return Ok(ExecPlan::Shell {
            label: "go test ./...".into(),
            program: "go".into(),
            args: vec!["test".into(), "-failfast".into(), "./...".into()],
            cwd: project_root.to_path_buf(),
            extra_env: Vec::new(),
            is_custom_cmd: false,
            allow_zero_test_fast_path: false,
        });
    }

    Ok(ExecPlan::PrebuiltBinaries {
        label: format!("go test (compiled once: {} pkg)", binaries.len()),
        binaries,
        _keepalive_dir: Some(bin_dir),
    })
}

fn read_cargo_toml_info(project_root: &Path) -> (Option<String>, bool, BTreeSet<String>) {
    let raw = match std::fs::read_to_string(project_root.join("Cargo.toml")) {
        Ok(r) => r,
        Err(_) => return (None, false, BTreeSet::new()),
    };
    let Ok(val) = toml::from_str::<toml::Value>(&raw) else {
        return (None, false, BTreeSet::new());
    };
    let pkg_name = val
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())
        .map(String::from);
    let is_workspace = val.get("workspace").is_some();
    let mut non_harness = BTreeSet::new();
    for section in ["test", "bench", "example"] {
        if let Some(arr) = val.get(section).and_then(|v| v.as_array()) {
            for item in arr {
                if item.get("harness").and_then(|h| h.as_bool()) == Some(false)
                    && let Some(name) = item.get("name").and_then(|n| n.as_str())
                {
                    non_harness.insert(name.to_string());
                }
            }
        }
    }
    (pkg_name, is_workspace, non_harness)
}

fn rustc_host_triple() -> Option<String> {
    static HOST: OnceLock<Option<String>> = OnceLock::new();
    HOST.get_or_init(|| {
        let out = Command::new("rustc").arg("-vV").output().ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .find_map(|l| l.strip_prefix("host:").map(|s| s.trim().to_string()))
    })
    .clone()
}

fn parse_toml_rustflags(val: &toml::Value) -> Option<Vec<String>> {
    if let Some(arr) = val.as_array() {
        let flags: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        if !flags.is_empty() {
            return Some(flags);
        }
    } else if let Some(s) = val.as_str() {
        let flags: Vec<String> = s.split_whitespace().map(String::from).collect();
        if !flags.is_empty() {
            return Some(flags);
        }
    }
    None
}

fn rustc_host_cfg() -> BTreeSet<String> {
    static CFGS: OnceLock<BTreeSet<String>> = OnceLock::new();
    CFGS.get_or_init(|| {
        let mut set = BTreeSet::new();
        if let Ok(out) = Command::new("rustc").args(["--print", "cfg"]).output()
            && out.status.success()
        {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let norm: String = line.chars().filter(|c| !c.is_whitespace()).collect();
                if !norm.is_empty() {
                    set.insert(norm);
                }
            }
        }
        set
    })
    .clone()
}

fn split_top_level_csv(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut start = 0usize;
    for (i, ch) in s.char_indices() {
        match ch {
            '"' => in_str = !in_str,
            '(' if !in_str => depth += 1,
            ')' if !in_str => depth = depth.saturating_sub(1),
            ',' if !in_str && depth == 0 => {
                parts.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn eval_cfg_expr(expr: &str, active_cfgs: &BTreeSet<String>) -> bool {
    let t = expr.trim();
    if let Some(inner) = t.strip_prefix("all(").and_then(|s| s.strip_suffix(')')) {
        return split_top_level_csv(inner)
            .into_iter()
            .all(|sub| eval_cfg_expr(sub, active_cfgs));
    }
    if let Some(inner) = t.strip_prefix("any(").and_then(|s| s.strip_suffix(')')) {
        return split_top_level_csv(inner)
            .into_iter()
            .any(|sub| eval_cfg_expr(sub, active_cfgs));
    }
    if let Some(inner) = t.strip_prefix("not(").and_then(|s| s.strip_suffix(')')) {
        return !eval_cfg_expr(inner, active_cfgs);
    }
    let norm: String = t.chars().filter(|c| !c.is_whitespace()).collect();
    active_cfgs.contains(&norm)
}

fn target_key_matches_host(
    key: &str,
    host_triple: Option<&str>,
    active_cfgs: &BTreeSet<String>,
) -> bool {
    if host_triple.is_some_and(|h| key == h) {
        return true;
    }
    if let Some(inner) = key
        .trim()
        .strip_prefix("cfg(")
        .and_then(|s| s.strip_suffix(')'))
    {
        return eval_cfg_expr(inner, active_cfgs);
    }
    false
}

/// Read effective rustflags from Cargo env vars and `.cargo/config.toml` / `.cargo/config`
/// (walking ancestors from `project_root` and `orig_repo_dir` plus `$CARGO_HOME` / `~/.cargo`,
/// supporting `[target.<triple>]`, `[target.'cfg(...)']`, and `[build] rustflags`) so setting
/// `CARGO_ENCODED_RUSTFLAGS` never discards project-configured `--cfg` or linker flags!
fn read_cargo_config_rustflags(
    project_root: &Path,
    work_dir: &Path,
    orig_repo_dir: &Path,
) -> Vec<String> {
    let host = rustc_host_triple();
    let mut target_flags: Vec<String> = Vec::new();
    let mut build_flags: Option<Vec<String>> = None;

    // Highest-precedence config env vars before config files:
    if let Some(ref triple) = host {
        let env_triple: String = triple
            .chars()
            .map(|c| {
                if c == '-' || c == '.' {
                    '_'
                } else {
                    c.to_ascii_uppercase()
                }
            })
            .collect();
        let env_key = format!("CARGO_TARGET_{env_triple}_RUSTFLAGS");
        if let Ok(v) = std::env::var(&env_key)
            && !v.trim().is_empty()
        {
            target_flags.extend(v.split_whitespace().map(String::from));
        }
    }
    if let Ok(v) = std::env::var("CARGO_BUILD_RUSTFLAGS")
        && !v.trim().is_empty()
    {
        build_flags = Some(v.split_whitespace().map(String::from).collect());
    }

    // Walk in-repo configs from `project_root` up to `work_dir`, then strictly ABOVE `orig_repo_dir`
    // (avoiding reading the repo's own `.cargo/config.toml` twice in isolated shadow mode!).
    let mut config_files: Vec<PathBuf> = Vec::new();
    let mut cur = Some(project_root);
    while let Some(d) = cur {
        config_files.push(d.join(".cargo/config.toml"));
        config_files.push(d.join(".cargo/config"));
        if d == work_dir {
            break;
        }
        cur = d.parent();
    }
    let mut anc = orig_repo_dir.parent();
    while let Some(d) = anc {
        config_files.push(d.join(".cargo/config.toml"));
        config_files.push(d.join(".cargo/config"));
        anc = d.parent();
    }
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|h| PathBuf::from(h).join(".cargo"))
        });
    if let Some(ch) = cargo_home {
        config_files.push(ch.join("config.toml"));
        config_files.push(ch.join("config"));
    }

    let active_cfgs = rustc_host_cfg();
    let mut seen_paths = BTreeSet::new();
    for p in config_files {
        if !p.is_file() || !seen_paths.insert(p.clone()) {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&p) else {
            continue;
        };
        let Ok(val) = toml::from_str::<toml::Value>(&raw) else {
            continue;
        };
        if let Some(target_tbl) = val.get("target").and_then(|t| t.as_table()) {
            for (k, entry) in target_tbl {
                if target_key_matches_host(k, host.as_deref(), &active_cfgs)
                    && let Some(rf) = entry.get("rustflags")
                    && let Some(flags) = parse_toml_rustflags(rf)
                {
                    target_flags.extend(flags);
                }
            }
        }
        if build_flags.is_none()
            && let Some(bf) = val.get("build").and_then(|b| b.get("rustflags"))
            && let Some(flags) = parse_toml_rustflags(bf)
        {
            build_flags = Some(flags);
        }
    }

    if !target_flags.is_empty() {
        target_flags
    } else {
        build_flags.unwrap_or_default()
    }
}

/// Build `CARGO_ENCODED_RUSTFLAGS` preserving existing env OR `.cargo/config.toml` rustflags
/// and appending `--cap-lints=warn` so `#![deny(warnings)]` / `-D warnings` never quarantine valid mutants.
fn cargo_encoded_rustflags_cap_lints(
    project_root: &Path,
    work_dir: &Path,
    orig_repo_dir: &Path,
) -> String {
    let mut flags: Vec<String> = if let Ok(enc) = std::env::var("CARGO_ENCODED_RUSTFLAGS")
        && !enc.is_empty()
    {
        enc.split('\x1f').map(String::from).collect()
    } else if let Ok(rf) = std::env::var("RUSTFLAGS")
        && !rf.is_empty()
    {
        rf.split_whitespace().map(String::from).collect()
    } else {
        read_cargo_config_rustflags(project_root, work_dir, orig_repo_dir)
    };
    flags.push("--cap-lints=warn".to_string());
    flags.join("\x1f")
}

fn prepare_rust_compile_once(
    orig_repo_dir: &Path,
    work_dir: &Path,
    project_root: &Path,
    all_tests: bool,
) -> Result<ExecPlan> {
    let (root_pkg_name, is_workspace, _root_non_harness) = read_cargo_toml_info(project_root);
    let selected_pkg = if all_tests {
        None
    } else {
        root_pkg_name.clone()
    };

    let mut args = vec!["test", "--no-run", "--message-format=json"];
    if all_tests && is_workspace {
        args.push("--workspace");
    }
    if let Some(ref name) = selected_pkg {
        args.push("-p");
        args.push(name);
    }

    let cap_rustflags = cargo_encoded_rustflags_cap_lints(project_root, work_dir, orig_repo_dir);
    let mut cargo_cmd = Command::new("cargo");
    cargo_cmd
        .args(&args)
        .current_dir(project_root)
        .env("CARGO_ENCODED_RUSTFLAGS", &cap_rustflags);

    // In isolated shadow mode, reuse the repo's existing `target/` directory if present so
    // dependencies don't recompile from scratch (never creating a new `target/` if none existed!).
    if work_dir != orig_repo_dir && std::env::var_os("CARGO_TARGET_DIR").is_none() {
        let orig_target = orig_repo_dir.join("target");
        if orig_target.is_dir() {
            cargo_cmd.env("CARGO_TARGET_DIR", orig_target);
        }
    }

    let out = cargo_cmd.output().context("run cargo test --no-run")?;
    let stdout_str = String::from_utf8_lossy(&out.stdout);

    if !out.status.success() {
        let mut rendered_errors = Vec::new();
        for line in stdout_str.lines() {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(line)
                && val.get("reason").and_then(|r| r.as_str()) == Some("compiler-message")
                && let Some(rendered) = val.pointer("/message/rendered").and_then(|r| r.as_str())
            {
                rendered_errors.push(rendered.to_string());
            }
        }
        let detail = if rendered_errors.is_empty() {
            String::from_utf8_lossy(&out.stderr).to_string()
        } else {
            rendered_errors.join("\n")
        };
        anyhow::bail!("cargo test --no-run failed:\n{}", detail.trim());
    }

    // First pass: collect compiled binary executables so integration tests reading `CARGO_BIN_EXE_<name>` work!
    let mut bin_exes: Vec<(String, String)> = Vec::new();
    for line in stdout_str.lines() {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(line)
            && val.get("reason").and_then(|r| r.as_str()) == Some("compiler-artifact")
            && !val
                .pointer("/profile/test")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            && let Some(exe) = val.get("executable").and_then(|e| e.as_str())
            && let Some(tname) = val.pointer("/target/name").and_then(|n| n.as_str())
        {
            bin_exes.push((format!("CARGO_BIN_EXE_{tname}"), exe.to_string()));
        }
    }

    // Cache per-manifest Cargo.toml metadata so workspace members get their own CARGO_PKG_NAME & harness settings!
    let mut manifest_cache: BTreeMap<PathBuf, (Option<String>, BTreeSet<String>)> = BTreeMap::new();
    let mut binaries = Vec::new();
    for line in stdout_str.lines() {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(line)
            && val.get("reason").and_then(|r| r.as_str()) == Some("compiler-artifact")
        {
            let is_test = val
                .pointer("/profile/test")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if is_test && let Some(exe) = val.get("executable").and_then(|e| e.as_str()) {
                let pkg_dir = val
                    .get("manifest_path")
                    .and_then(|m| m.as_str())
                    .and_then(|m| Path::new(m).parent())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| project_root.to_path_buf());
                let (member_pkg, member_non_harness) =
                    manifest_cache.entry(pkg_dir.clone()).or_insert_with(|| {
                        let (pn, _, nh) = read_cargo_toml_info(&pkg_dir);
                        (pn, nh)
                    });
                let target_name = val
                    .pointer("/target/name")
                    .and_then(|n| n.as_str())
                    .unwrap_or("");
                let mut extra_env = vec![(
                    "CARGO_MANIFEST_DIR".to_string(),
                    pkg_dir.to_string_lossy().to_string(),
                )];
                if let Some(ref pn) = *member_pkg {
                    extra_env.push(("CARGO_PKG_NAME".to_string(), pn.clone()));
                } else if let Some(ref pn) = root_pkg_name {
                    extra_env.push(("CARGO_PKG_NAME".to_string(), pn.clone()));
                }
                extra_env.extend(bin_exes.iter().cloned());

                let bin_args = if member_non_harness.contains(target_name) {
                    Vec::new()
                } else {
                    vec!["--quiet".into()]
                };
                binaries.push((PathBuf::from(exe), bin_args, pkg_dir, extra_env));
            }
        }
    }

    if binaries.is_empty() {
        return Ok(ExecPlan::Shell {
            label: "cargo test".into(),
            program: "cargo".into(),
            args: vec!["test".into(), "--quiet".into()],
            cwd: project_root.to_path_buf(),
            extra_env: vec![("CARGO_ENCODED_RUSTFLAGS".to_string(), cap_rustflags)],
            is_custom_cmd: false,
            allow_zero_test_fast_path: false,
        });
    }

    let label = match selected_pkg {
        Some(n) => format!("cargo test -p {n} (compiled once: {} bin)", binaries.len()),
        None => format!("cargo test (compiled once: {} bin)", binaries.len()),
    };

    Ok(ExecPlan::PrebuiltBinaries {
        label,
        binaries,
        _keepalive_dir: None,
    })
}

fn output_reports_zero_tests(out: &str) -> bool {
    out.lines().any(|line| {
        let t = line.trim();
        t.starts_with("No test files found")
            || t.starts_with("No tests found, exiting with code 0")
            || t.starts_with("Ran 0 tests in ")
    })
}

fn read_probe_reached_ids(probe_path: &Path) -> BTreeSet<usize> {
    let mut reached = BTreeSet::new();
    if let Ok(raw) = std::fs::read_to_string(probe_path) {
        for line in raw.lines() {
            if let Ok(id) = line.trim().parse::<usize>() {
                reached.insert(id);
            }
        }
    }
    reached
}

/// Checkout guard guaranteeing each concurrent worker thread has exclusive ownership of its
/// isolated `ExecPlan` (and workspace copy) for the duration of one mutant run!
struct PlanLease<'a> {
    pool: &'a Mutex<Vec<ExecPlan>>,
    plan: Option<ExecPlan>,
}

impl<'a> PlanLease<'a> {
    fn acquire(pool: &'a Mutex<Vec<ExecPlan>>, fallback: &ExecPlan) -> Self {
        let plan = pool
            .lock()
            .ok()
            .and_then(|mut v| v.pop())
            .unwrap_or_else(|| fallback.clone());
        Self {
            pool,
            plan: Some(plan),
        }
    }

    fn plan(&self) -> &ExecPlan {
        self.plan.as_ref().expect("lease holds plan")
    }
}

impl Drop for PlanLease<'_> {
    fn drop(&mut self) {
        if let Some(p) = self.plan.take()
            && let Ok(mut v) = self.pool.lock()
        {
            v.push(p);
        }
    }
}

struct RegisteredTempFile {
    _tmp: tempfile::NamedTempFile,
    path: PathBuf,
}

impl RegisteredTempFile {
    fn new() -> Option<Self> {
        let tmp = tempfile::NamedTempFile::new().ok()?;
        let path = tmp.path().to_path_buf();
        crate::schemata::register_temp_file(path.clone());
        Some(Self { _tmp: tmp, path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for RegisteredTempFile {
    fn drop(&mut self) {
        crate::schemata::unregister_temp_file(&self.path);
    }
}

/// Best-effort `(failing test, first failure line)` from the output of a failed run.
///
/// The result is recorded with each kill so it can be checked by hand, and the test name picks
/// a single test to rerun. A wrong guess is harmless: a rerun target is only trusted after it
/// passes on its own without the mutant.
/// Escapes `s` for a JavaScript regex.
fn escape_js_regex(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if "\\^$.|?*+()[]{}".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The file and the names (outermost `describe` first) of the first failing test, for the
/// runners that print the file apart from the test: Vitest's ` FAIL  file > describe > test`,
/// and Jest's ` FAIL  file` followed by `● describe › test`. `None` when the output does not
/// give both, for example when a whole test file failed to load.
pub fn parse_failed_test_location(output: &str) -> Option<(String, Vec<String>)> {
    let plain = strip_ansi(output);
    let mut jest_file: Option<String> = None;
    for raw in plain.lines() {
        let t = raw.trim();
        if let Some(rest) = t.strip_prefix("FAIL ") {
            let mut rest = rest.trim();
            // A Vitest workspace project prints `|name| ` before the file.
            if let Some(after) = rest.strip_prefix('|')
                && let Some((_, file)) = after.split_once("| ")
            {
                rest = file.trim();
            }
            if let Some((file, names)) = rest.split_once(" > ") {
                let names: Vec<String> = names.split(" > ").map(|n| n.trim().to_string()).collect();
                let file = file.trim();
                if file.is_empty() || names.iter().any(String::is_empty) {
                    return None;
                }
                return Some((file.to_string(), names));
            }
            if jest_file.is_none() && !rest.is_empty() {
                jest_file = Some(without_jest_duration(rest).to_string());
            }
            continue;
        }
        if let Some(file) = &jest_file
            && let Some(name) = t.strip_prefix("● ")
        {
            let name = name.trim();
            if name.is_empty() || name == "Test suite failed to run" || name.starts_with("Console")
            {
                return None;
            }
            let names: Vec<String> = name.split(" › ").map(|n| n.trim().to_string()).collect();
            if names.iter().any(String::is_empty) {
                return None;
            }
            return Some((file.clone(), names));
        }
    }
    None
}

/// Jest prints a slow file as `path (5.123 s)`.
fn without_jest_duration(s: &str) -> &str {
    if let Some(open) = s.rfind(" (")
        && let Some(inner) = s[open + 2..].strip_suffix(')')
        && inner.starts_with(|c: char| c.is_ascii_digit())
        && (inner.ends_with(" s") || inner.ends_with("ms") || inner.ends_with('s'))
    {
        return &s[..open];
    }
    s
}

pub fn parse_failure_details(output: &str) -> (Option<String>, Option<String>) {
    // Runners colour their output when `CI` is set, even into a pipe.
    let plain = strip_ansi(output);
    let lines: Vec<&str> = plain.lines().collect();
    let mut test: Option<String> = None;
    let mut line: Option<String> = None;
    let snip = |s: &str| Some(clean_snippet(s, 200));

    for (idx, raw) in lines.iter().enumerate() {
        let t = raw.trim();
        // pytest short summary: `FAILED path::test - message`, `ERROR path::test - message`
        if let Some(rest) = t
            .strip_prefix("FAILED ")
            .or_else(|| t.strip_prefix("ERROR "))
            && rest.contains("::")
        {
            let (id, msg) = split_pytest_summary(rest);
            test = Some(id.to_string());
            if !msg.is_empty() {
                line = snip(msg);
            }
            break;
        }
        // Go: `--- FAIL: TestName (0.00s)` followed by the `t.Errorf` output
        if let Some(rest) = t.strip_prefix("--- FAIL: ") {
            test = rest.split_whitespace().next().map(str::to_string);
            // A failing subtest is listed under its parent: the innermost one has the message.
            let mut idx = idx;
            while let Some(sub) = lines
                .get(idx + 1)
                .and_then(|n| n.trim().strip_prefix("--- FAIL: "))
            {
                test = sub.split_whitespace().next().map(str::to_string);
                idx += 1;
            }
            if let Some(next) = lines.get(idx + 1).map(|n| n.trim())
                && !next.is_empty()
                && !next.starts_with("--- ")
                && next != "FAIL"
            {
                line = snip(next);
            }
            break;
        }
        // Rust libtest: `---- module::name stdout ----`, or `test module::name ... FAILED`
        if let Some(name) = t
            .strip_prefix("---- ")
            .and_then(|r| r.strip_suffix(" stdout ----"))
            .or_else(|| {
                t.strip_prefix("test ")
                    .and_then(|r| r.strip_suffix(" ... FAILED"))
            })
        {
            test = Some(name.trim().to_string());
            break;
        }
        // Python unittest: `FAIL: test_x (pkg.mod.Class.test_x)`
        if let Some(rest) = t
            .strip_prefix("FAIL: ")
            .or_else(|| t.strip_prefix("ERROR: "))
            && let Some((name, inside)) = rest.split_once(" (")
        {
            let owner = inside.trim_end_matches(')').trim();
            let name = name.trim();
            test = Some(if owner.ends_with(name) {
                owner.to_string()
            } else {
                format!("{owner}.{name}")
            });
            break;
        }
        // Vitest and Jest: ` FAIL  file > test`; Jest: `● suite › test`; node:test: `✖ test`
        // or TAP `not ok 1 - test`
        if let Some(rest) = t
            .strip_prefix("FAIL ")
            .or_else(|| t.strip_prefix("● "))
            .or_else(|| t.strip_prefix("× "))
            .or_else(|| t.strip_prefix("✕ "))
            .or_else(|| t.strip_prefix("✖ "))
            .or_else(|| {
                t.strip_prefix("not ok ")
                    .and_then(|r| r.split_once(" - "))
                    .map(|(_, name)| name)
            })
            && !rest.trim().is_empty()
        {
            test = Some(clean_snippet(without_duration(rest.trim()), 200));
            break;
        }
    }

    if line.is_none() {
        // pytest prints the assertion as `E   ...`; Rust prints it after `panicked at file:line:`.
        line = lines.iter().enumerate().find_map(|(idx, raw)| {
            if let Some(rest) = raw.strip_prefix("E   ")
                && !rest.trim().is_empty()
            {
                return snip(rest);
            }
            let t = raw.trim();
            // `thread 'name' panicked at`, and since Rust 1.90 `thread 'name' (1234) panicked at`
            if t.starts_with("thread '") && t.contains(" panicked at ") {
                let next = lines.get(idx + 1).map(|n| n.trim()).unwrap_or("");
                return snip(if next.is_empty() { t } else { next });
            }
            None
        });
    }
    if line.is_none() {
        let is_noise = |t: &str| {
            t.is_empty() || t.starts_with("===") || t.starts_with("---") || t.starts_with("___")
        };
        let says_failure = |t: &str| {
            let low = t.to_ascii_lowercase();
            [
                "assert",
                "error",
                "exception",
                "panic",
                "expected",
                "failed",
            ]
            .iter()
            .any(|w| low.contains(w))
        };
        line = lines
            .iter()
            .map(|l| l.trim())
            .find(|t| !is_noise(t) && says_failure(t))
            .or_else(|| lines.iter().rev().map(|l| l.trim()).find(|t| !is_noise(t)))
            .and_then(snip);
    }
    (test, line)
}

/// "1 file", "2 files": the count in a targeted runner's label.
fn files_label(n: usize) -> String {
    if n == 1 {
        "1 file".to_string()
    } else {
        format!("{n} files")
    }
}

/// "1 matched file", "2 matched files".
fn matched_files_label(n: usize) -> String {
    format!("{n} matched {}", if n == 1 { "file" } else { "files" })
}

/// pytest stops before any test runs when a test file cannot be imported. The file is named in a
/// `____ ERROR collecting tests/test_app.py ____` header and the error follows as `E   ...`.
/// Used only for a failing baseline, where `parse_failure_details` found no test.
///
/// The error is the first `E   ` line that is not indented: a `SyntaxError` is preceded by
/// indented `E     File "/tmp/.../tests/test_app.py", line 1` and source lines. The file and line
/// from that `File` line are added when the path can be made relative to the repo copy, which
/// is known from pytest's `rootdir:` line or from the header's own path.
fn pytest_collection_error(output: &str) -> (Option<String>, Option<String>) {
    let plain = strip_ansi(output);
    let rootdir = plain
        .lines()
        .find_map(|l| l.trim().strip_prefix("rootdir: "))
        .map(|r| r.split(',').next().unwrap_or(r).trim().to_string());
    let mut lines = plain.lines();
    while let Some(raw) = lines.next() {
        let header = raw.trim().trim_matches('_').trim();
        let Some(file) = header.strip_prefix("ERROR collecting ") else {
            continue;
        };
        let file = file.trim();
        let errors: Vec<&str> = lines
            .take_while(|l| !l.starts_with("___") && !l.starts_with("==="))
            .filter_map(|l| l.strip_prefix("E   "))
            .collect();
        let message = errors
            .iter()
            .find(|l| !l.starts_with(char::is_whitespace))
            .or_else(|| errors.first())
            .map(|l| clean_snippet(l, 200))
            .filter(|l| !l.is_empty());
        let location = errors
            .iter()
            .find_map(|l| python_file_line(l.trim()))
            .and_then(|(path, line)| {
                repo_relative(&path, rootdir.as_deref(), file).map(|rel| format!("{rel}:{line}"))
            });
        let line = match (message, location) {
            (Some(m), Some(at)) if !m.contains(&at) => Some(format!("{m} ({at})")),
            (m, _) => m,
        };
        return (Some(file.to_string()), line);
    }
    (None, None)
}

/// `File "/tmp/x/tests/test_a.py", line 3` -> (`/tmp/x/tests/test_a.py`, 3).
fn python_file_line(l: &str) -> Option<(String, usize)> {
    let rest = l.strip_prefix("File \"")?;
    let (path, rest) = rest.split_once('"')?;
    let n = rest.trim_start_matches(',').trim().strip_prefix("line ")?;
    let n: usize = n
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    Some((path.to_string(), n))
}

/// `path` relative to the tree pytest ran in: under `rootdir`, or under the folder that holds
/// `header_file` when `path` ends with it. `None` when neither applies, so a temp path is never
/// shown.
fn repo_relative(path: &str, rootdir: Option<&str>, header_file: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    if let Some(root) = rootdir.map(|r| r.replace('\\', "/"))
        && let Some(rel) = path.strip_prefix(root.trim_end_matches('/'))
        && let Some(rel) = rel.strip_prefix('/')
    {
        return Some(rel.to_string());
    }
    let header = header_file.replace('\\', "/");
    path.ends_with(&format!("/{header}")).then_some(header)
}

/// Split the rest of a pytest summary line (`path::test[param] - message`) into id and message.
/// The id ends at the first ` - ` outside its `[...]`: a parametrized id can hold ` - ` itself,
/// and so can the message.
fn split_pytest_summary(rest: &str) -> (&str, &str) {
    let mut depth = 0usize;
    for (at, c) in rest.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            ' ' if depth == 0 && rest[at..].starts_with(" - ") => {
                return (rest[..at].trim(), rest[at + 3..].trim());
            }
            _ => {}
        }
    }
    match rest.split_once(" - ") {
        // Unbalanced brackets in the id: fall back to the first separator.
        Some((id, msg)) => (id.trim(), msg.trim()),
        None => (rest.trim(), ""),
    }
}

/// `clamps negative (0.77ms)` -> `clamps negative`: node:test appends how long the test took,
/// which would make the same failure read differently in two runs.
fn without_duration(name: &str) -> &str {
    if let Some((head, tail)) = name.rsplit_once(" (")
        && let Some(time) = tail.strip_suffix(')')
        && let Some(number) = time.strip_suffix("ms").or_else(|| time.strip_suffix('s'))
        && !number.is_empty()
        && number.chars().all(|c| c.is_ascii_digit() || c == '.')
    {
        return head.trim_end();
    }
    name
}

/// Drop ANSI colour and cursor sequences (`ESC [ ... letter`).
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for end in chars.by_ref() {
                if ('@'..='~').contains(&end) {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn is_failed_attempt(status: MutantStatus) -> bool {
    matches!(status, MutantStatus::Killed | MutantStatus::Timeout)
}

fn record_failure(o: &mut MutantOutcome, output: &str) {
    (o.failed_test, o.failure_line) = match o.status {
        MutantStatus::Killed => parse_failure_details(output),
        MutantStatus::Timeout => (None, Some(format!("timed out after {} ms", o.duration_ms))),
        MutantStatus::Survived | MutantStatus::CompileError => (None, None),
    };
    (o.failed_test_file, o.failed_test_names) = match o.status {
        MutantStatus::Killed => parse_failed_test_location(output)
            .map(|(file, names)| (Some(file), names))
            .unwrap_or_default(),
        _ => (None, Vec::new()),
    };
}

fn describe_failure(o: &MutantOutcome) -> String {
    match (&o.failed_test, &o.failure_line) {
        (Some(t), Some(l)) => format!("{t}: {l}"),
        (Some(t), None) => t.clone(),
        (None, Some(l)) => l.clone(),
        (None, None) => "the test command failed".to_string(),
    }
}

/// Rechecks kills that were seen while other mutants were running.
///
/// Such a kill is not proof: copies of a suite running at once can fail on a shared port,
/// database or temp path, or on a timing-sensitive test, and in v0.5.0 that failure was recorded
/// as a kill for whichever mutant was active. So every one of those kills has to fail again with
/// nothing else running before it counts. No kill is accepted because another mutant's failure
/// looked the same: a collision and a real kill can fail the same test with the same message.
///
/// - When the runner can run one test (`single_test_plan`), the failing test is run alone: it
///   must pass without the mutant and fail with it.
/// - Otherwise, or when that test passes alone with the mutant or cannot be run alone, the whole
///   command is rerun alone.
///
/// A rerun can only be trusted while the suite still passes without a mutant. That is checked
/// before the first whole-command rerun (the parallel phase may have left something broken for
/// a while) and again once every run is over (`suite_still_passes_clean`). Every mutant rerun
/// whose failure confirms a kill comes after a clean run of the same thing (the single test or
/// the whole command) that passed, with no failed run in between: after any rerun fails, both
/// checks are made again (`after_failed_rerun`).
struct KillRecheck<'a> {
    plan: &'a ExecPlan,
    timeout: Duration,
    clean_timeout: Duration,
    /// Does this test pass when run alone without any mutant? Forgotten after any failed rerun.
    passes_alone: BTreeMap<String, bool>,
    /// Tests that passed alone with a mutant on. Running them alone again tells nothing, so
    /// later kills that name them go straight to the whole command.
    silent_alone: BTreeSet<String>,
    /// Has the whole command been seen to pass without a mutant since the parallel phase?
    suite_checked: bool,
    after_timeout: bool,
    /// Kills whose rerun could not start, so the parallel verdict stands unchecked.
    unchecked: usize,
    warnings: Vec<String>,
}

impl KillRecheck<'_> {
    /// A rerun failed or timed out, and that can leave behind the very thing a recheck has to
    /// rule out (a lock, a temp file). No earlier clean pass vouches for the state after it, so
    /// the next mutant rerun, alone or of the whole command, first needs a clean run of the same
    /// thing that passes.
    fn after_failed_rerun(&mut self) {
        self.passes_alone.clear();
        self.suite_checked = false;
    }

    /// Returns `false` when the mutant passed alone and the kill was retracted.
    fn recheck(&mut self, o: &mut MutantOutcome) -> Result<bool> {
        if o.status == MutantStatus::Killed
            && let Some(single) = self.plan.single_test_plan_for(o)
            && !self.silent_alone.contains(single.label())
        {
            // The single-test plan's label names the test it selects.
            let test = single.label().to_string();
            let clean = match self.passes_alone.get(&test) {
                Some(&known) => known,
                None => {
                    let passed = execute_plan_with_probe(&single, None, None, self.clean_timeout).0
                        == MutantStatus::Survived;
                    if !passed {
                        self.after_failed_rerun();
                    }
                    self.passes_alone.insert(test.clone(), passed);
                    passed
                }
            };
            if clean {
                let (status, _code, duration_ms, out) =
                    execute_plan_with_probe(&single, Some(o.id), None, self.timeout);
                if status != MutantStatus::Survived {
                    self.after_failed_rerun();
                }
                if is_failed_attempt(status) {
                    o.confirmed = (status == MutantStatus::Killed).then_some(true);
                    o.status = status;
                    o.duration_ms = duration_ms;
                    record_failure(o, &out);
                    return Ok(true);
                }
                // Passed alone with the mutant on: only the whole command can settle it.
                self.silent_alone.insert(test);
            }
        }

        if !self.suite_checked {
            self.warnings.extend(suite_still_passes_clean(
                self.plan,
                self.clean_timeout,
                self.after_timeout,
            )?);
            self.suite_checked = true;
        }
        let (status, _code, duration_ms, out) =
            execute_plan_with_probe(self.plan, Some(o.id), None, self.timeout);
        if status != MutantStatus::Survived {
            self.after_failed_rerun();
        }
        Ok(match status {
            MutantStatus::Killed | MutantStatus::Timeout => {
                o.confirmed =
                    (status == MutantStatus::Killed || o.status == status).then_some(true);
                o.status = status;
                o.duration_ms = duration_ms;
                record_failure(o, &out);
                true
            }
            MutantStatus::Survived => {
                o.unreproduced_failure = Some(describe_failure(o));
                o.status = MutantStatus::Survived;
                o.duration_ms = duration_ms;
                o.failed_test = None;
                o.failure_line = None;
                o.failed_test_file = None;
                o.failed_test_names.clear();
                o.confirmed = None;
                false
            }
            // The rerun did not start: the parallel verdict stands, marked as not rechecked.
            MutantStatus::CompileError => {
                o.confirmed = Some(false);
                self.unchecked += 1;
                true
            }
        })
    }
}

/// Mutant progress on stderr (never stdout, so `--format json` output stays clean). On a TTY one
/// line is redrawn after every mutant. Otherwise (CI logs, `-o file` with stderr redirected) plain
/// lines are printed sparsely: at the start, then at most one every `LOG_EVERY`, and at the end.
/// The same rules cover the recheck of parallel kills (`Progress::start_recheck`).
struct Progress {
    phase: ProgressPhase,
    total: usize,
    tty: bool,
    start: Instant,
    /// (done, killed, survived, timed out, time of the last plain line)
    state: Mutex<(usize, usize, usize, usize, Instant)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProgressPhase {
    /// Running each mutant, counted out of the mutants to run.
    Mutants,
    /// Rerunning kills from a parallel run alone, counted out of the kills to recheck.
    Recheck,
}

impl Progress {
    const LOG_EVERY: Duration = Duration::from_secs(30);

    fn start(total: usize, label: &str) -> Self {
        Self::begin(ProgressPhase::Mutants, total, label)
    }

    fn start_recheck(kills: usize) -> Self {
        Self::begin(ProgressPhase::Recheck, kills, "")
    }

    fn begin(phase: ProgressPhase, total: usize, label: &str) -> Self {
        let tty = std::io::IsTerminal::is_terminal(&std::io::stderr());
        let now = Instant::now();
        let p = Self {
            phase,
            total,
            tty,
            start: now,
            state: Mutex::new((0, 0, 0, 0, now)),
        };
        if p.enabled() {
            p.emit(&Self::start_line(phase, total, label));
        }
        p
    }

    fn start_line(phase: ProgressPhase, total: usize, label: &str) -> String {
        match phase {
            ProgressPhase::Mutants => format!("running 0/{total} mutants ({label})..."),
            ProgressPhase::Recheck => format!("rechecking kills alone: 0/{total}..."),
        }
    }

    fn count_line(
        phase: ProgressPhase,
        done: usize,
        total: usize,
        killed: usize,
        survived: usize,
        timed_out: usize,
        eta: &str,
    ) -> String {
        let timeout_note = if timed_out > 0 {
            format!(", {timed_out} timed out")
        } else {
            String::new()
        };
        match phase {
            ProgressPhase::Mutants => {
                format!(
                    "{done}/{total} mutants ({killed} killed, {survived} survived{timeout_note}, ETA {eta})"
                )
            }
            ProgressPhase::Recheck => format!(
                "rechecking kills alone: {done}/{total} ({killed} failed again, {survived} passed alone{timeout_note}, ETA {eta})"
            ),
        }
    }

    fn enabled(&self) -> bool {
        self.total > 1
    }

    fn emit(&self, msg: &str) {
        use std::io::Write;
        let mut err = std::io::stderr().lock();
        if self.tty {
            let _ = write!(err, "\r\x1b[2Kbrakecheck: {msg}");
        } else {
            let _ = writeln!(err, "brakecheck: {msg}");
        }
        let _ = err.flush();
    }

    fn record(&self, status: MutantStatus) {
        if !self.enabled() {
            return;
        }
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        st.0 += 1;
        match status {
            MutantStatus::Killed => st.1 += 1,
            MutantStatus::Survived => st.2 += 1,
            MutantStatus::Timeout => st.3 += 1,
            _ => {}
        }
        let (done, killed, survived, timed_out, last) = *st;
        if !Self::should_print(self.tty, done, self.total, last.elapsed()) {
            return;
        }
        st.4 = Instant::now();
        let eta = format_eta(self.start.elapsed(), done, self.total);
        self.emit(&Self::count_line(
            self.phase, done, self.total, killed, survived, timed_out, &eta,
        ));
    }

    /// A TTY redraws every time; plain output prints the last mutant and otherwise waits
    /// `LOG_EVERY` since the previous line.
    fn should_print(tty: bool, done: usize, total: usize, since_last: Duration) -> bool {
        tty || done >= total || since_last >= Self::LOG_EVERY
    }

    fn finish(&self) {
        if self.enabled() && self.tty {
            use std::io::Write;
            let _ = write!(std::io::stderr(), "\r\x1b[2K");
            let _ = std::io::stderr().flush();
        }
    }
}

/// `confirm_parallel_kills_with` without progress output, for tests.
#[cfg(test)]
fn confirm_parallel_kills(
    plan: &ExecPlan,
    outcomes: &mut [MutantOutcome],
    timeout: Duration,
    clean_timeout: Duration,
    warnings: &mut Vec<String>,
) -> Result<(Vec<usize>, usize)> {
    // Fewer than two to count keeps `Progress` silent.
    let quiet = Progress::start_recheck(0);
    confirm_parallel_kills_with(plan, outcomes, timeout, clean_timeout, warnings, &quiet)
}

/// See `KillRecheck`. Returns the indexes of the retracted kills and how many kills could not
/// be rechecked; `warnings` gets what the report should say about the suite itself. Each
/// rechecked kill is counted on `progress`, started with `count_recheck_candidates(outcomes)`.
fn confirm_parallel_kills_with(
    plan: &ExecPlan,
    outcomes: &mut [MutantOutcome],
    timeout: Duration,
    clean_timeout: Duration,
    warnings: &mut Vec<String>,
    progress: &Progress,
) -> Result<(Vec<usize>, usize)> {
    let mut recheck = KillRecheck {
        plan,
        timeout,
        clean_timeout,
        passes_alone: BTreeMap::new(),
        silent_alone: BTreeSet::new(),
        suite_checked: false,
        after_timeout: any_timed_out(outcomes),
        unchecked: 0,
        warnings: Vec::new(),
    };
    let mut retracted: Vec<usize> = Vec::new();
    for (idx, o) in outcomes.iter_mut().enumerate() {
        if is_failed_attempt(o.status) {
            let kept = recheck.recheck(o)?;
            progress.record(o.status);
            if !kept {
                retracted.push(idx);
            }
        }
    }
    warnings.append(&mut recheck.warnings);
    Ok((retracted, recheck.unchecked))
}

fn any_timed_out(outcomes: &[MutantOutcome]) -> bool {
    outcomes.iter().any(|o| o.status == MutantStatus::Timeout)
}

/// A kill or a timeout is the only thing that can leave the suite broken for the runs after it,
/// so only then is the control at the end worth a run.
fn any_failed_attempt(outcomes: &[MutantOutcome]) -> bool {
    outcomes.iter().any(|o| is_failed_attempt(o.status))
}

/// The tests passed before the mutants ran and fail afterwards with every mutant switched off.
/// Whatever broke them also failed the runs after it, so no kill in this run can be trusted.
#[derive(Debug)]
pub struct SuiteBrokenError(String);

impl std::fmt::Display for SuiteBrokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SuiteBrokenError {}

/// Runs the tests once more without any mutant, after mutants have run.
///
/// A test that fails can leave something behind (a lock, a file, a database row), and a run
/// that times out is stopped before it can clean up. Every run after it then fails too, with or
/// without a mutant, and each of those failures would be recorded as a kill, also when the run
/// is rerun alone. If the suite still passes clean, no such leftover is there now. If it fails
/// twice the run stops; if it fails once and then passes, a test is flaky and the report says
/// so. A leftover that breaks exactly one later run and is gone by the time this runs is not
/// seen.
fn suite_still_passes_clean(
    plan: &ExecPlan,
    timeout: Duration,
    after_timeout: bool,
) -> Result<Option<String>> {
    let mut first_failure = None;
    for _ in 0..2 {
        let (status, _code, _ms, out) = execute_plan_with_probe(plan, None, None, timeout);
        if status == MutantStatus::Survived {
            return Ok(first_failure.map(|why| {
                format!(
                    "the tests failed once without any mutant after the mutants ran ({why}) and passed when run again: a test is flaky here, so treat this run's kills with care."
                )
            }));
        }
        first_failure.get_or_insert_with(|| match parse_failure_details(&out) {
            (Some(test), Some(line)) => format!("{test}: {line}"),
            (Some(only), None) | (None, Some(only)) => only,
            (None, None) => "no output".to_string(),
        });
    }
    let (cause, advice) = if after_timeout {
        (
            "A run that timed out was stopped before it could clean up, or a test that failed left something behind (a lock, a file, a database row)",
            "Make the tests clean up when they fail and clear stale state when they start",
        )
    } else {
        (
            "A test that failed left something behind (a lock, a file, a database row)",
            "Make the tests clean up when they fail",
        )
    };
    Err(SuiteBrokenError(format!(
        "baseline tests failed after the mutants ran ({}): {}\nThey passed before the first mutant ran and now fail twice with every mutant switched off. {cause}, so the runs after it fail whatever the mutant does and no kill in this run can be trusted. {advice}, then run again.",
        plan.label(),
        first_failure.unwrap_or_default()
    ))
    .into())
}

/// What the report says about a recheck that changed or could not check a verdict.
fn recheck_warnings(
    outcomes: &[MutantOutcome],
    retracted: &[usize],
    unchecked: usize,
    ran_at_once: usize,
) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(&first) = retracted.first() {
        warnings.push(format!(
            "{} mutant(s) failed while {ran_at_once} mutants were running at once but passed when rerun alone, so they are reported as survivors, not kills. Something in this suite is not safe to run in parallel (a shared port, database or temp path, or a timing-sensitive test). First failure that did not repeat: {}",
            retracted.len(),
            outcomes[first]
                .unreproduced_failure
                .as_deref()
                .unwrap_or("unknown")
        ));
    }
    if unchecked > 0 {
        warnings.push(format!(
            "{unchecked} kill(s) from the parallel run could not be rechecked alone because the rerun did not start; they are listed with `confirmed: false`."
        ));
    }
    warnings
}

/// At `-j 1`: recheck kills whose previous run failed or timed out. Use the failing test
/// when the runner can rerun it alone, or the whole command otherwise.
fn recheck_kills_after_a_failure(
    plan: &ExecPlan,
    outcomes: &mut [MutantOutcome],
    ids: &BTreeSet<usize>,
    timeout: Duration,
    clean_timeout: Duration,
) -> Result<Vec<String>> {
    let selected: Vec<usize> = outcomes
        .iter()
        .enumerate()
        .filter(|(_, o)| ids.contains(&o.id) && o.status == MutantStatus::Killed)
        .map(|(idx, _)| idx)
        .collect();
    if selected.is_empty() {
        return Ok(Vec::new());
    }
    let progress = Progress::start_recheck(selected.len());
    let mut recheck = KillRecheck {
        plan,
        timeout,
        clean_timeout,
        passes_alone: BTreeMap::new(),
        silent_alone: BTreeSet::new(),
        suite_checked: false,
        after_timeout: any_timed_out(outcomes),
        unchecked: 0,
        warnings: Vec::new(),
    };
    let mut retracted: Vec<usize> = Vec::new();
    for idx in selected {
        let o = &mut outcomes[idx];
        let kept = recheck.recheck(o);
        progress.record(o.status);
        if !kept? {
            retracted.push(idx);
        }
    }
    progress.finish();
    let mut warnings = recheck.warnings;
    if let Some(&first) = retracted.first() {
        warnings.push(format!(
            "{} mutant(s) failed right after a run that failed or timed out, but passed when rechecked, so they are reported as survivors, not kills. A failed run here leaves something behind (a lock, a file, a database row) that breaks the next run. First failure that did not repeat: {}",
            retracted.len(),
            outcomes[first]
                .unreproduced_failure
                .as_deref()
                .unwrap_or("unknown")
        ));
    }
    if recheck.unchecked > 0 {
        warnings.push(format!(
            "{} kill(s) that followed a failed run could not be rechecked because the rerun did not start; they are listed with `confirmed: false`.",
            recheck.unchecked
        ));
    }
    Ok(warnings)
}

/// Bytes no supported language can parse: a NUL byte (Python refuses it outright) and unbalanced
/// brackets, quotes and a block comment for JS/TS, Go and Rust.
const CANARY_BYTES: &[u8] = b"\0 brakecheck canary ((( [[[ {{{ \" ' ` /* \0\n";

/// Overwrite an existing file's content without replacing the file: open for write and truncate,
/// so its mode, inode and any symlink to it stay as they are.
fn overwrite_file_content(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)?;
    f.write_all(bytes)?;
    f.flush()
}

/// The canary could not put a file's content back. The run must stop: the tree it would go on
/// testing is broken.
#[derive(Debug)]
pub struct CanaryRestoreError(String);

impl std::fmt::Display for CanaryRestoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "could not restore files after the --cmd canary: {}",
            self.0
        )
    }
}

impl std::error::Error for CanaryRestoreError {}

/// Writes the saved content back into each file the canary broke. `restore` reports failures;
/// `Drop` (reached only on a panic) restores what is left and prints any failure.
struct CanaryRestore(Vec<(PathBuf, Vec<u8>)>);

impl CanaryRestore {
    fn restore(&mut self) -> Result<()> {
        let mut failed = Vec::new();
        for (path, bytes) in self.0.drain(..) {
            if let Err(err) = overwrite_file_content(&path, &bytes) {
                failed.push(format!("{}: {err}", path.display()));
            }
        }
        if failed.is_empty() {
            Ok(())
        } else {
            Err(CanaryRestoreError(failed.join("; ")).into())
        }
    }
}

impl Drop for CanaryRestore {
    fn drop(&mut self) {
        if let Err(err) = self.restore() {
            eprintln!("brakecheck: error: {err:#}");
        }
    }
}

/// The files the canary may break, with their current content, or `None` when any of them is not
/// a regular file that really lives inside the shadow copy. The copy links dependency folders
/// (`node_modules`, `.venv`, `venv` at any depth) back to the real ones, so a path under
/// `shadow_root` can be the user's own file; the canary must never write there.
fn canary_targets(shadow_root: &Path, files: &BTreeSet<String>) -> Option<Vec<(PathBuf, Vec<u8>)>> {
    let real_root = std::fs::canonicalize(shadow_root).ok()?;
    let mut saved = Vec::with_capacity(files.len());
    for rel in files {
        let full = shadow_root.join(rel);
        let is_regular = std::fs::symlink_metadata(&full).is_ok_and(|m| m.file_type().is_file());
        let inside = std::fs::canonicalize(&full).is_ok_and(|real| real.starts_with(&real_root));
        if !is_regular || !inside {
            return None;
        }
        saved.push((full.clone(), std::fs::read(&full).ok()?));
    }
    Some(saved)
}

/// Wrong-tree canary for a custom `--cmd` whose baseline reached no instrumented site. Runs only
/// in an isolated shadow copy (`shadow_root`), never on the user's tree. It overwrites each
/// mutated file there with bytes that cannot parse, runs the command once and writes the
/// instrumented content back. Returns the files when the command still passed (its result cannot
/// depend on them, so no mutant in them can be killed), and an empty set when it failed or the
/// canary could not run.
fn cmd_ignores_mutated_files(
    plan: &ExecPlan,
    shadow_root: &Path,
    mutants: &[Mutant],
    timeout: Duration,
) -> Result<BTreeSet<String>> {
    let files: BTreeSet<String> = mutants.iter().map(|m| m.file.clone()).collect();
    let Some(saved) = canary_targets(shadow_root, &files) else {
        return Ok(BTreeSet::new());
    };
    let mut restore = CanaryRestore(Vec::with_capacity(saved.len()));
    for (full, bytes) in saved {
        let broke = overwrite_file_content(&full, CANARY_BYTES);
        restore.0.push((full, bytes));
        if broke.is_err() {
            restore.restore()?;
            return Ok(BTreeSet::new());
        }
    }
    let (status, _ms, _out) = execute_plan(plan, None, timeout);
    restore.restore()?;
    Ok(if status == MutantStatus::Survived {
        files
    } else {
        BTreeSet::new()
    })
}

fn count_recheck_candidates(outcomes: &[MutantOutcome]) -> usize {
    outcomes
        .iter()
        .filter(|o| is_failed_attempt(o.status))
        .count()
}

fn format_eta(elapsed: Duration, done: usize, total: usize) -> String {
    if done == 0 {
        return "0s".to_string();
    }
    let secs = (elapsed.as_secs_f64() / done as f64 * (total - done) as f64).ceil() as u64;
    if secs >= 3600 {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_mutants(
    plan: &ExecPlan,
    worker_plans: Option<Vec<ExecPlan>>,
    mutants: &[Mutant],
    workers: usize,
    timeout_factor: f64,
    min_timeout_ms: u64,
    baseline_timeout_secs: u64,
    shadow_root: Option<&Path>,
) -> Result<(u64, Vec<MutantOutcome>, Vec<String>)> {
    let probe_tmp = RegisteredTempFile::new();
    let probe_path = probe_tmp.as_ref().map(|f| f.path());

    let (base_status, base_code, base_ms, base_out) = execute_plan_with_probe(
        plan,
        None,
        probe_path,
        Duration::from_secs(baseline_timeout_secs.max(5)),
    );

    let allow_fast = matches!(
        plan,
        ExecPlan::Shell {
            allow_zero_test_fast_path: true,
            ..
        }
    );
    // Python 3.12+ `unittest discover` exits with code 5 when 0 tests ran; treat that as 0-test fast path!
    let zero_tests_ran = allow_fast
        && output_reports_zero_tests(&base_out)
        && (base_status == MutantStatus::Survived || base_code == Some(5));

    if zero_tests_ran {
        eprintln!(
            "brakecheck: note: 0 matching tests ran for {} ({} survived immediately; pass --all-tests to run the full suite)",
            plan.label(),
            if mutants.len() == 1 {
                "1 mutant".to_string()
            } else {
                format!("{} mutants", mutants.len())
            }
        );
        let mut outcomes: Vec<MutantOutcome> = mutants
            .iter()
            .map(|m| {
                let mut o = MutantOutcome::new(m, MutantStatus::Survived, 0);
                o.covered = Some(false);
                o
            })
            .collect();
        outcomes.sort_by_key(|o| (o.impact, o.id));
        return Ok((base_ms, outcomes, Vec::new()));
    }

    if base_status == MutantStatus::Timeout {
        return Err(BaselineTimeout::new(baseline_timeout_secs, plan.label()).into());
    }

    if base_status != MutantStatus::Survived {
        return Err(baseline_failure(
            plan,
            base_status,
            &base_out,
            baseline_timeout_secs,
            "",
        ));
    }

    let reached_ids = probe_path.map(read_probe_reached_ids).unwrap_or_default();
    let custom_cmd_reached_nothing = reached_ids.is_empty() && plan.is_custom_cmd();
    let mut ignored_files = BTreeSet::new();
    if custom_cmd_reached_nothing {
        eprintln!(
            "brakecheck: warning: the --cmd baseline reached no instrumented site; its tests may not load the changed files, or it may test another tree (for example a script that `cd`s elsewhere)"
        );
        if let Some(root) = shadow_root {
            ignored_files = cmd_ignores_mutated_files(
                plan,
                root,
                mutants,
                Duration::from_secs(baseline_timeout_secs.max(5)),
            )?;
            if !ignored_files.is_empty() {
                eprintln!(
                    "brakecheck: warning: --cmd still passed with the changed files made unparseable; their mutants are not run and are reported as not run"
                );
            }
        }
    }
    let has_browser_e2e = plan.has_browser_e2e();
    // Skip an unreached mutant ONLY if at least one site in the SAME file was reached during
    // baseline (proving that file executes in a probe-capable runtime, avoiding false skips in
    // multi-runtime suites like Vitest + browser/workerd pools!).
    let reached_files: BTreeSet<&str> = mutants
        .iter()
        .filter(|m| reached_ids.contains(&m.id))
        .map(|m| m.file.as_str())
        .collect();

    let mut outcomes = Vec::with_capacity(mutants.len());
    let mut to_execute: Vec<&Mutant> = Vec::new();
    for m in mutants {
        if ignored_files.contains(&m.file)
            || (!has_browser_e2e
                && reached_files.contains(m.file.as_str())
                && !reached_ids.contains(&m.id))
        {
            let mut o = MutantOutcome::new(m, MutantStatus::Survived, 0);
            o.covered = Some(false);
            if ignored_files.contains(&m.file) {
                o.ran = Some(false);
            }
            outcomes.push(o);
        } else {
            to_execute.push(m);
        }
    }

    let timeout_ms = ((base_ms as f64) * timeout_factor)
        .round()
        .max(min_timeout_ms as f64) as u64;
    let timeout = Duration::from_millis(timeout_ms);

    let progress = Progress::start(to_execute.len(), plan.label());

    let effective_workers = match &worker_plans {
        Some(vp) if !vp.is_empty() => workers.min(vp.len()).max(1),
        _ => workers.max(1),
    };
    let plan_pool = Mutex::new(worker_plans.unwrap_or_default());

    let run_one = |m: &Mutant| {
        let lease = PlanLease::acquire(&plan_pool, plan);
        let (status, _code, duration_ms, out) =
            execute_plan_with_probe(lease.plan(), Some(m.id), None, timeout);
        progress.record(status);
        let mut o = MutantOutcome::new(m, status, duration_ms);
        if reached_files.contains(m.file.as_str()) {
            o.covered = Some(reached_ids.contains(&m.id));
        }
        record_failure(&mut o, &out);
        o
    };

    // One worker runs the mutants in order, so each run has a previous run. A failed or timed
    // out run can leave something behind that fails exactly the next run and is then gone;
    // those kills are rechecked below.
    let mut after_failure: BTreeSet<usize> = BTreeSet::new();
    let mut executed_outcomes: Vec<MutantOutcome> = if effective_workers == 1 {
        let mut previous_failed = false;
        let mut outcomes = Vec::with_capacity(to_execute.len());
        for m in &to_execute {
            let o = run_one(m);
            if previous_failed && o.status == MutantStatus::Killed {
                after_failure.insert(o.id);
            }
            previous_failed = is_failed_attempt(o.status);
            outcomes.push(o);
        }
        outcomes
    } else {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(effective_workers)
            .build()
            .context("build rayon worker pool")?;
        pool.install(|| to_execute.par_iter().map(|m| run_one(m)).collect())
    };

    progress.finish();

    let mut warnings = Vec::new();
    let ran_at_once = effective_workers.min(to_execute.len());
    if ran_at_once > 1 {
        executed_outcomes.sort_by_key(|o| o.id);
        let recheck_progress =
            Progress::start_recheck(count_recheck_candidates(&executed_outcomes));
        let rechecked = confirm_parallel_kills_with(
            plan,
            &mut executed_outcomes,
            timeout,
            Duration::from_secs(baseline_timeout_secs.max(5)),
            &mut warnings,
            &recheck_progress,
        );
        recheck_progress.finish();
        let (retracted, unchecked) = rechecked?;
        warnings.extend(recheck_warnings(
            &executed_outcomes,
            &retracted,
            unchecked,
            ran_at_once,
        ));
    } else {
        warnings.extend(recheck_kills_after_a_failure(
            plan,
            &mut executed_outcomes,
            &after_failure,
            timeout,
            Duration::from_secs(baseline_timeout_secs.max(5)),
        )?);
    }
    if any_failed_attempt(&executed_outcomes) {
        warnings.extend(suite_still_passes_clean(
            plan,
            Duration::from_secs(baseline_timeout_secs.max(5)),
            any_timed_out(&executed_outcomes),
        )?);
    }

    outcomes.append(&mut executed_outcomes);
    outcomes.sort_by_key(|o| (o.impact, o.id));

    let all_survived =
        !outcomes.is_empty() && outcomes.iter().all(|o| o.status == MutantStatus::Survived);
    if !ignored_files.is_empty() {
        let names: Vec<&str> = ignored_files.iter().map(String::as_str).collect();
        warnings.push(format!(
            "--cmd still passed with {} made unparseable in the tree brakecheck mutates, so no mutant there can be killed and none was run. Either its tests do not load these files, or it runs another tree (for example a script that `cd`s elsewhere).",
            names.join(", ")
        ));
    } else if reached_ids.is_empty() && all_survived {
        warnings.push(
            "0 mutant sites were reached during baseline — changed code may not be covered by tests, or the test runtime (browser/edge/container) did not receive __BC_M."
                .to_string(),
        );
    }

    Ok((base_ms, outcomes, warnings))
}

#[allow(dead_code)]
pub fn detect_primary_family(mutants: &[Mutant]) -> Option<LanguageId> {
    mutants.first().map(|m| m.language)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn canary_never_targets_a_file_reached_through_a_linked_folder() {
        // The shadow copy links a folder named `venv` back to the real one, as it does for any
        // `venv`, `.venv` or `node_modules` folder. A source file under it is the user's file.
        let real = tempfile::tempdir().unwrap();
        let shadow = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(real.path().join("pkg/venv")).unwrap();
        std::fs::write(real.path().join("pkg/venv/core.py"), "x = 1\n").unwrap();
        std::fs::create_dir_all(shadow.path().join("pkg")).unwrap();
        std::os::unix::fs::symlink(real.path().join("pkg/venv"), shadow.path().join("pkg/venv"))
            .unwrap();
        std::fs::write(shadow.path().join("pkg/app.py"), "y = 2\n").unwrap();

        let own: BTreeSet<String> = ["pkg/app.py".to_string()].into();
        let saved = canary_targets(shadow.path(), &own).expect("a file of the copy itself");
        assert_eq!(
            saved,
            [(shadow.path().join("pkg/app.py"), b"y = 2\n".to_vec())]
        );

        // One file outside the copy is enough to call the canary off for the whole group.
        let mixed: BTreeSet<String> =
            ["pkg/app.py".to_string(), "pkg/venv/core.py".to_string()].into();
        assert!(canary_targets(shadow.path(), &mixed).is_none());
        // A symlinked file and a missing file are refused as before.
        std::os::unix::fs::symlink(
            real.path().join("pkg/venv/core.py"),
            shadow.path().join("pkg/link.py"),
        )
        .unwrap();
        for rel in ["pkg/link.py", "pkg/gone.py"] {
            let one: BTreeSet<String> = [rel.to_string()].into();
            assert!(canary_targets(shadow.path(), &one).is_none(), "{rel}");
        }
    }

    #[test]
    fn canary_restore_keeps_mode_and_reports_a_failed_write() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("app.py");
        std::fs::write(&file, "x = 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o751)).unwrap();
        }
        overwrite_file_content(&file, CANARY_BYTES).unwrap();
        let mut ok = CanaryRestore(vec![(file.clone(), b"x = 1\n".to_vec())]);
        ok.restore().unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"x = 1\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o751);
        }

        // A file that is gone is not recreated, and the failure is an error the run stops on.
        let gone = tmp.path().join("gone.py");
        let mut bad = CanaryRestore(vec![(gone.clone(), b"y\n".to_vec())]);
        let err = bad.restore().unwrap_err();
        assert!(err.is::<CanaryRestoreError>(), "{err:#}");
        assert!(!gone.exists());
    }

    #[test]
    fn plain_progress_is_sparse_and_eta_is_readable() {
        let s = Duration::from_secs;
        // Plain (non-TTY) output: nothing between lines until 30 s pass, always the last mutant.
        assert!(!Progress::should_print(false, 5, 100, s(29)));
        assert!(Progress::should_print(false, 5, 100, s(30)));
        assert!(Progress::should_print(false, 100, 100, s(0)));
        // A TTY line is redrawn after every mutant.
        assert!(Progress::should_print(true, 5, 100, s(0)));

        // The recheck of parallel kills has its own labelled line, counted in kills.
        assert_eq!(
            Progress::start_line(ProgressPhase::Recheck, 3, ""),
            "rechecking kills alone: 0/3..."
        );
        assert_eq!(
            Progress::count_line(ProgressPhase::Recheck, 2, 3, 1, 1, 0, "4s"),
            "rechecking kills alone: 2/3 (1 failed again, 1 passed alone, ETA 4s)"
        );
        assert_eq!(
            Progress::count_line(ProgressPhase::Mutants, 2, 3, 1, 0, 1, "4s"),
            "2/3 mutants (1 killed, 0 survived, 1 timed out, ETA 4s)"
        );

        assert_eq!(format_eta(s(10), 0, 4), "0s");
        assert_eq!(format_eta(s(10), 1, 4), "30s");
        assert_eq!(format_eta(s(60), 1, 3), "2m 0s");
        assert_eq!(format_eta(s(3600), 1, 3), "2h 0m");
        assert_eq!(format_eta(s(60), 1, 2), "1m 0s");
        assert_eq!(format_eta(s(59), 1, 2), "59s");
        assert_eq!(format_eta(s(3600), 1, 2), "1h 0m");
        assert_eq!(format_eta(s(3599), 1, 2), "59m 59s");
        assert_eq!(format_eta(s(10), 4, 4), "0s");
    }

    #[test]
    fn mixed_monorepo_jest_package_keeps_jest_even_when_root_has_vitest() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("node_modules/.bin")).unwrap();
        std::fs::write(root.join("node_modules/.bin").join(bin_name("vitest")), "").unwrap();
        std::fs::write(root.join("node_modules/.bin").join(bin_name("jest")), "").unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"workspaces":["packages/*"],"devDependencies":{"vitest":"^3.0.0"}}"#,
        )
        .unwrap();

        let pkg = root.join("packages/legacy");
        std::fs::create_dir_all(pkg.join("src")).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{"name":"legacy","devDependencies":{"jest":"^29.0.0"}}"#,
        )
        .unwrap();
        std::fs::write(pkg.join("src/a.ts"), "export const x = 1;\n").unwrap();

        let plan = detect_js_plan(
            root,
            &pkg,
            &["packages/legacy/src/a.ts".to_string()],
            false,
            false,
        )
        .unwrap();
        assert!(
            plan.label().starts_with("jest"),
            "expected jest for legacy package, got {}",
            plan.label()
        );
        if let ExecPlan::Shell { program, .. } = plan {
            assert!(
                program.contains("node_modules"),
                "expected hoisted jest bin, got {program}"
            );
        } else {
            panic!("expected Shell plan");
        }
    }

    #[test]
    fn vite_plus_monorepo_detects_hoisted_vp_test_related() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("node_modules/.bin")).unwrap();
        std::fs::write(root.join("node_modules/.bin").join(bin_name("vp")), "").unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"devDependencies":{"vite-plus":"^1.8.0"}}"#,
        )
        .unwrap();

        let pkg = root.join("apps/server");
        std::fs::create_dir_all(pkg.join("src")).unwrap();
        std::fs::write(
            pkg.join("package.json"),
            r#"{"name":"server","scripts":{"test":"vp test run"},"devDependencies":{"vite-plus":"catalog:"}}"#,
        )
        .unwrap();
        std::fs::write(pkg.join("src/app.ts"), "export const ok = true;\n").unwrap();

        let plan = detect_js_plan(
            root,
            &pkg,
            &["apps/server/src/app.ts".to_string()],
            false,
            false,
        )
        .unwrap();
        assert!(
            plan.label().starts_with("vp test related"),
            "expected vp test related, got {}",
            plan.label()
        );
        if let ExecPlan::Shell { program, args, .. } = plan {
            assert!(program.contains("node_modules"));
            assert_eq!(args[0], "test");
            assert_eq!(args[1], "related");
            assert_eq!(args[2], "src/app.ts");
        } else {
            panic!("expected Shell plan");
        }
    }

    #[test]
    fn npx_fallback_passes_no_install_and_e2e_detection_catches_npm_run_e2e() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("package.json"),
            r#"{"devDependencies":{"vitest":"^3.0.0"}}"#,
        )
        .unwrap();
        let plan = detect_js_plan(root, root, &["src/a.ts".to_string()], false, false).unwrap();
        if let ExecPlan::Shell { args, .. } = plan {
            assert_eq!(args[0], "--no-install");
        } else {
            panic!("expected Shell plan");
        }
        assert!(is_browser_e2e_step(
            "sh",
            &["-c".into(), "npm run e2e".into()]
        ));
    }

    #[test]
    fn js_test_script_preserves_env_and_config_flags_and_defers_chained_scripts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("node_modules/.bin")).unwrap();
        std::fs::write(root.join("node_modules/.bin").join(bin_name("vitest")), "").unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"scripts":{"test":"NODE_ENV=test TZ=UTC vitest run --config vitest.unit.ts --project unit"},"devDependencies":{"vitest":"^3.0.0"}}"#,
        )
        .unwrap();

        let plan = detect_js_plan(root, root, &["src/a.ts".to_string()], false, false).unwrap();
        if let ExecPlan::Shell {
            args, extra_env, ..
        } = plan
        {
            assert!(args.windows(2).any(|w| w == ["--config", "vitest.unit.ts"]));
            assert!(args.windows(2).any(|w| w == ["--project", "unit"]));
            assert!(extra_env.contains(&("NODE_ENV".to_string(), "test".to_string())));
            assert!(extra_env.contains(&("TZ".to_string(), "UTC".to_string())));
        } else {
            panic!("expected Shell plan");
        }

        // Chained script must fall back to npm/pnpm test instead of bypassing the build step.
        std::fs::write(
            root.join("package.json"),
            r#"{"scripts":{"test":"npm run build && vitest run"},"devDependencies":{"vitest":"^3.0.0"}}"#,
        )
        .unwrap();
        let chained = detect_js_plan(root, root, &["src/a.ts".to_string()], false, false).unwrap();
        assert!(
            chained.label() == "npm test" || chained.label() == "pnpm test",
            "expected npm/pnpm test for chained script, got {}",
            chained.label()
        );
    }

    #[test]
    fn failure_details_name_the_test_and_first_line_for_each_runner() {
        let pytest = "F\n___ test_neg ___\n    def test_neg():\n>       assert f(-5) == -1\nE       assert None == -1\n\ntests/test_calc.py:5: AssertionError\n=== short test summary info ===\nFAILED tests/test_calc.py::test_neg - assert None == -1\n1 failed in 0.02s\n";
        assert_eq!(
            parse_failure_details(pytest),
            (
                Some("tests/test_calc.py::test_neg".into()),
                Some("assert None == -1".into())
            )
        );
        // A summary line with no message falls back to the `E` line.
        let pytest_bare = "E   ValueError: boom\nFAILED tests/test_calc.py::T::test_neg\n";
        assert_eq!(
            parse_failure_details(pytest_bare),
            (
                Some("tests/test_calc.py::T::test_neg".into()),
                Some("ValueError: boom".into())
            )
        );

        let go = "--- FAIL: TestClamp/negative (0.00s)\n    calc_test.go:9: got 5, want 0\nFAIL\nFAIL\texample.com/demo\t0.003s\n";
        assert_eq!(
            parse_failure_details(go),
            (
                Some("TestClamp/negative".into()),
                Some("calc_test.go:9: got 5, want 0".into())
            )
        );

        // A parametrized id that contains the separator itself.
        assert_eq!(
            parse_failure_details(
                "FAILED tests/test_calc.py::test_b[neg - one] - assert -5 == -1\n"
            ),
            (
                Some("tests/test_calc.py::test_b[neg - one]".into()),
                Some("assert -5 == -1".into())
            )
        );

        // The message can hold `] - ` too, and so can a bracket inside the id.
        assert_eq!(
            parse_failure_details(
                "FAILED tests/test_calc.py::TestScale::test_big - AssertionError: list [1] - broke\n"
            ),
            (
                Some("tests/test_calc.py::TestScale::test_big".into()),
                Some("AssertionError: list [1] - broke".into())
            )
        );
        assert_eq!(
            parse_failure_details("FAILED t.py::test_b[pos [x] - y] - boom\n")
                .0
                .as_deref(),
            Some("t.py::test_b[pos [x] - y]")
        );
        assert_eq!(
            parse_failure_details("FAILED t.py::test_b[open - boom\n"),
            (Some("t.py::test_b[open".into()), Some("boom".into()))
        );

        // Go lists a failing subtest under its parent; the message follows the innermost one.
        let go_sub = "--- FAIL: TestClamp (0.00s)\n    --- FAIL: TestClamp/negative (0.00s)\n        calc_test.go:9: got 5, want 0\nFAIL\n";
        assert_eq!(
            parse_failure_details(go_sub),
            (
                Some("TestClamp/negative".into()),
                Some("calc_test.go:9: got 5, want 0".into())
            )
        );

        // Current Rust prints the thread id after the name; older Rust did not.
        let rust = "running 2 tests\n.F\nfailures:\n\n---- tests::clamps stdout ----\nretrying: the worker panicked at step 2\nthread pool ready\nthread 'tests::clamps' (4821) panicked at src/lib.rs:12:9:\nassertion `left == right` failed\n  left: 5\n right: 0\n";
        assert_eq!(
            parse_failure_details(&rust.replace(" (4821)", "")),
            parse_failure_details(rust)
        );
        assert_eq!(
            parse_failure_details(rust),
            (
                Some("tests::clamps".into()),
                Some("assertion `left == right` failed".into())
            )
        );

        let unittest = "======\nFAIL: test_neg (tests.test_calc.T.test_neg)\n------\nTraceback (most recent call last):\nAssertionError: None != -1\n";
        let (test, line) = parse_failure_details(unittest);
        assert_eq!(test.as_deref(), Some("tests.test_calc.T.test_neg"));
        assert_eq!(line.as_deref(), Some("AssertionError: None != -1"));
        // Older Pythons print only the class in the parentheses.
        assert_eq!(
            parse_failure_details("ERROR: test_neg (tests.test_calc.T)\n")
                .0
                .as_deref(),
            Some("tests.test_calc.T.test_neg")
        );

        // Vitest colours its output under `CI=1`; the colour codes must not hide the test.
        let vitest = " \u{1b}[41m\u{1b}[1m FAIL \u{1b}[22m\u{1b}[49m src/calc.test.ts > clamps negative\n\u{1b}[31mAssertionError: expected 5 to be 0\u{1b}[39m\n";
        let (test, line) = parse_failure_details(vitest);
        assert_eq!(test.as_deref(), Some("src/calc.test.ts > clamps negative"));
        assert_eq!(line.as_deref(), Some("AssertionError: expected 5 to be 0"));

        let node = "\u{2716} clamps negative (1.2ms)\n  AssertionError [ERR_ASSERTION]: Expected values to be strictly equal:\n";
        assert_eq!(
            parse_failure_details(node).0.as_deref(),
            Some("clamps negative")
        );
        // Only a duration is dropped, not any trailing bracket.
        assert_eq!(without_duration("adds (int)"), "adds (int)");
        assert_eq!(without_duration("waits (2s)"), "waits");
        assert_eq!(without_duration("waits (s)"), "waits (s)");

        // Unknown output: no test name, and the last line stands in for the failure.
        assert_eq!(
            parse_failure_details("building\n\nexit status 3\n"),
            (None, Some("exit status 3".into()))
        );
        // Rules and separators are not a failure line, wherever they sit.
        for noise in ["=====", "-----", "_____"] {
            assert_eq!(
                parse_failure_details(&format!("it went wrong\n{noise}\n"))
                    .1
                    .as_deref(),
                Some("it went wrong"),
                "{noise}"
            );
        }
        // A panic line that ends the output stands for itself.
        assert_eq!(
            parse_failure_details("thread 'main' panicked at src/lib.rs:1:1:\n")
                .1
                .as_deref(),
            Some("thread 'main' panicked at src/lib.rs:1:1:")
        );
        assert_eq!(parse_failure_details(""), (None, None));
    }

    fn shell_plan(args: &[&str], custom: bool) -> ExecPlan {
        ExecPlan::Shell {
            label: "t".into(),
            program: "python3".into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            cwd: PathBuf::from("."),
            extra_env: Vec::new(),
            is_custom_cmd: custom,
            allow_zero_test_fast_path: false,
        }
    }

    fn prebuilt_plan(label: &str, args: &[&str]) -> ExecPlan {
        ExecPlan::PrebuiltBinaries {
            label: label.into(),
            binaries: vec![(
                PathBuf::from("bin"),
                args.iter().map(|a| a.to_string()).collect(),
                PathBuf::from("."),
                Vec::new(),
            )],
            _keepalive_dir: None,
        }
    }

    fn plan_args(plan: &ExecPlan) -> Vec<String> {
        match plan {
            ExecPlan::Shell { args, .. } => args.clone(),
            ExecPlan::PrebuiltBinaries { binaries, .. } => binaries[0].1.clone(),
            ExecPlan::ShellChain { .. } => Vec::new(),
        }
    }

    fn labelled_plan(label: &str, program: &str, args: &[&str], cwd: &Path) -> ExecPlan {
        ExecPlan::Shell {
            label: label.into(),
            program: program.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            cwd: cwd.to_path_buf(),
            extra_env: Vec::new(),
            is_custom_cmd: false,
            allow_zero_test_fast_path: true,
        }
    }

    fn killed_in(test: Option<&str>, output: &str) -> MutantOutcome {
        let mut o: MutantOutcome = serde_json::from_value(serde_json::json!({
            "id": 1, "file": "src/calc.js", "line": 1, "column": 1,
            "kind": "guard-delete", "impact": "critical",
            "original": "", "replacement": "", "hint": "",
            "status": "killed", "duration_ms": 1,
        }))
        .unwrap();
        record_failure(&mut o, output);
        if let Some(t) = test {
            o.failed_test = Some(t.into());
        }
        o
    }

    #[test]
    fn vitest_and_jest_failures_give_the_file_and_the_nested_names() {
        let vitest = " \u{1b}[41m\u{1b}[1m FAIL \u{1b}[22m\u{1b}[49m tests/calc.test.js\u{1b}[2m > \u{1b}[22mclamp (edges)\u{1b}[2m > \u{1b}[22mlow side\u{1b}[2m > \u{1b}[22mnegative goes to 0 [x]\nAssertionError: expected +0 to be 1\n";
        assert_eq!(
            parse_failed_test_location(vitest),
            Some((
                "tests/calc.test.js".into(),
                vec![
                    "clamp (edges)".into(),
                    "low side".into(),
                    "negative goes to 0 [x]".into()
                ]
            ))
        );
        // `failed_test` stays what 0.6.0 recorded.
        assert_eq!(
            parse_failure_details(vitest).0.as_deref(),
            Some("tests/calc.test.js > clamp (edges) > low side > negative goes to 0 [x]")
        );
        // A `×` line before the file is known does not stop the search.
        let vitest_default = "  × negative goes to 0 [x] 3ms\n FAIL  |unit| tests/calc.test.js > clamp > negative goes to 0 [x]\n";
        assert_eq!(
            parse_failed_test_location(vitest_default),
            Some((
                "tests/calc.test.js".into(),
                vec!["clamp".into(), "negative goes to 0 [x]".into()]
            ))
        );

        let jest = "FAIL tests/calc.test.js (5.123 s)\n  \u{25cf} clamp (edges) \u{203a} low side \u{203a} negative goes to 0 [x]\n\n    expect(received).toBe(expected)\n";
        assert_eq!(
            parse_failed_test_location(jest),
            Some((
                "tests/calc.test.js".into(),
                vec![
                    "clamp (edges)".into(),
                    "low side".into(),
                    "negative goes to 0 [x]".into()
                ]
            ))
        );
        // 0.6.0 recorded the file as the failing test for Jest; that stays.
        assert_eq!(
            parse_failure_details(jest).0.as_deref(),
            Some("tests/calc.test.js (5.123 s)")
        );
        // Nothing to select: a file that failed to load, or another runner's output.
        assert_eq!(
            parse_failed_test_location(
                "FAIL tests/calc.test.js\n  \u{25cf} Test suite failed to run\n"
            ),
            None
        );
        assert_eq!(
            parse_failed_test_location(" FAIL  tests/calc.test.js [ tests/calc.test.js ]\n"),
            None
        );
        assert_eq!(
            parse_failed_test_location("FAILED tests/test_x.py::test_a - boom\n"),
            None
        );
        assert_eq!(
            parse_failed_test_location("--- FAIL: TestA (0.00s)\n"),
            None
        );
    }

    #[test]
    fn vitest_and_jest_single_test_plans_select_one_test_by_file_and_full_name() {
        let cwd = Path::new(".");
        let vitest_out = " FAIL  tests/calc.test.js > clamp (edges) > neg.x+1 [a] > goes to 0\n";
        let o = killed_in(None, vitest_out);
        let name_re = r"^clamp \(edges\) (?:> )?neg\.x\+1 \[a\] (?:> )?goes to 0$";

        let related = labelled_plan(
            "vitest related (2 files)",
            "node_modules/.bin/vitest",
            &[
                "related",
                "src/a.js",
                "src/b.js",
                "--run",
                "--reporter=dot",
                "--bail=1",
                "--maxWorkers=2",
                "--passWithNoTests",
                "--config",
                ".brakecheck.vitest.config.mjs",
            ],
            cwd,
        );
        let one = related.single_test_plan_for(&o).unwrap();
        assert_eq!(
            plan_args(&one),
            [
                "run",
                "tests/calc.test.js",
                "--reporter=dot",
                "--bail=1",
                "--maxWorkers=2",
                "--config",
                ".brakecheck.vitest.config.mjs",
                "-t",
                name_re
            ]
        );
        let npx_run = labelled_plan(
            "vitest",
            "npx",
            &[
                "--no-install",
                "vitest",
                "run",
                "--reporter=dot",
                "--bail=1",
            ],
            cwd,
        );
        assert_eq!(
            plan_args(&npx_run.single_test_plan_for(&o).unwrap()),
            [
                "--no-install",
                "vitest",
                "run",
                "tests/calc.test.js",
                "--reporter=dot",
                "--bail=1",
                "-t",
                name_re
            ]
        );

        let jest_out = "FAIL tests/calc.test.js\n  \u{25cf} clamp \u{203a} goes to 0\n";
        let o = killed_in(None, jest_out);
        let jest = labelled_plan(
            "jest --findRelatedTests",
            "npx",
            &[
                "--no-install",
                "jest",
                "--bail",
                "--silent",
                "--maxWorkers=2",
                "--findRelatedTests",
                "--passWithNoTests",
                "src/calc.js",
            ],
            cwd,
        );
        assert_eq!(
            plan_args(&jest.single_test_plan_for(&o).unwrap()),
            [
                "--no-install",
                "jest",
                "--bail",
                "--silent",
                "--maxWorkers=2",
                r"tests/calc\.test\.js$",
                "-t",
                "^clamp (?:\u{203a} )?goes to 0$"
            ]
        );

        // No names, an `npx` prefix for another runner: no single test.
        let mut no_names = killed_in(None, vitest_out);
        no_names.failed_test_names.clear();
        assert!(related.single_test_plan_for(&no_names).is_none());
        let other_npx = labelled_plan("vitest", "npx", &["--no-install", "jest", "run"], cwd);
        assert!(
            other_npx
                .single_test_plan_for(&killed_in(None, vitest_out))
                .is_none()
        );
        // Without the file and names there is no single test, whatever `failed_test` says.
        let bare = killed_in(Some("clamps negative"), "\u{2716} clamps negative\n");
        assert!(related.single_test_plan_for(&bare).is_none());
        assert!(jest.single_test_plan_for(&bare).is_none());
        // Never for a custom command, nor for runners without a single-test form.
        let o = killed_in(None, vitest_out);
        let ExecPlan::Shell {
            program, args, cwd, ..
        } = related.clone()
        else {
            unreachable!()
        };
        let custom = ExecPlan::Shell {
            label: "vitest related (2 files)".into(),
            program,
            args,
            cwd,
            extra_env: Vec::new(),
            is_custom_cmd: true,
            allow_zero_test_fast_path: false,
        };
        assert!(custom.single_test_plan_for(&o).is_none());
        for label in ["vp test related (1 file)", "node --test", "bun test"] {
            let p = labelled_plan(label, "x", &["related", "--run"], Path::new("."));
            assert!(p.single_test_plan_for(&o).is_none(), "{label}");
        }
    }

    #[test]
    fn unittest_single_test_plan_runs_one_test_in_one_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("tests/sub")).unwrap();
        std::fs::write(root.join("tests/sub/test_calc.py"), "").unwrap();
        std::fs::write(root.join("test_top.py"), "").unwrap();
        let with_s = labelled_plan(
            "python3 -m unittest",
            "python3",
            &["-m", "unittest", "discover", "-f", "-s", "tests"],
            root,
        );
        let one = with_s.single_test_plan("sub.test_calc.T.test_neg").unwrap();
        assert_eq!(
            plan_args(&one),
            [
                "-m",
                "unittest",
                "discover",
                "-f",
                "-s",
                "tests/sub",
                "-t",
                "tests",
                "-p",
                "test_calc.py",
                "-k",
                "*sub.test_calc.T.test_neg"
            ]
        );
        let without_s = labelled_plan(
            "python3 -m unittest",
            "python3",
            &["-m", "unittest", "discover", "-f"],
            root,
        );
        assert_eq!(
            plan_args(&without_s.single_test_plan("test_top.T.test_a").unwrap()),
            [
                "-m",
                "unittest",
                "discover",
                "-f",
                "-s",
                ".",
                "-t",
                ".",
                "-p",
                "test_top.py",
                "-k",
                "*test_top.T.test_a"
            ]
        );
        // The module must be a file there; anything else goes to the whole command.
        assert!(
            with_s
                .single_test_plan("sub.test_gone.T.test_neg")
                .is_none()
        );
        assert!(
            with_s
                .single_test_plan("unittest.loader._FailedTest.test_calc")
                .is_none()
        );
        assert!(with_s.single_test_plan("T.test_neg").is_none());
        assert!(
            with_s
                .single_test_plan("sub.test_calc.T.test_neg (x=1)")
                .is_none()
        );
        let not_discover = labelled_plan(
            "python3 -m unittest",
            "python3",
            &["-m", "unittest", "tests.sub.test_calc"],
            root,
        );
        assert!(
            not_discover
                .single_test_plan("sub.test_calc.T.test_neg")
                .is_none()
        );
        let mut custom = with_s.clone();
        if let ExecPlan::Shell { is_custom_cmd, .. } = &mut custom {
            *is_custom_cmd = true;
        }
        assert!(
            custom
                .single_test_plan("sub.test_calc.T.test_neg")
                .is_none()
        );
    }

    #[test]
    fn single_test_plans_exist_only_where_one_test_can_be_selected() {
        // pytest: the matched test files are replaced by the one node id.
        let pytest = shell_plan(&["-m", "pytest", "-q", "-x", "tests/test_a.py"], false);
        let one = pytest
            .single_test_plan("tests/test_b.py::test_neg")
            .unwrap();
        assert_eq!(
            plan_args(&one),
            ["-m", "pytest", "-q", "-x", "tests/test_b.py::test_neg"]
        );
        // Not a node id, a custom command, or unittest: nothing to select.
        assert!(pytest.single_test_plan("tests.test_b.T.test_neg").is_none());
        assert!(pytest.single_test_plan("  ").is_none());
        let custom = shell_plan(&["-m", "pytest", "-q", "-x"], true);
        assert!(
            custom
                .single_test_plan("tests/test_b.py::test_neg")
                .is_none()
        );
        let not_pytest = shell_plan(&["-m", "nose2", "-x"], false);
        assert!(
            not_pytest
                .single_test_plan("tests/test_b.py::test_neg")
                .is_none()
        );
        let unittest = shell_plan(&["-m", "unittest", "discover", "-f"], false);
        assert!(
            unittest
                .single_test_plan("tests/test_b.py::test_neg")
                .is_none()
        );

        // Go: a subtest is selected through its top-level test, anchored.
        let go = prebuilt_plan("go test (compiled once: 1 pkg)", &["-test.failfast"]);
        let one = go.single_test_plan("TestClamp/negative").unwrap();
        assert_eq!(
            plan_args(&one),
            ["-test.failfast", "-test.run", "^TestClamp$"]
        );
        assert!(go.single_test_plan("Test.*").is_none());

        // Rust: only when every binary is a libtest harness.
        let rust = prebuilt_plan("cargo test (compiled once: 1 bin)", &["--quiet"]);
        let one = rust.single_test_plan("tests::clamps").unwrap();
        assert_eq!(plan_args(&one), ["--quiet", "--exact", "tests::clamps"]);
        assert!(rust.single_test_plan("two words").is_none());
        assert!(rust.single_test_plan("").is_none());
        let custom_harness = prebuilt_plan("cargo test (compiled once: 1 bin)", &[]);
        assert!(custom_harness.single_test_plan("tests::clamps").is_none());
        assert!(
            prebuilt_plan("other", &["--quiet"])
                .single_test_plan("x")
                .is_none()
        );
    }

    #[cfg(unix)]
    mod confirm {
        use super::*;

        /// A command that fails exactly for the mutant ids in `real`.
        fn plan_failing_for(real: &[usize]) -> ExecPlan {
            let mut cases = real
                .iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join("|");
            if cases.is_empty() {
                cases = "none".into();
            }
            ExecPlan::Shell {
                label: "sh".into(),
                program: "sh".into(),
                args: vec![
                    "-c".into(),
                    format!("case \"$__BC_M\" in {cases}) echo 'FAIL: real'; exit 1;; esac"),
                ],
                cwd: std::env::temp_dir(),
                extra_env: Vec::new(),
                is_custom_cmd: true,
                allow_zero_test_fast_path: false,
            }
        }

        fn parallel_kill(id: usize, failure: &str) -> MutantOutcome {
            serde_json::from_value(serde_json::json!({
                "id": id, "file": "calc.py", "line": id, "column": 1,
                "kind": "guard-delete", "impact": "critical",
                "original": "", "replacement": "", "hint": "",
                "status": "killed", "duration_ms": 1,
                "failure_line": failure,
            }))
            .unwrap()
        }

        fn confirm(plan: &ExecPlan, outcomes: &mut [MutantOutcome]) -> Vec<usize> {
            let t = Duration::from_secs(20);
            let mut warnings = Vec::new();
            let (retracted, unchecked) =
                confirm_parallel_kills(plan, outcomes, t, t, &mut warnings).unwrap();
            assert_eq!(unchecked, 0);
            assert!(warnings.is_empty(), "{warnings:?}");
            retracted
        }

        #[test]
        fn a_kill_that_passes_alone_becomes_a_survivor_and_remembers_why() {
            let plan = plan_failing_for(&[2]);
            let mut outcomes = vec![
                parallel_kill(1, "address already in use"),
                parallel_kill(2, "assert f(-5) == -1"),
            ];
            let retracted = confirm(&plan, &mut outcomes);
            assert_eq!(retracted, [0]);
            assert_eq!(outcomes[0].status, MutantStatus::Survived);
            assert_eq!(
                outcomes[0].unreproduced_failure.as_deref(),
                Some("address already in use")
            );
            assert_eq!(outcomes[0].failure_line, None);
            assert_eq!(outcomes[0].confirmed, None);
            // The real kill failed again alone and now carries the rerun's own failure line.
            assert_eq!(outcomes[1].status, MutantStatus::Killed);
            assert_eq!(outcomes[1].confirmed, Some(true));
            assert_eq!(outcomes[1].failure_line.as_deref(), Some("FAIL: real"));
            assert_eq!(outcomes[1].unreproduced_failure, None);
        }

        #[test]
        fn a_kill_is_never_accepted_because_another_one_failed_the_same_way() {
            // Three parallel kills report the very same failure. Two are real; mutant 2 only
            // collided with them. Each gets its own rerun, so mutant 2 is found out.
            let plan = plan_failing_for(&[1, 3]);
            let mut outcomes = vec![
                parallel_kill(1, "FAIL: real"),
                parallel_kill(2, "FAIL: real"),
                parallel_kill(3, "FAIL: real"),
            ];
            assert_eq!(confirm(&plan, &mut outcomes), [1]);
            assert_eq!(
                outcomes.iter().map(|o| o.confirmed).collect::<Vec<_>>(),
                [Some(true), None, Some(true)]
            );
            assert_eq!(
                outcomes.iter().map(|o| o.status).collect::<Vec<_>>(),
                [
                    MutantStatus::Killed,
                    MutantStatus::Survived,
                    MutantStatus::Killed
                ]
            );
        }

        #[test]
        fn survivors_and_unviable_mutants_are_left_alone() {
            let plan = plan_failing_for(&[1, 2]);
            let mut survivor = parallel_kill(1, "x");
            survivor.status = MutantStatus::Survived;
            survivor.failure_line = None;
            let mut unviable = parallel_kill(2, "x");
            unviable.status = MutantStatus::CompileError;
            let mut outcomes = vec![survivor, unviable];
            assert!(confirm(&plan, &mut outcomes).is_empty());
            assert_eq!(outcomes[0].status, MutantStatus::Survived);
            assert_eq!(outcomes[1].status, MutantStatus::CompileError);
            assert!(outcomes.iter().all(|o| o.confirmed.is_none()));
        }

        #[test]
        fn every_timeout_gets_its_own_rerun() {
            // Mutant 1 really hangs. Mutant 2 only ran out of time in company.
            let plan = ExecPlan::Shell {
                label: "sh".into(),
                program: "sh".into(),
                args: vec!["-c".into(), "case \"$__BC_M\" in 1) sleep 30;; esac".into()],
                cwd: std::env::temp_dir(),
                extra_env: Vec::new(),
                is_custom_cmd: true,
                allow_zero_test_fast_path: false,
            };
            let timed_out = |id| {
                let mut o = parallel_kill(id, "timed out after 9 ms");
                o.status = MutantStatus::Timeout;
                o
            };
            let mut outcomes = vec![timed_out(1), timed_out(2)];
            let (retracted, _) = confirm_parallel_kills(
                &plan,
                &mut outcomes,
                Duration::from_millis(500),
                Duration::from_secs(20),
                &mut Vec::new(),
            )
            .unwrap();
            assert_eq!(retracted, [1]);
            assert_eq!(outcomes[0].status, MutantStatus::Timeout);
            assert_eq!(outcomes[0].confirmed, Some(true));
            assert_eq!(outcomes[1].status, MutantStatus::Survived);
            assert_eq!(
                outcomes[1].unreproduced_failure.as_deref(),
                Some("timed out after 9 ms")
            );
        }

        /// A plan shaped like the built-in pytest one (`... pytest -x [test]`), so it has a
        /// single-test form. `$2` is the selected test, empty for the whole suite. Every run is
        /// logged as `mutant|test`, and fails when that pair is listed in `failing`.
        fn pytest_like_plan(log: &Path, failing: &[&str]) -> ExecPlan {
            let script = format!(
                "echo \"$__BC_M|$2\" >> '{}'; case \"$__BC_M|$2\" in {}) echo 'FAILED t.py::test_x - boom'; exit 1;; esac",
                log.display(),
                if failing.is_empty() {
                    "none".to_string()
                } else {
                    failing
                        .iter()
                        .map(|f| format!("'{f}'"))
                        .collect::<Vec<_>>()
                        .join("|")
                }
            );
            ExecPlan::Shell {
                label: "sh".into(),
                program: "sh".into(),
                args: vec!["-c".into(), script, "pytest".into(), "-x".into()],
                cwd: std::env::temp_dir(),
                extra_env: Vec::new(),
                is_custom_cmd: false,
                allow_zero_test_fast_path: false,
            }
        }

        #[test]
        fn a_single_test_recheck_timeout_cannot_confirm_a_kill() {
            let tmp = tempfile::tempdir().unwrap();
            let log = tmp.path().join("runs");
            let mut plan = pytest_like_plan(&log, &[]);
            let ExecPlan::Shell { args, .. } = &mut plan else {
                panic!("expected a shell plan");
            };
            args[1] = format!(
                "echo \"$__BC_M|$2\" >> '{}'; if [ \"$__BC_M|$2\" = '1|t.py::test_x' ]; then sleep 30; fi",
                log.display()
            );
            let mut outcome = parallel_kill(1, "boom");
            outcome.failed_test = Some("t.py::test_x".into());
            let mut outcomes = [outcome];
            confirm_parallel_kills(
                &plan,
                &mut outcomes,
                Duration::from_millis(500),
                Duration::from_secs(20),
                &mut Vec::new(),
            )
            .unwrap();
            assert_eq!(outcomes[0].status, MutantStatus::Timeout);
            assert_eq!(outcomes[0].confirmed, None);
            assert_eq!(outcomes[0].failed_test, None);
            assert!(outcomes[0].duration_ms >= 500, "{outcomes:?}");
            assert_eq!(
                outcomes[0].failure_line,
                Some(format!("timed out after {} ms", outcomes[0].duration_ms))
            );
            assert_eq!(runs(&log), ["|t.py::test_x", "1|t.py::test_x"]);
        }

        fn mutant(id: usize) -> Mutant {
            serde_json::from_value(serde_json::json!({
                "id": id, "file": "calc.py", "language": "python", "line": id, "column": 1,
                "start_byte": 0, "end_byte": 0, "kind": "guard-delete", "impact": "critical",
                "wrap_mode": "StmtSkip", "original": "", "replacement": "",
                "display_replacement": "", "hint": "",
            }))
            .unwrap()
        }

        /// A suite whose failed run leaves a file behind that fails exactly the next run (as
        /// `t.py::test_leftover`) and is removed by it. Mutant 1 is really caught by
        /// `t.py::test_x`. With `single` the plan has a single-test form, like built-in pytest.
        fn leftover_plan(dir: &Path, single: bool) -> ExecPlan {
            let script = format!(
                "cd '{}'; echo \"$__BC_M|$2\" >> runs; \
                 if [ -e leftover ]; then rm leftover; echo 'FAILED t.py::test_leftover - stale leftover'; exit 1; fi; \
                 if [ \"$__BC_M\" = 1 ] && [ -z \"$2\" -o \"$2\" = t.py::test_x ]; then touch leftover; echo 'FAILED t.py::test_x - boom'; exit 1; fi",
                dir.display()
            );
            let mut args = vec!["-c".to_string(), script];
            if single {
                args.extend(["pytest".to_string(), "-x".to_string()]);
            }
            ExecPlan::Shell {
                label: "sh".into(),
                program: "sh".into(),
                args,
                cwd: dir.to_path_buf(),
                extra_env: Vec::new(),
                is_custom_cmd: !single,
                allow_zero_test_fast_path: false,
            }
        }

        fn run_one_worker(plan: &ExecPlan) -> (Vec<MutantOutcome>, Vec<String>) {
            let mutants: Vec<Mutant> = (1..=3).map(mutant).collect();
            let (_, mut outcomes, warnings) =
                run_mutants(plan, None, &mutants, 1, 5.0, 4000, 20, None).unwrap();
            outcomes.sort_by_key(|o| o.id);
            (outcomes, warnings)
        }

        #[test]
        fn one_worker_rechecks_a_kill_that_followed_a_failed_run() {
            let tmp = tempfile::tempdir().unwrap();
            let (outcomes, warnings) = run_one_worker(&leftover_plan(tmp.path(), true));
            let status: Vec<MutantStatus> = outcomes.iter().map(|o| o.status).collect();
            assert_eq!(
                status,
                [
                    MutantStatus::Killed,
                    MutantStatus::Survived,
                    MutantStatus::Survived
                ]
            );
            // Mutant 1 followed the passing baseline: not rechecked.
            assert_eq!(outcomes[0].confirmed, None);
            assert_eq!(
                outcomes[1].unreproduced_failure.as_deref(),
                Some("t.py::test_leftover: stale leftover")
            );
            // In order, one at a time; then mutant 2's test alone without and with it, then the
            // whole command (after it was seen to pass clean) decides; then the control.
            assert_eq!(
                runs(&tmp.path().join("runs")),
                [
                    "|",
                    "1|",
                    "2|",
                    "3|",
                    "|t.py::test_leftover",
                    "2|t.py::test_leftover",
                    "|",
                    "2|",
                    "|"
                ]
            );
            assert!(
                warnings
                    .iter()
                    .any(|w| w.contains("1 mutant(s) failed right after a run that failed")),
                "{warnings:?}"
            );
        }

        #[test]
        fn one_worker_confirms_a_real_kill_that_followed_a_failed_run() {
            let tmp = tempfile::tempdir().unwrap();
            // Mutants 1 and 2 are both caught by `t.py::test_x`; no leftover this time.
            let script = format!(
                "cd '{}'; echo \"$__BC_M|$2\" >> runs; \
                 case \"$__BC_M\" in 1|2) echo 'FAILED t.py::test_x - boom'; exit 1;; esac",
                tmp.path().display()
            );
            let plan = ExecPlan::Shell {
                label: "sh".into(),
                program: "sh".into(),
                args: vec!["-c".into(), script, "pytest".into(), "-x".into()],
                cwd: tmp.path().to_path_buf(),
                extra_env: Vec::new(),
                is_custom_cmd: false,
                allow_zero_test_fast_path: false,
            };
            let (outcomes, warnings) = run_one_worker(&plan);
            assert_eq!(outcomes[0].status, MutantStatus::Killed);
            assert_eq!(outcomes[0].confirmed, None);
            assert_eq!(outcomes[1].status, MutantStatus::Killed);
            assert_eq!(outcomes[1].confirmed, Some(true));
            assert_eq!(outcomes[2].status, MutantStatus::Survived);
            assert!(warnings.is_empty(), "{warnings:?}");
            assert_eq!(
                runs(&tmp.path().join("runs")),
                [
                    "|",
                    "1|",
                    "2|",
                    "3|",
                    "|t.py::test_x",
                    "2|t.py::test_x",
                    "|"
                ]
            );
        }

        /// `t.py::test_x` finds a lock left by the run before it, removes it and fails with
        /// "stale lock" once its checks are done. Mutants 1 and 2 are really caught by it and
        /// always leave the lock (they fail before the test removes it); mutant 3 is not caught.
        fn stale_lock_plan(dir: &Path) -> ExecPlan {
            let script = format!(
                "cd '{}'; echo \"$__BC_M|$2\" >> runs; stale=; \
                 if [ -e lock ]; then rm lock; stale=1; fi; \
                 case \"$__BC_M\" in 1|2) touch lock; echo 'FAILED t.py::test_x - boom'; exit 1;; esac; \
                 if [ -n \"$stale\" ]; then echo 'FAILED t.py::test_x - stale lock'; exit 1; fi",
                dir.display()
            );
            ExecPlan::Shell {
                label: "sh".into(),
                program: "sh".into(),
                args: vec!["-c".into(), script, "pytest".into(), "-x".into()],
                cwd: dir.to_path_buf(),
                extra_env: Vec::new(),
                is_custom_cmd: false,
                allow_zero_test_fast_path: false,
            }
        }

        /// A confirmed kill's own rerun fails on purpose and leaves the lock. The next recheck
        /// that names the same test must not reuse the earlier clean pass of that test: it runs
        /// the test clean again, which finds the lock, so only the whole command can decide.
        #[test]
        fn one_worker_recheck_does_not_trust_a_clean_pass_from_before_a_failed_rerun() {
            let tmp = tempfile::tempdir().unwrap();
            let (outcomes, _) = run_one_worker(&stale_lock_plan(tmp.path()));
            let status: Vec<MutantStatus> = outcomes.iter().map(|o| o.status).collect();
            assert_eq!(
                status,
                [
                    MutantStatus::Killed,
                    MutantStatus::Killed,
                    MutantStatus::Survived
                ]
            );
            assert_eq!(outcomes[1].confirmed, Some(true));
            assert_eq!(outcomes[1].failure_line.as_deref(), Some("boom"));
            assert_eq!(outcomes[2].confirmed, None);
            assert_eq!(
                outcomes[2].unreproduced_failure.as_deref(),
                Some("t.py::test_x: stale lock")
            );
            assert_eq!(
                runs(&tmp.path().join("runs")),
                [
                    "|",
                    "1|",
                    "2|",
                    "3|",
                    "|t.py::test_x",
                    "2|t.py::test_x",
                    "|t.py::test_x",
                    "|",
                    "3|",
                    "|"
                ]
            );
        }

        #[test]
        fn parallel_recheck_does_not_trust_a_clean_pass_from_before_a_failed_rerun() {
            let tmp = tempfile::tempdir().unwrap();
            let plan = stale_lock_plan(tmp.path());
            let mut outcomes = vec![
                killed_by_test_x(1),
                killed_by_test_x(2),
                killed_by_test_x(3),
            ];
            assert_eq!(confirm(&plan, &mut outcomes), [2]);
            assert_eq!(
                outcomes.iter().map(|o| o.confirmed).collect::<Vec<_>>(),
                [Some(true), Some(true), None]
            );
            assert_eq!(outcomes[1].failure_line.as_deref(), Some("boom"));
            assert_eq!(outcomes[2].status, MutantStatus::Survived);
            assert_eq!(
                outcomes[2].unreproduced_failure.as_deref(),
                Some("t.py::test_x: boom")
            );
            // Mutant 1 leaves the lock, so the clean run before mutant 2 fails on it; the whole
            // command decides mutant 2 after a clean pass. The same again for mutant 3.
            assert_eq!(
                runs(&tmp.path().join("runs")),
                [
                    "|t.py::test_x",
                    "1|t.py::test_x",
                    "|t.py::test_x",
                    "|",
                    "2|",
                    "|t.py::test_x",
                    "|",
                    "3|"
                ]
            );
        }

        #[test]
        fn one_worker_rechecks_a_leftover_with_the_whole_custom_command() {
            let tmp = tempfile::tempdir().unwrap();
            let (outcomes, warnings) = run_one_worker(&leftover_plan(tmp.path(), false));
            assert_eq!(outcomes[0].status, MutantStatus::Killed);
            assert_eq!(outcomes[1].status, MutantStatus::Survived);
            assert_eq!(outcomes[1].confirmed, None);
            assert_eq!(
                outcomes[1].unreproduced_failure.as_deref(),
                Some("t.py::test_leftover: stale leftover")
            );
            assert!(warnings.iter().any(|w| w.contains("passed when rechecked")));
            assert_eq!(
                runs(&tmp.path().join("runs")),
                ["|", "1|", "2|", "3|", "|", "2|", "|"]
            );
        }

        #[test]
        fn one_worker_confirms_a_second_real_kill_with_a_custom_command() {
            let plan = plan_failing_for(&[1, 2]);
            let (outcomes, warnings) = run_one_worker(&plan);
            assert!(warnings.is_empty(), "{warnings:?}");
            assert_eq!(outcomes[0].status, MutantStatus::Killed);
            assert_eq!(outcomes[0].confirmed, None);
            assert_eq!(outcomes[1].status, MutantStatus::Killed);
            assert_eq!(outcomes[1].confirmed, Some(true));
            assert_eq!(outcomes[2].status, MutantStatus::Survived);
        }

        /// A stand-in for a local `vitest` binary: logs `mutant|args` and fails `negative`
        /// for mutant 1 only. Mutant 2's kill came from a collision in the parallel run.
        fn fake_vitest(dir: &Path) -> ExecPlan {
            use std::os::unix::fs::PermissionsExt;
            let bin = dir.join("vitest");
            std::fs::write(
                &bin,
                format!(
                    "#!/bin/sh\necho \"$__BC_M|$*\" >> '{}'\nif [ \"$__BC_M\" = 1 ]; then echo ' FAIL  tests/calc.test.js > clamp > negative'; echo 'AssertionError: expected 5 to be 0'; exit 1; fi\n",
                    dir.join("runs").display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            ExecPlan::Shell {
                label: "vitest related (1 file)".into(),
                program: bin.to_string_lossy().into(),
                args: ["related", "src/calc.js", "--run", "--passWithNoTests"]
                    .map(String::from)
                    .to_vec(),
                cwd: dir.to_path_buf(),
                extra_env: Vec::new(),
                is_custom_cmd: false,
                allow_zero_test_fast_path: false,
            }
        }

        #[test]
        fn vitest_kills_are_rechecked_by_running_the_failing_test_alone() {
            let tmp = tempfile::tempdir().unwrap();
            let plan = fake_vitest(tmp.path());
            let out = " FAIL  tests/calc.test.js > clamp > negative\n";
            let mut outcomes = vec![parallel_kill(1, "boom"), parallel_kill(2, "boom")];
            for o in &mut outcomes {
                record_failure(o, out);
            }
            assert_eq!(confirm(&plan, &mut outcomes), [1]);
            assert_eq!(outcomes[0].confirmed, Some(true));
            assert_eq!(
                outcomes[0].failed_test_file.as_deref(),
                Some("tests/calc.test.js")
            );
            assert_eq!(outcomes[1].status, MutantStatus::Survived);
            assert_eq!(outcomes[1].failed_test_file, None);
            let one = "run tests/calc.test.js -t ^clamp (?:> )?negative$";
            // Mutant 2 passed alone, so the whole command decided it.
            assert_eq!(
                runs(&tmp.path().join("runs")),
                [
                    format!("|{one}"),
                    format!("1|{one}"),
                    format!("|{one}"),
                    format!("2|{one}"),
                    "|related src/calc.js --run --passWithNoTests".to_string(),
                    "2|related src/calc.js --run --passWithNoTests".to_string(),
                ]
            );
        }

        fn killed_by_test_x(id: usize) -> MutantOutcome {
            let mut o = parallel_kill(id, "boom");
            o.failed_test = Some("t.py::test_x".into());
            o
        }

        fn runs(log: &Path) -> Vec<String> {
            std::fs::read_to_string(log)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        #[test]
        fn the_failing_test_is_rerun_alone_for_every_kill() {
            let tmp = tempfile::tempdir().unwrap();
            let log = tmp.path().join("runs");
            // Mutant 1 makes `test_x` fail; mutant 2 does not.
            let plan = pytest_like_plan(&log, &["1|t.py::test_x", "1|"]);
            let mut outcomes = vec![killed_by_test_x(1), killed_by_test_x(2)];
            outcomes[0].failure_line = Some("lock is held".into());
            assert_eq!(confirm(&plan, &mut outcomes), [1]);
            // What the test said when it failed alone replaces what it said in company.
            assert_eq!(outcomes[0].failure_line.as_deref(), Some("boom"));
            // The test passes alone without a mutant, fails alone with mutant 1, passes alone
            // without a mutant again (mutant 1's failed run may have left something behind) and
            // passes alone with mutant 2. Then the whole command decides for mutant 2, after it
            // has been seen to pass without a mutant.
            assert_eq!(
                runs(&log),
                [
                    "|t.py::test_x",
                    "1|t.py::test_x",
                    "|t.py::test_x",
                    "2|t.py::test_x",
                    "|",
                    "2|"
                ]
            );
            assert_eq!(outcomes[0].status, MutantStatus::Killed);
            assert_eq!(outcomes[0].confirmed, Some(true));
            assert_eq!(outcomes[1].status, MutantStatus::Survived);
            assert_eq!(
                outcomes[1].unreproduced_failure.as_deref(),
                Some("t.py::test_x: boom")
            );
        }

        #[test]
        fn a_test_that_fails_alone_without_the_mutant_is_not_evidence() {
            // `test_x` needs something the rest of the suite sets up: alone it fails with or
            // without a mutant. Only the whole command can speak for these kills, and it fails
            // for mutant 1 only.
            let tmp = tempfile::tempdir().unwrap();
            let log = tmp.path().join("runs");
            let plan = pytest_like_plan(
                &log,
                &["|t.py::test_x", "1|t.py::test_x", "2|t.py::test_x", "1|"],
            );
            let mut outcomes = vec![killed_by_test_x(1), killed_by_test_x(2)];
            assert_eq!(confirm(&plan, &mut outcomes), [1]);
            // Every failed run is followed by a clean run before the next mutant run.
            assert_eq!(
                runs(&log),
                ["|t.py::test_x", "|", "1|", "|t.py::test_x", "|", "2|"]
            );
            assert_eq!(outcomes[0].confirmed, Some(true));
            assert_eq!(outcomes[1].status, MutantStatus::Survived);
        }

        #[test]
        fn a_test_that_fails_alone_makes_the_suite_prove_itself_clean_again() {
            // The whole command was already seen to pass clean for mutant 1. Then `test_y`
            // fails alone without a mutant: that failed run may have left something behind, so
            // the command has to pass clean once more before it decides for mutant 2. Mutant 3
            // names the same test: it is known to fail alone and nothing failed since, so it
            // goes straight to the whole command.
            let tmp = tempfile::tempdir().unwrap();
            let log = tmp.path().join("runs");
            let plan = pytest_like_plan(&log, &["|t.py::test_y"]);
            let mut outcomes = vec![
                killed_by_test_x(1),
                killed_by_test_x(2),
                killed_by_test_x(3),
            ];
            outcomes[1].failed_test = Some("t.py::test_y".into());
            outcomes[2].failed_test = Some("t.py::test_y".into());
            assert_eq!(confirm(&plan, &mut outcomes), [0, 1, 2]);
            assert_eq!(
                runs(&log),
                [
                    "|t.py::test_x",
                    "1|t.py::test_x",
                    "|",
                    "1|",
                    "|t.py::test_y",
                    "|",
                    "2|",
                    "3|"
                ]
            );
        }

        #[test]
        fn a_kill_that_only_shows_in_the_whole_suite_is_still_a_kill() {
            let tmp = tempfile::tempdir().unwrap();
            let log = tmp.path().join("runs");
            // Order-dependent: `test_x` passes alone with the mutant, the suite does not.
            let plan = pytest_like_plan(&log, &["1|"]);
            let mut outcomes = vec![killed_by_test_x(1)];
            assert!(confirm(&plan, &mut outcomes).is_empty());
            assert_eq!(runs(&log), ["|t.py::test_x", "1|t.py::test_x", "|", "1|"]);
            assert_eq!(outcomes[0].status, MutantStatus::Killed);
            assert_eq!(outcomes[0].confirmed, Some(true));
        }

        #[test]
        fn a_rerun_that_cannot_start_leaves_the_kill_marked_unchecked() {
            let tmp = tempfile::tempdir().unwrap();
            let plan = ExecPlan::Shell {
                label: "run-tests".into(),
                program: tmp.path().join("gone").to_string_lossy().into_owned(),
                args: Vec::new(),
                cwd: tmp.path().to_path_buf(),
                extra_env: Vec::new(),
                is_custom_cmd: true,
                allow_zero_test_fast_path: false,
            };
            let mut outcomes = vec![parallel_kill(1, "assert f(-5) == -1")];
            let t = Duration::from_secs(20);
            // A command that cannot start cannot pass clean either: the recheck stops there.
            let err =
                confirm_parallel_kills(&plan, &mut outcomes, t, t, &mut Vec::new()).unwrap_err();
            assert!(err.is::<SuiteBrokenError>(), "{err:#}");
            assert_eq!(outcomes[0].confirmed, None);

            // Without the control in the way: the kill stands, marked as not rechecked.
            let mut recheck = KillRecheck {
                plan: &plan,
                timeout: t,
                clean_timeout: t,
                passes_alone: BTreeMap::new(),
                silent_alone: BTreeSet::new(),
                suite_checked: true,
                after_timeout: false,
                unchecked: 0,
                warnings: Vec::new(),
            };
            assert!(recheck.recheck(&mut outcomes[0]).unwrap());
            let (retracted, unchecked) = (Vec::new(), recheck.unchecked);
            assert_eq!(unchecked, 1);
            assert_eq!(outcomes[0].status, MutantStatus::Killed);
            assert_eq!(outcomes[0].confirmed, Some(false));
            assert_eq!(
                outcomes[0].failure_line.as_deref(),
                Some("assert f(-5) == -1")
            );

            let warnings = recheck_warnings(&outcomes, &retracted, unchecked, 4);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].starts_with("1 kill(s) from the parallel run could not be rechecked")
            );
        }

        #[test]
        fn a_recheck_that_changes_nothing_warns_about_nothing() {
            let plan = plan_failing_for(&[1]);
            let mut outcomes = vec![parallel_kill(1, "FAIL: real")];
            let retracted = confirm(&plan, &mut outcomes);
            assert!(recheck_warnings(&outcomes, &retracted, 0, 4).is_empty());

            let plan = plan_failing_for(&[]);
            let mut outcomes = vec![parallel_kill(1, "address already in use")];
            let retracted = confirm(&plan, &mut outcomes);
            let warnings = recheck_warnings(&outcomes, &retracted, 0, 4);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(
                warnings[0].starts_with("1 mutant(s) failed while 4 mutants were running at once")
                    && warnings[0].ends_with("did not repeat: address already in use"),
                "{warnings:?}"
            );
        }

        #[test]
        fn a_test_that_said_nothing_alone_is_not_asked_again() {
            // `test_x` is where the collisions show. It passes alone with mutant 1, so for the
            // later kills that name it only the whole command is run: once each, not twice.
            let tmp = tempfile::tempdir().unwrap();
            let log = tmp.path().join("runs");
            let plan = pytest_like_plan(&log, &["3|"]);
            let mut outcomes = vec![
                killed_by_test_x(1),
                killed_by_test_x(2),
                killed_by_test_x(3),
            ];
            assert_eq!(confirm(&plan, &mut outcomes), [0, 1]);
            assert_eq!(
                runs(&log),
                ["|t.py::test_x", "1|t.py::test_x", "|", "1|", "2|", "3|"]
            );
            assert_eq!(outcomes[2].status, MutantStatus::Killed);
            assert_eq!(outcomes[2].confirmed, Some(true));
        }

        /// Fails the first `failures` times it runs, then passes.
        fn plan_failing_at_first(dir: &Path, failures: usize) -> ExecPlan {
            let script = format!(
                "n=$(cat count 2>/dev/null || echo 0); echo $((n + 1)) > count; if [ \"$n\" -lt {failures} ]; then echo 'FAILED t.py::test_x - lock is held'; exit 1; fi"
            );
            ExecPlan::Shell {
                label: "sh".into(),
                program: "sh".into(),
                args: vec!["-c".into(), script],
                cwd: dir.to_path_buf(),
                extra_env: Vec::new(),
                is_custom_cmd: true,
                allow_zero_test_fast_path: false,
            }
        }

        fn times_run(dir: &Path) -> String {
            std::fs::read_to_string(dir.join("count"))
                .unwrap_or_default()
                .trim()
                .to_string()
        }

        #[test]
        fn a_suite_that_fails_clean_after_the_run_stops_it() {
            // A killed mutant's test left a lock behind: the tests now fail with no mutant at
            // all, so the kills after it prove nothing.
            let tmp = tempfile::tempdir().unwrap();
            let plan = plan_failing_at_first(tmp.path(), 2);
            let err = suite_still_passes_clean(&plan, Duration::from_secs(20), false).unwrap_err();
            assert!(err.is::<SuiteBrokenError>(), "{err:#}");
            let msg = format!("{err:#}");
            assert!(
                msg.starts_with(
                    "baseline tests failed after the mutants ran (sh): t.py::test_x: lock is held\n"
                ),
                "{msg}"
            );
            assert!(msg.contains("clean up when they fail"), "{msg}");
            assert!(!msg.contains("timed out"), "{msg}");
            assert_eq!(times_run(tmp.path()), "2");

            // After a timeout the cause may be the run that was stopped, not a careless test.
            std::fs::remove_file(tmp.path().join("count")).unwrap();
            let err = suite_still_passes_clean(&plan, Duration::from_secs(20), true).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("A run that timed out was stopped before it could clean up"),
                "{msg}"
            );
        }

        #[test]
        fn the_whole_command_is_not_rerun_against_a_suite_that_fails_clean() {
            // The parallel phase left the suite broken. Rerunning a kill now would "confirm"
            // it for the wrong reason, also if the breakage is gone by the end of the run.
            let tmp = tempfile::tempdir().unwrap();
            let log = tmp.path().join("runs");
            let plan = pytest_like_plan(&log, &["|", "1|"]);
            let mut outcomes = vec![parallel_kill(1, "lock is held")];
            let t = Duration::from_secs(20);
            let err =
                confirm_parallel_kills(&plan, &mut outcomes, t, t, &mut Vec::new()).unwrap_err();
            assert!(err.is::<SuiteBrokenError>(), "{err:#}");
            // Two tries without a mutant; the mutant was never rerun and its verdict not touched.
            assert_eq!(runs(&log), ["|", "|"]);
            assert_eq!(outcomes[0].confirmed, None);
        }

        #[test]
        fn the_control_at_the_end_runs_after_kills_and_timeouts_only() {
            let with = |status| {
                let mut o = parallel_kill(1, "x");
                o.status = status;
                vec![o]
            };
            assert!(any_failed_attempt(&with(MutantStatus::Killed)));
            assert!(any_failed_attempt(&with(MutantStatus::Timeout)));
            assert!(!any_failed_attempt(&with(MutantStatus::Survived)));
            assert!(!any_failed_attempt(&with(MutantStatus::CompileError)));
            assert!(!any_failed_attempt(&[]));
            assert!(any_timed_out(&with(MutantStatus::Timeout)));
            assert!(!any_timed_out(&with(MutantStatus::Killed)));
        }

        #[test]
        fn a_suite_that_fails_clean_once_is_called_flaky() {
            let tmp = tempfile::tempdir().unwrap();
            let plan = plan_failing_at_first(tmp.path(), 1);
            let warning = suite_still_passes_clean(&plan, Duration::from_secs(20), false)
                .unwrap()
                .expect("a warning");
            assert!(
                warning.starts_with(
                    "the tests failed once without any mutant after the mutants ran (t.py::test_x: lock is held) and passed when run again"
                ),
                "{warning}"
            );
            assert_eq!(times_run(tmp.path()), "2");
        }

        #[test]
        fn a_suite_that_still_passes_clean_is_run_once_and_says_nothing() {
            let tmp = tempfile::tempdir().unwrap();
            let plan = plan_failing_at_first(tmp.path(), 0);
            assert_eq!(
                suite_still_passes_clean(&plan, Duration::from_secs(20), false).unwrap(),
                None
            );
            assert_eq!(times_run(tmp.path()), "1");
        }

        #[test]
        fn noisy_output_keeps_its_end() {
            // 400 KB of noise, then the line that matters.
            let plan = ExecPlan::Shell {
                label: "sh".into(),
                program: "sh".into(),
                args: vec![
                    "-c".into(),
                    "head -c 400000 /dev/zero | tr '\\0' 'x'; echo; echo 'FAILED t.py::test_end - boom'; exit 1".into(),
                ],
                cwd: std::env::temp_dir(),
                extra_env: Vec::new(),
                is_custom_cmd: true,
                allow_zero_test_fast_path: false,
            };
            let (status, _, _, out) =
                execute_plan_with_probe(&plan, None, None, Duration::from_secs(20));
            assert_eq!(status, MutantStatus::Killed);
            assert!(out.starts_with("xxxx"));
            assert!(out.contains("[brakecheck: output truncated]"));
            assert!(out.len() < 300_000, "kept {} bytes", out.len());
            assert_eq!(
                parse_failure_details(&out),
                (Some("t.py::test_end".into()), Some("boom".into()))
            );
        }
    }

    #[test]
    fn verbatim_windows_paths_lose_their_prefix() {
        assert_eq!(
            plain_path_string(r"\\?\C:\work\app\node_modules"),
            r"C:\work\app\node_modules"
        );
        assert_eq!(
            plain_path_string(r"\\?\UNC\host\share\app\node_modules"),
            r"\\host\share\app\node_modules"
        );
        for kept in [
            r"C:\work\node_modules",
            "/home/u/app/node_modules",
            r"\\?\Volume{0b1e}\node_modules",
        ] {
            assert_eq!(plain_path_string(kept), kept);
        }
    }

    /// The real `node_modules` path written into the wrapper must be a plain drive path, not the
    /// `\\?\` form `canonicalize` returns on Windows, and must survive as a JS string.
    #[cfg(windows)]
    #[test]
    fn shadow_vitest_wrapper_gets_a_plain_drive_path_on_windows() {
        let real_tmp = tempfile::tempdir().unwrap();
        let shadow_tmp = tempfile::tempdir().unwrap();
        let real = real_tmp.path();
        let shadow = shadow_tmp.path();
        std::fs::create_dir_all(real.join("node_modules/demo-font")).unwrap();
        std::fs::write(shadow.join("vite.config.mjs"), "export default {};\n").unwrap();
        std::os::windows::fs::symlink_dir(real.join("node_modules"), shadow.join("node_modules"))
            .expect("create a directory symlink (needs admin or developer mode)");

        let mut args = vec!["run".to_string()];
        add_shadow_vite_fs_allow(shadow, shadow, &mut args);
        assert_eq!(args, ["run", "--config", VITEST_SHADOW_CONFIG]);
        let wrapper = std::fs::read_to_string(shadow.join(VITEST_SHADOW_CONFIG)).unwrap();
        let list = wrapper
            .split_once("const extra = [resolve(here, \".\"), ...")
            .and_then(|(_, rest)| rest.split_once("];"))
            .map(|(list, _)| list)
            .unwrap_or_else(|| panic!("no allow list in wrapper:\n{wrapper}"));
        // A JSON string literal is a valid JS string literal.
        let paths: Vec<String> = serde_json::from_str(list).unwrap();
        let canon = std::fs::canonicalize(real.join("node_modules"))
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(canon.starts_with(r"\\?\"), "{canon}");
        assert_eq!(paths, [canon.trim_start_matches(r"\\?\").to_string()]);
        let p = paths[0].as_bytes();
        assert!(
            p[0].is_ascii_alphabetic() && p[1] == b':' && p[2] == b'\\',
            "{paths:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn shadow_vitest_gets_fs_allow_wrapper_and_real_repo_is_untouched() {
        let real_tmp = tempfile::tempdir().unwrap();
        let shadow_tmp = tempfile::tempdir().unwrap();
        let real = real_tmp.path();
        let shadow = shadow_tmp.path();
        // Real repo: installed packages and the user's config at the root, an app one level down.
        std::fs::create_dir_all(real.join("node_modules/demo-font")).unwrap();
        std::fs::write(real.join("node_modules/demo-font/a.woff2"), "x").unwrap();
        let user_cfg =
            "export default ({ mode }) => ({ mode, server: { fs: { allow: ['/custom'] } } });\n";
        std::fs::write(real.join("vite.config.mjs"), user_cfg).unwrap();
        // Shadow copy as prepare_isolated_copy makes it: files copied, node_modules linked.
        std::fs::create_dir_all(shadow.join("app")).unwrap();
        std::fs::write(shadow.join("vite.config.mjs"), user_cfg).unwrap();
        std::os::unix::fs::symlink(real.join("node_modules"), shadow.join("node_modules")).unwrap();
        let app = shadow.join("app");

        let mut args = vec!["run".to_string(), "--reporter=dot".to_string()];
        add_shadow_vite_fs_allow(shadow, &app, &mut args);
        assert_eq!(
            args,
            [
                "run",
                "--reporter=dot",
                "--config",
                "../.brakecheck.vitest.config.mjs"
            ]
        );
        let wrapper = shadow.join(VITEST_SHADOW_CONFIG);
        assert!(wrapper.is_file());
        assert!(!real.join(VITEST_SHADOW_CONFIG).exists());
        assert_eq!(
            std::fs::read_to_string(real.join("vite.config.mjs")).unwrap(),
            user_cfg
        );

        // An explicit config from the test script is wrapped in place of the found one.
        std::fs::create_dir_all(app.join("cfg")).unwrap();
        std::fs::write(app.join("cfg/unit.mjs"), user_cfg).unwrap();
        let mut explicit = vec!["run".to_string(), "-c".into(), "cfg/unit.mjs".into()];
        add_shadow_vite_fs_allow(shadow, &app, &mut explicit);
        assert_eq!(
            explicit,
            ["run", "--config", "cfg/.brakecheck.vitest.config.mjs"]
        );

        // `--config=` form, and `--root` (layout not handled) leaves args alone.
        let mut eq_form = vec!["run".to_string(), "--config=cfg/unit.mjs".into()];
        add_shadow_vite_fs_allow(shadow, &app, &mut eq_form);
        assert_eq!(
            eq_form,
            ["run", "--config", "cfg/.brakecheck.vitest.config.mjs"]
        );
        for root_flag in [["--root", "x"], ["-r", "x"], ["--root=x", "--bail=1"]] {
            let mut rooted = vec!["run".to_string(), root_flag[0].into(), root_flag[1].into()];
            let before = rooted.clone();
            add_shadow_vite_fs_allow(shadow, &app, &mut rooted);
            assert_eq!(rooted, before);
        }

        // The plan builder applies it to vitest runs in a shadow copy only.
        std::fs::write(
            app.join("package.json"),
            r#"{"devDependencies":{"vitest":"^3.0.0"}}"#,
        )
        .unwrap();
        let shadow_plan = detect_js_plan(shadow, &app, &[], true, true).unwrap();
        let ExecPlan::Shell { args: sargs, .. } = shadow_plan else {
            panic!("expected shell plan");
        };
        assert!(sargs.ends_with(&["--config".into(), "../.brakecheck.vitest.config.mjs".into()]));
        let real_plan = detect_js_plan(shadow, &app, &[], true, false).unwrap();
        let ExecPlan::Shell { args: rargs, .. } = real_plan else {
            panic!("expected shell plan");
        };
        assert!(!rargs.iter().any(|a| a == "--config"), "{rargs:?}");

        // Search and node_modules lookup stop at the copy's root: a config and a linked
        // node_modules above it belong to something else.
        let outer = tempfile::tempdir().unwrap();
        std::fs::write(outer.path().join("vite.config.mjs"), user_cfg).unwrap();
        std::os::unix::fs::symlink(real.join("node_modules"), outer.path().join("node_modules"))
            .unwrap();
        let inner = outer.path().join("copy");
        std::fs::create_dir_all(&inner).unwrap();
        assert_eq!(vitest_config_rel(&inner, &inner, &[]), None);
        let mut inner_args = vec!["run".to_string()];
        add_shadow_vite_fs_allow(&inner, &inner, &mut inner_args);
        assert_eq!(inner_args, ["run"]);
        assert!(!inner.join(VITEST_SHADOW_CONFIG).exists());

        // Nothing linked (in-place layout): args stay as they were and nothing is written.
        let plain = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(plain.path().join("node_modules")).unwrap();
        let mut untouched = vec!["run".to_string()];
        add_shadow_vite_fs_allow(plain.path(), plain.path(), &mut untouched);
        assert_eq!(untouched, ["run"]);
        assert!(!plain.path().join(VITEST_SHADOW_CONFIG).exists());

        // Load the wrapper with node the way vite does (default export called with the env).
        if !which_exists("node") {
            eprintln!("node not found; skipping wrapper evaluation");
            return;
        }
        let canon = |p: &Path| {
            std::fs::canonicalize(p)
                .unwrap()
                .to_string_lossy()
                .to_string()
        };
        let eval_allow = |wrapper: &Path| -> Vec<String> {
            let out = Command::new("node")
                .args([
                    "--input-type=module",
                    "-e",
                    &format!(
                        "const m = await import({:?}); console.log(JSON.stringify(await m.default({{ mode: 'test' }})));",
                        format!("file://{}", wrapper.display())
                    ),
                ])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "node: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let cfg: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(cfg["mode"], "test", "user config not applied: {cfg}");
            cfg["server"]["fs"]["allow"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect()
        };
        let expected = vec![
            "/custom".to_string(),
            canon(shadow),
            canon(&real.join("node_modules")),
        ];
        // The wrapper two levels down must still allow the copy's root, not its own folder.
        assert_eq!(
            eval_allow(&app.join("cfg").join(VITEST_SHADOW_CONFIG)),
            expected
        );
        let allow = eval_allow(&wrapper);
        assert_eq!(
            allow,
            vec![
                "/custom".to_string(),
                canon(shadow),
                canon(&real.join("node_modules"))
            ]
        );
    }

    #[test]
    fn pytest_collection_error_names_the_file_and_the_import_error() {
        let out = "\
==================================== ERRORS ====================================
\x1b[31m______________________ ERROR collecting tests/test_app.py ______________________\x1b[0m
ImportError while importing test module '/tmp/r/tests/test_app.py'.
Traceback:
tests/test_app.py:1: in <module>
    import requests
E   ModuleNotFoundError: No module named 'requests'
=========================== short test summary info ============================
ERROR tests/test_app.py
!!!!!!!!!!!!!!!!!!!! Interrupted: 1 error during collection !!!!!!!!!!!!!!!!!!!!
";
        assert_eq!(parse_failure_details(out).0, None);
        assert_eq!(
            pytest_collection_error(out),
            (
                Some("tests/test_app.py".to_string()),
                Some("ModuleNotFoundError: No module named 'requests'".to_string())
            )
        );
        assert_eq!(pytest_collection_error("1 failed\n"), (None, None));

        // The error line is looked for in the first failing file's own section only.
        let two = "\
______________________ ERROR collecting tests/test_a.py ______________________
Traceback:
______________________ ERROR collecting tests/test_b.py ______________________
E   ModuleNotFoundError: No module named 'other'
=========================== short test summary info ============================
";
        assert_eq!(
            pytest_collection_error(two),
            (Some("tests/test_a.py".to_string()), None)
        );
    }

    #[test]
    fn runner_labels_count_files_in_plain_words() {
        assert_eq!(files_label(1), "1 file");
        assert_eq!(files_label(2), "2 files");
        assert_eq!(matched_files_label(1), "1 matched file");
        assert_eq!(matched_files_label(3), "3 matched files");
    }

    #[test]
    fn a_baseline_that_failed_silently_says_so() {
        let plan = labelled_plan("go test", "go", &["test"], Path::new("."));
        let msg = baseline_failure(&plan, MutantStatus::Killed, "", 120, "").to_string();
        assert_eq!(
            msg,
            "baseline tests failed before mutating (go test):\n(the tests failed without printing anything)"
        );
        let msg = baseline_failure(&plan, MutantStatus::Killed, "boom\n", 120, "").to_string();
        assert_eq!(
            msg,
            "baseline tests failed before mutating (go test):\nboom"
        );
    }

    #[test]
    fn pytest_collection_error_gives_the_syntax_error_and_a_repo_path() {
        let out = "\
============================= test session starts ==============================
rootdir: /tmp/.tmpAb12/work
collected 0 items / 1 error

==================================== ERRORS ====================================
____________________ ERROR collecting tests/test_core.py _____________________
/usr/lib/python3/site-packages/_pytest/python.py:498: in importtestmodule
    mod = import_path(
E     File \"/tmp/.tmpAb12/work/tests/test_core.py\", line 4
E       def test_x(:
E                  ^
E   SyntaxError: '(' was never closed
=========================== short test summary info ============================
ERROR tests/test_core.py
";
        assert_eq!(
            pytest_collection_error(out),
            (
                Some("tests/test_core.py".to_string()),
                Some("SyntaxError: '(' was never closed (tests/test_core.py:4)".to_string())
            )
        );
        // Without a `rootdir:` line the header's path places the copy; another file under it
        // is left without a location rather than shown as a temp path.
        let other = "\
____________________ ERROR collecting tests/test_core.py _____________________
E     File \"/tmp/.tmpAb12/work/src/core.py\", line 9
E       return (
E   SyntaxError: '(' was never closed
";
        assert_eq!(
            pytest_collection_error(other).1.as_deref(),
            Some("SyntaxError: '(' was never closed")
        );
        // With `rootdir:` another file under the copy gets its repo path too.
        let rooted = format!("rootdir: /tmp/.tmpAb12/work\n{other}");
        assert_eq!(
            pytest_collection_error(&rooted).1.as_deref(),
            Some("SyntaxError: '(' was never closed (src/core.py:9)")
        );
        let own = other.replace("src/core.py", "tests/test_core.py");
        assert_eq!(
            pytest_collection_error(&own).1.as_deref(),
            Some("SyntaxError: '(' was never closed (tests/test_core.py:9)")
        );
    }

    #[test]
    fn vite_denied_id_needs_the_refusal_of_a_node_modules_path() {
        assert!(output_has_vite_denied_id(
            "x\nError: Denied ID /r/node_modules/demo-font/a.woff2?url\n"
        ));
        assert!(!output_has_vite_denied_id(
            "Error: Denied ID /r/src/a.woff2?url\n"
        ));
        assert!(!output_has_vite_denied_id(
            "FAIL node_modules/demo/x.test.js: expected 1, got 2\n"
        ));
    }

    #[test]
    fn configured_python_resolves_paths_against_the_real_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        std::fs::create_dir_all(repo.join("tools")).unwrap();
        std::fs::write(repo.join("tools/py"), "").unwrap();
        let abs = repo.join("tools/py").to_string_lossy().to_string();

        assert_eq!(resolve_configured_python(repo, "tools/py").unwrap(), abs);
        assert_eq!(resolve_configured_python(repo, &abs).unwrap(), abs);
        assert!(resolve_configured_python(repo, "tools/missing").is_err());
        assert!(resolve_configured_python(repo, "/no/such/bin/python").is_err());
        assert!(resolve_configured_python(repo, "no-such-python-brakecheck").is_err());
        assert!(resolve_configured_python(repo, "  ").is_err());
        if which_exists("python3") {
            assert_eq!(
                resolve_configured_python(repo, "python3").unwrap(),
                "python3"
            );
        }
    }
}
