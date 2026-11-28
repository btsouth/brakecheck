use assert_cmd::Command;
use std::path::Path;
use std::process::Command as StdCmd;

fn git(dir: &Path, args: &[&str]) {
    let out = StdCmd::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn demo_runs_end_to_end_and_catches_survivors_and_hollow_tests() {
    let output = Command::cargo_bin("brakecheck")
        .unwrap()
        .arg("--demo")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("SURVIVED"), "stdout:\n{stdout}");
    assert!(stdout.contains("TEST INTEGRITY"), "stdout:\n{stdout}");
    assert!(stdout.contains("zero-assertions"), "stdout:\n{stdout}");
}

#[test]
fn python_class_methods_and_one_line_compounds_work() {
    // Regression test for C1 (Python double-underscore name mangling in classes)
    // and C2 (one-line compound statements like `if x: do()`).
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("pkg/__init__.py"), "").unwrap();
    std::fs::write(root.join("pkg/svc.py"), "class Svc:\n    pass\n").unwrap();
    std::fs::write(
        root.join("tests/test_svc.py"),
        "import unittest\nfrom pkg.svc import Svc\nclass T(unittest.TestCase):\n    def test_ok(self):\n        self.assertIsNotNone(Svc())\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    let new_src = "\
class Svc:
    def __init__(self):
        self.events = []

    def handle(self, amount, is_vip=False):
        if amount <= 0:
            raise ValueError('negative')
        if is_vip: self.events.append('vip')
        if amount >= 100:
            return amount - 10
        return amount
";
    std::fs::write(root.join("pkg/svc.py"), new_src).unwrap();
    std::fs::write(
        root.join("tests/test_svc.py"),
        "import unittest\nfrom pkg.svc import Svc\nclass T(unittest.TestCase):\n    def test_regular(self):\n        s = Svc()\n        self.assertEqual(s.handle(50), 50)\n        self.assertEqual(s.handle(150, True), 140)\n",
    )
    .unwrap();

    let output = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    // Both guard-delete (amount <= 0) AND boundary-flip (amount >= 100 -> amount > 100) should run!
    assert!(report["tested"].as_u64().unwrap() >= 4, "report: {report}");
    assert!(report["survived_count"].as_u64().unwrap() >= 2);
    assert_eq!(
        std::fs::read_to_string(root.join("pkg/svc.py")).unwrap(),
        new_src
    );
    assert!(!root.join(".brakecheck").exists());
}

#[test]
fn js_braceless_if_else_and_hollow_test_work() {
    // Regression test for C3 (brace-less `if (x) foo(); else bar();` dangling-else).
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"sample","type":"module"}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("src/auth.js"),
        "export function pick() { return 'a'; }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("tests/auth.test.js"),
        "import test from 'node:test';\nimport assert from 'node:assert/strict';\nimport { pick } from '../src/auth.js';\ntest('init', () => { assert.equal(pick(), 'a'); });\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    let new_auth = "\
export function pick(flag, log) {
  if (flag) log.push('yes');
  else log.push('no');
  if (log.length >= 2) return 'many';
  return log[0];
}
";
    std::fs::write(root.join("src/auth.js"), new_auth).unwrap();
    std::fs::write(
        root.join("tests/auth.test.js"),
        "\
import test from 'node:test';
import assert from 'node:assert/strict';
import { pick } from '../src/auth.js';

test('else branch runs cleanly on baseline', () => {
  const log = [];
  assert.equal(pick(false, log), 'no');
});

test('smoke call with zero assertions', () => {
  pick(true, []);
});
",
    )
    .unwrap();

    let output = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["killed"].as_u64().unwrap() >= 1);
    assert_eq!(report["hollow_findings"].as_array().unwrap().len(), 1);
    assert_eq!(
        std::fs::read_to_string(root.join("src/auth.js")).unwrap(),
        new_auth
    );
}

