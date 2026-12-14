//! The account's collection as the host's collection pages: a sidebar tree of
//! six views, each answered from the local copy, which one budgeted sync step
//! per page request keeps current.

pub mod rows;
pub mod selection;
pub mod store;
pub mod sync;

use crate::client::Client;
use crate::i18n::tr;
use crate::state::{Failure, Result};
use rows::{source_of, Source};
use selection::{filter_controls, order_options, title, Filters, Selection, View};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use store::{Store, NO_ACCOUNT, STALE_CURSOR};
use sync::{advance, Progress, Remote, StepReport, TidalRemote, MAX_REQUESTS_PER_STEP, OPEN_PICTURE_REQUESTS};

/// Rows per page when the host does not ask for fewer.
const MAX_PAGE: u64 = 100;
/// The JSON-RPC code of a page asked with a cursor of a replaced copy.
const STALE_CODE: i64 = -32010;
/// The shortest wait the host is asked for while the copy updates.
const MIN_REFRESH_MS: u64 = 250;
/// The shortest wait the host is asked for by the reply that holds back a
/// new error. The host refuses a reply that carries an error whole and asks
/// again at the pace of the last reply it took; this one sets that pace.
const HELD_REFRESH_MS: u64 = 1000;
/// What a reply says when the account's copy cannot be opened or read, even
/// after it was deleted and created again.
pub const UNOPENABLE: &str = "The library copy could not be opened.";

/// The views in the order the sidebar lists them, with their icons.
const VIEWS: [(View, &str); 6] = [
    (View::All, "stack2"),
    (View::Profiles, "user"),
    (View::Albums, "disc"),
    (View::Tracks, "music"),
    (View::Playlists, "playlist"),
    (View::Mixes, "broadcast"),
];

/// One account's copy and where its sync stands.
struct AccountCopy {
    store: Store,
    remote: Arc<dyn Remote>,
    /// Held for each sync step; a request that finds it taken does not wait.
    progress: Mutex<Progress>,
    /// Sources the account's own actions changed; the next step takes them.
    dirty: Mutex<BTreeSet<Source>>,
    /// The last step's report, for answers given while another step runs.
    last: Mutex<StepReport>,
    /// The English text of the error the last reply would carry: held back
    /// from that reply when it was new, carried by every reply after it.
    /// `None` once a reply has no error to carry.
    shown: Mutex<Option<String>>,
}

impl AccountCopy {
    fn new(store: Store, remote: Arc<dyn Remote>) -> AccountCopy {
        AccountCopy {
            store,
            remote,
            progress: Mutex::new(Progress::default()),
            dirty: Mutex::new(BTreeSet::new()),
            last: Mutex::new(StepReport::default()),
            shown: Mutex::new(None),
        }
    }
}

pub struct Library {
    data: PathBuf,
    client: Arc<Client>,
    /// The reads every account's sync makes; `None` reads Tidal as each account.
    remote: Option<Arc<dyn Remote>>,
    copies: Mutex<HashMap<String, Arc<AccountCopy>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The answer to a cursor of a copy that was replaced: the same selection
/// from its first page.
fn stale(mut selection: Selection) -> Failure {
    selection.cursor = None;
    selection.generation = None;
    let mut failure = Failure::new(STALE_CURSOR).code(STALE_CODE);
    failure.data = Some(json!({"stale_cursor": true, "restart_ref": selection.reference()}));
    failure
}

/// The filters as the host shows them: an empty choice reads "all".
fn presented(filters: &Filters) -> Value {
    let choice = |value: &str| if value.is_empty() { "all".to_string() } else { value.to_string() };
    json!({"text": filters.text, "hires": filters.hires, "explicit": filters.explicit,
        "owner": choice(&filters.owner), "folder": choice(&filters.folder), "mix_kind": choice(&filters.mix_kind)})
}

impl Library {
    /// A library whose syncs read Tidal with the signed-in account's token.
    pub fn new(data: &Path, client: Arc<Client>) -> Library {
        Library { data: data.to_path_buf(), client, remote: None, copies: Mutex::new(HashMap::new()) }
    }

    /// A library whose syncs read `remote`, whatever the account.
    pub fn with_remote(data: &Path, client: Arc<Client>, remote: Arc<dyn Remote>) -> Library {
        Library { data: data.to_path_buf(), client, remote: Some(remote), copies: Mutex::new(HashMap::new()) }
    }

    /// The sidebar tree: Library, with one child per view.
    pub fn navigation(locale: &str) -> Value {
        let children: Vec<Value> = VIEWS
            .iter()
            .map(|(view, icon)| {
                json!({"id": view.id(), "title": title(*view, locale), "icon": icon,
                    "ref": format!("library:{}", view.id()), "layout": "collection"})
            })
            .collect();
        json!([{"id": "library", "title": tr(locale, "Library"), "icon": "columns3", "ref": "library:all",
            "layout": "collection", "children": children}])
    }

