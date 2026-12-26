//! Native JSON-RPC source operations, separate from host UI and audio policy.

use crate::account::Account;
use crate::catalog::Catalog;
use crate::client::Client;
use crate::credits::Credits;
use crate::favorites::Favorites;
use crate::items::card;
use crate::json::{at, str_at, text};
use crate::library::rows::{source_of, Source};
use crate::library::Library;
use crate::links::link_target;
use crate::lyrics::track_lyrics;
use crate::playlists::Playlists;
use crate::reporting::Reports;
use crate::state::{create_private_dir, Cache, Failure, Result};
use crate::streaming::{normalization, Streams};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

pub struct Service {
    client: Arc<Client>,
    cache: Arc<Cache>,
    account: Arc<Account>,
    catalog: Arc<Catalog>,
    playlists: Playlists,
    reports: Arc<Reports>,
    favorites: Favorites,
    streams: Streams,
    library: Library,
    locale: Mutex<String>,
    gate: RwLock<()>,
}

impl Service {
    pub fn new(data: &Path) -> std::io::Result<Service> {
        create_private_dir(data)?;
        let client = Arc::new(Client::new(data));
        let cache = Arc::new(Cache::default());
        let account = Arc::new(Account::new(client.clone(), data));
        let credits = Arc::new(Credits::new(client.clone(), data));
        let catalog = Arc::new(Catalog::new(client.clone(), cache.clone(), Some(credits)));
        let playlists = Playlists::new(client.clone(), catalog.clone());
        let reports = Arc::new(Reports::new(data, client.clone()));
        let favorites = Favorites::new(client.clone());
        let streams = Streams::new(client.clone(), account.clone())?;
        let library = Library::new(data, client.clone());
        reports.start();
        Ok(Service { client, cache, account, catalog, playlists, reports, favorites, streams, library,
            locale: Mutex::new("en".into()), gate: RwLock::new(()) })
    }

    pub fn handle(&self, method: &str, params: &Value) -> Result<Value> {
        // A stream already resolved is read as its port serves it: without a
        // token and without waiting for a sign-in, which a player cannot do.
        if method == "stream.read" {
            return self.streams.read(params);
        }
        // Signing in or out waits for running calls and holds new ones. Asking
        // whether a code was approved can take seconds, so it does not.
        let polling = method == "settings.submit" && str_at(params, "action") == "poll";
        if (method == "settings.submit" && !polling) || method == "auth.logout" {
            let _exclusive = self.gate.write().unwrap_or_else(|poisoned| poisoned.into_inner());
            self.dispatch(method, params)
        } else {
            let _shared = self.gate.read().unwrap_or_else(|poisoned| poisoned.into_inner());
            self.dispatch(method, params)
        }
    }

    fn locale(&self) -> String {
        self.locale.lock().unwrap().clone()
    }