#[test]
fn rust_compile_once_handles_let_chains_const_fn_and_guards() {
    // Regression test for H1 (Rust 2024 let-chains + const fn must compile cleanly!).
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"mini_rs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn discount(price: i32) -> i32 { price }\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn ok() { assert_eq!(discount(100), 100); }\n}\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    let new_rs = "\
pub const fn cap(x: i32) -> i32 {
    if x > 100 { 100 } else { x }
}

pub fn discount(price: i32, maybe_coupon: Option<i32>) -> i32 {
    if price < 0 {
        return 0;
    }
    if let Some(c) = maybe_coupon && c > 0 {
        return price - c;
    }
    cap(price)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(test)]
    fn helper() -> i32 { 100 }

    #[test]
    fn regular_price() {
        assert_eq!(discount(helper(), None), 100);
    }
}
";
    std::fs::write(root.join("src/lib.rs"), new_rs).unwrap();

    let output = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["runner"].as_str().unwrap().contains("compiled once"));
    assert!(report["survived_count"].as_u64().unwrap() >= 2);
    // `#[cfg(test)] fn helper()` must NOT be falsely flagged as a zero-assertion test!
    assert!(report["hollow_findings"].as_array().unwrap().is_empty());
    assert_eq!(
        std::fs::read_to_string(root.join("src/lib.rs")).unwrap(),
        new_rs
    );
}

#[test]
fn noisy_test_output_over_100kb_does_not_deadlock() {
    // Regression test for H3 (64KB OS pipe buffer deadlock).
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("pkg/__init__.py"), "").unwrap();
    std::fs::write(root.join("pkg/loud.py"), "def f(x):\n    return x\n").unwrap();
    std::fs::write(
        root.join("tests/test_loud.py"),
        "import unittest\nfrom pkg.loud import f\nclass T(unittest.TestCase):\n    def test_loud(self):\n        print('X' * 150000)\n        self.assertEqual(f(1), 1)\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    std::fs::write(
        root.join("pkg/loud.py"),
        "def f(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();

    let output = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["tested"].as_u64().unwrap() >= 1);
}

#[test]
fn non_git_directory_fails_cleanly_and_subdir_resolves_root() {
    // Regression test for H7 (non-git dir must fail cleanly; subdir `-C pkg` must find repo root!).
    let non_git = tempfile::tempdir().unwrap();
    let bad = Command::cargo_bin("brakecheck")
        .unwrap()
        .args(["-C", non_git.path().to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("pkg/__init__.py"), "").unwrap();
    std::fs::write(root.join("pkg/mod_a.py"), "def ok(x):\n    return True\n").unwrap();
    std::fs::write(
        root.join("tests/test_a.py"),
        "import unittest\nfrom pkg.mod_a import ok\nclass T(unittest.TestCase):\n    def test_ok(self):\n        self.assertTrue(ok(1))\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    std::fs::write(
        root.join("pkg/mod_a.py"),
        "def ok(x):\n    if x < 0:\n        return False\n    return True\n",
    )
    .unwrap();

    // Run from subdirectory `pkg`!
    let sub = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.join("pkg").to_str().unwrap(),
            "--uncommitted",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        sub.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sub.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&sub.stdout).unwrap();
    assert!(report["tested"].as_u64().unwrap() >= 1);
}

