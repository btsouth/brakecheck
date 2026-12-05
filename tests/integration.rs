use assert_cmd::Command;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command as StdCmd;
use std::sync::{Mutex, OnceLock};

/// The brakecheck binary with a result cache of its own for each test (`XDG_CACHE_HOME`, which
/// brakecheck reads first on every OS), emptied the first time the test uses it. A test suite run
/// inside a brakecheck run (brakecheck on brakecheck) then never replays or holds the outer run's
/// cache. Runs within one test share it, as a user's runs would; a test that passes its own
/// `XDG_CACHE_HOME` overrides it. Go's build cache also defaults to `XDG_CACHE_HOME`, so it is
/// pinned where it was, to keep Go fixtures from rebuilding the standard library.
fn brakecheck_cmd() -> Result<Command, assert_cmd::cargo::CargoError> {
    let mut cmd = Command::cargo_bin("brakecheck")?;
    cmd.env("XDG_CACHE_HOME", test_cache_dir());
    if let Some(go_cache) = go_build_cache() {
        cmd.env("GOCACHE", go_cache);
    }
    Ok(cmd)
}

/// `<target>/tmp/bc-cache/<test name>`. Tests run on threads named after them; with one test
/// thread libtest may run them all on `main`, and they then share one directory.
fn test_cache_dir() -> PathBuf {
    static EMPTIED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let name = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .replace("::", "-");
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("bc-cache")
        .join(&name);
    if EMPTIED.lock().unwrap().insert(name) {
        let _ = std::fs::remove_dir_all(&dir);
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn go_build_cache() -> Option<&'static str> {
    static GOCACHE: OnceLock<Option<String>> = OnceLock::new();
    GOCACHE
        .get_or_init(|| {
            if std::env::var_os("GOCACHE").is_some() {
                return None;
            }
            let out = StdCmd::new("go").args(["env", "GOCACHE"]).output().ok()?;
            let dir = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (out.status.success() && !dir.is_empty()).then_some(dir)
        })
        .as_deref()
}

/// Each test gets its own brakecheck cache, so a cached result can only come from the same test.
#[test]
fn integration_runs_use_a_cache_of_their_own() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("app.py"), CLAMP_PY).unwrap();
    std::fs::write(root.join("check.py"), CLAMP_CHECK_PY).unwrap();
    let cache = test_cache_dir();
    assert!(cache.starts_with(env!("CARGO_TARGET_TMPDIR")), "{cache:?}");
    assert!(
        cache.ends_with("integration_runs_use_a_cache_of_their_own") || cache.ends_with("main"),
        "{cache:?}"
    );
    let cmd = format!("{} check.py", py_bin());
    let out = brakecheck_cmd()
        .unwrap()
        .arg("-C")
        .arg(root)
        .args(["--files", "app.py", "--cmd", &cmd, "--format", "json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let entries = walk_files(&cache.join("brakecheck"));
    assert!(!entries.is_empty(), "nothing cached under {cache:?}");
}

fn walk_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk_files(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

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
    let output = brakecheck_cmd().unwrap().arg("--demo").output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("10 scored (1 uncovered)"),
        "stdout:\n{stdout}"
    );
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

    let output = brakecheck_cmd()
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

    let output = brakecheck_cmd()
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

    let output = brakecheck_cmd()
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

    let output = brakecheck_cmd()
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
    let bad = brakecheck_cmd()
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
    let sub = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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
fn the_same_warning_from_two_runner_groups_is_reported_once() {
    // A Python group and a JS group whose tests load the changed code but never call it: each
    // group warns that no mutant site was reached, with the same text. The report lists it once.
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
        "import unittest\nfrom pkg.p import p\nclass T(unittest.TestCase):\n    def test_p(self):\n        self.assertTrue(callable(p))\n",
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
        "import test from 'node:test';\nimport assert from 'node:assert/strict';\nimport { w } from '../src/w.js';\ntest('w', () => { assert.equal(typeof w, 'function'); });\n",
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

    let out = brakecheck_cmd()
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
    let report: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: stderr: {}", String::from_utf8_lossy(&out.stderr)));
    assert!(
        report["runner"].as_str().unwrap().contains('+'),
        "both groups must run: {report}"
    );
    let unreached: Vec<&str> = report["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|w| w.as_str())
        .filter(|w| w.starts_with("0 mutant sites were reached during baseline"))
        .collect();
    assert_eq!(unreached.len(), 1, "report: {report}");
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

    let md_out = brakecheck_cmd()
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

    let sarif_out = brakecheck_cmd()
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
    let mcp_out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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
    let dry = brakecheck_cmd()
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
    let survivors = dry_report["candidates"].as_array().unwrap();
    // Line 3 (`if x == 0:`) was suppressed by `# brakecheck:ignore`, while line 5 (`if x < 0:`) remains!
    assert!(!survivors.iter().any(|s| s["line"].as_u64() == Some(3)));
    assert!(survivors.iter().any(|s| s["line"].as_u64() == Some(5)));

    // Real execution with `--files` (no git repo) catches the untested `x < 0` guard!
    let real = brakecheck_cmd()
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
    let out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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
    let dup = brakecheck_cmd()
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
    let out = brakecheck_cmd()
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
    let out = brakecheck_cmd()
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
    let out = brakecheck_cmd()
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
    let out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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
    let out2 = brakecheck_cmd()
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
    let out = brakecheck_cmd()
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
    let custom_out = brakecheck_cmd()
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
    let builtin_out = brakecheck_cmd()
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "app.py",
            "--no-cache",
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

    let out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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

    let e2e_log = std::fs::read_to_string(root.join("e2e-runs.log")).unwrap();
    let e2e_mutants: Vec<&str> = e2e_log.lines().filter(|line| *line != "baseline").collect();
    let focus = report["killed_mutants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| {
            m["kind"] == "call-delete"
                && m["original"]
                    .as_str()
                    .is_some_and(|s| s.trim_end_matches(';') == "heading.focus()")
        })
        .expect("the browser check catches losing heading.focus()");
    let focus_id = focus["id"].as_u64().unwrap().to_string();
    assert!(report["tested"].as_u64().unwrap() > 1);
    assert!(!e2e_mutants.is_empty(), "{report}");
    assert!(
        e2e_mutants.iter().all(|id| *id == focus_id),
        "step 2 should only run the mutant that step 1 missed: runs={e2e_log}, report={report}"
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

    let out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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
    let only_out = brakecheck_cmd()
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
    let cached_out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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
    let out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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

    let dry1 = brakecheck_cmd()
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
    let key1 = r1["candidates"][0]["key"].as_str().unwrap().to_string();

    // Insert lines above `def f(x)` -> key must stay identical!
    std::fs::write(
        root.join("pkg/a.py"),
        "# comment line 1\n# comment line 2\n\ndef f(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();
    let dry2 = brakecheck_cmd()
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
    let key2 = r2["candidates"][0]["key"].as_str().unwrap().to_string();
    assert_eq!(key1, key2, "key must survive edits above the mutant");

    // Unmatched `--only` MUST fail with exit 2 (never exit 0)!
    let bad = brakecheck_cmd()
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
    let run1 = brakecheck_cmd()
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
    let run2 = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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
    let go_out = brakecheck_cmd()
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
    let mcp_out = brakecheck_cmd()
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

    let run1 = brakecheck_cmd()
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
    let acc = brakecheck_cmd()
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
    let run2 = brakecheck_cmd()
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
    let diff_out = brakecheck_cmd()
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
    let dir_out = brakecheck_cmd()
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
    let glob_out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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
    let diff_out = brakecheck_cmd()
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
    let diff_line7_key = dr["candidates"]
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
    let full_out = brakecheck_cmd()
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
    let full_line2_key = fr["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["line"] == 2 && m["kind"] == "boundary-flip")
        .unwrap()["key"]
        .as_str()
        .unwrap()
        .to_string();
    let full_line7_key = fr["candidates"]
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
    let typo = brakecheck_cmd()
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
    let clean = brakecheck_cmd()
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
    let sub = brakecheck_cmd()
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
    let abs = brakecheck_cmd()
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

    let diff_out = brakecheck_cmd()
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
    let glob_out = brakecheck_cmd()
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
    let short_key = brakecheck_cmd()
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

    let out = brakecheck_cmd()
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
    let rs_out = brakecheck_cmd()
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
    let mixed = brakecheck_cmd()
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

    let audit = brakecheck_cmd()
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

    let diff_out = brakecheck_cmd()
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

/// Leave `app.py` the way a SIGKILLed in-place run does: instrumented on disk, with the
/// real source in `.brakecheck/backups` and a journal that records the instrumented hash.
fn write_killed_in_place_run(root: &Path, real: &str) {
    use sha2::Digest;
    let mut instrumented = String::from("import os\n");
    for i in 0..20 {
        instrumented.push_str(&format!(
            "def mutant_guard_{i}(x):\n    if os.environ.get('BRAKECHECK_ACTIVE') == '{i}' and x > {i}:\n        return x - {i}\n    return x\n"
        ));
    }
    let hash: String = sha2::Sha256::digest(instrumented.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    std::fs::write(root.join("app.py"), &instrumented).unwrap();
    std::fs::create_dir_all(root.join(".brakecheck/backups")).unwrap();
    std::fs::write(root.join(".brakecheck/backups/app.bak"), real).unwrap();
    std::fs::write(
        root.join(".brakecheck/journal.json"),
        format!(
            r#"{{"entries":[{{"rel_path":"app.py","backup_file":"app.bak","instrumented_sha256":"{hash}"}}]}}"#
        ),
    )
    .unwrap();
}

fn assert_recovered_run(out: &std::process::Output, root: &Path, real: &str) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("panicked"), "run panicked: {stderr}");
    assert!(out.status.success(), "stderr: {stderr}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["source_files"], 1, "report: {report}");
    assert!(
        report["tested"].as_u64().unwrap() > 0,
        "expected mutants from the real source: {report}"
    );
    assert_eq!(std::fs::read_to_string(root.join("app.py")).unwrap(), real);
    assert!(
        !root.join(".brakecheck").exists(),
        "leftover state: {:?}",
        std::fs::read_dir(root.join(".brakecheck"))
            .map(|d| d.flatten().map(|e| e.path()).collect::<Vec<_>>())
    );
}

const REAL_APP_PY: &str = "def f(x):\n    if x < 0:\n        return 0\n    return x\n";

#[test]
fn in_place_run_recovers_killed_run_before_computing_mutants() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_killed_in_place_run(root, REAL_APP_PY);

    let out = brakecheck_cmd()
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "app.py",
            "--in-place",
            "--no-cache",
            "--cmd",
            if cfg!(windows) {
                "python -c \"import app\""
            } else {
                "python3 -c \"import app\""
            },
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_recovered_run(&out, root, REAL_APP_PY);
}

#[test]
fn diff_run_recovers_killed_run_before_reading_diff() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("app.py"), "def f(x):\n    return x\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);
    write_killed_in_place_run(root, REAL_APP_PY);

    let out = brakecheck_cmd()
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--no-cache",
            "--cmd",
            if cfg!(windows) {
                "python -c \"import app\""
            } else {
                "python3 -c \"import app\""
            },
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_recovered_run(&out, root, REAL_APP_PY);
}

fn killed_run_repo() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("app.py"), "def f(x):\n    return x\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);
    write_killed_in_place_run(root, REAL_APP_PY);
    tmp
}

#[test]
fn static_audit_recovers_killed_run_first() {
    let tmp = killed_run_repo();
    let root = tmp.path();
    brakecheck::run_static_audit_only(root, None).unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("app.py")).unwrap(),
        REAL_APP_PY
    );
    assert!(!root.join(".brakecheck").exists());
}

#[test]
fn whole_repo_audit_recovers_killed_run_first() {
    let tmp = killed_run_repo();
    let root = tmp.path();
    brakecheck::run_whole_repo_audit(&brakecheck::WholeRepoAuditOptions {
        dir: root.to_path_buf(),
        paths: Vec::new(),
        fail_on_hollow: false,
        fail_under: None,
        include_suppressions: false,
    })
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("app.py")).unwrap(),
        REAL_APP_PY
    );
    assert!(!root.join(".brakecheck").exists());
}

/// Names git C-quotes even with `core.quotePath=false`. Not valid file names on Windows.
#[cfg(unix)]
#[test]
fn files_with_quoted_names_are_mutated_and_audited() {
    fn write(root: &Path, rel: &str, content: &str) {
        let full = root.join(rel);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, content).unwrap();
    }
    fn dry_run(root: &Path, cache: &Path, extra: &[&str]) -> serde_json::Value {
        let out = brakecheck_cmd()
            .unwrap()
            .arg("-C")
            .arg(root)
            .args(extra)
            .args(["--dry-run", "--format", "json"])
            .env_remove("GITHUB_BASE_REF")
            .env("XDG_CACHE_HOME", cache)
            .output()
            .unwrap();
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "no JSON report ({e}): {}",
                String::from_utf8_lossy(&out.stderr)
            )
        })
    }
    fn survivor_files(report: &serde_json::Value) -> Vec<String> {
        report["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["file"].as_str().unwrap().to_string())
            .collect()
    }
    let guarded = "def clamp(x):\n    if x < 0:\n        return 0\n    return x\n";
    let quoted_py = "pkg/say \"hi\"\\back.py";
    let quoted_test = "tests/test_\"q\".py";
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"]);
    write(root, "pkg/a.py", "def a():\n    return 1\n");
    write(root, quoted_test, "def test_a():\n    assert a() == 1\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "init"]);
    git(root, &["checkout", "-q", "-b", "feature"]);
    write(root, quoted_py, guarded);
    write(
        root,
        quoted_test,
        "import pytest\n\n@pytest.mark.skip(reason=\"later\")\ndef test_a():\n    assert a() == 1\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "work"]);

    let report = dry_run(root, cache.path(), &["main...HEAD"]);
    assert!(
        survivor_files(&report).contains(&quoted_py.to_string()),
        "report: {report}"
    );
    let skipped = report["hollow_findings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| {
            f["file"].as_str() == Some(quoted_test) && f["kind"].as_str() == Some("test-skipped")
        });
    assert!(skipped, "report: {report}");

    // An untracked file whose name git quotes is still read as new code.
    let tab_py = "pkg/tab\there.py";
    write(root, tab_py, guarded);
    let report = dry_run(root, cache.path(), &["--uncommitted"]);
    assert!(
        survivor_files(&report).contains(&tab_py.to_string()),
        "report: {report}"
    );
}

/// A suite that is only safe to run one copy at a time: `test_a` takes a lock outside the tree
/// (the way real suites share a port, a database or a fixed temp path) and holds it for a
/// moment. `test_b` is the only test that looks at the code under mutation.
fn write_python_suite_with_a_shared_lock(root: &Path) {
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("pkg/__init__.py"), "").unwrap();
    std::fs::write(root.join("pkg/calc.py"), "def f(x):\n    return x\n").unwrap();
    std::fs::write(
        root.join("tests/test_calc.py"),
        "\
import os, time, unittest
from pkg.calc import f

class T(unittest.TestCase):
    def test_a_takes_the_shared_lock(self):
        lock = os.path.join(os.environ['BC_TEST_SHARED_DIR'], 'lock')
        os.mkdir(lock)
        try:
            time.sleep(1.0)
        finally:
            os.rmdir(lock)

    def test_b_negative_is_clamped(self):
        f(500)  # reaches the upper guard without checking it, so its mutants run and survive
        self.assertEqual(f(-5), -1)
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
    return x
",
    )
    .unwrap();
}

fn run_json(root: &Path, shared: &Path, extra: &[&str]) -> (serde_json::Value, String) {
    let mut args = vec![
        "-C",
        root.to_str().unwrap(),
        "--uncommitted",
        "--no-cache",
        "--no-hollow",
        "--format",
        "json",
    ];
    args.extend_from_slice(extra);
    let out = brakecheck_cmd()
        .unwrap()
        .env("BC_TEST_SHARED_DIR", shared)
        .args(&args)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "stderr: {stderr}");
    (serde_json::from_slice(&out.stdout).unwrap(), stderr)
}

fn keys_of(list: &serde_json::Value) -> Vec<String> {
    let mut keys: Vec<String> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["key"].as_str().unwrap().to_string())
        .collect();
    keys.sort();
    keys
}

/// The false-kill bug: with several mutants running at once, a failure caused by the other
/// copies of the suite was recorded as a kill for whichever mutant was active. A parallel run
/// must now give the verdicts a serial run gives, and say what it retracted.
fn parallel_run_matches_serial_run(extra: &[&str], real_kill_names_test_b: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let shared = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    write_python_suite_with_a_shared_lock(&root);

    let mut serial_args = vec!["--workers", "1"];
    serial_args.extend_from_slice(extra);
    let (serial, _) = run_json(&root, &shared, &serial_args);
    let mut parallel_args = vec!["--workers", "4"];
    parallel_args.extend_from_slice(extra);
    let (parallel, _) = run_json(&root, &shared, &parallel_args);

    // The serial run is the reference: only the `x < 0` guard is tested.
    let serial_killed = keys_of(&serial["killed_mutants"]);
    let serial_survived = keys_of(&serial["survivors"]);
    assert!(!serial_killed.is_empty(), "serial: {serial}");
    assert!(!serial_survived.is_empty(), "serial: {serial}");
    assert_eq!(
        serial["killed"].as_u64().unwrap() as usize,
        serial_killed.len()
    );
    for k in serial["killed_mutants"].as_array().unwrap() {
        assert!(k["line"].as_u64().unwrap() <= 3, "serial: {serial}");
        assert!(k.get("confirmed").is_none(), "serial: {serial}");
        assert!(k["failure_line"].is_string(), "serial: {serial}");
        if real_kill_names_test_b {
            let test = k["failed_test"].as_str().unwrap();
            assert!(test.contains("test_b_negative_is_clamped"), "{test}");
        }
    }

    assert_eq!(
        keys_of(&parallel["killed_mutants"]),
        serial_killed,
        "parallel: {parallel}"
    );
    assert_eq!(
        keys_of(&parallel["survivors"]),
        serial_survived,
        "parallel: {parallel}"
    );
    assert_eq!(parallel["killed"], serial["killed"]);
    assert_eq!(parallel["score_pct"], serial["score_pct"]);
    // Every kill that survived the recheck failed again with nothing else running.
    for k in parallel["killed_mutants"].as_array().unwrap() {
        assert_eq!(k["confirmed"], true, "parallel: {parallel}");
        assert!(k["failure_line"].is_string(), "parallel: {parallel}");
        if real_kill_names_test_b {
            let test = k["failed_test"].as_str().unwrap();
            assert!(test.contains("test_b_negative_is_clamped"), "{test}");
        }
    }
    // The lock collision did happen, was retracted, and is on the record.
    let retracted: Vec<&serde_json::Value> = parallel["survivors"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s.get("unreproduced_failure").is_some())
        .collect();
    assert!(!retracted.is_empty(), "parallel: {parallel}");
    assert!(
        parallel["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("passed when rerun alone")),
        "parallel: {parallel}"
    );
}

#[test]
fn kills_seen_only_while_mutants_run_in_parallel_are_retracted() {
    // Built-in Python runner: pytest where installed (each kill is rechecked by rerunning the
    // failing test alone), unittest otherwise (the whole suite is rerun alone).
    parallel_run_matches_serial_run(&[], true);
}

/// The built-in unittest plan reruns a parallel kill's failing test alone (`-k`), not the whole
/// suite, and the verdicts equal the serial run's. The configured interpreter runs Python with
/// `-S`, so pytest is not importable and the built-in plan is unittest wherever this runs.
#[cfg(unix)]
#[test]
fn unittest_parallel_kills_are_rechecked_one_test_at_a_time() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let shared = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    let log = tmp.path().join("python-args");
    let wrapper = tmp.path().join("python-no-site");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nexec python3 -S \"$@\"\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    write_python_suite_with_a_shared_lock(&root);
    // Ignored by git, so the diff and the audit see the same change as without it.
    std::fs::write(
        root.join(".brakecheck.toml"),
        format!("python = {:?}\n", wrapper.to_string_lossy()),
    )
    .unwrap();
    std::fs::write(root.join(".git/info/exclude"), ".brakecheck.toml\n").unwrap();

    let (serial, _) = run_json(&root, &shared, &["--workers", "1"]);
    assert!(
        serial["runner"].as_str().unwrap().contains("-m unittest"),
        "serial: {serial}"
    );
    std::fs::remove_file(&log).unwrap();
    let (parallel, _) = run_json(&root, &shared, &["--workers", "4"]);
    assert_eq!(
        keys_of(&parallel["killed_mutants"]),
        keys_of(&serial["killed_mutants"]),
        "parallel: {parallel}"
    );
    assert_eq!(
        keys_of(&parallel["survivors"]),
        keys_of(&serial["survivors"]),
        "parallel: {parallel}"
    );
    for k in parallel["killed_mutants"].as_array().unwrap() {
        assert_eq!(k["confirmed"], true, "parallel: {parallel}");
        assert_eq!(
            k["failed_test"], "test_calc.T.test_b_negative_is_clamped",
            "parallel: {parallel}"
        );
    }
    // The kills that failed on the lock test were checked by running that test alone first.
    let runs = std::fs::read_to_string(&log).unwrap();
    assert!(
        runs.lines()
            .any(|l| l.contains("-s tests -t tests -p test_calc.py")
                && l.ends_with("-k *test_calc.T.test_a_takes_the_shared_lock")),
        "{runs}"
    );

    // Without the lock test every parallel kill names the real test, and that test alone,
    // failing again with the mutant, is what confirms it.
    std::fs::write(
        root.join("tests/test_calc.py"),
        "import unittest\nfrom pkg.calc import f\n\nclass T(unittest.TestCase):\n    def test_b_negative_is_clamped(self):\n        f(500)\n        self.assertEqual(f(-5), -1)\n",
    )
    .unwrap();
    std::fs::remove_file(&log).unwrap();
    let (parallel, _) = run_json(&root, &shared, &["--workers", "4"]);
    let killed = parallel["killed_mutants"].as_array().unwrap();
    assert!(!killed.is_empty(), "parallel: {parallel}");
    for k in killed {
        assert_eq!(k["confirmed"], true, "parallel: {parallel}");
    }
    let runs = std::fs::read_to_string(&log).unwrap();
    let single = "-k *test_calc.T.test_b_negative_is_clamped";
    // Per kill: once without a mutant (a confirmed kill's failed rerun may leave something
    // behind for the next one), then once with it.
    assert_eq!(
        runs.lines().filter(|l| l.ends_with(single)).count(),
        2 * killed.len(),
        "{runs}"
    );
}

