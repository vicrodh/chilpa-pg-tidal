//! Explicit playlist writes with ownership, snapshot and ETag checks.

use crate::catalog::{snapshot_id, Catalog};
use crate::client::Client;
use crate::folders::action as folder_action;
use crate::items::{ident, reference, unbox};
use crate::json::{at, str_at, text, truthy};
use crate::state::{Failure, Result};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const FOLDER_ACTIONS: [&str; 4] = ["folder.create", "folder.rename", "playlist.folder", "folder.delete"];

pub struct Playlists {
    client: Arc<Client>,
    catalog: Arc<Catalog>,
    lock: Mutex<()>,
}

impl Playlists {
    pub fn new(client: Arc<Client>, catalog: Arc<Catalog>) -> Playlists {
        Playlists { client, catalog, lock: Mutex::new(()) }
    }

    fn write(&self, path: &str, method: &str, data: Option<Value>, etag: Option<&str>) -> Result<(Value, String)> {
        self.client.request(path, &json!({}), method, data.as_ref(), etag, false, None)
    }

    pub fn action(&self, params: &Value) -> Result<Value> {
        let action = str_at(params, "action");
        if action == "playlist.search" {
            let found = self.catalog.search(params)?;
            return Ok(json!({"read_only": true, "items": found["tracks"]}));
        }
        let _writing = self.lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if FOLDER_ACTIONS.contains(&action) {
            let result = folder_action(&self.client, params, &self.catalog.locale())?;
            if action == "playlist.folder" {
                if let Ok((_, key)) = reference(str_at(params, "ref"), Some("playlist")) {
                    self.catalog.forget_playlist(&key);
                }
            }
            self.catalog.cache.clear();
            return Ok(result);
        }
        if action == "playlist.create" || action == "playlist.copy" {
            return self.create(params, action == "playlist.copy");
        }
        let reference_text = str_at(params, "ref");
        let (kind, key) = reference(reference_text, None)?;
        if action == "favorite" {
            return self.favorite(&kind, &key, at(params, "on") == &json!(true));
        }
        if kind != "playlist" {
            return Err(Failure::invalid("This action needs a playlist."));
        }
        let raw = self.client.get(&format!("playlists/{key}"), &json!({}))?;
        if text(at(at(&raw, "creator"), "id")) != self.client.user() || at(&raw, "type").as_str() == Some("EDITORIAL") {
            return Err(Failure::new("Only your own playlists can be edited."));
        }
        let edited = self.edit(action, &key, params);
        // Every edit forgets the playlist's kept tracks, even one that failed
        // partway, since it may have changed them all the same.
        self.catalog.forget_playlist(&key);
        edited?;
        Ok(json!({"changed_refs": [reference_text]}))
    }

    /// Writes one edit to the user's own playlist `key`.
    fn edit(&self, action: &str, key: &str, params: &Value) -> Result<()> {
        let path = format!("playlists/{key}");
        match action {
            "playlist.update" => {
                self.write(&path, "POST", Some(json!({"title": title(params)?, "description": text(at(params, "description"))})), None)?;
                self.visibility(key, truthy(at(params, "public")))?;
            }
            "playlist.delete" => {
                self.write(&path, "DELETE", None, None)?;
            }
            "playlist.add" | "playlist.remove" | "playlist.move" => {
                // Read metadata and items under one version; fetching both sides catches
                // edits racing a paginated read. The mutation is conditioned on that ETag.
                let (_, before) = self.client.request(&path, &json!({"limit": 1}), "GET", None, None, false, None)?;
                let entries = self.client.all(&format!("{path}/items"))?;
                let (_, after) = self.client.request(&path, &json!({"limit": 1}), "GET", None, None, false, None)?;
                if before.is_empty() || before != after {
                    return Err(Failure::new("The playlist changed. Refresh it before editing."));
                }
                if action == "playlist.add" {
                    let tracks = at(params, "tracks").as_array().filter(|tracks| (1..=100).contains(&tracks.len()))
                        .ok_or_else(|| Failure::invalid("Choose between 1 and 100 tracks."))?;
                    let ids = tracks.iter().map(|track| reference(&text(track), Some("track")).map(|found| found.1)).collect::<Result<Vec<_>>>()?;
                    self.write(&format!("{path}/items"), "POST",
                        Some(json!({"trackIds": ids.join(","), "onDupes": "ADD", "onArtifactNotFound": "FAIL"})), Some(&after))?;
                } else {
                    let indices = members(at(params, "members"), &entries)?;
                    let target = format!("{path}/items/{}", indices.iter().map(usize::to_string).collect::<Vec<_>>().join(","));
                    if action == "playlist.remove" {
                        self.write(&target, "DELETE", None, Some(&after))?;
                    } else {
                        let position = at(params, "before");
                        let valid = (position.is_i64() || position.is_u64()) && position.as_i64().is_some_and(|p| p >= 0 && p as usize <= entries.len());
                        if !valid {
                            return Err(Failure::invalid("Invalid destination position."));
                        }
                        self.write(&target, "POST", Some(json!({"toIndex": position})), Some(&after))?;
                    }
                }
            }
            _ => return Err(Failure::invalid("Unknown playlist action.")),
        }
        Ok(())
    }

