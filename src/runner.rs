use crate::mutant::{LanguageId, Mutant, MutantOutcome, MutantStatus};
use crate::schemata::ENV_VAR;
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
    let p_lower = program.to_ascii_lowercase();
    if p_lower.contains("playwright") || p_lower.contains("cypress") {
        return true;
    }
    args.iter().any(|a| {
        let al = a.to_ascii_lowercase();
        al.contains("playwright") || al.contains("cypress")
    })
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

#[derive(Debug, Clone)]
pub enum ExecPlan {
    Shell {
        label: String,
        program: String,
        args: Vec<String>,
        cwd: PathBuf,
        allow_zero_test_fast_path: bool,
    },
    /// Tiered fail-fast sequence of shell commands (e.g. fast Vitest first, then Playwright only on survivors).
    ShellChain {
        label: String,
        steps: Vec<(String, Vec<String>, PathBuf)>,
    },
    PrebuiltBinaries {
        label: String,
        binaries: Vec<(PathBuf, Vec<String>, PathBuf)>,
        _keepalive_dir: Option<PathBuf>,
    },
}

impl ExecPlan {
    pub fn label(&self) -> &str {
        match self {
            Self::Shell { label, .. } => label,
            Self::ShellChain { label, .. } => label,
            Self::PrebuiltBinaries { label, .. } => label,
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

fn run_with_timeout(
    program: &Path,
    args: &[String],
    cwd: &Path,
    mutant_id: Option<usize>,
    timeout: Duration,
) -> (MutantStatus, u64, String) {
    let start = Instant::now();
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if program == Path::new("cmd") && args.len() == 2 && args[0] == "/C" {
            // Pass the raw command string to `cmd /S /C "..."` without Rust escaping inner quotes.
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
        .env("CI", "1")
        .env("RUST_TEST_THREADS", "2")
        .env("GOMAXPROCS", "2")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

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

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return (
                MutantStatus::CompileError,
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
            (st, ms, combined)
        }
        Ok(None) => (MutantStatus::Timeout, ms, "timed out".to_string()),
        Err(e) => (MutantStatus::CompileError, ms, format!("wait error: {e}")),
    }
}

pub fn execute_plan(
    plan: &ExecPlan,
    mutant_id: Option<usize>,
    timeout: Duration,
) -> (MutantStatus, u64, String) {
    match plan {
        ExecPlan::Shell {
            program, args, cwd, ..
        } => {
            let _serial_guard = if is_browser_e2e_step(program, args) {
                e2e_serial_lock().lock().ok()
            } else {
                None
            };
            run_with_timeout(Path::new(program), args, cwd, mutant_id, timeout)
        }
        ExecPlan::ShellChain { steps, .. } => {
            let start = Instant::now();
            for (program, args, cwd) in steps {
                let remaining = timeout.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    return (
                        MutantStatus::Timeout,
                        start.elapsed().as_millis() as u64,
                        "timed out".to_string(),
                    );
                }
                let _serial_guard = if is_browser_e2e_step(program, args) {
                    e2e_serial_lock().lock().ok()
                } else {
                    None
                };
                let (st, _ms, out) =
                    run_with_timeout(Path::new(program), args, cwd, mutant_id, remaining);
                if st != MutantStatus::Survived {
                    return (st, start.elapsed().as_millis() as u64, out);
                }
            }
            (
                MutantStatus::Survived,
                start.elapsed().as_millis() as u64,
                String::new(),
            )
        }
        ExecPlan::PrebuiltBinaries { binaries, .. } => {
            let start = Instant::now();
            for (bin, args, cwd) in binaries {
                let remaining = timeout.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    return (
                        MutantStatus::Timeout,
                        start.elapsed().as_millis() as u64,
                        "timed out".to_string(),
                    );
                }
                let (st, _ms, out) = run_with_timeout(bin, args, cwd, mutant_id, remaining);
                if st != MutantStatus::Survived {
                    return (st, start.elapsed().as_millis() as u64, out);
                }
            }
            (
                MutantStatus::Survived,
                start.elapsed().as_millis() as u64,
                String::new(),
            )
        }
    }
}

fn find_project_root(repo_dir: &Path, rel_file: &str, family: &str) -> PathBuf {
    let markers: &[&str] = match family {
        "js" => &["package.json", "deno.json", "deno.jsonc"],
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

pub fn prepare_plan_for_group(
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
        "python" => detect_python_plan(work_dir, project_root, &changed_files, all_tests),
        "go" => prepare_go_compile_once(work_dir, project_root, &changed_files, all_tests),
        "rust" => prepare_rust_compile_once(project_root, all_tests),
        _ => detect_python_plan(work_dir, project_root, &changed_files, all_tests),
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

    // Package's own declared runner always wins in mixed monorepos; only fall back to root
    // workspace detection when the package declares none of vite-plus, Vitest, or Jest.
    let chosen_runner = if pkg_declares_vp {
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

        if use_npx {
            args.insert(0, "vite-plus".into());
        }
        return Ok(ExecPlan::Shell {
            label,
            program: prog,
            args,
            cwd: project_root.to_path_buf(),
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

        // `vitest related <files> --run --passWithNoTests` works across Vitest v1-v5 and traces the
        // full ESM/CJS import graph, keeping huge repos fast!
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

        if use_npx {
            args.insert(0, "vitest".into());
        }
        return Ok(ExecPlan::Shell {
            label,
            program: prog,
            args,
            cwd: project_root.to_path_buf(),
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
        }
        return Ok(ExecPlan::Shell {
            label,
            program: prog,
            args,
            cwd: project_root.to_path_buf(),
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
                allow_zero_test_fast_path: false,
            });
        }
        return Ok(ExecPlan::Shell {
            label: "npm test".into(),
            program: bin_name("npm"),
            args: vec!["test".into(), "--silent".into()],
            cwd: project_root.to_path_buf(),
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
                allow_zero_test_fast_path: false,
            });
        }
        return Ok(ExecPlan::Shell {
            label: "deno test".into(),
            program: "deno".into(),
            args: vec!["test".into(), "--allow-env".into(), "--fail-fast".into()],
            cwd: project_root.to_path_buf(),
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
        }
        return Ok(ExecPlan::Shell {
            label: "playwright test".into(),
            program: prog,
            args,
            cwd: project_root.to_path_buf(),
            allow_zero_test_fast_path: false,
        });
    }

    Ok(ExecPlan::Shell {
        label: "node --test".into(),
        program: "node".into(),
        args: vec!["--test".into()],
        cwd: project_root.to_path_buf(),
        allow_zero_test_fast_path: false,
    })
}

/// Find Python test files matching changed module stems when a repo has a large test suite (>12 test files).
fn find_related_python_tests(project_root: &Path, changed_files: &[String]) -> Option<Vec<String>> {
    let mut all_test_files = Vec::new();
    fn scan(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if depth > 4 {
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

fn detect_python_plan(
    work_dir: &Path,
    project_root: &Path,
    changed_files: &[String],
    all_tests: bool,
) -> Result<ExecPlan> {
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
            allow_zero_test_fast_path: false,
        }
    };

    for venv_py in [
        ".venv/bin/python",
        ".venv/Scripts/python.exe",
        "venv/bin/python",
        "venv/Scripts/python.exe",
    ] {
        let p = project_root.join(venv_py);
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
            binaries.push((out_bin, vec!["-test.failfast".into()], pkg_cwd));
        }
    }

    // If any changed package had no local `*_test.go` files (e.g., tests live in `./tests/` or
    // another package that imports it), fall back to `go test ./...` so we don't miss external tests.
    if binaries.len() < pkg_dirs.len() {
        return Ok(ExecPlan::Shell {
            label: "go test ./...".into(),
            program: "go".into(),
            args: vec!["test".into(), "-failfast".into(), "./...".into()],
            cwd: project_root.to_path_buf(),
            allow_zero_test_fast_path: false,
        });
    }

    Ok(ExecPlan::PrebuiltBinaries {
        label: format!("go test (compiled once: {} pkg)", binaries.len()),
        binaries,
        _keepalive_dir: Some(bin_dir),
    })
}

/// Extract `[package] name = "..."` from a Cargo.toml so workspace member runs only build that crate (`-p <pkg>`).
fn read_cargo_package_name(project_root: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(project_root.join("Cargo.toml")).ok()?;
    let val: toml::Value = toml::from_str(&raw).ok()?;
    val.get("package")?.get("name")?.as_str().map(String::from)
}

fn prepare_rust_compile_once(project_root: &Path, all_tests: bool) -> Result<ExecPlan> {
    let pkg_name = if all_tests {
        None
    } else {
        read_cargo_package_name(project_root)
    };

    let mut args = vec!["test", "--no-run", "--message-format=json"];
    if let Some(ref name) = pkg_name {
        args.push("-p");
        args.push(name);
    }

    let out = Command::new("cargo")
        .args(&args)
        .current_dir(project_root)
        .output()
        .context("run cargo test --no-run")?;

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
                binaries.push((PathBuf::from(exe), vec!["--quiet".into()], pkg_dir));
            }
        }
    }

    if binaries.is_empty() {
        return Ok(ExecPlan::Shell {
            label: "cargo test".into(),
            program: "cargo".into(),
            args: vec!["test".into(), "--quiet".into()],
            cwd: project_root.to_path_buf(),
            allow_zero_test_fast_path: false,
        });
    }

    let label = match pkg_name {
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

pub fn run_mutants(
    plan: &ExecPlan,
    mutants: &[Mutant],
    workers: usize,
    timeout_factor: f64,
    min_timeout_ms: u64,
    baseline_timeout_secs: u64,
) -> Result<(u64, Vec<MutantOutcome>)> {
    let (base_status, base_ms, base_out) = execute_plan(
        plan,
        None,
        Duration::from_secs(baseline_timeout_secs.max(5)),
    );
    if base_status != MutantStatus::Survived {
        let tail: String = base_out
            .chars()
            .rev()
            .take(1600)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        anyhow::bail!(
            "baseline tests failed before mutating ({}):\n{}",
            plan.label(),
            tail.trim()
        );
    }

    // Fast path: only for built-in related-test / unittest plans (never custom `--cmd` or
    // multi-package workspace scripts) when the runner's summary line reports 0 tests executed.
    let allow_fast = matches!(
        plan,
        ExecPlan::Shell {
            allow_zero_test_fast_path: true,
            ..
        }
    );
    if allow_fast && output_reports_zero_tests(&base_out) {
        eprintln!(
            "brakecheck: note: 0 matching tests ran for {} ({} mutant(s) survived immediately; pass --all-tests to run the full suite)",
            plan.label(),
            mutants.len()
        );
        let mut outcomes: Vec<MutantOutcome> = mutants
            .iter()
            .map(|m| MutantOutcome {
                id: m.id,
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
            })
            .collect();
        outcomes.sort_by_key(|o| (o.impact, o.id));
        return Ok((base_ms, outcomes));
    }

    let timeout_ms = ((base_ms as f64) * timeout_factor)
        .round()
        .max(min_timeout_ms as f64) as u64;
    let timeout = Duration::from_millis(timeout_ms);

    let total = mutants.len();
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

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers.max(1))
        .build()
        .context("build rayon worker pool")?;

    let mut outcomes: Vec<MutantOutcome> = pool.install(|| {
        mutants
            .par_iter()
            .map(|m| {
                let (status, duration_ms, _out) = execute_plan(plan, Some(m.id), timeout);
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
                MutantOutcome {
                    id: m.id,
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
                }
            })
            .collect()
    });

    if show_progress {
        use std::io::Write;
        let _ = write!(std::io::stderr(), "\r\x1b[2K");
        let _ = std::io::stderr().flush();
    }

    outcomes.sort_by_key(|o| (o.impact, o.id));
    Ok((base_ms, outcomes))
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
}
