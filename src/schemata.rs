use crate::mutant::{LanguageId, Mutant, WrapMode};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const ENV_VAR: &str = "__BC_M";
pub const PROBE_ENV_VAR: &str = "__BC_PROBE";
const STATE_DIR: &str = ".brakecheck";
const JOURNAL_FILE: &str = "journal.json";
const LOCK_FILE: &str = "lock";
/// Lock used instead of `LOCK_FILE` on filesystems without file locks: whoever creates it holds
/// it, and one whose process is gone is stale.
const PID_LOCK_FILE: &str = "lock.pid";

/// Active run state shared with the process-wide SIGINT/SIGTERM/SIGHUP handler.
/// Updated per run so MCP mode restores cleanly across multiple tool calls!
struct ActiveState {
    repo_dir: PathBuf,
    restored: bool,
}

static ACTIVE_STATE: OnceLock<Mutex<Option<ActiveState>>> = OnceLock::new();
static SHADOW_DIRS: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
static TEMP_FILES: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
static HANDLER_INSTALLED: OnceLock<()> = OnceLock::new();

pub fn register_shadow_dir(dir: PathBuf) {
    ensure_signal_handler();
    let list = SHADOW_DIRS.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut guard) = list.lock() {
        guard.push(dir);
    }
}

pub fn unregister_shadow_dir(dir: &Path) {
    if let Some(list) = SHADOW_DIRS.get()
        && let Ok(mut guard) = list.lock()
    {
        guard.retain(|p| p != dir);
    }
}

pub fn register_temp_file(path: PathBuf) {
    ensure_signal_handler();
    let list = TEMP_FILES.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut guard) = list.lock() {
        guard.push(path);
    }
}

pub fn unregister_temp_file(path: &Path) {
    if let Some(list) = TEMP_FILES.get()
        && let Ok(mut guard) = list.lock()
    {
        guard.retain(|p| p != path);
    }
}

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
    sha256_hex(input.as_bytes())[..12].to_string()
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

/// Remove `.brakecheck/` when no run state is left in it. Never recursive: another run may
/// have just created its own lock or backups there, and a non-empty directory is left alone.
pub(crate) fn cleanup_state_dir_if_idle(state_dir: &Path) {
    let has_journal = state_dir.join(JOURNAL_FILE).exists();
    let has_backups = state_dir.join("backups").exists();
    let has_lock = state_dir.join(LOCK_FILE).exists() || state_dir.join(PID_LOCK_FILE).exists();
    if !has_journal && !has_backups && !has_lock {
        let _ = std::fs::remove_file(state_dir.join(".gitignore"));
        let _ = std::fs::remove_dir(state_dir);
    }
}

/// Exclusive lock on `.brakecheck/lock`, so two concurrent in-place runs never collide.
///
/// Normally an OS file lock: the kernel releases it when the holder exits for any reason
/// (crash, SIGKILL), so a leftover file never blocks a run and no process id has to be
/// trusted. The pid in the file is only for the error message. Where the filesystem has no
/// file locks (some network mounts), the older pid-file lock is used with a warning.
struct LockFile {
    path: PathBuf,
    /// `None` for the pid-file fallback.
    file: Option<std::fs::File>,
}

enum LockAttempt {
    Acquired(LockFile),
    /// Another process holds the lock; carries the pid it wrote, when readable.
    Busy(String),
}

impl LockFile {
    fn acquire(state_dir: &Path) -> Result<Self> {
        match Self::try_acquire(state_dir)? {
            LockAttempt::Acquired(lock) => Ok(lock),
            LockAttempt::Busy(pid) => anyhow::bail!(
                "another brakecheck process (pid {pid}) appears to be running in this repo; wait for it to finish (or if it crashed, run `brakecheck recover`)"
            ),
        }
    }

    fn try_acquire(state_dir: &Path) -> Result<LockAttempt> {
        Self::try_acquire_hooked(state_dir, &mut || {})
    }

    /// `between` runs after each open and before its lock, so tests can race another holder.
    fn try_acquire_hooked(state_dir: &Path, between: &mut dyn FnMut()) -> Result<LockAttempt> {
        Self::try_acquire_with(state_dir, between, &|f: &std::fs::File| f.try_lock())
    }

    /// `try_lock` stands in for `File::try_lock`, so tests can act as a filesystem without
    /// file locks.
    fn try_acquire_with(
        state_dir: &Path,
        between: &mut dyn FnMut(),
        try_lock: &dyn Fn(&std::fs::File) -> Result<(), std::fs::TryLockError>,
    ) -> Result<LockAttempt> {
        let lock_path = state_dir.join(LOCK_FILE);
        // A releasing holder deletes the file (and maybe the empty directory) just before it
        // lets go. If we opened the file before that, our lock is on a file nobody else can
        // see: drop it and open the current one. Each pass means another run took and
        // released the lock meanwhile.
        for _ in 0..64 {
            std::fs::create_dir_all(state_dir).context("create .brakecheck")?;
            let file = match std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&lock_path)
            {
                Ok(f) => f,
                // The directory went away between creating and opening it.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return open_error(e, &lock_path),
            };
            between();
            match try_lock(&file) {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Ok(LockAttempt::Busy(read_lock_holder(&lock_path)));
                }
                Err(std::fs::TryLockError::Error(e)) if file_locks_unsupported(&e) => {
                    drop(file);
                    eprintln!(
                        "brakecheck: warning: this filesystem does not support file locks ({e}); using the pid file .brakecheck/{PID_LOCK_FILE} instead"
                    );
                    // The file opened above only probed for lock support; it locks nothing here.
                    let _ = std::fs::remove_file(&lock_path);
                    return Self::acquire_pid_file(state_dir);
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(e).context("lock .brakecheck/lock");
                }
            }
            if !is_current_file(&lock_path, &file) {
                continue;
            }
            return Ok(LockAttempt::Acquired(Self::hold(
                state_dir, lock_path, file,
            )));
        }
        Ok(LockAttempt::Busy(read_lock_holder(&lock_path)))
    }

    fn hold(state_dir: &Path, path: PathBuf, mut file: std::fs::File) -> Self {
        // Only a holder writes the ignore file, and a releasing holder removes it before it
        // unlocks, so the two never race.
        ensure_state_dir_ignored(state_dir);
        let _ = file.set_len(0);
        let _ = writeln!(file, "{}", std::process::id());
        let _ = file.flush();
        Self {
            path,
            file: Some(file),
        }
    }

    /// The pid-file lock for filesystems without file locks: `create_new`, and a file whose
    /// process is gone is stale.
    fn acquire_pid_file(state_dir: &Path) -> Result<LockAttempt> {
        let lock_path = state_dir.join(PID_LOCK_FILE);
        let create = || {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
        };
        let mut f = match create() {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let pid_str = read_lock_holder(&lock_path);
                let stale = pid_str.parse::<u32>().is_ok_and(|pid| !process_alive(pid));
                if !stale {
                    return Ok(LockAttempt::Busy(pid_str));
                }
                let _ = std::fs::remove_file(&lock_path);
                create().context("re-acquire stale brakecheck lock")?
            }
            Err(e) => return Err(e).context("create .brakecheck/lock.pid"),
        };
        ensure_state_dir_ignored(state_dir);
        let _ = writeln!(f, "{}", std::process::id());
        Ok(LockAttempt::Acquired(Self {
            path: lock_path,
            file: None,
        }))
    }
}

