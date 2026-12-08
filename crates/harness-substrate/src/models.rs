//! Model selection.
//!
//! The Copilot web app's model picker (Auto, Quick response, Think deeper,
//! GPT, Claude, …) changes over time and per tenant, and how a choice shows
//! up in the ChatHub request is undocumented. So models are *learned* from
//! the browser: pick a model in Copilot, send a message, and the userscript
//! hands the harness that request (with your text removed). The fields that
//! differ between learned models are what select the model; only those are
//! applied to the harness's own minimal request.
//!
//! Profiles can also be written by hand in config as a JSON patch.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Keys that change on every request and never pick a model.
const VOLATILE_KEYS: &[&str] = &[
    "text",
    "conversationId",
    "conversationSignature",
    "traceId",
    "requestId",
    "clientRequestId",
    "messageId",
    "timestamp",
    "createdAt",
    "isStartOfSession",
    "previousMessages",
    "participant",
    "sessionId",
    "invocationId",
    "spokenText",
];

static VOLATILE_VALUE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)^(
            [0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}   # uuid
          | [0-9a-f]{32,}                                                    # long hex
          | \d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}.*                            # timestamp
        )$",
    )
    .unwrap()
});

/// Remove the user's text, ids and timestamps from a captured invocation's
/// first argument. Accepts the whole SignalR invocation or just the argument.
pub fn sanitize(captured: &Value) -> Option<Map<String, Value>> {
    if let Some(inv) = find_invocation(captured) {
        return sanitize(&inv);
    }
    let arg = captured.pointer("/arguments/0").unwrap_or(captured);
    let Value::Object(map) = arg else { return None };
    Some(clean_map(map))
}

/// A pasted DevTools frame is text: SignalR records separated by \x1e
/// (DevTools may show it as a visible char). Find the chat invocation.
fn find_invocation(captured: &Value) -> Option<Value> {
    let text = captured.as_str()?;
    // Frames end in a record separator, which copying often drops, so also
    // read frames that follow each other directly (`{...}{...}`).
    text.split(['\u{1e}', '\u{241e}'])
        .flat_map(|r| {
            serde_json::Deserializer::from_str(r.trim())
                .into_iter::<Value>()
                .map_while(Result::ok)
        })
        .find(|v| v.get("type").and_then(Value::as_i64) == Some(4) && v.get("arguments").is_some())
}

/// Parse pasted text (a frame, a record or a JSON argument) into a value
/// that `sanitize` accepts.
pub fn parse_pasted(text: &str) -> Option<Value> {
    let v = Value::String(text.trim().to_string());
    if find_invocation(&v).is_some() {
        return Some(v);
    }
    serde_json::from_str(text.trim()).ok()
}

fn clean_map(map: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in map {
        if VOLATILE_KEYS.iter().any(|vk| vk.eq_ignore_ascii_case(k)) {
            continue;
        }
        match v {
            Value::String(s) if VOLATILE_VALUE.is_match(s) => continue,
            Value::Object(inner) => {
                let cleaned = clean_map(inner);
                if !cleaned.is_empty() {
                    out.insert(k.clone(), Value::Object(cleaned));
                }
            }
            other => {
                out.insert(k.clone(), other.clone());
            }
        }
    }
    out
}

/// For each snapshot, the parts that are not identical across all of them.
/// With fewer than two snapshots nothing can be told apart, so every patch
/// is empty.
pub fn distinguishing(
    snapshots: &BTreeMap<String, Map<String, Value>>,
) -> BTreeMap<String, Map<String, Value>> {
    let all: Vec<&Map<String, Value>> = snapshots.values().collect();
    snapshots
        .iter()
        .map(|(name, snap)| {
            let patch = if all.len() < 2 {
                Map::new()
            } else {
                diff_against(snap, &all)
            };
            (name.clone(), patch)
        })
        .collect()
}