#[test]
fn mixed_python_and_js_repo_runs_both_runners() {
    // Regression test for H8 (multi-language repo runs each language against its own test runner!).
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::create_dir_all(root.join("web/src")).unwrap();
    std::fs::create_dir_all(root.join("web/tests")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();

    std::fs::write(root.join("pkg/__init__.py"), "").unwrap();
    std::fs::write(root.join("pkg/p.py"), "def p(x):\n    return x\n").unwrap();
    std::fs::write(
        root.join("tests/test_p.py"),
        "import unittest\nfrom pkg.p import p\nclass T(unittest.TestCase):\n    def test_p(self):\n        self.assertEqual(p(-1), 0)\n        self.assertEqual(p(5), 5)\n",
    )
    .unwrap();

    std::fs::write(
        root.join("web/package.json"),
        r#"{"name":"web","type":"module"}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("web/src/w.js"),
        "export function w(x) { return x; }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("web/tests/w.test.js"),
        "import test from 'node:test';\nimport assert from 'node:assert/strict';\nimport { w } from '../src/w.js';\ntest('w', () => { assert.equal(w(-1), 0); assert.equal(w(5), 5); });\n",
    )
    .unwrap();

    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    std::fs::write(
        root.join("pkg/p.py"),
        "def p(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();
    std::fs::write(
        root.join("web/src/w.js"),
        "export function w(x) {\n  if (x < 0) return 0;\n  return x;\n}\n",
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        report["runner"].as_str().unwrap().contains('+'),
        "runner: {}",
        report["runner"]
    );
    // Both Python and JS guards are well tested and must be killed!
    assert!(report["killed"].as_u64().unwrap() >= 2, "report: {report}");
}

#[test]
fn auto_recovery_does_not_clobber_externally_edited_file() {
    // Regression test for H5 (content-hash verification protects newer user edits).
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("app.py"), "USER_NEWER_EDIT = True\n").unwrap();
    std::fs::create_dir_all(root.join(".brakecheck/backups")).unwrap();
    std::fs::write(
        root.join(".brakecheck/backups/app.bak"),
        "STALE_BACKUP = True\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".brakecheck/journal.json"),
        r#"{"entries":[{"rel_path":"app.py","backup_file":"app.bak","instrumented_sha256":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#,
    )
    .unwrap();

    let restored = brakecheck::schemata::recover_if_needed(root).unwrap();
    assert_eq!(restored, 0);
    assert_eq!(
        std::fs::read_to_string(root.join("app.py")).unwrap(),
        "USER_NEWER_EDIT = True\n"
    );
}

#[test]
fn isolated_mode_markdown_sarif_and_mcp_work_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("pkg/__init__.py"), "").unwrap();
    std::fs::write(root.join("pkg/gate.py"), "def allow(x):\n    return True\n").unwrap();
    std::fs::write(
        root.join("tests/test_gate.py"),
        "import unittest\nfrom pkg.gate import allow\nclass T(unittest.TestCase):\n    def test_ok(self):\n        self.assertTrue(allow(1))\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    std::fs::write(
        root.join("pkg/gate.py"),
        "def allow(x):\n    if x < 0:\n        return False\n    return True\n",
    )
    .unwrap();

    let md_out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--isolated",
            "--format",
            "markdown",
        ])
        .output()
        .unwrap();
    assert!(
        md_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&md_out.stderr)
    );
    let md = String::from_utf8_lossy(&md_out.stdout);
    assert!(md.contains("## brakecheck"));
    assert!(md.contains("guard-delete"));

    let sarif_out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--format",
            "sarif",
        ])
        .output()
        .unwrap();
    assert!(sarif_out.status.success());
    let sarif: serde_json::Value = serde_json::from_slice(&sarif_out.stdout).unwrap();
    assert_eq!(sarif["version"], "2.1.0");
    assert!(!sarif["runs"][0]["results"].as_array().unwrap().is_empty());

    // MCP protocol: parse error (-32700), initialize, tools/list, unknown tool (-32602)
    let input = concat!(
        "{not valid json}\n",
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"nope","arguments":{}}}"#,
        "\n"
    );
    let mcp_out = Command::cargo_bin("brakecheck")
        .unwrap()
        .arg("mcp")
        .write_stdin(input)
        .output()
        .unwrap();
    assert!(mcp_out.status.success());
    let lines: Vec<serde_json::Value> = String::from_utf8_lossy(&mcp_out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0]["error"]["code"], -32700);
    assert_eq!(lines[1]["result"]["serverInfo"]["name"], "brakecheck");
    assert_eq!(lines[2]["result"]["tools"].as_array().unwrap().len(), 2);
    assert_eq!(lines[3]["error"]["code"], -32602);
}

#[test]
fn fail_on_hollow_blocks_skipped_tests() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(
        root.join("tests/auth.test.js"),
        "import test from 'node:test';\nimport assert from 'node:assert/strict';\ntest('works', () => { assert.equal(1, 1); });\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    std::fs::write(
        root.join("tests/auth.test.js"),
        "import test from 'node:test';\nimport assert from 'node:assert/strict';\ntest.skip('works', () => { assert.equal(1, 1); });\n",
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--fail-on-hollow",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["hollow_findings"][0]["kind"], "test-skipped");
}

