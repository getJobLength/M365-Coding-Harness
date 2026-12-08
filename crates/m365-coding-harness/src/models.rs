//! Model switching shared by the CLI and the full-screen UI.
//!
//! M365 Copilot does not document how the web app tells ChatHub which model
//! to use. So models are learned: the userscript sends a copy of the web
//! app's request (without your message), and the fields that differ between
//! two learned models become the patch merged into every request. A model can
//! also be written by hand in config as `[[models]]` with a `patch` table.

use std::sync::{Arc, Mutex};

use harness_substrate::backend::{SharedModelPatch, SharedTemplate};
use harness_substrate::{DEFAULT_MODEL, ManualModel, ModelChoice, ModelStore};
use serde_json::Value;

#[derive(Clone)]
pub struct ModelControl {
    store: Arc<Mutex<ModelStore>>,
    manual: Arc<Vec<ManualModel>>,
    /// What the backend merges into the next request.
    pub patch: SharedModelPatch,
    /// The web app's request the backend builds on.
    pub template: SharedTemplate,
    current: Arc<Mutex<String>>,
}

impl ModelControl {
    pub fn new(store: ModelStore, manual: Vec<ManualModel>) -> Self {
        let template = Arc::new(std::sync::RwLock::new(store.template.clone()));
        Self {
            template,
            store: Arc::new(Mutex::new(store)),
            manual: Arc::new(manual),
            patch: Arc::default(),
            current: Arc::new(Mutex::new(DEFAULT_MODEL.into())),
        }
    }

    pub fn choices(&self) -> Vec<ModelChoice> {
        self.store.lock().unwrap().choices(&self.manual)
    }

    pub fn current(&self) -> String {
        self.current.lock().unwrap().clone()
    }

    /// The model remembered from last time, if any.
    pub fn remembered(&self) -> Option<String> {
        self.store.lock().unwrap().current.clone()
    }

    pub fn find(&self, name: &str) -> Option<ModelChoice> {
        let wanted = name.trim().to_ascii_lowercase();
        self.choices()
            .into_iter()
            .find(|c| c.name.to_ascii_lowercase() == wanted)
    }

    /// Switch to `name` for the following requests. `remember` keeps it as
    /// the starting model for the next session.
    pub fn select(&self, name: &str, remember: bool) -> Result<ModelChoice, String> {
        let Some(choice) = self.find(name) else {
            let names: Vec<String> = self.choices().into_iter().map(|c| c.name).collect();
            return Err(format!(
                "unknown model `{name}`; available: {}. Learn one with `/models learn <name>` or `m365-coding-harness models learn <name>`",
                names.join(", ")
            ));
        };
        *self.patch.write().unwrap() = choice.patch.clone();
        *self.current.lock().unwrap() = choice.name.clone();
        if remember {
            let mut store = self.store.lock().unwrap();
            store.current = (choice.name != DEFAULT_MODEL).then(|| choice.name.clone());
            store
                .save()
                .map_err(|e| format!("cannot save models: {e}"))?;
        }
        Ok(choice)
    }

    /// Pick the starting model: `requested`, else the remembered one, else
    /// `fallback` from config. An unknown remembered or configured model
    /// falls back to the default; an unknown requested one is an error.
    pub fn init(&self, requested: Option<&str>, fallback: &str) -> Result<String, String> {
        if let Some(r) = requested {
            return self.select(r, true).map(|c| c.name);
        }
        let start = self.remembered().unwrap_or_else(|| fallback.to_string());
        match self.select(&start, false) {
            Ok(c) => Ok(c.name),
            Err(_) => self.select(DEFAULT_MODEL, false).map(|c| c.name),
        }
    }

    /// Save a captured request as model `name`. Returns the normalized name
    /// and how many models are now learned.
    pub fn learn(&self, name: &str, captured: &Value) -> Result<(String, usize), String> {
        let name = harness_substrate::models::normalize_name(name)?;
        let mut store = self.store.lock().unwrap();
        store.learn(&name, captured)?;
        store
            .save()
            .map_err(|e| format!("cannot save models: {e}"))?;
        let n = store.learned.len();
        drop(store);
        // Patches depend on every learned model, so refresh the active one.
        let cur = self.current();
        let _ = self.select(&cur, false);
        Ok((name, n))
    }

    pub fn has_template(&self) -> bool {
        self.template.read().unwrap().is_some()
    }

    /// Use a captured web-app request as the base of every request.
    pub fn set_template(&self, captured: &Value) -> Result<usize, String> {
        let mut store = self.store.lock().unwrap();
        let n = store.set_template(captured)?;
        store
            .save()
            .map_err(|e| format!("cannot save models: {e}"))?;
        *self.template.write().unwrap() = store.template.clone();
        Ok(n)
    }

    pub fn forget(&self, name: &str) -> Result<(), String> {
        let name = name.trim().to_ascii_lowercase();
        let mut store = self.store.lock().unwrap();
        if !store.forget(&name) {
            return Err(format!("no learned model called `{name}`"));
        }
        store
            .save()
            .map_err(|e| format!("cannot save models: {e}"))?;
        drop(store);
        let cur = self.current();
        if self.select(&cur, false).is_err() {
            let _ = self.select(DEFAULT_MODEL, false);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn capture(gpt: &str) -> Value {
        json!({"type": 4, "target": "chat", "arguments": [{
            "source": "officeweb", "gptId": gpt,
            "message": {"author": "user", "text": "hi"}
        }]})
    }

    fn control() -> (ModelControl, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("m365-models-{}", uuid::Uuid::new_v4()));
        let store = ModelStore::load(&dir.join("models.json"));
        (ModelControl::new(store, vec![]), dir)
    }

    #[test]
    fn learn_select_and_remember() {
        let (m, dir) = control();
        assert_eq!(m.init(None, "default").unwrap(), "default");
        m.learn("Quick", &capture("quick")).unwrap();
        let (name, n) = m.learn("Think deeper", &capture("deep")).unwrap();
        assert_eq!((name.as_str(), n), ("think-deeper", 2));
        let c = m.select("think-deeper", true).unwrap();
        assert_eq!(c.patch["gptId"], "deep");
        assert_eq!(m.patch.read().unwrap()["gptId"], "deep");

        let again = ModelControl::new(ModelStore::load(&dir.join("models.json")), vec![]);
        assert_eq!(again.init(None, "default").unwrap(), "think-deeper");
        assert!(again.select("nope", false).is_err());
        again.forget("think-deeper").unwrap();
        assert_eq!(again.current(), "default");
        assert!(again.patch.read().unwrap().is_empty());
    }

    #[test]
    fn unknown_remembered_model_falls_back() {
        let (m, _dir) = control();
        assert_eq!(m.init(None, "gone").unwrap(), "default");
        assert!(m.init(Some("gone"), "default").is_err());
    }
}