fn diff_against(snap: &Map<String, Value>, all: &[&Map<String, Value>]) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in snap {
        let others: Vec<Option<&Value>> = all.iter().map(|m| m.get(k)).collect();
        if others.iter().all(|o| *o == Some(v)) {
            continue;
        }
        match v {
            Value::Object(inner) if others.iter().all(|o| matches!(o, Some(Value::Object(_)))) => {
                let inners: Vec<&Map<String, Value>> = others
                    .iter()
                    .filter_map(|o| o.and_then(Value::as_object))
                    .collect();
                let d = diff_against(inner, &inners);
                if !d.is_empty() {
                    out.insert(k.clone(), Value::Object(d));
                }
            }
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    out
}

/// Merge `patch` into `target`: objects recursively, everything else replaced.
pub fn deep_merge(target: &mut Map<String, Value>, patch: &Map<String, Value>) {
    for (k, v) in patch {
        match (target.get_mut(k), v) {
            (Some(Value::Object(t)), Value::Object(p)) => deep_merge(t, p),
            _ => {
                target.insert(k.clone(), v.clone());
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LearnedModel {
    /// Sanitized first argument of a captured chat invocation.
    pub snapshot: Map<String, Value>,
    pub learned_at: u64,
}

/// A model written by hand in config.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ManualModel {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub patch: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelChoice {
    pub name: String,
    pub description: String,
    pub patch: Map<String, Value>,
    pub learned: bool,
}

/// Name shown for "send whatever Copilot picks by default".
pub const DEFAULT_MODEL: &str = "default";

/// Learned models, persisted as JSON next to the config.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ModelStore {
    #[serde(default)]
    pub learned: BTreeMap<String, LearnedModel>,
    /// Last model picked with `--model`, `models use` or the picker.
    #[serde(default)]
    pub current: Option<String>,
    /// The web app's latest chat request (sanitized), used as the base of
    /// every request so it carries the fields this tenant expects.
    #[serde(default)]
    pub template: Option<Map<String, Value>>,
    #[serde(skip)]
    path: PathBuf,
}

impl ModelStore {
    pub fn load(path: &Path) -> Self {
        let mut store: ModelStore = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        store.path = path.to_path_buf();
        store
    }

    pub fn save(&self) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&self.path, serde_json::to_string_pretty(self)?)
    }

    /// Store a captured invocation under `name`. Returns the number of fields kept.
    pub fn learn(&mut self, name: &str, captured: &Value) -> Result<usize, String> {
        let name = normalize_name(name)?;
        let snapshot = sanitize(captured).ok_or("the captured request has no chat arguments")?;
        let n = snapshot.len();
        self.learned.insert(
            name,
            LearnedModel {
                snapshot,
                learned_at: crate::creds::now_secs(),
            },
        );
        Ok(n)
    }

    /// Keep a captured invocation as the request template. Returns the
    /// number of fields kept.
    pub fn set_template(&mut self, captured: &Value) -> Result<usize, String> {
        let mut t = sanitize(captured).ok_or("the captured request has no chat arguments")?;
        // Your own participant id may be required; it stays on this machine.
        let parsed = find_invocation(captured).unwrap_or_else(|| captured.clone());
        let arg = parsed.pointer("/arguments/0").unwrap_or(&parsed);
        if let Some(p) = arg.get("participant") {
            t.insert("participant".into(), p.clone());
        }
        let n = t.len();
        self.template = Some(t);
        Ok(n)
    }

    pub fn forget(&mut self, name: &str) -> bool {
        let removed = self.learned.remove(name).is_some();
        if removed && self.current.as_deref() == Some(name) {
            self.current = None;
        }
        removed
    }

    /// Every selectable model, the default first, then learned, then manual.
    pub fn choices(&self, manual: &[ManualModel]) -> Vec<ModelChoice> {
        let mut out = vec![ModelChoice {
            name: DEFAULT_MODEL.into(),
            description: "whatever Copilot picks (no override)".into(),
            patch: Map::new(),
            learned: false,
        }];
        let snaps: BTreeMap<String, Map<String, Value>> = self
            .learned
            .iter()
            .map(|(k, v)| (k.clone(), v.snapshot.clone()))
            .collect();
        let patches = distinguishing(&snaps);
        for (name, patch) in patches {
            let description = if self.learned.len() < 2 {
                "learned; learn one more model so they can be told apart".to_string()
            } else if patch.is_empty() {
                "learned; same request as the others".to_string()
            } else {
                format!("learned; sets {}", summarize(&patch))
            };
            out.push(ModelChoice {
                name,
                description,
                patch,
                learned: true,
            });
        }
        for m in manual {
            out.retain(|c| c.name != m.name);
            out.push(ModelChoice {
                name: m.name.clone(),
                description: m
                    .description
                    .clone()
                    .unwrap_or_else(|| format!("config; sets {}", summarize(&m.patch))),
                patch: m.patch.clone(),
                learned: false,
            });
        }
        out
    }
}

fn summarize(patch: &Map<String, Value>) -> String {
    let keys: Vec<&str> = patch.keys().map(String::as_str).take(4).collect();
    if keys.is_empty() {
        "nothing".into()
    } else {
        keys.join(", ")
    }
}

pub fn normalize_name(name: &str) -> Result<String, String> {
    let n: String = name
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let n = n.trim_matches('-').to_string();
    if n.is_empty() || n == DEFAULT_MODEL {
        return Err(format!("pick another name than `{name}`"));
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn capture(model_field: &str, sets: &[&str]) -> Value {
        json!({"type": 4, "target": "chat", "invocationId": "3", "arguments": [{
            "source": "officeweb",
            "optionsSets": sets,
            "conversationId": "8b0c2f4e-1d2a-4c3b-9e8f-0a1b2c3d4e5f",
            "traceId": "0123456789abcdef0123456789abcdef",
            "gptId": model_field,
            "message": {"author": "user", "text": "my secret prompt", "timestamp": "2026-12-08T10:00:00+01:00", "locale": "en-us"},
            "participant": {"id": "user-oid"}
        }]})
    }

    #[test]
    fn parses_a_pasted_devtools_frame() {
        let frame = format!(
            "{}\u{1e}",
            serde_json::to_string(&capture("copilot-think", &["a"])).unwrap()
        );
        let v = parse_pasted(&frame).unwrap();
        let s = sanitize(&v).unwrap();
        assert_eq!(s["gptId"], "copilot-think");
        assert!(
            !serde_json::to_string(&s)
                .unwrap()
                .contains("my secret prompt")
        );
        let mut store = ModelStore::default();
        assert!(store.set_template(&v).unwrap() > 0);
        assert_eq!(
            store.template.as_ref().unwrap()["participant"]["id"],
            "user-oid"
        );
        assert!(parse_pasted("not json").is_none());
    }

    #[test]
    fn finds_invocation_in_frames_without_separators() {
        let text = r#"{"arguments":[{"source":"officeweb","message":{"text":"hi"}}],"invocationId":"0","target":"chat","type":4}{"arguments":[{}],"target":"Metrics","type":1}"#;
        let v = parse_pasted(text).unwrap();
        assert_eq!(sanitize(&v).unwrap()["source"], "officeweb");
    }

    #[test]
    fn sanitize_drops_text_ids_and_times() {
        let s = sanitize(&capture("copilot-think", &["a"])).unwrap();
        let text = serde_json::to_string(&s).unwrap();
        assert!(!text.contains("my secret prompt"));
        assert!(!text.contains("8b0c2f4e"));
        assert!(!text.contains("user-oid"));
        assert!(!text.contains("2026-12-08T10"));
        assert_eq!(s["message"], json!({"author": "user", "locale": "en-us"}));
        assert_eq!(s["gptId"], "copilot-think");
    }

    #[test]
    fn distinguishes_only_differing_fields() {
        let mut store = ModelStore::default();
        store
            .learn("Think deeper", &capture("think", &["base", "deep"]))
            .unwrap();
        assert_eq!(
            store.choices(&[])[1].patch,
            Map::new(),
            "one model alone cannot be told apart"
        );
        store.learn("quick", &capture("quick", &["base"])).unwrap();
        let choices = store.choices(&[]);
        let names: Vec<_> = choices.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["default", "quick", "think-deeper"]);
        assert_eq!(
            Value::Object(choices[2].patch.clone()),
            json!({"optionsSets": ["base", "deep"], "gptId": "think"})
        );
    }

    #[test]
    fn deep_merge_merges_objects_and_replaces_rest() {
        let mut t = json!({"a": {"b": 1, "c": 2}, "list": [1]})
            .as_object()
            .unwrap()
            .clone();
        let p = json!({"a": {"c": 3}, "list": [2, 3]})
            .as_object()
            .unwrap()
            .clone();
        deep_merge(&mut t, &p);
        assert_eq!(
            Value::Object(t),
            json!({"a": {"b": 1, "c": 3}, "list": [2, 3]})
        );
    }

    #[test]
    fn manual_models_override_and_persist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models.json");
        let mut store = ModelStore::load(&path);
        store.learn("gpt", &capture("gpt", &[])).unwrap();
        store.save().unwrap();
        let store = ModelStore::load(&path);
        assert!(store.learned.contains_key("gpt"));
        let manual = vec![ManualModel {
            name: "gpt".into(),
            description: None,
            patch: json!({"tone": "x"}).as_object().unwrap().clone(),
        }];
        let choices = store.choices(&manual);
        assert_eq!(choices.len(), 2);
        assert!(!choices[1].learned);
        assert!(normalize_name("default").is_err());
    }
}