    fn visibility(&self, key: &str, public: bool) -> Result<()> {
        let path = format!("playlists/{key}/set-{}", if public { "public" } else { "private" });
        self.client.request(&path, &json!({}), "PUT", None, None, true, None).map(|_| ())
    }

    fn create(&self, params: &Value, copy: bool) -> Result<Value> {
        let mut tracks = Vec::new();
        if copy {
            let (_, key) = reference(str_at(params, "ref"), Some("playlist"))?;
            tracks = self.client.all(&format!("playlists/{key}/items"))?.iter()
                .filter(|value| match at(value, "type") { Value::Null => true, other => text(other).to_lowercase() == "track" })
                .map(|value| ident(unbox(value))).collect();
        }
        let name = title(params)?;
        let (result, _) = self.client.request("my-collection/playlists/folders/create-playlist",
            &json!({"name": name, "description": text(at(params, "description")), "folderId": "root"}), "PUT", None, None, true, None)?;
        let created = if truthy(at(&result, "data")) { at(&result, "data") } else { &result };
        let key = ident(created);
        if key.is_empty() {
            return Err(Failure::new("Tidal did not identify the new playlist. Refresh your library before retrying."));
        }
        let finish = || -> Result<()> {
            self.visibility(&key, truthy(at(params, "public")))?;
            for chunk in tracks.chunks(100) {
                let (_, etag) = self.client.request(&format!("playlists/{key}"), &json!({}), "GET", None, None, false, None)?;
                if etag.is_empty() {
                    return Err(Failure::new("Tidal did not return a playlist version."));
                }
                self.write(&format!("playlists/{key}/items"), "POST",
                    Some(json!({"trackIds": chunk.join(","), "onDupes": "ADD", "onArtifactNotFound": "FAIL"})), Some(&etag))?;
            }
            Ok(())
        };
        let finished = finish();
        // Like every playlist an action writes, the new one is read afresh.
        self.catalog.forget_playlist(&key);
        if finished.is_err() {
            self.catalog.cache.clear();
            return Err(Failure::new(format!("Playlist {key} was created, but not all changes completed. Refresh your library and inspect it before retrying.")));
        }
        Ok(json!({"changed_refs": [format!("playlist:{key}")], "ref": format!("playlist:{key}")}))
    }

    fn favorite(&self, kind: &str, key: &str, on: bool) -> Result<Value> {
        if !FAVORITE_KINDS.contains(&kind) {
            return Err(Failure::invalid("This item cannot be saved as a favorite."));
        }
        let (method, path, form, v2) = favorite_request(kind, key, on, &self.client.user());
        self.client.request(&path, &json!({}), method, form.as_ref(), None, v2, None)?;
        Ok(json!({"changed_refs": [format!("{kind}:{key}")]}))
    }
}

/// What can be saved to, or removed from, the account's collection.
const FAVORITE_KINDS: [&str; 5] = ["album", "artist", "track", "playlist", "mix"];

/// The request that saves (`on`) or removes one favorite of `user`: the
/// method, the path, the form and whether the path is on v2. `kind` is one of
/// `FAVORITE_KINDS`. Albums, artists, tracks and playlists are v1 favorites;
/// mixes and radios are saved on v2, with the mix in the query.
fn favorite_request(kind: &str, key: &str, on: bool, user: &str) -> (&'static str, String, Option<Value>, bool) {
    if kind == "mix" {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("mixIds", key)
            .append_pair("onArtifactNotFound", "FAIL")
            .finish();
        let change = if on { "add" } else { "remove" };
        return ("PUT", format!("favorites/mixes/{change}?{query}"), None, true);
    }
    let path = format!("users/{user}/favorites/{kind}s");
    if on {
        let field = if kind == "playlist" { "uuids".to_string() } else { format!("{kind}Ids") };
        let mut data = json!({"onArtifactNotFound": "FAIL"});
        data[field] = json!(key);
        ("POST", path, Some(data), false)
    } else {
        ("DELETE", format!("{path}/{key}"), None, false)
    }
}