#[test]
fn kills_seen_only_while_mutants_run_in_parallel_are_retracted_for_a_custom_command() {
    let py = if cfg!(windows) { "python" } else { "python3" };
    let cmd = format!("{py} -m unittest discover -f -s tests");
    parallel_run_matches_serial_run(&["--cmd", &cmd], true);
}

/// The recheck of parallel kills reports progress on stderr by the same rules as the mutation
/// phase: a plain line at the start and at the end when there is more than one to run, and
/// nothing for a single one.
#[test]
fn rechecking_parallel_kills_reports_progress_like_the_mutation_phase() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let shared = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    write_python_suite_with_a_shared_lock(&root);

    let (report, stderr) = run_json(&root, &shared, &["--workers", "4"]);
    let tested = report["tested"].as_u64().unwrap();
    let killed = report["killed_mutants"].as_array().unwrap().len();
    let retracted = report["survivors"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s.get("unreproduced_failure").is_some())
        .count();
    let rechecked = killed + retracted;
    assert!(rechecked > 1, "{report}");
    assert!(
        stderr.contains(&format!("brakecheck: running 0/{tested} mutants")),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "brakecheck: rechecking kills alone: 0/{rechecked}..."
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "brakecheck: rechecking kills alone: {rechecked}/{rechecked} ({killed} failed again, {retracted} passed alone, ETA 0s)"
        )),
        "{stderr}"
    );
    assert!(!stderr.contains('\r'), "no TTY redraws in a log: {stderr}");
    // The recheck line comes after the mutation phase is done.
    let mutants_done = stderr
        .find(&format!("{tested}/{tested} mutants"))
        .unwrap_or_else(|| panic!("{stderr}"));
    let recheck_start = stderr.find("rechecking kills alone: 0/").unwrap();
    assert!(mutants_done < recheck_start, "{stderr}");

    // One kill on its own: no mutation progress, and no recheck progress.
    let key = report["killed_mutants"][0]["key"].as_str().unwrap();
    let (one, one_err) = run_json(&root, &shared, &["--workers", "4", "--only", key]);
    assert_eq!(one["tested"].as_u64(), Some(1), "{one}");
    assert!(!one_err.contains("mutants ("), "{one_err}");
    assert!(!one_err.contains("rechecking kills alone"), "{one_err}");
}