#[test]
fn inline_suppression_dry_run_and_explicit_files_work() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("pkg/__init__.py"), "").unwrap();
    std::fs::write(
        root.join("pkg/rules.py"),
        "\
def check(x):
    # brakecheck:ignore
    if x == 0:
        return 0
    if x < 0:
        return -1
    return x
",
    )
    .unwrap();
    std::fs::write(
        root.join("tests/test_rules.py"),
        "import unittest\nfrom pkg.rules import check\nclass T(unittest.TestCase):\n    def test_pos(self):\n        self.assertEqual(check(5), 5)\n",
    )
    .unwrap();

    // Note: NOT even a git repo! `--files` works standalone without git.
    let dry = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/rules.py",
            "--dry-run",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_report: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(dry_report["dry_run"], true);
    let survivors = dry_report["survivors"].as_array().unwrap();
    // Line 3 (`if x == 0:`) was suppressed by `# brakecheck:ignore`, while line 5 (`if x < 0:`) remains!
    assert!(!survivors.iter().any(|s| s["line"].as_u64() == Some(3)));
    assert!(survivors.iter().any(|s| s["line"].as_u64() == Some(5)));

    // Real execution with `--files` (no git repo) catches the untested `x < 0` guard!
    let real = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/rules.py",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        real.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&real.stderr)
    );
    let real_report: serde_json::Value = serde_json::from_slice(&real.stdout).unwrap();
    assert!(real_report["survived_count"].as_u64().unwrap() >= 1);
    assert!(!root.join(".brakecheck").exists());
}

#[test]
fn no_color_produces_clean_plain_text_output() {
    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args(["--demo", "--no-color"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("\x1b["),
        "found ANSI escape in --no-color output:\n{stdout}"
    );
}

#[test]
fn go_compile_once_schemata_catches_untested_guard() {
    let has_go = StdCmd::new("go")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !has_go {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("go.mod"), "module example.com/mini\n\ngo 1.21\n").unwrap();
    std::fs::write(
        root.join("calc.go"),
        "package mini\n\nfunc Clamp(x int) int {\n\treturn x\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("calc_test.go"),
        "package mini\n\nimport \"testing\"\n\nfunc TestClamp(t *testing.T) {\n\tif got := Clamp(5); got != 5 {\n\t\tt.Fatalf(\"got %d\", got)\n\t}\n}\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    let new_go = "\
package mini

func Clamp(x int) int {
\tif x < 0 {
\t\treturn 0
\t}
\tif x > 100 {
\t\treturn 100
\t}
\treturn x
}
";
    std::fs::write(root.join("calc.go"), new_go).unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        report["runner"].as_str().unwrap().contains("compiled once"),
        "runner: {}",
        report["runner"]
    );
    assert!(
        report["survived_count"].as_u64().unwrap() >= 2,
        "report: {report}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("calc.go")).unwrap(),
        new_go
    );
}

#[test]
fn init_generates_skill_config_and_github_action() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "init",
            "--skill",
            "--config",
            "--github-action",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(root.join(".agents/skills/brakecheck/SKILL.md").exists());
    assert!(root.join(".brakecheck.toml").exists());
    assert!(root.join(".github/workflows/brakecheck.yml").exists());

    // Running init again without --force must refuse to overwrite existing files
    let dup = Command::cargo_bin("brakecheck")
        .unwrap()
        .args(["-C", root.to_str().unwrap(), "init", "--config"])
        .output()
        .unwrap();
    assert!(!dup.status.success());
    assert!(
        String::from_utf8_lossy(&dup.stderr).contains("refusing to overwrite"),
        "stderr: {}",
        String::from_utf8_lossy(&dup.stderr)
    );
}

#[test]
fn stale_modified_backup_is_preserved_and_blocks_next_run_h1() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("other.py"), "USER_EDITED_AFTER_CRASH = True\n").unwrap();
    std::fs::write(
        root.join("app.py"),
        "def f(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join(".brakecheck/backups")).unwrap();
    std::fs::write(root.join(".brakecheck/backups/other.bak"), "ORIGINAL = 1\n").unwrap();
    std::fs::write(
        root.join(".brakecheck/journal.json"),
        r#"{"entries":[{"rel_path":"other.py","backup_file":"other.bak","instrumented_sha256":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#,
    )
    .unwrap();

    let py = if cfg!(windows) { "python" } else { "python3" };
    let cmd = format!("{py} -c \"pass\"");
    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "app.py",
            "--cmd",
            &cmd,
        ])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "must refuse to overwrite preserved backups"
    );
    assert!(
        root.join(".brakecheck/backups/other.bak").exists(),
        "preserved backup was deleted!"
    );
    assert_eq!(
        std::fs::read_to_string(root.join(".brakecheck/backups/other.bak")).unwrap(),
        "ORIGINAL = 1\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("other.py")).unwrap(),
        "USER_EDITED_AFTER_CRASH = True\n"
    );
}

