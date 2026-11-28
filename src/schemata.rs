use crate::mutant::{LanguageId, Mutant, WrapMode};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const ENV_VAR: &str = "__BC_M";
const STATE_DIR: &str = ".brakecheck";
const JOURNAL_FILE: &str = "journal.json";
const LOCK_FILE: &str = "lock";

/// Active run state shared with the process-wide SIGINT/SIGTERM/SIGHUP handler.
/// Updated per run so MCP mode restores cleanly across multiple tool calls!
struct ActiveState {
    repo_dir: PathBuf,
    restored: bool,
}

static ACTIVE_STATE: OnceLock<Mutex<Option<ActiveState>>> = OnceLock::new();
static HANDLER_INSTALLED: OnceLock<()> = OnceLock::new();

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalEntry {
    rel_path: String,
    backup_file: String,
    /// SHA-256 of the instrumented content we wrote, so recovery NEVER overwrites newer user edits.
    #[serde(default)]
    instrumented_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Journal {
    entries: Vec<JournalEntry>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn short_hash(input: &str) -> String {
    sha256_hex(input.as_bytes())[..16].to_string()
}

/// Reject absolute paths or `..` traversal in journal entries.
fn validate_rel_path(rel_path: &str) -> Result<()> {
    let p = Path::new(rel_path);
    if p.is_absolute() {
        anyhow::bail!("refusing absolute path in journal: {rel_path}");
    }
    for comp in p.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            _ => anyhow::bail!("refusing unsafe path in journal: {rel_path}"),
        }
    }
    Ok(())
}

/// Write bytes atomically via a temp file in the target's parent directory + rename,
/// preserving existing file permissions (such as `+x` on executable scripts).
fn atomic_write(target: &Path, bytes: &[u8]) -> Result<()> {
    let existing_perms = std::fs::metadata(target).ok().map(|m| m.permissions());
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("create temp file in {}", parent.display()))?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    if let Some(perms) = existing_perms {
        let _ = tmp.as_file().set_permissions(perms);
    }
    tmp.persist(target)
        .map_err(|e| anyhow::anyhow!("atomic persist {} failed: {}", target.display(), e.error))?;
    Ok(())
}

fn ensure_state_dir_ignored(state_dir: &Path) {
    let gitignore = state_dir.join(".gitignore");
    if !gitignore.exists() {
        let _ = std::fs::write(gitignore, "*\n");
    }
}

fn cleanup_state_dir_if_idle(state_dir: &Path) {
    let has_journal = state_dir.join(JOURNAL_FILE).exists();
    let has_backups = state_dir.join("backups").exists();
    let has_lock = state_dir.join(LOCK_FILE).exists();
    if !has_journal && !has_backups && !has_lock {
        let _ = std::fs::remove_dir_all(state_dir);
    }
}

/// Acquire an exclusive lock in `.brakecheck/lock` so two concurrent brakecheck runs never collide.
struct LockFile {
    path: PathBuf,
}

impl LockFile {
    fn acquire(state_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(state_dir).context("create .brakecheck")?;
        ensure_state_dir_ignored(state_dir);
        let lock_path = state_dir.join(LOCK_FILE);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(mut f) => {
                let _ = writeln!(f, "{}", std::process::id());
                Ok(Self { path: lock_path })
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let holder = std::fs::read_to_string(&lock_path).unwrap_or_default();
                let pid_str = holder.trim();
                let is_stale = pid_str
                    .parse::<u32>()
                    .ok()
                    .map(|pid| !process_alive(pid))
                    .unwrap_or(false);
                if is_stale {
                    let _ = std::fs::remove_file(&lock_path);
                    let mut f = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&lock_path)
                        .context("re-acquire stale brakecheck lock")?;
                    let _ = writeln!(f, "{}", std::process::id());
                    Ok(Self { path: lock_path })
                } else {
                    anyhow::bail!(
                        "another brakecheck process (pid {}) appears to be running in this repo; wait for it to finish (or if it crashed, run `brakecheck recover`)",
                        pid_str
                    );
                }
            }
            Err(e) => Err(e).context("create .brakecheck/lock"),
        }
    }
}

