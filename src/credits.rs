//! Optional album credits with private account-scoped persistence.

use crate::client::{now, Client};
use crate::enrichment::{album_header, finite, metric, Enrichment, EMPTY_TTL, FOUND_TTL};
use crate::json::{at, list_at, text};
use crate::state::{read, save, Failure};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const MAX_ALBUMS: usize = 8;
pub const MAX_REQUESTS: usize = 8;
pub const BUDGET: Duration = Duration::from_secs(6);
pub const PAGE_SIZE: i64 = 100;
/// How long an opened album waits for its credits. The worker keeps its whole
/// budget, and what it reads later serves the next open.
const OPEN_WAIT: Duration = Duration::from_secs(1);
/// The requests an album listing keeps for genres while credits are missing too.
const GENRE_SHARE: usize = MAX_REQUESTS / 2;
/// Albums whose credits are read at once.
const MAX_READS: usize = 4;
/// How long an album whose credits the provider refuses, or answers in a shape
/// that cannot be read, is left alone.
const FAILED_FOR: Duration = Duration::from_secs(6 * 60 * 60);
/// Failures remembered at once, in memory only.
const MAX_FAILED: usize = 4096;

pub fn service_id(value: &Value) -> String {
    let text = match value {
        Value::String(text) => text.clone(),
        Value::Number(number) if number.is_i64() || number.is_u64() => number.to_string(),
        _ => return String::new(),
    };
    if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) { text } else { String::new() }
}

fn is_placeholder_composer(name: &str) -> bool {
    matches!(name.trim().to_ascii_lowercase().as_str(), "not applicable" | "n/a")
}

/// A credits page as composer names per track, the next offset and the total.
pub fn parse_page(raw: &Value, offset: i64) -> std::result::Result<(Vec<(String, Vec<String>)>, i64, i64), &'static str> {
    let rows = raw.get("items").and_then(Value::as_array).ok_or("Invalid credits page.")?;
    let total = raw.get("totalNumberOfItems").and_then(Value::as_i64).filter(|_| raw["totalNumberOfItems"].is_i64() || raw["totalNumberOfItems"].is_u64());
    let Some(total) = total else { return Err("Invalid credits pagination.") };
    if total < offset + rows.len() as i64 || rows.len() as i64 > PAGE_SIZE || (offset < total && rows.is_empty()) {
        return Err("Invalid credits pagination.");
    }
    let mut tracks: Vec<(String, Vec<String>)> = Vec::new();
    for row in rows {
        let kind = row.get("type").and_then(Value::as_str).ok_or("Invalid credits item.")?;
        if kind.to_lowercase() != "track" {
            continue;
        }
        let item = at(row, "item");
        let credits = row.get("credits").and_then(Value::as_array);
        let key = service_id(at(item, "id"));
        let (true, Some(credits), false) = (item.is_object(), credits, key.is_empty()) else { return Err("Invalid track credits.") };
        let mut names: Vec<String> = Vec::new();
        for credit in credits {
            let role = credit.get("type").and_then(Value::as_str);
            let contributors = credit.get("contributors").and_then(Value::as_array);
            let (Some(role), Some(contributors)) = (role, contributors) else { return Err("Invalid credit role.") };
            let composer = role.to_lowercase().contains("composer");
            for contributor in contributors {
                let name = contributor.get("name").and_then(Value::as_str).ok_or("Invalid contributor.")?.trim();
                if composer && !name.is_empty() && !is_placeholder_composer(name) && !names.iter().any(|known| known == name) {
                    names.push(name.to_string());
                }
            }
        }
        if tracks.iter().any(|(known, _)| *known == key) {
            return Err("Duplicate credit track.");
        }
        tracks.push((key, names));
    }
    Ok((tracks, offset + rows.len() as i64, total))
}

pub struct Credits {
    client: Arc<Client>,
    path: PathBuf,
    pub metadata: Arc<Enrichment>,
    flight: AtomicBool,
    reads: Arc<Reads>,
    failed: Mutex<HashMap<(String, String), Instant>>,
    open_wait: Duration,
    budget: Duration,
    cursor: Mutex<HashMap<String, String>>,
    genre_turn: Mutex<HashSet<String>>,
    accounts: Mutex<Map<String, Value>>,
}

fn is_int(value: &Value) -> bool {
    value.is_i64() || value.is_u64()
}

/// A saved album entry, only when every field has the shape it was saved with.
fn valid(entry: &Value) -> Option<Value> {
    let tracks = entry.get("tracks")?.as_object()?;
    let expires = entry.get("expires")?.as_object()?;
    if tracks.len() != expires.len() || tracks.keys().any(|key| !expires.contains_key(key)) {
        return None;
    }
    for (key, names) in tracks {
        if !names.as_array().is_some_and(|names| names.iter().all(Value::is_string)) || finite(&expires[key]).is_none() {
            return None;
        }
    }
    let offset = entry.get("offset").filter(|v| is_int(v))?.as_i64()?;
    let total = entry.get("total").filter(|v| is_int(v))?.as_i64()?;
    finite(entry.get("checked_at")?)?;
    if !(0 <= offset && offset <= total) {
        return None;
    }
    let seen = entry.get("seen")?.as_array()?;
    if seen.iter().any(|key| !key.as_str().is_some_and(|key| tracks.contains_key(key))) {
        return None;
    }
    Some(entry.clone())
}

