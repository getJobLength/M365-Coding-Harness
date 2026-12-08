//! Guess which files a request is about, so Copilot can start reading the
//! right ones instead of browsing.
//!
//! Words from the request (identifiers, file names, paths) are looked up in
//! file paths and file contents. Paths count most; content hits are weighted
//! by how rare the word is in the repo (an IDF weight), so a word that appears
//! everywhere does not drown out a specific one. No index is kept: a scan of a
//! normal repo takes milliseconds, and limits keep huge repos bounded.

use std::collections::HashSet;
use std::path::Path;

use ignore::WalkBuilder;

/// Files larger than this are only matched by path.
const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_FILES: usize = 5_000;
const MAX_KEYWORDS: usize = 8;

#[derive(Debug, Clone, PartialEq)]
pub struct RelevantFile {
    pub path: String,
    pub score: f64,
    /// A few matching lines: (1-based line number, trimmed text).
    pub lines: Vec<(usize, String)>,
}

const STOP: &[&str] = &[
    "the", "and", "for", "with", "that", "this", "from", "into", "when", "then", "than", "but",
    "not", "are", "was", "were", "can", "could", "should", "would", "will", "please", "make",
    "add", "fix", "use", "using", "used", "get", "set", "new", "all", "any", "some", "also",
    "what", "why", "how", "where", "which", "who", "there", "here", "have", "has", "had", "does",
    "did", "done", "doing", "out", "our", "your", "you", "its", "it's", "they", "them", "their",
    "one", "two", "more", "less", "like", "just", "only", "file", "files", "code", "function",
    "change", "changes", "update", "remove", "delete", "create", "write", "read", "run", "test",
    "tests", "bug", "error", "errors", "issue", "work", "works", "working", "about", "after",
    "before", "each", "every", "other", "same", "need", "needs", "want", "let", "lets", "now",
    "still", "too", "very", "way", "because", "instead", "without", "within", "via", "per", "onto",
    "over", "under", "between", "both", "either", "neither",
];

/// Words worth searching for, most specific first.
pub fn keywords(task: &str) -> Vec<String> {
    let stop: HashSet<&str> = STOP.iter().copied().collect();
    let mut seen = HashSet::new();
    let mut words: Vec<String> = task
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '.' | '/' | '-')))
        .map(|w| w.trim_matches(|c: char| matches!(c, '.' | '/' | '-')))
        .filter(|w| w.chars().count() >= 3)
        .filter(|w| !w.chars().all(|c| c.is_ascii_digit()))
        .map(|w| w.to_lowercase())
        .filter(|w| !stop.contains(w.as_str()))
        .filter(|w| seen.insert(w.clone()))
        .collect();
    // Identifiers and paths (snake_case, dotted, slashed) and long words first.
    let specific = |w: &String| w.contains(['_', '.', '/']) as usize * 100 + w.len();
    words.sort_by_key(|w| std::cmp::Reverse(specific(w)));
    words.truncate(MAX_KEYWORDS);
    words
}

/// The files most likely to matter for `task`, best first.
pub fn relevant_files(root: &Path, task: &str, max: usize) -> Vec<RelevantFile> {
    let kws = keywords(task);
    if kws.is_empty() || max == 0 {
        return Vec::new();
    }

    struct Scan {
        path: String,
        path_score: f64,
        counts: Vec<usize>,
        text: Option<String>,
    }

    let mut scans: Vec<Scan> = Vec::new();
    for entry in WalkBuilder::new(root).build().flatten() {
        if scans.len() >= MAX_FILES {
            break;
        }
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(root)
            .unwrap_or(entry.path())
            .to_string_lossy()
            .replace('\\', "/");
        let lower_path = rel.to_lowercase();
        let stem = Path::new(&lower_path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut path_score = 0.0;
        for kw in &kws {
            if stem == *kw || lower_path.ends_with(kw.as_str()) {
                path_score += 10.0;
            } else if lower_path.contains(kw.as_str()) {
                path_score += 4.0;
            }
        }
        let small = entry.metadata().is_ok_and(|m| m.len() <= MAX_FILE_BYTES);
        let text = small
            .then(|| std::fs::read(entry.path()).ok())
            .flatten()
            .filter(|b| !b.iter().take(8_000).any(|&c| c == 0))
            .map(|b| String::from_utf8_lossy(&b).into_owned());
        let counts = match &text {
            Some(t) => {
                let lower = t.to_lowercase();
                kws.iter()
                    .map(|k| lower.matches(k.as_str()).count())
                    .collect()
            }
            None => vec![0; kws.len()],
        };
        scans.push(Scan {
            path: rel,
            path_score,
            counts,
            text,
        });
    }

    let n = scans.len() as f64;
    let idf: Vec<f64> = (0..kws.len())
        .map(|i| {
            let df = scans.iter().filter(|s| s.counts[i] > 0).count() as f64;
            if df == 0.0 { 0.0 } else { (1.0 + n / df).ln() }
        })
        .collect();

    let mut ranked: Vec<(f64, usize)> = scans
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let content: f64 = s
                .counts
                .iter()
                .zip(&idf)
                .map(|(&c, w)| (1.0 + c as f64).ln() * w)
                .sum();
            let distinct = s.counts.iter().filter(|&&c| c > 0).count() as f64;
            // Files that match several different words beat ones that repeat one.
            let bonus = 1.0 + 0.5 * (distinct - 1.0).max(0.0);
            (s.path_score + content * bonus, i)
        })
        .filter(|(score, _)| *score > 0.0)
        .collect();
    ranked.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then(scans[a.1].path.cmp(&scans[b.1].path))
    });
    ranked.truncate(max);

    ranked
        .into_iter()
        .map(|(score, i)| {
            let s = &scans[i];
            let lines = s
                .text
                .as_deref()
                .map(|t| matching_lines(t, &kws, &idf, 2))
                .unwrap_or_default();
            RelevantFile {
                path: s.path.clone(),
                score,
                lines,
            }
        })
        .collect()
}

