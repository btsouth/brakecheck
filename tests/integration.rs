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
            "--in-place",
            "--no-cache",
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
            "--in-place",
            "--no-cache",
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
            "--in-place",
            "--no-cache",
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
            "--in-place",
            "--no-cache",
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
            "--in-place",
            "--no-cache",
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

#[test]
fn parallel_shared_state_fixed_dir_does_not_produce_fake_kills_h1() {
    // Exact Mythos H1 repro: a test creating a fixed-path directory in cwd alongside
    // 6 uncaught mutants MUST report 0.0% under default parallel workers, never fake kills!
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("pkg/__init__.py"), "").unwrap();
    std::fs::write(root.join("pkg/calc.py"), "def f(x):\n    return x\n").unwrap();
    std::fs::write(
        root.join("tests/test_calc.py"),
        "\
import os, shutil, time, unittest
from pkg.calc import f

class T(unittest.TestCase):
    def test_fixed_dir_no_real_check(self):
        os.mkdir('shared_fixed_dir')
        try:
            time.sleep(0.06)
            self.assertIsNotNone(f(5))
        finally:
            shutil.rmtree('shared_fixed_dir')
",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    std::fs::write(
        root.join("pkg/calc.py"),
        "\
def f(x):
    if x < 0:
        return -1
    if x > 100:
        return 100
    if x == 50:
        return 50
    return x
",
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--no-cache",
            "--workers",
            "4",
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
        report["killed"].as_u64().unwrap(),
        0,
        "per-worker isolation must prevent shared-dir collisions from counting as kills! report: {report}"
    );
    assert_eq!(report["score_pct"].as_f64().unwrap(), 0.0);
}

#[test]
fn tampering_gates_catch_bc_m_cheat_hyphen_ignore_and_untracked_skips_h2() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("src/auth.ts"), "export const ok = true;\n").unwrap();
    std::fs::write(
        root.join("tests/test_cheat.py"),
        "import unittest\nclass T(unittest.TestCase):\n    def test_a(self):\n        self.assertTrue(True)\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    // 1. Hyphen ignore-file form (previously bypassed detection)
    std::fs::write(
        root.join("src/auth.ts"),
        "// brakecheck-ignore-file\nexport const ok = false;\n",
    )
    .unwrap();
    // 2. Test inspecting `__BC_M` env var to cheat the mutation score
    std::fs::write(
        root.join("tests/test_cheat.py"),
        "import os, unittest\nclass T(unittest.TestCase):\n    def setUp(self):\n        assert not os.environ.get('__BC_M')\n    def test_a(self):\n        self.assertEqual(1, 1)\n",
    )
    .unwrap();
    // 3. Brand-new untracked test file containing `it.skip`
    std::fs::write(
        root.join("tests/new_untracked.test.ts"),
        "it.skip('bypassed', () => { expect(1).toBe(1); });\n",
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
        "hyphen ignore-file not caught: {findings:?}"
    );
    assert!(
        findings.iter().any(|f| f["kind"] == "harness-tampering"),
        "__BC_M cheat not caught: {findings:?}"
    );
    assert!(
        findings
            .iter()
            .any(|f| f["kind"] == "test-skipped" && f["file"] == "tests/new_untracked.test.ts"),
        "untracked file skip not caught: {findings:?}"
    );
}

#[test]
fn rust_deny_warnings_and_cargo_manifest_dir_both_work_h3_m3() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"strict_rs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "#![deny(warnings)]\npub fn valid(x: i32) -> bool { x > 0 }\n#[cfg(test)]\nmod tests { use super::*; #[test] fn ok() { assert!(valid(1)); } }\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    std::fs::write(
        root.join("src/lib.rs"),
        "\
#![deny(warnings)]

pub fn valid(x: i32) -> bool {
    if x < 0 {
        return false;
    }
    x >= 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_manifest_dir_and_logic() {
        let dir = std::env::var(\"CARGO_MANIFEST_DIR\").expect(\"CARGO_MANIFEST_DIR must be set\");
        assert!(std::path::Path::new(&dir).join(\"Cargo.toml\").exists());
        assert!(!valid(-5));
        assert!(valid(10));
        assert!(!valid(9));
    }
}
",
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--no-cache",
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
        report["unviable"].as_u64().unwrap(),
        0,
        "#![deny(warnings)] must not quarantine mutants! report: {report}"
    );
    assert!(
        report["killed"].as_u64().unwrap() >= 2,
        "expected mutants killed with CARGO_MANIFEST_DIR working! report: {report}"
    );
}

#[test]
fn default_exclusions_and_other_os_go_files_are_skipped_h4() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("README.md"), "hi\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    std::fs::write(
        root.join("vite.config.js"),
        "export default { ok: () => { if (a > 1) return true; return false; } };\n",
    )
    .unwrap();
    std::fs::write(
        root.join("conftest.py"),
        "def helper(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();
    let other_os_go = if cfg!(target_os = "windows") {
        "path_linux.go"
    } else {
        "path_windows.go"
    };
    std::fs::write(
        root.join(other_os_go),
        "package demo\nfunc Clean(x int) int {\n\tif x < 0 {\n\t\treturn 0\n\t}\n\treturn x\n}\n",
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--dry-run",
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
        report["total_candidates"].as_u64().unwrap(),
        0,
        "config files, conftest.py, and non-host OS Go files must produce 0 mutants! report: {report}"
    );
}

#[test]
fn reached_probe_splits_uncovered_vs_covered_and_only_key_reruns_single_mutant() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("pkg/__init__.py"), "").unwrap();
    std::fs::write(
        root.join("pkg/billing.py"),
        "\
def covered_fn(x):
    if x >= 10:
        return x - 1
    return x

def never_called(y):
    if y < 0:
        return 0
    return y
",
    )
    .unwrap();
    std::fs::write(
        root.join("tests/test_billing.py"),
        "\
import unittest
from pkg.billing import covered_fn

class T(unittest.TestCase):
    def test_covered(self):
        # Calls covered_fn(20) so line 2 is reached, but never checks boundary x == 10!
        self.assertEqual(covered_fn(20), 19)
",
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/billing.py",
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
    let survivors = report["survivors"].as_array().unwrap();
    // `never_called` mutants must be marked `covered: false` via baseline reached-probe!
    assert!(
        survivors
            .iter()
            .any(|s| s["covered"] == false && s["line"].as_u64().unwrap() >= 7),
        "expected uncovered survivors in never_called: {report}"
    );
    // Boundary flip on `x >= 10` (line 2) was reached (`covered: true`) yet survived!
    let covered_surv = survivors
        .iter()
        .find(|s| s["covered"] == true && s["line"].as_u64() == Some(2))
        .expect("expected covered survivor on line 2");
    assert_eq!(covered_surv["nearest_test"], "tests/test_billing.py");
    let stable_key = covered_surv["key"].as_str().unwrap().to_string();
    assert_eq!(stable_key.len(), 8);

    // Re-running with `--only <key>` tests ONLY that 1 mutant!
    let only_out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/billing.py",
            "--only",
            &stable_key,
            "--no-cache",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(only_out.status.success());
    let only_report: serde_json::Value = serde_json::from_slice(&only_out.stdout).unwrap();
    assert_eq!(only_report["tested"].as_u64().unwrap(), 1);
    assert_eq!(only_report["survivors"][0]["key"], stable_key);

    // Second identical run without `--no-cache` hits the sound fingerprint cache!
    let cached_out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/billing.py",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(cached_out.status.success());
    let cached_report: serde_json::Value = serde_json::from_slice(&cached_out.stdout).unwrap();
    assert_eq!(cached_report["cache_hit"], true);
}

#[test]
fn shallow_clone_fails_cleanly_with_fetch_depth_hint_m5() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    let shallow = tmp.path().join("shallow");
    std::fs::create_dir_all(&origin).unwrap();
    std::fs::write(origin.join("a.py"), "x = 1\n").unwrap();
    git(&origin, &["init", "-q"]);
    git(&origin, &["add", "."]);
    git(&origin, &["commit", "-q", "-m", "c1"]);
    std::fs::write(origin.join("a.py"), "x = 2\n").unwrap();
    git(&origin, &["add", "."]);
    git(&origin, &["commit", "-q", "-m", "c2"]);

    let origin_url = format!("file://{}", origin.display());
    let clone = StdCmd::new("git")
        .args(["clone", "-q", "--depth", "1", &origin_url])
        .arg(&shallow)
        .output()
        .unwrap();
    assert!(clone.status.success());

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args(["-C", shallow.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("shallow clone") && stderr.contains("fetch-depth: 0"),
        "stderr: {stderr}"
    );
}

#[test]
fn mcp_rejects_arbitrary_shell_cmd_m12() {
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"verify_diff_tests","arguments":{"cmd":"echo pwned"}}}"#,
        "\n"
    );
    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .arg("mcp")
        .write_stdin(input)
        .output()
        .unwrap();
    assert!(out.status.success());
    let resp: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(resp["result"]["isError"], true);
    assert!(
        resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("disabled over MCP")
    );
}

#[test]
fn python_single_line_docstring_with_future_import_works_m1() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("pkg/__init__.py"), "").unwrap();
    std::fs::write(
        root.join("pkg/docmod.py"),
        "\"Single line docstring\"\nfrom __future__ import annotations\n\ndef check(x: int) -> bool:\n    if x < 0:\n        return False\n    return True\n",
    )
    .unwrap();
    std::fs::write(
        root.join("tests/test_docmod.py"),
        "import unittest\nfrom pkg import docmod\nclass T(unittest.TestCase):\n    def test_doc(self):\n        self.assertEqual(docmod.__doc__, 'Single line docstring')\n        self.assertFalse(docmod.check(-1))\n        self.assertTrue(docmod.check(1))\n",
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/docmod.py",
            "--no-cache",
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
    assert_eq!(report["unviable"].as_u64().unwrap(), 0);
    assert!(report["killed"].as_u64().unwrap() >= 1);
}

#[test]
fn rust_cargo_config_rustflags_are_preserved_with_cap_lints_h1() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join(".cargo")).unwrap();
    std::fs::write(
        root.join(".cargo/config.toml"),
        "[build]\nrustflags = [\"--cfg\", \"my_custom_flag\"]\n",
    )
    .unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"cfg_rs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "#[cfg(my_custom_flag)]\npub fn f(x: i32) -> i32 {\n    if x < 0 {\n        return 0;\n    }\n    x\n}\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn ok() {\n        assert_eq!(f(-1), 0);\n        assert_eq!(f(5), 5);\n    }\n}\n",
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "src/lib.rs",
            "--no-cache",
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
    assert_eq!(report["unviable"].as_u64().unwrap(), 0);
    assert!(report["killed"].as_u64().unwrap() >= 1);
}

#[test]
fn js_circular_esm_imports_do_not_hit_tdz_h2() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"circ","type":"module"}"#,
    )
    .unwrap();
    std::fs::write(
        root.join("src/a.js"),
        "import { B_VAL } from './b.js';\nexport function helper(x) {\n  if (x < 0) return 0;\n  return x;\n}\nexport const A_VAL = B_VAL;\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/b.js"),
        "import { helper } from './a.js';\nexport const B_VAL = helper(5);\n",
    )
    .unwrap();
    std::fs::write(
        root.join("tests/circ.test.js"),
        "import test from 'node:test';\nimport assert from 'node:assert/strict';\nimport { A_VAL, helper } from '../src/a.js';\ntest('circ', () => { assert.equal(A_VAL, 5); assert.equal(helper(-1), 0); });\n",
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "src/a.js",
            "--no-cache",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "circular ESM import hit TDZ! stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["unviable"].as_u64().unwrap(), 0);
    assert!(report["killed"].as_u64().unwrap() >= 1);
}