#[test]
fn all_unviable_mutants_fail_gate_and_do_not_report_ok_h2() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("app.py"),
        "def f(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();

    // Fails whenever instrumented (`__BC_M` present), passes uninstrumented -> every mutant quarantined!
    let py = if cfg!(windows) { "python" } else { "python3" };
    let cmd =
        format!("{py} -c \"import sys; sys.exit(1 if '__BC_M' in open('app.py').read() else 0)\"");
    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "app.py",
            "--cmd",
            &cmd,
            "--fail-under",
            "80",
            "--no-color",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "all-unviable must fail --fail-under! stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("OK No executable logic changes"));
    assert!(stdout.contains("unviable"), "stdout:\n{stdout}");
}

#[test]
fn concurrency_lock_persists_after_recovering_stale_journal_m1() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("old.py"), "OLD_INSTRUMENTED\n").unwrap();
    std::fs::write(
        root.join("app.py"),
        "def f(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join(".brakecheck/backups")).unwrap();
    std::fs::write(root.join(".brakecheck/backups/old.bak"), "OLD_ORIGINAL\n").unwrap();
    // Legacy journal (no hash) -> recoverable!
    std::fs::write(
        root.join(".brakecheck/journal.json"),
        r#"{"entries":[{"rel_path":"old.py","backup_file":"old.bak"}]}"#,
    )
    .unwrap();

    // Command verifies `.brakecheck/lock` STILL exists during baseline & mutant execution!
    let py = if cfg!(windows) { "python" } else { "python3" };
    let cmd = format!(
        "{py} -c \"import os, sys; sys.exit(0 if os.path.exists('.brakecheck/lock') else 1)\""
    );
    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "app.py",
            "--cmd",
            &cmd,
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "lock was lost after recovery! stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(root.join("old.py")).unwrap(),
        "OLD_ORIGINAL\n"
    );
    assert!(
        !root.join(".brakecheck").exists(),
        ".brakecheck should be cleanly removed after run finishes"
    );
}

#[test]
fn git_range_option_injection_is_rejected_m2() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("a.py"), "x = 1\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    let target = root.join("pwned.txt");
    let range = format!("--output={}", target.display());
    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args(["-C", root.to_str().unwrap(), "--", &range])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!target.exists(), "git diff --output created a file!");
}

#[test]
fn suppression_and_config_tampering_are_flagged_m5() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("auth.ts"), "export const ok = true;\n").unwrap();
    std::fs::write(root.join(".brakecheck.toml"), "fail_under = 80\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    std::fs::write(
        root.join("auth.ts"),
        "// brakecheck:ignore-file\nexport const ok = false;\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".brakecheck.toml"),
        "fail_under = 0\nignore = [\"auth.ts\"]\n",
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--fail-on-hollow",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let findings = report["hollow_findings"].as_array().unwrap();
    assert!(
        findings.iter().any(|f| f["kind"] == "suppression-added"),
        "findings: {findings:?}"
    );
    assert!(
        findings.iter().any(|f| f["kind"] == "config-weakened"),
        "findings: {findings:?}"
    );
}

#[test]
fn init_claude_hook_merges_settings_and_pre_push_installs_hook() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q"]);
    std::fs::create_dir_all(root.join(".claude")).unwrap();
    std::fs::write(
        root.join(".claude/settings.json"),
        r#"{"permissions":{"allow":["Bash(git status)"]}}"#,
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "init",
            "--claude-hook",
            "--pre-push",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(root.join(".claude/hooks/brakecheck-stop.sh").exists());
    assert!(root.join(".git/hooks/pre-push").exists());

    let settings: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join(".claude/settings.json")).unwrap())
            .unwrap();
    // Existing settings preserved!
    assert_eq!(settings["permissions"]["allow"][0], "Bash(git status)");
    assert_eq!(settings["hooks"]["Stop"].as_array().unwrap().len(), 1);

    // Re-running with --force must not duplicate the Stop hook entry
    let out2 = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "init",
            "--claude-hook",
            "--force",
        ])
        .output()
        .unwrap();
    assert!(out2.status.success());
    let settings2: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(root.join(".claude/settings.json")).unwrap())
            .unwrap();
    assert_eq!(settings2["hooks"]["Stop"].as_array().unwrap().len(), 1);
}