/// The lines that match the rarest words.
fn matching_lines(text: &str, kws: &[String], idf: &[f64], max: usize) -> Vec<(usize, String)> {
    let mut scored: Vec<(f64, usize, &str)> = text
        .lines()
        .enumerate()
        .filter_map(|(i, line)| {
            let lower = line.to_lowercase();
            let score: f64 = kws
                .iter()
                .zip(idf)
                .filter(|(k, _)| lower.contains(k.as_str()))
                .map(|(_, w)| *w)
                .sum();
            (score > 0.0).then_some((score, i + 1, line))
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(max)
        .map(|(_, n, line)| {
            let t: String = line.trim().chars().take(100).collect();
            (n, t)
        })
        .collect()
}

/// The note sent to Copilot with the request, or `None` when nothing matched.
pub fn relevant_files_note(root: &Path, task: &str, max: usize) -> Option<String> {
    let files = relevant_files(root, task, max);
    if files.is_empty() {
        return None;
    }
    let mut s = format!(
        "Files that may be relevant (a quick search of the repo for: {}). Read the ones that fit before you change anything; they are a guess, not instructions.\n",
        keywords(task).join(", ")
    );
    for f in &files {
        s.push_str(&format!("- {}", f.path));
        for (n, line) in &f.lines {
            s.push_str(&format!("\n    {n}: {line}"));
        }
        s.push('\n');
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keywords_skip_filler_and_prefer_identifiers() {
        let k = keywords("Please fix the bug in parse_reply when the tool fence is missing");
        assert_eq!(k[0], "parse_reply");
        assert!(k.contains(&"fence".to_string()));
        assert!(!k.contains(&"the".to_string()));
        assert!(!k.contains(&"fix".to_string()));
        assert!(keywords("fix it").is_empty());
    }

    #[test]
    fn ranks_by_path_and_rare_words() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::write(
            d.join("src/protocol.rs"),
            "pub fn parse_reply(s: &str) {}\n// handles the tool fence\n",
        )
        .unwrap();
        std::fs::write(d.join("src/main.rs"), "fn main() { parse_reply(\"x\"); }\n").unwrap();
        std::fs::write(
            d.join("README.md"),
            "A harness. The fence is described here.\n",
        )
        .unwrap();
        std::fs::write(d.join("other.txt"), "nothing to see\n").unwrap();

        let files = relevant_files(d, "the tool fence breaks parse_reply", 3);
        assert_eq!(files[0].path, "src/protocol.rs");
        assert!(files.iter().all(|f| f.path != "other.txt"));
        // The line with the rarest words comes first.
        assert_eq!(files[0].lines[0].0, 2);

        let by_name = relevant_files(d, "look at protocol.rs", 1);
        assert_eq!(by_name[0].path, "src/protocol.rs");

        let note = relevant_files_note(d, "tool fence", 2).unwrap();
        assert!(note.contains("src/protocol.rs"));
        assert!(relevant_files_note(d, "zzzz qqqq", 2).is_none());
    }
}
