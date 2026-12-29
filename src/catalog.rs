//! The catalog renders through the host's existing views and navigation.

use crate::client::Client;
use crate::credits::Credits;
use crate::descriptions::description;
use crate::folders::collection as folder_collection;
use crate::i18n::{tr, tr_with};
use crate::library::selection::{Selection, View};
use crate::items::{card, header_card, ident, record_card, reference, shelf, unbox};
use crate::json::{at, dumps_spaced, first, fold, int_at, list_at, param_int, quote_all, sha256_hex, str_at, text, truthy, unquote};
use crate::playlist_items::PlaylistItems;
use crate::state::{Cache, Failure, Result};
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};

pub const DECADES: [&str; 7] = ["1950s", "1960s", "1970s", "1980s", "1990s", "2000s", "2010s"];

/// An artist's release groups: the part of the page reference, the title its
/// shelf and its own page carry, and the provider's filter.
const RELEASE_GROUPS: [(&str, &str, Option<&str>); 3] = [
    ("albums", "Albums", None),
    ("singles", "EPs & Singles", Some("EPSANDSINGLES")),
    ("appears", "Appears on", Some("COMPILATIONS")),
];

/// Rows of an artist's full top tracks page.
const TOP_TRACKS_PAGE: i64 = 100;

fn recent_genre_albums(albums: Vec<Value>, today: chrono::NaiveDate, limit: usize) -> Vec<Value> {
    let earliest = today - chrono::Days::new(180);
    let mut dated: Vec<_> = albums.into_iter().filter_map(|album| {
        let date = chrono::NaiveDate::parse_from_str(str_at(&album, "release_date").get(..10)?, "%Y-%m-%d").ok()?;
        (earliest <= date && date <= today).then_some((date, album))
    }).collect();
    dated.sort_by_key(|(date, _)| std::cmp::Reverse(*date));
    dated.into_iter().take(limit).map(|(_, album)| album).collect()
}

pub struct Catalog {
    pub client: Arc<Client>,
    pub cache: Arc<Cache>,
    pub credits: Option<Arc<Credits>>,
    locale: Mutex<String>,
    /// Whether the host draws a page's linked pages on a line under its tabs.
    subtabs: std::sync::atomic::AtomicBool,
    /// Whether the host opens the plugin's own collection pages and sidebar tree.
    collections: std::sync::atomic::AtomicBool,
    /// Playlist tracks, kept while their playlist has not changed.
    playlist_items: PlaylistItems,
}

/// Cache name of the Library playlists snapshot. It carries "my-collection"
/// so a favorite, which changes that listing, drops it with the other
/// collection keys.
pub(crate) const PLAYLISTS_SNAPSHOT: &str = "my-collection-snapshot";

pub(crate) fn cache_key(parts: &[&str]) -> String {
    parts.join("\u{1f}")
}

fn values(rows: &Value) -> Vec<Value> {
    rows.as_array().cloned().unwrap_or_default()
}

impl Catalog {
    pub fn new(client: Arc<Client>, cache: Arc<Cache>, credits: Option<Arc<Credits>>) -> Catalog {
        Catalog { client, cache, credits, locale: Mutex::new("en_US".into()), subtabs: Default::default(),
            collections: Default::default(), playlist_items: PlaylistItems::default() }
    }

    /// The name the playlist store gives a playlist of the signed-in user,
    /// the same when reading and when forgetting it. It is also the name of
    /// the playlist's tracks in the five-minute cache, which adds the version
    /// when there is one.
    fn playlist_items_key(&self, key: &str) -> String {
        cache_key(&[&self.client.user(), "playlist-tracks", key])
    }

    /// Drops what is kept of a playlist the user just edited: its tracks in
    /// the store and their five-minute copies, whatever their version.
    pub fn forget_playlist(&self, key: &str) {
        let name = self.playlist_items_key(key);
        let versions = format!("{name}\u{1f}");
        self.cache.remove_where(|cached| cached == name || cached.starts_with(&versions));
        self.playlist_items.forget(&name);
    }

    /// Drops every kept playlist's tracks, at a sign-out or a change of account.
    pub fn forget_playlists(&self) {
        self.playlist_items.clear();
    }

    /// The version of a playlist: its last update, or its ETag when the
    /// metadata `raw` carries none, with its track count and the time of its
    /// last added track. Empty when there is neither a last update nor an
    /// ETag, and then its tracks are not kept.
    fn playlist_version(&self, key: &str, raw: &Value) -> String {
        let updated = text(at(unbox(raw), "lastUpdated"));
        if !updated.is_empty() {
            return playlist_version_of(&updated, raw);
        }
        let path = format!("playlists/{key}");
        let etag = self.cache.get(&cache_key(&[&self.client.user(), "playlist-etag", key]), || {
            self.client.request(&path, &json!({}), "GET", None, None, false, None).map(|(_, etag)| json!(etag))
        }).map(|etag| text(&etag)).unwrap_or_default();
        playlist_version_of(&etag, raw)
    }

    pub fn set_locale(&self, locale: &str) {
        *self.locale.lock().unwrap() = locale.to_string();
    }

    pub fn set_subtabs(&self, supported: bool) {
        self.subtabs.store(supported, std::sync::atomic::Ordering::Relaxed);
    }