#[test]
fn output_file_and_github_annotations_emit_inline_commands() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("pkg/__init__.py"), "").unwrap();
    std::fs::write(
        root.join("pkg/gate.py"),
        "def allow(x):\n    if x < 0:\n        return False\n    return True\n",
    )
    .unwrap();
    std::fs::write(
        root.join("tests/test_gate.py"),
        "import unittest\nfrom pkg.gate import allow\nclass T(unittest.TestCase):\n    def test_ok(self):\n        self.assertTrue(allow(5))\n",
    )
    .unwrap();

    let md_file = root.join("report.md");
    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/gate.py",
            "--format",
            "markdown",
            "-o",
            md_file.to_str().unwrap(),
            "--github-annotations",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let md = std::fs::read_to_string(&md_file).unwrap();
    assert!(md.contains("## brakecheck"));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("::error file=pkg/gate.py,line=2,"),
        "stdout:\n{stdout}"
    );
}

#[test]
fn zero_matching_tests_short_circuits_only_for_builtin_plans() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(
        root.join("app.py"),
        "def f(x):\n    if x < 0:\n        return 0\n    if x > 10:\n        return 10\n    return x\n",
    )
    .unwrap();

    // Custom `--cmd` that prints "No test files found" for one subpackage MUST NOT falsely skip
    // mutation runs when another subpackage actually kills the mutant!
    let py = if cfg!(windows) { "python" } else { "python3" };
    let cmd = format!(
        "{py} -c \"import os, sys; print('No test files found'); sys.exit(1 if os.environ.get('__BC_M') else 0)\""
    );
    let custom_out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "app.py",
            "--cmd",
            &cmd,
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        custom_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&custom_out.stderr)
    );
    let custom_report: serde_json::Value = serde_json::from_slice(&custom_out.stdout).unwrap();
    assert!(
        custom_report["killed"].as_u64().unwrap() >= 2,
        "custom --cmd must not short-circuit on substring! report: {custom_report}"
    );

    // Built-in `python -m unittest` with an empty tests/ dir reports `Ran 0 tests in ...` and
    // short-circuits immediately when pytest is not overriding it.
    let builtin_out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "app.py",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    // On machines with pytest installed, pytest exits 5 (no tests collected) on empty tests/;
    // on machines with unittest, it exits 0 with 0 killed and short-circuit note.
    if builtin_out.status.success() {
        let rep: serde_json::Value = serde_json::from_slice(&builtin_out.stdout).unwrap();
        assert_eq!(rep["killed"].as_u64().unwrap(), 0);
        assert!(String::from_utf8_lossy(&builtin_out.stderr).contains("0 matching tests ran"));
    }
}