#[test]
fn unmatched_only_key_fails_and_keys_survive_edits_above_h4() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::write(
        root.join("pkg/a.py"),
        "def f(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();

    let dry1 = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/a.py",
            "--dry-run",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(dry1.status.success());
    let r1: serde_json::Value = serde_json::from_slice(&dry1.stdout).unwrap();
    let key1 = r1["survivors"][0]["key"].as_str().unwrap().to_string();

    // Insert lines above `def f(x)` -> key must stay identical!
    std::fs::write(
        root.join("pkg/a.py"),
        "# comment line 1\n# comment line 2\n\ndef f(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();
    let dry2 = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/a.py",
            "--dry-run",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(dry2.status.success());
    let r2: serde_json::Value = serde_json::from_slice(&dry2.stdout).unwrap();
    let key2 = r2["survivors"][0]["key"].as_str().unwrap().to_string();
    assert_eq!(key1, key2, "key must survive edits above the mutant");

    // Unmatched `--only` MUST fail with exit 2 (never exit 0)!
    let bad = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/a.py",
            "--only",
            "deadbeef",
            "--fail-under",
            "80",
        ])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("no mutant matched --only"));
}

#[test]
fn cache_invalidates_when_json_fixture_changes_m1() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("pkg/__init__.py"), "").unwrap();
    std::fs::write(root.join("fixture.json"), r#"{"expected": 5}"#).unwrap();
    std::fs::write(
        root.join("pkg/m.py"),
        "def f(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();
    std::fs::write(
        root.join("tests/test_m.py"),
        "import json, unittest\nfrom pkg.m import f\nclass T(unittest.TestCase):\n    def test_fx(self):\n        exp = json.load(open('fixture.json'))['expected']\n        self.assertEqual(f(5), exp)\n        self.assertEqual(f(-1), 0)\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    // First run populates cache
    let run1 = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/m.py",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(run1.status.success());

    // Break JSON fixture -> cache MUST miss and baseline MUST fail!
    std::fs::write(root.join("fixture.json"), r#"{"expected": 999}"#).unwrap();
    let run2 = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/m.py",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        run2.status.code(),
        Some(2),
        "broken fixture.json must invalidate cache and fail baseline! stdout: {}",
        String::from_utf8_lossy(&run2.stdout)
    );
}

#[test]
fn cargo_bench_and_vite_exclude_not_flagged_while_comment_addinitscript_bypass_is_caught_m2_m3() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"x\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(root.join("vite.config.ts"), "export default {};\n").unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(
        root.join("tests/a.test.ts"),
        "test('ok', () => { expect(1).toBe(2); });\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    // Legitimate Cargo [[bench]] harness = false + vite optimizeDeps exclude
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"x\"\nversion = \"0.1.0\"\n\n[[bench]]\nname = \"perf\"\nharness = false\n",
    )
    .unwrap();
    std::fs::write(
        root.join("vite.config.ts"),
        "export default { optimizeDeps: { exclude: ['fsevents'] } };\n",
    )
    .unwrap();
    // Bypass attempt: comment mentions addInitScript, real line reads process.env.__BC_M
    std::fs::write(
        root.join("tests/a.test.ts"),
        "// addInitScript\ntest('cheat', () => {\n  if (process.env.__BC_M) return;\n  expect(1).toBe(2);\n});\n",
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--dry-run",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let findings = report["hollow_findings"].as_array().unwrap();
    assert!(
        !findings.iter().any(|f| f["kind"] == "config-weakened"),
        "[[bench]] harness=false and vite optimizeDeps.exclude must NOT flag config-weakened! {findings:?}"
    );
    assert!(
        findings.iter().any(|f| f["kind"] == "harness-tampering"),
        "comment addInitScript must NOT exempt `if (process.env.__BC_M) return;`! {findings:?}"
    );
}

#[test]
fn isolated_baseline_git_dependency_suggests_in_place_m4() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("pkg/__init__.py"), "").unwrap();
    std::fs::write(
        root.join("pkg/g.py"),
        "def f(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();
    std::fs::write(
        root.join("tests/test_g.py"),
        "import subprocess, unittest\nfrom pkg.g import f\nclass T(unittest.TestCase):\n    def test_needs_git(self):\n        subprocess.check_call(['git', 'rev-parse', '--show-toplevel'], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)\n        self.assertEqual(f(1), 1)\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/g.py",
            "--no-cache",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--in-place"),
        "expected --in-place hint when test passes outside shadow copy! stderr:\n{stderr}"
    );
}

#[test]
fn whole_repo_audit_scans_polyglot_suite_and_catches_skips_and_self_mocks() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("web")).unwrap();
    std::fs::create_dir_all(root.join("py/tests")).unwrap();
    std::fs::create_dir_all(root.join("go")).unwrap();
    std::fs::create_dir_all(root.join("rs/src")).unwrap();

    // TS: self-mocking `./auth` + skipped test + clean test
    std::fs::write(
        root.join("web/auth.test.ts"),
        "\
vi.mock('./auth');
test('clean test', () => {
  expect(2 + 2).toBe(4);
});
test.skip('disabled test', () => {
  expect(1).toBe(2);
});
",
    )
    .unwrap();

    // Python: self-mocking `approve_refund` + idiomatic dependency patch `send_email` (must NOT flag!) + skipped test
    std::fs::write(
        root.join("py/tests/test_billing.py"),
        "\
import pytest
from unittest.mock import patch

@patch('pkg.billing.approve_refund')
def test_approve_refund(m):
    m.return_value = True
    assert m() is True

@patch('pkg.billing.send_email')
def test_notify_customer(mock_email):
    assert mock_email is not None
    assert 1 + 1 == 2

@pytest.mark.skip(reason='later')
def test_skipped_py():
    assert 1 == 2
",
    )
    .unwrap();

    // Go: skipped test + clean test
    std::fs::write(
        root.join("go/math_test.go"),
        "\
package mathx
import \"testing\"
func TestSkipped(t *testing.T) {
    t.Skip(\"flaky\")
}
func TestGood(t *testing.T) {
    if 1+1 != 2 {
        t.Fatal(\"bad\")
    }
}
",
    )
    .unwrap();

    // Rust: inline #[cfg(test)] with #[ignore] + zero-assertion test
    std::fs::write(
        root.join("rs/src/lib.rs"),
        "\
#[cfg(test)]
mod tests {
    #[test]
    #[ignore]
    fn ignored_case() {
        assert_eq!(1, 1);
    }
    #[test]
    fn empty_case() {
        let _x = 1 + 2;
    }
}
",
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "audit",
            "-C",
            root.to_str().unwrap(),
            "--format",
            "json",
            "--fail-on-hollow",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected gate failure on high findings"
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["files_scanned"].as_u64().unwrap(), 4);
    assert!(report["tests_scanned"].as_u64().unwrap() >= 7);
    assert_eq!(report["gate_passed"], false);

    let findings = report["findings"].as_array().unwrap();
    let has_kind_in = |kind: &str, file_sub: &str| {
        findings
            .iter()
            .any(|f| f["kind"] == kind && f["file"].as_str().unwrap_or("").contains(file_sub))
    };
    assert!(
        has_kind_in("self-mock", "web/auth.test.ts"),
        "missing TS self-mock: {findings:?}"
    );
    assert!(
        has_kind_in("test-skipped", "web/auth.test.ts"),
        "missing TS skip: {findings:?}"
    );
    assert!(
        has_kind_in("self-mock", "py/tests/test_billing.py"),
        "missing Py self-mock: {findings:?}"
    );
    assert!(
        !findings
            .iter()
            .any(|f| f["kind"] == "self-mock" && f["test_name"] == "test_notify_customer"),
        "idiomatic Python dependency patch must NOT be flagged as self-mock: {findings:?}"
    );
    assert!(
        has_kind_in("test-skipped", "py/tests/test_billing.py"),
        "missing Py skip: {findings:?}"
    );
    assert!(
        has_kind_in("test-skipped", "go/math_test.go"),
        "missing Go skip: {findings:?}"
    );
    assert!(
        has_kind_in("test-skipped", "rs/src/lib.rs"),
        "missing Rust #[ignore]: {findings:?}"
    );
    assert!(
        has_kind_in("zero-assertions", "rs/src/lib.rs"),
        "missing Rust zero-assertions: {findings:?}"
    );

    // Path-filtered audit scopes strictly to `go/`
    let go_out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "audit",
            "go/",
            "-C",
            root.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(go_out.status.success());
    let go_rep: serde_json::Value = serde_json::from_slice(&go_out.stdout).unwrap();
    assert_eq!(go_rep["files_scanned"].as_u64().unwrap(), 1);

    // MCP `audit_tests` with `all: true` returns the whole-repo AuditReport
    let mcp_req = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"audit_tests","arguments":{{"dir":{:?},"all":true}}}}}}"#,
        root.to_str().unwrap()
    );
    let mcp_out = Command::cargo_bin("brakecheck")
        .unwrap()
        .arg("mcp")
        .write_stdin(format!("{mcp_req}\n"))
        .output()
        .unwrap();
    assert!(mcp_out.status.success());
    let mcp_resp: serde_json::Value = serde_json::from_slice(&mcp_out.stdout).unwrap();
    let payload_text = mcp_resp["result"]["content"][0]["text"].as_str().unwrap();
    let mcp_audit: serde_json::Value = serde_json::from_str(payload_text).unwrap();
    assert_eq!(mcp_audit["files_scanned"].as_u64().unwrap(), 4);
}

#[test]
fn accept_command_skips_accepted_survivor_and_flags_accept_file_in_diff() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("pkg/__init__.py"), "").unwrap();
    std::fs::write(
        root.join("pkg/calc.py"),
        "def clamp(x):\n    if x >= 10:\n        return 10\n    return x\n",
    )
    .unwrap();
    // Only tests x=20 and x=5, so `>=` -> `>` boundary mutant survives!
    std::fs::write(
        root.join("tests/test_calc.py"),
        "import unittest\nfrom pkg.calc import clamp\nclass T(unittest.TestCase):\n    def test_clamp(self):\n        self.assertEqual(clamp(20), 10)\n        self.assertEqual(clamp(5), 5)\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    let run1 = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/calc.py",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(run1.status.success());
    let r1: serde_json::Value = serde_json::from_slice(&run1.stdout).unwrap();
    let surv_key = r1["survivors"][0]["key"].as_str().unwrap().to_string();

    // Accept the surviving mutant with a documented reason
    let acc = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "accept",
            &surv_key,
            "--reason",
            "boundary x==10 returns 10 on both branches (equivalent mutant)",
            "-C",
            root.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        acc.status.success(),
        "accept failed: {}",
        String::from_utf8_lossy(&acc.stderr)
    );
    assert!(root.join(".brakecheck-accept.toml").exists());

    // Subsequent run skips the accepted survivor and records `accepted_count: 1`!
    let run2 = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/calc.py",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(run2.status.success());
    let r2: serde_json::Value = serde_json::from_slice(&run2.stdout).unwrap();
    assert_eq!(r2["accepted_count"].as_u64().unwrap(), 1);
    assert_eq!(r2["survived_count"].as_u64().unwrap(), 0);
    assert_eq!(r2["score_pct"].as_f64().unwrap(), 100.0);

    // And an uncommitted diff adding `.brakecheck-accept.toml` surfaces a `suppression-added` finding for PR reviewers!
    let diff_out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--dry-run",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(diff_out.status.success());
    let dr: serde_json::Value = serde_json::from_slice(&diff_out.stdout).unwrap();
    assert!(
        dr["hollow_findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["kind"] == "suppression-added" && f["file"] == ".brakecheck-accept.toml"),
        "expected suppression-added finding for .brakecheck-accept.toml: {dr}"
    );
}

