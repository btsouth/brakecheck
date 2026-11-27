use crate::mutant::{LanguageId, Mutant, WrapMode};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const ENV_VAR: &str = "__BC_M";
const STATE_DIR: &str = ".brakecheck";
const JOURNAL_FILE: &str = "journal.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalEntry {
    rel_path: String,
    backup_file: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Journal {
    entries: Vec<JournalEntry>,
}

fn short_hash(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

/// Recover any files left instrumented by a previously hard-killed run (SIGKILL / crash).
pub fn recover_if_needed(repo_dir: &Path) -> Result<usize> {
    let state_dir = repo_dir.join(STATE_DIR);
    let journal_path = state_dir.join(JOURNAL_FILE);
    if !journal_path.exists() {
        return Ok(0);
    }

    let raw = std::fs::read_to_string(&journal_path).context("read brakecheck journal")?;
    let journal: Journal = serde_json::from_str(&raw).context("parse brakecheck journal")?;
    let backups_dir = state_dir.join("backups");

    let mut restored = 0usize;
    for entry in &journal.entries {
        let backup = backups_dir.join(&entry.backup_file);
        let target = repo_dir.join(&entry.rel_path);
        if backup.exists() {
            let bytes = std::fs::read(&backup)
                .with_context(|| format!("read backup {}", backup.display()))?;
            std::fs::write(&target, bytes)
                .with_context(|| format!("restore {}", target.display()))?;
            restored += 1;
        }
    }

    let _ = std::fs::remove_dir_all(&state_dir);
    Ok(restored)
}

/// Drop guard that restores all instrumented files automatically on normal exit, panic, or Ctrl-C.
pub struct SchemataGuard {
    repo_dir: PathBuf,
    restored: Arc<Mutex<bool>>,
}

impl SchemataGuard {
    pub fn restore_now(&self) -> Result<()> {
        let mut done = self.restored.lock().unwrap_or_else(|e| e.into_inner());
        if *done {
            return Ok(());
        }
        recover_if_needed(&self.repo_dir)?;
        *done = true;
        Ok(())
    }
}

impl Drop for SchemataGuard {
    fn drop(&mut self) {
        let _ = self.restore_now();
    }
}

fn line_indent_before(source: &str, byte_pos: usize) -> String {
    let prefix = &source[..byte_pos];
    let line_start = prefix.rfind('\n').map(|i| i + 1).unwrap_or(0);
    source[line_start..byte_pos]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

fn python_insert_import_offset(source: &str) -> usize {
    // Insert `import os as __bc_os\n` after shebang, encoding comments, leading docstring, and __future__ imports.
    let mut offset = 0usize;
    let bytes = source.as_bytes();
    let lines: Vec<&str> = source.split_inclusive('\n').collect();
    let mut idx = 0;

    // Skip shebang and blank/comment lines
    while idx < lines.len() {
        let trimmed = lines[idx].trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            offset += lines[idx].len();
            idx += 1;
        } else {
            break;
        }
    }

    // Skip module docstring if present
    if idx < lines.len() {
        let trimmed = lines[idx].trim_start();
        for quote in ["\"\"\"", "'''"] {
            if let Some(after_open) = trimmed.strip_prefix(quote) {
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

    // Skip `from __future__ import ...` lines
    while idx < lines.len() {
        let trimmed = lines[idx].trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with("from __future__ import")
        {
            offset += lines[idx].len();
            idx += 1;
        } else {
            break;
        }
    }

    offset.min(bytes.len())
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

/// Apply single-pass mutant schemata to one source string. Mutants MUST be non-overlapping.
pub fn instrument_source(
    rel_path: &str,
    lang: LanguageId,
    source: &str,
    mutants: &[Mutant],
) -> String {
    if mutants.is_empty() {
        return source.to_string();
    }

    let mut sorted: Vec<&Mutant> = mutants.iter().collect();
    sorted.sort_by_key(|a| std::cmp::Reverse(a.start_byte));

    let go_helper = format!("__bcMut_{}", short_hash(rel_path));
    let mut out = source.to_string();

    for m in sorted {
        let orig = &out[m.start_byte..m.end_byte];
        let wrapped = match lang {
            LanguageId::TypeScript | LanguageId::Tsx | LanguageId::JavaScript | LanguageId::Jsx => {
                match m.wrap_mode {
                    WrapMode::StmtSkip => {
                        format!(
                            "if (globalThis.process?.env?.{ENV_VAR} !== \"{}\") {{ {orig} }}",
                            m.id
                        )
                    }
                    WrapMode::Expr => {
                        format!(
                            "(globalThis.process?.env?.{ENV_VAR} === \"{}\" ? ({}) : ({orig}))",
                            m.id, m.replacement
                        )
                    }
                    WrapMode::StmtReplace => {
                        format!(
                            "if (globalThis.process?.env?.{ENV_VAR} === \"{}\") {{ {} }} else {{ {orig} }}",
                            m.id, m.replacement
                        )
                    }
                }
            }
            LanguageId::Python => match m.wrap_mode {
                WrapMode::StmtSkip => {
                    let indent = line_indent_before(&out, m.start_byte);
                    let mut lines_iter = orig.lines();
                    let first = lines_iter.next().unwrap_or("");
                    let mut body = format!("{indent}    {first}");
                    for ln in lines_iter {
                        body.push('\n');
                        if !ln.trim().is_empty() {
                            body.push_str("    ");
                            body.push_str(ln);
                        }
                    }
                    format!(
                        "if __bc_os.environ.get(\"{ENV_VAR}\") != \"{}\":\n{body}",
                        m.id
                    )
                }
                WrapMode::Expr => {
                    format!(
                        "(({}) if __bc_os.environ.get(\"{ENV_VAR}\") == \"{}\" else ({orig}))",
                        m.replacement, m.id
                    )
                }
                WrapMode::StmtReplace => {
                    let indent = line_indent_before(&out, m.start_byte);
                    format!(
                        "if __bc_os.environ.get(\"{ENV_VAR}\") == \"{}\":\n{indent}    {}\n{indent}else:\n{indent}    {orig}",
                        m.id, m.replacement
                    )
                }
            },
            LanguageId::Go => match m.wrap_mode {
                WrapMode::StmtSkip => {
                    format!("if !{go_helper}(\"{}\") {{ {orig} }}", m.id)
                }
                WrapMode::Expr => {
                    // Go has no ternary; all Go Expr mutants are strictly bool-typed!
                    format!(
                        "(({go_helper}(\"{}\") && ({})) || (!{go_helper}(\"{}\") && ({orig})))",
                        m.id, m.replacement, m.id
                    )
                }
                WrapMode::StmtReplace => {
                    format!(
                        "if {go_helper}(\"{}\") {{ {} }} else {{ {orig} }}",
                        m.id, m.replacement
                    )
                }
            },
            LanguageId::Rust => match m.wrap_mode {
                WrapMode::StmtSkip => {
                    format!(
                        "if std::env::var_os(\"{ENV_VAR}\").as_deref() != Some(std::ffi::OsStr::new(\"{}\")) {{ {orig} }}",
                        m.id
                    )
                }
                WrapMode::Expr => {
                    format!(
                        "(if std::env::var_os(\"{ENV_VAR}\").as_deref() == Some(std::ffi::OsStr::new(\"{}\")) {{ {} }} else {{ {orig} }})",
                        m.id, m.replacement
                    )
                }
                WrapMode::StmtReplace => {
                    format!(
                        "if std::env::var_os(\"{ENV_VAR}\").as_deref() == Some(std::ffi::OsStr::new(\"{}\")) {{ {} }} else {{ {orig} }}",
                        m.id, m.replacement
                    )
                }
            },
        };
        out.replace_range(m.start_byte..m.end_byte, &wrapped);
    }

    match lang {
        LanguageId::Python => {
            let pos = python_insert_import_offset(&out);
            out.insert_str(pos, "import os as __bc_os\n");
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

/// Backup originals to `.brakecheck/backups/`, write journal, install Ctrl-C handler,
/// and apply mutant schemata in-place. Returns a Drop guard that restores originals.
pub fn apply_in_place(repo_dir: &Path, mutants: &[Mutant]) -> Result<SchemataGuard> {
    // First auto-recover if a previous run died hard
    let _ = recover_if_needed(repo_dir);

    let mut by_file: BTreeMap<String, (LanguageId, Vec<Mutant>)> = BTreeMap::new();
    for m in mutants {
        by_file
            .entry(m.file.clone())
            .or_insert_with(|| (m.language, Vec::new()))
            .1
            .push(m.clone());
    }

    let state_dir = repo_dir.join(STATE_DIR);
    let backups_dir = state_dir.join("backups");
    std::fs::create_dir_all(&backups_dir).context("create .brakecheck/backups")?;

    let mut journal_entries = Vec::new();
    let mut instrumented_contents: Vec<(PathBuf, String)> = Vec::new();

    for (rel_path, (lang, list)) in &by_file {
        let full = repo_dir.join(rel_path);
        let original_bytes =
            std::fs::read(&full).with_context(|| format!("read {}", full.display()))?;
        let original_str = String::from_utf8(original_bytes.clone())
            .with_context(|| format!("non-UTF8 file {}", full.display()))?;

        let backup_name = format!("{}.bak", short_hash(rel_path));
        std::fs::write(backups_dir.join(&backup_name), &original_bytes)
            .with_context(|| format!("write backup for {rel_path}"))?;

        journal_entries.push(JournalEntry {
            rel_path: rel_path.clone(),
            backup_file: backup_name,
        });

        let instrumented = instrument_source(rel_path, *lang, &original_str, list);
        instrumented_contents.push((full, instrumented));
    }

    // Write journal BEFORE modifying any source file
    let journal = Journal {
        entries: journal_entries,
    };
    let journal_json = serde_json::to_string_pretty(&journal)?;
    std::fs::write(state_dir.join(JOURNAL_FILE), journal_json).context("write journal.json")?;

    let restored = Arc::new(Mutex::new(false));
    let guard = SchemataGuard {
        repo_dir: repo_dir.to_path_buf(),
        restored: Arc::clone(&restored),
    };

    // Best-effort Ctrl-C handler (only first registration per process succeeds)
    let repo_for_sig = repo_dir.to_path_buf();
    let restored_for_sig = Arc::clone(&restored);
    let _ = ctrlc::set_handler(move || {
        let mut done = restored_for_sig.lock().unwrap_or_else(|e| e.into_inner());
        if !*done {
            let _ = recover_if_needed(&repo_for_sig);
            *done = true;
        }
        std::process::exit(130);
    });

    // Write instrumented files
    for (full, content) in instrumented_contents {
        std::fs::write(&full, content)
            .with_context(|| format!("write instrumented {}", full.display()))?;
    }

    Ok(guard)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mutant::{Impact, MutantKind};

    #[test]
    fn python_stmt_skip_preserves_indentation() {
        let src = "def f(x):\n    if not x:\n        raise ValueError('bad')\n    return x\n";
        let start = src.find("if not x:").unwrap();
        let end = src.find("\n    return x").unwrap();
        let m = Mutant {
            id: 1,
            file: "a.py".into(),
            language: LanguageId::Python,
            line: 2,
            column: 5,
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
        assert!(inst.contains("import os as __bc_os\n"));
        assert!(inst.contains("    if __bc_os.environ.get(\"__BC_M\") != \"1\":\n        if not x:\n            raise ValueError('bad')"));
    }
}