/// An error opening the lock file. Windows refuses to open a file whose deletion is still
/// pending, which means another run is just letting go; anywhere else (a read-only checkout,
/// a lock file owned by another user) the real error is reported.
fn open_error(e: std::io::Error, lock_path: &Path) -> Result<LockAttempt> {
    if cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied {
        return Ok(LockAttempt::Busy(read_lock_holder(lock_path)));
    }
    Err(e).context("create .brakecheck/lock")
}

/// True for the errors a filesystem without file-lock support returns (`ENOLCK`,
/// `ENOTSUP`/`EOPNOTSUPP`, or an unsupported operation).
fn file_locks_unsupported(e: &std::io::Error) -> bool {
    if e.kind() == std::io::ErrorKind::Unsupported {
        return true;
    }
    #[cfg(unix)]
    {
        use nix::errno::Errno;
        if let Some(code) = e.raw_os_error() {
            // `ENOTSUP` and `EOPNOTSUPP` are one value on Linux and two on macOS.
            return [Errno::ENOLCK, Errno::ENOTSUP, Errno::EOPNOTSUPP]
                .iter()
                .any(|n| *n as i32 == code);
        }
    }
    false
}

/// True when `path` still names the file `file` has open.
fn is_current_file(path: &Path, file: &std::fs::File) -> bool {
    let current = same_file::Handle::from_path(path).ok();
    let ours = file
        .try_clone()
        .ok()
        .and_then(|f| same_file::Handle::from_file(f).ok());
    current.is_some() && current == ours
}