    fn dispatch(&self, method: &str, params: &Value) -> Result<Value> {
        match method {
            "initialize" => {
                let locale = match at(params, "locale") { Value::Null => "en".to_string(), other => text(other) };
                let features = at(params, "features");
                self.catalog.set_locale(&locale.replace('-', "_"));
                self.catalog.set_subtabs(at(features, "page_subtabs").as_u64() == Some(1));
                self.catalog.set_collections(collection_pages(features));
                let capabilities = capabilities(features, &locale);
                *self.locale.lock().unwrap() = locale;
                return Ok(json!({"protocol": 1, "capabilities": capabilities}));
            }
            "auth.status" => return Ok(self.account.status()),
            // Opening the page also asks about a code that waits, so it can end a sign-in.
            "settings.open" | "auth.login" | "settings.submit" => {
                let previous = self.client.user();
                let submitted = method == "settings.submit";
                let answer = if submitted { self.account.submit(params, &self.locale()) } else { self.account.open(&self.locale()) };
                if !submitted && self.client.user() == previous {
                    return Ok(answer);
                }
                self.cache.clear();
                self.catalog.forget_playlists();
                self.favorites.clear();
                let current = self.client.user();
                if current.is_empty() {
                    self.streams.clear();
                    self.reports.clear();
                }
                if !previous.is_empty() && previous != current {
                    self.library.forget(&previous);
                }
                return Ok(answer);
            }
            "auth.logout" => {
                let previous = self.client.user();
                self.client.logout();
                self.library.forget(&previous);
                self.account.reset();
                self.cache.clear();
                self.catalog.forget_playlists();
                self.streams.clear();
                self.reports.clear();
                self.favorites.clear();
                return Ok(json!({"signed_in": false}));
            }
            "inspect" => return Ok(json!({"settings_pages": ["account"]})),
            "reporting.status" => return Ok(self.reports.status()),
            "playback.event" => return self.reports.event(params),
            // A link of this source, as what to open; null for any other.
            "link.resolve" => return Ok(link_target(str_at(params, "url"))),
            // The collection pages answer from the local copy, even when the
            // token cannot be refreshed; the library checks it itself.
            "page.get" if self.catalog.collections() && str_at(params, "ref").starts_with("library:") => {
                return self.library.page(params, &self.locale());
            }
            _ => {}
        }
        self.client.token()?;
        let mut result = match method {
            "home" => self.catalog.discover("discover:home"),
            "page.get" => {
                let mut result = self.catalog.page(params)?;
                let history = self.reports.history(20);
                if str_at(params, "ref") == "discover:foryou" && !history.is_empty() {
                    if !result["shelves"].is_array() {
                        result["shelves"] = json!([]);
                    }
                    result["shelves"].as_array_mut().unwrap().insert(0,
                        json!({"id": "chilpa-history", "title": crate::i18n::tr(&self.locale(), "Recently played in Chilpa"), "kind": "track", "items": history}));
                }
                Ok(result)
            }
            "library.list" => self.catalog.library(params),
            "search" => self.catalog.search(params),
            "album.get" => self.catalog.album(params),
            "artist.get" => self.catalog.artist(params),
            "playlist.get" => self.catalog.playlist(params),
            "track.get" => self.catalog.track(params),
            "track.quality" => return self.catalog.track_quality(params, &self.account.quality()),
            "track.lyrics" => return track_lyrics(&self.catalog, params),
            "track.resolve" => return self.resolve(params),
            "page.action" | "favorites.set" => {
                let mut params = params.clone();
                if method == "favorites.set" {
                    params["action"] = json!("favorite");
                }
                let result = self.playlists.action(&params);
                match invalidation(str_at(&params, "action")) {
                    Invalidation::Nothing => {}
                    Invalidation::Favorites => {
                        self.cache.remove_where(is_favorites_key);
                        self.settle_favorites(&params, &result);
                    }
                    Invalidation::Everything => {
                        self.cache.clear();
                        self.settle_favorites(&params, &result);
                    }
                }
                settle_library(&self.library, &params, &result);
                return result;
            }
            _ => Err(Failure::new("Unknown plugin operation.").code(-32601)),
        }?;
        if at(params, "refresh") == true {
            self.favorites.clear();
        }
        self.favorites.decorate(&mut result);
        if method == "library.list" {
            crate::favorites::listed(&mut result, match at(params, "kind") { Value::Null => "albums", other => other.as_str().unwrap_or_default() });
        }
        Ok(result)
    }

    fn settle_favorites(&self, params: &Value, result: &Result<Value>) {
        if str_at(params, "action") == "favorite" && result.is_ok() {
            self.favorites.changed(str_at(params, "ref"), at(params, "on") == &json!(true));
        } else {
            self.favorites.clear();
        }
    }