#[test]
fn go_kills_seen_only_while_mutants_run_in_parallel_are_retracted() {
    let has_go = StdCmd::new("go")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !has_go {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let shared = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(root.join("go.mod"), "module example.com/demo\n\ngo 1.21\n").unwrap();
    std::fs::write(
        root.join("calc.go"),
        "package demo\n\nfunc Clamp(x int) int {\n\treturn x\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("calc_test.go"),
        "\
package demo

import (
\t\"os\"
\t\"path/filepath\"
\t\"testing\"
\t\"time\"
)

func TestASharedLock(t *testing.T) {
\tlock := filepath.Join(os.Getenv(\"BC_TEST_SHARED_DIR\"), \"lock\")
\tif err := os.Mkdir(lock, 0o755); err != nil {
\t\tt.Fatalf(\"lock is held: %v\", err)
\t}
\tdefer os.Remove(lock)
\ttime.Sleep(time.Second)
}

func TestBNegativeIsClamped(t *testing.T) {
\t_ = Clamp(500) // reaches the upper guard without checking it
\tif got := Clamp(-5); got != 0 {
\t\tt.Fatalf(\"got %d, want 0\", got)
\t}
}
",
    )
    .unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "init"]);
    std::fs::write(
        root.join("calc.go"),
        "\
package demo

func Clamp(x int) int {
\tif x < 0 {
\t\treturn 0
\t}
\tif x > 100 {
\t\treturn 100
\t}
\treturn x
}
",
    )
    .unwrap();
    // The baseline itself must hold: `Clamp(-5)` is 0 only after the change above.
    let (serial, _) = run_json(&root, &shared, &["--workers", "1"]);
    let (parallel, _) = run_json(&root, &shared, &["--workers", "4"]);
    assert!(
        serial["runner"].as_str().unwrap().contains("compiled once"),
        "serial: {serial}"
    );
    let serial_killed = keys_of(&serial["killed_mutants"]);
    assert!(!serial_killed.is_empty(), "serial: {serial}");
    assert!(
        !keys_of(&serial["survivors"]).is_empty(),
        "serial: {serial}"
    );
    assert_eq!(
        keys_of(&parallel["killed_mutants"]),
        serial_killed,
        "parallel: {parallel}"
    );
    assert_eq!(
        keys_of(&parallel["survivors"]),
        keys_of(&serial["survivors"]),
        "parallel: {parallel}"
    );
    for k in parallel["killed_mutants"].as_array().unwrap() {
        assert_eq!(k["confirmed"], true, "parallel: {parallel}");
        assert_eq!(
            k["failed_test"], "TestBNegativeIsClamped",
            "parallel: {parallel}"
        );
        assert!(
            k["failure_line"].as_str().unwrap().contains("want 0"),
            "parallel: {parallel}"
        );
    }
    assert!(
        parallel["survivors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["unreproduced_failure"]
                .as_str()
                .is_some_and(|f| f.contains("TestASharedLock"))),
        "parallel: {parallel}"
    );
}

/// At `-j 1` a failed run can leave something behind that fails exactly the next run and is
/// then gone. Here a real kill writes a file that `TestALeftover` removes and fails on, so the
/// mutant after each real kill used to be reported killed. With `go test` the failing test can be
/// rerun alone, so that kill is rechecked, and the verdicts equal those of the same suite
/// without the leftover.
#[test]
fn go_one_worker_kill_after_a_leftover_from_the_run_before_is_rechecked() {
    let has_go = StdCmd::new("go")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !has_go {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let clean = tmp.path().join("clean");
    let leftover = tmp.path().join("leftover");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&clean).unwrap();
    std::fs::create_dir_all(&leftover).unwrap();
    std::fs::write(leftover.join("enabled"), "").unwrap();
    std::fs::write(root.join("go.mod"), "module example.com/demo\n\ngo 1.21\n").unwrap();
    std::fs::write(
        root.join("calc.go"),
        "package demo\n\nfunc Clamp(x int) int {\n\treturn x\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("calc_test.go"),
        "\
package demo

import (
\t\"os\"
\t\"path/filepath\"
\t\"testing\"
)

func TestALeftover(t *testing.T) {
\tp := filepath.Join(os.Getenv(\"BC_TEST_SHARED_DIR\"), \"leftover\")
\tif _, err := os.Stat(p); err == nil {
\t\tos.Remove(p)
\t\tt.Fatal(\"stale leftover\")
\t}
}

func TestBNegativeIsClamped(t *testing.T) {
\t_ = Clamp(500) // reaches the upper guard without checking it
\tif got := Clamp(-5); got != 0 {
\t\tdir := os.Getenv(\"BC_TEST_SHARED_DIR\")
\t\tif _, err := os.Stat(filepath.Join(dir, \"enabled\")); err == nil {
\t\t\tos.WriteFile(filepath.Join(dir, \"leftover\"), nil, 0o644)
\t\t}
\t\tt.Fatalf(\"got %d, want 0\", got)
\t}
}
",
    )
    .unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "init"]);
    std::fs::write(
        root.join("calc.go"),
        "\
package demo

func Clamp(x int) int {
\tif x < 0 {
\t\treturn 0
\t}
\tif x > 100 {
\t\treturn 100
\t}
\treturn x
}
",
    )
    .unwrap();
    let (reference, _) = run_json(&root, &clean, &["--workers", "1"]);
    let (report, _) = run_json(&root, &leftover, &["--workers", "1"]);
    assert!(
        !keys_of(&reference["killed_mutants"]).is_empty()
            && !keys_of(&reference["survivors"]).is_empty(),
        "reference: {reference}"
    );
    assert_eq!(
        keys_of(&report["killed_mutants"]),
        keys_of(&reference["killed_mutants"]),
        "report: {report}"
    );
    assert_eq!(
        keys_of(&report["survivors"]),
        keys_of(&reference["survivors"]),
        "report: {report}"
    );
    assert!(
        report["survivors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["unreproduced_failure"]
                .as_str()
                .is_some_and(|f| f.contains("TestALeftover"))),
        "report: {report}"
    );
}

/// When every changed file is reached through a linked folder, no mutant runs. Those mutants are
/// listed under `not_run`, nothing is tested, the score is `null` and `--fail-under` fails.
/// Before 0.7.0 they vanished: `tested: 0` scored 100% and the gate passed with nothing tested.
#[cfg(unix)]
#[test]
fn mutants_skipped_under_a_linked_folder_do_not_pass_the_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let marks = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("venv/pkg")).unwrap();
    let calc = "def double(x):\n    if x < 0:\n        return 0\n    return x * 2\n";
    std::fs::write(root.join("venv/pkg/calc.py"), calc).unwrap();
    std::fs::write(
        root.join("check.py"),
        "\
import os, sys
sys.path.insert(0, os.path.join(os.getcwd(), 'venv', 'pkg'))
import calc
if '__BC' in open(os.environ['BC_REAL_CALC']).read():
    open(os.environ['BC_MARK'], 'a').write('instrumented\\n')
assert calc.double(3) == 6
",
    )
    .unwrap();
    let real_calc = root.join("venv/pkg/calc.py");
    let mark = marks.path().join("mark");
    let out = brakecheck_cmd()
        .unwrap()
        .arg("-C")
        .arg(root)
        .args(["--files", "venv/pkg/calc.py", "--no-cache", "--no-hollow"])
        .args(["--cmd", &format!("{} check.py", py_bin())])
        .args(["--fail-under", "90", "--format", "json"])
        .env("XDG_CACHE_HOME", cache.path())
        .env("LOCALAPPDATA", cache.path())
        .env("BC_REAL_CALC", &real_calc)
        .env("BC_MARK", &mark)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let report: serde_json::Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: stderr: {stderr}"));
    assert_eq!(
        out.status.code(),
        Some(1),
        "report: {report} stderr: {stderr}"
    );
    assert_eq!(report["gate_passed"], false, "report: {report}");
    let not_run = report["not_run"].as_array().unwrap();
    assert!(!not_run.is_empty(), "report: {report}");
    assert_eq!(report["not_run_count"], not_run.len(), "report: {report}");
    assert_eq!(report["tested"], 0, "report: {report}");
    assert_eq!(report["survived_count"], 0, "report: {report}");
    assert_eq!(
        report["survivors"],
        serde_json::json!([]),
        "report: {report}"
    );
    assert!(report["score_pct"].is_null(), "report: {report}");
    assert_eq!(
        report["killed_mutants"],
        serde_json::json!([]),
        "report: {report}"
    );
    assert!(
        not_run.iter().all(|m| m["ran"] == false
            && m["status"] == "not_run"
            && m["covered"].is_null()
            && m["file"] == "venv/pkg/calc.py"),
        "report: {report}"
    );
    assert!(
        warnings_text(&report).contains("were not run"),
        "report: {report}"
    );
    assert!(
        !mark.exists(),
        "the real file under venv was instrumented: {stderr}"
    );
    assert_eq!(std::fs::read_to_string(&real_calc).unwrap(), calc);
}

/// The isolated run leaves the mutants under the linked folder not run and says `--in-place`
/// tests them. The same command with `--in-place` must run them, not replay the isolated
/// result from the cache; a second `--in-place` run is then a cache hit with the same result.
#[cfg(unix)]
#[test]
fn in_place_does_not_replay_the_isolated_result_from_the_cache() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("venv/pkg")).unwrap();
    let calc = "def double(x):\n    if x < 0:\n        return 0\n    return x * 2\n";
    std::fs::write(root.join("venv/pkg/calc.py"), calc).unwrap();
    std::fs::write(
        root.join("check.py"),
        "\
import os, sys
sys.path.insert(0, os.path.join(os.getcwd(), 'venv', 'pkg'))
import calc
assert calc.double(3) == 6
assert calc.double(-1) == 0
",
    )
    .unwrap();
    let run = |extra: &[&str]| {
        let out = brakecheck_cmd()
            .unwrap()
            .arg("-C")
            .arg(root)
            .args(["--files", "venv/pkg/calc.py", "--no-hollow"])
            .args(["--cmd", &format!("{} check.py", py_bin())])
            .args(["--format", "json"])
            .args(extra)
            .env("XDG_CACHE_HOME", cache.path())
            .env("LOCALAPPDATA", cache.path())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        let report: serde_json::Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: stderr: {stderr}"));
        report
    };
    let isolated = run(&[]);
    assert_ne!(isolated["cache_hit"], true, "{isolated}");
    let not_run = isolated["not_run"].as_array().unwrap();
    assert!(
        !not_run.is_empty() && not_run.iter().all(|m| m["ran"] == false),
        "{isolated}"
    );
    assert_eq!(isolated["survivors"], serde_json::json!([]), "{isolated}");
    // From the cache the same rows come back under `not_run`.
    let isolated_again = run(&[]);
    assert_eq!(isolated_again["cache_hit"], true, "{isolated_again}");
    for field in [
        "not_run",
        "not_run_count",
        "survivors",
        "tested",
        "score_pct",
    ] {
        assert_eq!(
            isolated_again[field], isolated[field],
            "{field}: {isolated_again}"
        );
    }
    let in_place = run(&["--in-place"]);
    assert_ne!(in_place["cache_hit"], true, "{in_place}");
    assert!(
        !in_place["killed_mutants"].as_array().unwrap().is_empty(),
        "{in_place}"
    );
    assert!(
        in_place["survivors"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["ran"] != false),
        "{in_place}"
    );
    assert_eq!(in_place["not_run"], serde_json::json!([]), "{in_place}");
    let again = run(&["--in-place"]);
    assert_eq!(again["cache_hit"], true, "{again}");
    // `workers` too: the cached report says how many workers produced the result (one, in
    // place), not how many this invocation would have started.
    for field in [
        "killed_mutants",
        "survivors",
        "tested",
        "survived_count",
        "workers",
    ] {
        assert_eq!(again[field], in_place[field], "{field}: {again}");
    }
    assert_eq!(in_place["workers"], 1, "{in_place}");
    assert_eq!(
        std::fs::read_to_string(root.join("venv/pkg/calc.py")).unwrap(),
        calc
    );
}

/// `test_x` takes a lock in the shared dir and removes it only when its checks pass; finding a
/// lock already there, it removes it and fails with "stale lock" once its checks are done. So a
/// real kill leaves the lock and the run after it fails. Without the `enabled` file in the
/// shared dir no lock is used. A `collide-<id>` file makes the run of mutant `<id>` fail once
/// with "stale lock", standing in for a collision in the parallel phase, which a test cannot
/// schedule.
fn write_pytest_suite_with_a_stale_lock(root: &Path) {
    std::fs::create_dir_all(root.join("pkg")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("pkg/__init__.py"), "").unwrap();
    std::fs::write(root.join("pkg/calc.py"), "def clamp(x):\n    return x\n").unwrap();
    std::fs::write(
        root.join("tests/test_calc.py"),
        "\
import os
from pkg.calc import clamp


def test_x():
    shared = os.environ['BC_TEST_SHARED_DIR']
    once = os.path.join(shared, 'collide-' + os.environ.get('__BC_M', ''))
    if os.path.exists(once):
        os.remove(once)
        raise AssertionError('stale lock')
    lock = os.path.join(shared, 'lock')
    use_lock = os.path.exists(os.path.join(shared, 'enabled'))
    stale = use_lock and os.path.isdir(lock)
    if stale:
        os.rmdir(lock)
    if use_lock:
        os.mkdir(lock)
    assert clamp(-5) == 0
    assert clamp(5) == 5
    clamp(50)  # reaches the upper guard without checking it
    if use_lock:
        os.rmdir(lock)
    assert not stale, 'stale lock'
",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);
    std::fs::write(
        root.join("pkg/calc.py"),
        "def clamp(x):\n    if x < 0:\n        return 0\n    if x > 10:\n        return 10\n    return x\n",
    )
    .unwrap();
}

/// A confirmed kill's own single-test rerun fails on purpose and can leave the very leftover
/// the recheck is there to catch. The next kill rechecked with the same test used to skip its
/// clean run, because that test had passed clean before, and was confirmed on the leftover
/// ("stale lock", `confirmed: true`). At `-j 1` and `-j 4` the verdicts must equal those of the
/// same suite without the leftover, the false kill ends a survivor with `unreproduced_failure`,
/// and the real kills stay confirmed.
#[test]
fn a_recheck_is_not_confirmed_on_a_leftover_from_the_recheck_before() {
    let has_pytest = StdCmd::new(if cfg!(windows) { "python" } else { "python3" })
        .args(["-m", "pytest", "--version"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !has_pytest {
        eprintln!("skipped: pytest is not installed");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let clean = tmp.path().join("clean");
    let shared = tmp.path().join("shared");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&clean).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("enabled"), "").unwrap();
    write_pytest_suite_with_a_stale_lock(&root);

    let (reference, _) = run_json(&root, &clean, &["--workers", "1"]);
    assert!(
        !keys_of(&reference["killed_mutants"]).is_empty()
            && !keys_of(&reference["survivors"]).is_empty(),
        "reference: {reference}"
    );
    let check = |report: &serde_json::Value| -> serde_json::Value {
        assert_eq!(
            keys_of(&report["killed_mutants"]),
            keys_of(&reference["killed_mutants"]),
            "report: {report}"
        );
        assert_eq!(
            keys_of(&report["survivors"]),
            keys_of(&reference["survivors"]),
            "report: {report}"
        );
        let kills = report["killed_mutants"].as_array().unwrap();
        assert!(
            kills.iter().any(|k| k["confirmed"] == true),
            "report: {report}"
        );
        assert!(
            kills.iter().all(|k| !k["failure_line"]
                .as_str()
                .unwrap_or_default()
                .contains("stale lock")),
            "report: {report}"
        );
        let retracted: Vec<&serde_json::Value> = report["survivors"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| {
                s["unreproduced_failure"]
                    .as_str()
                    .is_some_and(|f| f.contains("stale lock"))
            })
            .collect();
        assert!(!retracted.is_empty(), "report: {report}");
        retracted[0].clone()
    };

    let (one, _) = run_json(&root, &shared, &["--workers", "1"]);
    let false_kill = check(&one);
    // At -j 1 only kills that followed a failed run are rechecked.
    assert!(
        one["killed_mutants"]
            .as_array()
            .unwrap()
            .iter()
            .any(|k| k.get("confirmed").is_none()),
        "report: {one}"
    );

    // In parallel every kill is rechecked; the false kill's run is made to fail once.
    std::fs::write(shared.join(format!("collide-{}", false_kill["id"])), "").unwrap();
    let (four, _) = run_json(&root, &shared, &["--workers", "4"]);
    check(&four);
    for k in four["killed_mutants"].as_array().unwrap() {
        assert_eq!(k["confirmed"], true, "report: {four}");
    }
    assert!(
        four["survivors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["key"] == false_kill["key"]
                && s["unreproduced_failure"]
                    .as_str()
                    .is_some_and(|f| f.contains("stale lock"))),
        "report: {four}"
    );
}

/// Writes a Go module with packages `a` and `b`. In each, every mutant in `bad.go` breaks the
/// package's tests while compiled in (a test refuses an instrumented `bad.go`), and the mutants
/// in `good.go` run normally. `sleep_ms` slows each package's suite down.
fn write_go_module_with_unviable_mutants(root: &Path, sleep_ms: u64) {
    std::fs::write(root.join("go.mod"), "module example.com/demo\n\ngo 1.21\n").unwrap();
    for pkg in ["a", "b"] {
        let dir = root.join(pkg);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("good.go"),
            format!(
                "package {pkg}\n\nfunc Clamp(x int) int {{\n\tif x < 0 {{\n\t\treturn 0\n\t}}\n\tif x > 100 {{\n\t\treturn 100\n\t}}\n\treturn x\n}}\n"
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("bad.go"),
            format!(
                "package {pkg}\n\nfunc Twice(x int) int {{\n\tif x > 10 {{\n\t\treturn 20\n\t}}\n\treturn x * 2\n}}\n"
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("x_test.go"),
            format!(
                "package {pkg}\n\nimport (\n\t\"os\"\n\t\"strings\"\n\t\"testing\"\n\t\"time\"\n)\n\nfunc TestBadIsNotInstrumented(t *testing.T) {{\n\tsrc, err := os.ReadFile(\"bad.go\")\n\tif err != nil || strings.Contains(string(src), \"__bcMut_\") {{\n\t\tt.Fatal(\"bad.go is instrumented\")\n\t}}\n}}\n\nfunc TestClampNegative(t *testing.T) {{\n\ttime.Sleep({sleep_ms} * time.Millisecond)\n\t_ = Clamp(500)\n\tif Clamp(-5) != 0 {{\n\t\tt.Fatal(\"want 0\")\n\t}}\n\tif Twice(3) != 6 {{\n\t\tt.Fatal(\"want 6\")\n\t}}\n}}\n"
            ),
        )
        .unwrap();
    }
}

/// Killed, survived and unviable keys. JSON lists no unviable mutant, so those are the dry
/// run's candidates that were neither killed nor survived.
fn verdict_keys(
    report: &serde_json::Value,
    candidates: &[String],
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let killed = keys_of(&report["killed_mutants"]);
    let survived = keys_of(&report["survivors"]);
    let unviable: Vec<String> = candidates
        .iter()
        .filter(|k| !killed.contains(k) && !survived.contains(k))
        .cloned()
        .collect();
    assert_eq!(
        report["unviable"].as_u64().unwrap() as usize,
        unviable.len(),
        "{report}"
    );
    (killed, survived, unviable)
}

/// The search for mutants that break the build runs in the worker copies at once for Go, and
/// marks exactly what the serial search marks. Serial stays serial in place.
#[test]
fn go_search_for_unviable_mutants_runs_in_parallel_and_marks_the_same_set() {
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
    write_go_module_with_unviable_mutants(root, 0);
    let files = "a/good.go,a/bad.go,b/good.go,b/bad.go";
    let run = |extra: &[&str]| {
        let out = brakecheck_cmd()
            .unwrap()
            .args(["-C", root.to_str().unwrap(), "--files", files])
            .args(["--no-cache", "--no-hollow", "--max-mutants", "0"])
            .args(["--format", "json"])
            .args(extra)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(out.status.success(), "{extra:?}: {stderr}");
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        (report, stderr)
    };
    let (dry, _) = run(&["--dry-run"]);
    let candidates = keys_of(&dry["candidates"]);
    let file_of = |key: &str| {
        dry["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["key"] == key)
            .map(|c| c["file"].as_str().unwrap().to_string())
            .unwrap()
    };
    let (serial, serial_err) = run(&["-j", "1"]);
    let (parallel, parallel_err) = run(&["-j", "4"]);
    let (in_place, in_place_err) = run(&["-j", "4", "--in-place"]);

    assert!(
        serial_err.contains("one test run at a time"),
        "{serial_err}"
    );
    assert!(
        parallel_err.contains("4 test runs at a time"),
        "{parallel_err}"
    );
    assert!(
        in_place_err.contains("one test run at a time"),
        "{in_place_err}"
    );
    let (killed, survived, unviable) = verdict_keys(&serial, &candidates);
    // Several unviable mutants, in both packages, and the rest really ran.
    assert!(unviable.len() >= 4, "serial: {serial}");
    let unviable_files: BTreeSet<String> = unviable.iter().map(|k| file_of(k)).collect();
    assert_eq!(
        unviable_files,
        BTreeSet::from(["a/bad.go".to_string(), "b/bad.go".to_string()]),
        "serial: {serial}"
    );
    assert!(
        !killed.is_empty() && !survived.is_empty(),
        "serial: {serial}"
    );
    let unviable_count = unviable.len();
    assert_eq!(
        verdict_keys(&parallel, &candidates),
        (killed.clone(), survived.clone(), unviable.clone())
    );
    assert_eq!(
        verdict_keys(&in_place, &candidates),
        (killed, survived, unviable)
    );
    let warning = |r: &serde_json::Value| warnings_text(r);
    assert!(
        warning(&parallel).contains("up to 4 at a time"),
        "{parallel}"
    );
    assert!(warning(&serial).contains("serial runs"), "{serial}");
    // The same steps as the serial search, plus one rerun alone per mutant it marks.
    let runs_in = |r: &serde_json::Value, marker: &str| -> usize {
        let w = warning(r);
        let at = w.find("finding them took ").unwrap() + "finding them took ".len();
        let rest = &w[at..];
        assert!(rest.contains(marker), "{w}");
        rest.split(' ').next().unwrap().parse().unwrap()
    };
    assert_eq!(
        runs_in(&parallel, "runs of the test command, up to 4"),
        runs_in(&serial, "serial runs") + unviable_count,
        "{parallel}"
    );
    // The mutants then ran in the search's copies, four at a time: every kill was rechecked.
    for k in parallel["killed_mutants"].as_array().unwrap() {
        assert_eq!(k["confirmed"], true, "{parallel}");
    }
    for f in ["a/bad.go", "b/bad.go"] {
        assert!(
            !std::fs::read_to_string(root.join(f))
                .unwrap()
                .contains("__bcMut_"),
            "{f} restored"
        );
    }
}

#[test]
fn the_search_for_unviable_mutants_is_announced_and_reported() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("app.py"),
        "def f(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();
    // Fails whenever any mutant is compiled in, passes on the clean tree.
    let py = if cfg!(windows) { "python" } else { "python3" };
    let cmd =
        format!("{py} -c \"import sys; sys.exit(1 if '__BC_M' in open('app.py').read() else 0)\"");
    let out = brakecheck_cmd()
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "app.py",
            "--in-place",
            "--no-cache",
            "--no-hollow",
            "--workers",
            "4",
            "--cmd",
            &cmd,
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("one test run at a time"),
        "stderr: {stderr}"
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let unviable = report["unviable"].as_u64().unwrap();
    assert!(unviable > 0, "report: {report}");
    let wanted = format!("{unviable} of {unviable} mutant(s) break the build or the suite");
    assert!(
        report["warnings"].as_array().unwrap().iter().any(|w| {
            let w = w.as_str().unwrap();
            w.contains(&wanted) && w.contains("serial runs of the test command")
        }),
        "report: {report}"
    );
}

/// The suite passes only on its second run: the clean run that decides whether to search for
/// mutants that break the build. Every later run fails without any mutant too, so every mutant
/// was blamed for a broken baseline. v0.6.0 reported them all unviable and exited 0.
#[test]
fn a_baseline_that_fails_again_after_blaming_every_mutant_is_a_baseline_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("app.py"),
        "def f(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();
    let counter = state.path().join("runs");
    let cmd = format!(
        "{} -c \"import os, sys; p = sys.argv[1]; n = int(open(p).read()) + 1 if os.path.exists(p) else 1; open(p, 'w').write(str(n)); print('run', n); sys.exit(0 if n == 2 else 1)\" {}",
        py_bin(),
        counter.display()
    );
    let out = brakecheck_cmd()
        .unwrap()
        .args(["-C", root.to_str().unwrap(), "--files", "app.py"])
        .args(["--no-cache", "--no-hollow", "-j", "1", "--format", "json"])
        .args(["--cmd", &cmd])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "stderr: {stderr}");
    assert!(
        stderr.contains("baseline tests failed before mutating") && stderr.contains("flaky"),
        "stderr: {stderr}"
    );
    assert!(out.stdout.is_empty(), "no report for a failing baseline");
}

/// The other side: the tests pass without mutants and fail with any of them compiled in. Every
/// mutant is unviable, the run keeps v0.6.0's exit code and report, and says once that nothing
/// could be tested.
#[test]
fn every_mutant_unviable_on_a_passing_baseline_keeps_the_report() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("app.py"),
        "def f(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();
    let cmd = format!(
        "{} -c \"import sys; sys.exit(1 if '__BC_M' in open('app.py').read() else 0)\"",
        py_bin()
    );
    let out = brakecheck_cmd()
        .unwrap()
        .args(["-C", root.to_str().unwrap(), "--files", "app.py"])
        .args(["--no-cache", "--no-hollow", "-j", "1", "--no-color"])
        .args(["--cmd", &cmd])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        !stderr.contains("baseline tests failed"),
        "stderr: {stderr}"
    );
    assert_eq!(
        stdout.matches("no mutations were verified").count(),
        1,
        "stdout: {stdout}"
    );
}

/// Go builds its test binary once per plan, under the state folder that every step of the search
/// removes when it restores the tree. The check that the tests still pass without mutants, after
/// every mutant was blamed, has to build it again: a rerun that cannot start is not a failing
/// baseline. The test embeds `good.go`, so every mutant there breaks the suite while compiled in.
#[test]
fn go_every_mutant_unviable_on_a_passing_baseline_keeps_the_report() {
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
    std::fs::write(root.join("go.mod"), "module example.com/demo\n\ngo 1.21\n").unwrap();
    std::fs::create_dir_all(root.join("a")).unwrap();
    std::fs::write(
        root.join("a/good.go"),
        "package a\n\nfunc Clamp(x int) int {\n\tif x < 0 {\n\t\treturn 0\n\t}\n\tif x > 100 {\n\t\treturn 100\n\t}\n\treturn x\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("a/good_test.go"),
        "package a\n\nimport (\n\t_ \"embed\"\n\t\"strings\"\n\t\"testing\"\n)\n\n//go:embed good.go\nvar src string\n\nfunc TestNotInstrumented(t *testing.T) {\n\tif strings.Contains(src, \"__bcMut_\") {\n\t\tt.Fatal(\"good.go is instrumented\")\n\t}\n\tif Clamp(-5) != 0 {\n\t\tt.Fatal(\"want 0\")\n\t}\n}\n",
    )
    .unwrap();
    let run = |extra: &[&str]| {
        brakecheck_cmd()
            .unwrap()
            .args(["-C", root.to_str().unwrap(), "--files", "a/good.go"])
            .args(["--no-cache", "--no-hollow", "--format", "json"])
            .args(extra)
            .output()
            .unwrap()
    };
    let dry: serde_json::Value = serde_json::from_slice(&run(&["--dry-run"]).stdout).unwrap();
    let candidates = dry["candidates"].as_array().unwrap().len() as u64;
    assert!(candidates > 0, "{dry}");
    // The last pass runs in place: the rebuilt test binary and the state folder that held it
    // must not stay behind in the repo.
    for extra in [&["-j", "1"][..], &["-j", "4"], &["-j", "1", "--in-place"]] {
        let out = run(extra);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{extra:?}: {stderr}");
        assert!(
            !stderr.contains("baseline tests failed"),
            "{extra:?}: {stderr}"
        );
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["unviable"], candidates, "{extra:?}: {report}");
        assert!(
            !warnings_text(&report).contains("flaky"),
            "{extra:?}: {report}"
        );
        assert!(
            !root.join(".brakecheck").exists(),
            "{extra:?}: state folder left in the repo"
        );
    }
}

/// The same for Rust: the search rebuilt the test binary in `target/` with mutants compiled in,
/// so the check after it must build the binary again from the restored tree.
#[test]
fn rust_every_mutant_unviable_on_a_passing_baseline_keeps_the_report() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"all_unviable\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn clamp(x: i32) -> i32 {\n    if x < 0 {\n        return 0;\n    }\n    x\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn not_instrumented() {\n        assert!(!include_str!(\"lib.rs\").contains(concat!(\"__bc\", \"_\")));\n        assert_eq!(super::clamp(-5), 0);\n    }\n}\n",
    )
    .unwrap();
    let run = |extra: &[&str]| {
        brakecheck_cmd()
            .unwrap()
            .args(["-C", root.to_str().unwrap(), "--files", "src/lib.rs"])
            .args(["--no-cache", "--no-hollow", "--format", "json"])
            .args(extra)
            .output()
            .unwrap()
    };
    let dry: serde_json::Value = serde_json::from_slice(&run(&["--dry-run"]).stdout).unwrap();
    let candidates = dry["candidates"].as_array().unwrap().len() as u64;
    assert!(candidates > 0, "{dry}");
    let out = run(&["-j", "1"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["unviable"], candidates, "{report}");
}

/// The check after the search fails once without mutants and then passes: a flaky test, not a
/// failing baseline. The report stays and says so.
#[test]
fn a_clean_check_after_blaming_every_mutant_that_fails_once_is_flaky() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("app.py"),
        "def f(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();
    // Fails with any mutant compiled in. Without mutants, only the second clean run fails: the
    // first is the clean run before the search, the second and third the check after it.
    let counter = state.path().join("clean-runs");
    let cmd = format!(
        "{} -c \"import os, sys; p = sys.argv[1]; m = '__BC_M' in open('app.py').read(); n = 0 if m else (int(open(p).read()) + 1 if os.path.exists(p) else 1); m or open(p, 'w').write(str(n)); sys.exit(1 if m or n == 2 else 0)\" {}",
        py_bin(),
        counter.display()
    );
    let out = brakecheck_cmd()
        .unwrap()
        .args(["-C", root.to_str().unwrap(), "--files", "app.py"])
        .args(["--no-cache", "--no-hollow", "-j", "1", "--format", "json"])
        .args(["--cmd", &cmd])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(report["unviable"].as_u64().unwrap() > 0, "{report}");
    assert!(
        warnings_text(&report).contains("failed once without any mutant and passed when run again"),
        "{report}"
    );
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), "3");
}

#[test]
fn a_failed_test_that_leaves_something_behind_stops_the_run() {
    // The check takes a lock directory next to itself and only removes it when every assert
    // passed. The first real kill leaves the lock, so every run after it fails whatever the
    // mutant does. v0.5.0 reported all of those as kills.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("app.py"),
        "def f(x):\n    if x < 0:\n        return 0\n    if x > 100:\n        return 100\n    return x\n",
    )
    .unwrap();
    std::fs::write(
        root.join("check.py"),
        "\
import os
from app import f

lock = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'work.lock')
os.mkdir(lock)
assert f(-5) == 0
assert f(500) == 100
os.rmdir(lock)
",
    )
    .unwrap();
    let py = if cfg!(windows) { "python" } else { "python3" };
    let cmd = format!("{py} check.py");
    for workers in ["1", "4"] {
        let out = brakecheck_cmd()
            .unwrap()
            .args([
                "-C",
                root.to_str().unwrap(),
                "--files",
                "app.py",
                "--no-cache",
                "--no-hollow",
                "--workers",
                workers,
                "--cmd",
                &cmd,
                "--format",
                "json",
            ])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "-j {workers}: {stderr}");
        assert!(
            stderr.contains("baseline tests failed after the mutants ran")
                && stderr.contains("work.lock"),
            "-j {workers}: {stderr}"
        );
        // It is not a failing baseline: no search for unviable mutants, no advice to go in place.
        assert!(
            !stderr.contains("one test run at a time") && !stderr.contains("--in-place"),
            "-j {workers}: {stderr}"
        );
        assert!(
            out.stdout.is_empty(),
            "-j {workers}: no report for a run that cannot be trusted"
        );
        assert!(
            !root.join("work.lock").exists(),
            "the real tree is untouched"
        );
    }
}

#[test]
fn a_baseline_that_fails_once_and_then_passes_is_called_flaky() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("app.py"),
        "def f(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();
    // Fails the first time it runs (the baseline with every mutant compiled in), never again.
    let py = if cfg!(windows) { "python" } else { "python3" };
    let cmd = format!(
        "{py} -c \"import os, sys; first = not os.path.exists('ran-once'); open('ran-once', 'w').close(); sys.exit(1 if first else 0)\""
    );
    let out = brakecheck_cmd()
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "app.py",
            "--in-place",
            "--no-cache",
            "--no-hollow",
            "--cmd",
            &cmd,
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    assert_eq!(report["unviable"], 0, "report: {report}");
    assert!(report["tested"].as_u64().unwrap() > 0, "report: {report}");
    let warnings = report["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| {
            let w = w.as_str().unwrap();
            w.contains("passed when run again") && w.contains("flaky")
        }),
        "report: {report}"
    );
    assert!(
        !warnings
            .iter()
            .any(|w| w.as_str().unwrap().contains("break the build or the suite")),
        "report: {report}"
    );
}

#[test]
fn a_failing_baseline_names_the_first_failing_test_even_after_noisy_output() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(
        root.join("app.py"),
        "def f(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();
    std::fs::write(
        root.join("tests/test_app.py"),
        "\
import sys, unittest

class T(unittest.TestCase):
    def test_noisy_then_wrong(self):
        sys.stdout.write('x' * 400000 + '\\n')
        sys.stdout.flush()
        self.assertEqual(1, 2, 'the-real-reason')
",
    )
    .unwrap();
    let out = brakecheck_cmd()
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--files",
            "app.py",
            "--no-cache",
            "--no-hollow",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("baseline tests failed before mutating"),
        "stderr: {stderr}"
    );
    let first = stderr
        .lines()
        .find(|l| l.contains("first failure: "))
        .unwrap_or_else(|| panic!("no first failure line in: {stderr}"));
    assert!(first.contains("test_noisy_then_wrong"), "{first}");
    assert!(stderr.contains("the-real-reason"), "stderr: {stderr}");
}