impl Drop for LockFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        if let Some(state_dir) = self.path.parent() {
            cleanup_state_dir_if_idle(state_dir);
        }
    }
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_ok()
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    let filter = format!("PID eq {pid}");
    match std::process::Command::new("tasklist")
        .args(["/FI", &filter, "/NH", "/FO", "CSV"])
        .output()
    {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            stdout.contains(&format!("\"{pid}\""))
        }
        _ => true,
    }
}

#[cfg(not(any(unix, windows)))]
fn process_alive(_pid: u32) -> bool {
    true
}

#[derive(Debug, Clone, Default)]
pub struct RecoverReport {
    pub restored: usize,
    pub skipped: Vec<String>,
    pub cleared_lock: bool,
}

/// Recover any files left instrumented by a previously hard-killed run (SIGKILL / crash).
/// If `force` is false, verifies each file still matches `instrumented_sha256` before overwriting
/// so we never clobber edits the user or another agent made after a crash!
pub fn recover_if_needed(repo_dir: &Path) -> Result<usize> {
    let rep = recover_with_mode(repo_dir, false)?;
    cleanup_state_dir_if_idle(&repo_dir.join(STATE_DIR));
    Ok(rep.restored)
}

pub fn recover_explicit(repo_dir: &Path, force: bool) -> Result<RecoverReport> {
    let state_dir = repo_dir.join(STATE_DIR);
    let lock_path = state_dir.join(LOCK_FILE);
    let mut cleared_lock = false;

    if lock_path.exists() {
        let holder = std::fs::read_to_string(&lock_path).unwrap_or_default();
        let pid_str = holder.trim();
        let alive = pid_str
            .parse::<u32>()
            .ok()
            .map(process_alive)
            .unwrap_or(false);
        if alive && !force {
            anyhow::bail!(
                "brakecheck process (pid {pid_str}) appears to still be running; wait for it to finish or pass `brakecheck recover --force`"
            );
        }
        let _ = std::fs::remove_file(&lock_path);
        cleared_lock = true;
    }

    let mut rep = recover_with_mode(repo_dir, force)?;
    rep.cleared_lock = cleared_lock;
    cleanup_state_dir_if_idle(&state_dir);
    Ok(rep)
}

/// Restore files recorded in `.brakecheck/journal.json`.
/// Never removes `.brakecheck/lock` so an active caller keeps its exclusive lock intact!
fn recover_with_mode(repo_dir: &Path, force: bool) -> Result<RecoverReport> {
    let state_dir = repo_dir.join(STATE_DIR);
    let journal_path = state_dir.join(JOURNAL_FILE);
    if !journal_path.exists() {
        return Ok(RecoverReport::default());
    }

    let raw = std::fs::read_to_string(&journal_path).context("read brakecheck journal")?;
    let journal: Journal = serde_json::from_str(&raw).context("parse brakecheck journal")?;
    let backups_dir = state_dir.join("backups");

    let mut restored = 0usize;
    let mut skipped_modified = Vec::new();

    for entry in &journal.entries {
        validate_rel_path(&entry.rel_path)?;
        validate_rel_path(&entry.backup_file)?;
        let backup = backups_dir.join(&entry.backup_file);
        let target = repo_dir.join(&entry.rel_path);
        if !backup.exists() {
            continue;
        }

        // Verify current file still matches what we instrumented unless `force` or legacy journal
        if !force
            && let Some(expected_hash) = &entry.instrumented_sha256
            && let Ok(cur_bytes) = std::fs::read(&target)
        {
            let cur_hash = sha256_hex(&cur_bytes);
            if &cur_hash != expected_hash {
                skipped_modified.push(entry.rel_path.clone());
                continue;
            }
        }

        let bytes =
            std::fs::read(&backup).with_context(|| format!("read backup {}", backup.display()))?;
        atomic_write(&target, &bytes).with_context(|| format!("restore {}", target.display()))?;
        restored += 1;
    }

    if skipped_modified.is_empty() {
        let _ = std::fs::remove_file(&journal_path);
        let _ = std::fs::remove_dir_all(&backups_dir);
        let _ = std::fs::remove_dir_all(state_dir.join("go-bins"));
    } else {
        eprintln!(
            "brakecheck: skipped restoring {} file(s) modified externally during run: {} (backups kept in .brakecheck/backups)",
            skipped_modified.len(),
            skipped_modified.join(", ")
        );
    }

    Ok(RecoverReport {
        restored,
        skipped: skipped_modified,
        cleared_lock: false,
    })
}

