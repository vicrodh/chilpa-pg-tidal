//! A playlist's tracks, kept while the playlist has not changed. Like the
//! slidal client, the store goes by the playlist's last update, with no time
//! limit, and holds at most four playlists and ten thousand rows in all; the
//! least recently used playlist leaves first. The rows are shared, never
//! copied: a read gets the kept rows themselves.

use crate::state::Result;
use serde_json::Value;
use std::sync::{Arc, Mutex, MutexGuard};

/// Playlists the store holds at once.
const MAX_PLAYLISTS: usize = 4;

/// Rows the store holds in all. A longer playlist is never kept.
const MAX_ROWS: usize = 10_000;

struct Entry {
    key: String,
    updated: String,
    rows: Arc<Vec<Value>>,
}

/// What a read gives: the tracks, and whether this read is the one that put
/// them in the store.
pub struct Read {
    pub rows: Arc<Vec<Value>>,
    pub kept: bool,
}

#[derive(Default)]
struct Store {
    /// The least recently used first.
    entries: Vec<Entry>,
    /// Counts the calls to `forget`: a fetch that began before one does not
    /// keep its answer, since the playlist may have changed under it.
    forgotten: u64,
}

impl Store {
    fn rows(&self) -> usize {
        self.entries.iter().map(|entry| entry.rows.len()).sum()
    }
}

/// Shared by every worker thread behind one lock, which `fetch` never runs
/// under.
#[derive(Default)]
pub struct PlaylistItems {
    store: Mutex<Store>,
}