    /// One page of a view, from the signed-in account's copy, after one step
    /// of its sync. A cursor of a copy that was replaced since answers -32010
    /// with the reference that restarts the selection. A copy that cannot be
    /// read is deleted and created again once; if that fails too, the answer
    /// is `UNOPENABLE`, translated.
    pub fn page(&self, params: &Value, locale: &str) -> Result<Value> {
        let mut selection = Selection::read(params)?;
        let limit = params["limit"].as_u64().unwrap_or(MAX_PAGE).clamp(1, MAX_PAGE) as usize;
        let user = self.client.user();
        if user.is_empty() {
            return Err(Failure::new("Sign in to Tidal first.").code(-32001).outcome("no token"));
        }
        let translated = |failure: Failure| Failure { message: tr(locale, &failure.message), ..failure };
        let mut copy = self.copy(&user).map_err(translated)?;
        let continuation = selection.cursor.is_some();
        let force = params["refresh"] == true && !continuation;
        let mut report = self.step(&copy, &user, force, continuation);
        let view = selection.view;
        let read = |copy: &AccountCopy| {
            copy.store.query(view, &selection.filters, selection.order, selection.cursor.as_deref(), limit)
        };
        let page = match read(&*copy) {
            Ok(page) => page,
            Err(failure) if failure.message == STALE_CURSOR => return Err(stale(selection)),
            Err(failure) if failure.code != -32000 => return Err(failure),
            Err(failure) => {
                eprintln!("The library copy could not be read; it is created again: {}", failure.message);
                copy = self.recreate(&user, &copy).map_err(translated)?;
                report = self.step(&copy, &user, force, continuation);
                match read(&*copy) {
                    Ok(page) => page,
                    Err(failure) if failure.message == STALE_CURSOR => return Err(stale(selection)),
                    Err(_) => return Err(Failure::new(tr(locale, UNOPENABLE))),
                }
            }
        };
        let status = page.status.clone();
        if selection.generation.is_some_and(|generation| generation != status.generation) {
            return Err(stale(selection));
        }
        // The host drops the rows of a reply that carries an error, so the
        // sync's error is told only while the copy has no rows to show: none
        // published yet, or one published empty.
        let due = if status.generation == 0 || status.items == 0 { report.error.clone() } else { None };
        // The host refuses a reply that carries an error whole, and asks
        // again at the pace of the last reply it took. A new error is held
        // back from one reply that says the copy is updating and sets a pace
        // of a second or more; every reply after it carries the error.
        let (error, held) = {
            let mut shown = lock(&copy.shown);
            match due {
                None => {
                    *shown = None;
                    (None, false)
                }
                Some(text) if shown.as_deref() == Some(text.as_str()) => (Some(tr(locale, &text)), false),
                Some(text) => {
                    *shown = Some(text);
                    (None, true)
                }
            }
        };
        let folders = if view == View::Playlists { copy.store.folders().unwrap_or_default() } else { Vec::new() };
        let filters = presented(&selection.filters);
        let order = selection.order.value();
        let next = match page.next {
            Some(cursor) => {
                selection.cursor = Some(cursor);
                selection.generation = Some(status.generation);
                json!(selection.reference())
            }
            None => Value::Null,
        };
        let tabs: Vec<Value> = VIEWS
            .iter()
            .map(|(tab, _)| {
                json!({"title": title(*tab, locale), "ref": format!("library:{}", tab.id()), "active": *tab == view})
            })
            .collect();
        let updating = report.updating || held;
        let mut reply = json!({
            "title": title(view, locale),
            "library": true,
            "view": view.id(),
            "layout": "collection",
            "query_ref": format!("library:{}", view.id()),
            "kinds": view.kinds(),
            "tabs": tabs,
            "show_tabs": view == View::All,
            "items": page.items,
            "next": next,
            "has_more": page.has_more,
            "revision": format!("{}:{}", status.generation, status.revision),
            "loading": status.generation == 0,
            "updating": updating,
            // Only a sync that is building the copy has a count to show.
            "sync_loaded": if updating { json!(report.loaded) } else { Value::Null },
            "error": error,
            "offline": report.offline,
            "retry_after_ms": report.retry_after_ms,
            "filters": filters,
            "filter_controls": filter_controls(view, locale, &folders),
            "order_options": order_options(view, locale),
            "order": order,
            "actions": {"favorite": true},
            "playlist_edit": view == View::Playlists,
        });
        if held {
            reply["refresh_after_ms"] = json!(report.retry_after_ms.unwrap_or(0).max(HELD_REFRESH_MS));
        } else if report.updating {
            reply["refresh_after_ms"] = json!(report.retry_after_ms.unwrap_or(0).max(MIN_REFRESH_MS));
        }
        Ok(reply)
    }

    /// Marks a source of the signed-in account's copy to download again at
    /// the next step.
    pub fn changed(&self, source: Source) {
        if let Some(copy) = self.existing() {
            lock(&copy.dirty).insert(source);
        }
    }

    /// Takes an entry the account no longer keeps out of its copy at once.
    pub fn removed(&self, reference: &str) {
        let Some(copy) = self.existing() else { return };
        if copy.store.remove(reference).is_err() {
            // Not taken out now, it goes with the next download of its source.
            if let Some(source) = source_of(reference) {
                lock(&copy.dirty).insert(source);
            }
        }
    }

    /// Closes an account's copy and deletes its file.
    pub fn forget(&self, user: &str) {
        if user.is_empty() {
            return;
        }
        let closed = lock(&self.copies).remove(user);
        drop(closed);
        if let Err(error) = store::delete_account(&self.data, user) {
            eprintln!("The library copy of a signed-out account could not be deleted: {error}");
        }
    }

    /// The sources the account's own actions marked for the next step.
    #[cfg(test)]
    pub(crate) fn pending_changes(&self) -> BTreeSet<Source> {
        self.existing().map(|copy| lock(&copy.dirty).clone()).unwrap_or_default()
    }

    /// The copy of `user`'s collection, opened on first use. There is one
    /// `Store` per account: the map's lock covers the open.
    fn copy(&self, user: &str) -> Result<Arc<AccountCopy>> {
        let mut copies = lock(&self.copies);
        if let Some(found) = copies.get(user) {
            return Ok(found.clone());
        }
        let store = open_store(&self.data, user)?;
        let remote = match &self.remote {
            Some(remote) => remote.clone(),
            None => Arc::new(TidalRemote::new(self.client.clone(), user)) as Arc<dyn Remote>,
        };
        let found = Arc::new(AccountCopy::new(store, remote));
        copies.insert(user.to_string(), found.clone());
        Ok(found)
    }

    /// Replaces `user`'s copy that could not be read: deletes it and opens a
    /// new one, which downloads the collection again. A copy another request
    /// already replaced is used as it is.
    fn recreate(&self, user: &str, broken: &Arc<AccountCopy>) -> Result<Arc<AccountCopy>> {
        {
            let mut copies = lock(&self.copies);
            if copies.get(user).is_some_and(|open| Arc::ptr_eq(open, broken)) {
                copies.remove(user);
                broken.store.close();
                if let Err(error) = store::delete_account(&self.data, user) {
                    eprintln!("The library copy that could not be read could not be deleted: {error}");
                }
            }
        }
        self.copy(user)
    }