/// Drop guard that restores all instrumented files automatically on normal exit, panic, or signal.
pub struct SchemataGuard {
    repo_dir: PathBuf,
    lock: Option<LockFile>,
    restored: bool,
}

impl SchemataGuard {
    pub fn restore_now(&mut self) -> Result<()> {
        if self.restored {
            return Ok(());
        }
        let res = recover_with_mode(&self.repo_dir, false);
        self.restored = true;
        if let Some(m) = ACTIVE_STATE.get()
            && let Ok(mut guard) = m.lock()
            && let Some(st) = guard.as_mut()
            && st.repo_dir == self.repo_dir
        {
            st.restored = true;
        }
        // Release the lock (which also removes `.brakecheck/` when no journal/backups remain)
        self.lock.take();
        res.map(|_| ())
    }
}

impl Drop for SchemataGuard {
    fn drop(&mut self) {
        let _ = self.restore_now();
    }
}

fn ensure_signal_handler() {
    let state_mutex = ACTIVE_STATE.get_or_init(|| Mutex::new(None));
    HANDLER_INSTALLED.get_or_init(|| {
        let _ = ctrlc::set_handler(move || {
            crate::runner::kill_active_children();
            if let Ok(mut guard) = state_mutex.lock()
                && let Some(st) = guard.as_mut()
                && !st.restored
            {
                let _ = recover_with_mode(&st.repo_dir, false);
                let state_dir = st.repo_dir.join(STATE_DIR);
                let _ = std::fs::remove_file(state_dir.join(LOCK_FILE));
                cleanup_state_dir_if_idle(&state_dir);
                st.restored = true;
            }
            std::process::exit(130);
        });
    });
}

fn line_indent_before(source: &str, byte_pos: usize) -> String {
    let prefix = &source[..byte_pos];
    let line_start = prefix.rfind('\n').map(|i| i + 1).unwrap_or(0);
    source[line_start..byte_pos]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

fn python_indent_step(source: &str, current_indent: &str) -> &'static str {
    if current_indent.contains('\t')
        || source
            .lines()
            .any(|l| l.starts_with('\t') && !l.trim().is_empty())
    {
        "\t"
    } else {
        "    "
    }
}

fn python_insert_import_offset(source: &str) -> usize {
    // Handle UTF-8 BOM, shebang, comments, prefixed docstrings (r"""/u"""/b"""/f"""),
    // and single-line or multi-line `from __future__ import (...)`.
    let mut offset = if source.starts_with('\u{feff}') { 3 } else { 0 };
    let rest = &source[offset..];
    let lines: Vec<&str> = rest.split_inclusive('\n').collect();
    let mut idx = 0;

    while idx < lines.len() {
        let trimmed = lines[idx].trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            offset += lines[idx].len();
            idx += 1;
        } else {
            break;
        }
    }

    // Module docstring (possibly with string prefix like r, u, b, f, rb, rf, etc.)
    if idx < lines.len() {
        let trimmed = lines[idx].trim_start();
        let after_prefix = trimmed.trim_start_matches(['r', 'R', 'u', 'U', 'b', 'B', 'f', 'F']);
        for quote in ["\"\"\"", "'''"] {
            if let Some(after_open) = after_prefix.strip_prefix(quote) {
                if after_open.contains(quote) {
                    offset += lines[idx].len();
                    idx += 1;
                } else {
                    offset += lines[idx].len();
                    idx += 1;
                    while idx < lines.len() {
                        let has_close = lines[idx].contains(quote);
                        offset += lines[idx].len();
                        idx += 1;
                        if has_close {
                            break;
                        }
                    }
                }
                break;
            }
        }
    }

    // `from __future__ import ...` (including parenthesized multi-line imports!)
    while idx < lines.len() {
        let trimmed = lines[idx].trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            offset += lines[idx].len();
            idx += 1;
        } else if trimmed.starts_with("from __future__ import") {
            let mut open_parens: i32 =
                trimmed.matches('(').count() as i32 - trimmed.matches(')').count() as i32;
            offset += lines[idx].len();
            idx += 1;
            while open_parens > 0 && idx < lines.len() {
                open_parens +=
                    lines[idx].matches('(').count() as i32 - lines[idx].matches(')').count() as i32;
                offset += lines[idx].len();
                idx += 1;
            }
        } else {
            break;
        }
    }

    offset.min(source.len())
}

