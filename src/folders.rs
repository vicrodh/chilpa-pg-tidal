//! Native collection folders retain their own identities and membership.

use crate::catalog::Catalog;
use crate::client::Client;
use crate::items::{card, reference};
use crate::i18n::tr;
use crate::json::{at, first, int_at, list_at, str_at, text};
use crate::state::{Failure, Result};
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};

pub const PATH: &str = "my-collection/playlists/folders";
/// Why a folder that still holds something is not deleted.
const NOT_EMPTY: &str = "Move or delete the playlists in this folder first.";

pub fn folder_id(value: &Value) -> Result<String> {
    let value = if value.is_null() || text(value).is_empty() { "root".to_string() } else { text(value) };
    if value == "root" {
        return Ok(value);
    }
    let key = value.strip_prefix("folder:").unwrap_or(&value);
    uuid::Uuid::parse_str(key).map(|id| id.hyphenated().to_string()).map_err(|_| Failure::invalid("Invalid folder reference."))
}

pub fn collection(catalog: &Catalog) -> Result<Value> {
    let mut pending = VecDeque::from(["root".to_string()]);
    let mut seen = HashSet::new();
    let (mut folders, mut playlists) = (Vec::new(), Vec::new());
    let user = catalog.client.user();
    while let Some(parent) = pending.pop_front() {
        if !seen.insert(parent.clone()) {
            continue;
        }
        if seen.len() > 1000 {
            return Err(Failure::new("The folder collection exceeds the current limit."));
        }
        let native = if parent == "root" { String::new() } else { format!("folder:{parent}") };
        let mut offset = 0;
        loop {
            if offset >= 100000 {
                return Err(Failure::new("The playlist collection exceeds the current limit."));
            }
            let page = catalog.get_v2(PATH, &json!({"folderId": parent, "limit": 50, "offset": offset, "order": "NAME"}))?;
            let batch = list_at(&page, "items");
            for entry in batch {
                let raw = if at(entry, "data").is_object() { at(entry, "data").clone() } else { json!({}) };
                let kind = {
                    let own = at(entry, "itemType");
                    text(if own.is_null() { at(&raw, "itemType") } else { own }).to_uppercase()
                };
                if kind == "FOLDER" {
                    let key = folder_id(at(&raw, "id"))?;
                    if key == "root" {
                        continue;
                    }
                    folders.push(folder_entry(entry, &raw, &native, &key));
                    pending.push_back(key);
                } else if kind == "PLAYLIST" {
                    let mut item = card(&raw, Some("playlist"), &user);
                    item["native_folder"] = json!(native);
                    playlists.push(item);
                }
            }
            if batch.len() < 50 || offset + batch.len() as i64 >= int_at(&page, "totalNumberOfItems", 100001) {
                break;
            }
            offset += 50;
        }
    }
    Ok(json!({"items": playlists, "folders": folders}))
}

/// One folder of the collection; every native folder can be deleted.
fn folder_entry(entry: &Value, raw: &Value, parent: &str, key: &str) -> Value {
    let name = first(entry, &["name"]);
    let name = if name.is_null() { text(at(raw, "name")) } else { text(name) };
    json!({"ref": format!("folder:{key}"), "name": name, "parent": parent, "deletable": true})
}

/// The measured request that removes a folder: method, path and query.
fn delete_request(key: &str) -> Result<(&'static str, String, Value)> {
    if key == "root" {
        return Err(Failure::invalid("Choose a folder to delete."));
    }
    let key = folder_id(&json!(key))?;
    Ok(("PUT", format!("{PATH}/remove"), json!({"trns": format!("trn:folder:{key}")})))
}

/// A 404 on delete means the folder no longer exists.
fn is_already_gone(failure: &Failure) -> bool {
    failure.status == Some(404)
}

/// Tidal's own words are not kept by the client, so a refusal of the request
/// itself (not of the session or the rate) gets the usual explanation.
fn delete_refusal(failure: Failure, locale: &str) -> Failure {
    match failure.status {
        Some(status) if (400..500).contains(&status) && status != 401 && status != 429 => {
            Failure { message: tr(locale, NOT_EMPTY), ..failure }
        }
        _ => failure,
    }
}

