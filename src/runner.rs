use crate::mutant::{LanguageId, Mutant, MutantOutcome, MutantStatus};
use crate::schemata::{ENV_VAR, PROBE_ENV_VAR};
use anyhow::{Context, Result};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const MAX_CAPTURE_BYTES: usize = 256 * 1024;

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
    pub fn label(&self) -> &str {
        match self {
            Self::Shell { label, .. } => label,
            Self::ShellChain { label, .. } => label,
            Self::PrebuiltBinaries { label, .. } => label,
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
        let mut collected = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if collected.len() < MAX_CAPTURE_BYTES {
                        let take = n.min(MAX_CAPTURE_BYTES - collected.len());
                        collected.extend_from_slice(&buf[..take]);
                    }
                }
            }
        }
        let _ = tx.send(String::from_utf8_lossy(&collected).to_string());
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
        "js" => detect_js_plan(work_dir, project_root, &changed_files, all_tests),
        "python" => detect_python_plan(
            orig_repo_dir,
            work_dir,
            project_root,
            &changed_files,
            all_tests,
        ),
        "go" => prepare_go_compile_once(work_dir, project_root, &changed_files, all_tests),
        "rust" => prepare_rust_compile_once(orig_repo_dir, work_dir, project_root, all_tests),
        _ => detect_python_plan(
            orig_repo_dir,
            work_dir,
            project_root,
            &changed_files,
            all_tests,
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

fn split_simple_shell_tokens(s: &str) -> Vec<String> {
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

fn detect_js_plan(
    work_dir: &Path,
    project_root: &Path,
    changed_files: &[String],
    all_tests: bool,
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
                    format!("vp test related ({} file(s))", rel_files.len()),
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
                    format!("vitest related ({} file(s))", rel_files.len()),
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
) -> Result<ExecPlan> {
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
            format!("{base_label} ({} matched file(s))", rel.len())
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
                format!("uv run pytest ({} matched file(s))", rel.len())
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
                format!("poetry run pytest ({} matched file(s))", rel.len())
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
    let has_pytest = Command::new(py)
        .args(["-m", "pytest", "--version"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if has_pytest {
        return Ok(build_pytest(py.into(), format!("{py} -m pytest")));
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
    Ok(ExecPlan::Shell {
        label: format!("{py} -m unittest"),
        program: py.into(),
        args,
        cwd: project_root.to_path_buf(),
        extra_env,
        is_custom_cmd: false,
        allow_zero_test_fast_path: true,
    })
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

#[allow(clippy::too_many_arguments)]
pub fn run_mutants(
    plan: &ExecPlan,
    worker_plans: Option<Vec<ExecPlan>>,
    mutants: &[Mutant],
    workers: usize,
    timeout_factor: f64,
    min_timeout_ms: u64,
    baseline_timeout_secs: u64,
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
            "brakecheck: note: 0 matching tests ran for {} ({} mutant(s) survived immediately; pass --all-tests to run the full suite)",
            plan.label(),
            mutants.len()
        );
        let mut outcomes: Vec<MutantOutcome> = mutants
            .iter()
            .map(|m| MutantOutcome {
                id: m.id,
                key: m.key.clone(),
                file: m.file.clone(),
                line: m.line,
                column: m.column,
                kind: m.kind,
                impact: m.impact,
                original: m.original.clone(),
                replacement: m.display_replacement.clone(),
                hint: m.hint.clone(),
                status: MutantStatus::Survived,
                duration_ms: 0,
                covered: Some(false),
                nearest_test: None,
            })
            .collect();
        outcomes.sort_by_key(|o| (o.impact, o.id));
        return Ok((base_ms, outcomes, Vec::new()));
    }

    if base_status != MutantStatus::Survived {
        let tail: String = base_out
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
        anyhow::bail!(
            "baseline tests failed before mutating ({}):\n{}{deno_hint}",
            plan.label(),
            tail.trim()
        );
    }

    let reached_ids = probe_path.map(read_probe_reached_ids).unwrap_or_default();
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
        if !has_browser_e2e
            && reached_files.contains(m.file.as_str())
            && !reached_ids.contains(&m.id)
        {
            outcomes.push(MutantOutcome {
                id: m.id,
                key: m.key.clone(),
                file: m.file.clone(),
                line: m.line,
                column: m.column,
                kind: m.kind,
                impact: m.impact,
                original: m.original.clone(),
                replacement: m.display_replacement.clone(),
                hint: m.hint.clone(),
                status: MutantStatus::Survived,
                duration_ms: 0,
                covered: Some(false),
                nearest_test: None,
            });
        } else {
            to_execute.push(m);
        }
    }

    let timeout_ms = ((base_ms as f64) * timeout_factor)
        .round()
        .max(min_timeout_ms as f64) as u64;
    let timeout = Duration::from_millis(timeout_ms);

    let total = to_execute.len();
    let show_progress = std::io::IsTerminal::is_terminal(&std::io::stderr()) && total > 1;
    let done_count = std::sync::atomic::AtomicUsize::new(0);
    let killed_count = std::sync::atomic::AtomicUsize::new(0);
    let progress_lock = Mutex::new(());

    if show_progress {
        use std::io::Write;
        let _ = write!(
            std::io::stderr(),
            "\r\x1b[2Kbrakecheck: running 0/{total} mutants ({})...",
            plan.label()
        );
        let _ = std::io::stderr().flush();
    }

    let effective_workers = match &worker_plans {
        Some(vp) if !vp.is_empty() => workers.min(vp.len()).max(1),
        _ => workers.max(1),
    };
    let plan_pool = Mutex::new(worker_plans.unwrap_or_default());

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(effective_workers)
        .build()
        .context("build rayon worker pool")?;

    let mut executed_outcomes: Vec<MutantOutcome> = pool.install(|| {
        to_execute
            .par_iter()
            .map(|m| {
                let lease = PlanLease::acquire(&plan_pool, plan);
                let (status, duration_ms, _out) = execute_plan(lease.plan(), Some(m.id), timeout);
                if show_progress {
                    let done = done_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    let k = if matches!(status, MutantStatus::Killed | MutantStatus::Timeout) {
                        killed_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
                    } else {
                        killed_count.load(std::sync::atomic::Ordering::Relaxed)
                    };
                    if let Ok(_g) = progress_lock.lock() {
                        use std::io::Write;
                        let _ = write!(
                            std::io::stderr(),
                            "\r\x1b[2Kbrakecheck: {done}/{total} mutants ({k} killed)..."
                        );
                        let _ = std::io::stderr().flush();
                    }
                }
                let covered = if reached_files.contains(m.file.as_str()) {
                    Some(reached_ids.contains(&m.id))
                } else {
                    None
                };
                MutantOutcome {
                    id: m.id,
                    key: m.key.clone(),
                    file: m.file.clone(),
                    line: m.line,
                    column: m.column,
                    kind: m.kind,
                    impact: m.impact,
                    original: m.original.clone(),
                    replacement: m.display_replacement.clone(),
                    hint: m.hint.clone(),
                    status,
                    duration_ms,
                    covered,
                    nearest_test: None,
                }
            })
            .collect()
    });

    if show_progress {
        use std::io::Write;
        let _ = write!(std::io::stderr(), "\r\x1b[2K");
        let _ = std::io::stderr().flush();
    }

    outcomes.append(&mut executed_outcomes);
    outcomes.sort_by_key(|o| (o.impact, o.id));

    let mut warnings = Vec::new();
    let all_survived =
        !outcomes.is_empty() && outcomes.iter().all(|o| o.status == MutantStatus::Survived);
    if reached_ids.is_empty() && all_survived {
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

        let plan =
            detect_js_plan(root, &pkg, &["packages/legacy/src/a.ts".to_string()], false).unwrap();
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

        let plan =
            detect_js_plan(root, &pkg, &["apps/server/src/app.ts".to_string()], false).unwrap();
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
        let plan = detect_js_plan(root, root, &["src/a.ts".to_string()], false).unwrap();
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

        let plan = detect_js_plan(root, root, &["src/a.ts".to_string()], false).unwrap();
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
        let chained = detect_js_plan(root, root, &["src/a.ts".to_string()], false).unwrap();
        assert!(
            chained.label() == "npm test" || chained.label() == "pnpm test",
            "expected npm/pnpm test for chained script, got {}",
            chained.label()
        );
    }
}