fn go_after_package_offset(source: &str) -> Option<usize> {
    let mut offset = 0usize;
    for line in source.split_inclusive('\n') {
        let trimmed = line.trim_start();
        offset += line.len();
        if trimmed.starts_with("package ") {
            return Some(offset);
        }
    }
    None
}

fn js_env_expr(lang: LanguageId) -> String {
    match lang {
        LanguageId::TypeScript | LanguageId::Tsx => format!(
            "((globalThis as any).{ENV_VAR}??(globalThis as any).process?.env?.{ENV_VAR}??(globalThis as any).Deno?.env?.get?.(\"{ENV_VAR}\"))"
        ),
        _ => format!(
            "(globalThis.{ENV_VAR}??globalThis.process?.env?.{ENV_VAR}??globalThis.Deno?.env?.get?.(\"{ENV_VAR}\"))"
        ),
    }
}

fn wrap_expr_chain(lang: LanguageId, go_helper: &str, orig: &str, group: &[&Mutant]) -> String {
    match lang {
        LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript | LanguageId::Jsx => {
            let env_expr = js_env_expr(lang);
            let mut acc = format!("({orig})");
            for m in group.iter().rev() {
                acc = format!("({env_expr}===\"{}\"?({}):{acc})", m.id, m.replacement);
            }
            acc
        }
        LanguageId::Python => {
            // Note `_bc_os` (single leading underscore) avoids Python class name mangling!
            let mut acc = format!("({orig})");
            for m in group.iter().rev() {
                acc = format!(
                    "(({}) if _bc_os.environ.get('{ENV_VAR}')=='{}' else {acc})",
                    m.replacement, m.id
                );
            }
            acc
        }
        LanguageId::Go => {
            // All Go Expr mutants are strictly bool-typed!
            let mut clauses = Vec::new();
            let mut not_active = Vec::new();
            for m in group {
                clauses.push(format!(
                    "({go_helper}(\"{}\") && ({}))",
                    m.id, m.replacement
                ));
                not_active.push(format!("!{go_helper}(\"{}\")", m.id));
            }
            clauses.push(format!("({} && ({orig}))", not_active.join(" && ")));
            format!("({})", clauses.join(" || "))
        }
        LanguageId::Rust => {
            let mut acc = format!("{{ {orig} }}");
            for m in group.iter().rev() {
                acc = format!(
                    "if ::std::env::var_os(\"{ENV_VAR}\").as_deref() == ::std::option::Option::Some(::std::ffi::OsStr::new(\"{}\")) {{ {} }} else {acc}",
                    m.id, m.replacement
                );
            }
            format!("({acc})")
        }
    }
}