/// The composers known for a track: a list (maybe empty) when answered, or
/// nothing when it still has to be asked.
fn answer(entry: &Option<Value>, track: &str, now: f64) -> Option<Vec<String>> {
    let entry = entry.as_ref()?;
    if finite(at(at(entry, "expires"), track)).unwrap_or(0.0) > now {
        if let Some(names) = at(at(entry, "tracks"), track).as_array() {
            return Some(
                names
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty() && !is_placeholder_composer(name))
                    .map(str::to_string)
                    .collect(),
            );
        }
        return None;
    }
    let complete = at(entry, "offset") == at(entry, "total");
    if at(at(entry, "tracks"), track).is_null() && complete && finite(at(entry, "checked_at")).unwrap_or(0.0) + EMPTY_TTL > now {
        return Some(Vec::new());
    }
    None
}

/// The composers known now across an album, once each, even when only some of
/// its credit pages were read.
fn album_names(entry: &Option<Value>, now: f64) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let Some(entry) = entry else { return names };
    for (key, values) in at(entry, "tracks").as_object().into_iter().flatten() {
        if finite(at(at(entry, "expires"), key)).unwrap_or(0.0) > now {
            for name in values.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::trim) {
                if !name.is_empty() && !is_placeholder_composer(name) && !names.iter().any(|known| known == name) {
                    names.push(name.to_string());
                }
            }
        }
    }
    names
}

/// The composers of an album (maybe none) when all its credit pages were read
/// and are still fresh, or nothing when it still has to be asked. A reset
/// entry keeps its names but has never been checked.
fn album_answered(entry: &Option<Value>, now: f64) -> Option<Vec<String>> {
    let known = entry.as_ref()?;
    let checked = finite(at(known, "checked_at")).unwrap_or(0.0);
    if at(known, "offset") != at(known, "total") || checked <= 0.0 {
        return None;
    }
    let names = album_names(entry, now);
    (!names.is_empty() || checked + EMPTY_TTL > now).then_some(names)
}

/// The albums whose credits are being read, by account and album.
#[derive(Default)]
struct Reads {
    albums: Mutex<HashSet<(String, String)>>,
    ended: Condvar,
}

/// One album's read. Dropping it wakes whoever waits for that album.
struct Read {
    reads: Arc<Reads>,
    key: (String, String),
}

impl Reads {
    /// The read of one album, once no other read of it runs and a place is
    /// free, or nothing when that takes until `deadline`.
    fn claim(self: &Arc<Self>, user: &str, album: &str, deadline: Instant) -> Option<Read> {
        let key = (user.to_string(), album.to_string());
        let mut albums = self.albums.lock().unwrap();
        while albums.contains(&key) || albums.len() >= MAX_READS {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            albums = self.ended.wait_timeout(albums, remaining).unwrap().0;
        }
        albums.insert(key.clone());
        Some(Read { reads: self.clone(), key })
    }
}

impl Drop for Read {
    fn drop(&mut self) {
        self.reads.albums.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&self.key);
        self.reads.ended.notify_all();
    }
}

struct FlightGuard<'a>(&'a AtomicBool);

impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn album_of(item: &Value, kind: &str) -> String {
    let reference = if kind == "tracks" { text(at(item, "album_ref")) } else { text(at(item, "ref")) };
    service_id(&json!(reference.strip_prefix("album:").unwrap_or(&reference)))
}

fn outcome(error: &Failure) -> String {
    if let Some(status) = error.status {
        return format!("http status {status}");
    }
    match error.outcome {
        Some(found @ ("timeout" | "no token" | "disabled")) => found.to_string(),
        _ => "unexpected shape".to_string(),
    }
}

type Metrics = Arc<Mutex<Value>>;

fn bump(metrics: &Metrics, name: &str, field: &str) {
    let mut metrics = metrics.lock().unwrap();
    let value = metrics[name][field].as_i64().unwrap_or(0) + 1;
    metrics[name][field] = json!(value);
}

fn set_outcome(metrics: &Metrics, name: &str, value: &str) {
    metrics.lock().unwrap()[name]["outcome"] = json!(value);
}

fn read_metric(metrics: &Metrics, name: &str, field: &str) -> Value {
    metrics.lock().unwrap()[name][field].clone()
}

impl Credits {
    pub fn new(client: Arc<Client>, data: &std::path::Path) -> Credits {
        let path = data.join("credits.json");
        let accounts = match read(&path, json!({})) {
            Ok(state) if at(&state, "version") == &json!(1) => at(&state, "accounts").as_object().cloned().unwrap_or_default(),
            _ => Map::new(),
        };
        Credits { client, path, metadata: Arc::new(Enrichment::new(data)), flight: AtomicBool::new(false),
            reads: Default::default(), failed: Default::default(), open_wait: OPEN_WAIT, budget: BUDGET,
            cursor: Mutex::new(HashMap::new()), genre_turn: Mutex::new(HashSet::new()), accounts: Mutex::new(accounts) }
    }

    fn entry(&self, user: &str, album: &str) -> Option<Value> {
        let accounts = self.accounts.lock().unwrap();
        accounts.get(user).and_then(|account| account.get(album)).filter(|entry| entry.is_object()).and_then(valid)
    }

    fn store(&self, user: &str, album: &str, entry: Value) {
        let mut accounts = self.accounts.lock().unwrap();
        let account = accounts.entry(user.to_string()).or_insert_with(|| json!({}));
        if !account.is_object() {
            *account = json!({});
        }
        account[album] = entry;
        let _ = save(&self.path, &json!({"version": 1, "accounts": accounts.clone()}));
    }

