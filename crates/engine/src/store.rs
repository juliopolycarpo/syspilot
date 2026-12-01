//! An in-memory [`StateStore`], for tests in this and dependent crates.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::enforcer::StateStore;

#[derive(Default)]
struct StoreState {
    documents: HashMap<String, String>,
    /// Documents that exist but can't be read, as a file another program
    /// holds open.
    unreadable: HashSet<String>,
    fail_saves: bool,
}

/// Keeps documents in memory. Clones share the same documents, so a test
/// can hand one clone to an enforcer and "restart" with another.
#[derive(Clone, Default)]
pub struct MemoryStateStore(Arc<Mutex<StoreState>>);

impl MemoryStateStore {
    fn state(&self) -> MutexGuard<'_, StoreState> {
        // A poisoned store means a test already panicked; keep reporting
        // that panic rather than a second one.
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Makes every following save fail (or succeed again).
    pub fn fail_saves(&self, fail: bool) {
        self.state().fail_saves = fail;
    }

    /// Makes reading the document `name` fail, as for a file another program
    /// holds open, or readable again. Saving it still works, as replacing a
    /// held file can: what is stored stays, but the fake can't stop a caller
    /// that overwrites it.
    pub fn make_unreadable(&self, name: &str, unreadable: bool) {
        let mut state = self.state();
        if unreadable {
            state.unreadable.insert(name.to_owned());
        } else {
            state.unreadable.remove(name);
        }
    }
}

impl StateStore for MemoryStateStore {
    fn read(&self, name: &str) -> Result<Option<String>, String> {
        let state = self.state();
        if state.unreadable.contains(name) {
            return Err(format!("{name} couldn't be read: the fake store refuses to read it"));
        }
        Ok(state.documents.get(name).cloned())
    }

    fn save(&self, name: &str, content: &str) -> Result<(), String> {
        let mut state = self.state();
        if state.fail_saves {
            return Err("the fake store refuses to save".into());
        }
        state.documents.insert(name.to_owned(), content.to_owned());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_share_documents() {
        let store = MemoryStateStore::default();
        assert_eq!(store.load("a"), None);
        store.save("a", "one").unwrap();
        assert_eq!(store.load("a").as_deref(), Some("one"));
    }

    #[test]
    fn failing_store_keeps_the_previous_document() {
        let store = MemoryStateStore::default();
        store.save("a", "one").unwrap();
        store.fail_saves(true);
        assert_eq!(store.save("a", "two"), Err("the fake store refuses to save".into()));
        assert_eq!(store.load("a").as_deref(), Some("one"));
    }

    #[test]
    fn an_unreadable_document_is_an_error_to_read_and_its_reason_to_load() {
        let store = MemoryStateStore::default();
        store.save("a", "one").unwrap();
        store.make_unreadable("a", true);
        let reason = "a couldn't be read: the fake store refuses to read it";
        assert_eq!(store.read("a"), Err(reason.into()), "(read of a held document)");
        assert_eq!(store.load("a").as_deref(), Some(reason), "(load of a held document)");
        assert_eq!(store.read("b"), Ok(None), "(read of another document): expected it missing");

        store.make_unreadable("a", false);
        assert_eq!(store.read("a"), Ok(Some("one".into())), "(read after it is released)");
    }
}
