use crate::config::{OutputFormat, RunOptions};
use crate::report::render_terminal;
use anyhow::{Context, Result};
use std::process::Command;

pub fn run_demo(use_color: bool) -> Result<()> {
    let tmp = tempfile::tempdir().context("create temp demo dir")?;
    let root = tmp.path();

    let git = |args: &[&str]| -> Result<()> {
        let status = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .env("GIT_AUTHOR_NAME", "brakecheck")
            .env("GIT_AUTHOR_EMAIL", "demo@brakecheck.dev")
            .env("GIT_COMMITTER_NAME", "brakecheck")
            .env("GIT_COMMITTER_EMAIL", "demo@brakecheck.dev")
            .output()
            .context("run git in demo")?;
        if !status.status.success() {
            anyhow::bail!(
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&status.stderr)
            );
        }
        Ok(())
    };

    git(&["init", "-q"])?;

    std::fs::create_dir_all(root.join("billing"))?;
    std::fs::create_dir_all(root.join("tests"))?;
    std::fs::write(root.join("billing/__init__.py"), "")?;
    std::fs::write(
        root.join("billing/refunds.py"),
        "def approve_refund(amount_cents, user_role):\n    return True\n",
    )?;
    std::fs::write(
        root.join("tests/test_refunds.py"),
        "import unittest\nfrom billing.refunds import approve_refund\n\nclass TestRefunds(unittest.TestCase):\n    def test_basic(self):\n        self.assertTrue(approve_refund(500, 'admin'))\n",
    )?;

    git(&["add", "."])?;
    git(&["commit", "-q", "-m", "initial"])?;

    std::fs::write(
        root.join("billing/refunds.py"),
        r#"MAX_AUTO_REFUND_CENTS = 5000

def approve_refund(amount_cents, user_role, already_refunded=False, audit_log=None):
    if already_refunded:
        return False
    if amount_cents <= 0:
        raise ValueError("amount must be positive")
    if amount_cents > MAX_AUTO_REFUND_CENTS and user_role != "admin":
        return False
    if audit_log is not None:
        audit_log.append(("approved", amount_cents))
    return True
"#,
    )?;

    std::fs::write(
        root.join("tests/test_refunds.py"),
        r#"import unittest
from billing.refunds import approve_refund

class TestRefunds(unittest.TestCase):
    def test_admin_small_refund(self):
        self.assertTrue(approve_refund(500, "admin"))

    def test_audit_log_smoke(self):
        # Coverage theater: runs the code path with zero assertions!
        log = []
        approve_refund(250, "support", audit_log=log)
"#,
    )?;

    let opts = RunOptions {
        repo_dir: root.to_path_buf(),
        range: None,
        config_base: None,
        gate_overrides: crate::config::GateOverrides {
            max_mutants: Some(30),
            default_max_mutants: 30,
            fail_under: Some(80.0),
            fail_on_hollow: true,
            baseline_timeout_secs: Some(60),
            ..Default::default()
        },
        files: Vec::new(),
        staged: false,
        uncommitted: true,
        only: Vec::new(),
        max_mutants: 30,
        workers: 4,
        workers_explicit: false,
        fail_under: Some(80.0),
        fail_on_hollow: true,
        cmds: Vec::new(),
        all_tests: false,
        dry_run: false,
        timeout_factor: 5.0,
        min_timeout_ms: 4000,
        baseline_timeout_secs: 60,
        format: OutputFormat::Terminal,
        output_path: None,
        github_annotations: false,
        use_color,
        show_all: true,
        isolated: true,
        no_default_ignore: false,
        no_cache: true,
        no_hollow: false,
        ignore_globs: Vec::new(),
    };

    let report = crate::run_pipeline(&opts)?;
    print!("{}", render_terminal(&report, true, use_color));
    Ok(())
}
