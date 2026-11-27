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

/// Track active child process groups so SIGINT/SIGTERM/SIGHUP kills the entire subtree!
static ACTIVE_PGIDS: OnceLock<Mutex<BTreeSet<i32>>> = OnceLock::new();

fn active_pgids() -> &'static Mutex<BTreeSet<i32>> {
    ACTIVE_PGIDS.get_or_init(|| Mutex::new(BTreeSet::new()))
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
}

#[derive(Debug, Clone)]
pub enum ExecPlan {
    Shell {
        label: String,
        program: String,
        args: Vec<String>,
        cwd: PathBuf,
    },
    /// Compile-once prebuilt test binaries (Rust / Go): execute each binary directly per mutant!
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
            Self::PrebuiltBinaries { label, .. } => label,
        }
    }
}

fn which_exists(bin: &str) -> bool {
    Command::new(bin)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn drain_bounded<R: Read + Send + 'static>(mut reader: R) -> std::thread::JoinHandle<String> {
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
                    // Keep draining even after cap so the child process NEVER blocks on a full 64KB pipe!
                }
            }
        }
        String::from_utf8_lossy(&collected).to_string()
    })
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
    cmd.args(args)
        .current_dir(cwd)
        .env("CI", "1")
        // Cap inner runner parallelism so N parallel brakecheck workers don't oversubscribe the host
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

    // Drain stdout & stderr concurrently so noisy test runs (>64KB) never deadlock!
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

    let stdout_s = out_handle.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr_s = err_handle.and_then(|h| h.join().ok()).unwrap_or_default();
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
        } => run_with_timeout(Path::new(program), args, cwd, mutant_id, timeout),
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

/// Walk up from a changed file to find its nearest sub-project root (e.g. `packages/api/package.json`,
/// `services/auth/go.mod`, `src-tauri/Cargo.toml`), stopping at `repo_dir`.
fn find_project_root(repo_dir: &Path, rel_file: &str, family: &str) -> PathBuf {
    let marker = match family {
        "js" => Some("package.json"),
        "rust" => Some("Cargo.toml"),
        "go" => Some("go.mod"),
        _ => None,
    };
    let Some(marker_file) = marker else {
        return repo_dir.to_path_buf();
    };
    let full = repo_dir.join(rel_file);
    let mut cur = full.parent();
    while let Some(dir) = cur {
        if dir.join(marker_file).exists() {
            return dir.to_path_buf();
        }
        if dir == repo_dir {
            break;
        }
        cur = dir.parent();
    }
    repo_dir.to_path_buf()
}

/// Group mutants by `(language_family, project_root)` so multi-language repos and monorepos
/// run every mutant against the exact test runner that owns its file!
pub fn partition_mutant_groups(
    work_dir: &Path,
    mutants: &[Mutant],
    explicit_cmd: Option<&str>,
) -> Vec<(String, PathBuf, Vec<Mutant>)> {
    if explicit_cmd.is_some() {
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

/// Prepare the fastest execution plan for one `(family, project_root)` mutant group.
pub fn prepare_plan_for_group(
    work_dir: &Path,
    family: &str,
    project_root: &Path,
    mutants: &[Mutant],
    explicit_cmd: Option<&str>,
) -> Result<ExecPlan> {
    if let Some(cmd_str) = explicit_cmd {
        return Ok(ExecPlan::Shell {
            label: cmd_str.to_string(),
            program: if cfg!(windows) { "cmd" } else { "sh" }.to_string(),
            args: if cfg!(windows) {
                vec!["/C".into(), cmd_str.into()]
            } else {
                vec!["-c".into(), cmd_str.into()]
            },
            cwd: work_dir.to_path_buf(),
        });
    }

    let changed_files: Vec<String> = mutants
        .iter()
        .map(|m| m.file.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    match family {
        "js" => detect_js_plan(project_root),
        "python" => detect_python_plan(project_root),
        "go" => prepare_go_compile_once(work_dir, project_root, &changed_files),
        "rust" => prepare_rust_compile_once(project_root),
        _ => detect_python_plan(project_root),
    }
}

fn bin_name(base: &str) -> String {
    if cfg!(windows) {
        format!("{base}.cmd")
    } else {
        base.to_string()
    }
}

fn detect_js_plan(project_root: &Path) -> Result<ExecPlan> {
    let pkg_raw = std::fs::read_to_string(project_root.join("package.json")).unwrap_or_default();
    let local_vitest = project_root
        .join("node_modules/.bin")
        .join(bin_name("vitest"));
    let local_jest = project_root
        .join("node_modules/.bin")
        .join(bin_name("jest"));

    if local_vitest.exists() || pkg_raw.contains("\"vitest\"") {
        let mut args = vec![
            "run".into(),
            "--reporter=dot".into(),
            "--bail=1".into(),
            "--maxWorkers=2".into(),
        ];
        let prog = if local_vitest.exists() {
            local_vitest.to_string_lossy().to_string()
        } else {
            bin_name("npx")
        };
        if !local_vitest.exists() {
            args.insert(0, "vitest".into());
        }
        return Ok(ExecPlan::Shell {
            label: "vitest".into(),
            program: prog,
            args,
            cwd: project_root.to_path_buf(),
        });
    }

    if local_jest.exists() || pkg_raw.contains("\"jest\"") {
        let prog = if local_jest.exists() {
            local_jest.to_string_lossy().to_string()
        } else {
            bin_name("npx")
        };
        let mut args = vec!["--bail".into(), "--silent".into(), "--maxWorkers=2".into()];
        if !local_jest.exists() {
            args.insert(0, "jest".into());
        }
        return Ok(ExecPlan::Shell {
            label: "jest".into(),
            program: prog,
            args,
            cwd: project_root.to_path_buf(),
        });
    }

    if project_root.join("bun.lockb").exists() || project_root.join("bun.lock").exists() {
        return Ok(ExecPlan::Shell {
            label: "bun test".into(),
            program: "bun".into(),
            args: vec!["test".into(), "--bail".into()],
            cwd: project_root.to_path_buf(),
        });
    }

    // If package.json defines a real "test" script (not npm's default placeholder), use `npm test`
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&pkg_raw)
        && let Some(test_script) = val.pointer("/scripts/test").and_then(|v| v.as_str())
        && !test_script.contains("no test specified")
    {
        return Ok(ExecPlan::Shell {
            label: "npm test".into(),
            program: bin_name("npm"),
            args: vec!["test".into(), "--silent".into()],
            cwd: project_root.to_path_buf(),
        });
    }

    Ok(ExecPlan::Shell {
        label: "node --test".into(),
        program: "node".into(),
        args: vec!["--test".into()],
        cwd: project_root.to_path_buf(),
    })
}

fn detect_python_plan(project_root: &Path) -> Result<ExecPlan> {
    // Prefer `python -m pytest` over bare `pytest` so the repo root (`cwd`) is always on sys.path.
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
                return Ok(ExecPlan::Shell {
                    label: format!("{venv_py} -m pytest"),
                    program: p.to_string_lossy().to_string(),
                    args: vec!["-m".into(), "pytest".into(), "-q".into(), "-x".into()],
                    cwd: project_root.to_path_buf(),
                });
            }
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
        return Ok(ExecPlan::Shell {
            label: format!("{py} -m pytest"),
            program: py.into(),
            args: vec!["-m".into(), "pytest".into(), "-q".into(), "-x".into()],
            cwd: project_root.to_path_buf(),
        });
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
    })
}

