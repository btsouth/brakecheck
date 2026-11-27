use crate::mutant::{LanguageId, Mutant, MutantOutcome, MutantStatus};
use crate::schemata::ENV_VAR;
use anyhow::{Context, Result};
use rayon::prelude::*;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub enum ExecPlan {
    /// Run a shell/command directly for every mutant.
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
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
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
            )
        }
    };

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = child
                    .wait_with_output()
                    .map(|o| {
                        format!(
                            "{}{}",
                            String::from_utf8_lossy(&o.stdout),
                            String::from_utf8_lossy(&o.stderr)
                        )
                    })
                    .unwrap_or_default();
                let ms = start.elapsed().as_millis() as u64;
                let st = if status.success() {
                    MutantStatus::Survived
                } else {
                    MutantStatus::Killed
                };
                return (st, ms, out);
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return (
                        MutantStatus::Timeout,
                        start.elapsed().as_millis() as u64,
                        "timed out".to_string(),
                    );
                }
                std::thread::sleep(Duration::from_millis(12));
            }
            Err(e) => {
                let _ = child.kill();
                return (
                    MutantStatus::CompileError,
                    start.elapsed().as_millis() as u64,
                    format!("wait error: {e}"),
                );
            }
        }
    }
}

pub fn execute_plan(plan: &ExecPlan, mutant_id: Option<usize>, timeout: Duration) -> (MutantStatus, u64, String) {
    match plan {
        ExecPlan::Shell {
            program,
            args,
            cwd,
            ..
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

/// Detect or prepare the fastest execution plan for the mutated files.
/// Must be called AFTER schemata instrumentation so compile-once binaries include the schemata!
pub fn prepare_plan(
    repo_dir: &Path,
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
            cwd: repo_dir.to_path_buf(),
        });
    }

    let families: BTreeSet<&str> = mutants.iter().map(|m| m.language.family()).collect();
    let changed_files: Vec<String> = mutants
        .iter()
        .map(|m| m.file.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    if families.contains("js") && repo_dir.join("package.json").exists() {
        return detect_js_plan(repo_dir, &changed_files);
    }
    if families.contains("python") {
        return detect_python_plan(repo_dir);
    }
    if families.contains("go") && repo_dir.join("go.mod").exists() {
        return prepare_go_compile_once(repo_dir, &changed_files);
    }
    if families.contains("rust") && repo_dir.join("Cargo.toml").exists() {
        return prepare_rust_compile_once(repo_dir);
    }

    // Fallback detection by repo files
    if repo_dir.join("package.json").exists() {
        return detect_js_plan(repo_dir, &changed_files);
    }
    if repo_dir.join("Cargo.toml").exists() {
        return prepare_rust_compile_once(repo_dir);
    }
    if repo_dir.join("go.mod").exists() {
        return prepare_go_compile_once(repo_dir, &changed_files);
    }
    detect_python_plan(repo_dir)
}

fn detect_js_plan(repo_dir: &Path, changed_files: &[String]) -> Result<ExecPlan> {
    let pkg_raw = std::fs::read_to_string(repo_dir.join("package.json")).unwrap_or_default();
    let local_vitest = repo_dir.join("node_modules/.bin/vitest");
    let local_jest = repo_dir.join("node_modules/.bin/jest");

    if local_vitest.exists() || pkg_raw.contains("\"vitest\"") {
        let mut args = vec!["run".into(), "--reporter=dot".into(), "--bail=1".into()];
        // Use vitest --related for large projects; keep safe fallback if >0 files
        if !changed_files.is_empty() && changed_files.len() <= 20 {
            // Check if vitest supports --related cleanly (it returns 0 if no tests match unless --passWithNoTests is false)
            // Keep full run when fast, or related when package has many test files
            let test_count = count_js_test_files(repo_dir);
            if test_count > 12 {
                args.push("--related".into());
                for f in changed_files {
                    args.push(f.clone());
                }
            }
        }
        let prog = if local_vitest.exists() {
            local_vitest.to_string_lossy().to_string()
        } else {
            "npx".to_string()
        };
        if prog == "npx" {
            args.insert(0, "vitest".into());
        }
        return Ok(ExecPlan::Shell {
            label: "vitest".into(),
            program: prog,
            args,
            cwd: repo_dir.to_path_buf(),
        });
    }

    if local_jest.exists() || pkg_raw.contains("\"jest\"") {
        let prog = if local_jest.exists() {
            local_jest.to_string_lossy().to_string()
        } else {
            "npx".to_string()
        };
        let mut args = vec!["--bail".into(), "--silent".into()];
        if prog == "npx" {
            args.insert(0, "jest".into());
        }
        return Ok(ExecPlan::Shell {
            label: "jest".into(),
            program: prog,
            args,
            cwd: repo_dir.to_path_buf(),
        });
    }

    if repo_dir.join("bun.lockb").exists() || repo_dir.join("bun.lock").exists() {
        return Ok(ExecPlan::Shell {
            label: "bun test".into(),
            program: "bun".into(),
            args: vec!["test".into(), "--bail".into()],
            cwd: repo_dir.to_path_buf(),
        });
    }

    // Native Node test runner fallback (`node --test`)
    Ok(ExecPlan::Shell {
        label: "node --test".into(),
        program: "node".into(),
        args: vec!["--test".into()],
        cwd: repo_dir.to_path_buf(),
    })
}

fn count_js_test_files(repo_dir: &Path) -> usize {
    let mut count = 0;
    for dir in ["tests", "test", "src"] {
        let p = repo_dir.join(dir);
        if p.is_dir() {
            count += walk_count_tests(&p, 0);
        }
    }
    count
}

fn walk_count_tests(dir: &Path, depth: usize) -> usize {
    if depth > 4 {
        return 0;
    }
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if name != "node_modules" && name != ".git" && name != "target" {
                    n += walk_count_tests(&p, depth + 1);
                }
            } else if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                if name.contains(".test.") || name.contains(".spec.") {
                    n += 1;
                }
            }
        }
    }
    n
}