/// The one-entry read of a folder's contents, as the library sync reads a
/// folder page.
fn contents_request(key: &str) -> Value {
    json!({"folderId": key, "limit": 1, "offset": 0, "order": "NAME"})
}

/// Deletes a folder only when it holds nothing: one that still lists a
/// playlist or a folder is refused before the delete is sent, so nothing in
/// it goes with it. A folder already gone, on the read or on the delete, is
/// what was asked for. `send` makes a v2 request: method, path and query.
fn delete_folder(key: &str, locale: &str, send: &mut dyn FnMut(&str, &str, &Value) -> Result<Value>) -> Result<()> {
    let (method, path, query) = delete_request(key)?;
    let key = folder_id(&json!(key))?;
    let contents = match send("GET", PATH, &contents_request(&key)) {
        Ok(contents) => contents,
        Err(failure) if is_already_gone(&failure) => return Ok(()),
        Err(failure) => return Err(failure),
    };
    if int_at(&contents, "totalNumberOfItems", 0) > 0 || !list_at(&contents, "items").is_empty() {
        return Err(Failure::new(tr(locale, NOT_EMPTY)));
    }
    match send(method, &path, &query) {
        Ok(_) => Ok(()),
        // Already gone, deleted on another device: that is what was asked for.
        Err(failure) if is_already_gone(&failure) => Ok(()),
        Err(failure) => Err(delete_refusal(failure, locale)),
    }
}

