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
fn python_repo_catches_untested_guard_and_restores_files_byte_for_byte() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("pkg/__init__.py"), "").unwrap();
    std::fs::write(root.join("pkg/calc.py"), "def fee(x):\n    return x\n").unwrap();
    std::fs::write(
        root.join("tests/test_calc.py"),
        "import unittest\nfrom pkg.calc import fee\nclass T(unittest.TestCase):\n    def test_ok(self):\n        self.assertEqual(fee(10), 10)\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    let new_src = "\
def fee(amount, is_vip=False):
    if amount <= 0:
        raise ValueError('negative')
    if is_vip:
        return 0
    return amount + 5
";
    std::fs::write(root.join("pkg/calc.py"), new_src).unwrap();
    std::fs::write(
        root.join("tests/test_calc.py"),
        "import unittest\nfrom pkg.calc import fee\nclass T(unittest.TestCase):\n    def test_regular(self):\n        self.assertEqual(fee(10), 15)\n",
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
            "--fail-under",
            "90",
        ])
        .output()
        .unwrap();

    // Gate must fail because amount <= 0 and is_vip guards are untested!
    assert_eq!(output.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["survived_count"].as_u64().unwrap() >= 2);
    assert!(report["killed"].as_u64().unwrap() >= 1);

    // Original source file must be restored byte-for-byte, and .brakecheck cleaned up!
    assert_eq!(
        std::fs::read_to_string(root.join("pkg/calc.py")).unwrap(),
        new_src
    );
    assert!(!root.join(".brakecheck").exists());
}

#[test]
fn js_node_test_repo_catches_untested_guard_and_hollow_test() {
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
        "export function canDelete(role) { return role === 'admin'; }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("tests/auth.test.js"),
        "import test from 'node:test';\nimport assert from 'node:assert/strict';\nimport { canDelete } from '../src/auth.js';\ntest('admin', () => { assert.equal(canDelete('admin'), true); });\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);

    let new_auth = "\
export function canDelete(role, locked) {
  if (locked) return false;
  if (role !== 'admin') return false;
  return true;
}
";
    std::fs::write(root.join("src/auth.js"), new_auth).unwrap();
    std::fs::write(
        root.join("tests/auth.test.js"),
        "\
import test from 'node:test';
import assert from 'node:assert/strict';
import { canDelete } from '../src/auth.js';

test('admin allowed', () => {
  assert.equal(canDelete('admin', false), true);
});

test('smoke call with zero assertions', () => {
  canDelete('guest', true);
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
    assert!(report["survived_count"].as_u64().unwrap() >= 2);
    assert_eq!(report["hollow_findings"].as_array().unwrap().len(), 1);
    assert_eq!(
        std::fs::read_to_string(root.join("src/auth.js")).unwrap(),
        new_auth
    );
}

#[test]
fn rust_compile_once_schemata_catches_untested_guard() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"mini_rs\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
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
pub fn discount(price: i32, vip: bool) -> i32 {
    if price < 0 {
        return 0;
    }
    if vip {
        return price - 20;
    }
    price
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regular_price() {
        assert_eq!(discount(100, false), 100);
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
    assert_eq!(
        std::fs::read_to_string(root.join("src/lib.rs")).unwrap(),
        new_rs
    );
}

#[test]
fn mcp_stdio_initialize_and_tools_list() {
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        "\n"
    );
    let output = Command::cargo_bin("brakecheck")
        .unwrap()
        .arg("mcp")
        .write_stdin(input)
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2);
    let r1: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    let r2: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(r1["result"]["serverInfo"]["name"], "brakecheck");
    let tools = r2["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], "verify_diff_tests");
}

#[test]
fn isolated_mode_markdown_and_sarif_outputs_work_cleanly() {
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

    // Isolated mode with Markdown output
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
    assert!(md.contains("## brakecheck"), "md:\n{md}");
    assert!(md.contains("guard-delete"), "md:\n{md}");

    // SARIF 2.1.0 output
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
}

#[test]
fn recover_command_restores_files_from_orphaned_journal() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let orig = "def ok():\n    return 42\n";
    std::fs::write(root.join("app.py"), "CORRUPTED_BY_SIGKILL").unwrap();
    std::fs::create_dir_all(root.join(".brakecheck/backups")).unwrap();
    std::fs::write(root.join(".brakecheck/backups/app.bak"), orig).unwrap();
    std::fs::write(
        root.join(".brakecheck/journal.json"),
        r#"{"entries":[{"rel_path":"app.py","backup_file":"app.bak"}]}"#,
    )
    .unwrap();

    let out = Command::cargo_bin("brakecheck")
        .unwrap()
        .args(["recover", "-C", root.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(std::fs::read_to_string(root.join("app.py")).unwrap(), orig);
    assert!(!root.join(".brakecheck").exists());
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