const CLAMP_PY: &str = "def clamp(x):\n    if x < 0:\n        return 0\n    if x > 10:\n        return 10\n    return x\n";
const CLAMP_CHECK_PY: &str =
    "import app\nassert app.clamp(-5) == 0\nassert app.clamp(5) == 5\nassert app.clamp(50) == 10\n";
/// Test helper for `--cmd`: drops `__BC_PROBE` so the baseline reaches no instrumented site (the
/// case the wrong-tree canary is for), optionally changes to `BC_TEST_CHDIR` first, then runs
/// `python <args>` and exits with its code.
const NO_PROBE_RUN_PY: &str = "import os, subprocess, sys\nos.environ.pop('__BC_PROBE', None)\nd = os.environ.get('BC_TEST_CHDIR')\nif d:\n    os.chdir(d)\nsys.exit(subprocess.call([sys.executable] + sys.argv[1:]))\n";
const CANARY_WARNING: &str = "made unparseable in the tree brakecheck mutates";
const NO_SITE_NOTE: &str = "--cmd baseline reached no instrumented site";

fn py_bin() -> &'static str {
    if cfg!(windows) { "python" } else { "python3" }
}

fn run_json_env(
    root: &Path,
    cache: &Path,
    extra: &[&str],
    env: &[(&str, &Path)],
) -> (bool, serde_json::Value, String) {
    let mut cmd = brakecheck_cmd().unwrap();
    cmd.arg("-C")
        .arg(root)
        .args(["--files", "app.py"])
        .args(extra)
        .args(["--format", "json"])
        .env("XDG_CACHE_HOME", cache)
        .env("LOCALAPPDATA", cache);
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let report = serde_json::from_slice(&out.stdout).unwrap_or(serde_json::Value::Null);
    (out.status.success(), report, stderr)
}

fn run_app_json(root: &Path, cache: &Path, extra: &[&str]) -> (bool, serde_json::Value, String) {
    run_json_env(root, cache, extra, &[])
}

fn warnings_text(report: &serde_json::Value) -> String {
    report["warnings"].to_string()
}

/// A `--cmd` that `cd`s to another tree tests unmutated code, so every mutant would survive
/// silently. In a shadow copy the canary catches it: no mutant runs and the report says why. With
/// `--in-place` there is no canary (it would have to break the user's files): brakecheck warns up
/// front and runs the mutants, and the command never sees the real file changed except by the
/// instrumentation itself.
#[test]
fn wrong_tree_cmd_is_caught_in_shadow_and_only_warned_in_place() {
    let tmp = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for dir in [root, other.path()] {
        std::fs::write(dir.join("app.py"), CLAMP_PY).unwrap();
        std::fs::write(dir.join("check.py"), CLAMP_CHECK_PY).unwrap();
    }
    std::fs::write(root.join("run.py"), NO_PROBE_RUN_PY).unwrap();
    // Records, on every run of the command, whether the real `app.py` parses and its mode.
    let seen_log = other.path().join("seen.log");
    std::fs::write(
        other.path().join("look.py"),
        format!(
            "import os, runpy, stat, sys\np = {:?}\nst = os.stat(p)\nok = b'\\0' not in open(p, 'rb').read()\nopen({:?}, 'a').write('%s %o\\n' % (ok, stat.S_IMODE(st.st_mode)))\nrunpy.run_path('check.py')\n",
            root.join("app.py").to_string_lossy(),
            seen_log.to_string_lossy()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root.join("app.py"), std::fs::Permissions::from_mode(0o640))
            .unwrap();
    }
    let mode_of = |p: &Path| -> u32 {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(p).unwrap().permissions().mode() & 0o7777
        }
        #[cfg(not(unix))]
        {
            u32::from(std::fs::metadata(p).unwrap().permissions().readonly())
        }
    };
    let mode_before = mode_of(&root.join("app.py"));
    let cmd = format!("{} run.py look.py", py_bin());
    let env = [("BC_TEST_CHDIR", other.path())];

    let (_ok, report, stderr) =
        run_json_env(root, cache.path(), &["--no-cache", "--cmd", &cmd], &env);
    let warnings = warnings_text(&report);
    assert!(
        warnings.contains(CANARY_WARNING) && warnings.contains("app.py"),
        "shadow: canary warning missing: {report} stderr={stderr}"
    );
    assert!(stderr.contains(NO_SITE_NOTE), "shadow: {stderr}");
    assert_eq!(report["killed"], 0, "shadow: {report}");
    // No mutant ran: the rows are under `not_run`, nothing is tested and there is no score.
    let not_run = report["not_run"].as_array().unwrap();
    assert!(!not_run.is_empty(), "shadow: {report}");
    assert!(
        not_run
            .iter()
            .all(|s| s["ran"] == false && s["status"] == "not_run" && s["covered"].is_null()),
        "shadow: {report}"
    );
    assert_eq!(
        report["survivors"],
        serde_json::json!([]),
        "shadow: {report}"
    );
    assert_eq!(report["tested"], 0, "shadow: {report}");
    assert_eq!(report["not_run_count"], not_run.len(), "shadow: {report}");
    assert!(report["score_pct"].is_null(), "shadow: {report}");
    // The baseline and the canary ran in `other`, no mutant did, and the real file was intact.
    let seen = std::fs::read_to_string(&seen_log).unwrap();
    assert_eq!(seen.lines().count(), 2, "shadow: {seen}");
    assert!(
        seen.lines().all(|l| l.starts_with("True ")),
        "shadow: {seen}"
    );

    std::fs::remove_file(&seen_log).unwrap();
    let (_ok, report, stderr) = run_json_env(
        root,
        cache.path(),
        &["--no-cache", "--in-place", "--cmd", &cmd],
        &env,
    );
    assert!(stderr.contains(NO_SITE_NOTE), "in place: {stderr}");
    assert!(
        !warnings_text(&report).contains(CANARY_WARNING),
        "in place: {report}"
    );
    let survivors = report["survivors"].as_array().unwrap();
    assert!(survivors.len() >= 3, "in place: mutants ran: {report}");
    assert!(
        survivors.iter().all(|s| s.get("ran").is_none()),
        "in place: {report}"
    );
    let seen = std::fs::read_to_string(&seen_log).unwrap();
    assert_eq!(
        seen.lines().count(),
        1 + survivors.len(),
        "in place: {seen}"
    );
    for line in seen.lines() {
        assert!(
            line.starts_with("True "),
            "in place: app.py was broken: {seen}"
        );
        if cfg!(unix) {
            assert_eq!(
                line,
                format!("True {mode_before:o}"),
                "in place: mode changed: {seen}"
            );
        }
    }

    assert_eq!(
        std::fs::read_to_string(root.join("app.py")).unwrap(),
        CLAMP_PY
    );
    assert_eq!(mode_of(&root.join("app.py")), mode_before);
    assert!(!root.join(".brakecheck").exists());
}

/// The canary must not read a missing module as "the command ignores this file": a test that
/// skips when `app` cannot be imported, or an older copy of `app` later on `PYTHONPATH`, would
/// pass without `app.py` and turn real kills into "not covered". With `app.py` present but
/// unparseable both fail, so the mutants run and are killed.
#[test]
fn canary_does_not_flag_import_fallbacks() {
    let tmp = tempfile::tempdir().unwrap();
    let older = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("app.py"), CLAMP_PY).unwrap();
    std::fs::write(root.join("run.py"), NO_PROBE_RUN_PY).unwrap();
    std::fs::write(root.join("check.py"), CLAMP_CHECK_PY).unwrap();
    std::fs::write(
        root.join("tests/test_app.py"),
        "import unittest\ntry:\n    import app\nexcept ImportError:\n    app = None\n\nclass T(unittest.TestCase):\n    @unittest.skipIf(app is None, 'app not importable')\n    def test_clamp(self):\n        self.assertEqual(app.clamp(-5), 0)\n        self.assertEqual(app.clamp(5), 5)\n        self.assertEqual(app.clamp(50), 10)\n\n    def test_other(self):\n        self.assertEqual(1 + 1, 2)\n",
    )
    .unwrap();
    std::fs::write(older.path().join("app.py"), CLAMP_PY).unwrap();

    let py = py_bin();
    let skip_cmd = format!("{py} run.py -m unittest discover -s tests");
    let path_cmd = format!("{py} run.py check.py");
    for (label, cmd, env) in [
        ("skip-if-missing", skip_cmd.as_str(), vec![]),
        (
            "older copy on PYTHONPATH",
            path_cmd.as_str(),
            vec![("PYTHONPATH", older.path())],
        ),
    ] {
        let (ok, report, stderr) =
            run_json_env(root, cache.path(), &["--no-cache", "--cmd", cmd], &env);
        assert!(ok, "{label}: {report} stderr: {stderr}");
        assert!(stderr.contains(NO_SITE_NOTE), "{label}: {stderr}");
        assert!(
            !warnings_text(&report).contains(CANARY_WARNING),
            "{label}: {report}"
        );
        assert!(report["killed"].as_u64().unwrap() >= 3, "{label}: {report}");
    }
}

/// An executable script under test keeps its mode through the canary, so it still runs for every
/// mutant and the verdicts match a run without the canary: killed 3, survived 1 (x == 0 is never
/// tested). Losing `+x` made every mutant "killed" and turned a failing gate into a pass.
#[cfg(unix)]
#[test]
fn canary_keeps_executable_mode_and_verdicts() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let tool = "#!/usr/bin/env python3\nimport sys\ndef clamp(x):\n    if x < 0:\n        return 0\n    return x\nif __name__ == \"__main__\":\n    print(clamp(int(sys.argv[1])))\n";
    std::fs::write(root.join("tool.py"), tool).unwrap();
    std::fs::set_permissions(root.join("tool.py"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        root.join("check.py"),
        "import subprocess\nassert subprocess.check_output([\"./tool.py\", \"-5\"]).strip() == b\"0\"\nassert subprocess.check_output([\"./tool.py\", \"5\"]).strip() == b\"5\"\n",
    )
    .unwrap();
    std::fs::write(root.join("run.py"), NO_PROBE_RUN_PY).unwrap();

    let out = brakecheck_cmd()
        .unwrap()
        .arg("-C")
        .arg(root)
        .args(["--files", "tool.py", "--no-cache", "--fail-under", "100"])
        .args(["--cmd", "python3 run.py check.py", "--format", "json"])
        .env("XDG_CACHE_HOME", cache.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(stderr.contains(NO_SITE_NOTE), "{stderr}");
    assert_eq!(report["killed"], 3, "{report}");
    assert_eq!(report["survived_count"], 1, "{report}");
    assert!(!out.status.success(), "the 100% gate must fail: {report}");
    assert_eq!(std::fs::read_to_string(root.join("tool.py")).unwrap(), tool);
    assert_eq!(
        std::fs::metadata(root.join("tool.py"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
}

/// Editing a script that `--cmd` runs must invalidate cached verdicts.
#[test]
fn cache_key_covers_cmd_script_content() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let scripts = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("app.py"), CLAMP_PY).unwrap();
    let helper = scripts.path().join("helper.py");
    let prelude = "import os, sys\nsys.path.insert(0, os.getcwd())\nimport app\n";
    std::fs::write(&helper, format!("{prelude}assert app.clamp(-5) == 0\n")).unwrap();
    let cmd = format!("{} {}", py_bin(), helper.display());

    let (_, first, stderr) = run_app_json(root, cache.path(), &["--cmd", &cmd]);
    // `cache_hit` is always present, `false` when nothing came from the cache.
    assert!(first.is_object(), "stderr: {stderr}");
    assert_eq!(first["cache_hit"], false, "first run: {first}");
    let (_, again, _) = run_app_json(root, cache.path(), &["--cmd", &cmd]);
    assert_eq!(
        again["cache_hit"], true,
        "unchanged script should hit the cache"
    );

    std::fs::write(
        &helper,
        format!(
            "{prelude}assert app.clamp(-5) == 0\nassert app.clamp(5) == 5\nassert app.clamp(50) == 10\n"
        ),
    )
    .unwrap();
    let (_, edited, stderr) = run_app_json(root, cache.path(), &["--cmd", &cmd]);
    assert_eq!(
        edited["cache_hit"], false,
        "edited script must not hit the cache: {edited} stderr: {stderr}"
    );
    assert!(
        edited["killed"].as_u64().unwrap() > first["killed"].as_u64().unwrap(),
        "edited script must produce new verdicts: first={first} edited={edited}"
    );
}

/// The same for a script reached through a wrapper (`env`, `timeout`, `nice`, `sh -c`).
#[cfg(unix)]
#[test]
fn cache_key_covers_a_script_run_through_a_wrapper() {
    use std::os::unix::fs::PermissionsExt;
    let scripts = tempfile::tempdir().unwrap();
    let run = scripts.path().join("run");
    let write_run = |checks: &str| {
        std::fs::write(
            &run,
            format!(
                "#!/usr/bin/env python3\nimport os, sys\nsys.path.insert(0, os.getcwd())\nimport app\n{checks}"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let run_path = run.display().to_string();
    let mut cmds = vec![
        format!("env BC_WRAPPED=1 {run_path}"),
        format!("nice -n 1 {run_path}"),
        format!("bash -c \"{run_path}\""),
    ];
    // macOS has no `timeout`.
    if cfg!(target_os = "linux") {
        cmds.push(format!("timeout 60 {run_path}"));
    }
    for cmd in cmds {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("app.py"), CLAMP_PY).unwrap();
        write_run("assert app.clamp(-5) == 0\n");
        let (_, first, stderr) = run_app_json(root, cache.path(), &["--cmd", &cmd]);
        assert!(first.is_object(), "{cmd}: {stderr}");
        let (_, again, _) = run_app_json(root, cache.path(), &["--cmd", &cmd]);
        assert_eq!(
            again["cache_hit"], true,
            "{cmd}: unchanged script should hit"
        );
        write_run(
            "assert app.clamp(-5) == 0\nassert app.clamp(5) == 5\nassert app.clamp(50) == 10\n",
        );
        let (_, edited, stderr) = run_app_json(root, cache.path(), &["--cmd", &cmd]);
        assert_eq!(
            edited["cache_hit"], false,
            "{cmd}: edited script must not hit the cache: {edited} stderr: {stderr}"
        );
    }
}

/// A changed file under `venv` is reached through the link the isolated copy makes to the real
/// folder. Instrumenting it there would write into the user's file (and a killed run would leave
/// it there), so its mutants are not run and the report names it. Files inside the copy still
/// run, and `--in-place` is unchanged.
#[cfg(unix)]
#[test]
fn isolated_mode_never_instruments_a_file_under_a_linked_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let marks = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("venv/pkg")).unwrap();
    std::fs::write(root.join("app.py"), CLAMP_PY).unwrap();
    let calc = "def double(x):\n    if x < 0:\n        return 0\n    return x * 2\n";
    std::fs::write(root.join("venv/pkg/calc.py"), calc).unwrap();
    std::fs::write(
        root.join("check.py"),
        "\
import os, sys
sys.path.insert(0, os.path.join(os.getcwd(), 'venv', 'pkg'))
import app, calc
if '__BC' in open(os.environ['BC_REAL_CALC']).read():
    open(os.environ['BC_MARK'], 'a').write('instrumented\\n')
assert app.clamp(-5) == 0 and app.clamp(5) == 5 and app.clamp(50) == 10
assert calc.double(-1) == 0 and calc.double(3) == 6
",
    )
    .unwrap();
    let real_calc = root.join("venv/pkg/calc.py");
    let mark = marks.path().join("mark");
    let cmd = format!("{} check.py", py_bin());
    let env = [
        ("BC_REAL_CALC", real_calc.as_path()),
        ("BC_MARK", mark.as_path()),
    ];
    let base = [
        "--files",
        "venv/pkg/calc.py",
        "--no-cache",
        "--no-hollow",
        "--cmd",
        &cmd,
    ];

    let (ok, report, stderr) = run_json_env(root, cache.path(), &base, &env);
    assert!(ok, "stderr: {stderr}");
    assert!(
        !mark.exists(),
        "the real file under venv was instrumented: {stderr}"
    );
    assert_eq!(std::fs::read_to_string(&real_calc).unwrap(), calc);
    let warnings = warnings_text(&report);
    assert!(
        warnings.contains("venv/pkg/calc.py") && warnings.contains("were not run"),
        "report: {report}"
    );
    let all: Vec<&serde_json::Value> = ["killed_mutants", "survivors", "not_run"]
        .iter()
        .flat_map(|k| report[*k].as_array().into_iter().flatten())
        .collect();
    assert!(
        all.iter()
            .any(|m| m["file"] == "app.py" && m["ran"].is_null()),
        "app.py still runs: {report}"
    );
    // The skipped mutants are listed under `not_run`, and only there.
    let skipped: Vec<&&serde_json::Value> = all
        .iter()
        .filter(|m| m["file"] == "venv/pkg/calc.py")
        .collect();
    assert!(!skipped.is_empty(), "report: {report}");
    assert_eq!(
        skipped.len(),
        report["not_run"].as_array().unwrap().len(),
        "report: {report}"
    );
    assert!(
        skipped
            .iter()
            .all(|m| m["ran"] == false && m["status"] == "not_run" && m["covered"].is_null()),
        "report: {report}"
    );
    assert!(
        report["killed_mutants"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["file"] == "app.py"),
        "report: {report}"
    );

    // In place there is no copy: the file is the user's and is tested as before.
    let mut in_place = base.to_vec();
    in_place.push("--in-place");
    let (ok, report, stderr) = run_json_env(root, cache.path(), &in_place, &env);
    assert!(ok, "stderr: {stderr}");
    assert!(mark.exists(), "--in-place still instruments the file");
    assert!(!warnings_text(&report).contains("were not run"), "{report}");
    assert_eq!(std::fs::read_to_string(&real_calc).unwrap(), calc);
}

/// A `--cmd` that writes a log must still hit the cache on its second run: the log is output,
/// not code, and its content changes every run.
#[test]
fn cache_key_ignores_redirected_output_files() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let logs = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("app.py"), CLAMP_PY).unwrap();
    let log = logs.path().join("out.log");
    let cmd = format!(
        "{} -c \"import app; print(app.clamp(-5)); assert app.clamp(-5) == 0\" > {}",
        py_bin(),
        log.display()
    );
    let (_, first, stderr) = run_app_json(root, cache.path(), &["--cmd", &cmd]);
    assert!(first.is_object(), "stderr: {stderr}");
    assert_eq!(first["cache_hit"], false, "first run: {first}");
    assert!(log.exists(), "the command must write its log");
    let (_, again, stderr) = run_app_json(root, cache.path(), &["--cmd", &cmd]);
    assert_eq!(again["cache_hit"], true, "{again} stderr: {stderr}");
}