    /// The signed-in account's copy when it is open or on disk. A change
    /// never creates a copy: the first page of a new one downloads everything.
    fn existing(&self) -> Option<Arc<AccountCopy>> {
        let user = self.client.user();
        if user.is_empty() {
            return None;
        }
        let open = lock(&self.copies).contains_key(&user);
        // TODO: take the copy's path from store.rs (copy_path, store.rs:191-193) instead of rebuilding it.
        if !open && !self.data.join("library").join(format!("{user}.sqlite")).is_file() {
            return None;
        }
        self.copy(&user).ok()
    }

    /// One sync step, when no other request is running one. A continuation
    /// page (one with a cursor) starts no round: it only lets one already
    /// under way go on, as pg-qbz does. The step checks the token itself,
    /// right before its first request, so a step that asks Tidal nothing
    /// never refreshes it.
    fn step(&self, copy: &AccountCopy, user: &str, force: bool, continuation: bool) -> StepReport {
        if continuation {
            let last = lock(&copy.last).clone();
            if !last.updating {
                return last;
            }
        }
        let mut progress = match copy.progress.try_lock() {
            Ok(progress) => progress,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => {
                let mut report = lock(&copy.last).clone();
                report.updating = true;
                return report;
            }
        };
        let now = crate::client::now() as i64;
        let dirty = std::mem::take(&mut *lock(&copy.dirty));
        for source in dirty {
            progress.dirty(source);
        }
        // While the copy updates the host asks again by itself, and the step
        // has every request for pictures; otherwise the user opened the page,
        // which pictures never hold up.
        let pictures = if lock(&copy.last).updating { MAX_REQUESTS_PER_STEP } else { OPEN_PICTURE_REQUESTS };
        let report = advance(&*copy.remote, &copy.store, &mut progress, user, now, force, pictures);
        *lock(&copy.last) = report.clone();
        report
    }
}

/// Opens `user`'s copy. One that cannot be opened (a damaged file, one
/// SQLite cannot read) is deleted and created again once, and the collection
/// downloads again; a second failure answers `UNOPENABLE`, never SQLite's
/// own words. An account id that cannot name a copy is not retried.
fn open_store(data: &Path, user: &str) -> Result<Store> {
    match Store::open(data, user) {
        Ok(store) => Ok(store),
        Err(failure) if failure.message == NO_ACCOUNT => Err(failure),
        Err(failure) => {
            eprintln!("The library copy could not be opened; it is created again: {}", failure.message);
            if let Err(error) = store::delete_account(data, user) {
                eprintln!("The library copy that could not be opened could not be deleted: {error}");
            }
            Store::open(data, user).map_err(|_| Failure::new(UNOPENABLE))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::items::{ident, unbox};
    use crate::library::selection::orders;
    use crate::library::sync::SourcePage;
    use std::time::Instant;
    use tempfile::TempDir;

    const ADDED: &str = "2026-11-18T13:08:16.380+0000";
    /// What `Client::send` fails with when no answer came back.
    const UNREACHED: &str = "Tidal could not be reached. Try again.";
    const ACCOUNT: &str = r#"{"user_id":"7","access_token":"t","expires":9e12,"country":"US"}"#;

    /// A Tidal collection in memory; offline, every read fails unanswered.
    #[derive(Default)]
    struct Fake {
        albums: Vec<Value>,
        artists: Vec<Value>,
        tracks: Vec<Value>,
        playlists: Vec<Value>,
        offline: bool,
        /// Every read asked, answered or not.
        calls: usize,
        /// What every token check fails with, while set.
        token: Option<Failure>,
        /// Token checks made.
        readies: usize,
        /// Sources whose marks Tidal refuses, and how. Mixes answer as an
        /// account that saved none, without a request.
        refused: Vec<(Source, Failure)>,
    }

    struct FakeRemote(Mutex<Fake>);

    impl FakeRemote {
        fn answer(&self) -> Result<MutexGuard<'_, Fake>> {
            let mut fake = self.0.lock().unwrap();
            fake.calls += 1;
            if fake.offline {
                return Err(Failure::new(UNREACHED));
            }
            Ok(fake)
        }

        fn set_offline(&self) {
            self.0.lock().unwrap().offline = true;
        }

        fn calls(&self) -> usize {
            self.0.lock().unwrap().calls
        }

        fn readies(&self) -> usize {
            self.0.lock().unwrap().readies
        }

        fn fail_token(&self, failure: Failure) {
            self.0.lock().unwrap().token = Some(failure);
        }

        fn refuse(&self, source: Source, failure: Failure) {
            self.0.lock().unwrap().refused.push((source, failure));
        }
    }

    fn slice(items: &[Value], offset: i64, limit: i64) -> SourcePage {
        let start = (offset.max(0) as usize).min(items.len());
        let end = start.saturating_add(limit.max(0) as usize).min(items.len());
        SourcePage { items: items[start..end].to_vec(), total: Some(items.len() as i64), next: None }
    }

    fn newest(items: &[Value]) -> String {
        items.first().map(|entry| ident(unbox(entry))).unwrap_or_default()
    }

    impl Remote for FakeRemote {
        fn ready(&self) -> Result<()> {
            let mut fake = self.0.lock().unwrap();
            fake.readies += 1;
            match &fake.token {
                Some(failure) => Err(failure.clone()),
                None => Ok(()),
            }
        }

        fn favorites(&self, kind: &str, offset: i64, limit: i64, _deadline: Instant) -> Result<SourcePage> {
            let fake = self.answer()?;
            let items = match kind {
                "albums" => &fake.albums,
                "artists" => &fake.artists,
                _ => &fake.tracks,
            };
            Ok(slice(items, offset, limit))
        }

        fn folder(&self, folder: &str, offset: i64, limit: i64, _deadline: Instant) -> Result<SourcePage> {
            let fake = self.answer()?;
            let items: &[Value] = if folder == "root" { &fake.playlists } else { &[] };
            Ok(slice(items, offset, limit))
        }

        fn mixes(&self, _cursor: Option<&str>, _deadline: Instant) -> Result<SourcePage> {
            Ok(SourcePage::default())
        }

        fn mark(&self, source: Source, _deadline: Instant) -> Result<(i64, String)> {
            if source == Source::Mixes {
                return Ok((0, String::new()));
            }
            let fake = self.answer()?;
            if let Some((_, failure)) = fake.refused.iter().find(|(refused, _)| *refused == source) {
                return Err(failure.clone());
            }
            let items = match source {
                Source::Albums => &fake.albums,
                Source::Artists => &fake.artists,
                Source::Tracks => &fake.tracks,
                _ => &fake.playlists,
            };
            Ok((items.len() as i64, newest(items)))
        }

        fn artist_cover(&self, _artist: &str, _deadline: Instant) -> Result<Option<String>> {
            self.answer().map(|_| None)
        }
    }

    fn album(n: usize) -> Value {
        json!({"created": ADDED, "item": {"id": n, "title": format!("Album {n}"), "cover": "ab-cd",
            "artist": {"id": 3, "name": "Artist"}}})
    }

    fn artist(n: usize) -> Value {
        json!({"created": ADDED, "item": {"id": 100 + n, "name": format!("Artist {n}"), "picture": "aa-bb"}})
    }

    fn track(n: usize) -> Value {
        json!({"created": ADDED, "item": {"id": 200 + n, "title": format!("Track {n}"), "duration": 200,
            "artist": {"id": 3, "name": "Artist"}, "album": {"id": 4, "title": "Record", "cover": "ab-cd"}}})
    }

    fn playlist(n: usize) -> Value {
        json!({"addedAt": "2026-10-01T09:00:00Z", "lastModifiedAt": "2026-12-01T12:30:00.000+0000",
            "itemType": "PLAYLIST", "name": format!("Playlist {n}"), "parent": null, "trn": format!("trn:playlist:pl-{n}"),
            "data": {"uuid": format!("pl-{n}"), "title": format!("Playlist {n}"), "creator": {"id": 7}, "type": "USER"}})
    }

    /// Six albums, three artists, four tracks and three playlists; no saved
    /// mixes.
    fn collection() -> Fake {
        Fake {
            albums: (1..=6).map(album).collect(),
            artists: (1..=3).map(artist).collect(),
            tracks: (1..=4).map(track).collect(),
            playlists: (1..=3).map(playlist).collect(),
            ..Fake::default()
        }
    }

    struct Setup {
        folder: TempDir,
        client: Arc<Client>,
        remote: Arc<FakeRemote>,
        library: Library,
    }

    fn setup(fake: Fake) -> Setup {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("account.json"), ACCOUNT).unwrap();
        let client = Arc::new(Client::new(folder.path()));
        let remote = Arc::new(FakeRemote(Mutex::new(fake)));
        let library = Library::with_remote(folder.path(), client.clone(), remote.clone());
        Setup { folder, client, remote, library }
    }

    fn page(library: &Library, params: Value) -> Value {
        library.page(&params, "en").unwrap_or_else(|failure| panic!("{params} failed: {}", failure.message))
    }

    /// Asks for pages until the copy stops updating; the last answer.
    fn publish(library: &Library) -> Value {
        for _ in 0..20 {
            let answer = page(library, json!({"ref": "library:all"}));
            if answer["updating"] == false {
                return answer;
            }
        }
        panic!("the copy never stopped updating");
    }

    fn refs(answer: &Value) -> Vec<String> {
        answer["items"].as_array().unwrap().iter().map(|item| item["ref"].as_str().unwrap().to_string()).collect()
    }

    /// The generation and revision of an answer's `revision`.
    fn revision(answer: &Value) -> (i64, i64) {
        let text = answer["revision"].as_str().unwrap();
        let (generation, revision) = text.split_once(':').unwrap();
        (generation.parse().unwrap(), revision.parse().unwrap())
    }

    #[test]
    fn the_tree_has_library_and_six_children_in_order() {
        let tree = Library::navigation("en");
        let nodes = tree.as_array().unwrap();
        assert_eq!(nodes.len(), 1);
        let library = &nodes[0];
        assert_eq!(library["id"], "library");
        assert_eq!(library["title"], "Library");
        assert_eq!(library["icon"], "columns3");
        assert_eq!(library["ref"], "library:all");
        assert_eq!(library["layout"], "collection");
        let children = library["children"].as_array().unwrap();
        let ids: Vec<&str> = children.iter().map(|child| child["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["all", "profiles", "albums", "tracks", "playlists", "mixes"]);
        let icons: Vec<&str> = children.iter().map(|child| child["icon"].as_str().unwrap()).collect();
        assert_eq!(icons, ["stack2", "user", "disc", "music", "playlist", "broadcast"]);
        for child in children {
            assert_eq!(child["layout"], "collection", "{child}");
            assert_eq!(child["ref"], format!("library:{}", child["id"].as_str().unwrap()));
            assert!(!child["title"].as_str().unwrap().is_empty());
        }
        assert_eq!(children[5]["title"], "Mixes & Radios");
    }

    #[test]
    fn each_view_answers_the_collection_contract() {
        let setup = setup(collection());
        publish(&setup.library);
        for (view, _) in VIEWS {
            let id = view.id();
            let answer = page(&setup.library, json!({"ref": format!("library:{id}")}));
            assert_eq!(answer["title"], title(view, "en"), "{id}");
            assert_eq!(answer["library"], true, "{id}");
            assert_eq!(answer["view"], id);
            assert_eq!(answer["layout"], "collection", "{id}");
            assert_eq!(answer["query_ref"], format!("library:{id}"));
            assert_eq!(answer["kinds"], json!(view.kinds()), "{id}");
            let tabs = answer["tabs"].as_array().unwrap();
            assert_eq!(tabs.len(), 6, "{id}");
            let active: Vec<&Value> = tabs.iter().filter(|tab| tab["active"] == true).collect();
            assert_eq!(active.len(), 1, "{id}");
            assert_eq!(active[0]["ref"], format!("library:{id}"));
            assert_eq!(answer["show_tabs"], view == View::All, "{id}");
            let listed = !answer["items"].as_array().unwrap().is_empty();
            assert_eq!(listed, view != View::Mixes, "{id} lists its rows; this account saved no mixes");
            assert!(answer["next"].is_null(), "{id} fits one page");
            assert_eq!(answer["has_more"], false, "{id}");
            assert_eq!(revision(&answer).0, 1, "{id}");
            assert_eq!(answer["loading"], false, "{id}");
            assert_eq!(answer["updating"], false, "{id}");
            assert!(answer["sync_loaded"].is_null(), "{id} is not syncing");
            assert!(answer.get("refresh_after_ms").is_none(), "{id} is not updating");
            assert!(answer["error"].is_null(), "{id}");
            assert_eq!(answer["offline"], false, "{id}");
            assert!(answer["retry_after_ms"].is_null(), "{id}");
            for choice in ["owner", "folder", "mix_kind"] {
                assert_eq!(answer["filters"][choice], "all", "{id} {choice}");
            }
            assert_eq!(answer["filter_controls"], json!(filter_controls(view, "en", &[])), "{id}");
            assert_eq!(answer["order_options"], json!(order_options(view, "en")), "{id}");
            assert_eq!(answer["order"], orders(view)[0].value(), "{id}");
            assert_eq!(answer["actions"], json!({"favorite": true}), "{id}");
            assert_eq!(answer["playlist_edit"], view == View::Playlists, "{id}");
        }
        let kinds = |id: &str| page(&setup.library, json!({"ref": format!("library:{id}")}))["kinds"].clone();
        assert_eq!(kinds("all"), json!(["album", "track", "artist", "playlist"]));
        assert_eq!(kinds("profiles"), json!(["artist"]));
        assert_eq!(kinds("mixes"), json!(["playlist"]));
        let mut tracks = refs(&page(&setup.library, json!({"ref": "library:tracks"})));
        tracks.sort();
        assert_eq!(tracks, ["track:201", "track:202", "track:203", "track:204"]);
    }

    #[test]
    fn a_stale_cursor_answers_restart() {
        let setup = setup(collection());
        publish(&setup.library);
        let first = page(&setup.library, json!({"ref": "library:albums", "limit": 2}));
        assert_eq!(first["has_more"], true);
        let next = first["next"].as_str().unwrap().to_string();
        let second = page(&setup.library, json!({"ref": next, "limit": 2}));
        assert_eq!(second["items"].as_array().unwrap().len(), 2, "the cursor continues the same copy");
        setup.library.changed(Source::Albums);
        let republished = publish(&setup.library);
        assert_eq!(revision(&republished).0, 2, "the changed source was downloaded into a new copy");
        let failure = setup.library.page(&json!({"ref": next, "limit": 2}), "en").err().expect("the cursor is stale");
        assert_eq!(failure.code, -32010);
        let data = failure.data.expect("the failure says where to restart");
        assert_eq!(data["stale_cursor"], true, "the host restarts only a failure marked stale");
        assert_eq!(data["restart_ref"], Selection::link(View::Albums));
        let restarted = page(&setup.library, json!({"ref": data["restart_ref"], "limit": 2}));
        assert_eq!(restarted["items"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn an_unfavorited_album_leaves_its_view_at_once() {
        let setup = setup(collection());
        publish(&setup.library);
        let before = page(&setup.library, json!({"ref": "library:albums"}));
        assert!(refs(&before).contains(&"album:5".to_string()));
        setup.library.removed("album:5");
        let after = page(&setup.library, json!({"ref": "library:albums"}));
        assert!(!refs(&after).contains(&"album:5".to_string()), "{after}");
        assert_eq!(refs(&after).len(), refs(&before).len() - 1);
        let (generation_before, revision_before) = revision(&before);
        let (generation_after, revision_after) = revision(&after);
        assert_eq!(generation_after, generation_before);
        assert!(revision_after > revision_before, "the revision moves with the removal");
    }

    #[test]
    fn another_account_never_sees_the_previous_copy() {
        let setup = setup(collection());
        let published = publish(&setup.library);
        assert!(!refs(&published).is_empty());
        let copy_of_7 = setup.folder.path().join("library").join("7.sqlite");
        assert!(copy_of_7.is_file());
        setup.remote.set_offline();
        setup.client.session().account = json!({"user_id": "8", "access_token": "t", "expires": 9e12, "country": "US"});
        let other = page(&setup.library, json!({"ref": "library:all"}));
        assert!(refs(&other).is_empty(), "account 8 sees none of account 7's rows: {other}");
        assert_eq!(other["loading"], true);
        assert!(setup.folder.path().join("library").join("8.sqlite").is_file());
        setup.library.forget("7");
        assert!(!copy_of_7.exists(), "forgetting an account deletes its copy");
        let again = page(&setup.library, json!({"ref": "library:all"}));
        assert!(refs(&again).is_empty());
    }

    #[test]
    fn offline_with_a_copy_serves_it() {
        let setup = setup(collection());
        publish(&setup.library);
        setup.remote.set_offline();
        setup.library.changed(Source::Albums);
        let answer = page(&setup.library, json!({"ref": "library:albums"}));
        assert!(!refs(&answer).is_empty(), "the copy is served: {answer}");
        assert_eq!(answer["offline"], true, "{answer}");
        assert!(answer["error"].is_null(), "an error would make the host drop the rows: {answer}");
        assert_eq!(answer["loading"], false);
    }

    #[test]
    fn offline_with_a_copy_serves_it_when_the_token_cannot_be_refreshed() {
        let setup = setup(collection());
        publish(&setup.library);
        let copy = setup.library.copy("7").unwrap();
        copy.store.touch(crate::client::now() as i64 - 1000).unwrap();
        setup.remote.fail_token(Failure::new(UNREACHED));
        let calls = setup.remote.calls();
        let answer = page(&setup.library, json!({"ref": "library:albums"}));
        assert!(!refs(&answer).is_empty(), "the copy is served: {answer}");
        assert_eq!(answer["offline"], true, "{answer}");
        assert!(answer["error"].is_null(), "{answer}");
        assert_eq!(answer["updating"], true, "the round waits for Tidal: {answer}");
        assert!(setup.remote.readies() > 0, "the step checked the token before its first request");
        assert_eq!(setup.remote.calls(), calls, "nothing is asked without a token");
    }

    #[test]
    fn a_fresh_copy_is_served_without_touching_the_token() {
        let setup = setup(collection());
        publish(&setup.library);
        setup.remote.fail_token(Failure::new(UNREACHED));
        let readies = setup.remote.readies();
        let answer = page(&setup.library, json!({"ref": "library:albums"}));
        assert!(!refs(&answer).is_empty(), "{answer}");
        assert!(answer["error"].is_null(), "{answer}");
        assert_eq!(answer["offline"], false, "{answer}");
        assert_eq!(answer["updating"], false, "{answer}");
        assert_eq!(setup.remote.readies(), readies, "a step that asks Tidal nothing never checks the token");
    }

    #[test]
    fn a_signed_out_token_serves_the_copy_and_waits() {
        let setup = setup(collection());
        publish(&setup.library);
        let copy = setup.library.copy("7").unwrap();
        copy.store.touch(crate::client::now() as i64 - 1000).unwrap();
        setup.remote.fail_token(Failure::new("Sign in to Tidal first.").code(-32001).outcome("no token"));
        let calls = setup.remote.calls();
        let answer = page(&setup.library, json!({"ref": "library:albums"}));
        assert!(!refs(&answer).is_empty(), "the copy is still read: {answer}");
        assert!(answer["error"].is_null(), "with a copy the reply carries no error: {answer}");
        assert_eq!(answer["offline"], false);
        assert_eq!(answer["updating"], true, "the round waits for the account: {answer}");
        assert_eq!(answer["retry_after_ms"], 30_000);
        assert_eq!(lock(&copy.last).error.as_deref(), Some("Sign in to Tidal again."), "the sync keeps why");
        let readies = setup.remote.readies();
        let waiting = page(&setup.library, json!({"ref": "library:albums"}));
        assert!(waiting["retry_after_ms"].as_u64().unwrap() <= 30_000, "{waiting}");
        assert_eq!(setup.remote.readies(), readies, "the token is not checked inside the wait");
        assert_eq!(setup.remote.calls(), calls, "no sync step asks Tidal while the account waits");
    }

    #[test]
    fn a_reply_with_a_copy_never_carries_the_sync_error() {
        let setup = setup(collection());
        publish(&setup.library);
        let mut refusal = Failure::new("This account cannot access this content.");
        refusal.status = Some(403);
        setup.remote.refuse(Source::Albums, refusal);
        setup.library.changed(Source::Albums);
        let answer = publish(&setup.library);
        assert!(!refs(&answer).is_empty(), "{answer}");
        assert!(answer["error"].is_null(), "{answer}");
        assert_eq!(answer["updating"], false);
        let copy = setup.library.copy("7").unwrap();
        assert_eq!(lock(&copy.last).error.as_deref(), Some("This account cannot access this content."),
            "the round failed; only the reply leaves it out");
    }

    #[test]
    fn a_first_sync_that_publishes_no_rows_reaches_the_reply_translated() {
        // Mixes never fail today, so a first sync where every other source is
        // refused publishes a copy with no rows; the error is still told.
        let setup = setup(collection());
        let text = "Tidal did not accept the sign-in. Try again.";
        for source in Source::ALL.into_iter().filter(|source| *source != Source::Mixes) {
            let mut refusal = Failure::new(text);
            refusal.status = Some(403);
            setup.remote.refuse(source, refusal);
        }
        let mut answer = Value::Null;
        for _ in 0..20 {
            answer = setup.library.page(&json!({"ref": "library:all"}), "es").unwrap();
            if answer["updating"] == false {
                break;
            }
        }
        assert_eq!(answer["updating"], false, "{answer}");
        assert_eq!(revision(&answer).0, 1, "an empty copy was published: {answer}");
        assert!(refs(&answer).is_empty());
        assert_eq!(answer["error"], tr("es", text), "{answer}");
        assert_ne!(answer["error"], text, "the catalog translates it");
    }

    #[test]
    fn a_first_sync_waiting_for_a_sign_in_says_so() {
        let setup = setup(collection());
        setup.remote.fail_token(Failure::new("Sign in to Tidal first.").code(-32001).outcome("no token"));
        let held = page(&setup.library, json!({"ref": "library:all"}));
        assert_eq!(held["loading"], true, "nothing was published: {held}");
        assert!(held["error"].is_null(), "a new error is held back from one reply: {held}");
        assert_eq!(held["updating"], true, "the round waits for the account: {held}");
        assert_eq!(held["retry_after_ms"], 30_000);
        assert_eq!(held["refresh_after_ms"], 30_000, "the host asks again when the wait ends: {held}");
        let answer = page(&setup.library, json!({"ref": "library:all"}));
        assert_eq!(answer["error"], "Sign in to Tidal again.", "the next reply carries it: {answer}");
        assert_eq!(answer["updating"], true, "{answer}");
    }

    /// Asks for the first page until the sync reports an error; that reply.
    fn first_error(library: &Library) -> Value {
        let copy = library.copy("7").unwrap();
        for _ in 0..20 {
            let answer = page(library, json!({"ref": "library:all"}));
            if lock(&copy.last).error.is_some() {
                return answer;
            }
        }
        panic!("the sync never reported an error");
    }

    /// A reply that holds back a new error: nothing to show, still
    /// updating, and the host asked to come back in a second or more.
    fn assert_held(answer: &Value, case: &str) {
        assert!(answer["error"].is_null(), "{case}: {answer}");
        assert_eq!(answer["updating"], true, "{case}: {answer}");
        let retry = answer["retry_after_ms"].as_u64().unwrap_or(0);
        assert_eq!(answer["refresh_after_ms"].as_u64(), Some(retry.max(HELD_REFRESH_MS)), "{case}: {answer}");
    }

    #[test]
    fn a_new_error_is_held_back_from_one_reply_then_carried() {
        // A round that ended: every source but the mixes is refused, and the
        // copy published has no rows.
        let setup = setup(collection());
        let text = "This account cannot access this content.";
        for source in Source::ALL.into_iter().filter(|source| *source != Source::Mixes) {
            let mut refusal = Failure::new(text);
            refusal.status = Some(403);
            setup.remote.refuse(source, refusal);
        }
        let held = first_error(&setup.library);
        assert_held(&held, "ended");
        assert_eq!(held["refresh_after_ms"], 10_000, "the round's wait sets the pace: {held}");
        let carried = page(&setup.library, json!({"ref": "library:all"}));
        assert_eq!(carried["error"], text, "{carried}");
        assert_eq!(carried["updating"], false, "{carried}");
        let again = page(&setup.library, json!({"ref": "library:all"}));
        assert_eq!(again["error"], text, "the same error is not held back twice: {again}");

        // A different error later is held back once again.
        setup.remote.fail_token(Failure::new("Sign in to Tidal first.").code(-32001).outcome("no token"));
        let held = page(&setup.library, json!({"ref": "library:all", "refresh": true}));
        assert_held(&held, "account");
        assert_eq!(held["refresh_after_ms"], 30_000, "{held}");
        let carried = page(&setup.library, json!({"ref": "library:all"}));
        assert_eq!(carried["error"], "Sign in to Tidal again.", "{carried}");
    }

    #[test]
    fn a_copy_that_cannot_be_saved_holds_its_error_back_once() {
        let setup = setup(collection());
        let copy = setup.library.copy("7").unwrap();
        copy.store.fail_next("begin", Failure::new("Library copy: disk I/O error"));
        let held = first_error(&setup.library);
        assert_held(&held, "local");
        assert_eq!(held["loading"], true, "{held}");
        let carried = page(&setup.library, json!({"ref": "library:all"}));
        assert_eq!(carried["error"], "The library copy could not be saved.", "never the copy's own words: {carried}");
    }

    #[test]
    fn a_reply_without_an_error_clears_the_one_shown() {
        let setup = setup(collection());
        setup.remote.fail_token(Failure::new("Sign in to Tidal first.").code(-32001).outcome("no token"));
        assert_held(&page(&setup.library, json!({"ref": "library:all"})), "first");
        assert!(!page(&setup.library, json!({"ref": "library:all"}))["error"].is_null());
        let copy = setup.library.copy("7").unwrap();
        assert_eq!(lock(&copy.shown).as_deref(), Some("Sign in to Tidal again."));
        // The account answers again: a Refresh ends the wait and the first sync publishes.
        setup.remote.0.lock().unwrap().token = None;
        let mut answer = page(&setup.library, json!({"ref": "library:all", "refresh": true}));
        for _ in 0..20 {
            if answer["updating"] == false {
                break;
            }
            answer = page(&setup.library, json!({"ref": "library:all"}));
        }
        assert_eq!(answer["updating"], false, "{answer}");
        assert!(answer["error"].is_null(), "{answer}");
        assert!(lock(&copy.shown).is_none(), "a reply without an error clears it");
    }

    #[test]
    fn a_change_runs_a_round_inside_a_failed_rounds_wait() {
        let setup = setup(collection());
        publish(&setup.library);
        let mut refusal = Failure::new("This account cannot access this content.");
        refusal.status = Some(403);
        setup.remote.refuse(Source::Tracks, refusal);
        setup.library.changed(Source::Tracks);
        let failed = publish(&setup.library);
        assert!(failed["retry_after_ms"].as_u64().is_some_and(|ms| ms > 0), "the failed round waits: {failed}");
        let calls = setup.remote.calls();
        page(&setup.library, json!({"ref": "library:albums"}));
        assert_eq!(setup.remote.calls(), calls, "inside the wait nothing is asked");
        setup.remote.0.lock().unwrap().albums.insert(0, album(7));
        setup.library.changed(Source::Albums);
        publish(&setup.library);
        assert!(setup.remote.calls() > calls, "the change ran a round at once");
        let albums = page(&setup.library, json!({"ref": "library:albums"}));
        assert!(refs(&albums).contains(&"album:7".to_string()), "the new favorite shows up: {albums}");
    }

    #[test]
    fn a_locked_progress_still_says_updating() {
        let setup = setup(collection());
        let first = page(&setup.library, json!({"ref": "library:all"}));
        assert_eq!(first["updating"], true, "the first sync is under way: {first}");
        let copy = setup.library.copy("7").unwrap();
        let calls = setup.remote.calls();
        let _held = copy.progress.lock().unwrap();
        let answer = page(&setup.library, json!({"ref": "library:all"}));
        assert_eq!(answer["updating"], true, "{answer}");
        assert_eq!(answer["refresh_after_ms"], 250, "{answer}");
        assert!(answer["error"].is_null(), "{answer}");
        assert_eq!(setup.remote.calls(), calls);
    }

    #[test]
    fn the_tidal_remote_checks_the_signed_in_token() {
        let setup = setup(collection());
        let remote = TidalRemote::new(setup.client.clone(), "7");
        assert!(remote.ready().is_ok(), "a current token needs no refresh");
        setup.client.session().account = json!({"user_id": "7", "country": "US"});
        let failure = remote.ready().err().expect("no token, no check");
        assert_eq!(failure.code, -32001);
        assert_eq!(failure.outcome, Some("no token"));
    }

    #[test]
    fn a_cursor_page_starts_no_round() {
        let setup = setup(collection());
        publish(&setup.library);
        let first = page(&setup.library, json!({"ref": "library:albums", "limit": 2}));
        let next = first["next"].as_str().unwrap().to_string();
        let copy = setup.library.copy("7").unwrap();
        copy.store.touch(crate::client::now() as i64 - 1000).unwrap();
        let calls = setup.remote.calls();
        let second = page(&setup.library, json!({"ref": next, "limit": 2}));
        assert_eq!(second["items"].as_array().unwrap().len(), 2);
        assert_eq!(setup.remote.calls(), calls, "a due check waits for a first page");
        page(&setup.library, json!({"ref": "library:albums", "limit": 2}));
        assert!(setup.remote.calls() > calls, "a first page checks the copy");
    }

    #[test]
    fn a_step_under_way_elsewhere_is_not_waited_for() {
        let setup = setup(collection());
        publish(&setup.library);
        let copy = setup.library.copy("7").unwrap();
        copy.store.touch(crate::client::now() as i64 - 1000).unwrap();
        let calls = setup.remote.calls();
        let _held = copy.progress.lock().unwrap();
        let answer = page(&setup.library, json!({"ref": "library:albums"}));
        assert!(!refs(&answer).is_empty(), "the copy is served as it is: {answer}");
        assert_eq!(answer["updating"], true);
        assert!(answer["refresh_after_ms"].as_u64().unwrap() >= 250);
        assert_eq!(setup.remote.calls(), calls, "no step runs while another one holds the account");
    }

    #[test]
    fn sync_loaded_is_a_number_only_while_a_sync_is_in_progress() {
        let setup = setup(collection());
        let syncing = page(&setup.library, json!({"ref": "library:all"}));
        assert_eq!(syncing["updating"], true, "{syncing}");
        assert!(syncing["sync_loaded"].is_u64(), "a sync in progress counts what it loaded: {syncing}");
        let idle = publish(&setup.library);
        assert_eq!(idle["updating"], false, "{idle}");
        assert!(idle["sync_loaded"].is_null(), "a published, idle library has no count: {idle}");
    }

    #[test]
    fn a_first_sync_reports_loading_and_progress() {
        let setup = setup(collection());
        let answer = page(&setup.library, json!({"ref": "library:all"}));
        assert_eq!(answer["loading"], true, "{answer}");
        assert_eq!(answer["updating"], true, "{answer}");
        assert!(answer["sync_loaded"].as_u64().unwrap() > 0, "{answer}");
        assert!(answer["refresh_after_ms"].as_u64().unwrap() >= 250, "{answer}");
        assert!(refs(&answer).is_empty(), "nothing is listed before the copy is published");
    }

    #[test]
    fn a_signed_out_account_is_asked_to_sign_in() {
        let setup = setup(collection());
        setup.client.session().account = json!({});
        let failure = setup.library.page(&json!({"ref": "library:all"}), "en").err().expect("no account, no copy");
        assert_eq!(failure.code, -32001);
        assert!(!setup.folder.path().join("library").exists(), "no copy is created without an account");
    }

    #[test]
    fn a_change_never_creates_a_copy() {
        let setup = setup(collection());
        setup.library.changed(Source::Albums);
        setup.library.removed("album:5");
        assert!(!setup.folder.path().join("library").exists());
    }

    #[test]
    fn a_page_the_user_opens_looks_up_two_pictures_at_most() {
        let mut fake = collection();
        fake.artists = (1..=20)
            .map(|n| json!({"created": ADDED, "item": {"id": 100 + n, "name": format!("Artist {n}"), "picture": null}}))
            .collect();
        let setup = setup(fake);
        publish(&setup.library);
        let calls = setup.remote.calls();
        let answer = page(&setup.library, json!({"ref": "library:profiles"}));
        assert_eq!(answer["updating"], false, "{answer}");
        assert_eq!(setup.remote.calls() - calls, OPEN_PICTURE_REQUESTS, "the page asked Tidal for two pictures only");
    }

    #[test]
    fn a_copy_that_cannot_be_opened_is_created_again() {
        let setup = setup(collection());
        let folder = setup.folder.path().join("library");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("7.sqlite"), b"not a database, only bytes that mean nothing to SQLite ".repeat(80)).unwrap();
        let answer = page(&setup.library, json!({"ref": "library:all"}));
        assert!(answer["error"].is_null(), "{answer}");
        assert_eq!(answer["loading"], true, "the collection downloads again: {answer}");
        let published = publish(&setup.library);
        assert!(!refs(&published).is_empty(), "the new copy is filled and read: {published}");
    }

    #[test]
    fn a_copy_that_cannot_be_created_again_says_so_translated() {
        let setup = setup(collection());
        // A folder where the copy's file goes: it can be neither opened nor deleted.
        let blocked = setup.folder.path().join("library").join("7.sqlite");
        std::fs::create_dir_all(blocked.join("inside")).unwrap();
        let failure = setup.library.page(&json!({"ref": "library:all"}), "es").err().expect("no copy, no page");
        assert_eq!(failure.message, tr("es", UNOPENABLE));
        assert_ne!(failure.message, UNOPENABLE, "the catalog translates it");
        assert!(!failure.message.contains("Library copy"), "never SQLite's own words: {}", failure.message);
    }

    #[test]
    fn a_copy_that_cannot_be_read_is_created_again() {
        let setup = setup(collection());
        publish(&setup.library);
        let broken = setup.library.copy("7").unwrap();
        broken.store.fail_next("query", Failure::new("Library copy: database disk image is malformed"));
        let answer = page(&setup.library, json!({"ref": "library:albums"}));
        assert!(answer["error"].is_null(), "never SQLite's own words: {answer}");
        assert_eq!(answer["loading"], true, "a new copy downloads the collection again: {answer}");
        let copy = setup.library.copy("7").unwrap();
        assert!(!Arc::ptr_eq(&copy, &broken), "the copy was replaced");
        assert!(broken.store.status().is_err(), "the broken copy let go of its file before it was deleted");
        let published = publish(&setup.library);
        assert!(!refs(&published).is_empty(), "{published}");
    }
}
