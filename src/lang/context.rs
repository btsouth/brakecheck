//! Read-only view of the files around an audited file.
//!
//! A few audit rules need to look at other files: a Go helper-process test is relaunched from a
//! sibling `_test.go` file, and a Rust test can call an asserting helper from a `mod name;` file.
//! The audit functions get one file's text, so this context gives them read access to the tree
//! that text came from. Everything derived from other files is computed once per key (a directory
//! or a module file) and shared, so the cost of an audit stays linear in the size of the files
//! read, however many files of the same directory are audited.
//!
//! On disk, nothing outside the root is reached: every path read or listed is resolved with
//! symlinks followed, and refused unless its real path is under the root's real path.

use crate::git::DiffSnapshot;
use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

enum Tree {
    /// No other files are visible (single-file callers and most unit tests).
    None,
    /// Files under this root, addressed by `/`-separated paths relative to it. The second path is
    /// the root's real path (`None` when it cannot be resolved: nothing is visible).
    Disk(PathBuf, Option<PathBuf>),
    /// The same Git index or commit that supplied the diff's changed lines.
    Git(PathBuf, DiffSnapshot),
    /// In-memory files keyed by relative path (tests).
    Memory(BTreeMap<String, String>),
}

type Derived = Arc<OnceLock<Arc<dyn Any + Send + Sync>>>;

pub struct AuditContext {
    tree: Tree,
    derived: Mutex<HashMap<(&'static str, String), Derived>>,
    reads: AtomicUsize,
}

impl AuditContext {
    /// A context that sees no other files: every cross-file rule finds nothing.
    pub fn none() -> Self {
        Self::with_tree(Tree::None)
    }

    /// A context over the working tree at `root` (the directory audited paths are relative to).
    pub fn on_disk(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let real = std::fs::canonicalize(&root).ok();
        Self::with_tree(Tree::Disk(root, real))
    }

    pub(crate) fn for_diff(root: &Path, snapshot: &DiffSnapshot) -> Self {
        match snapshot {
            DiffSnapshot::Worktree => Self::on_disk(root),
            _ => Self::with_tree(Tree::Git(root.to_path_buf(), snapshot.clone())),
        }
    }

    /// A context over in-memory files, keyed by relative path.
    pub fn in_memory<K: Into<String>, V: Into<String>>(
        files: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        Self::with_tree(Tree::Memory(
            files
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        ))
    }

    fn with_tree(tree: Tree) -> Self {
        Self {
            tree,
            derived: Mutex::new(HashMap::new()),
            reads: AtomicUsize::new(0),
        }
    }

    /// Text of the file at `rel` (a `/`-separated path relative to the tree), if it exists.
    pub fn read(&self, rel: &str) -> Option<String> {
        if rel.split('/').any(|seg| seg == ".." || seg.is_empty()) {
            return None;
        }
        let text = match &self.tree {
            Tree::None => None,
            Tree::Disk(root, real) => {
                within(&root.join(rel), real).and_then(|p| std::fs::read_to_string(p).ok())
            }
            Tree::Git(root, snapshot) => snapshot.read(root, rel),
            Tree::Memory(files) => files.get(rel).cloned(),
        };
        if text.is_some() {
            self.reads.fetch_add(1, Ordering::Relaxed);
        }
        text
    }

    /// True when a regular file exists at `rel`.
    pub fn exists(&self, rel: &str) -> bool {
        if rel.split('/').any(|seg| seg == ".." || seg.is_empty()) {
            return false;
        }
        match &self.tree {
            Tree::None => false,
            Tree::Disk(root, real) => within(&root.join(rel), real).is_some_and(|p| p.is_file()),
            Tree::Git(root, snapshot) => snapshot.read(root, rel).is_some(),
            Tree::Memory(files) => files.contains_key(rel),
        }
    }

    /// Names (not paths) of the regular files directly in directory `rel_dir` (`""` is the root),
    /// sorted.
    pub fn list_dir(&self, rel_dir: &str) -> Vec<String> {
        if !rel_dir.is_empty() && rel_dir.split('/').any(|seg| seg == ".." || seg.is_empty()) {
            return Vec::new();
        }
        let mut names: Vec<String> = match &self.tree {
            Tree::None => Vec::new(),
            Tree::Disk(root, real) => within(&root.join(rel_dir), real)
                .and_then(|dir| std::fs::read_dir(dir).ok())
                .map(|rd| {
                    rd.flatten()
                        .filter(|e| within(&e.path(), real).is_some_and(|p| p.is_file()))
                        .map(|e| e.file_name().to_string_lossy().to_string())
                        .collect()
                })
                .unwrap_or_default(),
            Tree::Git(root, snapshot) => snapshot.list_dir(root, rel_dir),
            Tree::Memory(files) => {
                let prefix = if rel_dir.is_empty() {
                    String::new()
                } else {
                    format!("{rel_dir}/")
                };
                files
                    .keys()
                    .filter_map(|k| k.strip_prefix(prefix.as_str()))
                    .filter(|rest| !rest.contains('/'))
                    .map(str::to_string)
                    .collect()
            }
        };
        names.sort();
        names
    }

    /// Value derived from other files, computed at most once per `(kind, key)` for the life of
    /// the context, also when several threads ask at the same time.
    pub fn cached<T: Any + Send + Sync>(
        &self,
        kind: &'static str,
        key: &str,
        compute: impl FnOnce() -> T,
    ) -> Arc<T> {
        let cell = {
            let mut map = self.derived.lock().unwrap_or_else(|e| e.into_inner());
            map.entry((kind, key.to_string()))
                .or_insert_with(|| Arc::new(OnceLock::new()))
                .clone()
        };
        let any = cell
            .get_or_init(|| Arc::new(compute()) as Arc<dyn Any + Send + Sync>)
            .clone();
        any.downcast::<T>()
            .unwrap_or_else(|_| panic!("audit context key `{kind}` reused with another type"))
    }