/// Ranking a mutant `low` must not change ids or keys: they are saved in key lists and scripts.
/// Expected values are from brakecheck v0.5.0 on the same file (`--dry-run --max-mutants 0`).
/// Lines 12 and 21 have a `return None` (low: the function returns a bool) on the same span as a
/// boundary flip, and line 19 is a `close()` in a `finally` (low).
#[test]
fn low_rank_keeps_v050_ids_and_keys() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("svc.py"),
        "import time\nimport logging\n\nlog = logging.getLogger(__name__)\n\n\ndef is_ready(x) -> bool:\n    return check_ready(x)\n\n\ndef ok(a, b):\n    return a > b\n\n\ndef work(rows, a, b):\n    try:\n        time.sleep(a > b)\n    finally:\n        rows.close()\n    log.info(\"y\")\n    return a > b\n",
    )
    .unwrap();
    let out = brakecheck_cmd()
        .unwrap()
        .arg("-C")
        .arg(root)
        .args(["--files", "svc.py", "--dry-run", "--max-mutants", "0"])
        .args(["--format", "json"])
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let got: Vec<(u64, String)> = report["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["id"].as_u64().unwrap(),
                s["key"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let want: Vec<(u64, String)> = [
        (1, "b7b40551"),
        (2, "130fabab"),
        (3, "1382933f"),
        (4, "5f8dbfe2"),
        (5, "f8383f27"),
        (6, "83297f7d"),
        (7, "3bd81db8"),
        (8, "333ab5ee"),
    ]
    .iter()
    .map(|(i, k)| (*i, k.to_string()))
    .collect();
    let mut got_sorted = got.clone();
    got_sorted.sort();
    assert_eq!(got_sorted, want, "{report}");
    let impact = |id: u64| {
        report["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == id)
            .unwrap()["impact"]
            .clone()
    };
    for id in [1, 2, 4, 6, 7] {
        assert_eq!(impact(id), "low", "id {id}: {report}");
    }
}

#[cfg(unix)]
#[test]
fn baseline_timeout_names_the_limit_and_flag_without_rerunning() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        repo.join("calc.py"),
        "def f(x):\n    if x < 0:\n        return -1\n    return x\n",
    )
    .unwrap();
    // Every start of the test command is recorded outside the repo (the shadow copy cannot see it).
    let starts = tmp.path().join("starts.log");
    let slow_cmd = format!("echo run >> '{}'; sleep 7", starts.display());

    let out = brakecheck_cmd()
        .unwrap()
        .args([
            "-C",
            repo.to_str().unwrap(),
            "--files",
            "calc.py",
            "--no-cache",
            "--no-hollow",
            "--baseline-timeout-secs",
            "1",
            "--cmd",
            &slow_cmd,
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    // Installed Stop hooks grep for "baseline tests failed"; the 5 s floor is what actually
    // applied, so that is the number reported.
    assert!(
        stderr.contains("baseline tests failed before mutating (echo run"),
        "stderr: {stderr}"
    );
    assert!(stderr.contains("exceeded 5s"), "stderr: {stderr}");
    assert!(
        stderr.contains("--baseline-timeout-secs"),
        "stderr: {stderr}"
    );
    assert!(!stderr.contains("--in-place"), "stderr: {stderr}");
    let runs = std::fs::read_to_string(&starts).unwrap_or_default();
    // Instrumented, then clean (which times out too); never a third run in the real repo.
    assert_eq!(
        runs.lines().count(),
        2,
        "a baseline that is slow without mutants must not be rerun in the real repo"
    );
}

#[cfg(unix)]
#[test]
fn instrumented_only_baseline_timeout_still_bisects_like_before() {
    // The suite is fast on the clean tree and only hangs once mutants are compiled in: that is
    // a bad mutant, not a slow suite, so it is quarantined instead of failing the run.
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("calc.py"), "def f(x):\n    return x + 1\n").unwrap();
    let slow_when_mutated = "if grep -q _bc_hit calc.py; then sleep 7; fi";

    let out = brakecheck_cmd()
        .unwrap()
        .args(["-C", repo.to_str().unwrap(), "--files", "calc.py"])
        .args(["--no-cache", "--no-hollow", "--max-mutants", "1"])
        .args(["--baseline-timeout-secs", "1", "--format", "json"])
        .args(["--cmd", slow_when_mutated])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(2), "stderr: {stderr}");
    assert!(!stderr.contains("exceeded"), "stderr: {stderr}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["unviable"], 1, "report: {report}");
}

#[test]
fn include_and_exclude_narrow_diff_mode_without_changing_keys() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for pkg in ["mod_a", "mod_b"] {
        std::fs::create_dir_all(root.join(pkg)).unwrap();
        std::fs::write(root.join(pkg).join("calc.py"), "def f(x):\n    return x\n").unwrap();
        std::fs::create_dir_all(root.join(pkg).join("tests")).unwrap();
        std::fs::write(
            root.join(pkg).join("tests/test_calc.py"),
            "def test_one():\n    assert 1 == 1\n\ndef test_two():\n    assert 2 == 2\n",
        )
        .unwrap();
    }
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);
    for pkg in ["mod_a", "mod_b"] {
        std::fs::write(
            root.join(pkg).join("calc.py"),
            "def f(x):\n    if x < 0:\n        return -1\n    return x + 1\n",
        )
        .unwrap();
        // A deleted test in each module: tampering findings must survive the path filter.
        std::fs::write(
            root.join(pkg).join("tests/test_calc.py"),
            "def test_one():\n    assert 1 == 1\n",
        )
        .unwrap();
    }

    let run = |dir: &Path, extra: &[&str]| -> (Vec<(String, String)>, serde_json::Value) {
        let out = brakecheck_cmd()
            .unwrap()
            .args(["-C", dir.to_str().unwrap(), "--uncommitted", "--dry-run"])
            .args(["--max-mutants", "1000", "--format", "json"])
            .args(extra)
            .output()
            .unwrap();
        assert!(
            out.status.code() == Some(0) || out.status.code() == Some(1),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let filtered_note =
            String::from_utf8_lossy(&out.stderr).contains("--include/--exclude skipped ");
        assert_eq!(filtered_note, !extra.is_empty(), "stderr note");
        let rep: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let mut keys: Vec<(String, String)> = rep["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                (
                    s["file"].as_str().unwrap().to_string(),
                    s["key"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        keys.sort();
        (keys, rep["hollow_findings"].clone())
    };
    let files = |keys: &[(String, String)]| -> Vec<String> {
        let mut f: Vec<String> = keys.iter().map(|(f, _)| f.clone()).collect();
        f.dedup();
        f
    };

    let (all, all_findings) = run(root, &[]);
    assert_eq!(files(&all), vec!["mod_a/calc.py", "mod_b/calc.py"]);
    // No new flags from a subdirectory: same mutants as from the root (no implicit scoping).
    let (from_sub, _) = run(&root.join("mod_a"), &[]);
    assert_eq!(from_sub, all);

    let only_b = |k: &[(String, String)]| -> Vec<(String, String)> {
        k.iter()
            .filter(|(f, _)| f.starts_with("mod_b/"))
            .cloned()
            .collect()
    };
    let (inc, _) = run(root, &["--include", "mod_b"]);
    assert_eq!(
        inc,
        only_b(&all),
        "--include keeps mod_b with identical keys"
    );
    let (inc_glob, _) = run(root, &["--include", "*_b/**"]);
    assert_eq!(inc_glob, only_b(&all));
    let (exc, exc_findings) = run(root, &["--exclude", "mod_a"]);
    assert_eq!(
        exc,
        only_b(&all),
        "--exclude drops mod_a with identical keys"
    );
    // Removed-test findings in the excluded module are still reported.
    assert_eq!(exc_findings, all_findings);
    assert!(
        all_findings
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["file"] == "mod_a/tests/test_calc.py"),
        "findings: {all_findings}"
    );

    let conflict = brakecheck_cmd()
        .unwrap()
        .args(["-C", root.to_str().unwrap(), "--files", "mod_a/calc.py"])
        .args(["--include", "mod_a", "--dry-run"])
        .output()
        .unwrap();
    assert!(!conflict.status.success());
}

#[cfg(unix)]
#[test]
fn python_setting_in_config_picks_the_interpreter() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join("tests")).unwrap();
    // A stand-in for a venv outside the repo: a wrapper that records its use and runs python3.
    let marker = tmp.path().join("custom_python_ran");
    let wrapper = tmp.path().join("venv-bin-python");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\necho used >> '{}'\nexec python3 \"$@\"\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        repo.join("calc.py"),
        "def f(x):\n    if x < 0:\n        return -1\n    return x\n",
    )
    .unwrap();
    std::fs::write(
        repo.join("tests/test_calc.py"),
        "import unittest\nfrom calc import f\n\nclass T(unittest.TestCase):\n    def test_f(self):\n        self.assertEqual(f(-3), -1)\n        self.assertEqual(f(2), 2)\n",
    )
    .unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let run = |cfg: &str| {
        std::fs::write(repo.join(".brakecheck.toml"), cfg).unwrap();
        brakecheck_cmd()
            .unwrap()
            .args(["-C", repo.to_str().unwrap(), "--files", "calc.py"])
            .args([
                "--no-cache",
                "--no-hollow",
                "--all-tests",
                "--format",
                "json",
            ])
            .output()
            .unwrap()
    };

    let out = run(&format!("python = {:?}\n", wrapper.to_string_lossy()));
    assert_ne!(
        out.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(marker.exists(), "configured interpreter was not used");

    let missing = run("python = \"no-such-dir/bin/python\"\n");
    assert_eq!(missing.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.contains("python = \"no-such-dir/bin/python\" in .brakecheck.toml"),
        "stderr: {stderr}"
    );
}

#[test]
fn adding_python_to_brakecheck_toml_is_flagged_as_config_change() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("calc.py"), "def f(x):\n    return x\n").unwrap();
    std::fs::write(root.join(".brakecheck.toml"), "fail_under = 80\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);
    std::fs::write(
        root.join(".brakecheck.toml"),
        "fail_under = 80\npython = \"tools/fakepy\"\n",
    )
    .unwrap();

    let out = brakecheck_cmd()
        .unwrap()
        .args(["-C", root.to_str().unwrap(), "--uncommitted", "--dry-run"])
        .args(["--fail-on-hollow", "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let findings = report["hollow_findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .any(|f| f["kind"] == "config-weakened" && f["file"] == ".brakecheck.toml"),
        "findings: {findings:?}"
    );
}

#[test]
fn include_and_exclude_resolve_like_files_from_a_subdirectory() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for pkg in ["mod_a", "mod_b"] {
        std::fs::create_dir_all(root.join(pkg)).unwrap();
        std::fs::write(root.join(pkg).join("calc.py"), "def f(x):\n    return x\n").unwrap();
    }
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);
    for pkg in ["mod_a", "mod_b"] {
        std::fs::write(
            root.join(pkg).join("calc.py"),
            "def f(x):\n    if x < 0:\n        return -1\n    return x + 1\n",
        )
        .unwrap();
    }

    let files_in = |dir: &Path, extra: &[&str]| -> Vec<String> {
        let out = brakecheck_cmd()
            .unwrap()
            .current_dir(dir)
            .args(["--uncommitted", "--dry-run", "--no-hollow"])
            .args(["--max-mutants", "1000", "--format", "json"])
            .args(extra)
            .output()
            .unwrap();
        assert!(
            out.status.code() == Some(0) || out.status.code() == Some(1),
            "{extra:?} stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rep: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let mut f: Vec<String> = rep["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["file"].as_str().unwrap().to_string())
            .collect();
        f.dedup();
        f
    };
    let sub = root.join("mod_b");
    // Relative to the current directory first, as --files does: a file, a glob, `.` and `./`.
    for inc in ["calc.py", "*.py", ".", "./calc.py"] {
        assert_eq!(
            files_in(&sub, &["--include", inc]),
            vec!["mod_b/calc.py"],
            "--include {inc} from mod_b"
        );
    }
    assert_eq!(
        files_in(&sub, &["--exclude", "./calc.py"]),
        vec!["mod_a/calc.py"]
    );
    // From the root, a leading ./ on a path or a glob means the same as without it.
    for inc in ["./mod_b", "./mod_b/**", "./*_b/*.py"] {
        assert_eq!(
            files_in(root, &["--include", inc]),
            vec!["mod_b/calc.py"],
            "--include {inc}"
        );
    }
    // Falls back to the repo root when the path is not under the current directory.
    assert_eq!(
        files_in(&sub, &["--include", "mod_a"]),
        vec!["mod_a/calc.py"]
    );

    // A pattern that matches nothing in the repo fails the way --files does.
    for flag in ["--files", "--include"] {
        let out = brakecheck_cmd()
            .unwrap()
            .args(["-C", root.to_str().unwrap(), "--uncommitted", "--dry-run"])
            .args([flag, "nope/*.py"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{flag}");
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("glob pattern 'nope/*.py' matched 0 supported source files"),
            "{flag}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn include_that_removes_every_changed_file_warns_and_keeps_the_exit_code() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("core")).unwrap();
    std::fs::write(root.join("core/calc.py"), "def f(x):\n    return x\n").unwrap();
    std::fs::write(root.join("README.md"), "# demo\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);
    // A docs-only change, checked by a job scoped to the core code.
    std::fs::write(root.join("README.md"), "# demo\n\nMore words.\n").unwrap();

    let run = |extra: &[&str]| {
        brakecheck_cmd()
            .unwrap()
            .args(["-C", root.to_str().unwrap(), "--uncommitted", "--no-cache"])
            .args(["--format", "json"])
            .args(extra)
            .output()
            .unwrap()
    };
    let plain = run(&[]);
    let scoped = run(&["--include", "core/**"]);
    assert_eq!(scoped.status.code(), plain.status.code());
    assert_eq!(scoped.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&scoped.stderr);
    let expected = "--include core/** left no changed source files to check: they removed 1 of 1 changed file(s)";
    assert!(stderr.contains(expected), "stderr: {stderr}");
    let rep: serde_json::Value = serde_json::from_slice(&scoped.stdout).unwrap();
    assert_eq!(rep["warnings"], serde_json::json!([expected]), "{rep}");
    let plain_rep: serde_json::Value = serde_json::from_slice(&plain.stdout).unwrap();
    assert!(plain_rep.get("warnings").is_none(), "{plain_rep}");

    // Every pattern is named, excludes included.
    std::fs::write(root.join("core/calc.py"), "def f(x):\n    return x + 1\n").unwrap();
    let both = run(&[
        "--include",
        "core",
        "--exclude",
        "core/calc.py",
        "--dry-run",
    ]);
    assert_eq!(both.status.code(), Some(0));
    let rep: serde_json::Value = serde_json::from_slice(&both.stdout).unwrap();
    assert_eq!(
        rep["warnings"],
        serde_json::json!([
            "--include core --exclude core/calc.py left no changed source files to check: they removed 2 of 2 changed file(s)"
        ]),
        "{rep}"
    );
}

#[test]
fn include_scopes_mutation_but_changed_tests_are_still_audited() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::create_dir_all(root.join("docs")).unwrap();
    std::fs::write(root.join("src/a.py"), "def f(x):\n    return x\n").unwrap();
    std::fs::write(root.join("src/b.py"), "def g(x):\n    return x\n").unwrap();
    std::fs::write(root.join("docs/notes.md"), "notes\n").unwrap();
    std::fs::write(
        root.join("tests/test_a.py"),
        "from src.a import f\n\ndef test_f():\n    assert f(1) == 1\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);
    std::fs::write(
        root.join("src/a.py"),
        "def f(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/b.py"),
        "def g(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();
    // A new test that checks nothing.
    std::fs::write(
        root.join("tests/test_a.py"),
        "from src.a import f\n\ndef test_f():\n    assert f(1) == 1\n\ndef test_new():\n    assert True\n",
    )
    .unwrap();

    let run = |extra: &[&str]| {
        let out = brakecheck_cmd()
            .unwrap()
            .args(["-C", root.to_str().unwrap(), "--uncommitted", "--no-cache"])
            .args(["--dry-run", "--fail-on-hollow", "--format", "json"])
            .args(extra)
            .output()
            .unwrap();
        let rep: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
        (out.status.code(), rep)
    };
    let hollow_in = |rep: &serde_json::Value| -> Vec<String> {
        rep["hollow_findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["file"].as_str().unwrap().to_string())
            .collect()
    };
    let files_of = |rep: &serde_json::Value| -> std::collections::BTreeSet<String> {
        rep["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["file"].as_str().unwrap().to_string())
            .collect()
    };

    let (plain_code, plain) = run(&[]);
    assert_eq!(hollow_in(&plain), ["tests/test_a.py"], "{plain}");
    assert_eq!(files_of(&plain).len(), 2, "{plain}");

    // Scoped to one source file: only that file is mutated, the hollow test is still found
    // and still fails the gate.
    let (code, scoped) = run(&["--include", "src/a.py"]);
    assert_eq!(hollow_in(&scoped), ["tests/test_a.py"], "{scoped}");
    assert_eq!(code, plain_code);
    assert_eq!(code, Some(1));
    assert_eq!(
        files_of(&scoped).into_iter().collect::<Vec<_>>(),
        ["src/a.py"],
        "{scoped}"
    );
    assert_eq!(scoped["test_files"], plain["test_files"]);
    assert_eq!(scoped["source_files"], 1);

    // A directory with no source files is a mistake, as it is for --files.
    let out = brakecheck_cmd()
        .unwrap()
        .args([
            "-C",
            root.to_str().unwrap(),
            "--uncommitted",
            "--include",
            "docs",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("directory 'docs' contains 0 supported source files"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Excluding it is harmless.
    let (code, _) = run(&["--exclude", "docs"]);
    assert_eq!(code, plain_code);
}

#[cfg(unix)]
#[test]
fn vitest_wrapper_config_is_only_a_retry_after_vite_denies_a_linked_path() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join("node_modules/.bin")).unwrap();
    // A CommonJS package whose config uses require(): Vite can only load it as CJS.
    std::fs::write(
        repo.join("package.json"),
        r#"{"name":"demo","devDependencies":{"vitest":"^3.0.0"}}"#,
    )
    .unwrap();
    std::fs::write(
        repo.join("vite.config.js"),
        "const { defineConfig } = require('vitest/config');\nmodule.exports = defineConfig({});\n",
    )
    .unwrap();
    std::fs::write(repo.join(".gitignore"), "node_modules/\n").unwrap();
    std::fs::write(
        repo.join("src/calc.js"),
        "export function f(x) {\n  return x;\n}\n",
    )
    .unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    std::fs::write(
        repo.join("src/calc.js"),
        "export function f(x) {\n  return x + 1;\n}\n",
    )
    .unwrap();

    // Stand-in for vitest: records its arguments and fails the way real Vite does in each case.
    let log = tmp.path().join("vitest.log");
    let mode = tmp.path().join("mode");
    let fake = format!(
        r#"#!/bin/sh
echo "$*" >> '{log}'
case "$*" in *.brakecheck.vitest.config.mjs*) wrapped=1 ;; *) wrapped=0 ;; esac
denied='Error: Denied ID /real/repo/node_modules/demo-font/a.woff2?url'
esm='Error: Dynamic require of "vitest/config" is not supported'
case "$(cat '{mode}'):$wrapped" in
  cjs:1) echo "$esm"; exit 1 ;;
  denied:0) echo "$denied"; exit 1 ;;
  denied-both:0) echo "$denied"; exit 1 ;;
  denied-both:1) echo "$esm"; exit 1 ;;
esac
exit 0
"#,
        log = log.display(),
        mode = mode.display()
    );
    let bin = repo.join("node_modules/.bin/vitest");
    std::fs::write(&bin, fake).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let run = |m: &str| {
        std::fs::write(&mode, m).unwrap();
        let _ = std::fs::remove_file(&log);
        let out = brakecheck_cmd()
            .unwrap()
            .args(["-C", repo.to_str().unwrap(), "--files", "src/calc.js"])
            .args(["--no-cache", "--no-hollow", "--max-mutants", "1"])
            .args(["--format", "json"])
            .output()
            .unwrap();
        let calls: Vec<bool> = std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(|l| l.contains(".brakecheck.vitest.config.mjs"))
            .collect();
        (out, calls)
    };

    // No Denied ID: exactly the v0.5.0 run, never the wrapper.
    let (out, calls) = run("cjs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(2), "stderr: {stderr}");
    assert!(!calls.is_empty() && calls.iter().all(|w| !w), "{calls:?}");
    let rep: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["runner"], "vitest related (1 file)");
    assert!(!rep.to_string().contains("wrapper config"), "{rep}");

    // Denied ID: one plain baseline, then the wrapped retry, with a warning saying so.
    let (out, calls) = run("denied");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(2), "stderr: {stderr}");
    assert_eq!(calls.first(), Some(&false), "{calls:?}");
    assert!(
        calls[1..].iter().all(|w| *w) && calls.len() > 1,
        "{calls:?}"
    );
    let rep: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["runner"], "vitest related (1 file)");
    let warnings = rep["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w
            .as_str()
            .unwrap()
            .contains("temporary wrapper config (.brakecheck.vitest.config.mjs)")),
        "{rep}"
    );
    assert!(!repo.join(".brakecheck.vitest.config.mjs").exists());

    // The wrapper fails too: the original Denied failure is what gets reported.
    let (out, _) = run("denied-both");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "stderr: {stderr}");
    assert!(
        stderr.contains("baseline tests failed before mutating (vitest related (1 file))"),
        "stderr: {stderr}"
    );
    assert!(stderr.contains("Denied ID"), "stderr: {stderr}");
    assert!(!stderr.contains("Dynamic require"), "stderr: {stderr}");
}