/// Compile Go test binaries ONCE per affected package using `go test -c`.
fn prepare_go_compile_once(
    work_dir: &Path,
    project_root: &Path,
    changed_files: &[String],
) -> Result<ExecPlan> {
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
        pkg_dirs.insert("./...".to_string());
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

    if binaries.is_empty() {
        return Ok(ExecPlan::Shell {
            label: "go test".into(),
            program: "go".into(),
            args: vec!["test".into(), "-failfast".into(), "./...".into()],
            cwd: project_root.to_path_buf(),
        });
    }

    Ok(ExecPlan::PrebuiltBinaries {
        label: format!("go test (compiled once: {} pkg)", binaries.len()),
        binaries,
        _keepalive_dir: Some(bin_dir),
    })
}

/// Compile Rust test binaries ONCE via `cargo test --no-run --message-format=json`,
/// running each binary from its package manifest directory so relative fixtures work in workspaces!
fn prepare_rust_compile_once(project_root: &Path) -> Result<ExecPlan> {
    let out = Command::new("cargo")
        .args(["test", "--no-run", "--message-format=json"])
        .current_dir(project_root)
        .output()
        .context("run cargo test --no-run")?;

    let stdout_str = String::from_utf8_lossy(&out.stdout);

    if !out.status.success() {
        // Extract rendered compiler error messages from JSON stdout (stderr only has cargo's summary!)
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
                // Run test binary from its owning Cargo.toml directory (matches `cargo test` CWD in workspaces!)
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
        });
    }

    Ok(ExecPlan::PrebuiltBinaries {
        label: format!("cargo test (compiled once: {} bin)", binaries.len()),
        binaries,
        _keepalive_dir: None,
    })
}

/// Run baseline check, then execute all mutants across a bounded parallel thread pool.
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

    let timeout_ms = ((base_ms as f64) * timeout_factor)
        .round()
        .max(min_timeout_ms as f64) as u64;
    let timeout = Duration::from_millis(timeout_ms);

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers.max(1))
        .build()
        .context("build rayon worker pool")?;

    let mut outcomes: Vec<MutantOutcome> = pool.install(|| {
        mutants
            .par_iter()
            .map(|m| {
                let (status, duration_ms, _out) = execute_plan(plan, Some(m.id), timeout);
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

    outcomes.sort_by_key(|o| (o.impact, o.id));
    Ok((base_ms, outcomes))
}

#[allow(dead_code)]
pub fn detect_primary_family(mutants: &[Mutant]) -> Option<LanguageId> {
    mutants.first().map(|m| m.language)
}