    fn subtabs(&self) -> bool {
        self.subtabs.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_collections(&self, on: bool) {
        self.collections.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn collections(&self) -> bool {
        self.collections.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Gives a page's linked pages their own line when the host has one;
    /// otherwise they follow its tabs as before.
    fn place_links(&self, document: &mut Value, mut tabs: Vec<Value>, links: Vec<Value>) {
        if self.subtabs() {
            if !links.is_empty() {
                // The line of links belongs to a page of shelves: a flat listing becomes its one shelf.
                if !document["shelves"].is_array() {
                    let rows = list_at(document, "items").to_vec();
                    let kind = rows.first().map(|row| text(at(row, "kind"))).filter(|kind| !kind.is_empty()).unwrap_or_else(|| "album".into());
                    if let Some(fields) = document.as_object_mut() { fields.remove("items"); }
                    document["shelves"] = if rows.is_empty() { json!([]) } else { json!([shelf("items", "", &kind, rows, None)]) };
                }
                document["subtabs"] = json!(links);
            }
        } else {
            tabs.extend(links);
        }
        if tabs.is_empty() { if let Some(fields) = document.as_object_mut() { fields.remove("tabs"); } } else { document["tabs"] = json!(tabs); }
    }

    /// The discovery menu. A tab that only links carries its pages, so a host with
    /// a line for them opens it without leaving a page drawn as shelves.
    fn menu(&self, locale: &str, active: &str, params: &Value, shelved: bool) -> Vec<Value> {
        let mut menu = discover_tabs(locale, active);
        if !(shelved && self.subtabs()) { return menu; }
        for (tab, path) in [("genres", "pages/genre_page"), ("moods", "pages/moods_page")] {
            if tab == active { continue; }
            let Ok(value) = self.get(path, params) else { continue };
            let mut links = list_at(&self.document(&value, path), "tabs").to_vec();
            offered(tab, &mut links);
            let rows = linked_pages(tab, &links, None, false).map(|(rows, _)| rows).unwrap_or_default();
            if rows.is_empty() { continue; }
            if let Some(row) = menu.iter_mut().find(|row| row["ref"] == format!("discover:{tab}")) { row["pages"] = json!(rows); }
        }
        menu
    }

    pub fn locale(&self) -> String {
        self.locale.lock().unwrap().clone()
    }

    fn cached(&self, path: &str, params: &Value, v2: bool) -> Result<Value> {
        let user = self.client.user();
        let key = cache_key(&[&user, path, &params.to_string(), if v2 { "v2" } else { "v1" }]);
        self.cache.get(&key, || self.client.request(path, params, "GET", None, None, v2, None).map(|reply| reply.0))
    }

    pub fn get(&self, path: &str, params: &Value) -> Result<Value> {
        self.cached(path, params, false)
    }

    pub fn get_v2(&self, path: &str, params: &Value) -> Result<Value> {
        self.cached(path, params, true)
    }

    fn all_cached(&self, name: &str, key: &str, path: &str) -> Result<Vec<Value>> {
        let user = self.client.user();
        let value = self.cache.get(&cache_key(&[&user, name, key]), || self.client.all(path).map(Value::Array))?;
        Ok(values(&value))
    }

    pub fn rows(&self, raw: &Value, kind: Option<&str>) -> Vec<Value> {
        let items: &[Value] = match raw {
            Value::Object(_) => list_at(raw, "items"),
            Value::Array(items) => items,
            _ => &[],
        };
        let user = self.client.user();
        items.iter().filter(|v| v.is_object() && !ident(unbox(v)).is_empty() && text(at(v, "type")).to_lowercase() != "video")
            .map(|v| card(v, kind, &user)).collect()
    }

    pub fn library(&self, params: &Value) -> Result<Value> {
        let user = self.client.user();
        let kind = match at(params, "kind") { Value::Null => "albums".to_string(), other => text(other) };
        let offset = param_int(params, "offset", 0)?.max(0);
        let limit = param_int(params, "limit", 100)?.clamp(1, 500);
        if !["albums", "artists", "tracks", "playlists"].contains(&kind.as_str()) {
            return Err(Failure::invalid("Invalid library category."));
        }
        if kind == "playlists" {
            let snapshot = self.cache.get(&cache_key(&[&user, PLAYLISTS_SNAPSHOT]), || folder_collection(self))?;
            let items = list_at(&snapshot, "items");
            let start = (offset as usize).min(items.len());
            let end = (offset as usize).saturating_add(limit as usize).min(items.len());
            return Ok(json!({"items": items[start..end].to_vec(), "total": items.len(), "folders": at(&snapshot, "folders")}));
        }
        let path = format!("users/{user}/favorites/{kind}");
        // A host page may exceed the provider's limit. Preserve all requested rows.
        let (mut rows, mut total) = (Vec::new(), 0i64);
        while (rows.len() as i64) < limit {
            let count = 100.min(limit - rows.len() as i64);
            let page = self.get(&path, &json!({"limit": count, "offset": offset + rows.len() as i64, "order": "DATE", "orderDirection": "DESC"}))?;
            let batch = list_at(&page, "items").to_vec();
            total = int_at(&page, "totalNumberOfItems", offset + rows.len() as i64 + batch.len() as i64);
            let short = (batch.len() as i64) < count;
            rows.extend(batch);
            if short || offset + rows.len() as i64 >= total {
                break;
            }
        }
        if let Some(credits) = &self.credits {
            if kind == "albums" || kind == "tracks" {
                credits.metadata.remember(&user, &rows, &kind, false, false, None);
            }
        }
        let mut items = self.rows(&Value::Array(rows), Some(&kind[..kind.len() - 1]));
        if let Some(credits) = &self.credits {
            credits.enrich(&mut items, &kind, &user);
        }
        if kind == "tracks" {
            items = track_context(items, "favorites:MY_TRACKS");
        }
        Ok(json!({"items": items, "total": total}))
    }

    pub fn search(&self, params: &Value) -> Result<Value> {
        let text_query = text(at(params, "text")).trim().to_string();
        let keys = ["albums", "artists", "tracks", "playlists"];
        if text_query.is_empty() {
            return Ok(json!({"albums": [], "artists": [], "tracks": [], "playlists": []}));
        }
        let limit = param_int(params, "limit", 20)?.clamp(1, 100);
        let offset = param_int(params, "offset", 0)?.max(0);
        let result = self.get("search", &json!({"query": text_query, "limit": limit, "offset": offset, "types": "ALBUMS,ARTISTS,TRACKS,PLAYLISTS"}))?;
        let mut answer = Map::new();
        let mut totals = Map::new();
        for key in keys {
            let rows = self.rows(at(&result, key), Some(&key[..key.len() - 1]));
            totals.insert(key.into(), json!(int_at(at(&result, key), "totalNumberOfItems", rows.len() as i64)));
            answer.insert(key.into(), Value::Array(rows));
        }
        answer.insert("totals".into(), Value::Object(totals));
        let top = at(&result, "topHit");
        if top.is_object() && !ident(unbox(top)).is_empty() {
            answer.insert("top".into(), card(top, None, &self.client.user()));
        }
        Ok(Value::Object(answer))
    }

    pub fn track_quality(&self, params: &Value, quality: &str) -> Result<Value> {
        let (_, key) = reference(str_at(params, "ref"), Some("track"))?;
        let raw = self.get(&format!("tracks/{key}/playbackinfopostpaywall"),
            &json!({"playbackmode": "STREAM", "audioquality": quality, "assetpresentation": "FULL"}))?;
        Ok(json!({"ref": at(params, "ref"), "quality": crate::streaming::stream_format(&raw)?}))
    }

    /// One track by itself, for a list that holds it without having seen its
    /// album or artist: the same item a shelf would carry.
    pub fn track(&self, params: &Value) -> Result<Value> {
        let (_, key) = reference(str_at(params, "ref"), Some("track"))?;
        Ok(json!({"track": card(&self.get(&format!("tracks/{key}"), &json!({}))?, Some("track"), "")}))
    }

    pub fn album(&self, params: &Value) -> Result<Value> {
        let user = self.client.user();
        let (_, key) = reference(str_at(params, "ref"), Some("album"))?;
        let raw = match self.get(&format!("albums/{key}"), &json!({})) {
            Ok(raw) => raw,
            Err(error) if error.status == Some(404) => return Ok(json!({"availability": "unavailable", "tracks": []})),
            Err(error) => return Err(error),
        };
        if let Some(credits) = &self.credits {
            credits.metadata.remember(&user, std::slice::from_ref(&raw), "albums", false, true, None);
        }
        let tracks = self.all_cached("album-tracks", &key, &format!("albums/{key}/tracks"))?;
        let rows: Vec<Value> = tracks.iter().map(|entry| {
            let mut track = unbox(entry).clone();
            if let Value::Object(fields) = &mut track {
                fields.entry("album").or_insert_with(|| raw.clone());
            }
            card(&track, Some("track"), "")
        }).collect();
        let (mut album_card, mut rows) = (record_card(&raw, "album", ""), rows);
        if let Some(credits) = &self.credits {
            credits.enrich_album(&key, &mut album_card, &mut rows, &user);
            if !truthy(at(&album_card, "genres")) {
                if let Some(names) = credits.metadata.genres(&user, &key).filter(|names| !names.is_empty()) {
                    album_card["genre"] = json!(names.join(", "));
                    album_card["genres"] = json!(names);
                }
            }
        }
        crate::works::apply(&mut album_card, &mut rows);
        // After the credits, which find a track by its bare reference.
        let rows = track_context(rows, &format!("album:{key}"));
        let total = rows.len();
        Ok(json!({"album": album_card, "tracks": rows, "total": total}))
    }

    pub fn artist(&self, params: &Value) -> Result<Value> {
        let (_, key) = reference(str_at(params, "ref"), Some("artist"))?;
        let raw = self.get(&format!("artists/{key}"), &json!({}))?;
        let albums = self.rows(&self.get(&format!("artists/{key}/albums"), &json!({"limit": 100}))?, Some("album"));
        Ok(json!({"artist": card(&raw, Some("artist"), ""), "albums": albums}))
    }

    pub fn playlist(&self, params: &Value) -> Result<Value> {
        let reference_text = str_at(params, "ref");
        let (kind, key) = reference(reference_text, None)?;
        if kind == "recommendations" {
            return crate::recommendations::playlist(self, &key);
        }
        if kind == "radio" {
            let artist_of_track = |track: &str| -> Result<String> {
                let raw = self.get(&format!("tracks/{track}"), &json!({}))?;
                Ok(text(&card(&raw, Some("track"), "")["artist_ref"]).strip_prefix("artist:").unwrap_or("").to_string())
            };
            let first_track_of_album = |album: &str| -> Result<String> {
                let tracks = self.all_cached("album-tracks", album, &format!("albums/{album}/tracks"))?;
                Ok(tracks.iter().map(|entry| ident(unbox(entry))).find(|id| !id.is_empty()).unwrap_or_default())
            };
            let paths = radio_paths(&key, &artist_of_track, &first_track_of_album)?;
            let tracks = first_radio(&paths, &mut |path| Ok(self.rows(&self.get(path, &json!({"limit": 100}))?, Some("track"))))?;
            let total = tracks.len();
            return Ok(json!({"playlist": {"ref": at(params, "ref"), "title": tr(&self.locale(), "Radio"), "kind": "playlist"}, "tracks": tracks, "total": total}));
        }
        if kind == "mix" {
            let page = self.get("pages/mix", &json!({"mixId": key, "deviceType": "BROWSER"}))?;
            let info = list_at(&page, "rows").iter().flat_map(|row| list_at(row, "modules"))
                .map(|module| at(module, "mix")).find(|mix| mix.is_object()).cloned()
                .unwrap_or_else(|| json!({"id": key, "title": tr(&self.locale(), "Mix")}));
            let rows = track_context(self.rows(&Value::Array(self.all_cached("mix", &key, &format!("mixes/{key}/items"))?), Some("track")), &format!("mix:{key}"));
            let total = rows.len();
            return Ok(json!({"playlist": record_card(&info, "mix", ""), "tracks": rows, "total": total}));
        }
        if kind != "playlist" {
            return Err(Failure::invalid("Invalid playlist reference."));
        }
        // The metadata comes first: tracks read after it are never older than the version they are kept under.
        let raw = self.get(&format!("playlists/{key}"), &json!({}))?;
        let updated = self.playlist_version(&key, &raw);
        // The tracks come through the five-minute cache as before, so a playlist the store
        // cannot keep (too long, or without a version) reads as it always did. A versioned
        // copy there is named by its version, so a copy of an older version is never kept
        // under a newer one.
        let cached = if updated.is_empty() { key.clone() } else { cache_key(&[&key, &updated]) };
        let path = format!("playlists/{key}/items");
        let name = self.playlist_items_key(&key);
        let read = self.playlist_items.get(&name, &updated, || self.all_cached("playlist-tracks", &cached, &path))?;
        if read.kept {
            // The store holds the tracks now; the five-minute copy would be a second one.
            let versioned = cache_key(&[&name, &updated]);
            self.cache.remove_where(|cached| cached == versioned);
        }
        let entries: &[Value] = &read.rows;
        // Bind occurrence identity to a snapshot. API writes use indices, never song IDs.
        let snapshot = snapshot_id(entries);
        let mut rows = Vec::new();
        for (position, raw_track) in entries.iter().enumerate() {
            let entry_type = match at(raw_track, "type") { Value::Null => "track".to_string(), other => text(other) };
            if entry_type.to_lowercase() != "track" {
                continue;
            }
            let mut item = card(raw_track, Some("track"), "");
            let member = format!("{snapshot}:{position}:{}", ident(unbox(raw_track)));
            item["ref"] = json!(format!("{}@playlist:{key}@entry:{member}", text(&item["ref"])));
            item["member"] = json!(member);
            rows.push(item);
        }
        let total = rows.len();
        Ok(json!({"playlist": record_card(&raw, "playlist", &self.client.user()), "tracks": rows, "total": total}))
    }

    pub fn optional(&self, path: &str, params: &Value) -> Result<Value> {
        match self.get(path, params) {
            Err(error) if matches!(error.status, Some(404 | 400)) => Ok(json!({})),
            other => other,
        }
    }

    fn genre_discovery(&self, params: &Value) -> Result<Value> {
        let genre = str_at(at(params, "filters"), "genre").trim();
        if genre.is_empty() || genre.len() > 1024 { return Err(Failure::invalid("Invalid genre name.")); }
        let limit = param_int(params, "limit", 60)?.clamp(1, 60) as usize;
        let raw = self.get("genres", &json!({"locale":"en_US"}))?;
        let genres = if raw.is_array() { values(&raw) } else { list_at(&raw, "items").to_vec() };
        let wanted = fold(genre);
        let Some(found) = genres.iter().find(|item| fold(str_at(item, "name")) == wanted) else {
            return Ok(json!({"shelves":[]}));
        };
        let id = text(first(found, &["path", "id"]));
        if id.is_empty() { return Ok(json!({"shelves":[]})); }
        let page = self.get(&format!("genres/{}/albums", quote_all(&id)), &json!({"limit": 100}))?;
        let items = if page.is_array() { values(&page) } else { list_at(&page, "items").to_vec() };
        let user = self.client.user();
        let mut artists = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for album in items.iter().map(unbox) {
            for artist in list_at(album, "artists").iter().chain(album.get("artist")) {
                let key = ident(artist);
                if !key.is_empty() && artists.len() < limit && seen.insert(key) {
                    artists.push(card(artist, Some("artist"), &user));
                }
            }
        }
        let now = chrono::Utc::now().date_naive();
        let releases = recent_genre_albums(self.rows(&page, Some("album")), now, limit);
        let locale = self.locale();
        Ok(json!({"shelves":[
            shelf("new_releases", &tr(&locale, "New releases"), "album", releases, None),
            shelf("artists", &tr(&locale, "Artists"), "artist", artists, None),
        ]}))
    }

    pub fn page(&self, params: &Value) -> Result<Value> {
        let reference_text = match at(params, "ref") { Value::Null => "discover:home".to_string(), other => text(other) };
        if truthy(at(params, "refresh")) {
            self.cache.clear();
        }
        let r = reference_text.as_str();
        if r == "genre-discovery" { return self.genre_discovery(params); }
        if r.starts_with("discover:") {
            return self.discover(r);
        }
        if let Some(offset) = r.strip_prefix("recommendation-lists:") {
            let offset = offset.parse::<i64>().ok().filter(|offset| *offset >= 0)
                .ok_or_else(|| Failure::invalid("Invalid recommendations page."))?;
            return crate::recommendations::choices_page(self, offset);
        }
        if let Some(path) = r.strip_prefix("browse:") {
            let path = unquote(path);
            let value = self.get(&path, &json!({"limit": 50, "deviceType": "BROWSER", "platform": "WEB", "locale": self.locale()}))?;
            let mut document = self.document(&value, &path);
            let links = list_at(&document, "tabs").to_vec();
            self.place_links(&mut document, Vec::new(), links);
            return Ok(document);
        }
        if r.starts_with("artist:") {
            return self.artist_page(r);
        }
        if let Some(rest) = r.strip_prefix("artist-top:") {
            return self.artist_top_tracks(rest);
        }
        if r.starts_with("album:") {
            let album = self.album(&json!({"ref": r}))?;
            if album.get("album").is_none() {
                return Ok(album);
            }
            let mut result = album["album"].clone();
            // The page shows the record's header picture; its card keeps the card's.
            let card_image = result["image"].clone();
            if let Some(header) = result.get("header_image").filter(|image| image.as_str().is_some_and(|image| !image.is_empty())) {
                result["image"] = header.clone();
            }
            let key = reference(r, Some("album"))?.1;
            let review = self.optional(&format!("albums/{key}/review"), &json!({}))?;
            let review_text = match review.get("text") { Some(found) => text(found), None => text(at(&review, "review")) };
            result["description"] = json!(description(&review_text));
            let raw = self.get(&format!("albums/{key}"), &json!({}))?;
            let credits: Vec<Value> = list_at(&raw, "artists").iter().filter(|artist| truthy(at(artist, "id")) && truthy(at(artist, "name")))
                .map(|artist| json!({"id": at(artist, "id"), "name": at(artist, "name")})).collect();
            result["credits"] = json!(credits);
            let similar = self.rows(&self.optional(&format!("albums/{key}/similar"), &json!({}))?, Some("album"));
            let locale = self.locale();
            let mut shelves = vec![shelf("similar", &tr(&locale, "Related releases"), "album", similar, None)];
            // A shelf of only this album's radio becomes the header's Radio button.
            // An album without tracks has no radio: there is no track to seed it.
            if album["total"].as_u64().unwrap_or(0) > 0 {
                let radio = json!({"kind": "playlist", "ref": format!("radio:album:{key}"),
                    "title": tr_with(&locale, "{name} Radio", &[("name", &text(&result["title"]))]), "image": card_image});
                shelves.push(shelf("radio", &tr(&locale, "Radio"), "playlist", vec![radio], None));
            }
            result["shelves"] = json!(shelves);
            return Ok(result);
        }
        if let Some(name) = r.strip_prefix("label:") {
            let name = unquote(name);
            // This API has labels as metadata, not a browsable label entity. Restrict
            // the search result to exact label matches, never show unrelated releases.
            let raw = self.get("search/albums", &json!({"query": name, "limit": 100}))?;
            let rows: Vec<Value> = self.rows(&raw, Some("album")).into_iter()
                .filter(|row| fold(str_at(row, "label")) == fold(&name)).collect();
            return Ok(json!({"title": name, "header": {"kind": "label", "ref": r, "title": name},
                "shelves": [shelf("releases", &tr(&self.locale(), "Releases"), "album", rows, None)]}));
        }
        if r.starts_with("library:") {
            let kind = r.split(':').nth(1).unwrap_or("");
            let mut result = json!({"title": tr(&self.locale(), &title_case(kind))});
            if let Value::Object(fields) = self.library(&json!({"kind": kind, "limit": 500}))? {
                for (field, value) in fields {
                    result[field] = value;
                }
            }
            return Ok(result);
        }
        Err(Failure::invalid("Unknown catalog page."))
    }

    pub fn artist_page(&self, r: &str) -> Result<Value> {
        let parts: Vec<&str> = r.split(':').collect();
        let key = parts.get(1).copied().unwrap_or("");
        reference(&format!("artist:{key}"), Some("artist"))?;
        if parts.len() > 2 {
            let group = parts[2];
            let offset: i64 = match parts.get(3) {
                Some(value) => value.parse().map_err(|_| Failure::invalid("Invalid page."))?,
                None => 0,
            };
            let Some((_, group_title, filter)) = RELEASE_GROUPS.into_iter().find(|(name, _, _)| *name == group) else {
                return Err(Failure::invalid("Unknown release group."));
            };
            let page = self.get(&format!("artists/{key}/albums"), &json!({"limit": 100, "offset": offset, "filter": filter}))?;
            let rows = self.rows(&page, Some("album"));
            // The next page starts after what came, not a fixed hundred on.
            let after = offset + rows.len() as i64;
            let next = (!rows.is_empty() && after < int_at(&page, "totalNumberOfItems", 0)).then(|| format!("artist:{key}:{group}:{after}"));
            return Ok(json!({"title": tr(&self.locale(), group_title), "items": rows, "next": next}));
        }
        let raw = self.get(&format!("artists/{key}"), &json!({}))?;
        let mut header = header_card(&raw, Some("artist"), "");
        let bio = self.optional(&format!("artists/{key}/bio"), &json!({}))?;
        header["description"] = json!(description(&text(at(&bio, "text"))));
        header["description_source"] = json!(text(at(&bio, "source")));
        if truthy(at(&bio, "lastUpdated")) {
            header["bio_updated"] = json!(text(at(&bio, "lastUpdated")).chars().take(10).collect::<String>());
        }
        // What the artist does, and where it is on the web, when known.
        header["roles"] = json!(list_at(&raw, "artistRoles").iter().map(|role| text(at(role, "category"))).filter(|c| !c.is_empty()).collect::<Vec<_>>());
        let links: Vec<Value> = list_at(&self.optional(&format!("artists/{key}/links"), &json!({}))?, "items").iter()
            .filter(|link| truthy(at(link, "url")))
            .map(|link| {
                let site = text(at(link, "siteName"));
                json!({"title": if site.is_empty() { text(at(link, "url")) } else { site }, "url": at(link, "url")})
            }).collect();
        header["links"] = json!(links);
        let title = text(&header["title"]);
        let image = header["image"].clone();
        let locale = self.locale();
        // The shelf shows the first twenty; its more opens them all, from the start.
        let top = self.optional(&format!("artists/{key}/toptracks"), &json!({"limit": 20}))?;
        let fetched = list_at(&top, "items").len() as i64;
        let more = (fetched > 0 && fetched < int_at(&top, "totalNumberOfItems", 0)).then(|| format!("artist-top:{key}"));
        let mut shelves = vec![shelf("tracks", &tr(&locale, "Popular tracks"), "track",
            track_context(dedupe_tracks(self.rows(&top, Some("track"))), &format!("artist:{key}")), more)];
        for (group, group_title, filter) in RELEASE_GROUPS {
            let page = self.optional(&format!("artists/{key}/albums"), &json!({"limit": 30, "filter": filter}))?;
            let rows = self.rows(&page, Some("album"));
            // "See all" lists the whole group from its start, not after what the shelf shows.
            let more = ((rows.len() as i64) < int_at(&page, "totalNumberOfItems", 0)).then(|| format!("artist:{key}:{group}:0"));
            shelves.push(shelf(group, &tr(&locale, group_title), "album", rows, more));
        }
        // The newest record is the latest release.
        let newest = self.rows(&self.optional(&format!("artists/{key}/albums"), &json!({"limit": 1, "order": "DATE", "orderDirection": "DESC"}))?, Some("album"));
        if let Some(latest) = newest.into_iter().next() {
            shelves.push(shelf("latest", &tr(&locale, "Latest release"), "album", vec![latest], None));
        }
        shelves.push(shelf("similar", &tr(&locale, "Similar artists"), "artist",
            self.rows(&self.optional(&format!("artists/{key}/similar"), &json!({"limit": 20}))?, Some("artist")), None));
        shelves.push(shelf("radio", &tr(&locale, "Artist radio"), "playlist",
            vec![json!({"kind": "playlist", "ref": format!("radio:artist:{key}"), "title": tr_with(&locale, "{name} Radio", &[("name", &title)]), "image": image})], None));
        // The artist's mix, when the service made one.
        let own_mix = at(at(&raw, "mixes"), "ARTIST_MIX");
        let mix_id = if truthy(own_mix) { own_mix.clone() } else { at(&self.optional(&format!("artists/{key}/mix"), &json!({}))?, "id").clone() };
        if truthy(&mix_id) {
            shelves.push(shelf("mix", &tr(&locale, "Artist mix"), "playlist",
                vec![json!({"kind": "playlist", "ref": format!("mix:{}", text(&mix_id)), "title": tr_with(&locale, "{name} Mix", &[("name", &title)]), "image": image})], None));
        }
        // Who influenced the artist and whom it influenced: the module page
        // lists them as rows of artists under those titles.
        let page = self.get("pages/artist", &json!({"artistId": key, "deviceType": "BROWSER"})).unwrap_or_else(|_| json!({}));
        let mut influences = Vec::new();
        for module in list_at(&page, "rows").iter().flat_map(|row| list_at(row, "modules")) {
            let module_title = text(at(module, "title"));
            if !module_title.to_lowercase().contains("influenc") || !text(at(module, "type")).starts_with("ARTIST") {
                continue;
            }
            let paged = at(module, "pagedList");
            let entries = if paged.get("items").is_some() { list_at(paged, "items") } else { list_at(module, "items") };
            for entry in entries {
                let mut item = card(entry, Some("artist"), "");
                item["role"] = json!(module_title);
                influences.push(item);
            }
        }
        if !influences.is_empty() {
            shelves.push(shelf("influences", &tr(&locale, "Influences"), "artist", influences, None));
        }
        Ok(json!({"title": title, "header": header, "shelves": shelves}))
    }

    /// An artist's top tracks, a hundred at a time: `<artist>` from the
    /// start, `<artist>:<offset>` from there on.
    fn artist_top_tracks(&self, rest: &str) -> Result<Value> {
        let (key, offset) = match rest.split_once(':') {
            Some((key, offset)) => (key, offset.parse::<i64>().ok().filter(|offset| *offset >= 0).ok_or_else(|| Failure::invalid("Invalid page."))?),
            None => (rest, 0),
        };
        let (_, key) = reference(&format!("artist:{key}"), Some("artist"))?;
        let page = self.get(&format!("artists/{key}/toptracks"), &json!({"limit": TOP_TRACKS_PAGE, "offset": offset}))?;
        let fetched = list_at(&page, "items").len() as i64;
        // Same context as the artist page's shelf, so its rows and these are the same rows.
        let rows = track_context(dedupe_tracks(self.rows(&page, Some("track"))), &format!("artist:{key}"));
        // The next page starts after what came, folded duplicates included.
        let after = offset + fetched;
        let total = int_at(&page, "totalNumberOfItems", if fetched == TOP_TRACKS_PAGE { after + 1 } else { after });
        let next = (fetched > 0 && after < total).then(|| format!("artist-top:{key}:{after}"));
        Ok(json!({"title": tr(&self.locale(), "Popular tracks"), "items": rows, "next": next}))
    }

    pub fn discover(&self, r: &str) -> Result<Value> {
        let parts: Vec<&str> = r.split(':').collect();
        let tab = parts.get(1).copied().unwrap_or("home");
        let path = match tab {
            "home" | "foryou" => "home/feed/static",
            "editors" => "pages/staff_picks",
            "explore" => "pages/explore",
            "new" => "pages/explore_new_music",
            "top" => "pages/explore_top_music",
            "hires" => "pages/hires",
            "mixes" => "pages/my_collection_my_mixes",
            "genres" => "pages/genre_page",
            "moods" => "pages/moods_page",
            "decades" => "",
            "recommendations" => "",
            _ => return Err(Failure::invalid("Unknown discovery tab.")),
        };
        let locale = self.locale();
        let params = json!({"deviceType": "BROWSER", "platform": "WEB", "limit": 50, "locale": locale});
        if tab == "decades" {
            let decade = parts.get(2).copied().unwrap_or(DECADES[0]);
            if !DECADES.contains(&decade) {
                return Err(Failure::invalid("Unknown decade."));
            }
            let path = format!("pages/m_{decade}");
            let mut document = self.document(&self.get(&path, &params)?, &path);
            let mut decades: Vec<Value> = DECADES.iter().map(|label| json!({"title": label, "ref": format!("discover:decades:{label}"), "active": *label == decade})).collect();
            decades.extend(list_at(&document, "tabs").iter().cloned());
            for (field, value) in [("title", json!(tr(&locale, "Music"))), ("tab", json!(tab)), ("personal", json!(false)), ("genre_filter", json!("")), ("genres", json!([]))] {
                document[field] = value;
            }
            let menu = self.menu(&locale, tab, &params, true);
            self.place_links(&mut document, menu, decades);
            return Ok(document);
        }
        let genres = if tab == "recommendations" { json!([]) } else { self.optional("genres", &json!({}))? };
        let genre_rows: Vec<Value> = if genres.is_array() { values(&genres) } else { list_at(&genres, "items").to_vec() };
        let genre_id = |genre: &Value| match genre.get("path") { Some(path) => text(path), None => text(at(genre, "id")) };
        // The third part is a genre filter, or with a leading `@` one of the pages this tab links to.
        let linked = parts.get(2).and_then(|part| part.strip_prefix('@')).map(unquote);
        let chosen = parts.get(2).filter(|part| !part.is_empty() && linked.is_none()).map(|part| unquote(part)).unwrap_or_default();
        let mut document = if tab == "recommendations" {
            crate::recommendations::choices(self)?
        } else if !chosen.is_empty() {
            let known: Vec<String> = genre_rows.iter().map(genre_id).collect();
            let selected: Vec<&str> = chosen.split(',').collect();
            if selected.iter().any(|genre| !known.iter().any(|k| k == genre)) {
                return Err(Failure::invalid("Unknown genre."));
            }
            let mut sections = Vec::new();
            for genre in selected {
                for (kind, title) in [("albums", "Releases"), ("playlists", "Playlists")] {
                    let value = self.get(&format!("genres/{}/{kind}", quote_all(genre)), &json!({"limit": 100}))?;
                    sections.push(shelf(&format!("genre:{genre}:{kind}"), &format!("{genre} · {}", tr(&locale, title)), &kind[..kind.len() - 1],
                        self.rows(&value, Some(&kind[..kind.len() - 1])), None));
                }
            }
            json!({"title": tr(&locale, "Music"), "shelves": sections})
        } else {
            let personal = tab == "home" || tab == "foryou";
            let fetched = if personal { self.get_v2(path, &params) } else { self.get(path, &params) };
            let mut value = match fetched {
                Ok(value) => value,
                Err(error) if tab == "home" && matches!(error.status, Some(400 | 404)) => self.get("pages/home", &params)?,
                Err(error) => return Err(error),
            };
            if !value.is_object() {
                value = json!({});
            }
            if personal {
                let mut seen = Vec::new();
                let mut cursor = text(at(at(&value, "page"), "cursor"));
                while !cursor.is_empty() && !seen.contains(&cursor) {
                    seen.push(cursor.clone());
                    let mut next = params.clone();
                    next["cursor"] = json!(cursor);
                    let following = self.get_v2(path, &next)?;
                    let more = list_at(&following, "items").to_vec();
                    if !value["items"].is_array() {
                        value["items"] = json!([]);
                    }
                    value["items"].as_array_mut().unwrap().extend(more);
                    cursor = text(at(at(&following, "page"), "cursor"));
                }
            }
            self.document(&value, path)
        };
        let mut links: Vec<Value> = list_at(&document, "tabs").to_vec();
        // A genre filter replaces the tab's content, not the pages the tab links to.
        if links.is_empty() && !chosen.is_empty() {
            if let Ok(value) = self.get(path, &params) { links = list_at(&self.document(&value, path), "tabs").to_vec(); }
        }
        offered(tab, &mut links);
        // A tab that holds only links has nothing of its own to show. A host with
        // a line for them shows that line; an older one opens the first page.
        let empty = list_at(&document, "shelves").is_empty();
        let (pages, shown) = linked_pages(tab, &links, linked.as_deref(), empty && !self.subtabs())?;
        if let Some(path) = &shown {
            document = self.document(&self.get(path, &params)?, path);
        }
        let listed = ["home", "editors", "explore", "new", "top", "hires"].contains(&tab);
        let genres_out: Vec<Value> = if listed {
            genre_rows.iter().map(|genre| json!({"id": genre_id(genre), "name": match genre.get("name") { Some(name) => name.clone(), None => json!("") }})).collect()
        } else { Vec::new() };
        let active = if tab == "foryou" { "home" } else { tab };
        for (field, value) in [("title", json!(tr(&locale, "Music"))), ("tab", json!(tab)), ("personal", json!(["home", "foryou", "mixes", "recommendations"].contains(&tab))),
                               ("genre_filter", json!(chosen)), ("genres", json!(genres_out))] {
            document[field] = value;
        }
        let menu = self.menu(&locale, active, &params, document["shelves"].is_array() || !pages.is_empty());
        self.place_links(&mut document, menu, pages);
        Ok(document)
    }

    pub fn document(&self, value: &Value, path: &str) -> Value {
        let user = self.client.user();
        let mut modules: Vec<Value> = list_at(value, "rows").iter().flat_map(|row| list_at(row, "modules").iter().cloned()).collect();
        if modules.is_empty() {
            modules = list_at(value, "items").to_vec();
        }
        let (mut shelves, mut flat, mut links): (Vec<Value>, Vec<Value>, Vec<Value>) = (Vec::new(), Vec::new(), Vec::new());
        let mut by_id: Vec<String> = Vec::new();
        for module in &modules {
            let module_type = text(at(module, "type"));
            let paged = at(module, "pagedList");
            let entries = if paged.get("items").is_some() { list_at(paged, "items") } else { list_at(module, "items") };
            let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
            let mut mapped_rows = Vec::new();
            for entry in entries {
                if text(at(entry, "type")).to_lowercase() == "video" {
                    continue;
                }
                let raw = unbox(entry);
                if ident(raw).is_empty() {
                    let api_path = at(raw, "apiPath");
                    if truthy(api_path) {
                        links.push(json!({"ref": format!("browse:{}", quote_all(&text(api_path))), "title": match raw.get("title") { Some(t) => t.clone(), None => json!("") }}));
                    }
                    continue;
                }
                let kind = ["album", "artist", "playlist", "track", "mix"].into_iter()
                    .find(|kind| module_type.starts_with(&format!("{}_", kind.to_uppercase())));
                let mapped = card(entry, kind, &user);
                let mapped_kind = text(&mapped["kind"]);
                match groups.iter_mut().find(|(name, _)| *name == mapped_kind) {
                    Some((_, rows)) => rows.push(mapped.clone()),
                    None => groups.push((mapped_kind, vec![mapped.clone()])),
                }
                mapped_rows.push(mapped);
            }
            let show_more = at(module, "showMore");
            let mut more = at(show_more, "apiPath").clone();
            if !truthy(&more) {
                more = at(module, "viewAll").clone();
            }
            if more.is_object() {
                more = at(&more, "apiPath").clone();
            }
            let mut more = if truthy(&more) { Some(text(&more)) } else { None };
            if !groups.is_empty() {
                let identity = first(module, &["moduleId", "id"]);
                let stable = if truthy(identity) { text(identity) } else {
                    sha256_hex(&format!("{path}{}{module_type}", text(at(module, "title"))))[..16].to_string()
                };
                if let Some(link) = &more {
                    if path.starts_with("home/") && !link.starts_with('/') && !link.starts_with("https://") {
                        more = Some(format!("/v2/{link}"));
                    }
                }
                let kind = if groups.len() == 1 { groups[0].0.clone() } else { "mixed".to_string() };
                let rows: Vec<Value> = if kind != "mixed" { mapped_rows.clone() } else {
                    mapped_rows.iter().filter(|row| row["kind"] != "track").cloned().collect()
                };
                let mut more_ref = more.as_ref().map(|link| format!("browse:{}", quote_all(link)));
                if self.collections() {
                    if let Some(view) = collection_view_of(module) {
                        more_ref = Some(Selection::link(view));
                    }
                }
                let mut section = shelf(&format!("{stable}:{kind}"), &text(at(module, "title")), &kind, rows, more_ref);
                if kind == "mixed" {
                    section["previous_ids"] = json!(groups.iter().map(|(name, _)| format!("{stable}:{name}")).collect::<Vec<_>>());
                    if let Some((_, tracks)) = groups.iter().find(|(name, _)| name == "track") {
                        section["extra_tracks"] = json!(tracks);
                    }
                }
                let context = at(module, "header");
                if context.is_object() && !ident(unbox(context)).is_empty() {
                    section["header"] = card(context, None, &user);
                }
                let id = text(&section["id"]);
                if let Some(index) = by_id.iter().position(|known| *known == id) {
                    let kept = &mut shelves[index];
                    for field in ["items", "extra_tracks"] {
                        let mut seen: Vec<Value> = list_at(kept, field).iter().map(|item| item["ref"].clone()).collect();
                        for item in list_at(&section, field) {
                            if !seen.contains(&item["ref"]) {
                                if !kept[field].is_array() {
                                    kept[field] = json!([]);
                                }
                                kept[field].as_array_mut().unwrap().push(item.clone());
                                seen.push(item["ref"].clone());
                            }
                        }
                    }
                    if truthy(&section["more"]) {
                        kept["more"] = section["more"].clone();
                    }
                } else {
                    by_id.push(id);
                    shelves.push(section);
                }
            }
            if entries.is_empty() && !ident(unbox(module)).is_empty() {
                flat.push(card(module, None, &user));
            }
        }
        let mut result = json!({"title": match value.get("title") { Some(title) => title.clone(), None => json!("Tidal") }});
        if !links.is_empty() {
            result["tabs"] = json!(links);
        }
        if !shelves.is_empty() {
            result["shelves"] = json!(shelves);
        } else {
            result["items"] = json!(flat);
        }
        result
    }
}

/// What a tab's page links to that is worth offering, in the order it is offered.
fn offered(tab: &str, links: &mut Vec<Value>) {
    if tab == "moods" {
        let excluded = ["record labels", "record label", "tidal magazine", "artist experiences"];
        links.retain(|link| !excluded.contains(&fold(text(at(link, "title")).trim()).as_str()));
        links.sort_by_key(|link| fold(&text(at(link, "title"))));
    }
}

fn discover_tabs(locale: &str, active: &str) -> Vec<Value> {
    [("home", "For You"), ("new", "New"), ("top", "Top"), ("editors", "Staff Picks"),
        ("explore", "Explore"), ("hires", "Hi-Res"), ("mixes", "My Mixes"), ("recommendations", "Playlist recommendations"), ("genres", "Genres"), ("decades", "Decades"), ("moods", "Moods")]
        .iter().map(|(key, title)| json!({"title": tr(locale, title), "ref": format!("discover:{key}"), "active": *key == active})).collect()
}

/// The pages a tab links to, as rows that open inside that tab so its menu
/// stays, and the one to show now: the chosen page, or the first when the tab
/// would otherwise open empty.
fn linked_pages(tab: &str, links: &[Value], chosen: Option<&str>, open_first: bool) -> Result<(Vec<Value>, Option<String>)> {
    let pages: Vec<(Value, String)> = links.iter().filter_map(|link| {
        let reference = text(at(link, "ref"));
        let path = unquote(reference.strip_prefix("browse:")?);
        (!path.is_empty()).then(|| (at(link, "title").clone(), path))
    }).collect();
    let shown = match chosen {
        Some(chosen) => Some(pages.iter().find(|(_, path)| path == chosen).map(|(_, path)| path.clone())
            .ok_or_else(|| Failure::invalid("Unknown page."))?),
        None if open_first => pages.first().map(|(_, path)| path.clone()),
        None => None,
    };
    let rows = pages.iter().map(|(title, path)| json!({"title": title, "ref": format!("discover:{tab}:@{}", quote_all(path)),
        "active": Some(path) == shown.as_ref()})).collect();
    Ok((rows, shown))
}

fn track_context(mut tracks: Vec<Value>, context: &str) -> Vec<Value> {
    for track in &mut tracks {
        let reference = text(at(track, "ref"));
        track["ref"] = json!(format!("{reference}@{context}"));
    }
    tracks
}

/// Track rows with each recording once, where it first appears. Two rows are
/// the same recording when they share an ISRC; when either has none, when
/// their titles match and their lengths differ by two seconds at most.
fn dedupe_tracks(rows: Vec<Value>) -> Vec<Value> {
    let isrc = |row: &Value| text(at(row, "isrc")).trim().to_ascii_uppercase();
    let same = |a: &Value, b: &Value| {
        let (code_a, code_b) = (isrc(a), isrc(b));
        if !code_a.is_empty() && !code_b.is_empty() {
            return code_a == code_b;
        }
        let title = fold(str_at(a, "title").trim());
        let lengths = (at(a, "duration_ms").as_i64(), at(b, "duration_ms").as_i64());
        !title.is_empty() && title == fold(str_at(b, "title").trim())
            && matches!(lengths, (Some(length_a), Some(length_b)) if (length_a - length_b).abs() <= 2000)
    };
    let mut kept: Vec<Value> = Vec::new();
    for row in rows {
        if !kept.iter().any(|known| same(known, &row)) {
            kept.push(row);
        }
    }
    kept
}

/// The version a playlist's tracks are kept under: `base` (its last update or
/// its ETag) with its track count and the time of its last added track,
/// which move with its tracks even where the last update does not. Empty
/// without a base: nothing is kept.
fn playlist_version_of(base: &str, raw: &Value) -> String {
    if base.is_empty() {
        return String::new();
    }
    let playlist = unbox(raw);
    cache_key(&[base, &text(at(playlist, "numberOfTracks")), &text(at(playlist, "lastItemAddedAt"))])
}

/// The tracks of the first radio in `paths` that has any. A radio Tidal does
/// not have (404) or an empty one gives way to the next; any other failure,
/// a limit among them, stops with it. When none has tracks the radio is
/// empty, not gone.
fn first_radio(paths: &[String], fetch: &mut dyn FnMut(&str) -> Result<Vec<Value>>) -> Result<Vec<Value>> {
    for path in paths {
        match fetch(path) {
            Ok(tracks) if !tracks.is_empty() => return Ok(tracks),
            Ok(_) => {}
            Err(error) if error.status == Some(404) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(Vec::new())
}

/// The radios that stand for a reference, in the order to try them: a
/// track's own radio, then its main artist's; an artist's radio; and for an
/// album, which has no radio of its own, those of its first track. A track
/// whose artist cannot be read keeps only its own radio.
fn radio_paths(reference: &str, artist_of_track: &dyn Fn(&str) -> Result<String>,
               first_track_of_album: &dyn Fn(&str) -> Result<String>) -> Result<Vec<String>> {
    let numeric = |id: &str| !id.is_empty() && id.chars().all(|c| c.is_ascii_digit());
    let (category, id) = reference.split_once(':').unwrap_or((reference, ""));
    if !numeric(id) {
        return Err(Failure::invalid("Invalid radio reference."));
    }
    match category {
        "artist" => Ok(vec![format!("artists/{id}/radio")]),
        "track" => {
            let mut paths = vec![format!("tracks/{id}/radio")];
            let artist = artist_of_track(id).unwrap_or_default();
            if numeric(&artist) {
                paths.push(format!("artists/{artist}/radio"));
            }
            Ok(paths)
        }
        "album" => {
            let track = first_track_of_album(id)?;
            if !numeric(&track) {
                return Ok(Vec::new());
            }
            radio_paths(&format!("track:{track}"), artist_of_track, first_track_of_album)
        }
        _ => Err(Failure::invalid("Invalid radio reference.")),
    }
}

fn title_case(text: &str) -> String {
    let mut out = String::new();
    let mut start = true;
    for ch in text.chars() {
        if ch.is_alphabetic() {
            if start { out.extend(ch.to_uppercase()) } else { out.extend(ch.to_lowercase()) }
            start = false;
        } else {
            out.push(ch);
            start = true;
        }
    }
    out
}

/// The identity of a playlist's contents, bound into every occurrence reference.
pub fn snapshot_id(rows: &[Value]) -> String {
    let identities: Vec<Value> = rows.iter().map(|row| {
        let kind = match at(row, "type") { Value::Null => "track".to_string(), other => text(other) };
        json!([kind, ident(unbox(row))])
    }).collect();
    sha256_hex(&dumps_spaced(&Value::Array(identities)))[..24].to_string()
}

/// The library view a home module opens from its "See all", when the module
/// shows the user's own collection. Recognized by the page id in its view-all
/// path, never by its (localized) title.
fn collection_view_of(module: &Value) -> Option<View> {
    let mut link = at(at(module, "showMore"), "apiPath").clone();
    if !truthy(&link) {
        link = at(module, "viewAll").clone();
    }
    if link.is_object() {
        link = at(&link, "apiPath").clone();
    }
    let path = text(&link);
    let segments: Vec<&str> = path.split('/').collect();
    if segments.last() == Some(&"view-all") && segments.contains(&"YOUR_FAVORITE_ARTISTS") {
        Some(View::Profiles)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn genre_releases_exclude_unknown_older_and_future_dates() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 6, 1).unwrap();
        let albums = [("old", "2025-01-01"), ("recent", "2026-04-12"), ("today", "2026-06-01"),
                      ("future", "2026-06-02"), ("unknown", "2026")].into_iter()
            .map(|(id, date)| serde_json::json!({"ref":id, "release_date":date})).collect();
        let releases = super::recent_genre_albums(albums, today, 2);
        assert_eq!(releases.iter().map(|item| item["ref"].as_str().unwrap()).collect::<Vec<_>>(), ["today", "recent"]);
    }

    use super::*;

    #[test]
    fn headers_use_header_images() {
        let album = json!({"id": 4, "title": "Record", "cover": "ab-cd"});
        assert!(header_card(&album, Some("album"), "")["image"].as_str().unwrap().ends_with("/ab/cd/1280x1280.jpg"));
        assert!(card(&album, Some("album"), "")["image"].as_str().unwrap().ends_with("/ab/cd/640x640.jpg"));
        let artist = json!({"id": 3, "name": "Artist", "picture": "aa-bb"});
        assert!(header_card(&artist, Some("artist"), "")["image"].as_str().unwrap().ends_with("/aa/bb/750x750.jpg"));
        let playlist = json!({"uuid": "u-1", "title": "List", "squareImage": "sq-1", "image": "re-1"});
        assert!(header_card(&playlist, Some("playlist"), "")["image"].as_str().unwrap().ends_with("/sq/1/1080x1080.jpg"));
        let mix = json!({"id": "m1", "title": "Mix", "images": {
            "MEDIUM": {"width": 640, "url": "https://resources.tidal.com/images/m/640x640.jpg"},
            "LARGE": {"width": 1500, "url": "https://resources.tidal.com/images/m/1500x1500.jpg"}}});
        assert!(header_card(&mix, Some("mix"), "")["image"].as_str().unwrap().ends_with("/1500x1500.jpg"));
        assert!(card(&mix, Some("mix"), "")["image"].as_str().unwrap().ends_with("/640x640.jpg"));
    }

    #[test]
    fn the_snapshot_matches_the_identity_hash_of_earlier_versions() {
        // sha256('[["track", "7"], ["track", "7"]]')[:24], as the earlier plugin computed it.
        let rows = vec![json!({"type": "track", "item": {"id": 7}}), json!({"type": "track", "item": {"id": 7}})];
        assert_eq!(snapshot_id(&rows), sha256_hex(r#"[["track", "7"], ["track", "7"]]"#)[..24].to_string());
    }

    #[test]
    fn linked_pages_open_inside_their_tab_and_only_a_known_one_is_shown() {
        let links = vec![json!({"title": "Blues", "ref": "browse:pages%2Fgenre_blues"}), json!({"title": "Jazz", "ref": "browse:pages%2Fgenre_jazz"}),
            json!({"title": "Elsewhere", "ref": "album:4"}), json!({"title": "Empty", "ref": "browse:"})];
        let (rows, shown) = linked_pages("genres", &links, None, false).unwrap();
        assert_eq!(shown, None);
        assert_eq!(rows, vec![json!({"title": "Blues", "ref": "discover:genres:@pages%2Fgenre_blues", "active": false}),
            json!({"title": "Jazz", "ref": "discover:genres:@pages%2Fgenre_jazz", "active": false})]);
        let (rows, shown) = linked_pages("genres", &links, None, true).unwrap();
        assert_eq!(shown.as_deref(), Some("pages/genre_blues"));
        assert_eq!(rows[0]["active"], true);
        let (rows, shown) = linked_pages("genres", &links, Some("pages/genre_jazz"), false).unwrap();
        assert_eq!(shown.as_deref(), Some("pages/genre_jazz"));
        assert_eq!((rows[0]["active"].clone(), rows[1]["active"].clone()), (json!(false), json!(true)));
        assert!(linked_pages("genres", &links, Some("pages/other"), false).is_err());
        assert_eq!(linked_pages("genres", &[], None, true).unwrap(), (Vec::new(), None));
    }

    #[test]
    fn the_menu_stays_and_linked_pages_take_their_own_line_when_the_host_has_one() {
        let folder = tempfile::tempdir().unwrap();
        let client = Arc::new(Client::new(folder.path()));
        let catalog = Catalog::new(client, Arc::new(Cache::default()), None);
        let menu = discover_tabs("en", "genres");
        assert_eq!(menu.iter().filter(|tab| tab["active"] == true).map(|tab| tab["ref"].clone()).collect::<Vec<_>>(), vec![json!("discover:genres")]);
        let links = vec![json!({"title": "Blues", "ref": "discover:genres:@pages%2Fgenre_blues", "active": false})];
        let mut older = json!({"tabs": [{"title": "Stale"}]});
        catalog.place_links(&mut older, menu.clone(), links.clone());
        assert_eq!(older["tabs"].as_array().unwrap().len(), menu.len() + 1);
        assert!(older.get("subtabs").is_none());
        catalog.set_subtabs(true);
        let mut newer = json!({"tabs": [{"title": "Stale"}]});
        catalog.place_links(&mut newer, menu.clone(), links.clone());
        assert_eq!(newer["tabs"], json!(menu));
        assert_eq!(newer["subtabs"], json!(links));
        assert_eq!(newer["shelves"], json!([]), "a page of links alone is still a page of shelves");
        let mut flat = json!({"items": [{"kind": "playlist", "ref": "playlist:1", "title": "One"}]});
        catalog.place_links(&mut flat, menu.clone(), links.clone());
        assert!(flat.get("items").is_none());
        assert_eq!((flat["shelves"][0]["kind"].clone(), flat["shelves"][0]["items"].as_array().unwrap().len()), (json!("playlist"), 1));
        let mut plain = json!({"tabs": [{"title": "Stale"}]});
        catalog.place_links(&mut plain, Vec::new(), Vec::new());
        assert!(plain.get("tabs").is_none() && plain.get("subtabs").is_none());
    }

    #[test]
    fn titles_capitalize_each_word() {
        assert_eq!(title_case("albums"), "Albums");
        assert_eq!(title_case("eps and singles"), "Eps And Singles");
    }

    /// A catalog with no account: a read the test did not answer fails before the network.
    fn offline_catalog() -> (tempfile::TempDir, Catalog) {
        let folder = tempfile::tempdir().unwrap();
        let catalog = Catalog::new(Arc::new(Client::new(folder.path())), Arc::new(Cache::default()), None);
        (folder, catalog)
    }

    fn home_module(title: &str, view_all: &str) -> Value {
        json!({"id": format!("m-{title}"), "type": "ARTIST_LIST", "title": title, "viewAll": view_all,
               "pagedList": {"items": [{"id": 3, "name": "Artist", "picture": "aa-bb"}]}})
    }

    fn home_more(catalog: &Catalog, module: Value) -> Value {
        catalog.document(&json!({"rows": [{"modules": [module]}]}), "home")["shelves"][0]["more"].clone()
    }

    #[test]
    fn collection_modules_link_to_the_library() {
        let (_folder, catalog) = offline_catalog();
        catalog.set_collections(true);
        let module = home_module("Tus artistas favoritos", "home/pages/YOUR_FAVORITE_ARTISTS/view-all");
        assert_eq!(collection_view_of(&module), Some(View::Profiles));
        let prefixed = home_module("Favorites", "/v2/home/pages/YOUR_FAVORITE_ARTISTS/view-all");
        assert_eq!(collection_view_of(&prefixed), Some(View::Profiles));
        assert_eq!(home_more(&catalog, module), json!(Selection::link(View::Profiles)));
    }

    #[test]
    fn other_modules_keep_their_link() {
        let (_folder, catalog) = offline_catalog();
        catalog.set_collections(true);
        let module = home_module("Recently played", "home/pages/RECENTLY_PLAYED/view-all");
        assert_eq!(collection_view_of(&module), None);
        let on = home_more(&catalog, module.clone());
        catalog.set_collections(false);
        assert_eq!(on, home_more(&catalog, module));
        assert_eq!(on, json!("browse:home%2Fpages%2FRECENTLY_PLAYED%2Fview-all"));
    }

    #[test]
    fn without_collections_the_link_stays() {
        let (_folder, catalog) = offline_catalog();
        let module = home_module("Your favorite artists", "home/pages/YOUR_FAVORITE_ARTISTS/view-all");
        assert_eq!(home_more(&catalog, module), json!("browse:home%2Fpages%2FYOUR_FAVORITE_ARTISTS%2Fview-all"));
    }

    /// Answers a provider read the way an earlier request leaves it in the cache.
    fn answer(catalog: &Catalog, path: &str, params: Value, value: Value) {
        catalog.cache.get(&cache_key(&["", path, &params.to_string(), "v1"]), || Ok(value)).unwrap();
    }

    fn albums(first: u64, count: u64, total: u64) -> Value {
        let items: Vec<Value> = (first..first + count).map(|id| json!({"id": id, "title": format!("Record {id}"), "numberOfTracks": 10})).collect();
        json!({"items": items, "totalNumberOfItems": total})
    }

    fn tracks(first: u64, count: u64, total: u64) -> Value {
        let items: Vec<Value> = (first..first + count).map(|id| json!({"id": id, "title": format!("Song {id}"), "isrc": format!("ISRC{id:07}"),
            "duration": 200, "artist": {"id": 3, "name": "Artist"}})).collect();
        json!({"items": items, "totalNumberOfItems": total})
    }

    /// Every read the page of artist 3 makes: 20 of 150 top tracks, 30 of 40
    /// albums, both EPs and 30 of 31 appearances.
    fn answer_artist(catalog: &Catalog) {
        answer(catalog, "artists/3", json!({}), json!({"id": 3, "name": "Artist", "picture": "aa-bb", "mixes": {"ARTIST_MIX": "m3"}}));
        answer(catalog, "artists/3/bio", json!({}), json!({}));
        answer(catalog, "artists/3/links", json!({}), json!({}));
        answer(catalog, "artists/3/toptracks", json!({"limit": 20}), tracks(1, 20, 150));
        answer(catalog, "artists/3/albums", json!({"limit": 30, "filter": null}), albums(100, 30, 40));
        answer(catalog, "artists/3/albums", json!({"limit": 30, "filter": "EPSANDSINGLES"}), albums(200, 2, 2));
        answer(catalog, "artists/3/albums", json!({"limit": 30, "filter": "COMPILATIONS"}), albums(300, 30, 31));
        answer(catalog, "artists/3/albums", json!({"limit": 1, "order": "DATE", "orderDirection": "DESC"}), json!({"items": []}));
        answer(catalog, "artists/3/similar", json!({"limit": 20}), json!({"items": []}));
    }

    fn shelf_of<'a>(page: &'a Value, id: &str) -> &'a Value {
        page["shelves"].as_array().unwrap().iter().find(|shelf| shelf["id"] == id).unwrap_or_else(|| panic!("the page has no {id} shelf"))
    }

    fn row_count(page: &Value) -> usize {
        page["items"].as_array().map(Vec::len).unwrap_or(0)
    }

    #[test]
    fn artist_more_starts_at_zero() {
        let (_folder, catalog) = offline_catalog();
        answer_artist(&catalog);
        let page = catalog.artist_page("artist:3").unwrap();
        assert_eq!(shelf_of(&page, "albums")["more"], "artist:3:albums:0");
        assert_eq!(shelf_of(&page, "appears")["more"], "artist:3:appears:0");
        assert!(shelf_of(&page, "singles")["more"].is_null(), "a group the shelf shows whole has nothing more");
        answer(&catalog, "artists/3/albums", json!({"limit": 100, "offset": 0, "filter": null}), albums(100, 40, 40));
        let all = catalog.page(&json!({"ref": "artist:3:albums:0"})).unwrap();
        assert_eq!(all["items"][0]["ref"], shelf_of(&page, "albums")["items"][0]["ref"], "the group's page starts with the shelf's first row");
        assert_eq!(row_count(&all), 40);
        assert!(all["next"].is_null());
    }

    #[test]
    fn artist_subpages_have_translated_titles() {
        let (_folder, catalog) = offline_catalog();
        catalog.set_locale("es");
        answer_artist(&catalog);
        let page = catalog.artist_page("artist:3").unwrap();
        for (group, filter, english) in [("albums", None, "Albums"), ("singles", Some("EPSANDSINGLES"), "EPs & Singles"),
                                         ("appears", Some("COMPILATIONS"), "Appears on")] {
            answer(&catalog, "artists/3/albums", json!({"limit": 100, "offset": 0, "filter": filter}), albums(400, 1, 1));
            let subpage = catalog.page(&json!({"ref": format!("artist:3:{group}:0")})).unwrap();
            assert_eq!(subpage["title"], tr("es", english), "the {group} page");
            assert_ne!(subpage["title"], title_case(group), "the {group} page is not titled with its raw name");
            assert_eq!(shelf_of(&page, group)["title"], subpage["title"], "the {group} shelf and its page carry one title");
        }
        assert!(catalog.page(&json!({"ref": "artist:3:videos:0"})).is_err());
    }

    #[test]
    fn top_tracks_shelf_links_to_a_full_paged_page() {
        let (_folder, catalog) = offline_catalog();
        answer_artist(&catalog);
        let page = catalog.artist_page("artist:3").unwrap();
        let top = shelf_of(&page, "tracks");
        assert_eq!(row_count(top), 20);
        assert_eq!(top["more"], "artist-top:3");
        answer(&catalog, "artists/3/toptracks", json!({"limit": 100, "offset": 0}), tracks(1, 100, 150));
        answer(&catalog, "artists/3/toptracks", json!({"limit": 100, "offset": 100}), tracks(101, 50, 150));
        let first = catalog.page(&json!({"ref": "artist-top:3"})).unwrap();
        assert_eq!(first["title"], tr("en_US", "Popular tracks"));
        assert_eq!(row_count(&first), 100);
        assert_eq!(first["items"][0]["ref"], top["items"][0]["ref"], "the page's rows are the shelf's rows");
        assert_eq!(first["next"], "artist-top:3:100");
        let last = catalog.page(&json!({"ref": first["next"]})).unwrap();
        assert_eq!(row_count(&last), 50);
        assert!(last["next"].is_null(), "nothing comes after the last page");
        for bad in ["artist-top:3:-1", "artist-top:3:x", "artist-top:3/x", "artist-top:"] {
            assert!(catalog.page(&json!({"ref": bad})).is_err(), "{bad}");
        }
    }

    #[test]
    fn duplicate_recordings_are_folded() {
        let rows = |third_ms: i64| vec![
            json!({"ref": "track:1", "title": "Song", "isrc": "USAAA0000001", "duration_ms": 200_000}),
            json!({"ref": "track:2", "title": "Song", "isrc": "USAAA0000001", "duration_ms": 200_000}),
            json!({"ref": "track:3", "title": "SONG", "duration_ms": third_ms}),
        ];
        let refs = |kept: Vec<Value>| kept.iter().map(|row| row["ref"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(refs(dedupe_tracks(rows(201_500))), ["track:1"]);
        assert_eq!(refs(dedupe_tracks(rows(203_000))), ["track:1", "track:3"]);
        let two_codes = vec![json!({"ref": "track:4", "title": "Song", "isrc": "USAAA0000001", "duration_ms": 200_000}),
            json!({"ref": "track:5", "title": "Song", "isrc": "USBBB0000002", "duration_ms": 200_000})];
        assert_eq!(refs(dedupe_tracks(two_codes)), ["track:4", "track:5"], "two ISRCs are two recordings");
    }

    #[test]
    fn track_radio_falls_back_to_the_artist() {
        let artist_of = |track: &str| -> Result<String> { Ok(if track == "7" { "3".into() } else { String::new() }) };
        let first_of = |album: &str| -> Result<String> { Ok(if album == "4" { "7".into() } else { String::new() }) };
        assert_eq!(radio_paths("track:7", &artist_of, &first_of).unwrap(), ["tracks/7/radio", "artists/3/radio"]);
        assert_eq!(radio_paths("album:4", &artist_of, &first_of).unwrap(), ["tracks/7/radio", "artists/3/radio"]);
        assert_eq!(radio_paths("artist:3", &artist_of, &first_of).unwrap(), ["artists/3/radio"]);
        assert!(radio_paths("album:5", &artist_of, &first_of).unwrap().is_empty(), "an album without tracks has no radio");
        let unreadable = |_: &str| -> Result<String> { Err(Failure::new("unreachable")) };
        assert_eq!(radio_paths("track:7", &unreadable, &first_of).unwrap(), ["tracks/7/radio"], "an unread artist leaves the track's own radio");
        for bad in ["playlist:3", "track:", "track:7/x", "artist"] {
            assert!(radio_paths(bad, &artist_of, &first_of).is_err(), "{bad}");
        }
        // Through the source: an empty track radio gives way to its main artist's.
        let (_folder, catalog) = offline_catalog();
        answer(&catalog, "tracks/7", json!({}), json!({"id": 7, "title": "Song",
            "artists": [{"id": 2, "name": "Guest", "type": "FEATURED"}, {"id": 3, "name": "Artist", "type": "MAIN"}]}));
        answer(&catalog, "tracks/7/radio", json!({"limit": 100}), json!({"items": []}));
        answer(&catalog, "artists/3/radio", json!({"limit": 100}), tracks(50, 2, 2));
        let radio = catalog.playlist(&json!({"ref": "radio:track:7"})).unwrap();
        assert_eq!(radio["total"], 2);
        assert_eq!(radio["tracks"][0]["ref"], "track:50");
    }

    /// The `metadata` of playlist P in the cache, and its one track kept under the version `kept`.
    fn answer_playlist(catalog: &Catalog, metadata: Value, kept: &str) {
        answer(catalog, "playlists/P", json!({}), metadata);
        let entries = vec![json!({"type": "track", "item": {"id": 7, "title": "Song", "duration": 200}})];
        catalog.playlist_items.get(&catalog.playlist_items_key("P"), kept, || Ok(entries)).unwrap();
    }

    #[test]
    fn a_playlist_downloads_its_tracks_again_only_when_it_changed() {
        let (_folder, catalog) = offline_catalog();
        let stamp = "2026-12-01T10:00:00.000+0000";
        let metadata = json!({"uuid": "P", "title": "Mine", "lastUpdated": stamp});
        let version = playlist_version_of(stamp, &metadata);
        answer_playlist(&catalog, metadata, &version);
        let page = catalog.playlist(&json!({"ref": "playlist:P"})).unwrap();
        assert_eq!(page["total"], 1, "the kept tracks answer without the network");
        assert!(page["tracks"][0]["ref"].as_str().unwrap().starts_with("track:7@playlist:P@entry:"));
        let copy = || -> Result<Value> { Ok(json!([{"type": "track", "item": {"id": 7, "title": "Song", "duration": 200}}])) };
        catalog.cache.get(&cache_key(&["", "playlist-tracks", "P", &version]), copy).unwrap();
        catalog.forget_playlist("P");
        assert!(catalog.playlist(&json!({"ref": "playlist:P"})).is_err(),
            "after an own edit the tracks are downloaded again, from neither the store nor the five-minute copy");
        catalog.cache.clear();
        answer_playlist(&catalog, json!({"uuid": "P", "title": "Mine", "lastUpdated": "2026-12-02T10:00:00.000+0000"}), &version);
        catalog.cache.get(&cache_key(&["", "playlist-tracks", "P", &version]), copy).unwrap();
        assert!(catalog.playlist(&json!({"ref": "playlist:P"})).is_err(),
            "a newer version downloads them again, even with a five-minute copy of the older one");
    }

    #[test]
    fn a_playlist_without_a_last_update_is_kept_by_its_etag() {
        let (_folder, catalog) = offline_catalog();
        catalog.cache.get(&cache_key(&["", "playlist-etag", "P"]), || Ok(json!("\"v7\""))).unwrap();
        let metadata = json!({"uuid": "P", "title": "Mine"});
        let version = playlist_version_of("\"v7\"", &metadata);
        answer_playlist(&catalog, metadata, &version);
        assert_eq!(catalog.playlist(&json!({"ref": "playlist:P"})).unwrap()["total"], 1);
    }

    #[test]
    fn a_playlist_version_follows_its_track_count_and_last_added_track() {
        let stamp = "2026-12-01T10:00:00.000+0000";
        let before = json!({"uuid": "P", "lastUpdated": stamp, "numberOfTracks": 1, "lastItemAddedAt": stamp});
        let more = json!({"uuid": "P", "lastUpdated": stamp, "numberOfTracks": 2, "lastItemAddedAt": stamp});
        let added = json!({"uuid": "P", "lastUpdated": stamp, "numberOfTracks": 1, "lastItemAddedAt": "2026-12-03T10:00:00.000+0000"});
        assert_ne!(playlist_version_of(stamp, &before), playlist_version_of(stamp, &more));
        assert_ne!(playlist_version_of(stamp, &before), playlist_version_of(stamp, &added));
        assert_eq!(playlist_version_of(stamp, &before), playlist_version_of(stamp, &before.clone()));
        assert_eq!(playlist_version_of("", &before), "", "without a last update or an ETag nothing is kept");

        let (_folder, catalog) = offline_catalog();
        answer_playlist(&catalog, before.clone(), &playlist_version_of(stamp, &before));
        assert_eq!(catalog.playlist(&json!({"ref": "playlist:P"})).unwrap()["total"], 1);
        catalog.cache.clear();
        answer(&catalog, "playlists/P", json!({}), more);
        assert!(catalog.playlist(&json!({"ref": "playlist:P"})).is_err(), "a track count that moved misses the kept tracks");
    }

    #[test]
    fn a_kept_playlist_leaves_no_five_minute_copy() {
        let (_folder, catalog) = offline_catalog();
        let stamp = "2026-12-01T10:00:00.000+0000";
        let metadata = json!({"uuid": "P", "title": "Mine", "lastUpdated": stamp, "numberOfTracks": 1});
        let version = playlist_version_of(stamp, &metadata);
        answer(&catalog, "playlists/P", json!({}), metadata);
        let copy = cache_key(&["", "playlist-tracks", "P", &version]);
        catalog.cache.get(&copy, || Ok(json!([{"type": "track", "item": {"id": 7, "title": "Song", "duration": 200}}]))).unwrap();
        assert_eq!(catalog.playlist(&json!({"ref": "playlist:P"})).unwrap()["total"], 1, "read through the five-minute copy");
        assert!(catalog.cache.get(&copy, || Err(Failure::new("absent"))).is_err(), "the store keeps the only copy");
        assert_eq!(catalog.playlist(&json!({"ref": "playlist:P"})).unwrap()["total"], 1, "and answers from it");
    }

    #[test]
    fn forgetting_every_playlist_drops_the_kept_tracks() {
        let (_folder, catalog) = offline_catalog();
        let stamp = "2026-12-01T10:00:00.000+0000";
        let metadata = json!({"uuid": "P", "title": "Mine", "lastUpdated": stamp});
        let version = playlist_version_of(stamp, &metadata);
        answer_playlist(&catalog, metadata, &version);
        assert!(catalog.playlist(&json!({"ref": "playlist:P"})).is_ok());
        catalog.forget_playlists();
        assert!(catalog.playlist(&json!({"ref": "playlist:P"})).is_err(), "a sign-out drops them");
    }

    #[test]
    fn an_opened_album_names_the_composers_of_its_tracks() {
        let folder = tempfile::tempdir().unwrap();
        let until = crate::client::now() + 3600.0;
        std::fs::write(folder.path().join("credits.json"), json!({"version": 1, "accounts": {"user-1": {"4": {
            "tracks": {"7": ["Clara Schumann"]}, "expires": {"7": until}, "offset": 1, "total": 1,
            "checked_at": until - 3600.0, "seen": ["7"]}}}}).to_string()).unwrap();
        // Nothing listens there: every answer comes from the caches.
        let client = Arc::new(Client::mocked(folder.path(), "user-1", "http://127.0.0.1:9".into()));
        let credits = Arc::new(Credits::new(client.clone(), folder.path()));
        let catalog = Catalog::new(client, Arc::new(Cache::default()), Some(credits));
        catalog.cache.get(&cache_key(&["user-1", "albums/4", &json!({}).to_string(), "v1"]), || Ok(json!({"id": 4, "title": "Record"}))).unwrap();
        catalog.cache.get(&cache_key(&["user-1", "album-tracks", "4"]), || Ok(json!([{"id": 7, "title": "Song", "duration": 200}]))).unwrap();
        let album = catalog.album(&json!({"ref": "album:4"})).unwrap();
        assert_eq!(album["tracks"][0]["composers"], json!(["Clara Schumann"]), "{album}");
        assert_eq!(album["tracks"][0]["ref"], "track:7@album:4");
    }

    #[test]
    fn records_keep_the_card_image_and_name_the_header_one() {
        let (_folder, catalog) = offline_catalog();
        answer(&catalog, "albums/4", json!({}), json!({"id": 4, "title": "Record", "cover": "ab-cd", "numberOfTracks": 1}));
        catalog.cache.get(&cache_key(&["", "album-tracks", "4"]), || Ok(json!([{"id": 7, "title": "Song", "duration": 200}]))).unwrap();
        let album = catalog.album(&json!({"ref": "album:4"})).unwrap();
        assert!(album["album"]["image"].as_str().unwrap().ends_with("/ab/cd/640x640.jpg"), "{album}");
        assert!(album["album"]["header_image"].as_str().unwrap().ends_with("/ab/cd/1280x1280.jpg"), "{album}");

        let stamp = "2026-12-01T10:00:00.000+0000";
        let metadata = json!({"uuid": "P", "title": "Mine", "lastUpdated": stamp, "squareImage": "sq-1", "image": "re-1"});
        answer_playlist(&catalog, metadata.clone(), &playlist_version_of(stamp, &metadata));
        let playlist = catalog.playlist(&json!({"ref": "playlist:P"})).unwrap();
        assert_eq!(playlist["playlist"]["image"], card(&metadata, Some("playlist"), "")["image"], "{playlist}");
        assert!(playlist["playlist"]["header_image"].as_str().unwrap().ends_with("/sq/1/1080x1080.jpg"), "{playlist}");

        let mix = json!({"id": "m1", "title": "Mix", "images": {
            "MEDIUM": {"width": 640, "url": "https://resources.tidal.com/images/m/640x640.jpg"},
            "LARGE": {"width": 1500, "url": "https://resources.tidal.com/images/m/1500x1500.jpg"}}});
        answer(&catalog, "pages/mix", json!({"mixId": "m1", "deviceType": "BROWSER"}), json!({"rows": [{"modules": [{"mix": mix}]}]}));
        catalog.cache.get(&cache_key(&["", "mix", "m1"]), || Ok(json!([]))).unwrap();
        let opened = catalog.playlist(&json!({"ref": "mix:m1"})).unwrap();
        assert!(opened["playlist"]["image"].as_str().unwrap().ends_with("/640x640.jpg"), "{opened}");
        assert!(opened["playlist"]["header_image"].as_str().unwrap().ends_with("/1500x1500.jpg"), "{opened}");

        // The album's own page still shows the header picture.
        answer(&catalog, "albums/4/review", json!({}), json!({}));
        answer(&catalog, "albums/4/similar", json!({}), json!({"items": []}));
        let page = catalog.page(&json!({"ref": "album:4"})).unwrap();
        assert!(page["image"].as_str().unwrap().ends_with("/ab/cd/1280x1280.jpg"), "{page}");
    }

    #[test]
    fn the_first_radio_with_tracks_plays() {
        let failure = |status: u16| {
            let mut failure = Failure::new("Tidal could not complete the request.");
            failure.status = Some(status);
            failure
        };
        let paths: Vec<String> = ["a", "b", "c"].iter().map(|path| path.to_string()).collect();
        let found = vec![json!({"ref": "track:1"})];
        let run = |answers: Vec<Result<Vec<Value>>>| {
            let mut answers = answers.into_iter();
            let mut asked: Vec<String> = Vec::new();
            let result = first_radio(&paths, &mut |path| {
                asked.push(path.to_string());
                answers.next().expect("an answer for each radio asked")
            });
            (result, asked)
        };
        let (result, asked) = run(vec![Err(failure(404)), Ok(found.clone())]);
        assert_eq!((result.unwrap(), asked), (found.clone(), vec!["a".to_string(), "b".to_string()]), "a missing radio gives way");
        let (result, asked) = run(vec![Ok(Vec::new()), Ok(found.clone())]);
        assert_eq!((result.unwrap(), asked), (found.clone(), vec!["a".to_string(), "b".to_string()]), "an empty radio gives way");
        let (result, asked) = run(vec![Err(failure(429)), Ok(found.clone())]);
        assert_eq!(result.unwrap_err().status, Some(429), "a limit stops with its error");
        assert_eq!(asked, vec!["a".to_string()]);
        let (result, asked) = run(vec![Err(failure(404)), Ok(Vec::new()), Err(failure(404))]);
        assert!(result.unwrap().is_empty(), "no radio with tracks is an empty radio, not a missing one");
        assert_eq!(asked.len(), 3);
        assert!(first_radio(&[], &mut |_| panic!("nothing to ask")).unwrap().is_empty());
    }

    #[test]
    fn an_album_without_tracks_offers_no_radio() {
        let (_folder, catalog) = offline_catalog();
        answer(&catalog, "albums/5", json!({}), json!({"id": 5, "title": "Empty", "cover": "ab-cd", "numberOfTracks": 0}));
        catalog.cache.get(&cache_key(&["", "album-tracks", "5"]), || Ok(json!([]))).unwrap();
        answer(&catalog, "albums/5/review", json!({}), json!({}));
        answer(&catalog, "albums/5/similar", json!({}), json!({"items": []}));
        let page = catalog.page(&json!({"ref": "album:5"})).unwrap();
        let shelves = page["shelves"].as_array().unwrap();
        assert!(!shelves.is_empty(), "{page}");
        assert!(shelves.iter().all(|shelf| shelf["id"] != "radio"), "{page}");
    }

    #[test]
    fn a_playlist_without_a_version_reads_as_before() {
        let (_folder, catalog) = offline_catalog();
        // Neither a last update nor an ETag (the offline ETag read fails): today's five-minute copy answers.
        answer(&catalog, "playlists/P", json!({}), json!({"uuid": "P", "title": "Mine"}));
        catalog.cache.get(&cache_key(&["", "playlist-tracks", "P"]),
            || Ok(json!([{"type": "track", "item": {"id": 7, "title": "Song", "duration": 200}}]))).unwrap();
        assert_eq!(catalog.playlist(&json!({"ref": "playlist:P"})).unwrap()["total"], 1);
        catalog.cache.clear();
        answer(&catalog, "playlists/P", json!({}), json!({"uuid": "P", "title": "Mine"}));
        assert!(catalog.playlist(&json!({"ref": "playlist:P"})).is_err(), "the store kept nothing");
    }

    #[test]
    fn a_playlist_too_long_to_keep_reads_as_before() {
        let (_folder, catalog) = offline_catalog();
        let stamp = "2026-12-01T10:00:00.000+0000";
        let metadata = json!({"uuid": "P", "title": "Long", "lastUpdated": stamp});
        let version = playlist_version_of(stamp, &metadata);
        answer(&catalog, "playlists/P", json!({}), metadata.clone());
        let entries: Vec<Value> = (0..10_001).map(|id| json!({"type": "track", "item": {"id": id, "title": "Song"}})).collect();
        catalog.cache.get(&cache_key(&["", "playlist-tracks", "P", &version]), || Ok(Value::Array(entries))).unwrap();
        for _ in 0..2 {
            assert_eq!(catalog.playlist(&json!({"ref": "playlist:P"})).unwrap()["total"], 10_001, "the five-minute copy answers");
        }
        catalog.cache.clear();
        answer(&catalog, "playlists/P", json!({}), metadata);
        assert!(catalog.playlist(&json!({"ref": "playlist:P"})).is_err(), "the store did not keep it");
    }

    #[test]
    fn an_album_page_offers_its_radio_button() {
        let (_folder, catalog) = offline_catalog();
        answer(&catalog, "albums/4", json!({}), json!({"id": 4, "title": "Record", "cover": "ab-cd", "numberOfTracks": 1,
            "artists": [{"id": 3, "name": "Artist", "type": "MAIN"}]}));
        catalog.cache.get(&cache_key(&["", "album-tracks", "4"]), || Ok(json!([{"id": 7, "title": "Song", "duration": 200}]))).unwrap();
        answer(&catalog, "albums/4/review", json!({}), json!({}));
        answer(&catalog, "albums/4/similar", json!({}), json!({"items": []}));
        let page = catalog.page(&json!({"ref": "album:4"})).unwrap();
        let radios: Vec<&Value> = page["shelves"].as_array().unwrap().iter()
            .filter(|shelf| shelf["items"].as_array().is_some_and(|items| items.len() == 1 && items[0]["ref"] == "radio:album:4")).collect();
        assert_eq!(radios.len(), 1, "one shelf holds only the album's radio");
        assert_eq!(radios[0]["items"][0]["kind"], "playlist");
        // The radio it opens plays its first track's radio.
        answer(&catalog, "tracks/7", json!({}), json!({"id": 7, "title": "Song", "artist": {"id": 3, "name": "Artist"}}));
        answer(&catalog, "tracks/7/radio", json!({"limit": 100}), tracks(60, 3, 3));
        let radio = catalog.playlist(&json!({"ref": "radio:album:4"})).unwrap();
        assert_eq!(radio["playlist"]["ref"], "radio:album:4");
        assert_eq!(radio["total"], 3);
    }
}