/// Entries 13, 15, 16 and 17 of the field notes: dry-run JSON lists the planned mutants only in
/// `candidates`, with no survivors and a `null` score, survivors carry a nested `nearest_test`,
/// progress reaches stderr when it is not a TTY, and the sample rule is shown.
#[test]
fn reports_show_candidates_sample_rule_progress_and_nearest_test() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for dir in ["pkg/app", "pkg/tests/unit"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    for init in [
        "pkg/__init__.py",
        "pkg/app/__init__.py",
        "pkg/tests/__init__.py",
        "pkg/tests/unit/__init__.py",
    ] {
        std::fs::write(root.join(init), "").unwrap();
    }
    std::fs::write(
        root.join("pkg/app/calc.py"),
        "\
def price(x, y):
    if x < 0:
        return -1
    if y < 0:
        return -2
    if x == y:
        return 0
    return x + y
",
    )
    .unwrap();
    // Reaches both picked mutants but checks nothing, so every mutant survives.
    std::fs::write(
        root.join("pkg/tests/unit/test_calc.py"),
        "import unittest\nfrom pkg.app.calc import price\nclass T(unittest.TestCase):\n    def test_runs(self):\n        price(2, 3)\n        price(-1, 3)\n        self.assertIsNotNone(price)\n",
    )
    .unwrap();
    let py = if cfg!(windows) { "python" } else { "python3" };
    let cmd = format!("{py} -m unittest discover -s pkg/tests -t .");
    let base = [
        "-C",
        root.to_str().unwrap(),
        "--files",
        "pkg/app/calc.py",
        "--max-mutants",
        "2",
        "--no-cache",
        "--no-hollow",
        "--cmd",
        &cmd,
    ];
    let run = |extra: &[&str]| {
        let out = brakecheck_cmd()
            .unwrap()
            .args(base)
            .args(extra)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };

    // Entry 13: dry-run JSON.
    let dry: serde_json::Value =
        serde_json::from_slice(&run(&["--dry-run", "--format", "json"]).stdout).unwrap();
    assert!(dry["score_pct"].is_null(), "{dry}");
    assert_eq!(dry["dry_run"].as_bool(), Some(true), "{dry}");
    assert_eq!(dry["survivors"], serde_json::json!([]), "{dry}");
    assert_eq!(dry["not_run"], serde_json::json!([]), "{dry}");
    for field in ["tested", "killed", "survived_count", "uncovered_count"] {
        assert_eq!(dry[field], 0, "{field}: {dry}");
    }
    let candidates = dry["candidates"].as_array().unwrap();
    let candidate_keys: Vec<&str> = candidates
        .iter()
        .map(|c| c["key"].as_str().unwrap())
        .collect();
    assert_eq!(candidate_keys.len(), 2, "{dry}");
    assert!(candidates.iter().all(|c| c.get("status").is_none()));
    let dry_md = String::from_utf8(run(&["--dry-run", "--format", "markdown"]).stdout).unwrap();
    assert!(dry_md.contains("Dry run: no tests ran"), "{dry_md}");
    assert!(
        !dry_md.contains("killed") && !dry_md.contains("survived"),
        "{dry_md}"
    );

    // Entry 17: the sample rule, in JSON and in the text report.
    let sel = &dry["selection"];
    assert_eq!(sel["max_mutants"].as_u64(), Some(2), "{dry}");
    assert_eq!(sel["selected"]["critical"].as_u64(), Some(2), "{dry}");
    assert!(sel["available"]["critical"].as_u64().unwrap() > 2, "{dry}");
    let text = String::from_utf8(run(&["--dry-run", "--no-color"]).stdout).unwrap();
    let crit = sel["available"]["critical"].as_u64().unwrap();
    assert!(
        text.contains(&format!("sample picked 2 of {crit} critical")),
        "{text}"
    );

    // Entry 16: progress on stderr with `--format json -o file`, stdout untouched.
    let report_path = root.join("report.json");
    let out = run(&["--format", "json", "-o", report_path.to_str().unwrap()]);
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("brakecheck: running 0/2 mutants"),
        "{stderr}"
    );
    assert!(
        stderr.contains("brakecheck: 2/2 mutants (0 killed, 2 survived, ETA 0s)"),
        "{stderr}"
    );
    assert!(!stderr.contains('\r'), "no TTY redraws in a log: {stderr}");
    assert!(
        !stderr.contains("1/2 mutants"),
        "plain progress is sparse: {stderr}"
    );
    // A single mutant gets no progress lines, and `--only` has no sample rule.
    let one = run(&["--only", candidate_keys[0], "--format", "json"]);
    let one_err = String::from_utf8_lossy(&one.stderr);
    assert!(!one_err.contains("mutants ("), "{one_err}");
    let one_report: serde_json::Value = serde_json::from_slice(&one.stdout).unwrap();
    assert_eq!(one_report["tested"].as_u64(), Some(1), "{one_report}");
    assert!(one_report["selection"].is_null(), "{one_report}");

    // Entry 15: the nested test is found. (`covered: null` for unknown coverage is checked by
    // the `mutant` unit tests; every survivor here has known coverage.)
    let report: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&report_path).unwrap()).unwrap();
    assert!(
        report["candidates"].is_null(),
        "real runs have no candidates"
    );
    let survivors = report["survivors"].as_array().unwrap();
    assert_eq!(survivors.len(), 2, "{report}");
    for s in survivors {
        assert_eq!(
            s["nearest_test"].as_str(),
            Some("pkg/tests/unit/test_calc.py"),
            "{s}"
        );
    }
}

/// The baseline limit has a 5 s floor; a smaller value must not be raised silently.
#[test]
fn baseline_timeout_below_the_floor_says_it_was_raised() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("app.py"), CLAMP_PY).unwrap();
    std::fs::write(root.join("check.py"), CLAMP_CHECK_PY).unwrap();
    let cmd = format!("{} check.py", py_bin());
    let note = "baseline timeout 2s raised to the 5s minimum";
    let (_, report, stderr) = run_app_json(
        root,
        cache.path(),
        &["--no-cache", "--cmd", &cmd, "--baseline-timeout-secs", "2"],
    );
    assert!(report["tested"].as_u64().unwrap() > 0, "{report} {stderr}");
    assert!(stderr.contains(note), "{stderr}");
    let (_, _, stderr) = run_app_json(
        root,
        cache.path(),
        &["--no-cache", "--cmd", &cmd, "--baseline-timeout-secs", "5"],
    );
    assert!(!stderr.contains("raised to the 5s minimum"), "{stderr}");
}

/// A baseline that fails on a missing Python module points to the `python` setting, unless one
/// is set. Under pytest the import error also gets a "first failure" line.
#[test]
fn missing_python_module_points_to_the_python_setting() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("app.py"), CLAMP_PY).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(
        root.join("tests/test_app.py"),
        "import unittest\nimport not_installed_pkg_bc\nfrom app import clamp\n\n\nclass T(unittest.TestCase):\n    def test_low(self):\n        self.assertEqual(clamp(-1), 0)\n",
    )
    .unwrap();
    let hint = "set `python = \"path/to/venv/bin/python\"` in .brakecheck.toml";
    let run = |root: &Path| {
        brakecheck_cmd()
            .unwrap()
            .arg("-C")
            .arg(root)
            .args(["--files", "app.py", "--no-cache", "--format", "json"])
            .env("XDG_CACHE_HOME", cache.path())
            .output()
            .unwrap()
    };
    let out = run(root);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("baseline tests failed before mutating"),
        "{stderr}"
    );
    assert!(stderr.contains(hint), "{stderr}");
    // The runner label reads `(python3 -m pytest ...)` when pytest is installed, as it is in CI.
    if stderr.contains("-m pytest") {
        assert!(
            stderr.contains(
                "first failure: tests/test_app.py: ModuleNotFoundError: No module named 'not_installed_pkg_bc'"
            ),
            "{stderr}"
        );
    }

    std::fs::write(
        root.join(".brakecheck.toml"),
        format!("python = {:?}\n", py_bin()),
    )
    .unwrap();
    let out = run(root);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("No module named"), "{stderr}");
    assert!(!stderr.contains(hint), "{stderr}");
}

/// Benchmark files are skipped like the other default ignores, counted in the summary, and still
/// mutated with `--no-default-ignore` or when named with `--files`.
#[test]
fn benchmark_files_are_skipped_and_counted() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let files = [
        "src/clamp.ts",
        "src/clamp.bench.ts",
        "pkg/bench_clamp.py",
        "pkg/clamp_bench.py",
        "crates/core/benches/speed.rs",
    ];
    for f in files {
        std::fs::create_dir_all(root.join(f).parent().unwrap()).unwrap();
        std::fs::write(root.join(f), "\n").unwrap();
    }
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "base"]);
    let ts = "export function clamp(x: number): number {\n  if (x < 0) {\n    return 0;\n  }\n  return x;\n}\n";
    let py = "def clamp(x):\n    if x < 0:\n        return 0\n    return x\n";
    let rs = "pub fn clamp(x: i32) -> i32 {\n    if x < 0 {\n        return 0;\n    }\n    x\n}\n";
    std::fs::write(root.join("src/clamp.ts"), ts).unwrap();
    std::fs::write(root.join("src/clamp.bench.ts"), ts).unwrap();
    std::fs::write(root.join("pkg/bench_clamp.py"), py).unwrap();
    std::fs::write(root.join("pkg/clamp_bench.py"), py).unwrap();
    std::fs::write(root.join("crates/core/benches/speed.rs"), rs).unwrap();

    let dry = |extra: &[&str]| -> (serde_json::Value, String) {
        let out = brakecheck_cmd()
            .unwrap()
            .arg("-C")
            .arg(root)
            .args(extra)
            .args(["--dry-run", "--max-mutants", "0", "--format", "json"])
            .env("XDG_CACHE_HOME", cache.path())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        let report = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("no JSON ({e}): {stderr}"));
        (report, stderr)
    };
    let mutated = |report: &serde_json::Value| -> std::collections::BTreeSet<String> {
        report["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["file"].as_str().unwrap().to_string())
            .collect()
    };

    let (report, stderr) = dry(&["--uncommitted"]);
    assert_eq!(
        mutated(&report),
        ["src/clamp.ts".to_string()].into(),
        "{report} {stderr}"
    );
    assert_eq!(report["benchmark_files_skipped"], 4, "{report}");
    assert_eq!(report["source_files"], 1, "{report}");

    let (report, _) = dry(&["--uncommitted", "--no-default-ignore"]);
    assert_eq!(mutated(&report).len(), 5, "{report}");
    assert_eq!(report["benchmark_files_skipped"], 0, "{report}");

    let (report, _) = dry(&["--files", "src/clamp.bench.ts"]);
    assert_eq!(
        mutated(&report),
        ["src/clamp.bench.ts".to_string()].into(),
        "{report}"
    );

    let out = brakecheck_cmd()
        .unwrap()
        .arg("-C")
        .arg(root)
        .args(["--uncommitted", "--dry-run", "--no-color"])
        .env("XDG_CACHE_HOME", cache.path())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("1 source file, 0 test files, 4 benchmark files skipped"),
        "{text}"
    );
}

/// Outside a git repo the file walk must not read installed packages in `.tox` or
/// `site-packages`, for `audit` or for `--files <dir>`.
#[test]
fn file_walk_outside_git_skips_tox_and_site_packages() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let hollow = "def test_nothing():\n    pass\n";
    let src = "def clamp(x):\n    if x < 0:\n        return 0\n    return x\n";
    for dir in [
        "",
        ".tox/py312/lib/python3.12/site-packages/dep/",
        // Not under site-packages, so only the `.tox` skip keeps it out.
        ".tox/py312/tmp/proj/",
        "env/lib/python3.12/site-packages/dep/",
    ] {
        std::fs::create_dir_all(root.join(dir).join("tests")).unwrap();
        std::fs::write(root.join(dir).join("tests/test_hollow.py"), hollow).unwrap();
        std::fs::write(root.join(dir).join("clamp.py"), src).unwrap();
    }
    let out = brakecheck_cmd()
        .unwrap()
        .args(["audit", "--format", "json", "--dir"])
        .arg(root)
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("no JSON ({e}): {}", String::from_utf8_lossy(&out.stderr)));
    let files: Vec<&str> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["file"].as_str().unwrap())
        .collect();
    assert_eq!(files, ["tests/test_hollow.py"], "{report}");

    let cache = tempfile::tempdir().unwrap();
    let out = brakecheck_cmd()
        .unwrap()
        .arg("-C")
        .arg(root)
        .args(["--files", ".", "--dry-run", "--format", "json"])
        .env("XDG_CACHE_HOME", cache.path())
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("no JSON ({e}): {}", String::from_utf8_lossy(&out.stderr)));
    let files: std::collections::BTreeSet<&str> = report["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["file"].as_str().unwrap())
        .collect();
    assert_eq!(files, ["clamp.py"].into(), "{report}");
}

/// A report written to a file from cached results says so on stderr, since nothing else is
/// printed and no test ran.
#[test]
fn cached_report_written_to_a_file_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let out_dir = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("app.py"), CLAMP_PY).unwrap();
    std::fs::write(root.join("check.py"), CLAMP_CHECK_PY).unwrap();
    let report_path = out_dir.path().join("report.json");
    let cmd = format!("{} check.py", py_bin());
    let run = || {
        brakecheck_cmd()
            .unwrap()
            .arg("-C")
            .arg(root)
            .args(["--files", "app.py", "--cmd", &cmd, "--format", "json", "-o"])
            .arg(&report_path)
            .env("XDG_CACHE_HOME", cache.path())
            .output()
            .unwrap()
    };
    let first = run();
    let stderr = String::from_utf8_lossy(&first.stderr).to_string();
    assert!(first.status.success(), "{stderr}");
    assert!(!stderr.contains("from cached results"), "{stderr}");
    let report: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&report_path).unwrap()).unwrap();
    assert_eq!(report["cache_hit"], false, "{report}");

    let again = run();
    let stderr = String::from_utf8_lossy(&again.stderr).to_string();
    assert!(again.status.success(), "{stderr}");
    assert!(again.stdout.is_empty());
    let report: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&report_path).unwrap()).unwrap();
    assert_eq!(report["cache_hit"], true, "{report}");
    let notes: Vec<&str> = stderr
        .lines()
        .filter(|l| l.contains("from cached results"))
        .collect();
    assert_eq!(notes.len(), 1, "{stderr}");
    assert!(notes[0].contains("report.json"), "{stderr}");
}

/// The isolated copies reach `node_modules` through a link (a symlink, or on Windows a directory
/// junction) and run with several workers. The link must work for the repo path git prints
/// (forward slashes on Windows), and removing the copies must leave the real `node_modules` alone.
#[test]
fn isolated_copies_link_node_modules_and_leave_it_intact() {
    let tmp = tempfile::tempdir().unwrap();
    // No space in the repo path: a quoted path hid the old `mklink` failure.
    let root = tmp.path().join("repo");
    let temp_root = tmp.path().join("bc tmp");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::create_dir_all(root.join("node_modules/limits")).unwrap();
    std::fs::create_dir_all(&temp_root).unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"sample","type":"module"}"#,
    )
    .unwrap();
    std::fs::write(root.join(".gitignore"), "node_modules/\n").unwrap();
    let pkg_json = r#"{"name":"limits","type":"module","main":"index.js"}"#;
    let pkg_index = "export const MAX = 10;\n";
    std::fs::write(root.join("node_modules/limits/package.json"), pkg_json).unwrap();
    std::fs::write(root.join("node_modules/limits/index.js"), pkg_index).unwrap();
    std::fs::write(
        root.join("src/clamp.js"),
        "export function clamp(x) {\n  return x;\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("tests/clamp.test.js"),
        "import test from 'node:test';\nimport assert from 'node:assert/strict';\nimport { clamp } from '../src/clamp.js';\ntest('keeps a value', () => { assert.equal(clamp(3), 3); });\n",
    )
    .unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "init"]);

    // Line 4 needs `MAX` from node_modules and is never tested above the limit, so its mutants
    // survive. If a copy could not reach node_modules every test there would fail, and they
    // would come back killed.
    std::fs::write(
        root.join("src/clamp.js"),
        "import { MAX } from 'limits';\nexport function clamp(x) {\n  if (x < 0) return 0;\n  if (x > MAX) return MAX;\n  return x;\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("tests/clamp.test.js"),
        "import test from 'node:test';\nimport assert from 'node:assert/strict';\nimport { clamp } from '../src/clamp.js';\ntest('keeps a value', () => { assert.equal(clamp(3), 3); });\ntest('raises a negative', () => { assert.equal(clamp(-5), 0); });\n",
    )
    .unwrap();

    let out = brakecheck_cmd()
        .unwrap()
        .arg("-C")
        .arg(&root)
        .args([
            "--uncommitted",
            "--no-cache",
            "--workers",
            "3",
            "--format",
            "json",
        ])
        .env("TMPDIR", &temp_root)
        .env("TMP", &temp_root)
        .env("TEMP", &temp_root)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "stderr: {stderr}");
    assert!(
        !stderr.contains("falling back to atomic in-place"),
        "stderr: {stderr}"
    );
    assert!(!stderr.contains("could not be made"), "stderr: {stderr}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let lines = |key: &str| -> Vec<u64> {
        let mut v: Vec<u64> = report[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["line"].as_u64().unwrap())
            .collect();
        v.sort();
        v
    };
    // The boundary flip on line 3 is equivalent (`x <= 0` also returns 0 for 0), so it survives.
    assert_eq!(lines("killed_mutants"), [3, 3], "{report}");
    assert_eq!(lines("survivors"), [3, 4, 4, 4], "{report}");
    for s in report["survivors"].as_array().unwrap() {
        assert_ne!(s["ran"], false, "{report}");
        // A worker copy without node_modules fails every test there; the recheck would turn
        // those kills back into survivors and say so here.
        assert!(
            s.get("unreproduced_failure").is_none_or(|v| v.is_null()),
            "{report}"
        );
    }
    assert_eq!(report["workers"], 3, "{report}");
    assert!(report.get("warnings").is_none(), "{report}");

    assert_eq!(
        std::fs::read_to_string(root.join("node_modules/limits/index.js")).unwrap(),
        pkg_index
    );
    assert_eq!(
        std::fs::read_to_string(root.join("node_modules/limits/package.json")).unwrap(),
        pkg_json
    );
    let left: Vec<_> = std::fs::read_dir(&temp_root)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert!(left.is_empty(), "isolated copies left behind: {left:?}");
}