    fn resolve(&self, params: &Value) -> Result<Value> {
        let mut result = self.streams.resolve(params)?;
        let reference = str_at(params, "ref");
        let base = reference.split('@').next().unwrap_or("");
        let key = base.split_once(':').map(|(_, key)| key).unwrap_or("");
        let raw = self.catalog.get(&format!("tracks/{key}"), &json!({}))?;
        let track = card(&raw, Some("track"), "");
        if result["normalization"].is_null() {
            result["normalization"] = normalization(&json!({}), &raw);
        }
        let mut reporting = result.as_object_mut().and_then(|fields| fields.shift_remove("reporting")).unwrap_or_else(|| json!({}));
        if let Some((kind, id)) = crate::reporting::source(reference) {
            reporting["source_type"] = json!(kind);
            reporting["source_id"] = json!(id);
        }
        result["resolution_id"] = json!(self.reports.ticket(track, reporting)?);
        Ok(result)
    }

    pub fn close(&self) {
        self.reports.close();
        self.streams.close();
    }
}

/// Brings the local copy of the collection in line with an action that
/// succeeded. An entry taken out of the favorites leaves it at once; anything
/// else the action changed is downloaded again at the next sync step. An
/// action that failed changed nothing: it neither marks a source nor ends a
/// wait of the sync.
fn settle_library(library: &Library, params: &Value, result: &Result<Value>) {
    if result.is_err() {
        return;
    }
    let action = str_at(params, "action");
    let reference = str_at(params, "ref");
    if action == "favorite" {
        if at(params, "on") != &json!(true) {
            library.removed(reference);
        } else if let Some(source) = source_of(reference) {
            library.changed(source);
        }
    } else if invalidation(action) == Invalidation::Everything
        && (action.starts_with("playlist.") || action.starts_with("folder."))
    {
        library.changed(Source::Playlists);
    }
}

/// Whether the host draws the plugin's own sidebar tree and collection pages.
fn collection_pages(features: &Value) -> bool {
    at(features, "source_navigation").as_u64() == Some(1) && at(features, "collection_pages").as_u64() == Some(1)
}

/// What the plugin offers a host with `features`. A host without the sidebar
/// tree and collection pages gets the navigation it always had.
fn capabilities(features: &Value, locale: &str) -> Value {
    let mut capabilities = json!({"auth": "browser", "home": true,
        "navigation": {"discover": "Music", "library": "Collection", "albums": "Albums"},
        "library": ["albums", "tracks", "artists", "playlists"], "pages": true, "genre_discovery": 1,
        "playlist_edit": true, "track_quality": true, "search": true, "scene_search_limit": 1000,
        "resolve": true, "favorites": true, "playback_events": 1, "track_lyrics": 1, "stream_read": 1});
    if collection_pages(features) {
        capabilities["source_navigation"] = Library::navigation(locale);
    }
    capabilities
}

/// What an action leaves stale in the page cache.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Invalidation {
    Everything,
    Favorites,
    Nothing,
}

fn invalidation(action: &str) -> Invalidation {
    match action {
        "playlist.search" => Invalidation::Nothing,
        "favorite" => Invalidation::Favorites,
        _ => Invalidation::Everything,
    }
}

/// Cache keys a favorite changes: the user's favorites listings, and the v2
/// collection listing that a favorited playlist also lands in.
fn is_favorites_key(key: &str) -> bool {
    key.contains("/favorites") || key.contains("my-collection")
}

#[cfg(test)]
mod invalidation_tests {
    use super::*;

    #[test]
    fn a_favorite_keeps_cached_pages() {
        assert_eq!(invalidation("favorite"), Invalidation::Favorites);
        assert_eq!(invalidation("playlist.search"), Invalidation::Nothing);
        assert_eq!(invalidation("playlist.create"), Invalidation::Everything);
        use crate::catalog::{cache_key, PLAYLISTS_SNAPSHOT};
        let params = json!({"limit": 50}).to_string();
        assert!(is_favorites_key(&cache_key(&["7", PLAYLISTS_SNAPSHOT])));
        assert!(is_favorites_key(&cache_key(&["7", "my-collection/playlists/folders", &params, "v2"])));
        assert!(is_favorites_key(&cache_key(&["7", "users/7/favorites/albums", &params, "v1"])));
        assert!(!is_favorites_key(&cache_key(&["7", "albums/9", &params, "v1"])));
    }
}