/// The pid a lock holder wrote, or `unknown` (Windows does not let others read a locked file).
fn read_lock_holder(lock_path: &Path) -> String {
    std::fs::read_to_string(lock_path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

impl Drop for LockFile {
    fn drop(&mut self) {
        let Some(state_dir) = self.path.parent().map(Path::to_path_buf) else {
            return;
        };
        // Clean up while still holding the lock: only the holder writes the journal and
        // backups, so "idle" cannot change under us.
        let idle = !state_dir.join(JOURNAL_FILE).exists() && !state_dir.join("backups").exists();
        if idle {
            let _ = std::fs::remove_file(state_dir.join(".gitignore"));
        }
        let _ = std::fs::remove_file(&self.path);
        if let Some(file) = self.file.take() {
            let _ = file.unlock();
            drop(file);
        }
        // Non-recursive: if another run already started in here, its files keep it.
        if idle {
            let _ = std::fs::remove_dir(&state_dir);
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

/// Restore files left instrumented by a killed in-place run before a new run reads any source,
/// so the diff and mutant offsets are computed from the real files. Takes the lock, so a live
/// in-place run in the same repo makes this fail instead of being clobbered.
/// Both ways out of an interrupted run whose files were edited afterwards, and what each costs.
fn externally_modified_message(files: &[String]) -> String {
    format!(
        "previous brakecheck run left externally modified file(s) ({}) with backups preserved in .brakecheck/backups. \
         To restore the backups and discard those edits, run `brakecheck recover --force`. \
         To keep the edits, delete the .brakecheck/ directory. Then start a new run",
        files.join(", ")
    )
}

pub fn recover_before_run(repo_dir: &Path) -> Result<usize> {
    let state_dir = repo_dir.join(STATE_DIR);
    let backups_dir = state_dir.join("backups");
    if !state_dir.join(JOURNAL_FILE).exists() && !backups_dir.exists() {
        return Ok(0);
    }
    let _lock = LockFile::acquire(&state_dir)?;
    let recovery = recover_with_mode(repo_dir, false)?;
    if !recovery.skipped.is_empty() {
        anyhow::bail!(externally_modified_message(&recovery.skipped));
    }
    // Backups are written before the journal, so backups without a journal never touched a source file.
    if !state_dir.join(JOURNAL_FILE).exists() {
        let _ = std::fs::remove_dir_all(&backups_dir);
    }
    Ok(recovery.restored)
}

pub fn recover_explicit(repo_dir: &Path, force: bool) -> Result<RecoverReport> {
    let state_dir = repo_dir.join(STATE_DIR);
    let lock_path = state_dir.join(LOCK_FILE);
    let mut cleared_lock = false;

    // The pid-file lock (filesystems without file locks) is cleared as it always was: when its
    // process is gone, or with `--force`.
    let pid_path = state_dir.join(PID_LOCK_FILE);
    if pid_path.exists() {
        let pid_str = read_lock_holder(&pid_path);
        let alive = pid_str.parse::<u32>().is_ok_and(process_alive);
        if alive && !force {
            anyhow::bail!(
                "brakecheck process (pid {pid_str}) appears to still be running; wait for it to finish or pass `brakecheck recover --force`"
            );
        }
        let _ = std::fs::remove_file(&pid_path);
        cleared_lock = true;
    }

    // Hold the lock while restoring. A lock file nobody holds is what a killed run leaves.
    let mut lock: Option<LockFile> = None;
    if lock_path.exists() {
        match LockFile::try_acquire(&state_dir)? {
            LockAttempt::Acquired(l) => {
                lock = Some(l);
                cleared_lock = true;
            }
            LockAttempt::Busy(pid) if !force => {
                anyhow::bail!(
                    "brakecheck process (pid {pid}) appears to still be running; wait for it to finish or pass `brakecheck recover --force`"
                );
            }
            LockAttempt::Busy(_) => {}
        }
    }

    let rep = recover_with_mode(repo_dir, force);
    drop(lock);
    let mut rep = rep?;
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
        if let Ok(meta) = std::fs::symlink_metadata(&target)
            && meta.file_type().is_symlink()
        {
            skipped_modified.push(entry.rel_path.clone());
            continue;
        }

        let backup_bytes =
            std::fs::read(&backup).with_context(|| format!("read backup {}", backup.display()))?;
        let backup_hash = sha256_hex(&backup_bytes);

        // Verify current file still matches what we instrumented unless `force` or legacy journal.
        // If the current file ALREADY matches its backup (e.g. a prior instrumentation write failed
        // before modifying it), treat it as already pristine rather than blocking future runs!
        if !force && let Ok(cur_bytes) = std::fs::read(&target) {
            let cur_hash = sha256_hex(&cur_bytes);
            if cur_hash == backup_hash {
                continue;
            }
            if let Some(expected_hash) = &entry.instrumented_sha256
                && &cur_hash != expected_hash
            {
                skipped_modified.push(entry.rel_path.clone());
                continue;
            }
        }

        atomic_write(&target, &backup_bytes)
            .with_context(|| format!("restore {}", target.display()))?;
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
    let shadows_mutex = SHADOW_DIRS.get_or_init(|| Mutex::new(Vec::new()));
    let temps_mutex = TEMP_FILES.get_or_init(|| Mutex::new(Vec::new()));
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
                let _ = std::fs::remove_file(state_dir.join(PID_LOCK_FILE));
                cleanup_state_dir_if_idle(&state_dir);
                st.restored = true;
            }
            if let Ok(mut shadows) = shadows_mutex.lock() {
                for dir in shadows.drain(..) {
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
            if let Ok(mut files) = temps_mutex.lock() {
                for f in files.drain(..) {
                    let _ = std::fs::remove_file(&f);
                }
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
    if current_indent.contains('\t') {
        return "\t";
    }
    if current_indent.contains(' ') {
        return "    ";
    }
    let mut tab_lines = 0usize;
    let mut space_lines = 0usize;
    for l in source.lines() {
        if l.trim().is_empty() {
            continue;
        }
        if l.starts_with('\t') {
            tab_lines += 1;
        } else if l.starts_with(' ') {
            space_lines += 1;
        }
    }
    if tab_lines > space_lines {
        "\t"
    } else {
        "    "
    }
}

fn python_insert_import_offset(source: &str) -> usize {
    // Handle UTF-8 BOM, shebang, comments, triple-quoted AND single-line module docstrings
    // (with optional string prefixes like r/u/b/f), and single/multi-line `from __future__ import`.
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

    // Module docstring (triple-quoted OR single-line string literal)
    if idx < lines.len() {
        let trimmed = lines[idx].trim_start();
        let after_prefix = trimmed.trim_start_matches(['r', 'R', 'u', 'U', 'b', 'B', 'f', 'F']);
        let mut matched_triple = false;
        for quote in ["\"\"\"", "'''"] {
            if let Some(after_open) = after_prefix.strip_prefix(quote) {
                matched_triple = true;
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
        if !matched_triple {
            // Single-line docstring like `"module doc"` or `'module doc'`
            for q in ['"', '\''] {
                if let Some(after_open) = after_prefix.strip_prefix(q) {
                    let line_body = after_open.trim_end_matches(['\r', '\n']).trim_end();
                    // Strip trailing comment if any only after closing quote; simple check: ends with quote (or `;`)
                    if line_body.contains(q) {
                        offset += lines[idx].len();
                        idx += 1;
                    }
                    break;
                }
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

/// Find the byte offset in a JS/TS file right after UTF-8 BOM, `#!` shebang, and `"use strict"` directive.
fn js_header_insert_offset(source: &str) -> (usize, usize) {
    let bom = if source.starts_with('\u{feff}') { 3 } else { 0 };
    let after_shebang = if source[bom..].starts_with("#!") {
        source[bom..]
            .find('\n')
            .map(|i| bom + i + 1)
            .unwrap_or(source.len())
    } else {
        bom
    };
    let mut after_directive = after_shebang;
    for line in source[after_shebang..].split_inclusive('\n') {
        let t = line.trim();
        if t.is_empty()
            || t.starts_with("//")
            || t == "\"use strict\";"
            || t == "'use strict';"
            || t == "\"use strict\""
            || t == "'use strict'"
            || t == "\"use client\";"
            || t == "'use client';"
            || t == "\"use server\";"
            || t == "'use server';"
        {
            after_directive += line.len();
        } else {
            break;
        }
    }
    (after_shebang, after_directive)
}

/// Find the byte offset in a Rust file right after UTF-8 BOM, inner doc comments (`//!`, `/*! ... */`),
/// and inner attributes (`#![...]`, including multi-line attributes).
fn rust_after_inner_attrs_offset(source: &str) -> usize {
    let bytes = source.as_bytes();
    let mut i = if source.starts_with('\u{feff}') { 3 } else { 0 };
    let n = bytes.len();

    loop {
        // Skip whitespace
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n {
            break;
        }
        // Line comment `//...` (including `//!` and `///`)
        if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            // Stop at outer doc comments (`///`) because they attach to the next item!
            if i + 2 < n && bytes[i + 2] == b'/' && (i + 3 >= n || bytes[i + 3] != b'/') {
                break;
            }
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            if i < n {
                i += 1;
            }
            continue;
        }
        // Block comment `/* ... */` (stop at outer doc comment `/** ... */`)
        if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            if i + 2 < n && bytes[i + 2] == b'*' && (i + 3 >= n || bytes[i + 3] != b'/') {
                break;
            }
            i += 2;
            let mut depth = 1usize;
            while i + 1 < n && depth > 0 {
                if bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Inner attribute `#![...]`
        if bytes[i] == b'#' && i + 2 < n && bytes[i + 1] == b'!' && bytes[i + 2] == b'[' {
            i += 3;
            let mut depth = 1usize;
            let mut in_str = false;
            while i < n && depth > 0 {
                if in_str {
                    if bytes[i] == b'\\' && i + 1 < n {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'"' {
                        in_str = false;
                    }
                    i += 1;
                    continue;
                }
                match bytes[i] {
                    b'"' => in_str = true,
                    b'[' => depth += 1,
                    b']' => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            continue;
        }
        break;
    }

    i.min(n)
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

fn wrap_expr_chain(lang: LanguageId, helper_name: &str, orig: &str, group: &[&Mutant]) -> String {
    match lang {
        LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript | LanguageId::Jsx => {
            let mut acc = format!("({orig})");
            for m in group.iter().rev() {
                acc = format!("({helper_name}(\"{}\")?({}):{acc})", m.id, m.replacement);
            }
            acc
        }
        LanguageId::Python => {
            // Note `_bc_hit` (single leading underscore) avoids Python class name mangling!
            let mut acc = format!("({orig})");
            for m in group.iter().rev() {
                acc = format!("(({}) if _bc_hit('{}') else {acc})", m.replacement, m.id);
            }
            acc
        }
        LanguageId::Go => {
            // All Go Expr mutants are strictly bool-typed!
            let mut clauses = Vec::new();
            let mut not_active = Vec::new();
            for m in group {
                clauses.push(format!(
                    "({helper_name}(\"{}\") && ({}))",
                    m.id, m.replacement
                ));
                not_active.push(format!("!{helper_name}(\"{}\")", m.id));
            }
            clauses.push(format!("({} && ({orig}))", not_active.join(" && ")));
            format!("({})", clauses.join(" || "))
        }
        LanguageId::Rust => {
            let mut acc = format!("{{ {orig} }}");
            for m in group.iter().rev() {
                acc = format!(
                    "if {helper_name}!(\"{}\") {{ {} }} else {acc}",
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
/// - Arbitrarily nested `Expr` and `StmtSkip` spans (applied innermost-first with exact offset shifting!)
/// - Baseline reached-probe recording via `$__BC_PROBE` across all 4 languages!
pub fn instrument_source(
    rel_path: &str,
    lang: LanguageId,
    source: &str,
    mutants: &[Mutant],
) -> String {
    if mutants.is_empty() {
        return source.to_string();
    }

    let suffix = short_hash(rel_path);
    let helper_name = match lang {
        LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript | LanguageId::Jsx => {
            format!("__bcHit_{suffix}")
        }
        LanguageId::Go => format!("__bcMut_{suffix}"),
        LanguageId::Rust => format!("__bc_hit_{suffix}"),
        LanguageId::Python => "_bc_hit".to_string(),
    };
    let mut out = source.to_string();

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

    enum EditKind<'a> {
        ExprGroup(Vec<&'a Mutant>),
        StmtSkip(&'a Mutant),
    }

    struct LiveEdit<'a> {
        start: usize,
        end: usize,
        is_stmt: bool,
        kind: EditKind<'a>,
    }

    let mut edits: Vec<LiveEdit<'_>> = Vec::new();
    for ((s, e), grp) in expr_groups {
        edits.push(LiveEdit {
            start: s,
            end: e,
            is_stmt: false,
            kind: EditKind::ExprGroup(grp),
        });
    }
    for m in stmt_skips {
        edits.push(LiveEdit {
            start: m.start_byte,
            end: m.end_byte,
            is_stmt: true,
            kind: EditKind::StmtSkip(m),
        });
    }

    // Innermost (smallest byte span) first, Expr before StmtSkip on exact tie, rightmost first on equal length.
    edits.sort_by_key(|e| {
        (
            e.end.saturating_sub(e.start),
            e.is_stmt,
            std::cmp::Reverse(e.start),
        )
    });

    for i in 0..edits.len() {
        let start = edits[i].start;
        let end = edits[i].end;
        let orig = out[start..end].to_string();
        let wrapped = match &edits[i].kind {
            EditKind::ExprGroup(grp) => wrap_expr_chain(lang, &helper_name, &orig, grp),
            EditKind::StmtSkip(m) => match lang {
                LanguageId::TypeScript
                | LanguageId::Tsx
                | LanguageId::JavaScript
                | LanguageId::Jsx => {
                    // Outer `{ ... }` prevents dangling-else capture in `if (x) foo(); else bar();`!
                    format!("{{ if (!{helper_name}(\"{}\")) {{ {orig} }} }}", m.id)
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
                    format!("if not _bc_hit('{}'):\n{body}", m.id)
                }
                LanguageId::Go => {
                    format!("if !{helper_name}(\"{}\") {{ {orig} }}", m.id)
                }
                LanguageId::Rust => {
                    format!("if !{helper_name}!(\"{}\") {{ {orig} }}", m.id)
                }
            },
        };

        let delta = wrapped.len() as isize - (end - start) as isize;
        out.replace_range(start..end, &wrapped);

        for later in &mut edits[(i + 1)..] {
            if later.start >= end {
                later.start = (later.start as isize + delta) as usize;
                later.end = (later.end as isize + delta) as usize;
            } else if later.start <= start && later.end >= end {
                later.end = (later.end as isize + delta) as usize;
            }
        }
    }

    match lang {
        LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript | LanguageId::Jsx => {
            let (after_shebang, after_directive) = js_header_insert_offset(&out);
            // Use hoisted `var` + lazy init inside the hoisted function so circular ESM imports
            // calling a hoisted function at module load time never hit a TDZ ReferenceError!
            let helper_code = format!(
                "var __bcSeen_{suffix};function {helper_name}(i){{const g=globalThis;const m=g.{ENV_VAR}??g.process?.env?.{ENV_VAR}??g.Deno?.env?.get?.(\"{ENV_VAR}\");if(!m){{const p=g.process?.env?.{PROBE_ENV_VAR}??g.Deno?.env?.get?.(\"{PROBE_ENV_VAR}\");if(p){{const s=(__bcSeen_{suffix}??=new Set());if(!s.has(i)){{s.add(i);try{{if(g.process?.getBuiltinModule)g.process.getBuiltinModule(\"node:fs\").appendFileSync(p,i+\"\\n\");else if(typeof require===\"function\")require(\"fs\").appendFileSync(p,i+\"\\n\");else if(g.Deno?.writeTextFileSync)g.Deno.writeTextFileSync(p,i+\"\\n\",{{append:true,create:true}});}}catch{{}}}}}}}}return m===i;}}\n"
            );
            out.insert_str(after_directive, &helper_code);
            if matches!(lang, LanguageId::TypeScript | LanguageId::Tsx) {
                out.insert_str(after_shebang, "// @ts-nocheck\n");
            }
        }
        LanguageId::Python => {
            let pos = python_insert_import_offset(&out);
            let helper_code = format!(
                "import os as _bc_os\n_bc_seen = set()\ndef _bc_hit(i):\n    m = _bc_os.environ.get('{ENV_VAR}')\n    if not m:\n        p = _bc_os.environ.get('{PROBE_ENV_VAR}')\n        if p and i not in _bc_seen:\n            _bc_seen.add(i)\n            try:\n                with open(p, 'a') as _f:\n                    _f.write(i + '\\n')\n            except Exception:\n                pass\n    return m == i\n"
            );
            out.insert_str(pos, &helper_code);
        }
        LanguageId::Go => {
            if let Some(pos) = go_after_package_offset(&out) {
                out.insert_str(pos, "import __bcOs \"os\"\nimport __bcSync \"sync\"\n");
            }
            out.push_str(&format!(
                "\nvar __bcSeen_{suffix} __bcSync.Map\nfunc {helper_name}(id string) bool {{\n\tm := __bcOs.Getenv(\"{ENV_VAR}\")\n\tif m == \"\" {{\n\t\tif p := __bcOs.Getenv(\"{PROBE_ENV_VAR}\"); p != \"\" {{\n\t\t\tif _, loaded := __bcSeen_{suffix}.LoadOrStore(id, struct{{}}{{}}); !loaded {{\n\t\t\t\tif f, err := __bcOs.OpenFile(p, __bcOs.O_CREATE|__bcOs.O_APPEND|__bcOs.O_WRONLY, 0600); err == nil {{\n\t\t\t\t\t_, _ = f.WriteString(id + \"\\n\")\n\t\t\t\t\t_ = f.Close()\n\t\t\t\t}}\n\t\t\t}}\n\t\t}}\n\t}}\n\treturn m == id\n}}\n"
            ));
        }
        LanguageId::Rust => {
            let pos = rust_after_inner_attrs_offset(&out);
            let macro_code = format!(
                "#[allow(unused_macros)]\nmacro_rules! {helper_name} {{ ($id:literal) => {{{{ let __m = ::std::env::var_os(\"{ENV_VAR}\"); if __m.is_none() {{ if let ::std::option::Option::Some(__p) = ::std::env::var_os(\"{PROBE_ENV_VAR}\") {{ static __BC_ONCE: ::std::sync::atomic::AtomicBool = ::std::sync::atomic::AtomicBool::new(false); if !__BC_ONCE.swap(true, ::std::sync::atomic::Ordering::Relaxed) {{ if let ::std::result::Result::Ok(mut __f) = ::std::fs::OpenOptions::new().create(true).append(true).open(__p) {{ let _ = ::std::io::Write::write_all(&mut __f, concat!($id, \"\\n\").as_bytes()); }} }} }} }} __m.as_deref() == ::std::option::Option::Some(::std::ffi::OsStr::new($id)) }}}}; }}\n"
            );
            out.insert_str(pos, &macro_code);
        }
    }

    out
}

/// Apply instrumented files directly in an isolated temporary shadow workspace (no lock/journal needed
/// since the entire shadow directory is ephemeral and never touches the user's repo).
pub fn apply_to_shadow(shadow_dir: &Path, mutants: &[Mutant]) -> Result<()> {
    let mut by_file: BTreeMap<String, (LanguageId, Vec<Mutant>)> = BTreeMap::new();
    for m in mutants {
        by_file
            .entry(m.file.clone())
            .or_insert_with(|| (m.language, Vec::new()))
            .1
            .push(m.clone());
    }
    for (rel_path, (lang, list)) in &by_file {
        validate_rel_path(rel_path)?;
        let full = shadow_dir.join(rel_path);
        let original_bytes =
            std::fs::read(&full).with_context(|| format!("read {}", full.display()))?;
        let original_str = String::from_utf8(original_bytes)
            .with_context(|| format!("non-UTF8 file {}", full.display()))?;
        let instrumented = instrument_source(rel_path, *lang, &original_str, list);
        atomic_write(&full, instrumented.as_bytes())
            .with_context(|| format!("write instrumented {}", full.display()))?;
    }
    Ok(())
}

/// Acquire lock, recover any orphaned journal, back up originals, write journal with content hashes,
/// install SIGINT/SIGTERM/SIGHUP handler, and atomically write instrumented files.
pub fn apply_in_place(repo_dir: &Path, mutants: &[Mutant]) -> Result<SchemataGuard> {
    let state_dir = repo_dir.join(STATE_DIR);
    let lock = LockFile::acquire(&state_dir)?;

    // Recover any orphaned journal safely (never drops our lock, never clobbers modified files!)
    let recovery = recover_with_mode(repo_dir, false)?;
    if !recovery.skipped.is_empty() {
        anyhow::bail!(externally_modified_message(&recovery.skipped));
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

    #[allow(clippy::too_many_arguments)]
    fn mk_mutant(
        id: usize,
        file: &str,
        lang: LanguageId,
        start: usize,
        end: usize,
        kind: MutantKind,
        wrap_mode: WrapMode,
        repl: &str,
    ) -> Mutant {
        Mutant {
            id,
            key: String::new(),
            file: file.into(),
            language: lang,
            line: 1,
            column: 1,
            start_byte: start,
            end_byte: end,
            kind,
            impact: Impact::High,
            wrap_mode,
            original: "orig".into(),
            replacement: repl.into(),
            display_replacement: repl.into(),
            hint: String::new(),
        }
    }

    #[test]
    fn python_stmt_skip_preserves_indentation_and_avoids_name_mangling() {
        let src = "class Auth:\n    def check(self, x):\n        if not x:\n            raise ValueError('bad')\n        return x\n";
        let start = src.find("if not x:").unwrap();
        let end = src.find("\n        return x").unwrap();
        let m = mk_mutant(
            1,
            "a.py",
            LanguageId::Python,
            start,
            end,
            MutantKind::GuardDelete,
            WrapMode::StmtSkip,
            "",
        );
        let inst = instrument_source("a.py", LanguageId::Python, src, &[m]);
        assert!(inst.contains("import os as _bc_os\n"));
        assert!(!inst.contains("__bc_os"));
        assert!(inst.contains(
            "        if not _bc_hit('1'):\n            if not x:\n                raise ValueError('bad')"
        ));
    }

    #[test]
    fn python_single_line_docstring_and_future_import_stay_valid() {
        let src = "\"module doc\"\nfrom __future__ import annotations\n\ndef f(x):\n    return x\n";
        let off = python_insert_import_offset(src);
        let prefix = &src[..off];
        assert!(prefix.contains("\"module doc\""));
        assert!(prefix.contains("from __future__ import annotations"));
    }

    #[test]
    fn js_stmt_skip_braces_prevent_dangling_else() {
        let src = "if (x) foo(); else bar();\n";
        let start = src.find("foo();").unwrap();
        let end = start + "foo();".len();
        let m = mk_mutant(
            1,
            "a.js",
            LanguageId::JavaScript,
            start,
            end,
            MutantKind::CallDelete,
            WrapMode::StmtSkip,
            "",
        );
        let inst = instrument_source("a.js", LanguageId::JavaScript, src, &[m]);
        assert!(inst.contains("if (x) { if (!__bcHit_"));
        assert!(inst.contains("(\"1\")) { foo(); } } else bar();"));
    }

    #[test]
    fn nested_expr_inside_expr_and_guard_all_coexist() {
        let src = "if (a >= b && c < d) { return 1; }\n";
        let guard_s = 0;
        let guard_e = src.trim_end().len();
        let logic_s = src.find("a >= b && c < d").unwrap();
        let logic_e = logic_s + "a >= b && c < d".len();
        let left_s = src.find("a >= b").unwrap();
        let left_e = left_s + "a >= b".len();
        let right_s = src.find("c < d").unwrap();
        let right_e = right_s + "c < d".len();

        let mutants = vec![
            mk_mutant(
                1,
                "a.ts",
                LanguageId::TypeScript,
                guard_s,
                guard_e,
                MutantKind::GuardDelete,
                WrapMode::StmtSkip,
                "",
            ),
            mk_mutant(
                2,
                "a.ts",
                LanguageId::TypeScript,
                logic_s,
                logic_e,
                MutantKind::LogicFlip,
                WrapMode::Expr,
                "(a >= b || c < d)",
            ),
            mk_mutant(
                3,
                "a.ts",
                LanguageId::TypeScript,
                left_s,
                left_e,
                MutantKind::BoundaryFlip,
                WrapMode::Expr,
                "(a > b)",
            ),
            mk_mutant(
                4,
                "a.ts",
                LanguageId::TypeScript,
                right_s,
                right_e,
                MutantKind::BoundaryFlip,
                WrapMode::Expr,
                "(c <= d)",
            ),
        ];
        let inst = instrument_source("a.ts", LanguageId::TypeScript, src, &mutants);
        assert!(inst.starts_with("// @ts-nocheck\n"));
        assert!(inst.contains("(\"1\")"));
        assert!(inst.contains("(\"2\")"));
        assert!(inst.contains("(\"3\")"));
        assert!(inst.contains("(\"4\")"));
        assert!(inst.contains("(a > b)"));
        assert!(inst.contains("(c <= d)"));
        assert!(inst.contains("(a >= b || c < d)"));
    }

    #[test]
    fn rust_macro_inserts_after_inner_attrs_and_inner_docs() {
        let src = "//! Crate docs\n#![deny(\n    warnings\n)]\n/// fn docs\npub fn ok() -> bool { true }\n";
        let off = rust_after_inner_attrs_offset(src);
        assert!(src[..off].contains("#![deny("));
        assert!(src[off..].starts_with("/// fn docs"));
    }

    #[test]
    fn recovery_treats_pristine_backup_match_as_already_restored() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("app.py"), "ORIGINAL = 1\n").unwrap();
        std::fs::create_dir_all(root.join(".brakecheck/backups")).unwrap();
        std::fs::write(root.join(".brakecheck/backups/app.bak"), "ORIGINAL = 1\n").unwrap();
        std::fs::write(
            root.join(".brakecheck/journal.json"),
            r#"{"entries":[{"rel_path":"app.py","backup_file":"app.bak","instrumented_sha256":"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"}]}"#,
        )
        .unwrap();

        let rep = recover_with_mode(root, false).unwrap();
        assert!(
            rep.skipped.is_empty(),
            "pristine file must not block future runs: {rep:?}"
        );
        assert!(!root.join(".brakecheck/journal.json").exists());
    }

    #[test]
    fn recover_before_run_removes_orphan_backups_without_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("app.py"), "ORIGINAL = 1\n").unwrap();
        std::fs::create_dir_all(root.join(".brakecheck/backups")).unwrap();
        std::fs::write(root.join(".brakecheck/backups/app.bak"), "ORIGINAL = 1\n").unwrap();

        assert_eq!(recover_before_run(root).unwrap(), 0);
        assert!(!root.join(".brakecheck").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("app.py")).unwrap(),
            "ORIGINAL = 1\n"
        );
    }

    #[test]
    fn recover_before_run_restores_and_clears_state() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("app.py"), "INSTRUMENTED\n").unwrap();
        std::fs::create_dir_all(root.join(".brakecheck/backups")).unwrap();
        std::fs::write(root.join(".brakecheck/backups/app.bak"), "ORIGINAL = 1\n").unwrap();
        std::fs::write(
            root.join(".brakecheck/journal.json"),
            format!(
                r#"{{"entries":[{{"rel_path":"app.py","backup_file":"app.bak","instrumented_sha256":"{}"}}]}}"#,
                sha256_hex(b"INSTRUMENTED\n")
            ),
        )
        .unwrap();

        assert_eq!(recover_before_run(root).unwrap(), 1);
        assert_eq!(
            std::fs::read_to_string(root.join("app.py")).unwrap(),
            "ORIGINAL = 1\n"
        );
        assert!(!root.join(".brakecheck").exists());
    }

    #[test]
    fn recover_before_run_refuses_externally_modified_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("app.py"), "USER_EDIT\n").unwrap();
        std::fs::create_dir_all(root.join(".brakecheck/backups")).unwrap();
        std::fs::write(root.join(".brakecheck/backups/app.bak"), "ORIGINAL = 1\n").unwrap();
        std::fs::write(
            root.join(".brakecheck/journal.json"),
            format!(
                r#"{{"entries":[{{"rel_path":"app.py","backup_file":"app.bak","instrumented_sha256":"{}"}}]}}"#,
                sha256_hex(b"INSTRUMENTED\n")
            ),
        )
        .unwrap();

        let err = recover_before_run(root).unwrap_err().to_string();
        assert!(err.contains("app.py"), "{err}");
        assert!(
            err.contains(
                "restore the backups and discard those edits, run `brakecheck recover --force`"
            ),
            "{err}"
        );
        assert!(
            err.contains("To keep the edits, delete the .brakecheck/ directory"),
            "{err}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("app.py")).unwrap(),
            "USER_EDIT\n"
        );
        assert!(root.join(".brakecheck/backups/app.bak").exists());
        assert!(root.join(".brakecheck/journal.json").exists());
        assert!(!root.join(".brakecheck/lock").exists());
    }

    #[test]
    fn recover_before_run_is_noop_without_state() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(recover_before_run(tmp.path()).unwrap(), 0);
        assert!(!tmp.path().join(".brakecheck").exists());
    }

    #[test]
    fn recover_before_run_ignores_live_lock_without_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".brakecheck")).unwrap();
        let lock = root.join(".brakecheck").join(LOCK_FILE);
        std::fs::write(&lock, format!("{}\n", std::process::id())).unwrap();

        assert_eq!(recover_before_run(root).unwrap(), 0);
        assert!(lock.exists());
    }

    /// Hold `.brakecheck/lock` the way another process would: its own handle and OS lock.
    fn hold_os_lock(state: &Path, content: &str) -> std::fs::File {
        std::fs::create_dir_all(state).unwrap();
        let path = state.join(LOCK_FILE);
        std::fs::write(&path, content).unwrap();
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        f.try_lock().unwrap();
        f
    }

    #[test]
    fn a_held_os_lock_blocks_even_when_its_file_names_a_dead_pid() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join(STATE_DIR);
        // The pid in the file is only a label; the OS lock decides.
        let holder = hold_os_lock(&state, "999999999\n");
        let err = LockFile::acquire(&state)
            .err()
            .expect("second holder must be refused")
            .to_string();
        assert!(err.contains("another brakecheck process"), "{err}");
        let err = recover_explicit(tmp.path(), false).unwrap_err().to_string();
        assert!(err.contains("appears to still be running"), "{err}");
        // Once the holder is gone (exit, crash or SIGKILL all close its handle), it is free.
        // Unlock before closing: another test thread may be spawning a child process right now,
        // and until that child execs it shares this open file, so closing our handle alone can
        // leave the lock held for a moment.
        holder.unlock().unwrap();
        drop(holder);
        let rep = recover_explicit(tmp.path(), false).unwrap();
        assert!(rep.cleared_lock, "{rep:?}");
        assert!(!state.exists(), "idle state dir is cleaned up");
    }

    #[test]
    fn an_unheld_lock_file_is_taken_even_when_it_names_a_live_pid() {
        // A killed run leaves its file behind. Our own pid in it (a container restart reusing
        // pids) must not make the next run wait forever.
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join(STATE_DIR);
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join(LOCK_FILE), format!("{}\n", std::process::id())).unwrap();
        let first = LockFile::acquire(&state).unwrap();
        assert!(state.join(".gitignore").exists());
        match LockFile::try_acquire(&state).unwrap() {
            LockAttempt::Busy(_) => {}
            LockAttempt::Acquired(_) => panic!("two holders of one lock"),
        }
        drop(first);
        assert!(
            !state.exists(),
            "released lock and idle state dir are removed"
        );
        drop(LockFile::acquire(&state).unwrap());
        assert!(!state.exists());
    }

    #[test]
    fn releasing_keeps_run_state_and_a_newer_holder() {
        // We open the lock file, then its holder releases (deleting it, and the directory)
        // and a third run takes a fresh one before we lock. Our lock would land on the
        // deleted file, and the release must not have removed the third run's files.
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join(STATE_DIR);
        let mut first = Some(LockFile::acquire(&state).unwrap());
        let mut third: Option<LockFile> = None;
        let mut hook = || {
            if let Some(f) = first.take() {
                drop(f);
                third = Some(LockFile::acquire(&state).unwrap());
            }
        };
        match LockFile::try_acquire_hooked(&state, &mut hook).unwrap() {
            LockAttempt::Busy(_) => {}
            LockAttempt::Acquired(_) => panic!("two holders of one lock"),
        }
        assert!(third.is_some(), "the race happened");
        assert!(state.join(LOCK_FILE).exists(), "newer holder's lock kept");

        // A holder with run state (backups) leaves the directory in place when it releases.
        drop(third);
        let lock = LockFile::acquire(&state).unwrap();
        std::fs::create_dir_all(state.join("backups")).unwrap();
        drop(lock);
        assert!(state.join("backups").exists(), "backups are never removed");
        assert!(state.join(".gitignore").exists(), "still ignored");
    }

    #[test]
    fn pid_file_fallback_is_used_only_without_file_locks() {
        #[cfg(unix)]
        assert!(file_locks_unsupported(&std::io::Error::from_raw_os_error(
            nix::errno::Errno::ENOLCK as i32
        )));
        assert!(file_locks_unsupported(&std::io::Error::from(
            std::io::ErrorKind::Unsupported
        )));
        assert!(!file_locks_unsupported(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
        #[cfg(unix)]
        assert!(!file_locks_unsupported(&std::io::Error::from_raw_os_error(
            nix::errno::Errno::EACCES as i32
        )));
    }

    #[test]
    fn without_file_locks_the_pid_file_really_takes_the_lock() {
        // A filesystem without file locks (NFS without lockd, some SMB mounts).
        let unsupported = |_: &std::fs::File| -> Result<(), std::fs::TryLockError> {
            Err(std::fs::TryLockError::Error(std::io::Error::from(
                std::io::ErrorKind::Unsupported,
            )))
        };
        let attempt =
            |state: &Path| LockFile::try_acquire_with(state, &mut || {}, &unsupported).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join(STATE_DIR);

        let first = match attempt(&state) {
            LockAttempt::Acquired(lock) => lock,
            LockAttempt::Busy(pid) => panic!("first run must get the lock, not busy ({pid})"),
        };
        assert_eq!(
            std::fs::read_to_string(state.join(PID_LOCK_FILE))
                .unwrap()
                .trim(),
            std::process::id().to_string()
        );
        assert!(!state.join(LOCK_FILE).exists(), "probe file removed");
        assert!(state.join(".gitignore").exists(), "state dir is ignored");
        match attempt(&state) {
            LockAttempt::Busy(pid) => assert_eq!(pid, std::process::id().to_string()),
            LockAttempt::Acquired(_) => panic!("two holders of one lock"),
        }
        drop(first);
        assert!(!state.exists(), "release leaves nothing behind");

        // A pid file whose process is gone is taken over.
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join(PID_LOCK_FILE), "999999999\n").unwrap();
        match attempt(&state) {
            LockAttempt::Acquired(lock) => drop(lock),
            LockAttempt::Busy(pid) => panic!("stale pid {pid} must be taken over"),
        }
        assert!(!state.exists());

        // `recover` refuses a live one and `recover --force` clears it, as before.
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join(PID_LOCK_FILE),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        let err = recover_explicit(tmp.path(), false).unwrap_err().to_string();
        assert!(err.contains("appears to still be running"), "{err}");
        let rep = recover_explicit(tmp.path(), true).unwrap();
        assert!(rep.cleared_lock, "{rep:?}");
        assert!(!state.exists(), "forced recover clears the pid file");
    }

    #[test]
    fn a_permission_error_on_the_lock_file_is_reported_as_such() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(LOCK_FILE);
        let res = open_error(
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            &path,
        );
        if cfg!(windows) {
            // Windows: a file whose deletion is still pending, so another run is letting go.
            assert!(matches!(res, Ok(LockAttempt::Busy(_))));
        } else {
            let err = format!("{:#}", res.err().expect("must be an error"));
            assert!(err.contains("create .brakecheck/lock"), "{err}");
            assert!(err.to_lowercase().contains("permission denied"), "{err}");
            assert!(!err.contains("another brakecheck process"), "{err}");
        }
        // Other errors are reported everywhere.
        let err = open_error(std::io::Error::other("disk on fire"), &path)
            .err()
            .expect("must be an error");
        assert!(format!("{err:#}").contains("disk on fire"));
    }

    #[test]
    fn idle_cleanup_keeps_a_state_dir_that_holds_either_lock() {
        for name in [LOCK_FILE, PID_LOCK_FILE] {
            let tmp = tempfile::tempdir().unwrap();
            let state = tmp.path().join(STATE_DIR);
            std::fs::create_dir_all(&state).unwrap();
            std::fs::write(state.join(name), "1\n").unwrap();
            cleanup_state_dir_if_idle(&state);
            assert!(state.join(name).exists(), "{name} kept");
        }
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join(STATE_DIR);
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join(".gitignore"), "*\n").unwrap();
        cleanup_state_dir_if_idle(&state);
        assert!(!state.exists(), "an idle state dir is removed");
    }
}