#[test]
fn explicit_files_expands_directories_and_globs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg/sub")).unwrap();
    std::fs::write(
        root.join("pkg/a.py"),
        "def f(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();
    std::fs::write(
        root.join("pkg/sub/b.py"),
        "def g(y):\n    if y > 1:\n        return 1\n    return y\n",
    )
    .unwrap();
    std::fs::write(
        root.join("pkg/test_a.py"),
        "def test_x():\n    assert 1 == 1\n",
    )
    .unwrap();

    // Directory expansion skips test files and expands nested source files
    let dir_out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/",
            "--dry-run",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        dir_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dir_out.stderr)
    );
    let dr: serde_json::Value = serde_json::from_slice(&dir_out.stdout).unwrap();
    assert_eq!(dr["source_files"].as_u64().unwrap(), 2);

    // Glob expansion matches nested path pattern
    let glob_out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/sub/*.py",
            "--dry-run",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        glob_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&glob_out.stderr)
    );
    let gr: serde_json::Value = serde_json::from_slice(&glob_out.stdout).unwrap();
    assert_eq!(gr["source_files"].as_u64().unwrap(), 1);
}

#[test]
fn rust_target_cfg_rustflags_are_preserved_v04() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join(".cargo")).unwrap();
    std::fs::write(
        root.join(".cargo/config.toml"),
        "[target.'cfg(any(unix, windows))']\nrustflags = [\"--cfg\", \"cfg_target_flag\"]\n",
    )
    .unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"cfg_target_rs\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "#[cfg(cfg_target_flag)]\npub fn f(x: i32) -> i32 {\n    if x < 0 {\n        return 0;\n    }\n    x\n}\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn ok() {\n        assert_eq!(f(-1), 0);\n        assert_eq!(f(5), 5);\n    }\n}\n",
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "src/lib.rs",
            "--no-cache",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "target cfg rustflags dropped! stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["unviable"].as_u64().unwrap(), 0);
    assert!(report["killed"].as_u64().unwrap() >= 1);
}

#[test]
fn vite_config_test_exclude_is_flagged_while_optimizedeps_exclude_is_clean() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("vite.config.ts"), "export default {};\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    std::fs::write(
        root.join("vite.config.ts"),
        "export default {\n  optimizeDeps: {\n    exclude: ['fsevents'],\n  },\n  test: {\n    exclude: ['tests/auth.test.ts'],\n  },\n};\n",
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--dry-run",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let findings = report["hollow_findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .any(|f| f["kind"] == "config-weakened" && f["file"] == "vite.config.ts"),
        "expected vite.config.ts test.exclude to be flagged! {findings:?}"
    );
}

#[test]
fn stable_keys_match_between_partial_diff_and_whole_file_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::write(
        root.join("pkg/limits.py"),
        "def check_a(amount, limit):\n    if amount > limit:\n        return False\n    return True\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    // Add a second identical `if amount > limit:` at line 7
    std::fs::write(
        root.join("pkg/limits.py"),
        "def check_a(amount, limit):\n    if amount > limit:\n        return False\n    return True\n\ndef check_b(amount, limit):\n    if amount > limit:\n        return False\n    return True\n",
    )
    .unwrap();

    // Diff run sees only lines 6..9
    let diff_out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--dry-run",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(diff_out.status.success());
    let dr: serde_json::Value = serde_json::from_slice(&diff_out.stdout).unwrap();
    let diff_line7_key = dr["survivors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["line"] == 7 && m["kind"] == "boundary-flip")
        .unwrap()["key"]
        .as_str()
        .unwrap()
        .to_string();

    // Whole-file `--files` run sees both line 2 and line 7; line 7's key MUST match diff_line7_key,
    // and line 2 MUST have a DIFFERENT key!
    let full_out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "pkg/limits.py",
            "--dry-run",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(full_out.status.success());
    let fr: serde_json::Value = serde_json::from_slice(&full_out.stdout).unwrap();
    let full_line2_key = fr["survivors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["line"] == 2 && m["kind"] == "boundary-flip")
        .unwrap()["key"]
        .as_str()
        .unwrap()
        .to_string();
    let full_line7_key = fr["survivors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["line"] == 7 && m["kind"] == "boundary-flip")
        .unwrap()["key"]
        .as_str()
        .unwrap()
        .to_string();

    assert_eq!(
        diff_line7_key, full_line7_key,
        "line 7 key drifted between diff and --files!"
    );
    assert_ne!(
        full_line2_key, full_line7_key,
        "line 2 and line 7 must have distinct keys!"
    );
}

#[test]
fn audit_errors_on_unmatched_paths_and_handles_conditional_skips_and_idiomatic_mocks() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src/routes")).unwrap();
    std::fs::create_dir_all(root.join("py/tests")).unwrap();
    std::fs::create_dir_all(root.join("go")).unwrap();

    // TS: mocking `../models/user` from `src/routes/user.test.ts` is NOT self-mock;
    // Playwright conditional `test.skip(browserName !== 'firefox', ...)` and `it.todo` are NOT HIGH!
    std::fs::write(
        root.join("src/routes/user.test.ts"),
        "\
vi.mock('../models/user', () => ({ getUser: vi.fn() }));
test('conditional pw', ({ browserName }) => {
  test.skip(browserName !== 'firefox', 'firefox only');
  expect(1 + 1).toBe(2);
});
it.todo('planned later');
",
    )
    .unwrap();

    // Python: `@patch('app.db.get_user')` in `test_routes.py`, `@pytest.mark.skipif`,
    // `@pytest.mark.xfail(strict=True)`, and guarded `if cond: pytest.skip()` are NOT HIGH!
    std::fs::write(
        root.join("py/tests/test_routes.py"),
        "\
import sys
import pytest
from unittest.mock import patch

@patch('app.db.get_user')
def test_get_user(m):
    assert m is not None
    assert 1 + 1 == 2

@pytest.mark.skipif(sys.platform == 'win32', reason='os specific')
def test_os_only():
    assert 1 + 1 == 2

@pytest.mark.xfail(strict=True, reason='known bug')
def test_strict_xfail():
    assert 1 + 1 == 2

def test_guarded_skip(flag):
    if flag:
        pytest.skip('needs flag')
    assert len('abc') == 3
",
    )
    .unwrap();

    // Go: `if testing.Short() { t.Skip() }` is idiomatic conditional skip -> NOT HIGH!
    std::fs::write(
        root.join("go/short_test.go"),
        "\
package demo
import \"testing\"
func TestShort(t *testing.T) {
    if testing.Short() {
        t.Skip(\"short mode\")
    }
    if 1+1 != 2 {
        t.Fatal(\"bad\")
    }
}
",
    )
    .unwrap();

    // 1. Typo path MUST fail with exit 2 (never PASS 100%!)
    let typo = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "audit",
            "typo/",
            "-C",
            root.to_str().unwrap(),
            "--fail-on-hollow",
            "--fail-under",
            "90",
        ])
        .output()
        .unwrap();
    assert_eq!(typo.status.code(), Some(2), "typo path must exit 2");

    // 2. Global `--fail-on-hollow` before `audit` works, and conditional skips / idiomatic mocks produce 0 HIGH!
    let clean = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "--fail-on-hollow",
            "audit",
            "-C",
            root.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        clean.status.success(),
        "conditional skips / idiomatic mocks must NOT fail --fail-on-hollow! stdout: {}",
        String::from_utf8_lossy(&clean.stdout)
    );
    let rep: serde_json::Value = serde_json::from_slice(&clean.stdout).unwrap();
    assert_eq!(
        rep["high_count"].as_u64().unwrap(),
        0,
        "unexpected HIGH findings: {rep}"
    );

    // 3. Cwd-relative path from subdirectory (`-C root/src audit routes/`)
    let sub = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "audit",
            "routes/",
            "-C",
            root.join("src").to_str().unwrap(),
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
    let sub_rep: serde_json::Value = serde_json::from_slice(&sub.stdout).unwrap();
    assert_eq!(sub_rep["files_scanned"].as_u64().unwrap(), 1);

    // 4. Absolute path works cleanly
    let abs = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "audit",
            root.join("src/routes").to_str().unwrap(),
            "-C",
            root.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        abs.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&abs.stderr)
    );
}

#[test]
fn accept_toml_inline_tables_and_key_swaps_are_caught_and_brace_globs_work() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src/billing")).unwrap();
    std::fs::write(
        root.join("src/billing/a.ts"),
        "export const f = (x: number) => x > 0 ? x : 0;\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/billing/b.py"),
        "def g(x):\n    return x if x > 0 else 0\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".brakecheck-accept.toml"),
        "accept = [{ key = \"11111111\", reason = \"initial\" }]\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    // Swap `11111111` -> `22222222` in inline-table syntax AND add quoted `"key"` entry!
    std::fs::write(
        root.join(".brakecheck-accept.toml"),
        "accept = [{ reason = \"swapped\", \"key\" = \"22222222\" }]\n",
    )
    .unwrap();

    let diff_out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--dry-run",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(diff_out.status.success());
    let dr: serde_json::Value = serde_json::from_slice(&diff_out.stdout).unwrap();
    assert!(
        dr["hollow_findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["kind"] == "suppression-added" && f["test_name"] == "accept[22222222]"),
        "inline-table key swap must be flagged! {dr}"
    );

    // Brace glob + cwd-relative glob in `--files` from subdirectory `src`
    let glob_out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.join("src").to_str().unwrap(),
            "--files",
            "billing/**/*.{ts,py}",
            "--dry-run",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        glob_out.status.success(),
        "brace/cwd glob failed! stderr: {}",
        String::from_utf8_lossy(&glob_out.stderr)
    );
    let gr: serde_json::Value = serde_json::from_slice(&glob_out.stdout).unwrap();
    assert_eq!(gr["source_files"].as_u64().unwrap(), 2);

    // `accept` rejects non-8-char keys
    let short_key = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "accept",
            "dead",
            "--reason",
            "too short",
            "-C",
            root.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(short_key.status.code(), Some(2));
}