#[cfg(test)]
mod capability_tests {
    use super::*;

    #[test]
    fn old_hosts_keep_todays_navigation() {
        let today = json!({"discover": "Music", "library": "Collection", "albums": "Albums"});
        for features in [json!({}), Value::Null, json!({"source_navigation": 1}), json!({"collection_pages": 1}),
                         json!({"source_navigation": 0, "collection_pages": 1})] {
            let old = capabilities(&features, "en");
            assert!(old.get("source_navigation").is_none(), "{features}");
            assert_eq!(old["navigation"], today, "{features}");
            assert_eq!(old["navigation"]["library"], "Collection");
            assert!(!collection_pages(&features), "{features}");
        }
        let features = json!({"source_navigation": 1, "collection_pages": 1, "page_subtabs": 1});
        let new = capabilities(&features, "en");
        assert!(collection_pages(&features));
        assert_eq!(new["source_navigation"], Library::navigation("en"));
        assert_eq!(new["navigation"], today, "the sections the tree does not replace keep their names");
        assert_eq!(new["library"], json!(["albums", "tracks", "artists", "playlists"]));
    }

    #[test]
    fn every_host_is_told_streams_can_be_read_through_the_channel() {
        for features in [json!({}), Value::Null, json!({"stream_read": 1})] {
            assert_eq!(capabilities(&features, "en")["stream_read"], 1, "{features}");
        }
    }
}

#[cfg(test)]
mod stream_read_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_stream_read_does_not_wait_for_a_sign_in() {
        let folder = tempfile::tempdir().unwrap();
        let service = Arc::new(Service::new(folder.path()).unwrap());
        let signing_in = service.gate.write().unwrap();
        let (answered, answer) = std::sync::mpsc::channel();
        let reading = service.clone();
        let reader = std::thread::spawn(move || {
            let params = json!({"url": "http://127.0.0.1:1/unknown", "offset": 0, "length": 10});
            let _ = answered.send(reading.handle("stream.read", &params).map_err(|failure| failure.status));
        });
        let read = answer.recv_timeout(Duration::from_secs(5));
        drop(signing_in);
        reader.join().unwrap();
        assert_eq!(read.expect("answered while the sign-in held every other call").unwrap_err(), Some(404));
        service.close();
    }
}

#[cfg(test)]
mod library_tests {
    use super::*;
    use crate::library::store::Store;
    use std::collections::BTreeSet;

    const ACCOUNT: &str = r#"{"user_id":"7","access_token":"t","expires":9e12,"country":"US"}"#;

    #[test]
    fn a_failed_action_does_not_end_a_wait() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("account.json"), ACCOUNT).unwrap();
        drop(Store::open(folder.path(), "7").unwrap());
        let library = Library::new(folder.path(), Arc::new(Client::new(folder.path())));
        let failed: Result<Value> = Err(Failure::new("Tidal could not be reached. Try again."));
        for on in [true, false] {
            settle_library(&library, &json!({"action": "favorite", "ref": "album:5", "on": on}), &failed);
        }
        settle_library(&library, &json!({"action": "playlist.rename", "ref": "playlist:p", "title": "x"}), &failed);
        settle_library(&library, &json!({"action": "folder.delete", "ref": "folder:x"}), &failed);
        assert!(library.pending_changes().is_empty(), "a failed action marks nothing to download again");

        let done: Result<Value> = Ok(json!({}));
        settle_library(&library, &json!({"action": "favorite", "ref": "album:5", "on": true}), &done);
        settle_library(&library, &json!({"action": "playlist.rename", "ref": "playlist:p", "title": "x"}), &done);
        assert_eq!(library.pending_changes(), BTreeSet::from([Source::Albums, Source::Playlists]));
    }
}