#[test]
fn a_failed_run_preserves_existing_files_at_the_output_path() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("app.py"), CLAMP_PY).unwrap();
    std::fs::write(root.join("check.py"), "raise SystemExit(1)\n").unwrap();
    let report = root.join("out/report.json");
    std::fs::create_dir_all(report.parent().unwrap()).unwrap();
    let cmd = format!("{} check.py", py_bin());
    let run = |files: &str, out_path: &Path| {
        brakecheck_cmd()
            .unwrap()
            .arg("-C")
            .arg(root)
            .args(["--files", files, "--no-cache", "--cmd", &cmd])
            .args(["--format", "json", "-o"])
            .arg(out_path)
            .output()
            .unwrap()
    };

    // A usage error (the named file does not exist): nothing ran, the file stays.
    std::fs::write(&report, "{\"stale\": true}").unwrap();
    let out = run("missing.py", &report);
    assert_eq!(out.status.code(), Some(2));
    assert!(report.exists(), "{}", String::from_utf8_lossy(&out.stderr));

    // So do a bad range and an `--only` key that matches nothing, which are found later.
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);
    for args in [
        vec!["nosuchref..HEAD"],
        vec!["--files", "app.py", "--only", "zzzzzzzz"],
    ] {
        let out = brakecheck_cmd()
            .unwrap()
            .arg("-C")
            .arg(root)
            .args(&args)
            .args(["--no-cache", "--cmd", &cmd, "--format", "json", "-o"])
            .arg(&report)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(report.exists(), "{args:?}: {stderr}");
        assert!(
            !stderr.contains("this run wrote no report"),
            "{args:?}: {stderr}"
        );
    }

    let out = run("app.py", &report);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("baseline tests failed before mutating"),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&report).unwrap(),
        "{\"stale\": true}"
    );
    assert!(
        stderr.contains("report.json was left unchanged; this run wrote no report"),
        "{stderr}"
    );

    // The output path can accidentally name source rather than a previous report.
    let out = run("app.py", &root.join("app.py"));
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        std::fs::read_to_string(root.join("app.py")).unwrap(),
        CLAMP_PY
    );

    // A directory at the path is not touched.
    let dir = root.join("out/dir.json");
    std::fs::create_dir_all(&dir).unwrap();
    let out = run("app.py", &dir);
    assert_eq!(out.status.code(), Some(2));
    assert!(dir.is_dir());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("this run wrote no report"));

    // Neither is a symlink, nor the file it points to.
    #[cfg(unix)]
    {
        let target = tmp.path().join("kept.json");
        std::fs::write(&target, "{}").unwrap();
        let link = root.join("out/link.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let out = run("app.py", &link);
        assert_eq!(out.status.code(), Some(2));
        assert!(std::fs::symlink_metadata(&link).is_ok());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{}");
    }
}

#[test]
fn a_timeout_cannot_pass_a_positive_score_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("app.py"),
        "def clamp(x):\n    if x < 0:\n        return 0\n    return x\n",
    )
    .unwrap();
    std::fs::write(
        root.join("check.py"),
        "import time\nfrom app import clamp\nif clamp(-1) != 0:\n    time.sleep(30)\n",
    )
    .unwrap();
    let cmd = format!("{} check.py", py_bin());
    let report = root.join("report.json");
    std::fs::write(&report, "old result").unwrap();
    let out = brakecheck_cmd()
        .unwrap()
        .arg("-C")
        .arg(root)
        .args(["--files", "app.py", "--cmd", &cmd, "--no-cache", "-j", "1"])
        .args([
            "--max-mutants",
            "1",
            "--min-timeout-ms",
            "1000",
            "--fail-under",
            "100",
        ])
        .args(["--format", "json", "-o"])
        .arg(&report)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let result: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap();
    assert_eq!(result["tested"], 1, "{result}");
    assert_eq!(result["killed"], 0, "{result}");
    assert_eq!(
        result["timed_out_mutants"][0]["status"], "timeout",
        "{result}"
    );
    assert_eq!(result["killed_mutants"], serde_json::json!([]), "{result}");
    assert_eq!(result["score_pct"], 0.0, "{result}");
    assert_eq!(result["gate_passed"], false, "{result}");
}

/// `--files benches` on a top-level `benches/` folder: its files are skipped by the default
/// ignore list, and the error says so instead of claiming the folder has no source files.
#[test]
fn a_named_folder_skipped_by_the_default_ignore_list_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("benches")).unwrap();
    std::fs::create_dir_all(root.join("docs")).unwrap();
    std::fs::write(
        root.join("benches/speed.rs"),
        "pub fn clamp(x: i32) -> i32 {\n    if x < 0 {\n        return 0;\n    }\n    x\n}\n",
    )
    .unwrap();
    std::fs::write(root.join("docs/notes.md"), "notes\n").unwrap();
    std::fs::create_dir_all(root.join("examples")).unwrap();
    for name in ["a.py", "b.py"] {
        std::fs::write(
            root.join("examples").join(name),
            "def f(x):\n    if x < 0:\n        return 0\n    return x\n",
        )
        .unwrap();
    }
    let run = |files: &str| {
        let out = brakecheck_cmd()
            .unwrap()
            .arg("-C")
            .arg(root)
            .args(["--files", files, "--dry-run"])
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };
    let (code, stderr) = run("benches");
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains(
            "directory 'benches' has 1 source file, but the default ignore list skips it; pass --no-default-ignore to include it"
        ),
        "{stderr}"
    );
    let (code, stderr) = run("examples");
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains(
            "directory 'examples' has 2 source files, but the default ignore list skips them; pass --no-default-ignore to include them"
        ),
        "{stderr}"
    );
    // A folder with no source files at all keeps the old message.
    let (code, stderr) = run("docs");
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains("directory 'docs' contains 0 supported source files"),
        "{stderr}"
    );
}

// Accepting audit findings (`[[accept_finding]]`).

const SAME_NAMED_HOLLOW_PY: &str = "\
class TestA:
    def test_runs(self):
        run()

class TestB:
    def test_runs(self):
        run()

def test_other():
    run()
";

fn accept_finding_repo() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(root.join("tests/test_jobs.py"), SAME_NAMED_HOLLOW_PY).unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);
    tmp
}

fn audit_json(root: &Path, extra: &[&str]) -> (i32, serde_json::Value) {
    let out = brakecheck_cmd()
        .unwrap()
        .args(["audit", "-C", root.to_str().unwrap(), "--format", "json"])
        .args(extra)
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "audit json: {e}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.code().unwrap_or(-1), v)
}

fn keys_for(report: &serde_json::Value, field: &str, test: &str) -> Vec<String> {
    report[field]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["test_name"] == test)
        .map(|f| f["key"].as_str().unwrap().to_string())
        .collect()
}

fn diff_audit_json(root: &Path, scope: &str) -> (i32, serde_json::Value) {
    let out = brakecheck_cmd()
        .unwrap()
        .arg("-C")
        .arg(root)
        .args([scope, "--dry-run", "--fail-on-hollow", "--format", "json"])
        .output()
        .unwrap();
    let report = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    (out.status.code().unwrap(), report)
}

fn accept_finding_cmd(root: &Path, key: &str, reason: &str) -> std::process::Output {
    brakecheck_cmd()
        .unwrap()
        .args([
            "accept",
            "--finding",
            key,
            "--reason",
            reason,
            "-C",
            root.to_str().unwrap(),
        ])
        .output()
        .unwrap()
}

#[test]
fn accept_finding_removes_one_same_named_finding_and_leaves_the_rest() {
    let tmp = accept_finding_repo();
    let root = tmp.path();
    let (code, before) = audit_json(root, &["--fail-on-hollow"]);
    let keys = keys_for(&before, "findings", "test_runs");
    assert_eq!(keys.len(), 2, "{before}");
    assert_ne!(keys[0], keys[1], "same-named findings need their own keys");
    assert_eq!(before["accepted_count"], 0);
    assert_eq!(before["accepted_findings"], serde_json::json!([]));
    assert_eq!(before["unused_accepts"], serde_json::json!([]));
    let total = before["findings"].as_array().unwrap().len();
    let high_before = before["high_count"].as_u64().unwrap();

    // Unknown key: exit 2, nothing written.
    let bad = accept_finding_cmd(root, "00000000", "looked at it");
    assert_eq!(bad.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad.stderr).contains("brakecheck audit"));
    assert!(!root.join(".brakecheck-accept.toml").exists());
    // Empty reason: refused, nothing written.
    let empty = accept_finding_cmd(root, &keys[0], "  ");
    assert!(!empty.status.success());
    assert!(!root.join(".brakecheck-accept.toml").exists());
    // --file is a mutant option and is rejected with --finding.
    let with_file = brakecheck_cmd()
        .unwrap()
        .args([
            "accept",
            "--finding",
            &keys[0],
            "--reason",
            "x",
            "--file",
            "a",
        ])
        .args(["-C", root.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!with_file.status.success());
    assert!(!root.join(".brakecheck-accept.toml").exists());

    let ok = accept_finding_cmd(root, &keys[0], "drives the job runner end to end");
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let file = std::fs::read_to_string(root.join(".brakecheck-accept.toml")).unwrap();
    assert!(file.contains("[[accept_finding]]"), "{file}");
    assert!(file.contains(&format!("key = \"{}\"", keys[0])), "{file}");
    assert!(file.contains("file = \"tests/test_jobs.py\""), "{file}");
    assert!(file.contains("test = \"test_runs\""), "{file}");

    let (_, after) = audit_json(root, &[]);
    assert_eq!(after["findings"].as_array().unwrap().len(), total - 1);
    assert_eq!(
        keys_for(&after, "findings", "test_runs"),
        vec![keys[1].clone()]
    );
    assert_eq!(after["accepted_count"], 1);
    assert_eq!(after["accepted_findings"][0]["key"], keys[0].as_str());
    assert_eq!(
        after["accepted_findings"][0]["reason"],
        "drives the job runner end to end"
    );
    assert_eq!(after["unused_accepts"], serde_json::json!([]));
    let sev = before["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["key"] == keys[0].as_str())
        .unwrap()["severity"]
        .clone();
    if sev == "high" {
        assert_eq!(after["high_count"].as_u64().unwrap(), high_before - 1);
    }
    assert!(
        after["health_score_pct"].as_f64().unwrap() > before["health_score_pct"].as_f64().unwrap()
    );
    let _ = code;

    // Terminal: the key shows next to a finding, the accepted one only as a count without --all.
    let term = brakecheck_cmd()
        .unwrap()
        .args(["audit", "-C", root.to_str().unwrap(), "--no-color"])
        .output()
        .unwrap();
    let t = String::from_utf8_lossy(&term.stdout);
    assert!(t.contains(&format!("[{}]", keys[1])), "{t}");
    assert!(t.contains("1 accepted in .brakecheck-accept.toml"), "{t}");
    assert!(!t.contains("drives the job runner"), "{t}");
    let term_all = brakecheck_cmd()
        .unwrap()
        .args(["audit", "-C", root.to_str().unwrap(), "--no-color", "--all"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&term_all.stdout).contains("drives the job runner"));
    let md = brakecheck_cmd()
        .unwrap()
        .args([
            "audit",
            "-C",
            root.to_str().unwrap(),
            "--format",
            "markdown",
            "--all",
        ])
        .output()
        .unwrap();
    let m = String::from_utf8_lossy(&md.stdout);
    assert!(m.contains("1 accepted in `.brakecheck-accept.toml`"), "{m}");
    assert!(m.contains("| Issue | Location | Test | Reason |"), "{m}");
    assert!(m.contains("drives the job runner"), "{m}");

    // A later same-named hollow test is still reported.
    let mut src = SAME_NAMED_HOLLOW_PY.to_string();
    src.push_str("\nclass TestC:\n    def test_runs(self):\n        run()\n");
    std::fs::write(root.join("tests/test_jobs.py"), &src).unwrap();
    let (_, later) = audit_json(root, &[]);
    assert_eq!(
        keys_for(&later, "findings", "test_runs").len(),
        2,
        "{later}"
    );
    assert_eq!(later["accepted_count"], 1);
}

#[test]
fn accepted_finding_leaves_the_gate_and_a_bad_entry_does_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(
        root.join("tests/test_one.py"),
        "def test_runs():\n    run()\n\ndef test_ok():\n    assert run() == 1\n",
    )
    .unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "init"]);
    let (code, before) = audit_json(root, &["--fail-on-hollow", "--fail-under", "100"]);
    assert_eq!(code, 1, "{before}");
    let key = keys_for(&before, "findings", "test_runs")[0].clone();
    let kind = before["findings"][0]["kind"].as_str().unwrap().to_string();

    let entry = |k: &str, kind: &str, file: &str, test: &str, reason: &str| {
        format!(
            "[[accept_finding]]\nkey = \"{k}\"\nkind = \"{kind}\"\nfile = \"{file}\"\ntest = \"{test}\"\nreason = \"{reason}\"\n"
        )
    };
    let write = |s: String| std::fs::write(root.join(".brakecheck-accept.toml"), s).unwrap();

    // Each disagreeing field, and an empty reason, leave the finding reported and the entry unused.
    for bad in [
        entry(&key, &kind, "tests/test_one.py", "test_ok", "fine"),
        entry(
            &key,
            "mock-call-only",
            "tests/test_one.py",
            "test_runs",
            "fine",
        ),
        entry(&key, &kind, "tests/other.py", "test_runs", "fine"),
        entry(&key, &kind, "tests/test_one.py", "test_runs", " "),
    ] {
        write(bad.clone());
        let (code, r) = audit_json(root, &["--fail-on-hollow", "--fail-under", "100"]);
        assert_eq!(code, 1, "{bad}\n{r}");
        assert_eq!(r["accepted_count"], 0, "{bad}");
        assert_eq!(r["unused_accepts"].as_array().unwrap().len(), 1, "{bad}");
        assert_eq!(r["unused_accepts"][0]["key"], key.as_str());
    }

    // A good entry with a Windows path is accepted and passes both gates.
    write(entry(
        &key,
        &kind,
        "tests\\\\test_one.py",
        "test_runs",
        "fine",
    ));
    let (code, r) = audit_json(root, &["--fail-on-hollow", "--fail-under", "100"]);
    assert_eq!(code, 0, "{r}");
    assert_eq!(r["accepted_count"], 1);
    assert_eq!(r["high_count"], 0);
    assert_eq!(r["medium_count"], 0);
    assert_eq!(r["by_kind"], serde_json::json!({}));
    assert_eq!(r["health_score_pct"], 100.0);
    // SARIF carries no accepted finding.
    let sarif = brakecheck_cmd()
        .unwrap()
        .args(["audit", "-C", root.to_str().unwrap(), "--format", "sarif"])
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&sarif.stdout).contains("test_runs"));

    // An entry pointing at nothing is a warning in an unfiltered audit, and is skipped with a path.
    let mut two = entry(&key, &kind, "tests/test_one.py", "test_runs", "fine");
    two.push_str(&entry(
        "deadbeef",
        &kind,
        "tests/gone.py",
        "test_gone",
        "fine",
    ));
    write(two);
    let (code, r) = audit_json(root, &["--fail-on-hollow"]);
    assert_eq!(code, 0, "unused entries never fail a gate: {r}");
    assert_eq!(r["unused_accepts"].as_array().unwrap().len(), 1);
    assert_eq!(r["unused_accepts"][0]["key"], "deadbeef");
    let (_, filtered) = audit_json(root, &["tests/test_one.py"]);
    assert_eq!(filtered["unused_accepts"], serde_json::json!([]));
    assert_eq!(filtered["accepted_count"], 1);
    let term = brakecheck_cmd()
        .unwrap()
        .args(["audit", "-C", root.to_str().unwrap(), "--no-color"])
        .output()
        .unwrap();
    let t = String::from_utf8_lossy(&term.stdout);
    assert!(
        t.contains("warning:")
            && t.contains("[deadbeef]")
            && t.contains("tests/gone.py, test_gone)")
            && t.contains("matched no finding"),
        "{t}"
    );
}