fn detect_python_plan(repo_dir: &Path) -> Result<ExecPlan> {
    // Prefer `python -m pytest` over bare `pytest` so the repo root (`cwd`) is always on sys.path.
    for venv_py in [".venv/bin/python", ".venv/Scripts/python.exe", "venv/bin/python"] {
        let p = repo_dir.join(venv_py);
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
                    cwd: repo_dir.to_path_buf(),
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
            cwd: repo_dir.to_path_buf(),
        });
    }

    let mut args = vec!["-m".into(), "unittest".into(), "discover".into(), "-f".into()];
    if repo_dir.join("tests").is_dir() {
        args.push("-s".into());
        args.push("tests".into());
    }
    Ok(ExecPlan::Shell {
        label: format!("{py} -m unittest"),
        program: py.into(),
        args,
        cwd: repo_dir.to_path_buf(),
    })
}

/// Compile Go test binaries ONCE per affected package using `go test -c`.
fn prepare_go_compile_once(repo_dir: &Path, changed_files: &[String]) -> Result<ExecPlan> {
    let mut pkg_dirs: BTreeSet<String> = BTreeSet::new();
    for f in changed_files {
        let dir = Path::new(f)
            .parent()
            .and_then(|p| p.to_str())
            .unwrap_or("");
        if dir.is_empty() {
            pkg_dirs.insert(".".to_string());
        } else {
            pkg_dirs.insert(format!("./{dir}"));
        }
    }
    if pkg_dirs.is_empty() {
        pkg_dirs.insert("./...".to_string());
    }

    let bin_dir = repo_dir.join(".brakecheck/go-bins");
    std::fs::create_dir_all(&bin_dir).context("create .brakecheck/go-bins")?;

    let mut binaries = Vec::new();
    for (idx, pkg) in pkg_dirs.iter().enumerate() {
        let out_bin = bin_dir.join(format!("pkg_{idx}.test"));
        let res = Command::new("go")
            .args(["test", "-c", "-o"])
            .arg(&out_bin)
            .arg(pkg)
            .current_dir(repo_dir)
            .output()
            .context("run go test -c")?;
        if !res.status.success() {
            anyhow::bail!(
                "go test -c {} failed:\n{}",
                pkg,
                String::from_utf8_lossy(&res.stderr)
            );
        }
        if out_bin.exists() {
            let pkg_cwd = if pkg == "." {
                repo_dir.to_path_buf()
            } else {
                repo_dir.join(pkg.trim_start_matches("./"))
            };
            binaries.push((out_bin, vec!["-test.failfast".into()], pkg_cwd));
        }
    }

    if binaries.is_empty() {
        return Ok(ExecPlan::Shell {
            label: "go test".into(),
            program: "go".into(),
            args: vec!["test".into(), "-failfast".into(), "./...".into()],
            cwd: repo_dir.to_path_buf(),
        });
    }

    Ok(ExecPlan::PrebuiltBinaries {
        label: format!("go test (compiled once: {} pkg)", binaries.len()),
        binaries,
        _keepalive_dir: Some(bin_dir),
    })
}

/// Compile Rust test binaries ONCE via `cargo test --no-run --message-format=json`,
/// then execute the compiled test executables directly for every mutant!
fn prepare_rust_compile_once(repo_dir: &Path) -> Result<ExecPlan> {
    let out = Command::new("cargo")
        .args(["test", "--no-run", "--message-format=json"])
        .current_dir(repo_dir)
        .output()
        .context("run cargo test --no-run")?;

    if !out.status.success() {
        anyhow::bail!(
            "cargo test --no-run failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let mut binaries = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(line) {
            if val.get("reason").and_then(|r| r.as_str()) == Some("compiler-artifact") {
                let is_test = val
                    .pointer("/profile/test")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if is_test {
                    if let Some(exe) = val.get("executable").and_then(|e| e.as_str()) {
                        binaries.push((
                            PathBuf::from(exe),
                            vec!["--quiet".into()],
                            repo_dir.to_path_buf(),
                        ));
                    }
                }
            }
        }
    }

    if binaries.is_empty() {
        return Ok(ExecPlan::Shell {
            label: "cargo test".into(),
            program: "cargo".into(),
            args: vec!["test".into(), "--quiet".into()],
            cwd: repo_dir.to_path_buf(),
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
) -> Result<(u64, Vec<MutantOutcome>)> {
    let (base_status, base_ms, base_out) =
        execute_plan(plan, None, Duration::from_secs(120));
    if base_status != MutantStatus::Survived {
        let tail: String = base_out
            .chars()
            .rev()
            .take(1200)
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
