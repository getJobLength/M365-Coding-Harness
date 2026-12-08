//! Saved conversations: one JSON file per session in the data folder, so a
//! session can be picked up again with `--continue`, `--resume` or `/resume`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use harness_core::{Agent, Entry, EntryRole, Transcript};
use serde::{Deserialize, Serialize};

use crate::models::ModelControl;

const VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedSession {
    pub version: u32,
    pub id: String,
    /// Repository the session worked in.
    pub root: Option<PathBuf>,
    pub model: Option<String>,
    pub title: String,
    /// Unix seconds.
    pub created: u64,
    pub updated: u64,
    pub transcript: Transcript,
}

impl SavedSession {
    pub fn turns(&self) -> usize {
        self.transcript
            .entries
            .iter()
            .filter(|e| e.role == EntryRole::User)
            .count()
    }
}

/// One row in a session list.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionInfo {
    pub id: String,
    pub path: PathBuf,
    pub root: Option<PathBuf>,
    pub title: String,
    pub updated: u64,
    pub turns: usize,
}

/// Writes the running conversation to its session file after every task.
pub struct SessionWriter {
    dir: PathBuf,
    path: PathBuf,
    id: String,
    created: u64,
    root: PathBuf,
    models: ModelControl,
    /// A pre-format `.jsonl` file this session replaces once saved.
    replaces: Option<PathBuf>,
}

impl SessionWriter {
    pub fn new(dir: PathBuf, root: PathBuf, models: ModelControl) -> Self {
        let (id, path) = new_id(&dir);
        Self {
            dir,
            path,
            id,
            created: now(),
            root,
            models,
            replaces: None,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// Start a new file (after `/new`).
    pub fn start_new(&mut self) {
        let (id, path) = new_id(&self.dir);
        self.id = id;
        self.path = path;
        self.created = now();
        self.replaces = None;
    }

    /// Keep writing to a resumed session's file.
    pub fn continue_from(&mut self, info: &SessionInfo, created: u64) {
        self.id = info.id.clone();
        self.path = info.path.with_extension("json");
        self.created = created;
        self.replaces = (info.path != self.path).then(|| info.path.clone());
    }

    pub fn save(&self, agent: &Agent) {
        let transcript = agent.transcript();
        if transcript.entries.is_empty() {
            return;
        }
        let saved = SavedSession {
            version: VERSION,
            id: self.id.clone(),
            root: Some(self.root.clone()),
            model: Some(self.models.current()),
            title: title_of(&transcript.entries),
            created: self.created,
            updated: now(),
            transcript: transcript.clone(),
        };
        let _ = std::fs::create_dir_all(&self.dir);
        if let Ok(json) = serde_json::to_string(&saved) {
            // Write then rename, so a crash never leaves half a file.
            let tmp = self.path.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &self.path);
                if let Some(old) = &self.replaces {
                    let _ = std::fs::remove_file(old);
                }
            }
        }
    }
}

fn now() -> u64 {
    harness_substrate::creds::now_secs()
}

fn new_id(dir: &Path) -> (String, PathBuf) {
    let short = uuid::Uuid::new_v4().simple().to_string();
    let id = format!("{}-{}", now(), &short[..4]);
    let path = dir.join(format!("{id}.json"));
    (id, path)
}

/// First line of the first message, shortened.
fn title_of(entries: &[Entry]) -> String {
    let first = entries
        .iter()
        .find(|e| e.role == EntryRole::User)
        .map(|e| e.content.as_str())
        .unwrap_or("");
    let line = first.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let mut t: String = line.trim().chars().take(70).collect();
    if line.trim().chars().count() > 70 {
        t.push('…');
    }
    t
}

/// Read a session file. Files from before this format (`.jsonl`, one
/// transcript entry per line) load too, without repo or model.
pub fn load(path: &Path) -> Result<SavedSession> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    if path.extension().is_some_and(|e| e == "jsonl") {
        let entries: Vec<Entry> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        let step = entries.iter().map(|e| e.step).max().unwrap_or(0);
        let id = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let created = id.parse().unwrap_or(0);
        let updated = std::fs::metadata(path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(created);
        return Ok(SavedSession {
            version: 0,
            id,
            root: None,
            model: None,
            title: title_of(&entries),
            created,
            updated,
            transcript: Transcript {
                entries,
                notes: Vec::new(),
                step,
            },
        });
    }
    let s: SavedSession = serde_json::from_str(&text)
        .with_context(|| format!("{} is not a saved session", path.display()))?;
    Ok(s)
}