/// Apply single-pass mutant schemata to one source string.
/// Supports:
/// - Disjoint spans
/// - Multiple `Expr` mutants on the exact same byte span (chained conditionals!)
/// - A `StmtSkip` strictly enclosing inner `Expr` mutants (applied inner-first, then outer!)
pub fn instrument_source(
    rel_path: &str,
    lang: LanguageId,
    source: &str,
    mutants: &[Mutant],
) -> String {
    if mutants.is_empty() {
        return source.to_string();
    }

    let go_helper = format!("__bcMut_{}", short_hash(rel_path));
    let mut out = source.to_string();

    // Partition into Expr spans (grouped by exact byte span) and StmtSkip spans.
    // Because StmtSkip spans can strictly enclose Expr spans, we adjust outer StmtSkip
    // end offsets by the exact byte delta inserted by inner Expr edits — or even simpler:
    // record a list of (start, end, is_stmt_skip) and apply in a single deterministic pass!
    let mut expr_groups: BTreeMap<(usize, usize), Vec<&Mutant>> = BTreeMap::new();
    let mut stmt_skips: Vec<&Mutant> = Vec::new();

    for m in mutants {
        match m.wrap_mode {
            WrapMode::Expr => {
                expr_groups
                    .entry((m.start_byte, m.end_byte))
                    .or_default()
                    .push(m);
            }
            WrapMode::StmtSkip | WrapMode::StmtReplace => {
                stmt_skips.push(m);
            }
        }
    }

    // Track delta shifts for StmtSkip end_byte when inner Exprs expand bytes inside them!
    // Apply edits from right-to-left by `start_byte`; when an Expr sits strictly inside a StmtSkip,
    // its `start_byte` is strictly GREATER than the StmtSkip's `start_byte`, so it is ALWAYS applied
    // BEFORE its enclosing StmtSkip! We simply track each StmtSkip's live `end_byte` as inner edits expand.
    let mut skip_spans: Vec<(usize, usize, &Mutant)> = stmt_skips
        .into_iter()
        .map(|m| (m.start_byte, m.end_byte, m))
        .collect();

    // Merge all edit events sorted by descending `start_byte` (inner edits come first!).
    enum Edit<'a> {
        ExprGroup(usize, usize, Vec<&'a Mutant>),
        StmtSkipIdx(usize),
    }

    let mut edits: Vec<(usize, usize, Edit<'_>)> = Vec::new();
    for ((s, e), grp) in expr_groups {
        edits.push((s, 0, Edit::ExprGroup(s, e, grp)));
    }
    for (idx, (s, _e, _m)) in skip_spans.iter().enumerate() {
        // Priority 1 so if same start_byte ever occurred, Expr runs first
        edits.push((*s, 1, Edit::StmtSkipIdx(idx)));
    }
    edits.sort_by_key(|(s, prio, _)| (std::cmp::Reverse(*s), *prio));

    for (_pos, _prio, edit) in edits {
        match edit {
            Edit::ExprGroup(start, end, grp) => {
                let orig = out[start..end].to_string();
                let wrapped = wrap_expr_chain(lang, &go_helper, &orig, &grp);
                let delta = wrapped.len() as isize - (end - start) as isize;
                out.replace_range(start..end, &wrapped);
                // Update any enclosing StmtSkip whose original span contains this Expr!
                for (sk_s, sk_e, _) in &mut skip_spans {
                    if *sk_s < start && *sk_e >= end {
                        *sk_e = (*sk_e as isize + delta) as usize;
                    }
                }
            }
            Edit::StmtSkipIdx(idx) => {
                let (start, end, m) = skip_spans[idx];
                let orig = out[start..end].to_string();
                let wrapped = match lang {
                    LanguageId::TypeScript
                    | LanguageId::Tsx
                    | LanguageId::JavaScript
                    | LanguageId::Jsx => {
                        // Outer `{ ... }` prevents dangling-else capture in `if (x) foo(); else bar();`!
                        let env_expr = js_env_expr(lang);
                        format!("{{ if ({env_expr} !== \"{}\") {{ {orig} }} }}", m.id)
                    }
                    LanguageId::Python => {
                        let indent = line_indent_before(&out, start);
                        let step = python_indent_step(&out, &indent);
                        let mut lines_iter = orig.lines();
                        let first = lines_iter.next().unwrap_or("");
                        let mut body = format!("{indent}{step}{first}");
                        for ln in lines_iter {
                            body.push('\n');
                            if !ln.trim().is_empty() {
                                body.push_str(step);
                                body.push_str(ln);
                            }
                        }
                        format!("if _bc_os.environ.get('{ENV_VAR}') != '{}':\n{body}", m.id)
                    }
                    LanguageId::Go => {
                        format!("if !{go_helper}(\"{}\") {{ {orig} }}", m.id)
                    }
                    LanguageId::Rust => {
                        format!(
                            "if ::std::env::var_os(\"{ENV_VAR}\").as_deref() != ::std::option::Option::Some(::std::ffi::OsStr::new(\"{}\")) {{ {orig} }}",
                            m.id
                        )
                    }
                };
                out.replace_range(start..end, &wrapped);
            }
        }
    }

    match lang {
        LanguageId::Python => {
            let pos = python_insert_import_offset(&out);
            out.insert_str(pos, "import os as _bc_os\n");
        }
        LanguageId::Go => {
            if let Some(pos) = go_after_package_offset(&out) {
                out.insert_str(pos, "import __bcOs \"os\"\n");
            }
            out.push_str(&format!(
                "\nfunc {go_helper}(id string) bool {{ return __bcOs.Getenv(\"{ENV_VAR}\") == id }}\n"
            ));
        }
        _ => {}
    }

    out
}

/// Acquire lock, recover any orphaned journal, back up originals, write journal with content hashes,
/// install SIGINT/SIGTERM/SIGHUP handler, and atomically write instrumented files.
pub fn apply_in_place(repo_dir: &Path, mutants: &[Mutant]) -> Result<SchemataGuard> {
    let state_dir = repo_dir.join(STATE_DIR);
    let lock = LockFile::acquire(&state_dir)?;

    // Recover any orphaned journal safely (never drops our lock, never clobbers modified files!)
    let recovery = recover_with_mode(repo_dir, false)?;
    if !recovery.skipped.is_empty() {
        anyhow::bail!(
            "previous brakecheck run left externally modified file(s) ({}) with backups preserved in .brakecheck/backups; resolve them or run `brakecheck recover --force` before starting a new run",
            recovery.skipped.join(", ")
        );
    }

    std::fs::create_dir_all(state_dir.join("backups")).context("create .brakecheck/backups")?;
    ensure_state_dir_ignored(&state_dir);

    let mut by_file: BTreeMap<String, (LanguageId, Vec<Mutant>)> = BTreeMap::new();
    for m in mutants {
        by_file
            .entry(m.file.clone())
            .or_insert_with(|| (m.language, Vec::new()))
            .1
            .push(m.clone());
    }

    let backups_dir = state_dir.join("backups");
    let mut journal_entries = Vec::new();
    let mut instrumented_contents: Vec<(PathBuf, Vec<u8>)> = Vec::new();

    for (rel_path, (lang, list)) in &by_file {
        validate_rel_path(rel_path)?;
        let full = repo_dir.join(rel_path);
        let original_bytes =
            std::fs::read(&full).with_context(|| format!("read {}", full.display()))?;
        let original_str = String::from_utf8(original_bytes.clone())
            .with_context(|| format!("non-UTF8 file {}", full.display()))?;

        let backup_name = format!("{}.bak", short_hash(rel_path));
        atomic_write(&backups_dir.join(&backup_name), &original_bytes)
            .with_context(|| format!("write backup for {rel_path}"))?;

        let instrumented = instrument_source(rel_path, *lang, &original_str, list);
        let inst_bytes = instrumented.into_bytes();
        let inst_hash = sha256_hex(&inst_bytes);

        journal_entries.push(JournalEntry {
            rel_path: rel_path.clone(),
            backup_file: backup_name,
            instrumented_sha256: Some(inst_hash),
        });

        instrumented_contents.push((full, inst_bytes));
    }

    // Write journal atomically BEFORE modifying any source file
    let journal = Journal {
        entries: journal_entries,
    };
    let journal_json = serde_json::to_string_pretty(&journal)?;
    atomic_write(&state_dir.join(JOURNAL_FILE), journal_json.as_bytes())
        .context("write journal.json")?;

    ensure_signal_handler();
    if let Some(m) = ACTIVE_STATE.get()
        && let Ok(mut guard) = m.lock()
    {
        *guard = Some(ActiveState {
            repo_dir: repo_dir.to_path_buf(),
            restored: false,
        });
    }

    let guard = SchemataGuard {
        repo_dir: repo_dir.to_path_buf(),
        lock: Some(lock),
        restored: false,
    };

    // Hold ACTIVE_STATE mutex while writing instrumented files so a mid-write signal cannot race!
    {
        let _sig_lock = ACTIVE_STATE.get().and_then(|m| m.lock().ok());
        for (full, bytes) in instrumented_contents {
            atomic_write(&full, &bytes)
                .with_context(|| format!("write instrumented {}", full.display()))?;
        }
    }

    Ok(guard)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mutant::{Impact, MutantKind};

    #[test]
    fn python_stmt_skip_preserves_indentation_and_avoids_name_mangling() {
        let src = "class Auth:\n    def check(self, x):\n        if not x:\n            raise ValueError('bad')\n        return x\n";
        let start = src.find("if not x:").unwrap();
        let end = src.find("\n        return x").unwrap();
        let m = Mutant {
            id: 1,
            file: "a.py".into(),
            language: LanguageId::Python,
            line: 3,
            column: 9,
            start_byte: start,
            end_byte: end,
            kind: MutantKind::GuardDelete,
            impact: Impact::Critical,
            wrap_mode: WrapMode::StmtSkip,
            original: "if not x: raise ValueError('bad')".into(),
            replacement: String::new(),
            display_replacement: "# guard deleted".into(),
            hint: String::new(),
        };
        let inst = instrument_source("a.py", LanguageId::Python, src, &[m]);
        assert!(inst.contains("import os as _bc_os\n"));
        assert!(!inst.contains("__bc_os"));
        assert!(inst.contains("        if _bc_os.environ.get('__BC_M') != '1':\n            if not x:\n                raise ValueError('bad')"));
    }

    #[test]
    fn js_stmt_skip_braces_prevent_dangling_else() {
        let src = "if (x) foo(); else bar();\n";
        let start = src.find("foo();").unwrap();
        let end = start + "foo();".len();
        let m = Mutant {
            id: 1,
            file: "a.js".into(),
            language: LanguageId::JavaScript,
            line: 1,
            column: 8,
            start_byte: start,
            end_byte: end,
            kind: MutantKind::CallDelete,
            impact: Impact::Critical,
            wrap_mode: WrapMode::StmtSkip,
            original: "foo();".into(),
            replacement: String::new(),
            display_replacement: "/* call deleted */".into(),
            hint: String::new(),
        };
        let inst = instrument_source("a.js", LanguageId::JavaScript, src, &[m]);
        assert!(inst.contains(
            "if (x) { if ((globalThis.__BC_M??globalThis.process?.env?.__BC_M??globalThis.Deno?.env?.get?.(\"__BC_M\")) !== \"1\") { foo(); } } else bar();"
        ));
    }

    #[test]
    fn nested_guard_delete_and_boundary_flip_both_coexist() {
        let src = "if (a >= b) { return 1; }\n";
        let guard_s = 0;
        let guard_e = src.trim_end().len();
        let cmp_s = src.find("a >= b").unwrap();
        let cmp_e = cmp_s + "a >= b".len();
        let m1 = Mutant {
            id: 1,
            file: "a.ts".into(),
            language: LanguageId::TypeScript,
            line: 1,
            column: 1,
            start_byte: guard_s,
            end_byte: guard_e,
            kind: MutantKind::GuardDelete,
            impact: Impact::Critical,
            wrap_mode: WrapMode::StmtSkip,
            original: "if (a >= b) { return 1; }".into(),
            replacement: String::new(),
            display_replacement: "/* guard deleted */".into(),
            hint: String::new(),
        };
        let m2 = Mutant {
            id: 2,
            file: "a.ts".into(),
            language: LanguageId::TypeScript,
            line: 1,
            column: 5,
            start_byte: cmp_s,
            end_byte: cmp_e,
            kind: MutantKind::BoundaryFlip,
            impact: Impact::High,
            wrap_mode: WrapMode::Expr,
            original: "a >= b".into(),
            replacement: "(a > b)".into(),
            display_replacement: "(a > b)".into(),
            hint: String::new(),
        };
        let inst = instrument_source("a.ts", LanguageId::TypeScript, src, &[m1, m2]);
        assert!(inst.contains("(globalThis as any).process?.env?.__BC_M"));
        assert!(inst.contains("(globalThis as any).Deno?.env?.get?.(\"__BC_M\")) !== \"1\""));
        assert!(inst.contains(
            "(globalThis as any).Deno?.env?.get?.(\"__BC_M\"))===\"2\"?((a > b)):(a >= b)"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_preserves_executable_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("script.py");
        std::fs::write(&file, "#!/usr/bin/env python3\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();

        atomic_write(&file, b"#!/usr/bin/env python3\nprint('hi')\n").unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }
}