#[test]
fn diff_run_flags_new_finding_entries_per_table_and_lists_accepted_findings() {
    let tmp = accept_finding_repo();
    let root = tmp.path();
    let (_, before) = audit_json(root, &[]);
    let key = keys_for(&before, "findings", "test_other")[0].clone();
    // The base already has a mutant entry with the same key.
    std::fs::write(
        root.join(".brakecheck-accept.toml"),
        format!("[[accept]]\nkey = \"{key}\"\nreason = \"equivalent\"\n"),
    )
    .unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "mutant accept"]);
    let ok = accept_finding_cmd(root, &key, "smoke test of the runner");
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let file = std::fs::read_to_string(root.join(".brakecheck-accept.toml")).unwrap();
    assert!(
        file.contains("[[accept]]") && file.contains("[[accept_finding]]"),
        "{file}"
    );

    let diff = |fmt: &str| {
        brakecheck_cmd()
            .unwrap()
            .args(["-C", root.to_str().unwrap(), "--uncommitted", "--dry-run"])
            .args(["--format", fmt, "--no-color"])
            .output()
            .unwrap()
    };
    let out = diff("json");
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let flagged: Vec<&serde_json::Value> = r["hollow_findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["kind"] == "suppression-added")
        .collect();
    assert_eq!(flagged.len(), 1, "{r}");
    assert_eq!(flagged[0]["severity"], "medium");
    assert_eq!(flagged[0]["test_name"], format!("accept_finding[{key}]"));
    let detail = flagged[0]["detail"].as_str().unwrap();
    assert!(
        detail.contains("test_other") && detail.contains("tests/test_jobs.py"),
        "{detail}"
    );
    assert!(
        flagged[0].get("key").is_none(),
        "suppression-added is never acceptable"
    );
    let line = flagged[0]["line"].as_u64().unwrap() as usize;
    let lines: Vec<&str> = file.lines().collect();
    assert!(lines[line - 1].starts_with("key"), "{file}");
    assert!(
        lines[..line - 1].iter().rev().find(|l| l.starts_with("[[")) == Some(&"[[accept_finding]]"),
        "line {line} must be in the accept_finding table: {file}"
    );
    assert_eq!(r["accepted_findings"], serde_json::json!([]));

    // Commit the entry, then touch a test line without changing its declaration.
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "accept finding"]);
    std::fs::write(
        root.join("tests/test_jobs.py"),
        SAME_NAMED_HOLLOW_PY.replace(
            "def test_other():\n    run()",
            "def test_other():\n    run() ",
        ),
    )
    .unwrap();
    // Touch the accept file too: an entry already in the base is not flagged again.
    let mut accept = std::fs::read_to_string(root.join(".brakecheck-accept.toml")).unwrap();
    accept.push_str("\n# reviewed\n");
    std::fs::write(root.join(".brakecheck-accept.toml"), accept).unwrap();
    let out = diff("json");
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        !r["hollow_findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["kind"] == "suppression-added"),
        "{r}"
    );
    assert_eq!(r["accepted_findings"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(
        r["accepted_findings"][0]["reason"],
        "smoke test of the runner"
    );
    assert!(
        !r["hollow_findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["test_name"] == "test_other"),
        "{r}"
    );
    assert_eq!(r["accepted_count"], 0, "accepted_count counts mutants only");
    let term = String::from_utf8_lossy(&diff("terminal").stdout).to_string();
    assert!(
        term.contains("ACCEPTED FINDINGS (1)") && term.contains("smoke test of the runner"),
        "{term}"
    );
    let md = String::from_utf8_lossy(&diff("markdown").stdout).to_string();
    assert!(
        md.contains("Accepted findings (1)") && md.contains("smoke test of the runner"),
        "{md}"
    );

    // MCP static path: the same accept applies.
    let res = brakecheck::run_static_audit_only(root, None).unwrap();
    assert_eq!(res.accepted_findings.len(), 1);
    assert!(!res.findings.iter().any(|f| f.test_name == "test_other"));
}

/// A staged run judges the index: an accept that is not staged does not apply, and one that is
/// staged applies and is flagged.
#[test]
fn a_staged_run_only_applies_staged_finding_accepts() {
    let tmp = accept_finding_repo();
    let root = tmp.path();
    let (_, before) = audit_json(root, &[]);
    let key = keys_for(&before, "findings", "test_other")[0].clone();
    let ok = accept_finding_cmd(root, &key, "smoke test of the runner");
    assert!(ok.status.success());
    // Stage an edit to the accepted test, but not the accept file.
    std::fs::write(
        root.join("tests/test_jobs.py"),
        SAME_NAMED_HOLLOW_PY.replace(
            "def test_other():\n    run()",
            "def test_other():\n    run() ",
        ),
    )
    .unwrap();
    git(root, &["add", "tests/test_jobs.py"]);
    let staged = || {
        let out = brakecheck_cmd()
            .unwrap()
            .args(["-C", root.to_str().unwrap(), "--staged", "--dry-run"])
            .args(["--format", "json", "--no-color"])
            .output()
            .unwrap();
        let r: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
        r
    };
    let r = staged();
    assert_eq!(r["accepted_findings"], serde_json::json!([]), "{r}");
    assert_eq!(
        keys_for(&r, "hollow_findings", "test_other"),
        std::slice::from_ref(&key)
    );

    git(root, &["add", ".brakecheck-accept.toml"]);
    let r = staged();
    assert_eq!(
        keys_for(&r, "accepted_findings", "test_other"),
        std::slice::from_ref(&key)
    );
    let kinds: Vec<&str> = r["hollow_findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["suppression-added"], "{r}");
}

#[test]
fn a_staged_audit_ignores_unstaged_test_content() {
    let tmp = accept_finding_repo();
    let root = tmp.path();
    let path = "tests/test_jobs.py";
    let old = "def test_other():\n    run()";
    let staged = SAME_NAMED_HOLLOW_PY.replace(old, "def test_other():\n    run(2)");
    std::fs::write(root.join(path), &staged).unwrap();
    git(root, &["add", path]);
    let staged_key = keys_for(&audit_json(root, &[]).1, "findings", "test_other");
    assert_eq!(staged_key.len(), 1);
    // A stronger version is present only on disk. A staged run must see the indexed test.
    std::fs::write(
        root.join(path),
        staged.replace("run(2)", "assert run(2) == 2"),
    )
    .unwrap();
    std::fs::write(
        root.join(".brakecheck.toml"),
        "base = \"HEAD\"\nignore = [\"tests/**\"]\n",
    )
    .unwrap();
    std::fs::write(root.join(".brakecheck-accept.toml"), "[[invalid\n").unwrap();
    let out = brakecheck_cmd()
        .unwrap()
        .arg("-C")
        .arg(root)
        .args([
            "--staged",
            "--dry-run",
            "--fail-on-hollow",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(keys_for(&r, "hollow_findings", "test_other"), staged_key);
    assert_eq!(r["diff_range"], "staged");
}

#[test]
fn staged_inline_audit_keeps_the_indexed_default_ignore_setting() {
    let tmp = accept_finding_repo();
    let root = tmp.path();
    std::fs::create_dir(root.join("scripts")).unwrap();
    let config = root.join(".brakecheck.toml");
    std::fs::write(&config, "base = \"HEAD\"\nno_default_ignore = true\n").unwrap();
    git(root, &["add", ".brakecheck.toml"]);
    git(root, &["commit", "-q", "-m", "audit scripts"]);
    std::fs::write(
        root.join("scripts/runner.rs"),
        "#[test]\nfn sample() { run(); }\n",
    )
    .unwrap();
    git(root, &["add", "scripts/runner.rs"]);
    std::fs::write(config, "no_default_ignore = false\n").unwrap();
    let out = brakecheck_cmd()
        .unwrap()
        .arg("-C")
        .arg(root)
        .args([
            "--staged",
            "--dry-run",
            "--fail-on-hollow",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(keys_for(&r, "hollow_findings", "sample").len(), 1, "{r}");
}

#[test]
fn a_committed_range_ignores_an_accept_present_only_in_the_worktree() {
    let tmp = accept_finding_repo();
    let root = tmp.path();
    let path = "tests/test_jobs.py";
    std::fs::write(
        root.join(path),
        SAME_NAMED_HOLLOW_PY.replace(
            "def test_other():\n    run()",
            "def test_other():\n    run(2)",
        ),
    )
    .unwrap();
    git(root, &["add", path]);
    git(root, &["commit", "-q", "-m", "edit test"]);
    let key = keys_for(&audit_json(root, &[]).1, "findings", "test_other")[0].clone();
    assert!(
        accept_finding_cmd(root, &key, "local accept")
            .status
            .success()
    );
    let out = brakecheck_cmd()
        .unwrap()
        .arg("-C")
        .arg(root)
        .args([
            "HEAD~1..HEAD",
            "--dry-run",
            "--fail-on-hollow",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(keys_for(&r, "hollow_findings", "test_other"), [key]);
    assert_eq!(r["accepted_findings"], serde_json::json!([]));
}

#[test]
fn moving_an_accept_file_to_the_root_is_flagged_in_staged_and_committed_diffs() {
    let tmp = accept_finding_repo();
    let root = tmp.path();
    let (_, before) = audit_json(root, &[]);
    let key = keys_for(&before, "findings", "test_other")[0].clone();
    assert!(
        accept_finding_cmd(root, &key, "runner smoke test")
            .status
            .success()
    );
    let config = ".brakecheck-accept.toml";
    let nested = "examples/.brakecheck-accept.toml";
    std::fs::create_dir(root.join("examples")).unwrap();
    std::fs::rename(root.join(config), root.join(nested)).unwrap();
    git(root, &["add", nested]);
    git(root, &["commit", "-q", "-m", "example config"]);
    let (_, before_move) = audit_json(root, &[]);
    assert_eq!(before_move["accepted_count"], 0, "{before_move}");

    git(root, &["mv", nested, config]);
    std::fs::write(
        root.join("tests/test_jobs.py"),
        SAME_NAMED_HOLLOW_PY.replace(
            "def test_other():\n    run()",
            "def test_other():\n    run() ",
        ),
    )
    .unwrap();
    git(root, &["add", "tests/test_jobs.py"]);
    let rename = StdCmd::new("git")
        .arg("-C")
        .arg(root)
        .args(["diff", "--cached", "--name-status", "--find-renames"])
        .output()
        .unwrap();
    assert!(rename.status.success());
    assert!(String::from_utf8_lossy(&rename.stdout).contains(&format!("R100\t{nested}\t{config}")));

    for range in ["--staged", "HEAD~1..HEAD"] {
        if range != "--staged" {
            git(root, &["commit", "-q", "-m", "activate config"]);
        }
        let out = brakecheck_cmd()
            .unwrap()
            .arg("-C")
            .arg(root)
            .args([range, "--dry-run", "--format", "json"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            keys_for(&r, "accepted_findings", "test_other"),
            std::slice::from_ref(&key)
        );
        assert!(
            r["hollow_findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| { f["kind"] == "suppression-added" && f["file"] == config }),
            "{r}"
        );
    }
}

/// An entry that could not apply (its `test` names another test) and is then corrected starts
/// to accept a finding. The key was already in the base, so the change must still be flagged.
#[test]
fn a_dead_entry_that_is_made_to_apply_is_flagged() {
    let tmp = accept_finding_repo();
    let root = tmp.path();
    let (_, before) = audit_json(root, &[]);
    let key = keys_for(&before, "findings", "test_other")[0].clone();
    let entry = |test: &str, reason: &str| {
        format!(
            "[[accept_finding]]\nkey = \"{key}\"\nkind = \"zero-assertions\"\nfile = \"tests/test_jobs.py\"\ntest = \"{test}\"\nreason = \"{reason}\"\n"
        )
    };
    std::fs::write(
        root.join(".brakecheck-accept.toml"),
        entry("test_othr", "smoke test"),
    )
    .unwrap();
    let (_, dead) = audit_json(root, &[]);
    assert_eq!(dead["accepted_count"], 0, "{dead}");
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "dead entry"]);

    let flagged = |root: &Path| -> usize {
        let out = brakecheck_cmd()
            .unwrap()
            .args(["-C", root.to_str().unwrap(), "--uncommitted", "--dry-run"])
            .args(["--format", "json", "--no-color"])
            .output()
            .unwrap();
        let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        r["hollow_findings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["kind"] == "suppression-added")
            .count()
    };
    std::fs::write(
        root.join(".brakecheck-accept.toml"),
        entry("test_other", "smoke test"),
    )
    .unwrap();
    let (_, live) = audit_json(root, &[]);
    assert_eq!(live["accepted_count"], 1, "{live}");
    assert_eq!(flagged(root), 1);

    // Once that is committed, rewording the reason is not a new accept.
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "corrected"]);
    std::fs::write(
        root.join(".brakecheck-accept.toml"),
        entry("test_other", "smoke test of the runner"),
    )
    .unwrap();
    assert_eq!(flagged(root), 0);
}

#[test]
fn accept_finding_lookup_leaves_a_running_mutation_alone() {
    let tmp = killed_run_repo();
    let root = tmp.path();
    let mutated = std::fs::read_to_string(root.join("app.py")).unwrap();
    assert!(
        brakecheck::find_acceptable_finding(root, "00000000")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        std::fs::read_to_string(root.join("app.py")).unwrap(),
        mutated
    );
    assert!(root.join(".brakecheck").exists());
}

#[test]
fn diff_run_keys_an_edited_same_named_test_like_the_whole_repo_audit() {
    let tmp = accept_finding_repo();
    let root = tmp.path();
    let (_, before) = audit_json(root, &[]);
    let keys = keys_for(&before, "findings", "test_runs");
    // Accept the first `test_runs` and commit.
    assert!(
        accept_finding_cmd(root, &keys[0], "checked by hand")
            .status
            .success()
    );
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "accept"]);
    // Edit only the second, unaccepted `test_runs`: the diff run must still report it.
    let edited = SAME_NAMED_HOLLOW_PY.replacen(
        "class TestB:\n    def test_runs(self):\n        run()",
        "class TestB:\n    def test_runs(self):\n        run(2)",
        1,
    );
    assert_ne!(edited, SAME_NAMED_HOLLOW_PY);
    std::fs::write(root.join("tests/test_jobs.py"), edited).unwrap();
    let out = brakecheck_cmd()
        .unwrap()
        .args(["-C", root.to_str().unwrap(), "--uncommitted", "--dry-run"])
        .args(["--format", "json"])
        .output()
        .unwrap();
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        keys_for(&r, "hollow_findings", "test_runs"),
        keys_for(&audit_json(root, &[]).1, "findings", "test_runs"),
        "{r}"
    );
    assert_eq!(r["accepted_findings"], serde_json::json!([]));
}

#[test]
fn fixing_an_accepted_test_cannot_transfer_its_exception_to_another_declaration() {
    let tmp = accept_finding_repo();
    let root = tmp.path();
    let (_, before) = audit_json(root, &[]);
    let keys = keys_for(&before, "findings", "test_runs");
    assert!(
        accept_finding_cmd(root, &keys[0], "runner smoke test")
            .status
            .success()
    );
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "accept original finding"]);
    let edited = SAME_NAMED_HOLLOW_PY.replacen("run()", "assert run() == 1", 1);
    // Include the other test in the diff without changing its declaration.
    let edited = edited.replace(
        "class TestB:\n    def test_runs(self):\n        run()",
        "class TestB:\n    def test_runs(self):\n        run() ",
    );
    std::fs::write(root.join("tests/test_jobs.py"), edited).unwrap();
    let out = brakecheck_cmd()
        .unwrap()
        .arg("-C")
        .arg(root)
        .args([
            "--uncommitted",
            "--dry-run",
            "--fail-on-hollow",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        keys_for(&r, "hollow_findings", "test_runs"),
        [keys[1].clone()]
    );
    assert_eq!(r["accepted_findings"], serde_json::json!([]));
    let (_, audit) = audit_json(root, &[]);
    assert_eq!(audit["unused_accepts"][0]["key"], keys[0]);
}

#[test]
fn an_accept_does_not_follow_a_rust_test_attribute_to_another_declaration() {
    let tmp = accept_finding_repo();
    let root = tmp.path();
    let path = root.join("tests/cfg.rs");
    let unix = "#[cfg(unix)]\n#[test]\nfn sample() { run(); }\n\n#[cfg(windows)]\nfn sample() { run(); }\n";
    let windows = "#[cfg(unix)]\nfn sample() { run(); }\n\n#[cfg(windows)]\n#[test]\nfn sample() { run(); }\n";
    std::fs::write(&path, unix).unwrap();
    let (_, before) = audit_json(root, &[]);
    let old_key = keys_for(&before, "findings", "sample")[0].clone();
    assert!(
        accept_finding_cmd(root, &old_key, "Unix smoke test")
            .status
            .success()
    );
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "accept Unix test"]);
    std::fs::write(path, windows).unwrap();

    let out = brakecheck_cmd()
        .unwrap()
        .arg("-C")
        .arg(root)
        .args([
            "--uncommitted",
            "--dry-run",
            "--fail-on-hollow",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let keys = keys_for(&r, "hollow_findings", "sample");
    assert_eq!(keys.len(), 1, "{r}");
    assert_ne!(keys[0], old_key, "{r}");
    assert_eq!(r["accepted_findings"], serde_json::json!([]));
}

#[test]
fn changed_test_context_is_audited_without_a_body_edit() {
    let variants = [
        (
            "tests/cfg.rs",
            "mod cases {\n    #![cfg(unix)]\n    #[test]\n    fn sample() {}\n}\nmod cases {\n    #![cfg(windows)]\n    fn sample() {}\n}\n",
            "mod cases {\n    #![cfg(unix)]\n    fn sample() {}\n}\nmod cases {\n    #![cfg(windows)]\n    #[test]\n    fn sample() {}\n}\n",
            "sample",
        ),
        (
            "tests/cfg.rs",
            "#[cfg(unix)]\nmod cases {\n    #[test]\n    fn sample() {}\n}\n",
            "#[cfg(windows)]\nmod cases {\n    #[test]\n    fn sample() {}\n}\n",
            "sample",
        ),
        (
            "tests/test_demo.py",
            "@pytest.mark.parametrize('value', [1])\ndef test_demo(value):\n    run(value)\n",
            "@pytest.mark.parametrize('value', [2])\ndef test_demo(value):\n    run(value)\n",
            "test_demo",
        ),
        (
            "tests/demo.test.js",
            "describe('old suite', () => {\n    test('sample', () => run());\n});\n",
            "describe('new suite', () => {\n    test('sample', () => run());\n});\n",
            "sample",
        ),
        (
            "tests/cfg.rs",
            "#[cfg(windows)]\n\nmod cases {\n    #[test]\n    fn sample() {}\n}\n",
            "\nmod cases {\n    #[test]\n    fn sample() {}\n}\n",
            "sample",
        ),
        (
            "tests/test_demo.py",
            "@pytest.mark.usefixtures('data')\n\ndef test_demo():\n    run()\n",
            "\ndef test_demo():\n    run()\n",
            "test_demo",
        ),
    ];
    for (rel, before, after, name) in variants {
        let tmp = accept_finding_repo();
        let root = tmp.path();
        std::fs::write(root.join(rel), before).unwrap();
        let old_key = keys_for(&audit_json(root, &[]).1, "findings", name)[0].clone();
        assert!(
            accept_finding_cmd(root, &old_key, "original test context")
                .status
                .success()
        );
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "accept original context"]);
        std::fs::write(root.join(rel), after).unwrap();
        git(root, &["add", rel]);
        for scope in ["--staged", "--uncommitted"] {
            let out = brakecheck_cmd()
                .unwrap()
                .arg("-C")
                .arg(root)
                .args([scope, "--dry-run", "--fail-on-hollow", "--format", "json"])
                .output()
                .unwrap();
            assert_eq!(
                out.status.code(),
                Some(1),
                "{rel} {scope}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            let keys = keys_for(&r, "hollow_findings", name);
            assert_eq!(keys.len(), 1, "{r}");
            assert_ne!(keys[0], old_key, "{r}");
            assert_eq!(r["accepted_findings"], serde_json::json!([]));
        }
    }
}

#[test]
fn deleting_only_a_should_panic_attribute_still_audits_the_test() {
    let tmp = accept_finding_repo();
    let root = tmp.path();
    let path = root.join("tests/panic.rs");
    std::fs::write(&path, "#[test]\n\n#[should_panic]\n\nfn sample() {}\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "expect panic"]);
    std::fs::write(path, "#[test]\n\n\nfn sample() {}\n").unwrap();
    let out = brakecheck_cmd()
        .unwrap()
        .arg("-C")
        .arg(root)
        .args([
            "--uncommitted",
            "--dry-run",
            "--fail-on-hollow",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(keys_for(&r, "hollow_findings", "sample").len(), 1, "{r}");
    assert_eq!(r["total_candidates"], 0, "{r}");
}

#[test]
fn deleting_a_comment_does_not_report_an_unchanged_hollow_test() {
    let tmp = accept_finding_repo();
    let root = tmp.path();
    let path = root.join("tests/test_comment.py");
    let test = "def test_demo():\n    run()\n";
    std::fs::write(&path, format!("# spare comment\n{test}")).unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "original test"]);
    std::fs::write(path, test).unwrap();
    let out = brakecheck_cmd()
        .unwrap()
        .arg("-C")
        .arg(root)
        .args([
            "--uncommitted",
            "--dry-run",
            "--fail-on-hollow",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["hollow_findings"], serde_json::json!([]));
}

#[test]
fn staged_rename_compares_findings_under_the_destination_path() {
    for (removed, expected_code) in [
        ("@pytest.mark.usefixtures('data')\n", 1),
        ("# spare comment\n", 0),
    ] {
        let tmp = accept_finding_repo();
        let root = tmp.path();
        let old = "tests/test_old.py";
        let new = "tests/test_new.py";
        let body = "def test_demo():\n    # Fixture intentionally depends on the surrounding pytest configuration.\n    run()\n";
        std::fs::write(root.join(old), format!("{removed}{body}")).unwrap();
        git(root, &["add", old]);
        git(root, &["commit", "-q", "-m", "original test"]);
        git(root, &["mv", old, new]);
        std::fs::write(root.join(new), body).unwrap();
        git(root, &["add", new]);
        let rename = StdCmd::new("git")
            .arg("-C")
            .arg(root)
            .args(["diff", "--cached", "--name-status", "--find-renames"])
            .output()
            .unwrap();
        assert!(rename.status.success());
        assert!(String::from_utf8_lossy(&rename.stdout).starts_with('R'));
        let (code, report) = diff_audit_json(root, "--staged");
        assert_eq!(code, expected_code, "{report}");
        if expected_code == 1 {
            assert_eq!(report["hollow_findings"][0]["file"], new);
        } else {
            assert_eq!(report["hollow_findings"], serde_json::json!([]), "{report}");
        }
    }
}

#[test]
fn deletion_only_ranges_use_head_when_the_left_endpoint_is_omitted() {
    let tmp = accept_finding_repo();
    let root = tmp.path();
    let rel = "tests/panic.rs";
    std::fs::write(root.join(rel), "#[test]\n#[should_panic]\nfn sample() {}\n").unwrap();
    git(root, &["add", rel]);
    git(root, &["commit", "-q", "-m", "original test"]);
    git(root, &["checkout", "-qb", "feature"]);
    std::fs::write(root.join(rel), "#[test]\nfn sample() {}\n").unwrap();
    git(root, &["commit", "-qam", "delete panic expectation"]);
    git(root, &["checkout", "-q", "--detach", "HEAD~1"]);
    let (explicit_code, explicit) = diff_audit_json(root, "HEAD..feature");
    let (implicit_code, implicit) = diff_audit_json(root, "..feature");
    assert_eq!((explicit_code, implicit_code), (1, 1), "{implicit}");
    assert_eq!(implicit["hollow_findings"], explicit["hollow_findings"]);
}

#[test]
fn a_deletion_that_adds_a_duplicate_finding_does_not_inherit_an_accept() {
    let tmp = accept_finding_repo();
    let root = tmp.path();
    let rel = "tests/test_dupe.py";
    let before = "if first:\n    @pytest.mark.usefixtures('data')\n    def test_sample():\n        run()\nelse:\n    def test_sample():\n        run()\n";
    std::fs::write(root.join(rel), before).unwrap();
    let keys = keys_for(&audit_json(root, &[]).1, "findings", "test_sample");
    assert_eq!(keys.len(), 2);
    assert!(
        accept_finding_cmd(root, &keys[1], "original alternate branch")
            .status
            .success()
    );
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "accept original finding"]);
    std::fs::write(
        root.join(rel),
        before.replace("    @pytest.mark.usefixtures('data')\n", ""),
    )
    .unwrap();
    let (code, report) = diff_audit_json(root, "--uncommitted");
    assert_eq!(code, 1, "{report}");
    let findings = report["hollow_findings"].as_array().unwrap();
    assert_eq!(findings.len(), 2, "{report}");
    assert_eq!(
        findings
            .iter()
            .map(|f| f["line"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [2, 5],
        "{report}"
    );
    assert!(
        findings
            .iter()
            .all(|f| f["test_name"] == "test_sample" && f["key"].is_null()),
        "{report}"
    );
    assert_eq!(report["accepted_findings"], serde_json::json!([]));
}