    /// Number of files read so far (for cost tests).
    pub fn files_read(&self) -> usize {
        self.reads.load(Ordering::Relaxed)
    }
}

/// The real path of `path` (symlinks followed) when it is under `root_real`.
fn within(path: &Path, root_real: &Option<PathBuf>) -> Option<PathBuf> {
    let root_real = root_real.as_ref()?;
    std::fs::canonicalize(path)
        .ok()
        .filter(|p| p.starts_with(root_real))
}

/// Directory part of a `/`-separated relative path (`""` for a file at the root).
pub fn parent_dir(rel_path: &str) -> &str {
    rel_path.rsplit_once('/').map(|(d, _)| d).unwrap_or("")
}

/// Join a directory and a name with `/` (no leading `/` for the root).
pub fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_lists_and_computes_each_key_once() {
        let ctx = AuditContext::in_memory([
            ("pkg/a_test.go", "a"),
            ("pkg/b_test.go", "b"),
            ("pkg/sub/c_test.go", "c"),
            ("top.go", "t"),
        ]);
        assert_eq!(ctx.list_dir("pkg"), vec!["a_test.go", "b_test.go"]);
        assert_eq!(ctx.list_dir(""), vec!["top.go"]);
        assert_eq!(ctx.read("pkg/a_test.go").as_deref(), Some("a"));
        assert_eq!(ctx.read("pkg/../top.go"), None);
        assert!(ctx.exists("pkg/sub/c_test.go"));
        assert!(!ctx.exists("pkg/sub"));
        assert_eq!(ctx.files_read(), 1);

        let mut calls = 0;
        for _ in 0..3 {
            let v = ctx.cached("len", "pkg", || {
                calls += 1;
                ctx.list_dir("pkg").len()
            });
            assert_eq!(*v, 2);
        }
        assert_eq!(calls, 1);
        let other = ctx.cached("len", "pkg/sub", || 7usize);
        assert_eq!(*other, 7);
    }

    #[test]
    fn none_sees_nothing_and_disk_reads_the_root() {
        let none = AuditContext::none();
        assert_eq!(none.read("a.go"), None);
        assert!(none.list_dir("").is_empty());

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("p")).unwrap();
        std::fs::write(dir.path().join("p/x_test.go"), "package p").unwrap();
        std::fs::create_dir_all(dir.path().join("p/nested")).unwrap();
        for name in ["d_test.go", "a_test.go", "c_test.go", "b_test.go"] {
            std::fs::write(dir.path().join("p/nested").join(name), "package nested").unwrap();
        }
        std::fs::write(dir.path().join("outside.go"), "package outside").unwrap();
        let disk = AuditContext::on_disk(dir.path());
        assert_eq!(disk.list_dir("p"), vec!["x_test.go"]);
        assert_eq!(
            disk.list_dir("p/nested"),
            vec!["a_test.go", "b_test.go", "c_test.go", "d_test.go"]
        );
        // Paths that leave or skip through the tree are refused.
        assert_eq!(disk.read("p/../outside.go"), None);
        assert!(!disk.exists("p/../outside.go"));
        assert!(disk.list_dir("p/nested/..").is_empty());
        assert!(disk.list_dir("p//nested").is_empty());
        assert_eq!(disk.read("p//x_test.go"), None);
        assert_eq!(disk.read("p/x_test.go").as_deref(), Some("package p"));
        assert!(disk.exists("p/x_test.go"));
        assert_eq!(parent_dir("p/x_test.go"), "p");
        assert_eq!(parent_dir("x.go"), "");
        assert_eq!(join("", "x.go"), "x.go");
        assert_eq!(join("p", "x.go"), "p/x.go");
    }

    #[cfg(unix)]
    #[test]
    fn disk_refuses_symlinks_that_leave_the_root() {
        use std::os::unix::fs::symlink;
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.rs"), "outside").unwrap();
        std::fs::create_dir_all(outside.path().join("dir")).unwrap();
        std::fs::write(outside.path().join("dir/a_test.go"), "outside").unwrap();

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tree");
        std::fs::create_dir_all(root.join("p")).unwrap();
        std::fs::write(root.join("p/real.rs"), "inside").unwrap();
        symlink(outside.path().join("secret.rs"), root.join("p/linked.rs")).unwrap();
        symlink(outside.path().join("dir"), root.join("linkdir")).unwrap();
        symlink(root.join("p/real.rs"), root.join("p/alias.rs")).unwrap();

        let disk = AuditContext::on_disk(&root);
        assert_eq!(disk.read("p/linked.rs"), None);
        assert!(!disk.exists("p/linked.rs"));
        assert_eq!(disk.read("linkdir/a_test.go"), None);
        assert!(!disk.exists("linkdir/a_test.go"));
        assert!(disk.list_dir("linkdir").is_empty());
        // A link that stays inside the tree is still read.
        assert_eq!(disk.read("p/alias.rs").as_deref(), Some("inside"));
        assert_eq!(disk.list_dir("p"), vec!["alias.rs", "real.rs"]);

        // A root reached through a symlink is resolved first, so its own files are visible.
        let linked_root = dir.path().join("root-link");
        symlink(&root, &linked_root).unwrap();
        let via_link = AuditContext::on_disk(&linked_root);
        assert_eq!(via_link.read("p/real.rs").as_deref(), Some("inside"));
        assert_eq!(via_link.read("p/linked.rs"), None);
    }
}