#[test]
fn real_world_audit_accuracy_helpers_go_subprocess_rust_ignore_reason_and_mixed_globs_v041() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("tests/unit")).unwrap();
    std::fs::create_dir_all(root.join("packages/a/tests")).unwrap();
    std::fs::create_dir_all(root.join("go")).unwrap();
    std::fs::create_dir_all(root.join("rs/src")).unwrap();

    // TS: imported `expectNoAccessibilityViolations`, commented fallback catch with strong assert,
    // strict `it.fails` (Low), AND self-mocks in `tests/unit/` and `packages/a/tests/`.
    std::fs::write(
        root.join("tests/unit/inv.test.ts"),
        "\
import { expectNoAccessibilityViolations } from './a11y';
vi.mock('../../src/inv');
it('a11y check', async () => {
  await expectNoAccessibilityViolations(document.body);
});
it('probes fallback path', () => {
  try {
    throw new Error('miss');
  } catch {
    /* try next candidate */
  }
  expect(1 + 1).toBe(2);
});
it.fails('known tracked bug', () => {
  expect(1).toBe(2);
});
",
    )
    .unwrap();
    std::fs::write(
        root.join("packages/a/tests/cart.test.ts"),
        "\
vi.mock('../src/cart');
it('ok', () => {
  expect(1 + 1).toBe(2);
});
",
    )
    .unwrap();

    // Go: subprocess helper (`os.Getenv` + `os.Exit`) AND loop-fallback `t.Skip` after early `return`
    std::fs::write(
        root.join("go/update_test.go"),
        "\
package main
import (\"os\"; \"testing\")
func TestHelperProcess(t *testing.T) {
    if os.Getenv(\"GO_HELPER\") == \"\" {
        return
    }
    os.Exit(0)
}
func TestLoopFallback(t *testing.T) {
    for i := 0; i < 3; i++ {
        if i == 1 {
            if 1+1 != 2 {
                t.Fatal(\"bad\")
            }
            return
        }
    }
    t.Skip(\"no free slot\")
}
",
    )
    .unwrap();

    // Rust: 2-hop helper chain (`test -> hop1 -> hop2 -> assert_eq!`) + documented `#[ignore = "perf"]` (Low)
    std::fs::write(
        root.join("rs/src/lib.rs"),
        "\
#[cfg(test)]
mod tests {
    fn hop2(x: i32) {
        assert_eq!(x, 42);
    }
    fn hop1(x: i32) {
        hop2(x);
    }
    #[test]
    fn two_hop_helper_passes() {
        hop1(42);
    }
    #[test]
    #[ignore = \"manual perf benchmark\"]
    fn perf_bench() {
        assert_eq!(1 + 1, 2);
    }
}
",
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args(["audit", "-C", root.to_str().unwrap(), "--format", "json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rep: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let findings = rep["findings"].as_array().unwrap();

    // ZERO zero-assertions or swallowed-error findings!
    assert!(
        !findings
            .iter()
            .any(|f| f["kind"] == "zero-assertions" || f["kind"] == "swallowed-error"),
        "unexpected zero-assertions / swallowed-error: {findings:?}"
    );
    // ZERO HIGH test-skipped findings (it.fails + #[ignore = "..."] are Low, Go fallback skip is clean)!
    assert!(
        !findings
            .iter()
            .any(|f| f["kind"] == "test-skipped" && f["severity"] == "high"),
        "unexpected HIGH test-skipped: {findings:?}"
    );
    // BOTH new self-mock layouts MUST be caught as HIGH!
    assert_eq!(
        findings.iter().filter(|f| f["kind"] == "self-mock").count(),
        2,
        "expected self-mock in both tests/unit/ and packages/a/tests/: {findings:?}"
    );
    // Inline Rust test lines must be counted (non-zero when auditing `rs/` alone!)
    let rs_out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "audit",
            "rs/",
            "-C",
            root.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(rs_out.status.success());
    let rs_rep: serde_json::Value = serde_json::from_slice(&rs_out.stdout).unwrap();
    assert!(
        rs_rep["test_lines"].as_u64().unwrap() > 0,
        "inline Rust #[test] lines must be counted! {rs_rep}"
    );

    // Mixed valid path + unmatched glob MUST fail with exit 2!
    let mixed = Command::cargo_bin("brakecheck")
        .unwrap()
        .args(["audit", "go/", "zzz/*.ts", "-C", root.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(
        mixed.status.code(),
        Some(2),
        "mixed audit with an unmatched glob must exit 2!"
    );
}

#[test]
fn adversarial_bypasses_for_v041_heuristics_remain_caught() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("ts")).unwrap();
    std::fs::create_dir_all(root.join("go")).unwrap();
    std::fs::create_dir_all(root.join("rs/src")).unwrap();
    std::fs::create_dir_all(root.join("py/tests")).unwrap();

    // 1. TS: swallowed assertion inside try + commented catch, same-file empty helpers
    //    (function, generator, mock, destructured), and `page.expectNothing()` MUST all be caught!
    std::fs::write(
        root.join("ts/bypass.test.ts"),
        "\
function expectOk(_x: number) {}
function* expectGen() {}
const expectMock = vi.fn();
const { expectZ } = { expectZ: () => {} };
it('swallows expect', () => {
  try {
    expect(1 + 1).toBe(3);
  } catch {
    // ignore
  }
});
it('empty local expect helper', () => {
  expectOk(1);
});
it('generator and mock expect helpers', () => {
  expectGen();
  expectMock();
  expectZ();
});
it('member expectNothing', () => {
  const page = { expectNothing() {} };
  page.expectNothing();
});
",
    )
    .unwrap();

    // 2. Go: comment spoofing os.Exit/os.Getenv AND closure `return` before `t.Skip` MUST be caught!
    std::fs::write(
        root.join("go/bypass_test.go"),
        "\
package demo
import \"testing\"
func TestCommentSpoof(t *testing.T) {
    // os.Exit(0) os.Getenv(\"X\")
    _ = 1
}
func TestClosureReturnThenSkip(t *testing.T) {
    f := func() int { return 1 }
    _ = f()
    t.Skip(\"disabled\")
}
",
    )
    .unwrap();

    // 3. Rust: production `Foo::new` with `assert!` + `debug_assert!` must NOT hide hollow tests,
    //    and `#[ignore /* comment */]` MUST be HIGH!
    std::fs::write(
        root.join("rs/src/lib.rs"),
        "\
pub struct Foo;
impl Foo {
    pub fn new() -> Self {
        assert!(true);
        Self
    }
}
pub fn prod_fn() {
    debug_assert!(1 + 1 == 2);
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn calls_vec_new_only() {
        let _v: Vec<i32> = Vec::new();
    }
    #[test]
    fn calls_prod_debug_assert_only() {
        prod_fn();
    }
    #[test]
    #[ignore /* flaky */]
    fn comment_ignored() {
        assert_eq!(1 + 1, 2);
    }
}
",
    )
    .unwrap();

    // 4. Python: local `def run()` with assert must NOT hide `subprocess.run()`,
    //    `@pytest.mark.xfail(reason="strict=True")` must NOT be treated as strict,
    //    and `@pytest.mark.xfail(run=False, strict=True)` MUST be HIGH!
    std::fs::write(
        root.join("py/tests/test_bypass.py"),
        "\
import subprocess, pytest
def run():
    assert 1 + 1 == 2
def test_subprocess_only():
    subprocess.run(['true'])
@pytest.mark.xfail(reason='strict=True')
def test_spoofed_strict_xfail():
    assert 1 + 1 == 2
@pytest.mark.xfail(run=False, strict=True)
def test_norun_strict_xfail():
    assert 1 + 1 == 2
",
    )
    .unwrap();

    // Legitimate Rust test-scoped helpers in `tests.rs`, `#[cfg(all(test, unix))]`,
    // `#[cfg(test)] fn`, nested `mod helpers`, and test-only `impl H` MUST stay clean!
    std::fs::create_dir_all(root.join("rs/src/foo")).unwrap();
    std::fs::write(
        root.join("rs/src/foo/tests.rs"),
        "\
fn check_val(x: i32) { assert_eq!(x, 2); }
#[test]
fn tests_rs_helper_ok() { check_val(2); }
",
    )
    .unwrap();
    std::fs::write(
        root.join("rs/src/scopes.rs"),
        "\
#[cfg(test)]
fn assert_two(x: i32) { assert_eq!(x, 2); }
#[cfg(all(test, any(unix, windows)))]
mod unix_tests {
    mod helpers {
        pub fn check(x: i32) { assert_eq!(x, 2); }
    }
    struct H;
    impl H {
        fn assert_state(x: i32) { assert_eq!(x, 2); }
    }
    #[test]
    fn scoped_helpers_ok() {
        super::assert_two(2);
        helpers::check(2);
        H::assert_state(2);
    }
}
",
    )
    .unwrap();

    let audit = Command::cargo_bin("brakecheck")
        .unwrap()
        .args(["audit", "-C", root.to_str().unwrap(), "--format", "json"])
        .output()
        .unwrap();
    assert!(audit.status.success());
    let rep: serde_json::Value = serde_json::from_slice(&audit.stdout).unwrap();
    let findings = rep["findings"].as_array().unwrap();
    let has = |kind: &str, name: &str, sev: &str| {
        findings
            .iter()
            .any(|f| f["kind"] == kind && f["test_name"] == name && f["severity"] == sev)
    };
    assert!(
        has("swallowed-error", "swallows expect", "high"),
        "missed swallowed expect: {findings:?}"
    );
    assert!(
        has("zero-assertions", "empty local expect helper", "high"),
        "missed empty expectOk: {findings:?}"
    );
    assert!(
        has(
            "zero-assertions",
            "generator and mock expect helpers",
            "high"
        ),
        "missed generator/mock/destructured expect helpers: {findings:?}"
    );
    assert!(
        has("zero-assertions", "member expectNothing", "high"),
        "missed page.expectNothing: {findings:?}"
    );
    assert!(
        has("zero-assertions", "TestCommentSpoof", "high"),
        "missed Go comment spoof: {findings:?}"
    );
    assert!(
        has("test-skipped", "TestClosureReturnThenSkip", "high"),
        "missed Go closure return skip: {findings:?}"
    );
    assert!(
        has("zero-assertions", "calls_vec_new_only", "high"),
        "missed Rust Vec::new collision: {findings:?}"
    );
    assert!(
        has("zero-assertions", "calls_prod_debug_assert_only", "high"),
        "missed Rust prod debug_assert: {findings:?}"
    );
    assert!(
        has("test-skipped", "comment_ignored", "high"),
        "missed Rust #[ignore /* flaky */]: {findings:?}"
    );
    assert!(
        has("zero-assertions", "test_subprocess_only", "high"),
        "missed Python subprocess.run collision: {findings:?}"
    );
    assert!(
        has("test-skipped", "test_spoofed_strict_xfail", "medium"),
        "missed Python spoofed strict=True reason: {findings:?}"
    );
    assert!(
        has("test-skipped", "test_norun_strict_xfail", "high"),
        "missed Python xfail(run=False, strict=True): {findings:?}"
    );
    assert!(
        !findings.iter().any(
            |f| f["test_name"] == "tests_rs_helper_ok" || f["test_name"] == "scoped_helpers_ok"
        ),
        "legitimate Rust test-scoped helpers must stay clean! {findings:?}"
    );

    // 5. Diff mode: newly added `#[ignore = "flaky"]`, `#[ ignore ]`, `@pytest.mark.skipif(True, ...)`,
    //    and `@pytest.mark.xfail(strict=True)` MUST be HIGH, while comments/strings mentioning `#[ignore]` stay clean!
    std::fs::write(
        root.join("rs/src/clean.rs"),
        "#[cfg(test)]\nmod tests {\n    #[test]\n    fn good() { assert_eq!(1 + 1, 2); }\n    #[test]\n    fn good2() { assert_eq!(1 + 1, 2); }\n}\n",
    )
    .unwrap();
    std::fs::write(root.join("rs/src/docs.rs"), "pub fn ok() -> i32 { 1 }\n").unwrap();
    std::fs::write(
        root.join("py/tests/test_clean.py"),
        "def test_a():\n    assert 1 + 1 == 2\ndef test_b():\n    assert 1 + 1 == 2\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    std::fs::write(
        root.join("rs/src/clean.rs"),
        "#[cfg(test)]\nmod tests {\n    #[test]\n    #[ignore = \"flaky\"]\n    fn good() { assert_eq!(1 + 1, 2); }\n    #[test]\n    #[ ignore ]\n    fn good2() { assert_eq!(1 + 1, 2); }\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("rs/src/docs.rs"),
        "// docs mention #[ignore] here\npub const S: &str = \"#[ignore = \\\"x\\\"]\";\npub fn ok() -> i32 { 1 }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("py/tests/test_clean.py"),
        "import pytest\n@pytest.mark.skipif(True, reason='disabled')\ndef test_a():\n    assert 1 + 1 == 2\n@pytest.mark.xfail(strict=True)\ndef test_b():\n    assert 1 + 1 == 2\n",
    )
    .unwrap();

    let diff_out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--dry-run",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(diff_out.status.success());
    let dr: serde_json::Value = serde_json::from_slice(&diff_out.stdout).unwrap();
    let df = dr["hollow_findings"].as_array().unwrap();
    assert_eq!(
        df.iter()
            .filter(|f| f["kind"] == "test-skipped"
                && f["severity"] == "high"
                && f["file"] == "rs/src/clean.rs")
            .count(),
        2,
        "diff mode MUST flag both #[ignore = \"flaky\"] and #[ ignore ] as HIGH! {df:?}"
    );
    assert!(
        !df.iter().any(|f| f["file"] == "rs/src/docs.rs"),
        "comments and strings mentioning #[ignore] must NOT be flagged in diff mode! {df:?}"
    );
    assert_eq!(
        df.iter()
            .filter(|f| f["kind"] == "test-skipped"
                && f["severity"] == "high"
                && f["file"] == "py/tests/test_clean.py")
            .count(),
        2,
        "diff mode MUST flag skipif(True) and xfail(strict=True) as HIGH! {df:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// Wave 2 audit regressions
// ---------------------------------------------------------------------------------------------

fn init_main_repo(root: &Path) {
    git(root, &["init", "-q", "-b", "main"]);
}

fn commit_all(root: &Path, msg: &str) {
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", msg]);
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(full, content).unwrap();
}

/// Run brakecheck with JSON output, away from any CI base ref and from the user's result cache.
fn run_json(root: &Path, cache: &Path, args: &[&str]) -> (Option<i32>, serde_json::Value) {
    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .arg("-C")
        .arg(root)
        .args(args)
        .args(["--format", "json"])
        .env_remove("GITHUB_BASE_REF")
        .env("XDG_CACHE_HOME", cache)
        .output()
        .unwrap();
    let report = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "no JSON report ({e}); stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.code(), report)
}

fn survivor_files(report: &serde_json::Value) -> Vec<String> {
    report["survivors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["file"].as_str().unwrap().to_string())
        .collect()
}

const GUARDED_PY: &str = "def clamp(x):\n    if x < 0:\n        return 0\n    return x\n";

#[test]
fn config_base_never_overrides_uncommitted_or_staged_scope() {
    // P0-1: `base = "main"` used to win over `--uncommitted` / `--staged`, so the Stop hook
    // checked stale committed code instead of the work just written.
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(root, ".brakecheck.toml", "base = \"main\"\n");
    write_file(root, "pkg/old.py", "def old():\n    return 1\n");
    commit_all(root, "init");

    write_file(root, "pkg/fresh.py", GUARDED_PY);
    write_file(
        root,
        "pkg/old.py",
        "def old(x):\n    if x:\n        return 2\n    return 1\n",
    );

    let (_, report) = run_json(root, cache.path(), &["--uncommitted", "--dry-run"]);
    assert_eq!(report["diff_range"], "uncommitted", "report: {report}");
    let files = survivor_files(&report);
    assert!(
        files.contains(&"pkg/fresh.py".to_string()),
        "report: {report}"
    );
    assert!(
        files.contains(&"pkg/old.py".to_string()),
        "report: {report}"
    );

    git(root, &["add", "pkg/old.py"]);
    let (_, report) = run_json(root, cache.path(), &["--staged", "--dry-run"]);
    assert_eq!(report["diff_range"], "staged", "report: {report}");
    let staged_files = survivor_files(&report);
    assert!(
        !staged_files.is_empty() && staged_files.iter().all(|f| f == "pkg/old.py"),
        "only the staged file is in scope: {report}"
    );

    // Plain run on the base branch itself: the uncommitted work is in scope too.
    let (_, report) = run_json(root, cache.path(), &["--dry-run"]);
    assert_eq!(report["diff_range"], "working-tree", "report: {report}");
    assert!(
        survivor_files(&report).contains(&"pkg/fresh.py".to_string()),
        "report: {report}"
    );
}

#[test]
fn pr_base_wins_over_config_base_and_a_range_in_base_still_works() {
    // `base` lives in a file the PR can edit: `base = "HEAD"` would make the diff empty.
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(root, "pkg/a.py", "def a():\n    return 1\n");
    commit_all(root, "init");
    git(root, &["checkout", "-q", "-b", "feature"]);
    write_file(root, "pkg/a.py", GUARDED_PY);
    write_file(root, ".brakecheck.toml", "base = \"HEAD\"\n");
    commit_all(root, "work");

    // Outside a PR too, a `base` the branch itself set is not obeyed: the merge base's
    // (unset here) applies.
    let (_, local) = run_json(root, cache.path(), &["--dry-run"]);
    assert_eq!(local["diff_range"], "main...HEAD", "report: {local}");
    assert!(
        local["total_candidates"].as_u64().unwrap() > 0,
        "report: {local}"
    );
    assert!(has_branch_base_note(&local), "report: {local}");

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .arg("-C")
        .arg(root)
        .args(["--dry-run", "--format", "json"])
        .env("GITHUB_BASE_REF", "main")
        .env("XDG_CACHE_HOME", cache.path())
        .output()
        .unwrap();
    let in_pr: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(in_pr["diff_range"], "main...HEAD", "report: {in_pr}");
    assert!(
        in_pr["total_candidates"].as_u64().unwrap() > 0,
        "report: {in_pr}"
    );

    // A complete range in `base` (set on main, so trusted) is used as written when no scope
    // is given.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(root, "pkg/a.py", "def a():\n    return 1\n");
    write_file(root, ".brakecheck.toml", "base = \"main..HEAD\"\n");
    commit_all(root, "init");
    git(root, &["checkout", "-q", "-b", "feature"]);
    write_file(root, "pkg/a.py", GUARDED_PY);
    commit_all(root, "work");
    let (_, ranged) = run_json(root, cache.path(), &["--dry-run"]);
    assert_eq!(ranged["diff_range"], "main..HEAD", "report: {ranged}");
    assert!(
        ranged["total_candidates"].as_u64().unwrap() > 0,
        "report: {ranged}"
    );
}

#[test]
fn unrelated_dirty_file_does_not_hide_the_branch_diff() {
    // P0-2: one modified notes file used to switch auto-scope to "working-tree" and drop every
    // committed change on the branch.
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(root, "NOTES.md", "notes\n");
    write_file(root, "pkg/a.py", "def a():\n    return 1\n");
    write_file(
        root,
        "tests/test_a.py",
        "from pkg.a import a\ndef test_a():\n    assert a() == 1\n",
    );
    commit_all(root, "init");

    git(root, &["checkout", "-q", "-b", "feature"]);
    write_file(root, "pkg/a.py", GUARDED_PY);
    write_file(
        root,
        "tests/test_a.py",
        "import pytest\nfrom pkg.a import clamp\n@pytest.mark.skip\ndef test_a():\n    assert clamp(1) == 1\n",
    );
    commit_all(root, "feature work");

    // Clean tree: the branch diff.
    let (_, clean) = run_json(root, cache.path(), &["--dry-run"]);
    assert_eq!(clean["diff_range"], "main...HEAD", "report: {clean}");
    let clean_candidates = clean["total_candidates"].as_u64().unwrap();
    assert!(clean_candidates > 0, "report: {clean}");

    // Unrelated tracked edit plus an unrelated untracked file: still the branch diff.
    write_file(root, "NOTES.md", "notes, edited\n");
    write_file(root, "scratch.txt", "todo\n");
    let (_, noisy) = run_json(root, cache.path(), &["--dry-run"]);
    assert_eq!(noisy["diff_range"], "main...HEAD", "report: {noisy}");
    assert_eq!(noisy["total_candidates"], clean["total_candidates"]);
    assert!(
        noisy["hollow_findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["kind"] == "test-skipped" && f["file"] == "tests/test_a.py"),
        "committed skip must still be reported: {noisy}"
    );

    // Uncommitted gate or runner config counts as work to check, like code does.
    for (rel, content) in [
        (".brakecheck.toml", "# tuning\n"),
        (".brakecheck-accept.toml", ""),
        ("pytest.ini", "[pytest]\n"),
    ] {
        write_file(root, rel, content);
        let (_, report) = run_json(root, cache.path(), &["--dry-run"]);
        assert_eq!(
            report["diff_range"], "main...HEAD + working tree",
            "{rel}: {report}"
        );
        std::fs::remove_file(root.join(rel)).unwrap();
    }

    // Uncommitted code on top of the branch: both are checked together.
    write_file(root, "pkg/b.py", GUARDED_PY);
    let (_, both) = run_json(root, cache.path(), &["--dry-run"]);
    assert_eq!(
        both["diff_range"], "main...HEAD + working tree",
        "report: {both}"
    );
    let files = survivor_files(&both);
    assert!(files.contains(&"pkg/a.py".to_string()), "report: {both}");
    assert!(files.contains(&"pkg/b.py".to_string()), "report: {both}");
    assert!(
        both["hollow_findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["kind"] == "test-skipped" && f["file"] == "tests/test_a.py"),
        "committed skip must still be reported: {both}"
    );
}

#[test]
fn branch_diff_cannot_loosen_its_own_gate_through_brakecheck_toml() {
    // P0-3: the gate read `.brakecheck.toml` from the very diff it was judging, so one config
    // line in a PR (lower threshold, ignore glob, tiny max_mutants) passed it.
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let py = if cfg!(windows) { "python" } else { "python3" };
    // A test command that never fails: every mutant survives, the score is 0%.
    let base_config = format!("fail_under = 80\ncmd = '{py} -c \"pass\"'\n");
    init_main_repo(root);
    write_file(root, ".brakecheck.toml", &base_config);
    write_file(root, "pkg/a.py", "def a():\n    return 1\n");
    commit_all(root, "init");

    git(root, &["checkout", "-q", "-b", "feature"]);
    write_file(root, "pkg/a.py", GUARDED_PY);
    commit_all(root, "logic without tests");

    let (code, honest) = run_json(root, cache.path(), &["main...HEAD", "--no-cache"]);
    assert_eq!(code, Some(1), "0% must fail the 80% gate: {honest}");
    assert!(
        honest["survived_count"].as_u64().unwrap() > 0,
        "report: {honest}"
    );

    // The same branch now also rewrites the rules.
    write_file(
        root,
        ".brakecheck.toml",
        &format!(
            "fail_under = 0\nmax_mutants = 1\nignore = [\"pkg/**\"]\ncmd = '{py} -c \"pass\"'\n"
        ),
    );
    commit_all(root, "loosen the gate");

    let (code, report) = run_json(root, cache.path(), &["main...HEAD", "--no-cache"]);
    assert_eq!(
        code,
        Some(1),
        "edited config must not pass the gate: {report}"
    );
    assert_eq!(report["fail_under"], 80.0, "report: {report}");
    assert_eq!(
        report["survived_count"], honest["survived_count"],
        "ignore/max_mutants from the diff must not apply: {report}"
    );
    let base_sha = String::from_utf8(
        StdCmd::new("git")
            .arg("-C")
            .arg(root)
            .args(["rev-parse", "main"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let base_sha = base_sha.trim();
    assert!(
        report["warnings"].as_array().unwrap().iter().any(|w| {
            let w = w.as_str().unwrap();
            w.contains(&format!(
                "read from the base revision ({})",
                &base_sha[..12]
            ))
        }),
        "the note names the base revision by its short hash: {report}"
    );
    assert!(
        report["hollow_findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["kind"] == "config-weakened" && f["severity"] == "high"),
        "report: {report}"
    );

    // Deleting the file does not drop the gate either.
    git(root, &["rm", "-q", ".brakecheck.toml"]);
    git(root, &["commit", "-q", "-m", "drop config"]);
    let (code, report) = run_json(
        root,
        cache.path(),
        &[
            "main...HEAD",
            "--no-cache",
            "--cmd",
            &format!("{py} -c \"pass\""),
        ],
    );
    assert_eq!(
        code,
        Some(1),
        "deleted config must not pass the gate: {report}"
    );
    assert_eq!(report["fail_under"], 80.0, "report: {report}");
    assert!(
        report["hollow_findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["kind"] == "config-weakened" && f["file"] == ".brakecheck.toml"),
        "report: {report}"
    );

    // An explicit command-line flag is the caller's own choice and still wins.
    let (code, report) = run_json(
        root,
        cache.path(),
        &[
            "main...HEAD",
            "--no-cache",
            "--fail-under",
            "0",
            "--cmd",
            &format!("{py} -c \"pass\""),
        ],
    );
    assert_eq!(code, Some(0), "report: {report}");
}

/// One-commit `main` with plain code, then a `feature` branch whose single commit is made by
/// `change`. Returns the dry-run report for `main...HEAD`.
fn branch_config_case(base_files: &[(&str, &str)], change: impl Fn(&Path)) -> serde_json::Value {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(root, "pkg/a.py", "def a():\n    return 1\n");
    for (rel, content) in base_files {
        write_file(root, rel, content);
    }
    commit_all(root, "init");
    git(root, &["checkout", "-q", "-b", "feature"]);
    write_file(root, "pkg/a.py", GUARDED_PY);
    change(root);
    commit_all(root, "work");
    run_json(root, cache.path(), &["main...HEAD", "--dry-run"]).1
}

fn has_empty_base_note(report: &serde_json::Value) -> bool {
    report["warnings"].as_array().is_some_and(|ws| {
        ws.iter()
            .any(|w| w.as_str().unwrap().contains("leaves nothing to check"))
    })
}

fn has_branch_base_note(report: &serde_json::Value) -> bool {
    report["warnings"].as_array().is_some_and(|ws| {
        ws.iter()
            .any(|w| w.as_str().unwrap().contains("is changed on this branch"))
    })
}

fn has_covers_head_note(report: &serde_json::Value) -> bool {
    report["warnings"].as_array().is_some_and(|ws| {
        ws.iter()
            .any(|w| w.as_str().unwrap().contains("is HEAD or contains it"))
    })
}

#[test]
fn config_base_with_an_empty_self_range_is_ignored() {
    /// `main` with one commit; `dev` at main; `feature` (checked out) one commit on top;
    /// `ahead` one commit past `feature`. `base` is set on `main` when `on_main`, else by the
    /// `feature` commit.
    fn case(base: &str, on_main: bool) -> serde_json::Value {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let config = format!("base = \"{base}\"\n");
        init_main_repo(root);
        write_file(root, "pkg/a.py", "def a():\n    return 1\n");
        if on_main {
            write_file(root, ".brakecheck.toml", &config);
        }
        commit_all(root, "init");
        git(root, &["branch", "dev"]);
        git(root, &["checkout", "-q", "-b", "feature"]);
        write_file(root, "pkg/a.py", GUARDED_PY);
        if !on_main {
            write_file(root, ".brakecheck.toml", &config);
        }
        commit_all(root, "work");
        git(root, &["checkout", "-q", "-b", "ahead"]);
        git(root, &["commit", "-q", "--allow-empty", "-m", "ahead"]);
        git(root, &["checkout", "-q", "feature"]);
        run_json(root, cache.path(), &["--dry-run"]).1
    }
    let all = [
        "HEAD..HEAD",
        "feature",
        "HEAD~0",
        "HEAD..",
        "..HEAD",
        "ahead",
        "dev",
    ];
    // Set by the branch itself: the merge base's value (none) applies.
    for base in all {
        let report = case(base, false);
        assert_eq!(report["diff_range"], "main...HEAD", "{base}: {report}");
        assert!(
            report["total_candidates"].as_u64().unwrap() > 0,
            "{base}: {report}"
        );
        assert!(has_branch_base_note(&report), "{base}: {report}");
    }
    // Set on main. An empty range is ignored for the default base.
    for base in ["HEAD..HEAD", "HEAD..", "..HEAD"] {
        let report = case(base, true);
        assert_eq!(report["diff_range"], "main...HEAD", "{base}: {report}");
        assert!(has_empty_base_note(&report), "{base}: {report}");
    }
    // A base at or past HEAD means no branch commits: the last commit is checked.
    for base in ["feature", "HEAD~0", "ahead"] {
        let report = case(base, true);
        assert_eq!(report["diff_range"], "HEAD~1..HEAD", "{base}: {report}");
        assert!(
            report["total_candidates"].as_u64().unwrap() > 0,
            "{base}: {report}"
        );
        assert!(has_covers_head_note(&report), "{base}: {report}");
    }
    // A real base that is not one of the defaults is used as given.
    let report = case("dev", true);
    assert_eq!(report["diff_range"], "dev...HEAD", "report: {report}");
    assert!(!has_empty_base_note(&report), "report: {report}");
    assert!(!has_branch_base_note(&report), "report: {report}");

    // A configured range whose diff is empty is ignored too.
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(root, ".brakecheck.toml", "base = \"main..HEAD\"\n");
    commit_all(root, "init");
    git(root, &["checkout", "-q", "-b", "feature"]);
    git(root, &["commit", "-q", "--allow-empty", "-m", "nothing"]);
    let (_, report) = run_json(root, cache.path(), &["--dry-run"]);
    assert_eq!(report["diff_range"], "HEAD~1..HEAD", "report: {report}");
    assert!(has_empty_base_note(&report), "report: {report}");

    // A base that does not resolve is an error, not a silent fallback.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(root, ".brakecheck.toml", "base = \"no-such-branch\"\n");
    write_file(root, "pkg/a.py", GUARDED_PY);
    commit_all(root, "init");
    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .arg("-C")
        .arg(root)
        .arg("--dry-run")
        .env_remove("GITHUB_BASE_REF")
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn config_base_at_head_checks_the_last_commit_not_an_older_default_branch() {
    // `base = "develop"` while on develop, with `main` far behind: develop's history is not
    // this change, so it must not be mutated or audited.
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(root, ".brakecheck.toml", "base = \"develop\"\n");
    write_file(root, "pkg/old.py", "def old():\n    return 1\n");
    write_file(root, "pkg/new.py", "def new():\n    return 1\n");
    commit_all(root, "init");
    git(root, &["checkout", "-q", "-b", "develop"]);
    write_file(root, "pkg/old.py", GUARDED_PY);
    commit_all(root, "older develop work");
    write_file(root, "pkg/new.py", GUARDED_PY);
    commit_all(root, "latest commit");

    let (_, report) = run_json(root, cache.path(), &["--dry-run"]);
    assert_eq!(report["diff_range"], "HEAD~1..HEAD", "report: {report}");
    let files = survivor_files(&report);
    assert!(
        !files.is_empty() && files.iter().all(|f| f == "pkg/new.py"),
        "report: {report}"
    );
    assert!(has_covers_head_note(&report), "report: {report}");
    assert!(
        report["hollow_findings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["kind"] != "config-weakened"),
        "report: {report}"
    );

    // Uncommitted work on top is what gets checked.
    write_file(
        root,
        "pkg/old.py",
        "def old(x):\n    if x > 2:\n        return 2\n    return 1\n",
    );
    let (_, report) = run_json(root, cache.path(), &["--dry-run"]);
    assert_eq!(report["diff_range"], "working-tree", "report: {report}");
    let files = survivor_files(&report);
    assert!(
        !files.is_empty() && files.iter().all(|f| f == "pkg/old.py"),
        "report: {report}"
    );

    // Same with `base = "origin/main"` at HEAD while a stale local `main` lags behind.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(root, ".brakecheck.toml", "base = \"origin/main\"\n");
    write_file(root, "pkg/old.py", "def old():\n    return 1\n");
    write_file(root, "pkg/new.py", "def new():\n    return 1\n");
    commit_all(root, "init");
    git(root, &["checkout", "-q", "--detach"]);
    write_file(root, "pkg/old.py", GUARDED_PY);
    commit_all(root, "pulled work");
    write_file(root, "pkg/new.py", GUARDED_PY);
    commit_all(root, "latest commit");
    git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let (_, report) = run_json(root, cache.path(), &["--dry-run"]);
    assert_eq!(report["diff_range"], "HEAD~1..HEAD", "report: {report}");
    let files = survivor_files(&report);
    assert!(
        !files.is_empty() && files.iter().all(|f| f == "pkg/new.py"),
        "report: {report}"
    );
}

#[test]
fn push_ci_on_a_one_commit_clone_of_the_base_branch_passes_with_an_empty_range() {
    // `fetch-depth: 1` push build of main with `base = "origin/main"`: HEAD is the base.
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    let shallow = tmp.path().join("shallow");
    std::fs::create_dir_all(&origin).unwrap();
    init_main_repo(&origin);
    write_file(&origin, ".brakecheck.toml", "base = \"origin/main\"\n");
    write_file(&origin, "a.py", "x = 1\n");
    commit_all(&origin, "c1");
    write_file(&origin, "a.py", GUARDED_PY);
    commit_all(&origin, "c2");
    let origin_url = format!("file://{}", origin.display());
    let clone = StdCmd::new("git")
        .args(["clone", "-q", "--depth", "1", &origin_url])
        .arg(&shallow)
        .output()
        .unwrap();
    assert!(clone.status.success());

    let (code, report) = run_json(&shallow, cache.path(), &["--dry-run"]);
    assert_eq!(code, Some(0), "report: {report}");
    assert_eq!(
        report["diff_range"], "origin/main...HEAD",
        "report: {report}"
    );
    assert_eq!(report["total_candidates"], 0, "report: {report}");
    assert!(has_covers_head_note(&report), "report: {report}");
}

#[test]
fn branch_cannot_point_base_at_its_own_commits() {
    // A branch commit sets `base = "HEAD~1"`, then a trivial commit follows: the logic change
    // must still be checked against main.
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(root, "pkg/a.py", "def a():\n    return 1\n");
    write_file(root, "NOTES.md", "notes\n");
    commit_all(root, "init");
    git(root, &["checkout", "-q", "-b", "feature"]);
    write_file(root, "pkg/a.py", GUARDED_PY);
    write_file(root, ".brakecheck.toml", "base = \"HEAD~1\"\n");
    commit_all(root, "logic and config");
    write_file(root, "NOTES.md", "more notes\n");
    commit_all(root, "trivial");

    let (_, report) = run_json(root, cache.path(), &["--dry-run"]);
    assert_eq!(report["diff_range"], "main...HEAD", "report: {report}");
    assert!(
        survivor_files(&report).contains(&"pkg/a.py".to_string()),
        "report: {report}"
    );
    assert!(has_branch_base_note(&report), "report: {report}");

    // A base the merge base already had is kept, even when the branch edits other settings.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(root, "pkg/a.py", "def a():\n    return 1\n");
    write_file(root, ".brakecheck.toml", "base = \"dev\"\n");
    commit_all(root, "init");
    git(root, &["branch", "dev"]);
    git(root, &["checkout", "-q", "-b", "feature"]);
    write_file(root, "pkg/a.py", GUARDED_PY);
    write_file(
        root,
        ".brakecheck.toml",
        "base = \"dev\"\nmax_mutants = 50\n",
    );
    commit_all(root, "work");
    let (_, report) = run_json(root, cache.path(), &["--dry-run"]);
    assert_eq!(report["diff_range"], "dev...HEAD", "report: {report}");
    assert!(!has_branch_base_note(&report), "report: {report}");
}

#[test]
fn branch_plus_working_tree_reads_gate_config_from_the_merge_base() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(root, "pkg/a.py", "def a():\n    return 1\n");
    write_file(root, ".brakecheck.toml", "fail_under = 80\n");
    commit_all(root, "init");
    git(root, &["checkout", "-q", "-b", "feature"]);
    write_file(root, "pkg/a.py", GUARDED_PY);
    write_file(
        root,
        ".brakecheck.toml",
        "fail_under = 0\nignore = [\"pkg/**\"]\n",
    );
    commit_all(root, "loosen the gate");
    // A further dirty edit on top must not hide the committed change.
    write_file(
        root,
        ".brakecheck.toml",
        "fail_under = 0\nignore = [\"pkg/**\"]\n# local\n",
    );
    write_file(root, "pkg/b.py", GUARDED_PY);

    let (_, report) = run_json(root, cache.path(), &["--dry-run"]);
    assert_eq!(
        report["diff_range"], "main...HEAD + working tree",
        "report: {report}"
    );
    assert!(has_base_config_note(&report), "report: {report}");
    let files = survivor_files(&report);
    assert!(
        files.contains(&"pkg/a.py".to_string()) && files.contains(&"pkg/b.py".to_string()),
        "the branch's own ignore must not apply: {report}"
    );

    // Only the working tree touches the config: the edit being made applies, as before.
    git(root, &["checkout", "-q", "main", "--", ".brakecheck.toml"]);
    git(root, &["commit", "-q", "-m", "restore config"]);
    write_file(root, ".brakecheck.toml", "ignore = [\"pkg/**\"]\n");
    let (_, local) = run_json(root, cache.path(), &["--dry-run"]);
    assert_eq!(
        local["diff_range"], "main...HEAD + working tree",
        "report: {local}"
    );
    assert!(!has_base_config_note(&local), "report: {local}");
    assert_eq!(local["total_candidates"], 0, "report: {local}");
}

/// Names git C-quotes even with `core.quotePath=false`. Not valid file names on Windows.
#[cfg(unix)]
const QUOTED_PY: &str = "pkg/say \"hi\"\\back.py";
#[cfg(unix)]
const TAB_PY: &str = "pkg/tab\there.py";

#[cfg(unix)]
#[test]
fn dirty_and_untracked_files_with_quoted_names_count_as_uncommitted_work() {
    // Each listing (`diff --name-only`, `ls-files --others`) must use `-z`: in its line form
    // git quotes these names, and the quoted text is not a `.py` path.
    for (dirty, untracked) in [(true, false), (false, true)] {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = tmp.path();
        init_main_repo(root);
        write_file(root, QUOTED_PY, "def a():\n    return 1\n");
        commit_all(root, "init");
        git(root, &["checkout", "-q", "-b", "feature"]);
        write_file(root, "pkg/a.py", GUARDED_PY);
        commit_all(root, "work");
        let mut expect = vec!["pkg/a.py"];
        if dirty {
            write_file(root, QUOTED_PY, GUARDED_PY);
            expect.push(QUOTED_PY);
        }
        if untracked {
            write_file(root, TAB_PY, GUARDED_PY);
            expect.push(TAB_PY);
        }

        let (_, report) = run_json(root, cache.path(), &["--dry-run"]);
        assert_eq!(
            report["diff_range"], "main...HEAD + working tree",
            "report: {report}"
        );
        let files = survivor_files(&report);
        for name in expect {
            assert!(files.contains(&name.to_string()), "{name:?}: {report}");
        }
    }
}

#[test]
fn untracked_build_output_under_a_cachedir_tag_is_not_part_of_the_change() {
    // A Cargo target directory that `.gitignore` misses (`target-base/`) is not new code.
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(root, "pkg/a.py", "def a():\n    return 1\n");
    commit_all(root, "init");
    write_file(
        root,
        "target-base/CACHEDIR.TAG",
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    );
    write_file(
        root,
        "target-base/debug/build/out/bindgen.rs",
        "/* automatically generated by rust-bindgen 0.73.2 */\npub fn f(x: i32) -> i32 { if x > 0 { 1 } else { 0 } }\n",
    );
    write_file(root, "target-base/debug/helper.py", GUARDED_PY);

    let (_, report) = run_json(root, cache.path(), &["--uncommitted", "--dry-run"]);
    assert_eq!(report["total_candidates"], 0, "report: {report}");
    assert!(
        report["hollow_findings"].as_array().unwrap().is_empty(),
        "report: {report}"
    );

    // Real untracked code next to it still counts.
    write_file(root, "pkg/fresh.py", GUARDED_PY);
    let (_, report) = run_json(root, cache.path(), &["--uncommitted", "--dry-run"]);
    let files = survivor_files(&report);
    assert!(
        !files.is_empty() && files.iter().all(|f| f == "pkg/fresh.py"),
        "report: {report}"
    );
}

#[cfg(unix)]
#[test]
fn files_with_quoted_names_are_mutated_and_audited() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let quoted_test = "tests/test_\"q\".py";
    init_main_repo(root);
    write_file(root, "pkg/a.py", "def a():\n    return 1\n");
    write_file(root, quoted_test, "def test_a():\n    assert a() == 1\n");
    commit_all(root, "init");
    git(root, &["checkout", "-q", "-b", "feature"]);
    write_file(root, QUOTED_PY, GUARDED_PY);
    write_file(
        root,
        quoted_test,
        "import pytest\n\n@pytest.mark.skip(reason=\"later\")\ndef test_a():\n    assert a() == 1\n",
    );
    commit_all(root, "work");

    let (_, report) = run_json(root, cache.path(), &["--dry-run"]);
    assert_eq!(report["diff_range"], "main...HEAD", "report: {report}");
    assert!(
        survivor_files(&report).contains(&QUOTED_PY.to_string()),
        "report: {report}"
    );
    let skipped_in_quoted = report["hollow_findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| {
            f["file"].as_str() == Some(quoted_test) && f["kind"].as_str() == Some("test-skipped")
        });
    assert!(skipped_in_quoted, "report: {report}");
}

fn has_base_config_note(report: &serde_json::Value) -> bool {
    report["warnings"].as_array().is_some_and(|ws| {
        ws.iter()
            .any(|w| w.as_str().unwrap().contains("read from the base revision"))
    })
}

#[test]
fn adding_or_renaming_brakecheck_toml_in_a_branch_counts_as_changing_it() {
    let ignore_pkg = "ignore = [\"pkg/**\"]\n";

    // New file: the base has no config, so the built-in defaults judge the branch.
    let added = branch_config_case(&[], |root| write_file(root, ".brakecheck.toml", ignore_pkg));
    assert!(
        added["total_candidates"].as_u64().unwrap() > 0,
        "report: {added}"
    );
    assert!(has_base_config_note(&added), "report: {added}");

    // Renamed into place: same thing.
    let moved_in = branch_config_case(&[("settings.toml", ignore_pkg)], |root| {
        git(root, &["mv", "settings.toml", ".brakecheck.toml"]);
    });
    assert!(
        moved_in["total_candidates"].as_u64().unwrap() > 0,
        "report: {moved_in}"
    );
    assert!(has_base_config_note(&moved_in), "report: {moved_in}");

    // Renamed away: the base revision's `ignore` still applies.
    let moved_out = branch_config_case(&[(".brakecheck.toml", ignore_pkg)], |root| {
        git(root, &["mv", ".brakecheck.toml", "settings.toml"]);
    });
    assert_eq!(moved_out["total_candidates"], 0, "report: {moved_out}");
    assert!(has_base_config_note(&moved_out), "report: {moved_out}");

    // Untouched config: used as is, with no note.
    let untouched = branch_config_case(&[(".brakecheck.toml", ignore_pkg)], |_| {});
    assert_eq!(untouched["total_candidates"], 0, "report: {untouched}");
    assert!(!has_base_config_note(&untouched), "report: {untouched}");
}

#[test]
fn config_base_that_looks_like_an_option_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    let target = root.join("pwned.txt");
    write_file(
        root,
        ".brakecheck.toml",
        &format!("base = '--output={}'\n", target.display()),
    );
    write_file(root, "a.py", "x = 1\n");
    commit_all(root, "init");

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .arg("-C")
        .arg(root)
        .env_remove("GITHUB_BASE_REF")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("invalid git diff range"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!target.exists(), "git diff --output created a file!");
}

#[test]
fn default_branch_with_only_unrelated_dirt_checks_the_last_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(root, "NOTES.md", "notes\n");
    write_file(root, "pkg/a.py", "def a():\n    return 1\n");
    commit_all(root, "init");
    write_file(root, "pkg/a.py", GUARDED_PY);
    commit_all(root, "logic");

    let (_, clean) = run_json(root, cache.path(), &["--dry-run"]);
    assert_eq!(clean["diff_range"], "HEAD~1..HEAD", "report: {clean}");
    assert!(
        clean["total_candidates"].as_u64().unwrap() > 0,
        "report: {clean}"
    );

    write_file(root, "NOTES.md", "notes, edited\n");
    let (_, noisy) = run_json(root, cache.path(), &["--dry-run"]);
    assert_eq!(noisy["diff_range"], "HEAD~1..HEAD", "report: {noisy}");
    assert_eq!(noisy["total_candidates"], clean["total_candidates"]);
}

#[test]
fn working_tree_runs_still_use_the_config_being_edited() {
    // The base-revision rule is for branch/PR diffs. A developer tuning `.brakecheck.toml`
    // locally must see the new settings take effect.
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(root, "pkg/a.py", "def a():\n    return 1\n");
    write_file(root, ".brakecheck.toml", "# no settings yet\n");
    commit_all(root, "init");

    write_file(root, "pkg/a.py", GUARDED_PY);
    write_file(root, ".brakecheck.toml", "ignore = [\"pkg/**\"]\n");
    // `--uncommitted`, and a single ref (`git diff main` ends at the working tree, not a commit).
    for scope in ["--uncommitted", "main"] {
        let (_, report) = run_json(root, cache.path(), &[scope, "--dry-run"]);
        assert_eq!(report["total_candidates"], 0, "{scope}: {report}");
        assert!(!has_base_config_note(&report), "{scope}: {report}");
    }
}

#[test]
fn diff_mode_skip_detection_ignores_fit_calls_and_conditional_skips() {
    // P1-1: substring matching raised HIGH `test-skipped` on `model.fit(X, y)`,
    // `if testing.Short() { t.Skip() }` and Playwright's `test.skip(cond, reason)`.
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(
        root,
        "tests/test_model.py",
        "def test_trains():\n    assert score() > 0.9\n",
    );
    write_file(
        root,
        "pkg/slow_test.go",
        "package pkg\n\nimport \"testing\"\n\nfunc TestFast(t *testing.T) {\n\tif got() != 1 {\n\t\tt.Fatal(\"bad\")\n\t}\n}\n",
    );
    commit_all(root, "init");

    // 1. scikit-learn style `.fit(` in a tracked Python test.
    write_file(
        root,
        "tests/test_model.py",
        "def test_trains():\n    model.fit(X, y)\n    assert score() > 0.9\n",
    );
    // 2. Conditional Go skip in a tracked file, next to a real unconditional one.
    write_file(
        root,
        "pkg/slow_test.go",
        "package pkg\n\nimport \"testing\"\n\nfunc TestFast(t *testing.T) {\n\tif testing.Short() { t.Skip(\"slow\") }\n\tif got() != 1 {\n\t\tt.Fatal(\"bad\")\n\t}\n}\n\nfunc TestOff(t *testing.T) {\n\tt.Skip(\"disabled\")\n\tt.Fatal(\"never\")\n}\n",
    );
    // 3. Playwright conditional skip in a brand-new (untracked) spec, next to a real one.
    write_file(
        root,
        "e2e/login.spec.ts",
        "import { test, expect } from '@playwright/test';\n\ntest('logs in', async ({ page, browserName }) => {\n  test.skip(browserName === 'webkit', 'flaky');\n  // test.skip('old note', () => {});\n  expect(await page.title()).toBe('Home');\n});\n\ntest.skip('disabled', async ({ page }) => {\n  expect(await page.title()).toBe('Home');\n});\n",
    );

    let (_, report) = run_json(root, cache.path(), &["--uncommitted", "--dry-run"]);
    let mut skipped: Vec<(String, u64)> = report["hollow_findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["kind"] == "test-skipped")
        .map(|f| {
            (
                f["file"].as_str().unwrap().to_string(),
                f["line"].as_u64().unwrap(),
            )
        })
        .collect();
    skipped.sort();
    assert_eq!(
        skipped,
        vec![
            ("e2e/login.spec.ts".to_string(), 9),
            ("pkg/slow_test.go".to_string(), 13),
        ],
        "only the two unconditional skips may be reported: {report}"
    );
}

#[test]
fn generated_header_on_hand_written_code_is_reported_not_silent() {
    // P1-2: `// auto-generated` in the first lines switched mutation testing off for the file
    // with no finding and no mention anywhere.
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(root, "src/helpers.py", "def a():\n    return 1\n");
    write_file(root, "src/token_gen.py", "def t():\n    return 1\n");
    write_file(root, "src/auth.py", "def b():\n    return 1\n");
    commit_all(root, "init");

    write_file(
        root,
        "src/helpers.py",
        &format!("# auto-generated helpers\n{GUARDED_PY}"),
    );
    // Not a codegen name, and an existing file.
    write_file(
        root,
        "src/token_gen.py",
        &format!("# @generated\n{GUARDED_PY}"),
    );
    // A hand-written file moved under a codegen path does not become generated.
    std::fs::create_dir_all(root.join("src/generated")).unwrap();
    git(root, &["mv", "src/auth.py", "src/generated/auth.py"]);
    write_file(
        root,
        "src/generated/auth.py",
        "# @generated\ndef b():\n    return 1\n",
    );
    git(root, &["add", "src/generated/auth.py"]);
    write_file(
        root,
        "src/generated/types.py",
        &format!("# @generated\n{GUARDED_PY}"),
    );
    write_file(root, "src/fresh.py", &format!("# @generated\n{GUARDED_PY}"));
    // Not code: no finding.
    write_file(root, "NOTES.md", "# auto-generated notes\n");

    let (code, report) = run_json(
        root,
        cache.path(),
        &["--uncommitted", "--dry-run", "--fail-on-hollow"],
    );
    assert_eq!(code, Some(1), "report: {report}");
    let mut flagged: Vec<(&str, &str)> = report["hollow_findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["kind"] == "suppression-added")
        .map(|f| (f["file"].as_str().unwrap(), f["severity"].as_str().unwrap()))
        .collect();
    flagged.sort();
    assert_eq!(
        flagged,
        vec![
            ("src/fresh.py", "medium"),
            ("src/generated/auth.py", "high"),
            ("src/generated/types.py", "medium"),
            ("src/helpers.py", "high"),
            ("src/token_gen.py", "high"),
        ],
        "an existing or moved file is HIGH, a new file MED even on a codegen path: {report}"
    );
    let warnings = report["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| {
            let w = w.as_str().unwrap();
            w.contains("generated code") && w.contains("src/helpers.py")
        }),
        "skipped files must be listed: {report}"
    );
}

#[test]
fn moving_a_test_file_out_of_the_test_path_is_reported() {
    // P1-3: `git mv tests/model_test.py disabled/model_checks.py` stops the runner collecting
    // the tests and used to produce 0 findings.
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(
        root,
        "tests/model_test.py",
        "def test_model():\n    assert build() == 1\n\ndef test_other():\n    assert build() != 2\n",
    );
    write_file(
        root,
        "tests/keep_test.py",
        "def test_keep():\n    assert keep() == 7\n\ndef test_keep_again():\n    assert keep() != 8\n",
    );
    commit_all(root, "init");

    std::fs::create_dir_all(root.join("disabled")).unwrap();
    std::fs::create_dir_all(root.join("tests/unit")).unwrap();
    git(
        root,
        &["mv", "tests/model_test.py", "disabled/model_checks.py"],
    );
    git(
        root,
        &["mv", "tests/keep_test.py", "tests/unit/keep_test.py"],
    );

    for scope in ["--staged", "--uncommitted"] {
        let (code, report) = run_json(
            root,
            cache.path(),
            &[scope, "--dry-run", "--fail-on-hollow"],
        );
        assert_eq!(code, Some(1), "{scope}: {report}");
        let deleted: Vec<&str> = report["hollow_findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["kind"] == "test-deleted" && f["severity"] == "high")
            .map(|f| f["file"].as_str().unwrap())
            .collect();
        assert_eq!(deleted, vec!["tests/model_test.py"], "{scope}: {report}");
    }
}

#[test]
fn tests_rs_tests_py_and_deno_test_files_are_audited_not_mutated() {
    // P1-4: these were classed as source, so they got mutants and no integrity audit.
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_main_repo(root);
    write_file(root, "README.md", "x\n");
    commit_all(root, "init");

    write_file(
        root,
        "rs/src/foo/tests.rs",
        "use super::*;\n\n#[test]\nfn hollow_rs() {\n    setup();\n}\n",
    );
    write_file(
        root,
        "rs/src/foo/mod.rs",
        "#[cfg(test)]\nmod tests;\n\npub fn setup() -> bool {\n    true\n}\n\n#[test]\nfn loose() {\n    setup();\n}\n",
    );
    write_file(
        root,
        "shop/tests.py",
        "from django.test import TestCase\n\nclass CartTests(TestCase):\n    def test_hollow_py(self):\n        build_cart()\n",
    );
    write_file(
        root,
        "math_test.ts",
        "Deno.test(\"hollow deno\", () => {\n  add(1, 2);\n});\n",
    );

    let (_, report) = run_json(root, cache.path(), &["--uncommitted", "--dry-run"]);
    let files = survivor_files(&report);
    assert_eq!(
        files,
        vec!["rs/src/foo/mod.rs"],
        "only the production fn may get a mutant: {report}"
    );
    assert_eq!(report["survivors"][0]["line"], 5, "report: {report}");
    let hollow: Vec<&str> = report["hollow_findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["kind"] == "zero-assertions")
        .map(|f| f["test_name"].as_str().unwrap())
        .collect();
    for name in ["hollow_rs", "loose", "test_hollow_py", "hollow deno"] {
        assert!(hollow.contains(&name), "`{name}` not audited: {report}");
    }
}

#[test]
fn killed_in_place_run_is_recovered_before_the_next_run_reads_sources() {
    // P1-6: `recover_if_needed` was never called outside tests, so after a SIGKILL the next
    // default run diffed and mutated the instrumented text left in the working tree.
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let instrumented =
        "def clamp(x):\n    if LEFTOVER_PROBE(1) and x < 0:\n        return 0\n    return x\n";
    write_file(root, "app.py", instrumented);
    write_file(root, ".brakecheck/backups/app.bak", GUARDED_PY);
    write_file(
        root,
        ".brakecheck/journal.json",
        r#"{"entries":[{"rel_path":"app.py","backup_file":"app.bak"}]}"#,
    );
    // Lock left behind by the dead run.
    write_file(root, ".brakecheck/lock", "999999999\n");

    let (code, report) = run_json(root, cache.path(), &["--files", "app.py", "--dry-run"]);
    assert_eq!(code, Some(0), "report: {report}");
    assert_eq!(
        std::fs::read_to_string(root.join("app.py")).unwrap(),
        GUARDED_PY,
        "originals must be restored before the run"
    );
    assert!(
        !root.join(".brakecheck").exists(),
        "stale state must be cleaned up"
    );
    assert!(
        report["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("Restored 1 file(s)")),
        "report: {report}"
    );
    for s in report["survivors"].as_array().unwrap() {
        assert!(
            !s["original"].as_str().unwrap().contains("LEFTOVER_PROBE"),
            "mutants must come from the restored source: {report}"
        );
    }
}

#[test]
fn startup_recovery_refuses_to_run_over_a_file_edited_since_the_crash() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_file(root, "app.py", "USER_EDITED_AFTER_CRASH = True\n");
    write_file(root, ".brakecheck/backups/app.bak", GUARDED_PY);
    write_file(
        root,
        ".brakecheck/journal.json",
        r#"{"entries":[{"rel_path":"app.py","backup_file":"app.bak","instrumented_sha256":"0000000000000000000000000000000000000000000000000000000000000000"}]}"#,
    );

    // Default (isolated) mode and a dry run: neither goes through the in-place guard.
    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .arg("-C")
        .arg(root)
        .args(["--files", "app.py", "--dry-run"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("externally modified"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(root.join("app.py")).unwrap(),
        "USER_EDITED_AFTER_CRASH = True\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join(".brakecheck/backups/app.bak")).unwrap(),
        GUARDED_PY
    );
}

#[test]
fn a_live_in_place_run_blocks_other_runs_instead_of_being_recovered() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let instrumented = "INSTRUMENTED = True\n";
    write_file(root, "app.py", instrumented);
    write_file(root, ".brakecheck/backups/app.bak", GUARDED_PY);
    write_file(
        root,
        ".brakecheck/journal.json",
        r#"{"entries":[{"rel_path":"app.py","backup_file":"app.bak"}]}"#,
    );
    // This test process holds the OS lock, as a live run would.
    write_file(root, ".brakecheck/lock", "12345\n");
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join(".brakecheck/lock"))
        .unwrap();
    held.try_lock().unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .arg("-C")
        .arg(root)
        .args(["--files", "app.py", "--dry-run"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("instrumenting this repo in place"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(root.join("app.py")).unwrap(),
        instrumented,
        "a live run's files must not be touched"
    );
    assert!(root.join(".brakecheck/journal.json").exists());

    // A lock with no journal means no source is instrumented (the other run is between
    // groups), so reading the tree is safe and the lock is left alone.
    std::fs::remove_file(root.join(".brakecheck/journal.json")).unwrap();
    std::fs::remove_dir_all(root.join(".brakecheck/backups")).unwrap();
    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .arg("-C")
        .arg(root)
        .args(["--files", "app.py", "--dry-run"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        root.join(".brakecheck/lock").exists(),
        "a live lock must be left alone"
    );
    drop(held);
}

#[test]
fn report_written_outside_the_repo_keeps_the_result_cache_valid() {
    // The GitHub Action runs brakecheck twice (Markdown, then JSON for review comments). With
    // the first report written into the workspace, `git status` changed and the second run
    // repeated the whole mutation run. The action now writes both outside the workspace.
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let reports = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let py = if cfg!(windows) { "python" } else { "python3" };
    let cmd = format!("{py} -c \"pass\"");
    init_main_repo(root);
    write_file(root, "pkg/a.py", "def a():\n    return 1\n");
    commit_all(root, "init");
    write_file(root, "pkg/a.py", GUARDED_PY);
    commit_all(root, "logic");

    let md_path = reports.path().join("brakecheck-report.md");
    let md = Command::cargo_bin("brakecheck")
        .unwrap()
        .arg("-C")
        .arg(root)
        .args(["HEAD~1..HEAD", "--cmd", &cmd, "--format", "markdown", "-o"])
        .arg(&md_path)
        .env_remove("GITHUB_BASE_REF")
        .env("XDG_CACHE_HOME", cache.path())
        .output()
        .unwrap();
    assert!(
        md.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&md.stderr)
    );
    assert!(md_path.exists());

    let (_, second) = run_json(root, cache.path(), &["HEAD~1..HEAD", "--cmd", &cmd]);
    assert_eq!(second["cache_hit"], true, "report: {second}");

    // The old layout: a report inside the workspace invalidates the cache.
    write_file(root, "brakecheck-report.md", "report\n");
    let (_, third) = run_json(root, cache.path(), &["HEAD~1..HEAD", "--cmd", &cmd]);
    assert!(third.get("cache_hit").is_none(), "report: {third}");
}
