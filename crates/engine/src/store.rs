//! An in-memory [`StateStore`], for tests in this and dependent crates.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::enforcer::StateStore;

#[derive(Default)]
struct StoreState {
    /// What is stored, as bytes: a file isn't always UTF-8.
    documents: HashMap<String, Vec<u8>>,
    /// Documents that exist but can't be read, as a file another program
    /// holds open.
    unreadable: HashSet<String>,
    fail_saves: bool,
    fail_keep_aside: bool,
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

    /// Makes every following [`StateStore::keep_aside`] fail (or succeed
    /// again), while saves go on working.
    pub fn fail_keep_aside(&self, fail: bool) {
        self.state().fail_keep_aside = fail;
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

    /// Stores `bytes` as the document `name`, as a file written by another
    /// program: not necessarily UTF-8.
    pub fn save_bytes(&self, name: &str, bytes: &[u8]) {
        self.state().documents.insert(name.to_owned(), bytes.to_vec());
    }

    /// The bytes stored as `name`, whether or not it can be read as text.
    pub fn bytes(&self, name: &str) -> Option<Vec<u8>> {
        self.state().documents.get(name).cloned()
    }
}

impl StateStore for MemoryStateStore {
    fn read(&self, name: &str) -> Result<Option<String>, String> {
        let state = self.state();
        if state.unreadable.contains(name) {
            return Err(format!("{name} couldn't be read: the fake store refuses to read it"));
        }
        Ok(state.documents.get(name).map(|bytes| String::from_utf8_lossy(bytes).into_owned()))
    }

    fn save(&self, name: &str, content: &str) -> Result<(), String> {
        let mut state = self.state();
        if state.fail_saves {
            return Err("the fake store refuses to save".into());
        }
        state.documents.insert(name.to_owned(), content.as_bytes().to_vec());
        Ok(())
    }

    fn keep_aside(&self, from: &str, to: &str) -> Result<(), String> {
        let mut state = self.state();
        if state.fail_keep_aside {
            return Err("the fake store refuses to keep a copy".into());
        }
        if state.documents.contains_key(to) {
            return Err(format!("{to} exists already"));
        }
        let bytes = state.documents.remove(from).ok_or_else(|| format!("{from} isn't stored"))?;
        state.documents.insert(to.to_owned(), bytes);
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

    #[test]
    fn bytes_that_are_not_utf8_read_as_lossy_text_and_stay_as_they_are() {
        let store = MemoryStateStore::default();
        let utf16 = [0xFF, 0xFE, b'a', 0];
        store.save_bytes("a", &utf16);
        assert_eq!(store.load("a").as_deref(), Some("\u{FFFD}\u{FFFD}a\0"), "(lossy text)");
        assert_eq!(
            store.bytes("a"),
            Some(utf16.to_vec()),
            "(stored bytes): expected them as given"
        );
    }

    #[test]
    fn a_damaged_document_is_kept_under_the_first_name_nobody_holds() {
        let store = MemoryStateStore::default();
        let keep = |content: &[u8]| {
            store.save_bytes("a.toml", content);
            store.keep_damaged("a.toml", "a.rejected.toml")
        };
        assert_eq!(keep(b"one"), Ok("a.rejected.toml".into()), "(first copy)");
        assert_eq!(keep(b"two"), Ok("a.rejected.2.toml".into()), "(second copy)");
        assert_eq!(store.bytes("a.rejected.toml"), Some(b"one".to_vec()), "(first copy kept)");
        assert_eq!(store.bytes("a.toml"), None, "(original): expected it moved");

        // A name that can't be read may hold a copy: it is taken.
        store.make_unreadable("a.rejected.3.toml", true);
        assert_eq!(keep(b"three"), Ok("a.rejected.4.toml".into()), "(copy past a held name)");

        for number in 5..=9 {
            store.save_bytes(&format!("a.rejected.{number}.toml"), b"kept");
        }
        assert_eq!(
            keep(b"ten"),
            Err("9 copies are kept already".into()),
            "(copy with every name taken)"
        );
        assert_eq!(store.bytes("a.toml"), Some(b"ten".to_vec()), "(original): expected it left");

        let missing = store.keep_damaged("missing.toml", "missing.rejected.toml");
        assert_eq!(
            missing,
            Err("missing.toml isn't stored".into()),
            "(copy of a missing document)"
        );
    }

    #[test]
    fn keeping_a_document_aside_moves_its_bytes() {
        let store = MemoryStateStore::default();
        store.save_bytes("a", &[0xFF, 0xFE]);
        store.keep_aside("a", "b").unwrap();
        assert_eq!(store.bytes("b"), Some(vec![0xFF, 0xFE]), "(copy): expected the same bytes");
        assert_eq!(store.bytes("a"), None, "(original): expected it moved");
        store.save("d", "other").unwrap();
        assert_eq!(
            store.keep_aside("d", "b"),
            Err("b exists already".into()),
            "(keep aside onto a kept document): expected it refused"
        );
        assert_eq!(store.bytes("b"), Some(vec![0xFF, 0xFE]), "(kept document): expected it intact");
        assert_eq!(
            store.keep_aside("a", "c"),
            Err("a isn't stored".into()),
            "(keep aside of a missing document)"
        );
        store.fail_keep_aside(true);
        assert_eq!(
            store.keep_aside("b", "c"),
            Err("the fake store refuses to keep a copy".into()),
            "(keep aside while failing)"
        );
        assert_eq!(store.bytes("b"), Some(vec![0xFF, 0xFE]), "(original): expected it left");
    }
}
