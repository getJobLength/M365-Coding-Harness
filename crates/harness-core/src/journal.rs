//! Remembers what files looked like before the agent changed them, so a turn
//! can be undone and the whole session's changes shown as one diff.
//!
//! Only writes made through the edit tools are recorded. Changes made by
//! shell commands are not, and `undo` says so.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// File content, or `None` when the file did not exist.
pub type Snapshot = Option<Vec<u8>>;

#[derive(Debug, Default)]
struct Turn {
    label: String,
    /// Content before this turn first touched the file.
    before: BTreeMap<PathBuf, Snapshot>,
    /// Content right after the agent's last write in this turn.
    after: BTreeMap<PathBuf, Snapshot>,
}

#[derive(Debug, Default)]
pub struct FileJournal {
    turns: Mutex<Vec<Turn>>,
    /// Content before the session first touched each file.
    original: Mutex<BTreeMap<PathBuf, Snapshot>>,
}

#[derive(Debug, Default, PartialEq)]
pub struct UndoReport {
    /// What the undone turn was asked to do.
    pub label: String,
    pub restored: Vec<PathBuf>,
    /// Files changed again after the agent wrote them; left alone.
    pub skipped: Vec<PathBuf>,
}

fn read(path: &Path) -> Snapshot {
    std::fs::read(path).ok()
}

impl FileJournal {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a turn (one user request).
    pub fn begin_turn(&self, label: &str) {
        let mut turns = self.turns.lock().unwrap();
        // Turns that changed nothing are not worth keeping.
        if turns.last().is_some_and(|t| t.before.is_empty()) {
            turns.pop();
        }
        turns.push(Turn {
            label: label.to_string(),
            ..Turn::default()
        });
    }

    /// Call before writing `path`.
    pub fn before_write(&self, path: &Path) {
        let snap = read(path);
        self.original
            .lock()
            .unwrap()
            .entry(path.to_path_buf())
            .or_insert_with(|| snap.clone());
        let mut turns = self.turns.lock().unwrap();
        if turns.is_empty() {
            turns.push(Turn::default());
        }
        let turn = turns.last_mut().unwrap();
        turn.before.entry(path.to_path_buf()).or_insert(snap);
    }

    /// Call after writing `path`.
    pub fn after_write(&self, path: &Path) {
        let snap = read(path);
        if let Some(turn) = self.turns.lock().unwrap().last_mut() {
            turn.after.insert(path.to_path_buf(), snap);
        }
    }

    /// Turns that changed files and can still be undone.
    pub fn undoable(&self) -> usize {
        self.turns
            .lock()
            .unwrap()
            .iter()
            .filter(|t| !t.before.is_empty())
            .count()
    }

    /// Put back the files the last turn with changes wrote. A file that was
    /// changed again since (by you or a command) is left as it is.
    pub fn undo_last(&self) -> Option<UndoReport> {
        let mut turns = self.turns.lock().unwrap();
        while turns.last().is_some_and(|t| t.before.is_empty()) {
            turns.pop();
        }
        let turn = turns.pop()?;
        let mut report = UndoReport {
            label: turn.label,
            ..UndoReport::default()
        };
        for (path, before) in turn.before {
            let expected = turn.after.get(&path).cloned().flatten();
            if read(&path) != expected {
                report.skipped.push(path);
                continue;
            }
            let ok = match &before {
                Some(bytes) => std::fs::write(&path, bytes).is_ok(),
                None => std::fs::remove_file(&path).is_ok(),
            };
            if ok {
                report.restored.push(path);
            } else {
                report.skipped.push(path);
            }
        }
        // Undoing every change to a file makes it untouched again.
        let mut original = self.original.lock().unwrap();
        for p in &report.restored {
            if original.get(p).cloned().flatten() == read(p) {
                original.remove(p);
            }
        }
        Some(report)
    }

    /// Every file the session changed, with its content before the session.
    pub fn session_changes(&self) -> Vec<(PathBuf, Snapshot)> {
        self.original
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, before)| read(p) != **before)
            .map(|(p, b)| (p.clone(), b.clone()))
            .collect()
    }

    pub fn clear(&self) {
        self.turns.lock().unwrap().clear();
        self.original.lock().unwrap().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(j: &FileJournal, p: &Path, s: &str) {
        j.before_write(p);
        std::fs::write(p, s).unwrap();
        j.after_write(p);
    }

    #[test]
    fn undo_restores_the_last_turn_only() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        std::fs::write(&a, "a0").unwrap();
        let j = FileJournal::new();

        j.begin_turn("first");
        write(&j, &a, "a1");
        j.begin_turn("nothing changed");
        j.begin_turn("second");
        write(&j, &a, "a2");
        write(&j, &a, "a3");
        write(&j, &b, "new");
        assert_eq!(j.undoable(), 2);
        assert_eq!(j.session_changes().len(), 2);

        let r = j.undo_last().unwrap();
        assert_eq!(r.label, "second");
        assert_eq!(r.restored.len(), 2);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a1");
        assert!(!b.exists(), "a file the turn created is removed");

        let r = j.undo_last().unwrap();
        assert_eq!(r.label, "first");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a0");
        assert!(j.undo_last().is_none());
        assert!(j.session_changes().is_empty());
    }

    #[test]
    fn undo_leaves_files_changed_since() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        std::fs::write(&a, "a0").unwrap();
        let j = FileJournal::new();
        j.begin_turn("t");
        write(&j, &a, "a1");
        std::fs::write(&a, "edited by hand").unwrap();
        let r = j.undo_last().unwrap();
        assert_eq!(r.skipped, vec![a.clone()]);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "edited by hand");
    }
}