impl PlaylistItems {
    fn lock(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The tracks of the playlist `key` as of its version `updated`: the kept
    /// ones when that version was read before, otherwise what `fetch` brings,
    /// which then replaces any other version of the playlist. An empty
    /// `updated` names no version, so nothing is kept or reused.
    ///
    /// Two threads that miss the same playlist both fetch it, and the later
    /// answer is the one kept, even an older version: the next read with the
    /// newer version then fetches again.
    pub fn get(&self, key: &str, updated: &str, fetch: impl FnOnce() -> Result<Vec<Value>>) -> Result<Read> {
        if updated.is_empty() {
            return Ok(Read { rows: Arc::new(fetch()?), kept: false });
        }
        let forgotten = {
            let mut store = self.lock();
            if let Some(position) = store.entries.iter().position(|entry| entry.key == key && entry.updated == updated) {
                let entry = store.entries.remove(position);
                let rows = Arc::clone(&entry.rows);
                store.entries.push(entry);
                return Ok(Read { rows, kept: false });
            }
            store.forgotten
        };
        let rows = Arc::new(fetch()?);
        let mut store = self.lock();
        if store.forgotten != forgotten {
            return Ok(Read { rows, kept: false });
        }
        store.entries.retain(|entry| entry.key != key);
        // A playlist too long to keep is fetched each time and leaves the others in place.
        if rows.len() > MAX_ROWS {
            return Ok(Read { rows, kept: false });
        }
        while store.entries.len() >= MAX_PLAYLISTS || store.rows() + rows.len() > MAX_ROWS {
            store.entries.remove(0);
        }
        store.entries.push(Entry { key: key.to_string(), updated: updated.to_string(), rows: Arc::clone(&rows) });
        Ok(Read { rows, kept: true })
    }

    /// Drops the playlist `key`, whatever its version, after an edit of the
    /// user's own: the next read fetches it even when its version reads the
    /// same.
    pub fn forget(&self, key: &str) {
        let mut store = self.lock();
        store.entries.retain(|entry| entry.key != key);
        store.forgotten += 1;
    }

    /// Drops every playlist, at a sign-out or a change of account; a fetch
    /// under way keeps nothing.
    pub fn clear(&self) {
        let mut store = self.lock();
        store.entries.clear();
        store.forgotten += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Failure;
    use serde_json::json;
    use std::cell::Cell;

    fn rows(count: usize) -> Vec<Value> {
        (0..count).map(|id| json!({"type": "track", "item": {"id": id}})).collect()
    }

    /// Reads `count` rows of `key` through the store and says whether it had to fetch them.
    fn fetched(store: &PlaylistItems, key: &str, updated: &str, count: usize) -> bool {
        let called = Cell::new(false);
        let found = store.get(key, updated, || {
            called.set(true);
            Ok(rows(count))
        }).unwrap();
        assert_eq!(found.rows.len(), count, "the rows of {key}");
        called.get()
    }

    #[test]
    fn same_update_reuses_the_items() {
        let store = PlaylistItems::default();
        let calls = Cell::new(0);
        for _ in 0..2 {
            let found = store.get("p", "2026-12-01", || {
                calls.set(calls.get() + 1);
                Ok(rows(3))
            }).unwrap();
            assert_eq!(*found.rows, rows(3));
        }
        assert_eq!(calls.get(), 1, "the second read answers from the store");
    }

    #[test]
    fn a_hit_shares_the_kept_rows() {
        let store = PlaylistItems::default();
        let first = store.get("p", "1", || Ok(rows(3))).unwrap();
        assert!(first.kept, "the read that fetched put the rows in the store");
        let second = store.get("p", "1", || panic!("a hit fetches nothing")).unwrap();
        assert!(!second.kept);
        assert!(Arc::ptr_eq(&first.rows, &second.rows), "a hit gives the kept rows themselves, not a copy");
        let long = store.get("long", "1", || Ok(rows(MAX_ROWS + 1))).unwrap();
        assert!(!long.kept, "a playlist too long to keep is not kept");
        assert!(!store.get("q", "", || Ok(rows(1))).unwrap().kept, "nor one without a version");
    }

    #[test]
    fn clearing_forgets_every_playlist() {
        let store = PlaylistItems::default();
        assert!(fetched(&store, "p", "1", 3));
        assert!(fetched(&store, "q", "1", 2));
        store.clear();
        assert!(fetched(&store, "p", "1", 3), "a sign-out drops every playlist");
        assert!(fetched(&store, "q", "1", 2));
        let found = store.get("r", "1", || {
            store.clear();
            Ok(rows(1))
        }).unwrap();
        assert!(!found.kept, "a fetch under way when the store is cleared keeps nothing");
    }

    #[test]
    fn a_new_update_fetches_again() {
        let store = PlaylistItems::default();
        assert!(fetched(&store, "p", "2026-12-01", 3));
        assert!(fetched(&store, "p", "2026-12-02", 3), "a newer version is fetched");
        assert!(!fetched(&store, "p", "2026-12-02", 3), "and kept");
        assert!(fetched(&store, "p", "2026-12-01", 3), "it replaced the older version");
    }

    #[test]
    fn the_store_keeps_four_playlists_and_ten_thousand_rows() {
        let store = PlaylistItems::default();
        for key in ["a", "b", "c", "d"] {
            assert!(fetched(&store, key, "1", 1));
        }
        assert!(!fetched(&store, "a", "1", 1), "a read makes the first playlist the most recently used");
        assert!(fetched(&store, "e", "1", 1));
        for key in ["a", "c", "d", "e"] {
            assert!(!fetched(&store, key, "1", 1), "{key} stays");
        }
        assert!(fetched(&store, "b", "1", 1), "the fifth playlist took out the least recently used");

        let store = PlaylistItems::default();
        assert!(fetched(&store, "long", "1", 9_000));
        assert!(fetched(&store, "short", "1", 2_000));
        assert!(!fetched(&store, "short", "1", 2_000), "the last one stays");
        assert!(fetched(&store, "long", "1", 9_000), "eleven thousand rows do not fit, so the older one left");
    }

    #[test]
    fn a_playlist_too_long_to_keep_is_fetched_each_time() {
        let store = PlaylistItems::default();
        assert!(fetched(&store, "small", "1", 10));
        assert!(fetched(&store, "huge", "1", 10_001));
        assert!(fetched(&store, "huge", "1", 10_001), "it was not kept");
        assert!(!fetched(&store, "small", "1", 10), "and it took nothing out");
        assert!(fetched(&store, "full", "1", 9_990));
        assert!(!fetched(&store, "full", "1", 9_990), "exactly ten thousand rows fit");
        assert!(!fetched(&store, "small", "1", 10));
    }

    #[test]
    fn an_own_edit_forgets_the_playlist() {
        let store = PlaylistItems::default();
        assert!(fetched(&store, "p", "1", 3));
        assert!(fetched(&store, "other", "1", 2));
        store.forget("p");
        assert!(fetched(&store, "p", "1", 3), "the same version is fetched again after an edit");
        assert!(!fetched(&store, "other", "1", 2), "other playlists stay");
    }

    #[test]
    fn an_edit_during_a_fetch_keeps_its_answer_out() {
        let store = PlaylistItems::default();
        let found = store.get("p", "1", || {
            store.forget("p");
            Ok(rows(3))
        }).unwrap();
        assert_eq!(found.rows.len(), 3, "the reader still gets what it fetched");
        assert!(!found.kept);
        assert!(fetched(&store, "p", "1", 3), "but the store did not keep it");
        assert!(!fetched(&store, "p", "1", 3));
    }

    #[test]
    fn nothing_is_kept_without_a_version_or_after_a_failure() {
        let store = PlaylistItems::default();
        assert!(fetched(&store, "p", "", 3));
        assert!(fetched(&store, "p", "", 3), "a playlist without a version is fetched each time");
        let failed = store.get("q", "1", || Err(Failure::new("offline")));
        assert_eq!(failed.err().expect("the fetch failed").message, "offline");
        assert!(fetched(&store, "q", "1", 3), "a failed fetch keeps nothing");
    }
}