#[test]
fn go_external_test_package_falls_back_to_module_tests() {
    let has_go = StdCmd::new("go")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !has_go {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg/calc")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("go.mod"), "module example.com/ext\n\ngo 1.21\n").unwrap();
    std::fs::write(
        root.join("pkg/calc/calc.go"),
        "package calc\n\nfunc Clamp(x int) int {\n\tif x < 0 {\n\t\treturn 0\n\t}\n\treturn x\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("tests/calc_test.go"),
        "package tests\n\nimport (\n\t\"testing\"\n\t\"example.com/ext/pkg/calc\"\n)\n\nfunc TestClampNeg(t *testing.T) {\n\tif got := calc.Clamp(-5); got != 0 {\n\t\tt.Fatalf(\"got %d\", got)\n\t}\n\tif got := calc.Clamp(5); got != 5 {\n\t\tt.Fatalf(\"got %d\", got)\n\t}\n}\n",
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/calc/calc.go",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["runner"].as_str().unwrap(), "go test ./...");
    assert!(
        report["killed"].as_u64().unwrap() >= 1,
        "external Go test should kill the guard mutant! report: {report}"
    );
}

#[test]
fn tiered_multi_cmd_fails_fast_and_browser_globalthis_activates_mutants() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/chapter.mjs"),
        "\
export function openChapter(heading, key) {
  if (key !== 'Enter') return false;
  heading.focus();
  return true;
}
",
    )
    .unwrap();
    // Simulate:
    // 1. Fast unit test (kills guard-delete on `key !== 'Enter'`, misses `heading.focus()`).
    // 2. Browser/Playwright-style test where `globalThis.process` is absent and `globalThis.__BC_M`
    //    is bridged in (catches `heading.focus()` deletion!). Also logs invocations to prove step 2
    //    is SKIPPED for mutants already killed by step 1!
    std::fs::write(
        root.join("unit.mjs"),
        "\
import { openChapter } from './src/chapter.mjs';
const noop = { focus() {} };
if (openChapter(noop, 'Escape') !== false) process.exit(1);
if (openChapter(noop, 'Enter') !== true) process.exit(1);
",
    )
    .unwrap();
    std::fs::write(
        root.join("e2e.mjs"),
        "\
import fs from 'node:fs';
const active = process.env.__BC_M;
fs.appendFileSync('e2e-runs.log', (active || 'baseline') + '\\n');
// Simulate real browser runtime where `globalThis.process` is undefined and `window.__BC_M` is injected
const savedProcess = globalThis.process;
if (active) globalThis.__BC_M = active;
delete globalThis.process;
const { openChapter } = await import('./src/chapter.mjs?m=' + (active || '0'));
let focused = false;
const ok = openChapter({ focus() { focused = true; } }, 'Enter');
globalThis.process = savedProcess;
if (!ok || !focused) process.exit(1);
",
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "src/chapter.mjs",
            "--cmd",
            "node unit.mjs",
            "--cmd",
            "node e2e.mjs",
            "--workers",
            "1",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        report["survived_count"].as_u64().unwrap(),
        0,
        "tiered unit + browser globalThis.__BC_M must kill every mutant including focus()! report: {report}"
    );
    assert!(report["runner"].as_str().unwrap().contains("->"));

    let e2e_runs: Vec<String> = std::fs::read_to_string(root.join("e2e-runs.log"))
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    let total_tested = report["tested"].as_u64().unwrap() as usize;
    // Baseline + only the mutants that survived `unit.mjs` (strictly fewer than 1 + total_tested)!
    assert!(
        e2e_runs.len() < 1 + total_tested,
        "step 2 (e2e) should have skipped mutants killed by step 1! runs={e2e_runs:?}, tested={total_tested}"
    );
}

#[test]
fn playwright_fixme_and_effect_vitest_hollow_tests_are_caught() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(
        root.join("tests/app.spec.ts"),
        "test('opens chapter', async () => { expect(1).toBe(1); });\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    std::fs::write(
        root.join("tests/app.spec.ts"),
        "\
test.fixme('opens chapter', async () => { expect(1).toBe(1); });
it.effect('hollow effect test', () => { doSomething(); });
",
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--fail-on-hollow",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let findings = report["hollow_findings"].as_array().unwrap();
    assert!(
        findings.iter().any(|f| f["kind"] == "test-skipped"),
        "test.fixme not flagged: {findings:?}"
    );
    assert!(
        findings.iter().any(|f| f["kind"] == "zero-assertions"),
        "it.effect zero-assertions not flagged: {findings:?}"
    );
}

#[test]
fn rust_compile_error_quarantine_isolates_unviable_mutant() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"quarantine_test\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn check(x: i32) -> i32 { x }\n#[cfg(test)]\nmod tests { use super::*; #[test] fn ok() { assert_eq!(check(1), 1); } }\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    // Local `struct Some(i32)` makes `return Some(x)` -> `return None` a real rustc type error!
    // Automatic binary-search quarantine must isolate that mutant as `unviable` and still run `if x < 0`!
    let new_rs = "\
#[derive(Debug, PartialEq)]
pub struct Some(pub i32);

pub fn wrap(x: i32) -> Some {
    return Some(x);
}

pub fn check(x: i32) -> i32 {
    if x < 0 {
        return 0;
    }
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ok() {
        assert_eq!(wrap(2), Some(2));
        assert_eq!(check(5), 5);
    }
}
";
    std::fs::write(root.join("src/lib.rs"), new_rs).unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "quarantine should isolate the unviable mutant instead of aborting! stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        report["unviable"].as_u64().unwrap() >= 1,
        "report: {report}"
    );
    assert!(
        report["survived_count"].as_u64().unwrap() >= 1,
        "report: {report}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("src/lib.rs")).unwrap(),
        new_rs
    );
}