pub fn action(client: &Client, params: &Value, locale: &str) -> Result<Value> {
    let operation = str_at(params, "action");
    let put = |path: &str, query: Value| client.request(&format!("{PATH}/{path}"), &query, "PUT", None, None, true, None);
    match operation {
        "folder.create" => {
            let name = text(at(params, "title")).trim().to_string();
            if name.is_empty() {
                return Err(Failure::invalid("Enter a folder name."));
            }
            put("create-folder", json!({"name": name, "folderId": folder_id(at(params, "parent"))?}))?;
        }
        "folder.rename" => {
            let key = folder_id(at(params, "ref"))?;
            let name = text(at(params, "title")).trim().to_string();
            if key == "root" || name.is_empty() {
                return Err(Failure::invalid("Choose a folder and a name."));
            }
            put("rename", json!({"trn": format!("trn:folder:{key}"), "name": name}))?;
        }
        "playlist.folder" => {
            let key = reference(str_at(params, "ref"), Some("playlist"))?.1;
            put("move", json!({"trns": format!("trn:playlist:{key}"), "folderId": folder_id(at(params, "folder"))?}))?;
        }
        "folder.delete" => {
            let key = folder_id(at(params, "ref"))?;
            delete_folder(&key, locale, &mut |method, path, query| {
                client.request(path, query, method, None, None, true, None).map(|(answer, _)| answer)
            })?;
        }
        _ => return Err(Failure::invalid("Unknown folder action.")),
    }
    Ok(json!({"changed_refs": [str_at(params, "ref")], "folders_changed": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_are_marked_deletable() {
        let entry = json!({"name": "Mine", "data": {"id": "6a1b7c1e-1f2e-4a53-8d07-3c3e7a1d2b11"}});
        let found = folder_entry(&entry, at(&entry, "data"), "", "6a1b7c1e-1f2e-4a53-8d07-3c3e7a1d2b11");
        assert_eq!(found["deletable"], json!(true));
        assert_eq!(found["ref"], json!("folder:6a1b7c1e-1f2e-4a53-8d07-3c3e7a1d2b11"));
        assert_eq!(found["name"], json!("Mine"));
    }

    #[test]
    fn folder_delete_builds_the_measured_request() {
        let id = "6a1b7c1e-1f2e-4a53-8d07-3c3e7a1d2b11";
        let (method, path, query) = delete_request(id).unwrap();
        assert_eq!(method, "PUT");
        assert_eq!(path, "my-collection/playlists/folders/remove");
        assert_eq!(query, json!({"trns": format!("trn:folder:{id}")}));
        assert_eq!(delete_request("root").unwrap_err().code, -32602);
        assert_eq!(delete_request("not-a-uuid").unwrap_err().code, -32602);
    }

    const FOLDER: &str = "6a1b7c1e-1f2e-4a53-8d07-3c3e7a1d2b11";

    /// Runs a delete against canned answers; every request it sent.
    fn delete_with(contents: Result<Value>, removal: Result<Value>) -> (Result<()>, Vec<(String, String, Value)>) {
        let mut sent = Vec::new();
        let (mut contents, mut removal) = (Some(contents), Some(removal));
        let result = delete_folder(FOLDER, "en", &mut |method, path, query| {
            sent.push((method.to_string(), path.to_string(), query.clone()));
            if method == "GET" { contents.take().expect("one read") } else { removal.take().expect("one delete") }
        });
        (result, sent)
    }

    fn status(code: u16) -> Failure {
        let mut failure = Failure::new("Tidal could not complete the request.");
        failure.status = Some(code);
        failure
    }

    #[test]
    fn a_folder_that_holds_something_is_not_deleted() {
        let holding = [json!({"totalNumberOfItems": 3, "items": [{"itemType": "PLAYLIST"}]}),
            json!({"totalNumberOfItems": 2, "items": []}), json!({"items": [{"itemType": "FOLDER"}]})];
        for contents in holding {
            let (result, sent) = delete_with(Ok(contents.clone()), Ok(json!({})));
            assert_eq!(result.unwrap_err().message, NOT_EMPTY, "{contents}");
            assert_eq!(sent.len(), 1, "{contents}: no delete is sent");
            assert_eq!(sent[0], ("GET".to_string(), PATH.to_string(), contents_request(FOLDER)));
        }
        assert_eq!(contents_request(FOLDER), json!({"folderId": FOLDER, "limit": 1, "offset": 0, "order": "NAME"}));
    }

    #[test]
    fn an_empty_folder_is_deleted() {
        let (result, sent) = delete_with(Ok(json!({"totalNumberOfItems": 0, "items": []})), Ok(json!({})));
        assert!(result.is_ok(), "{result:?}");
        let (method, path, query) = delete_request(FOLDER).unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1], (method.to_string(), path, query), "the delete follows the read");
    }

    #[test]
    fn a_folder_already_gone_is_deleted() {
        let (result, sent) = delete_with(Err(status(404)), Ok(json!({})));
        assert!(result.is_ok(), "a 404 on the read: {result:?}");
        assert_eq!(sent.len(), 1, "nothing is left to delete");
        let (result, sent) = delete_with(Ok(json!({"totalNumberOfItems": 0, "items": []})), Err(status(404)));
        assert!(result.is_ok(), "a 404 on the delete: {result:?}");
        assert_eq!(sent.len(), 2);
        let (result, _) = delete_with(Ok(json!({"totalNumberOfItems": 0})), Err(status(400)));
        assert_eq!(result.unwrap_err().message, NOT_EMPTY, "a refused delete explains itself");
        let (result, sent) = delete_with(Err(status(503)), Ok(json!({})));
        assert_eq!(result.unwrap_err().status, Some(503), "a read that fails otherwise stops the delete");
        assert_eq!(sent.len(), 1);
    }

    #[test]
    fn a_refused_delete_explains_itself_but_a_session_failure_does_not() {
        let mut refused = Failure::new("Tidal could not complete the request.");
        refused.status = Some(400);
        assert_eq!(delete_refusal(refused, "en").message, "Move or delete the playlists in this folder first.");
        let mut gone = Failure::new("This item is no longer available.");
        gone.status = Some(404);
        assert!(is_already_gone(&gone));
        assert!(!is_already_gone(&Failure::new("x")));
        let mut signed_out = Failure::new("Sign in to Tidal again.");
        signed_out.status = Some(401);
        assert_eq!(delete_refusal(signed_out, "en").message, "Sign in to Tidal again.");
    }
}