/// Sessions in `dir`, newest first. With `root`, only sessions from that
/// repository (old sessions without a repo are left out).
pub fn list(dir: &Path, root: Option<&Path>) -> Vec<SessionInfo> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<SessionInfo> = read
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json" || e == "jsonl"))
        .filter_map(|p| {
            let s = load(&p).ok()?;
            if s.transcript.entries.is_empty() {
                return None;
            }
            if let Some(r) = root
                && s.root.as_deref() != Some(r)
            {
                return None;
            }
            Some(SessionInfo {
                turns: s.turns(),
                id: s.id,
                path: p,
                root: s.root,
                title: s.title,
                updated: s.updated,
            })
        })
        .collect();
    out.sort_by(|a, b| b.updated.cmp(&a.updated).then(b.id.cmp(&a.id)));
    out
}

/// `last` (or empty) is the newest session in this repo; otherwise a session
/// id or the start of one, from any repo.
pub fn find(dir: &Path, root: &Path, query: &str) -> Result<SessionInfo> {
    let query = query.trim();
    if query.is_empty() || query == "last" {
        return list(dir, Some(root))
            .into_iter()
            .next()
            .context("no saved session for this repository yet");
    }
    let matches: Vec<SessionInfo> = list(dir, None)
        .into_iter()
        .filter(|s| s.id.starts_with(query))
        .collect();
    match matches.len() {
        0 => bail!("no saved session `{query}`; `m365-coding-harness sessions` lists them"),
        1 => Ok(matches.into_iter().next().unwrap()),
        n => bail!("`{query}` matches {n} sessions; give more of the id"),
    }
}

/// "5 min ago", "3 h ago", "2 days ago".
pub fn ago(secs: u64) -> String {
    let d = now().saturating_sub(secs);
    match d {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", d / 60),
        3600..86400 => format!("{} h ago", d / 3600),
        _ => format!("{} days ago", d / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(role: EntryRole, content: &str) -> Entry {
        Entry {
            role,
            content: content.into(),
            step: 1,
            stub: None,
            compacted: false,
        }
    }

    fn write(dir: &Path, id: &str, root: &str, updated: u64) {
        let s = SavedSession {
            version: VERSION,
            id: id.into(),
            root: Some(PathBuf::from(root)),
            model: Some("default".into()),
            title: format!("task {id}"),
            created: updated,
            updated,
            transcript: Transcript {
                entries: vec![
                    entry(EntryRole::User, "hi"),
                    entry(EntryRole::Assistant, "hello"),
                ],
                notes: vec![],
                step: 1,
            },
        };
        std::fs::write(
            dir.join(format!("{id}.json")),
            serde_json::to_string(&s).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn lists_and_finds_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        write(d, "100-aaaa", "/repo/a", 100);
        write(d, "200-bbbb", "/repo/a", 200);
        write(d, "300-cccc", "/repo/b", 300);
        // A pre-format session file, one entry per line.
        std::fs::write(
            d.join("50.jsonl"),
            serde_json::to_string(&entry(EntryRole::User, "old task\nmore")).unwrap() + "\n",
        )
        .unwrap();

        let all = list(d, None);
        assert_eq!(all.len(), 4);
        // The old file counts as updated when it was last written (now).
        assert_eq!(all[0].id, "50");
        assert_eq!(all[1].id, "300-cccc");
        let a = list(d, Some(Path::new("/repo/a")));
        assert_eq!(
            a.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["200-bbbb", "100-aaaa"]
        );

        assert_eq!(
            find(d, Path::new("/repo/a"), "last").unwrap().id,
            "200-bbbb"
        );
        assert_eq!(find(d, Path::new("/repo/a"), "300").unwrap().id, "300-cccc");
        assert!(find(d, Path::new("/repo/c"), "").is_err());
        assert!(find(d, Path::new("/repo/a"), "nope").is_err());

        let old = find(d, Path::new("/x"), "50").unwrap();
        let loaded = load(&old.path).unwrap();
        assert_eq!(loaded.title, "old task");
        assert_eq!(loaded.turns(), 1);
    }

    #[test]
    fn titles_are_short_first_lines() {
        let long = "x".repeat(100);
        let t = title_of(&[entry(EntryRole::User, &format!("\n{long}\nrest"))]);
        assert_eq!(t.chars().count(), 71);
        assert!(t.ends_with('…'));
    }
}