pub fn title(params: &Value) -> Result<String> {
    let value = text(at(params, "title")).trim().to_string();
    if value.is_empty() || value.chars().count() > 250 {
        return Err(Failure::invalid("Enter a playlist name of at most 250 characters."));
    }
    Ok(value)
}

/// The positions of the chosen occurrences, checked against the snapshot they came from.
pub fn members(values: &Value, entries: &[Value]) -> Result<Vec<usize>> {
    let values = values.as_array().filter(|values| !values.is_empty()).ok_or_else(|| Failure::invalid("Choose playlist entries first."))?;
    let expected = snapshot_id(entries);
    let mut positions = Vec::new();
    for value in values {
        let raw = text(value);
        let parts: Vec<&str> = raw.split(':').collect();
        let [snapshot, position, track] = parts[..] else { return Err(Failure::invalid("Invalid playlist entry.")) };
        let position: i64 = position.trim().parse().map_err(|_| Failure::invalid("Invalid playlist entry."))?;
        if snapshot != expected || position < 0 || position as usize >= entries.len() || ident(unbox(&entries[position as usize])) != track {
            return Err(Failure::new("The playlist changed. Refresh it before editing."));
        }
        positions.push(position as usize);
    }
    positions.sort_unstable();
    positions.dedup();
    Ok(positions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_actions_route_folder_delete() {
        for action in ["folder.create", "folder.rename", "playlist.folder", "folder.delete"] {
            assert!(FOLDER_ACTIONS.contains(&action), "{action} must go to the folder actions");
        }
    }

    #[test]
    fn members_resolve_to_sorted_unique_positions_of_the_same_snapshot() {
        let entries = vec![json!({"type": "track", "item": {"id": 7}}), json!({"type": "track", "item": {"id": 7}})];
        let snapshot = snapshot_id(&entries);
        let chosen = json!([format!("{snapshot}:1:7"), format!("{snapshot}:0:7"), format!("{snapshot}:1:7")]);
        assert_eq!(members(&chosen, &entries).unwrap(), vec![0, 1]);
        assert!(members(&json!([format!("{snapshot}:1:8")]), &entries).is_err());
        assert!(members(&json!(["other:0:7"]), &entries).is_err());
    }

    #[test]
    fn favorite_requests_match_tidal() {
        let pair = |name: &str, value: &str| (name.to_string(), value.to_string());
        // Albums, artists, tracks and playlists: v1, as before mixes could be saved.
        for (kind, key, field) in [("album", "4", "albumIds"), ("artist", "3", "artistIds"), ("track", "7", "trackIds"),
            ("playlist", "aa-bb", "uuids")] {
            let (method, path, form, v2) = favorite_request(kind, key, true, "9");
            assert_eq!((method, path.as_str(), v2), ("POST", format!("users/9/favorites/{kind}s").as_str(), false), "{kind}");
            let sent = form.as_ref().map(crate::client::pairs);
            assert_eq!(sent, Some(vec![pair("onArtifactNotFound", "FAIL"), pair(field, key)]), "{kind}: the form, in order");
            assert_eq!(favorite_request(kind, key, false, "9"),
                ("DELETE", format!("users/9/favorites/{kind}s/{key}"), None, false), "{kind}");
        }

        // Mixes and radios: v2, the mix in the query, the same for saving and removing.
        let query = "mixIds=0017abc&onArtifactNotFound=FAIL";
        assert_eq!(favorite_request("mix", "0017abc", true, "9"),
            ("PUT", format!("favorites/mixes/add?{query}"), None, true));
        assert_eq!(favorite_request("mix", "0017abc", false, "9"),
            ("PUT", format!("favorites/mixes/remove?{query}"), None, true));
        let (_, path, _, _) = favorite_request("mix", "0017abc", true, "9");
        let url = url::Url::parse(crate::client::V2).unwrap().join(&path).unwrap();
        assert_eq!(url.as_str(), format!("https://api.tidal.com/v2/favorites/mixes/add?{query}"), "the client keeps the query");
        let (_, path, _, _) = favorite_request("mix", "a&b=c d", true, "9");
        assert_eq!(path, "favorites/mixes/add?mixIds=a%26b%3Dc+d&onArtifactNotFound=FAIL", "a key cannot add to the query");

        assert!(FAVORITE_KINDS.contains(&"mix"));
        assert!(!FAVORITE_KINDS.contains(&"folder"));
    }

    #[test]
    fn a_playlist_name_is_required_and_bounded() {
        assert!(title(&json!({"title": "  "})).is_err());
        assert!(title(&json!({"title": "x".repeat(251)})).is_err());
        assert_eq!(title(&json!({"title": " Mine "})).unwrap(), "Mine");
    }
}