    /// Whether the provider refused this album's credits a short time ago.
    fn failing(&self, user: &str, album: &str) -> bool {
        self.failed.lock().unwrap().get(&(user.to_string(), album.to_string())).is_some_and(|at| at.elapsed() < FAILED_FOR)
    }

    fn fail(&self, user: &str, album: &str) {
        let mut failed = self.failed.lock().unwrap();
        if failed.len() >= MAX_FAILED {
            failed.retain(|_, at| at.elapsed() < FAILED_FOR);
            if failed.len() >= MAX_FAILED {
                failed.clear();
            }
        }
        failed.insert((user.to_string(), album.to_string()), Instant::now());
    }

    pub fn enrich(self: &Arc<Self>, items: &mut [Value], kind: &str, user: &str) {
        if kind != "tracks" && kind != "albums" {
            return;
        }
        let start = now();
        let deadline = Instant::now() + self.budget;
        let mut label_metric = metric(start, "ok");
        label_metric["asked"] = json!(items.len());
        let metrics: Metrics = Arc::new(Mutex::new(json!({"album_label": label_metric, "genres": metric(start, "ok"),
            "track_credits": metric(start, "ok")})));
        let (mut missing, mut genres): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
        for item in items.iter() {
            let album = album_of(item, kind);
            if !crate::json::truthy(at(item, "label")) && self.metadata.label(user, &album).is_some() {
                bump(&metrics, "album_label", "cached");
            }
            if !album.is_empty() && !crate::json::truthy(at(item, "genres")) {
                if self.metadata.genres(user, &album).is_none() {
                    if !genres.contains(&album) {
                        genres.push(album.clone());
                    }
                } else {
                    bump(&metrics, "genres", "cached");
                }
            }
            if !album.is_empty() && !crate::json::truthy(at(item, "composers")) {
                if kind == "tracks" {
                    let reference = text(at(item, "ref"));
                    let track = service_id(&json!(reference.strip_prefix("track:").unwrap_or(&reference)));
                    if !track.is_empty() {
                        if answer(&self.entry(user, &album), &track, start).is_none() {
                            if !missing.contains(&album) && !self.failing(user, &album) {
                                missing.push(album.clone());
                            }
                        } else {
                            bump(&metrics, "track_credits", "cached");
                        }
                    }
                } else {
                    match album_answered(&self.entry(user, &album), start) {
                        None => {
                            if !missing.contains(&album) && !self.failing(user, &album) {
                                missing.push(album.clone());
                            }
                        }
                        Some(names) => {
                            if !names.is_empty() {
                                bump(&metrics, "track_credits", "cached");
                            }
                        }
                    }
                }
            }
        }
        let pending: Vec<&str> = [("track_credits", !missing.is_empty()), ("genres", !genres.is_empty())]
            .into_iter().filter(|(_, needed)| *needed).map(|(name, _)| name).collect();
        if !pending.is_empty() {
            if user.is_empty() {
                pending.iter().for_each(|name| set_outcome(&metrics, name, "no token"));
            } else if self.flight.swap(true, Ordering::AcqRel) {
                pending.iter().for_each(|name| set_outcome(&metrics, name, "disabled"));
            } else {
                let (sender, receiver) = mpsc::channel();
                let (this, worker_metrics, owner) = (self.clone(), metrics.clone(), user.to_string());
                let (missing, genres) = (missing.clone(), genres.clone());
                let genre_share = if kind == "albums" { GENRE_SHARE } else { 0 };
                let spawned = std::thread::Builder::new().name("credits".into()).spawn(move || {
                    this.fill(&owner, &missing, &genres, genre_share, deadline, &worker_metrics);
                    let _ = sender.send(());
                });
                if spawned.is_err() {
                    self.flight.store(false, Ordering::Release);
                    pending.iter().for_each(|name| set_outcome(&metrics, name, "disabled"));
                } else if receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())).is_err() {
                    // Socket timeouts do not bound DNS or a response that trickles bytes.
                    pending.iter().for_each(|name| set_outcome(&metrics, name, "timeout"));
                }
            }
        }
        let current = now();
        for item in items.iter_mut() {
            let album = album_of(item, kind);
            if !crate::json::truthy(at(item, "label")) {
                if let Some(label) = self.metadata.label(user, &album).filter(|label| !label.is_empty()) {
                    item["label"] = json!(label);
                    item["label_source"] = json!("copyright");
                    if let Value::Object(fields) = item {
                        fields.shift_remove("label_ref");
                    }
                }
            }
            if !crate::json::truthy(at(item, "genres")) {
                if let Some(names) = self.metadata.genres(user, &album).filter(|names| !names.is_empty()) {
                    item["genre"] = json!(names.join(", "));
                    item["genres"] = json!(names);
                }
            }
            let entry = self.entry(user, &album);
            let names = if kind == "tracks" {
                let mut release = self.metadata.release(user, &album);
                if crate::json::truthy(at(item, "release_date")) {
                    release.shift_remove("release_date");
                    release.shift_remove("year");
                }
                if let Value::Object(fields) = item {
                    for (field, value) in release {
                        fields.entry(field).or_insert(value);
                    }
                }
                let reference = text(at(item, "ref"));
                answer(&entry, reference.strip_prefix("track:").unwrap_or(&reference), current).unwrap_or_default()
            } else {
                album_names(&entry, current)
            };
            if !names.is_empty() {
                item["composers"] = json!(names);
            }
        }
        for (name, field) in [("album_label", "label"), ("genres", "genres"), ("track_credits", "composers")] {
            let count = items.iter().filter(|item| crate::json::truthy(at(item, field))).count();
            metrics.lock().unwrap()[name]["with_data"] = json!(count);
        }
        // A timed-out worker must not mutate the saved listing diagnostic later.
        let snapshot = metrics.lock().unwrap().clone();
        self.metadata.record(user, snapshot, Some(deadline));
    }

    /// Enriches a single opened album page (the album card and its tracks) with
    /// composer credits using the shared `credits.json` cache without mutating
    /// listing diagnostics in `library-enrichment.json`. The page waits for
    /// them at most `OPEN_WAIT`.
    pub fn enrich_album(self: &Arc<Self>, album_id: &str, album_card: &mut Value, tracks: &mut [Value], user: &str) {
        let album = service_id(&json!(album_id));
        if album.is_empty() {
            return;
        }
        let needed = || album_answered(&self.entry(user, &album), now()).is_none() && !self.failing(user, &album);
        if !user.is_empty() && needed() {
            // The host opens an album with two calls at once, for its page and
            // for its tracks: the second waits for the read of the first.
            let wait = Instant::now() + self.open_wait;
            if let Some(read) = self.reads.claim(user, &album, wait).filter(|_| needed()) {
                let (sender, receiver) = mpsc::channel();
                let (this, owner, album) = (self.clone(), user.to_string(), album.clone());
                let spawned = std::thread::Builder::new().name("credits-album".into()).spawn(move || {
                    let _ = this.fetch_album_credits(&owner, &album, Instant::now() + this.budget, MAX_REQUESTS, &mut 0, None);
                    drop(read);
                    let _ = sender.send(());
                });
                if spawned.is_ok() {
                    let _ = receiver.recv_timeout(wait.saturating_duration_since(Instant::now()));
                }
            }
        }
        let current = now();
        let entry = self.entry(user, &album);
        for item in tracks.iter_mut() {
            if crate::json::truthy(at(item, "composers")) {
                continue;
            }
            let reference = text(at(item, "ref"));
            let track = service_id(&json!(reference.strip_prefix("track:").unwrap_or(&reference)));
            if track.is_empty() {
                continue;
            }
            if let Some(names) = answer(&entry, &track, current) {
                if !names.is_empty() {
                    item["composers"] = json!(names);
                }
            }
        }
        if !crate::json::truthy(at(album_card, "composers")) {
            let names = album_names(&entry, current);
            if !names.is_empty() {
                album_card["composers"] = json!(names);
            }
        }
    }

    fn fill(&self, user: &str, missing: &[String], genres: &[String], genre_share: usize, deadline: Instant, metrics: &Metrics) {
        let _guard = FlightGuard(&self.flight);
        self.fill_inner(user, missing, genres, genre_share, deadline, metrics);
        let genres_asked = read_metric(metrics, "genres", "asked").as_i64().unwrap_or(0);
        let credits_outcome = read_metric(metrics, "track_credits", "outcome");
        {
            let mut turn = self.genre_turn.lock().unwrap();
            if !genres.is_empty() && genres_asked == 0 && credits_outcome != json!("ok") {
                turn.insert(user.to_string());
            } else if genres_asked > 0 {
                turn.remove(user);
            }
        }
        for (name, needed) in [("track_credits", !missing.is_empty()), ("genres", !genres.is_empty())] {
            let mut metrics = metrics.lock().unwrap();
            if needed && metrics[name]["asked"].as_i64().unwrap_or(0) == 0 && metrics[name]["outcome"] == json!("ok") {
                metrics[name]["outcome"] = json!("disabled");
            }
        }
    }

    /// Fetches missing/incomplete credit pages for one album within the shared
    /// request and deadline budget. Returns `Err(true)` on HTTP 429 or
    /// `Err(false)` on deadline timeout so callers abort further work.
    fn fetch_album_credits(
        &self,
        user: &str,
        album: &str,
        deadline: Instant,
        credit_limit: usize,
        requests: &mut usize,
        metrics: Option<&Metrics>,
    ) -> std::result::Result<(), bool> {
        let expired = || Instant::now() >= deadline;
        let mut entry = self.entry(user, album);
        let mut resumed = true;
        let mut offset = match &entry {
            Some(entry) if at(entry, "offset").as_i64() < at(entry, "total").as_i64()
                && finite(at(entry, "checked_at")).unwrap_or(0.0) + EMPTY_TTL > now() => at(entry, "offset").as_i64().unwrap_or(0),
            _ => {
                resumed = false;
                0
            }
        };
        while *requests < credit_limit && !expired() {
            *requests += 1;
            if let Some(metrics) = metrics {
                bump(metrics, "track_credits", "asked");
            }
            let fetched = self.client.get_until(&format!("albums/{album}/items/credits"),
                &json!({"replace": "true", "includeContributors": "true", "limit": PAGE_SIZE, "offset": offset}), deadline, user);
            let raw = match fetched {
                Ok(raw) => raw,
                Err(error) => {
                    if let Some(metrics) = metrics {
                        set_outcome(metrics, "track_credits", &outcome(&error));
                    }
                    if error.status == Some(429) {
                        if let Some(metrics) = metrics {
                            set_outcome(metrics, "genres", "disabled");
                        }
                        return Err(true);
                    }
                    if matches!(error.status, Some(400 | 403 | 404 | 410 | 422 | 451)) {
                        self.fail(user, album);
                    }
                    break;
                }
            };
            if expired() {
                if let Some(metrics) = metrics {
                    set_outcome(metrics, "track_credits", "timeout");
                }
                return Err(false);
            }
            let (tracks, next_offset, total) = match parse_page(&raw, offset) {
                Ok(parsed) => parsed,
                Err(_) => {
                    self.fail(user, album);
                    if let Some(metrics) = metrics {
                        set_outcome(metrics, "track_credits", "unexpected shape");
                    }
                    break;
                }
            };
            if offset > 0 {
                let previous = entry.clone().unwrap_or_else(|| json!({}));
                let seen = list_at(&previous, "seen");
                if at(&previous, "total").as_i64() != Some(total) || tracks.iter().any(|(key, _)| seen.iter().any(|known| known == key)) {
                    let mut reset = previous.clone();
                    reset["offset"] = json!(0);
                    reset["total"] = json!(0);
                    reset["checked_at"] = json!(0);
                    self.store(user, album, reset);
                    // Pages that disagree within one read would do it again.
                    if !resumed {
                        self.fail(user, album);
                    }
                    if let Some(metrics) = metrics {
                        set_outcome(metrics, "track_credits", "unexpected shape");
                    }
                    break;
                }
            }
            if expired() {
                if let Some(metrics) = metrics {
                    set_outcome(metrics, "track_credits", "timeout");
                }
                return Err(false);
            }
            self.metadata.remember(user, list_at(&raw, "items"), "tracks", false, false, Some(deadline));
            if expired() {
                if let Some(metrics) = metrics {
                    set_outcome(metrics, "track_credits", "timeout");
                }
                return Err(false);
            }
            let current = now();
            let mut stored_tracks = Map::new();
            let mut stored_expires = Map::new();
            if let Some(previous) = &entry {
                for (key, names) in at(previous, "tracks").as_object().into_iter().flatten() {
                    let until = finite(at(at(previous, "expires"), key)).unwrap_or(0.0);
                    if until > current {
                        stored_tracks.insert(key.clone(), names.clone());
                        stored_expires.insert(key.clone(), json!(until));
                    }
                }
            }
            for (key, names) in &tracks {
                stored_tracks.insert(key.clone(), json!(names));
                stored_expires.insert(key.clone(), json!(current + if names.is_empty() { EMPTY_TTL } else { FOUND_TTL }));
            }
            let mut seen: Vec<Value> = if offset > 0 { entry.as_ref().map(|e| list_at(e, "seen").to_vec()).unwrap_or_default() } else { Vec::new() };
            seen.extend(tracks.iter().map(|(key, _)| json!(key)));
            let updated = json!({"tracks": stored_tracks, "expires": stored_expires, "offset": next_offset, "total": total,
                "checked_at": current, "seen": seen});
            self.store(user, album, updated.clone());
            entry = Some(updated);
            offset = next_offset;
            if offset >= total {
                break;
            }
        }
        Ok(())
    }

    fn fill_inner(&self, user: &str, missing: &[String], genres: &[String], genre_share: usize, deadline: Instant, metrics: &Metrics) {
        let mut albums: Vec<String> = Vec::new();
        for album in missing.iter().chain(genres) {
            if !albums.contains(album) {
                albums.push(album.clone());
            }
        }
        if let Some(last) = self.cursor.lock().unwrap().get(user).cloned() {
            if let Some(position) = albums.iter().position(|album| *album == last) {
                albums.rotate_left(position + 1);
            }
        }
        albums.truncate(MAX_ALBUMS);
        let mut requests = 0;
        let turn = usize::from(!genres.is_empty() && self.genre_turn.lock().unwrap().contains(user));
        let wanted = albums.iter().filter(|album| genres.contains(album)).count();
        let credit_limit = MAX_REQUESTS - turn.max(genre_share.min(wanted));
        let expired = || Instant::now() >= deadline;
        // Requests kept for genres are worth nothing once the time is gone.
        let credit_deadline = if genre_share.min(wanted) > 0 {
            Instant::now() + deadline.saturating_duration_since(Instant::now()) / 2
        } else {
            deadline
        };
        for album in &albums {
            if !missing.contains(album) {
                continue;
            }
            if requests >= credit_limit || Instant::now() >= credit_deadline {
                break;
            }
            // An opened album is reading it already.
            let Some(_read) = self.reads.claim(user, album, Instant::now()) else { continue };
            self.cursor.lock().unwrap().insert(user.to_string(), album.clone());
            match self.fetch_album_credits(user, album, credit_deadline, credit_limit, &mut requests, Some(metrics)) {
                Ok(()) => {}
                Err(limited) if limited || expired() => return,
                Err(_) => break,
            }
        }
        for album in &albums {
            if !genres.contains(album) || self.metadata.genres(user, album).is_some() {
                continue;
            }
            if requests >= MAX_REQUESTS || expired() {
                if read_metric(metrics, "genres", "asked").as_i64().unwrap_or(0) == 0 {
                    set_outcome(metrics, "genres", "disabled");
                }
                break;
            }
            requests += 1;
            bump(metrics, "genres", "asked");
            self.cursor.lock().unwrap().insert(user.to_string(), album.clone());
            let raw = match self.client.get_until("pages/album", &json!({"albumId": album, "deviceType": "BROWSER", "locale": "en_US"}), deadline, user) {
                Ok(raw) => raw,
                Err(error) => {
                    set_outcome(metrics, "genres", &outcome(&error));
                    if error.status == Some(429) {
                        return;
                    }
                    continue;
                }
            };
            if expired() {
                set_outcome(metrics, "genres", "timeout");
                return;
            }
            let value = match album_header(&raw, album) {
                Ok(value) => value,
                Err(_) => {
                    set_outcome(metrics, "genres", "unexpected shape");
                    continue;
                }
            };
            self.metadata.remember(user, &[value], "albums", true, false, Some(deadline));
        }
        if expired() {
            set_outcome(metrics, "genres", "timeout");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_credits_page_keeps_composers_once_per_track() {
        let raw = json!({"totalNumberOfItems": 2, "items": [
            {"type": "track", "item": {"id": 1}, "credits": [{"type": "Composer", "contributors": [{"name": "A"}, {"name": "A"}]},
                                                            {"type": "Producer", "contributors": [{"name": "B"}]}]},
            {"type": "video", "item": {"id": 2}, "credits": []}]});
        let (tracks, next, total) = parse_page(&raw, 0).unwrap();
        assert_eq!(tracks, vec![("1".to_string(), vec!["A".to_string()])]);
        assert_eq!((next, total), (2, 2));
    }

    #[test]
    fn a_page_past_its_total_is_rejected() {
        assert!(parse_page(&json!({"totalNumberOfItems": 1, "items": [{"type": "video"}, {"type": "video"}]}), 0).is_err());
        assert!(parse_page(&json!({"totalNumberOfItems": 3, "items": []}), 0).is_err());
    }

    #[test]
    fn an_answered_album_without_the_track_answers_empty_until_it_expires() {
        let entry = Some(json!({"tracks": {}, "expires": {}, "offset": 2, "total": 2, "checked_at": now(), "seen": []}));
        assert_eq!(answer(&entry, "9", now()), Some(Vec::new()));
        let stale = Some(json!({"tracks": {}, "expires": {}, "offset": 2, "total": 2, "checked_at": 0.0, "seen": []}));
        assert_eq!(answer(&stale, "9", now()), None);
    }

    #[test]
    fn album_answered_deduplicates_composers_and_respects_completeness_and_ttl() {
        let current = now();
        let complete = Some(json!({
            "tracks": {"1": ["Gustav Mahler"], "2": ["Gustav Mahler", "Alma Mahler"]},
            "expires": {"1": current + FOUND_TTL, "2": current + FOUND_TTL},
            "offset": 2,
            "total": 2,
            "checked_at": current,
            "seen": ["1", "2"]
        }));
        assert_eq!(album_answered(&complete, current), Some(vec!["Gustav Mahler".to_string(), "Alma Mahler".to_string()]));

        let partial = Some(json!({
            "tracks": {"1": ["Gustav Mahler"]},
            "expires": {"1": current + FOUND_TTL},
            "offset": 1,
            "total": 2,
            "checked_at": current,
            "seen": ["1"]
        }));
        assert_eq!(album_answered(&partial, current), None);

        let empty_fresh = Some(json!({"tracks": {}, "expires": {}, "offset": 2, "total": 2, "checked_at": current, "seen": []}));
        assert_eq!(album_answered(&empty_fresh, current), Some(Vec::new()));

        let empty_stale = Some(json!({"tracks": {}, "expires": {}, "offset": 2, "total": 2, "checked_at": 0.0, "seen": []}));
        assert_eq!(album_answered(&empty_stale, current), None);
    }

    #[test]
    fn enrich_album_populates_cached_composers_without_touching_listing_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let client = Arc::new(Client::new(dir.path()));
        let credits = Arc::new(Credits::new(client, dir.path()));
        let current = now();
        credits.store("user-1", "100", json!({
            "tracks": {"10": ["Johann Sebastian Bach"], "11": ["Johann Sebastian Bach"]},
            "expires": {"10": current + FOUND_TTL, "11": current + FOUND_TTL},
            "offset": 2,
            "total": 2,
            "checked_at": current,
            "seen": ["10", "11"]
        }));
        let mut album_card = json!({"ref": "album:100", "title": "Organ Works"});
        let mut tracks = vec![
            json!({"ref": "track:10", "album_ref": "album:100", "title": "Toccata"}),
            json!({"ref": "track:11", "album_ref": "album:100", "title": "Fugue"}),
        ];
        credits.enrich_album("100", &mut album_card, &mut tracks, "user-1");
        assert_eq!(album_card["composers"], json!(["Johann Sebastian Bach"]));
        assert_eq!(tracks[0]["composers"], json!(["Johann Sebastian Bach"]));
        assert_eq!(tracks[1]["composers"], json!(["Johann Sebastian Bach"]));
        assert!(!dir.path().join("library-enrichment.json").exists());
    }

    #[test]
    fn enrich_albums_uses_cached_composers_and_counts_cached_once() {
        let dir = tempfile::tempdir().unwrap();
        let client = Arc::new(Client::new(dir.path()));
        let credits = Arc::new(Credits::new(client, dir.path()));
        let current = now();
        credits.store("user-1", "200", json!({
            "tracks": {"20": ["Anton Bruckner"]},
            "expires": {"20": current + FOUND_TTL},
            "offset": 1,
            "total": 1,
            "checked_at": current,
            "seen": ["20"]
        }));
        let mut albums = vec![json!({"ref": "album:200", "title": "Symphony No. 8", "label": "DG", "genres": ["Classical"]})];
        credits.enrich(&mut albums, "albums", "user-1");
        assert_eq!(albums[0]["composers"], json!(["Anton Bruckner"]));
        let state = read(&dir.path().join("library-enrichment.json"), json!({})).unwrap();
        let account_key = crate::json::sha256_hex("user-1");
        let diagnostic = &state["accounts"][&account_key][crate::enrichment::DIAGNOSTIC_KEY];
        assert_eq!(diagnostic["track_credits"]["outcome"], json!("ok"));
        assert_eq!(diagnostic["track_credits"]["cached"], json!(1));
        assert_eq!(diagnostic["track_credits"]["with_data"], json!(1));
    }

    #[test]
    fn placeholder_composers_are_filtered_on_parse_and_cached_reads() {
        let raw = json!({"totalNumberOfItems": 1, "items": [
            {"type": "track", "item": {"id": 1}, "credits": [
                {"type": "Composer", "contributors": [{"name": "Not Applicable"}, {"name": "N/A"}, {"name": "Gustav Mahler"}]}
            ]}
        ]});
        let (tracks, _, _) = parse_page(&raw, 0).unwrap();
        assert_eq!(tracks, vec![("1".to_string(), vec!["Gustav Mahler".to_string()])]);

        let current = now();
        let cached = Some(json!({
            "tracks": {"1": ["Not Applicable", "n/a", "Gustav Mahler"]},
            "expires": {"1": current + FOUND_TTL},
            "offset": 1,
            "total": 1,
            "checked_at": current,
            "seen": ["1"]
        }));
        assert_eq!(answer(&cached, "1", current), Some(vec!["Gustav Mahler".to_string()]));
        assert_eq!(album_answered(&cached, current), Some(vec!["Gustav Mahler".to_string()]));
    }

    /// A local server that answers every request with `reply` of its request
    /// line, a number being an error status, and the request lines it has
    /// seen. Credits wait until `gate` is free.
    fn server(gate: Arc<Mutex<()>>, reply: fn(&str) -> Value) -> (String, Arc<Mutex<Vec<String>>>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (mut stream, gate, log) = (stream.unwrap(), gate.clone(), log.clone());
                std::thread::spawn(move || {
                    let lines: Vec<String> = BufReader::new(&stream).lines().map_while(std::result::Result::ok).take_while(|line| !line.is_empty()).collect();
                    let line = lines.first().cloned().unwrap_or_default();
                    let (credits, answer) = (line.contains("/items/credits"), reply(&line));
                    log.lock().unwrap().push(line);
                    if credits {
                        drop(gate.lock());
                    }
                    let status = answer.as_u64().unwrap_or(200);
                    let body = answer.to_string();
                    let _ = write!(stream, "HTTP/1.1 {status} Answer\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                });
            }
        });
        (base, seen)
    }

    fn asked(seen: &Mutex<Vec<String>>, part: &str) -> usize {
        seen.lock().unwrap().iter().filter(|line| line.contains(part)).count()
    }

    fn mocked(dir: &std::path::Path, base: String) -> Arc<Credits> {
        Arc::new(Credits::new(Arc::new(Client::mocked(dir, "user-1", base)), dir))
    }

    /// Waits for the workers opened albums leave behind, however loaded the machine is.
    fn settle(credits: &Credits) {
        until(|| credits.reads.albums.lock().unwrap().is_empty());
    }

    fn until(ready: impl Fn() -> bool) {
        let start = Instant::now();
        while !ready() {
            assert!(start.elapsed() < Duration::from_secs(60), "it never happened");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn open(credits: &Arc<Credits>, album: &str) -> Value {
        let mut card = json!({"ref": format!("album:{album}")});
        credits.enrich_album(album, &mut card, &mut [], "user-1");
        card["composers"].clone()
    }

    fn credit(track: i64, name: &str) -> Value {
        json!({"type": "track", "item": {"id": track}, "credits": [{"type": "Composer", "contributors": [{"name": name}]}]})
    }

    #[test]
    fn an_album_listing_asks_for_credits_and_genres() {
        let dir = tempfile::tempdir().unwrap();
        let (base, seen) = server(Default::default(), |line| {
            if line.contains("/items/credits") { json!({"totalNumberOfItems": 1, "items": [credit(1, "Clara Schumann")]}) } else { json!({}) }
        });
        let mut credits = mocked(dir.path(), base);
        Arc::get_mut(&mut credits).unwrap().budget = Duration::from_secs(60);
        let mut albums: Vec<Value> = (100..124).map(|id| json!({"ref": format!("album:{id}")})).collect();
        credits.enrich(&mut albums, "albums", "user-1");
        assert_eq!((asked(&seen, "/items/credits"), asked(&seen, "pages/album")), (4, 4));
    }

    #[test]
    fn an_album_whose_pages_were_reset_is_asked_again() {
        let dir = tempfile::tempdir().unwrap();
        // The total moved from the two tracks of the saved page to three.
        let (base, seen) = server(Default::default(), |line| {
            if line.contains("offset=0") {
                json!({"totalNumberOfItems": 3, "items": [credit(1, "Clara Schumann"), credit(2, "Fanny Mendelssohn"), credit(3, "Amy Beach")]})
            } else {
                json!({"totalNumberOfItems": 3, "items": [credit(2, "Fanny Mendelssohn"), credit(3, "Amy Beach")]})
            }
        });
        let credits = mocked(dir.path(), base);
        let current = now();
        credits.store("user-1", "500", json!({"tracks": {"1": ["Clara Schumann"]}, "expires": {"1": current + FOUND_TTL},
            "offset": 1, "total": 2, "checked_at": current, "seen": ["1"]}));
        // The first open finds the change, the second reads the album again.
        for _ in 0..2 {
            credits.enrich_album("500", &mut json!({"ref": "album:500"}), &mut [], "user-1");
            settle(&credits);
        }
        assert_eq!(asked(&seen, "/items/credits"), 2);
        let mut card = json!({"ref": "album:500"});
        credits.enrich_album("500", &mut card, &mut [], "user-1");
        assert_eq!(card["composers"], json!(["Clara Schumann", "Fanny Mendelssohn", "Amy Beach"]));
    }

    #[test]
    fn an_album_read_in_part_shows_the_composers_it_has() {
        let dir = tempfile::tempdir().unwrap();
        // Every further page is unreadable.
        let (base, _) = server(Default::default(), |_| json!({}));
        let credits = mocked(dir.path(), base);
        let current = now();
        credits.store("user-1", "600", json!({"tracks": {"1": ["Clara Schumann"]}, "expires": {"1": current + FOUND_TTL},
            "offset": 1, "total": 2, "checked_at": current, "seen": ["1"]}));
        let mut card = json!({"ref": "album:600"});
        credits.enrich_album("600", &mut card, &mut [], "user-1");
        assert_eq!(card["composers"], json!(["Clara Schumann"]), "on its page");
        let mut albums = vec![json!({"ref": "album:600", "genres": ["Classical"]})];
        credits.enrich(&mut albums, "albums", "user-1");
        assert_eq!(albums[0]["composers"], json!(["Clara Schumann"]), "in a listing");
    }

    #[test]
    fn an_opened_album_does_not_wait_for_slow_credits() {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(Mutex::new(()));
        let (base, _) = server(gate.clone(), |_| json!({"totalNumberOfItems": 1, "items": [credit(1, "Clara Schumann")]}));
        let credits = mocked(dir.path(), base);
        let held = gate.lock().unwrap();
        let opened = Instant::now();
        credits.enrich_album("700", &mut json!({"ref": "album:700"}), &mut [], "user-1");
        assert!(opened.elapsed() < BUDGET - Duration::from_secs(1), "the page waited {:?}", opened.elapsed());
        drop(held);
        settle(&credits);
        let mut card = json!({"ref": "album:700"});
        credits.enrich_album("700", &mut card, &mut [], "user-1");
        assert_eq!(card["composers"], json!(["Clara Schumann"]), "the late answer serves the next open");
    }

    #[test]
    fn two_calls_opening_one_album_both_get_its_composers() {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(Mutex::new(()));
        let (base, seen) = server(gate.clone(), |_| json!({"totalNumberOfItems": 1, "items": [credit(1, "Clara Schumann")]}));
        let mut credits = mocked(dir.path(), base);
        Arc::get_mut(&mut credits).unwrap().open_wait = Duration::from_secs(60);
        let held = gate.lock().unwrap();
        let calls: Vec<_> = (0..2).map(|_| {
            let credits = credits.clone();
            std::thread::spawn(move || open(&credits, "800"))
        }).collect();
        until(|| asked(&seen, "/items/credits") > 0);
        std::thread::sleep(Duration::from_millis(200));
        drop(held);
        for call in calls {
            assert_eq!(call.join().unwrap(), json!(["Clara Schumann"]));
        }
        assert_eq!(asked(&seen, "/items/credits"), 1, "one read serves both");
    }

    #[test]
    fn an_album_opened_during_a_listing_gets_its_composers() {
        let dir = tempfile::tempdir().unwrap();
        let (base, _) = server(Default::default(), |_| json!({"totalNumberOfItems": 1, "items": [credit(1, "Clara Schumann")]}));
        let mut credits = mocked(dir.path(), base);
        Arc::get_mut(&mut credits).unwrap().open_wait = Duration::from_secs(60);
        credits.flight.store(true, Ordering::Release);
        assert_eq!(open(&credits, "810"), json!(["Clara Schumann"]));
    }

    #[test]
    fn credits_that_hang_leave_time_for_genres() {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(Mutex::new(()));
        let (base, seen) = server(gate.clone(), |_| json!({}));
        let credits = mocked(dir.path(), base);
        let _held = gate.lock().unwrap();
        credits.enrich(&mut [json!({"ref": "album:820"}), json!({"ref": "album:821"})], "albums", "user-1");
        assert!(asked(&seen, "pages/album") > 0, "{:?}", seen.lock().unwrap());
    }

    #[test]
    fn an_album_whose_credits_are_refused_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (base, seen) = server(Default::default(), |line| {
            if line.contains("albums/830/") { json!(404) } else if line.contains("albums/831/") { json!({}) } else { json!(429) }
        });
        let credits = mocked(dir.path(), base);
        for (album, requests) in [("830", 1), ("831", 1), ("832", 2)] {
            for _ in 0..2 {
                assert_eq!(open(&credits, album), Value::Null);
                settle(&credits);
            }
            assert_eq!(asked(&seen, &format!("albums/{album}/")), requests, "album {album}");
        }
        credits.enrich(&mut [json!({"ref": "album:830", "genres": ["Classical"]})], "albums", "user-1");
        assert_eq!(asked(&seen, "albums/830/"), 1, "nor does a listing ask for it");
    }
}
