//! The sync that fills the local copy of the collection, one bounded step per
//! host request. There is no background thread: each page the host asks for
//! runs `advance` once, and while the copy is updating the host asks again.
//!
//! A step first checks each source with one cheap read (its total and newest
//! entry). When nothing changed it only records the check. Otherwise it
//! starts a new generation, copies the unchanged sources from the published
//! one, downloads the changed ones page by page across steps, and publishes
//! once every source is in. Each step starts at most `MAX_REQUESTS_PER_STEP`
//! requests, and none after `STEP_BUDGET`.
//!
//! **Locking.** `Store::begin` drops any generation another caller is
//! building, and `Store::open` marks one as failed. So there is one `Store`
//! per account and one sync at a time: the caller holds its `Progress` under
//! its own lock (a `Mutex<Progress>` around each `advance`) and never runs two
//! steps for one account at once. If the generation a step was building is
//! gone anyway, or another generation was published meanwhile, the step
//! starts over with a new check instead of failing.

use crate::client::Client;
use crate::folders::{folder_id, PATH as FOLDERS_PATH};
use crate::images::{image_url, ImageUse};
use crate::items::{ident, unbox};
use crate::json::{at, first, int_at, list_at, text};
use crate::library::rows::{row, Row, Source};
use crate::library::store::{Store, INTERRUPTED};
use crate::state::{Failure, Result};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// No new request starts after this much time in one step.
pub const STEP_BUDGET: Duration = Duration::from_secs(2);
/// Each request may take this long, wherever in the step it starts.
pub const NETWORK_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_REQUESTS_PER_STEP: usize = 8;
/// A copy checked this recently, in seconds, is current.
pub const FRESH_SECONDS: i64 = 300;
/// Favorites per request. The offset always moves by what came back.
pub const SYNC_PAGE: i64 = 500;
/// Entries per request of the folder walk, like `folders::collection`.
pub const FOLDER_PAGE: i64 = 50;
pub const MAX_FOLDERS: usize = 1000;
pub const MAX_SOURCE_ROWS: i64 = 100_000;
/// Artists whose missing picture a step may look up.
pub const ARTWORK_PER_STEP: usize = 20;
/// An empty or failed picture lookup is tried again after a week.
pub const ARTWORK_RETRY_SECONDS: i64 = 604_800;
/// Wait after a limited answer that does not say how long.
pub const DEFAULT_RETRY_SECONDS: i64 = 2;
pub const MAX_RETRY_SECONDS: i64 = 3600;
/// Wait before trying again when Tidal could not be reached.
pub const OFFLINE_RETRY_SECONDS: i64 = 2;
/// Wait after a server error (5xx), which keeps what was downloaded.
pub const SERVER_RETRY_SECONDS: i64 = 10;
/// Wait after any other failure, which drops the generation being built, so
/// a failure that repeats is not tried again on every page request.
pub const ERROR_RETRY_SECONDS: i64 = 10;

const TOO_LARGE: &str = "This collection is too large to load at once.";
const TOO_MANY_FOLDERS: &str = "The folder collection exceeds the current limit.";
/// The JSON-RPC code of a failure without an HTTP status.
const UNREACHED_CODE: i64 = -32000;
/// What `Client::send` fails with when no answer came back. Only a timed-out
/// send carries an outcome ("timeout"); a refused or dropped connection is
/// told apart by this text.
const UNREACHED_MESSAGE: &str = "Tidal could not be reached. Try again.";
const ROOT: &str = "root";
const CHECKING: &str = "a check in progress";
const WORKING: &str = "a generation in progress";

/// One page of a source as Tidal sent it. `next` is the cursor of the next
/// page where the source pages by cursor (mixes); the others page by offset.
#[derive(Clone, Debug, Default)]
pub struct SourcePage {
    pub items: Vec<Value>,
    pub total: Option<i64>,
    pub next: Option<String>,
}

/// The reads a sync makes. Every request ends by `deadline`.
pub trait Remote: Send + Sync {
    /// A page of favorites, newest first: `kind` is "albums", "artists" or "tracks".
    fn favorites(&self, kind: &str, offset: i64, limit: i64, deadline: Instant) -> Result<SourcePage>;
    /// A page of one playlist folder, by name: `folder` is "root" or a folder uuid.
    fn folder(&self, folder: &str, offset: i64, limit: i64, deadline: Instant) -> Result<SourcePage>;
    fn mixes(&self, cursor: Option<&str>, deadline: Instant) -> Result<SourcePage>;
    /// The total and the newest id of a source, from a one-entry read.
    fn mark(&self, source: Source, deadline: Instant) -> Result<(i64, String)>;
    /// The cover of an artist's first album, as a picture for the artist.
    fn artist_cover(&self, artist: &str, deadline: Instant) -> Result<Option<String>>;
}

/// The Tidal API with the signed-in account's token. Plain requests that
/// never refresh the token and never go through the page cache; each one
/// fails unless the session still belongs to `user`.
pub struct TidalRemote {
    client: Arc<Client>,
    user: String,
}

impl TidalRemote {
    /// `user` is the account of the `Store` this remote fills: the same id
    /// `advance` receives, and `Store::user()`.
    pub fn new(client: Arc<Client>, user: impl Into<String>) -> TidalRemote {
        TidalRemote { client, user: user.into() }
    }

    fn get(&self, path: &str, params: &Value, v2: bool, deadline: Instant) -> Result<Value> {
        Ok(self.client.request(path, params, "GET", None, None, v2, Some((deadline, self.user.as_str())))?.0)
    }

    fn favorites_path(&self, kind: &str) -> Result<String> {
        if !matches!(kind, "albums" | "artists" | "tracks") {
            return Err(Failure::invalid("Invalid library category."));
        }
        Ok(format!("users/{}/favorites/{kind}", self.user))
    }
}

fn listing(page: &Value) -> SourcePage {
    SourcePage {
        items: list_at(page, "items").to_vec(),
        total: match at(page, "totalNumberOfItems") {
            Value::Number(number) => number.as_i64(),
            _ => None,
        },
        next: at(page, "cursor").as_str().filter(|cursor| !cursor.is_empty()).map(str::to_string),
    }
}

impl Remote for TidalRemote {
    fn favorites(&self, kind: &str, offset: i64, limit: i64, deadline: Instant) -> Result<SourcePage> {
        let params = json!({"limit": limit, "offset": offset, "order": "DATE", "orderDirection": "DESC"});
        Ok(listing(&self.get(&self.favorites_path(kind)?, &params, false, deadline)?))
    }

    fn folder(&self, folder: &str, offset: i64, limit: i64, deadline: Instant) -> Result<SourcePage> {
        let folder = folder_id(&Value::String(folder.to_string()))?;
        let params = json!({"folderId": folder, "limit": limit, "offset": offset, "order": "NAME"});
        Ok(listing(&self.get(FOLDERS_PATH, &params, true, deadline)?))
    }

    fn mixes(&self, _cursor: Option<&str>, _deadline: Instant) -> Result<SourcePage> {
        // Saved mixes come with their own listing; until then there are none.
        Ok(SourcePage::default())
    }

    fn mark(&self, source: Source, deadline: Instant) -> Result<(i64, String)> {
        match source {
            Source::Albums | Source::Artists | Source::Tracks => {
                let params = json!({"limit": 1, "offset": 0, "order": "DATE", "orderDirection": "DESC"});
                let page = self.get(&self.favorites_path(source.id())?, &params, false, deadline)?;
                let newest = list_at(&page, "items").first().map(|entry| ident(unbox(entry))).unwrap_or_default();
                Ok((int_at(&page, "totalNumberOfItems", -1), newest))
            }
            Source::Playlists => {
                // The collection's own lastModifiedAt moves with a change
                // anywhere in the folder tree.
                let params =
                    json!({"folderId": ROOT, "limit": 1, "offset": 0, "order": "DATE", "orderDirection": "DESC"});
                let page = self.get(FOLDERS_PATH, &params, true, deadline)?;
                let mut newest = text(at(&page, "lastModifiedAt"));
                if newest.is_empty() {
                    if let Some(entry) = list_at(&page, "items").first() {
                        newest = text(first(entry, &["lastModifiedAt", "trn"]));
                    }
                }
                Ok((int_at(&page, "totalNumberOfItems", -1), newest))
            }
            Source::Mixes => Ok((0, String::new())),
        }
    }

    fn artist_cover(&self, artist: &str, deadline: Instant) -> Result<Option<String>> {
        if artist.is_empty() || artist.len() > 64 || !artist.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return Ok(None);
        }
        let page = self.get(&format!("artists/{artist}/albums"), &json!({"limit": 1}), false, deadline)?;
        let image = list_at(&page, "items").first().map(|album| image_url(album, "album", ImageUse::Card));
        Ok(image.filter(|url| !url.is_empty()))
    }
}

/// The marks being read before a generation starts.
struct Check {
    /// The sources marked dirty when the check started.
    dirty: BTreeSet<Source>,
    marks: Vec<(Source, i64, String)>,
}

/// Where the walk of the playlist folders is: the folders still to read,
/// the first being read at `offset`, and every folder already found.
struct Walk {
    queue: VecDeque<String>,
    offset: i64,
    seen: HashSet<String>,
}

/// The generation being built.
struct Work {
    generation: i64,
    /// The published generation unchanged sources are copied from.
    from: i64,
    /// The marks read before this generation started, recorded once it publishes.
    marks: Vec<(Source, i64, String)>,
    changed: Vec<Source>,
    dirty: BTreeSet<Source>,
    /// Index into `Source::ALL` of the source being filled.
    source: usize,
    offset: i64,
    /// Entries of the current source read so far.
    rows: i64,
    walk: Option<Walk>,
    cursor: Option<String>,
}

impl Work {
    fn next_source(&mut self) {
        self.source += 1;
        self.offset = 0;
        self.rows = 0;
        self.walk = None;
        self.cursor = None;
    }
}

/// Where the sync of one account stands between steps.
#[derive(Default)]
pub struct Progress {
    check: Option<Check>,
    work: Option<Work>,
    dirty_sources: BTreeSet<Source>,
    /// A refresh was asked for; the next round checks every source.
    again: bool,
    /// No request starts before this time, in seconds.
    retry_at: Option<i64>,
    offline: bool,
    /// The failure of the last round; it stays until a round publishes or
    /// finds nothing changed.
    last_error: Option<String>,
    /// Rows in the generation being built, copied plus downloaded, or in the
    /// last one.
    loaded: u64,
    /// No artist needed a picture at the last look; none is looked up before this time.
    artwork_rest: Option<i64>,
    /// Artists whose lookup the store would not record; left out until `reset`.
    artwork_skipped: HashSet<String>,
}

/// What one step left: whether the copy is still updating, how many rows the
/// generation in progress has, how long Tidal asked to wait, the last error,
/// and whether Tidal could not be reached.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StepReport {
    pub updating: bool,
    pub loaded: u64,
    pub retry_after_ms: Option<u64>,
    pub error: Option<String>,
    pub offline: bool,
}

impl Progress {
    /// Marks a source to download again at the next check, even if its marks
    /// did not move. During a sync it stays marked for the round after it.
    pub fn dirty(&mut self, source: Source) {
        self.dirty_sources.insert(source);
    }

    /// Forgets everything, as for another account. A generation left
    /// building is dropped by the next `Store::begin`.
    pub fn reset(&mut self) {
        *self = Progress::default();
    }

    fn reached(&mut self) {
        self.offline = false;
    }

    fn start_check(&mut self) {
        self.again = false;
        self.check = Some(Check { dirty: std::mem::take(&mut self.dirty_sources), marks: Vec::new() });
    }

    /// The generation being built is gone or out of date: check again from the start.
    fn restart(&mut self) {
        if let Some(work) = self.work.take() {
            self.dirty_sources.extend(work.dirty);
        }
        if let Some(check) = self.check.take() {
            self.dirty_sources.extend(check.dirty);
        }
        self.loaded = 0;
        self.start_check();
    }

    /// Drops the generation being built, keeps the error for the host and
    /// waits `ERROR_RETRY_SECONDS` before the next round.
    fn abandon(&mut self, store: &Store, message: String, now: i64) {
        if let Some(work) = self.work.take() {
            self.dirty_sources.extend(work.dirty);
            // The next begin drops it as well; this only frees the space sooner.
            let _ = store.discard_building();
        }
        if let Some(check) = self.check.take() {
            self.dirty_sources.extend(check.dirty);
        }
        self.loaded = 0;
        self.last_error = Some(message);
        self.retry_at = Some(now + ERROR_RETRY_SECONDS);
    }

    /// A request failed. When Tidal limits requests, fails on its side (5xx)
    /// or cannot be reached, wait and keep what was downloaded; drop the
    /// generation for anything else.
    fn interrupted(&mut self, store: &Store, failure: Failure, now: i64) {
        self.offline = unreached(&failure);
        match failure.status {
            Some(429) => self.retry_at = Some(now + pause_seconds(&failure)),
            Some(status) if status >= 500 => self.retry_at = Some(now + SERVER_RETRY_SECONDS),
            None if self.offline => self.retry_at = Some(now + OFFLINE_RETRY_SECONDS),
            _ => self.abandon(store, failure.message, now),
        }
    }

    fn report(&self, now: i64) -> StepReport {
        let busy = self.check.is_some() || self.work.is_some();
        // A pending round keeps the host asking, unless the last one failed:
        // then the next page request tries again, not a timer.
        let pending = self.again || !self.dirty_sources.is_empty();
        StepReport {
            updating: busy || (pending && self.last_error.is_none()),
            loaded: self.loaded,
            retry_after_ms: self.retry_at.filter(|due| *due > now).map(|due| (due - now) as u64 * 1000),
            error: self.last_error.clone(),
            offline: self.offline,
        }
    }
}

/// The wait a limited answer asks for, in whole seconds from 1 to 3,600.
fn pause_seconds(failure: &Failure) -> i64 {
    failure
        .data
        .as_ref()
        .and_then(|data| at(data, "retry_after_ms").as_f64())
        .filter(|ms| ms.is_finite())
        .map(|ms| (ms / 1000.0).ceil() as i64)
        .unwrap_or(DEFAULT_RETRY_SECONDS)
        .clamp(1, MAX_RETRY_SECONDS)
}

/// Whether no answer came back: a send that failed or timed out, or a
/// deadline that passed before the request could start. An answer Tidal did
/// send (unreadable, a redirect) is not this.
fn unreached(failure: &Failure) -> bool {
    failure.status.is_none()
        && failure.code == UNREACHED_CODE
        && (failure.outcome == Some("timeout") || failure.message == UNREACHED_MESSAGE)
}

/// A failure that says nothing about the collection: limited, a server
/// error, or no answer.
fn transient(failure: &Failure) -> bool {
    failure.status.is_some_and(|status| status == 429 || status >= 500) || unreached(failure)
}

/// Why a step stopped before its end.
enum Halt {
    /// Out of requests or time; the work goes on at the next step.
    Spent,
    /// A request failed; `Progress::interrupted` sorts out how.
    Remote(Failure),
    /// The generation being built is gone or out of date.
    Restart,
    /// Anything else: the generation being built is dropped.
    Fail(Failure),
}

/// A failure of the store while building: a generation that is no longer
/// building starts over; anything else fails the sync.
fn stored(failure: Failure) -> Halt {
    if failure.message == INTERRUPTED { Halt::Restart } else { Halt::Fail(failure) }
}

fn too_large() -> Halt {
    Halt::Fail(Failure::new(TOO_LARGE))
}

/// Runs one step of the sync of `store`'s account. `user` is that account,
/// `store.user()`, the same one the remote was made for. `now` is in seconds
/// since the epoch; `force` asks for a check even when the copy is current.
/// The caller holds `progress` under its lock for the whole call (module docs).
pub fn advance(remote: &dyn Remote, store: &Store, progress: &mut Progress, user: &str, now: i64,
               force: bool) -> StepReport {
    debug_assert_eq!(store.user(), user, "a sync step fills its own account's copy");
    if force {
        progress.again = true;
    }
    if progress.retry_at.is_some_and(|due| due > now) {
        return progress.report(now);
    }
    progress.retry_at = None;
    let mut step = Step { remote, store, user, now, started: Instant::now(), requests: 0 };
    match step.run(progress) {
        Ok(()) | Err(Halt::Spent) => {}
        Err(Halt::Remote(failure)) => progress.interrupted(store, failure, now),
        Err(Halt::Restart) => progress.restart(),
        Err(Halt::Fail(failure)) => progress.abandon(store, failure.message, now),
    }
    progress.report(now)
}

struct Step<'a> {
    remote: &'a dyn Remote,
    store: &'a Store,
    user: &'a str,
    now: i64,
    started: Instant,
    requests: usize,
}

impl Step<'_> {
    fn can_request(&self) -> bool {
        self.requests < MAX_REQUESTS_PER_STEP && self.started.elapsed() < STEP_BUDGET
    }

    /// Counts a request about to start and gives its deadline.
    fn request(&mut self) -> std::result::Result<Instant, Halt> {
        if !self.can_request() {
            return Err(Halt::Spent);
        }
        self.requests += 1;
        Ok(Instant::now() + NETWORK_TIMEOUT)
    }

    fn run(&mut self, progress: &mut Progress) -> std::result::Result<(), Halt> {
        if progress.check.is_none() && progress.work.is_none() && self.due(progress)? {
            progress.start_check();
        }
        if progress.check.is_some() {
            self.check(progress)?;
        }
        if progress.work.is_some() {
            self.fetch(progress)?;
        }
        if progress.check.is_none() && progress.work.is_none() {
            self.artwork(progress)?;
        }
        Ok(())
    }

    /// Whether a round is due: no copy yet, a refresh, a dirty source, or a
    /// last check `FRESH_SECONDS` ago or more (or in the future).
    fn due(&self, progress: &Progress) -> std::result::Result<bool, Halt> {
        if progress.again || !progress.dirty_sources.is_empty() {
            return Ok(true);
        }
        let status = self.store.status().map_err(Halt::Fail)?;
        Ok(status.generation == 0 || !(0..FRESH_SECONDS).contains(&(self.now - status.checked_at)))
    }

    /// Reads the marks still missing, then starts a generation for the
    /// sources whose marks moved or that are dirty, or records the check.
    fn check(&mut self, progress: &mut Progress) -> std::result::Result<(), Halt> {
        loop {
            let read = progress.check.as_ref().expect(CHECKING).marks.len();
            let Some(&source) = Source::ALL.get(read) else { break };
            let deadline = self.request()?;
            let (total, newest) = self.remote.mark(source, deadline).map_err(Halt::Remote)?;
            progress.reached();
            // A source over the limit fails here, before anything is downloaded.
            if matches!(source, Source::Albums | Source::Artists | Source::Tracks) && total > MAX_SOURCE_ROWS {
                return Err(too_large());
            }
            progress.check.as_mut().expect(CHECKING).marks.push((source, total, newest));
        }
        let status = self.store.status().map_err(Halt::Fail)?;
        let stored_marks = self.store.marks().map_err(Halt::Fail)?;
        let check = progress.check.take().expect(CHECKING);
        let changed: Vec<Source> = check
            .marks
            .iter()
            .filter(|(source, total, newest)| {
                status.generation == 0
                    || check.dirty.contains(source)
                    || !stored_marks.iter().any(|(known, count, id)| known == source && count == total && id == newest)
            })
            .map(|(source, _, _)| *source)
            .collect();
        if changed.is_empty() {
            self.store.touch(self.now).map_err(Halt::Fail)?;
            progress.last_error = None;
            return Ok(());
        }
        match self.store.begin() {
            Ok(generation) => {
                progress.loaded = 0;
                progress.work = Some(Work {
                    generation,
                    from: status.generation,
                    marks: check.marks,
                    changed,
                    dirty: check.dirty,
                    source: 0,
                    offset: 0,
                    rows: 0,
                    walk: None,
                    cursor: None,
                });
                Ok(())
            }
            Err(failure) => {
                progress.dirty_sources.extend(check.dirty);
                Err(Halt::Fail(failure))
            }
        }
    }

    /// Fills the generation source by source, in `Source::ALL` order, and
    /// publishes it once every source is in.
    fn fetch(&mut self, progress: &mut Progress) -> std::result::Result<(), Halt> {
        let from = progress.work.as_ref().expect(WORKING).from;
        // Unchanged sources are copied from the generation published when
        // this one began; another one published since means starting over.
        if self.store.status().map_err(Halt::Fail)?.generation != from {
            return Err(Halt::Restart);
        }
        loop {
            let work = progress.work.as_mut().expect(WORKING);
            let Some(&source) = Source::ALL.get(work.source) else {
                return self.publish(progress);
            };
            if !work.changed.contains(&source) {
                progress.loaded += self.store.copy_source(work.from, work.generation, source).map_err(stored)?;
                work.next_source();
                continue;
            }
            let done = match source {
                Source::Albums | Source::Artists | Source::Tracks => self.favorites(progress, source)?,
                Source::Playlists => self.playlists(progress)?,
                Source::Mixes => self.mixes(progress)?,
            };
            if done {
                progress.work.as_mut().expect(WORKING).next_source();
            }
        }
    }

    /// One page of favorites. Returns whether the source is complete.
    fn favorites(&mut self, progress: &mut Progress, source: Source) -> std::result::Result<bool, Halt> {
        let offset = progress.work.as_ref().expect(WORKING).offset;
        let deadline = self.request()?;
        let page = self.remote.favorites(source.id(), offset, SYNC_PAGE, deadline).map_err(Halt::Remote)?;
        progress.reached();
        if page.total.is_some_and(|total| total > MAX_SOURCE_ROWS) {
            return Err(too_large());
        }
        let rows: Vec<Row> = page.items.iter().filter_map(|entry| row(source, entry, self.user, "")).collect();
        let work = progress.work.as_mut().expect(WORKING);
        self.store.ingest(work.generation, &rows).map_err(stored)?;
        progress.loaded += rows.len() as u64;
        // A silent cap on the page size cannot skip entries: the offset
        // moves by what came back.
        work.offset += page.items.len() as i64;
        let done = page.items.is_empty() || page.total.is_some_and(|total| work.offset >= total);
        if !done && work.offset >= MAX_SOURCE_ROWS {
            return Err(too_large());
        }
        Ok(done)
    }

    /// One page of the folder walk: its playlists become rows and its
    /// folders join the walk. Returns whether every folder has been read.
    fn playlists(&mut self, progress: &mut Progress) -> std::result::Result<bool, Halt> {
        let (folder, offset) = {
            let work = progress.work.as_mut().expect(WORKING);
            let walk = work.walk.get_or_insert_with(|| Walk {
                queue: VecDeque::from([ROOT.to_string()]),
                offset: 0,
                seen: HashSet::new(),
            });
            match walk.queue.front() {
                Some(folder) => (folder.clone(), walk.offset),
                None => return Ok(true),
            }
        };
        let deadline = self.request()?;
        let page = match self.remote.folder(&folder, offset, FOLDER_PAGE, deadline) {
            Ok(page) => page,
            // A folder deleted while the walk ran has nothing left to list.
            Err(failure) if failure.status == Some(404) && folder != ROOT => SourcePage::default(),
            Err(failure) => return Err(Halt::Remote(failure)),
        };
        progress.reached();
        let parent = if folder == ROOT { String::new() } else { format!("folder:{folder}") };
        let work = progress.work.as_mut().expect(WORKING);
        let walk = work.walk.as_mut().expect("a folder walk");
        let mut rows = Vec::new();
        let mut folders = Vec::new();
        for entry in &page.items {
            let data = at(entry, "data");
            let own = at(entry, "itemType");
            let kind = text(if own.is_null() { at(data, "itemType") } else { own }).to_uppercase();
            if kind == "FOLDER" {
                // A folder Tidal names without a usable id cannot be walked.
                let Ok(key) = folder_id(at(data, "id")) else { continue };
                if key == ROOT || !walk.seen.insert(key.clone()) {
                    continue;
                }
                if walk.seen.len() > MAX_FOLDERS {
                    return Err(Halt::Fail(Failure::new(TOO_MANY_FOLDERS)));
                }
                let name = first(entry, &["name"]);
                let name = if name.is_null() { text(at(data, "name")) } else { text(name) };
                folders.push((format!("folder:{key}"), name, parent.clone()));
                walk.queue.push_back(key);
            } else if kind == "PLAYLIST" {
                if let Some(found) = row(Source::Playlists, entry, self.user, &parent) {
                    rows.push(found);
                }
            }
        }
        self.store.put_folders(work.generation, &folders).map_err(stored)?;
        self.store.ingest(work.generation, &rows).map_err(stored)?;
        progress.loaded += rows.len() as u64;
        work.rows += page.items.len() as i64;
        walk.offset += page.items.len() as i64;
        let finished = page.items.is_empty() || page.total.is_some_and(|total| walk.offset >= total);
        if finished {
            walk.queue.pop_front();
            walk.offset = 0;
        }
        if work.rows > MAX_SOURCE_ROWS || (!finished && walk.offset >= MAX_SOURCE_ROWS) {
            return Err(too_large());
        }
        Ok(walk.queue.is_empty())
    }

    /// One page of saved mixes. Returns whether the source is complete.
    fn mixes(&mut self, progress: &mut Progress) -> std::result::Result<bool, Halt> {
        let cursor = progress.work.as_ref().expect(WORKING).cursor.clone();
        let deadline = self.request()?;
        let page = self.remote.mixes(cursor.as_deref(), deadline).map_err(Halt::Remote)?;
        progress.reached();
        let rows: Vec<Row> = page.items.iter().filter_map(|entry| row(Source::Mixes, entry, self.user, "")).collect();
        let work = progress.work.as_mut().expect(WORKING);
        self.store.ingest(work.generation, &rows).map_err(stored)?;
        progress.loaded += rows.len() as u64;
        work.rows += page.items.len() as i64;
        // A cursor that does not move ends the listing rather than looping.
        let done = page.items.is_empty() || page.next.is_none() || page.next == cursor;
        if !done && work.rows >= MAX_SOURCE_ROWS {
            return Err(too_large());
        }
        work.cursor = page.next;
        Ok(done)
    }

    /// Publishes the generation, then records the marks it was built from:
    /// a generation that never publishes leaves no mark that looks current.
    fn publish(&mut self, progress: &mut Progress) -> std::result::Result<(), Halt> {
        let generation = progress.work.as_ref().expect(WORKING).generation;
        self.store.publish(generation, self.now).map_err(stored)?;
        let work = progress.work.take().expect(WORKING);
        progress.last_error = None;
        progress.artwork_rest = None;
        for (source, total, newest) in &work.marks {
            self.store.set_mark(*source, *total, newest).map_err(Halt::Fail)?;
        }
        Ok(())
    }

    /// Looks up pictures for published artists that have none, within what
    /// is left of the step's requests. What is found is kept; an empty or
    /// failed answer is asked again after `ARTWORK_RETRY_SECONDS`. Pictures
    /// are extra: a store that cannot list or record them fails nothing.
    fn artwork(&mut self, progress: &mut Progress) -> std::result::Result<(), Halt> {
        if progress.artwork_rest.is_some_and(|until| until > self.now) || !self.can_request() {
            return Ok(());
        }
        let wanted = ARTWORK_PER_STEP + progress.artwork_skipped.len();
        let artists: Vec<String> = match self.store.artists_missing_art(self.now, wanted) {
            Ok(found) => found
                .into_iter()
                .filter(|artist| !progress.artwork_skipped.contains(artist))
                .take(ARTWORK_PER_STEP)
                .collect(),
            Err(_) => Vec::new(),
        };
        if artists.is_empty() {
            progress.artwork_rest = Some(self.now + FRESH_SECONDS);
            return Ok(());
        }
        for artist in artists {
            let Ok(deadline) = self.request() else { return Ok(()) };
            let image = match self.remote.artist_cover(&artist, deadline) {
                Ok(image) => {
                    progress.reached();
                    image
                }
                // A limited, failing or unreached Tidal says nothing about the artist: ask again later.
                Err(failure) if transient(&failure) => return Err(Halt::Remote(failure)),
                Err(_) => None,
            };
            let retry_at = self.now + ARTWORK_RETRY_SECONDS;
            let recorded = self.store.set_artwork(&artist, image.as_deref(), self.now, retry_at).is_ok()
                || (image.is_some() && self.store.set_artwork(&artist, None, self.now, retry_at).is_ok());
            if !recorded {
                // Not recorded, it would come back first every time.
                progress.artwork_skipped.insert(artist);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::selection::{Filters, Order, View};
    use std::collections::HashMap;
    use std::sync::{Mutex, MutexGuard};
    use tempfile::TempDir;

    const USER: &str = "7";
    const NOW: i64 = 1_800_000_000;
    const ADDED: &str = "2026-11-18T13:08:16.380+0000";
    const MIX_PAGE: usize = 10;
    const COVER: &str = "https://resources.tidal.com/images/aa/bb/640x640.jpg";

    /// A Tidal account in memory: lists per source, every request it was
    /// asked in order, and failures to answer with.
    #[derive(Default)]
    struct Fake {
        albums: Vec<Value>,
        artists: Vec<Value>,
        tracks: Vec<Value>,
        /// Entries of each folder, by "root" or folder uuid.
        folders: HashMap<String, Vec<Value>>,
        /// The playlist collection's lastModifiedAt.
        modified: String,
        mixes: Vec<Value>,
        covers: HashMap<String, Option<String>>,
        calls: Vec<String>,
        /// The next request whose name starts with the prefix fails with the failure.
        failures: Vec<(String, Failure)>,
    }

    struct FakeRemote(Mutex<Fake>);

    impl FakeRemote {
        fn new(fake: Fake) -> FakeRemote {
            FakeRemote(Mutex::new(fake))
        }

        fn lock(&self) -> MutexGuard<'_, Fake> {
            self.0.lock().unwrap()
        }

        fn calls(&self) -> Vec<String> {
            self.lock().calls.clone()
        }

        fn fail(&self, prefix: &str, failure: Failure) {
            self.lock().failures.push((prefix.to_string(), failure));
        }

        /// Records a request and answers with its programmed failure, if any.
        fn answer(&self, call: String) -> Result<MutexGuard<'_, Fake>> {
            let mut fake = self.lock();
            if let Some(position) = fake.failures.iter().position(|(prefix, _)| call.starts_with(prefix.as_str())) {
                fake.calls.push(call);
                return Err(fake.failures.remove(position).1);
            }
            fake.calls.push(call);
            Ok(fake)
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
        fn favorites(&self, kind: &str, offset: i64, limit: i64, _deadline: Instant) -> Result<SourcePage> {
            let fake = self.answer(format!("favorites:{kind}:{offset}"))?;
            let items = match kind {
                "albums" => &fake.albums,
                "artists" => &fake.artists,
                _ => &fake.tracks,
            };
            Ok(slice(items, offset, limit))
        }

        fn folder(&self, folder: &str, offset: i64, limit: i64, _deadline: Instant) -> Result<SourcePage> {
            let fake = self.answer(format!("folder:{folder}:{offset}"))?;
            Ok(slice(fake.folders.get(folder).map(Vec::as_slice).unwrap_or(&[]), offset, limit))
        }

        fn mixes(&self, cursor: Option<&str>, _deadline: Instant) -> Result<SourcePage> {
            let fake = self.answer(format!("mixes:{}", cursor.unwrap_or("")))?;
            let offset: usize = cursor.and_then(|cursor| cursor.parse().ok()).unwrap_or(0);
            let mut page = slice(&fake.mixes, offset as i64, MIX_PAGE as i64);
            page.total = None;
            page.next = (offset + MIX_PAGE < fake.mixes.len()).then(|| (offset + MIX_PAGE).to_string());
            Ok(page)
        }

        fn mark(&self, source: Source, _deadline: Instant) -> Result<(i64, String)> {
            let fake = self.answer(format!("mark:{}", source.id()))?;
            Ok(match source {
                Source::Albums => (fake.albums.len() as i64, newest(&fake.albums)),
                Source::Artists => (fake.artists.len() as i64, newest(&fake.artists)),
                Source::Tracks => (fake.tracks.len() as i64, newest(&fake.tracks)),
                Source::Playlists => (fake.folders.get(ROOT).map_or(0, Vec::len) as i64, fake.modified.clone()),
                Source::Mixes => (fake.mixes.len() as i64, newest(&fake.mixes)),
            })
        }

        fn artist_cover(&self, artist: &str, _deadline: Instant) -> Result<Option<String>> {
            let fake = self.answer(format!("cover:{artist}"))?;
            Ok(fake.covers.get(artist).cloned().flatten())
        }
    }

    fn album(n: usize) -> Value {
        json!({"created": ADDED, "item": {"id": 1000 + n, "title": format!("Album {n}"), "cover": "ab-cd",
            "artist": {"id": 3, "name": "Artist"}}})
    }

    fn artist(n: usize, pictured: bool) -> Value {
        let picture = if pictured { json!("aa-bb") } else { Value::Null };
        json!({"created": ADDED, "item": {"id": 2000 + n, "name": format!("Artist {n}"), "picture": picture}})
    }

    fn track(n: usize) -> Value {
        json!({"created": ADDED, "item": {"id": 3000 + n, "title": format!("Track {n}"), "duration": 200,
            "artist": {"id": 3, "name": "Artist"}, "album": {"id": 4, "title": "Record", "cover": "ab-cd"}}})
    }

    fn uuid(n: usize) -> String {
        format!("00000000-0000-4000-8000-{n:012}")
    }

    fn folder(n: usize) -> Value {
        json!({"itemType": "FOLDER", "name": format!("Folder {n}"), "parent": null, "trn": format!("trn:folder:{}", uuid(n)),
            "data": {"id": uuid(n), "name": format!("Folder {n}"), "itemType": "FOLDER"}})
    }

    fn playlist(n: usize) -> Value {
        json!({"addedAt": "2026-10-01T09:00:00Z", "lastModifiedAt": "2026-12-01T12:30:00.000+0000",
            "itemType": "PLAYLIST", "name": format!("Playlist {n}"), "parent": null, "trn": format!("trn:playlist:pl-{n}"),
            "data": {"uuid": format!("pl-{n}"), "title": format!("Playlist {n}"), "creator": {"id": 7}, "type": "USER"}})
    }

    fn mix(n: usize) -> Value {
        json!({"id": format!("mx{n:03}"), "mixType": "DISCOVERY_MIX", "title": format!("Mix {n}"), "dateAdded": ADDED})
    }

    /// 450 albums, 120 artists, 900 tracks, three nested folders with twenty
    /// playlists each, and 30 mixes: 1,560 rows.
    fn library() -> Fake {
        let mut fake = Fake {
            albums: (0..450).map(album).collect(),
            artists: (0..120).map(|n| artist(n, true)).collect(),
            tracks: (0..900).map(track).collect(),
            modified: "2026-12-01T12:30:00.000+0000".to_string(),
            mixes: (0..30).map(mix).collect(),
            ..Fake::default()
        };
        fake.folders.insert(ROOT.to_string(), vec![folder(1)]);
        fake.folders.insert(uuid(1), std::iter::once(folder(2)).chain((0..20).map(playlist)).collect());
        fake.folders.insert(uuid(2), std::iter::once(folder(3)).chain((20..40).map(playlist)).collect());
        fake.folders.insert(uuid(3), (40..60).map(playlist).collect());
        fake
    }

    const LIBRARY_ROWS: u64 = 450 + 120 + 900 + 60 + 30;

    /// Folders three deep: two playlists at the top, 120 in the first folder
    /// (three pages), one in each of the other two.
    fn nested_folders() -> Fake {
        let mut fake = Fake { modified: "m".to_string(), ..Fake::default() };
        fake.folders.insert(ROOT.to_string(), vec![folder(1), playlist(0), playlist(1)]);
        fake.folders.insert(uuid(1), std::iter::once(folder(2)).chain((2..122).map(playlist)).collect());
        fake.folders.insert(uuid(2), vec![folder(3), playlist(122)]);
        fake.folders.insert(uuid(3), vec![playlist(123)]);
        fake
    }

    fn open() -> (TempDir, Store) {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(folder.path(), USER).unwrap();
        (folder, store)
    }

    fn step(remote: &FakeRemote, store: &Store, progress: &mut Progress, now: i64) -> StepReport {
        let before = remote.calls().len();
        let report = advance(remote, store, progress, USER, now, false);
        let made = remote.calls().len() - before;
        assert!(made <= MAX_REQUESTS_PER_STEP, "a step made {made} requests");
        report
    }

    /// Steps until the copy stops updating; every report, in order.
    fn sync(remote: &FakeRemote, store: &Store, progress: &mut Progress, now: i64) -> Vec<StepReport> {
        let mut reports = Vec::new();
        for _ in 0..200 {
            let report = step(remote, store, progress, now);
            let updating = report.updating;
            reports.push(report);
            if !updating {
                return reports;
            }
        }
        panic!("the sync did not finish in 200 steps");
    }

    /// Steps until `stop` holds for the report or the progress; the last report.
    fn step_until(remote: &FakeRemote, store: &Store, progress: &mut Progress, now: i64,
                  stop: impl Fn(&StepReport, &Progress) -> bool) -> StepReport {
        for _ in 0..50 {
            let report = step(remote, store, progress, now);
            if stop(&report, progress) {
                return report;
            }
        }
        panic!("the expected step never came");
    }

    fn count(store: &Store, view: View, filters: &Filters, order: Order) -> usize {
        let mut total = 0;
        let mut cursor: Option<String> = None;
        loop {
            let page = store.query(view, filters, order, cursor.as_deref(), 100).unwrap();
            total += page.items.len();
            match page.next {
                Some(next) => cursor = Some(next),
                None => return total,
            }
        }
    }

    fn calls_since(remote: &FakeRemote, before: usize) -> Vec<String> {
        remote.calls()[before..].to_vec()
    }

    fn times(calls: &[String], call: &str) -> usize {
        calls.iter().filter(|made| *made == call).count()
    }

    fn marks_read(calls: &[String]) -> usize {
        calls.iter().filter(|call| call.starts_with("mark:")).count()
    }

    fn limited(ms: u64) -> Failure {
        let mut failure = Failure::new("Tidal is limiting requests. Try again shortly.");
        failure.status = Some(429);
        failure.data = Some(json!({"retry_after_ms": ms}));
        failure
    }

    fn unreachable() -> Failure {
        Failure::new("Tidal could not be reached. Try again.")
    }

    fn failure(status: u16, message: &str) -> Failure {
        let mut failure = Failure::new(message);
        failure.status = Some(status);
        failure
    }

    /// The fake, with the albums claimed larger than a copy keeps: in their
    /// mark, or in the total of their pages.
    struct Huge {
        remote: FakeRemote,
        in_mark: bool,
    }

    impl Remote for Huge {
        fn favorites(&self, kind: &str, offset: i64, limit: i64, deadline: Instant) -> Result<SourcePage> {
            let mut page = self.remote.favorites(kind, offset, limit, deadline)?;
            if kind == "albums" && !self.in_mark {
                page.total = Some(MAX_SOURCE_ROWS + 1);
            }
            Ok(page)
        }

        fn folder(&self, folder: &str, offset: i64, limit: i64, deadline: Instant) -> Result<SourcePage> {
            self.remote.folder(folder, offset, limit, deadline)
        }

        fn mixes(&self, cursor: Option<&str>, deadline: Instant) -> Result<SourcePage> {
            self.remote.mixes(cursor, deadline)
        }

        fn mark(&self, source: Source, deadline: Instant) -> Result<(i64, String)> {
            let (total, newest) = self.remote.mark(source, deadline)?;
            Ok(if source == Source::Albums && self.in_mark { (MAX_SOURCE_ROWS + 1, newest) } else { (total, newest) })
        }

        fn artist_cover(&self, artist: &str, deadline: Instant) -> Result<Option<String>> {
            self.remote.artist_cover(artist, deadline)
        }
    }

    fn generation(store: &Store) -> i64 {
        store.status().unwrap().generation
    }

    #[test]
    fn the_first_sync_fills_every_source_over_several_steps_and_publishes_once() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        let mut generations = Vec::new();
        let mut reports = Vec::new();
        for _ in 0..200 {
            let report = step(&remote, &store, &mut progress, NOW);
            generations.push(generation(&store));
            let updating = report.updating;
            reports.push(report);
            if !updating {
                break;
            }
        }
        assert!(!reports.last().unwrap().updating, "the sync finishes");
        assert!(generations.len() > 1, "the sync takes several steps");
        let (last, before) = generations.split_last().unwrap();
        assert_eq!(*last, 1, "the copy is published");
        assert!(before.iter().all(|generation| *generation == 0), "nothing is published before the end");
        assert!(reports.iter().all(|report| report.error.is_none() && !report.offline && report.retry_after_ms.is_none()));
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS);
        assert_eq!(reports.last().unwrap().loaded, LIBRARY_ROWS);
        assert_eq!(store.folders().unwrap().len(), 3);
        let calls = remote.calls();
        assert_eq!(marks_read(&calls), 5);
        for page in ["favorites:albums:0", "favorites:artists:0", "favorites:tracks:0", "favorites:tracks:500"] {
            assert_eq!(times(&calls, page), 1, "{page} is read once");
        }
        let marks = store.marks().unwrap();
        assert_eq!(marks.len(), 5, "every source's marks are recorded once published");
        assert!(marks.contains(&(Source::Tracks, 900, "3000".to_string())));
    }

    #[test]
    fn an_empty_source_still_publishes() {
        let (_folder, store) = open();
        let mut fake = library();
        fake.folders.clear();
        fake.mixes.clear();
        let remote = FakeRemote::new(fake);
        let mut progress = Progress::default();
        let reports = sync(&remote, &store, &mut progress, NOW);
        assert!(!reports.last().unwrap().updating);
        assert_eq!(generation(&store), 1);
        for view in [View::Playlists, View::Mixes] {
            let order = if view == View::Playlists { Order::Title } else { Order::Added };
            let page = store.query(view, &Filters::default(), order, None, 100).unwrap();
            assert!(page.items.is_empty());
            assert_eq!(page.status.generation, 1, "an empty view reads a published copy, not a loading one");
        }
        assert_eq!(store.status().unwrap().items, 450 + 120 + 900);
    }

    #[test]
    fn a_limited_step_waits_and_publishes_nothing() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        remote.fail("favorites:tracks", limited(5000));
        let mut progress = Progress::default();
        let report = step_until(&remote, &store, &mut progress, NOW, |report, _| report.retry_after_ms.is_some());
        assert_eq!(report.retry_after_ms, Some(5000));
        assert!(report.updating);
        assert!(report.error.is_none());
        assert!(!report.offline);
        assert_eq!(generation(&store), 0, "nothing is published");

        let before = remote.calls().len();
        let waiting = step(&remote, &store, &mut progress, NOW + 1);
        assert_eq!(remote.calls().len(), before, "nothing is asked before the wait ends");
        assert_eq!(waiting.retry_after_ms, Some(4000));
        assert!(waiting.updating);

        let reports = sync(&remote, &store, &mut progress, NOW + 6);
        let calls = calls_since(&remote, before);
        assert_eq!(calls.first().map(String::as_str), Some("favorites:tracks:0"), "the limited page is asked again");
        assert_eq!(marks_read(&calls), 0, "the check is not repeated");
        assert!(reports.iter().all(|report| report.error.is_none() && report.retry_after_ms.is_none()));
        assert_eq!(generation(&store), 1);
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS);
    }

    #[test]
    fn a_limited_answer_without_a_wait_pauses_two_seconds_and_long_waits_are_capped() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut bare = limited(0);
        bare.data = None;
        remote.fail("mark:albums", bare);
        let mut progress = Progress::default();
        let report = step(&remote, &store, &mut progress, NOW);
        assert_eq!(report.retry_after_ms, Some(2000));

        remote.fail("mark:albums", limited(90_000_000));
        let report = step(&remote, &store, &mut progress, NOW + 2);
        assert_eq!(report.retry_after_ms, Some(3_600_000));

        remote.fail("mark:albums", limited(1500));
        let report = step(&remote, &store, &mut progress, NOW + 3602);
        assert_eq!(report.retry_after_ms, Some(2000), "a wait is rounded up to whole seconds");
    }

    #[test]
    fn offline_keeps_what_was_loaded() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        remote.fail("favorites:tracks:500", unreachable());
        let mut progress = Progress::default();
        let report = step_until(&remote, &store, &mut progress, NOW, |report, _| report.offline);
        assert!(report.updating);
        assert!(report.error.is_none(), "an unreachable Tidal is not an error of the copy");
        assert_eq!(report.loaded, 450 + 120 + 500, "the rows downloaded so far stay");
        assert_eq!(generation(&store), 0);

        let reports = sync(&remote, &store, &mut progress, NOW + OFFLINE_RETRY_SECONDS);
        assert!(!reports.last().unwrap().offline);
        let calls = remote.calls();
        assert_eq!(marks_read(&calls), 5, "the check is not repeated");
        for page in ["favorites:albums:0", "favorites:artists:0", "favorites:tracks:0"] {
            assert_eq!(times(&calls, page), 1, "{page} is not downloaded again");
        }
        assert_eq!(times(&calls, "favorites:tracks:500"), 2, "only the failed page is asked again");
        assert_eq!(generation(&store), 1);
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS);
    }

    #[test]
    fn an_unchanged_library_only_checks() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);

        let before = remote.calls().len();
        let fresh = step(&remote, &store, &mut progress, NOW + FRESH_SECONDS - 1);
        assert!(!fresh.updating);
        assert_eq!(remote.calls().len(), before, "a current copy asks nothing");

        let reports = sync(&remote, &store, &mut progress, NOW + 301);
        let calls = calls_since(&remote, before);
        assert_eq!(calls.len(), 5, "only the five marks are read: {calls:?}");
        assert_eq!(marks_read(&calls), 5);
        assert!(reports.iter().all(|report| report.error.is_none()));
        let status = store.status().unwrap();
        assert_eq!(status.generation, 1);
        assert_eq!(status.checked_at, NOW + 301);
        assert_eq!(status.items, LIBRARY_ROWS);
    }

    #[test]
    fn a_changed_source_is_the_only_one_fetched() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        remote.lock().tracks.insert(0, track(900));

        let before = remote.calls().len();
        let reports = sync(&remote, &store, &mut progress, NOW + 301);
        assert_eq!(reports.last().unwrap().loaded, LIBRARY_ROWS + 1, "loaded counts copied rows too");
        let calls = calls_since(&remote, before);
        let downloads: Vec<&String> = calls.iter().filter(|call| !call.starts_with("mark:")).collect();
        assert!(!downloads.is_empty());
        assert!(downloads.iter().all(|call| call.starts_with("favorites:tracks:")), "only tracks are downloaded: {downloads:?}");
        assert_eq!(generation(&store), 2);
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS + 1);
        assert_eq!(count(&store, View::Albums, &Filters::default(), Order::Added), 450, "albums are copied over");
        assert_eq!(count(&store, View::Playlists, &Filters::default(), Order::Title), 60);
        assert_eq!(count(&store, View::Mixes, &Filters::default(), Order::Added), 30);
        assert_eq!(store.folders().unwrap().len(), 3, "folders are copied with the playlists");
        assert!(store.marks().unwrap().contains(&(Source::Tracks, 901, "3900".to_string())));
    }

    #[test]
    fn a_dirty_source_is_checked_before_five_minutes() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);

        let before = remote.calls().len();
        step(&remote, &store, &mut progress, NOW + 10);
        assert_eq!(remote.calls().len(), before, "a current copy asks nothing");

        progress.dirty(Source::Albums);
        sync(&remote, &store, &mut progress, NOW + 10);
        let calls = calls_since(&remote, before);
        assert!(calls.contains(&"mark:albums".to_string()));
        assert_eq!(times(&calls, "favorites:albums:0"), 1, "a dirty source downloads even with the same marks");
        let downloads: Vec<&String> = calls.iter().filter(|call| !call.starts_with("mark:")).collect();
        assert!(downloads.iter().all(|call| call.starts_with("favorites:albums:")), "{downloads:?}");
        assert_eq!(generation(&store), 2);
        assert_eq!(count(&store, View::Albums, &Filters::default(), Order::Added), 450);
    }

    #[test]
    fn pictureless_artists_get_a_cover_and_empty_answers_wait_a_week() {
        let (_folder, store) = open();
        let mut fake = Fake {
            albums: (0..3).map(album).collect(),
            artists: vec![artist(0, false), artist(1, false), artist(2, false), artist(3, true), artist(4, true)],
            tracks: (0..3).map(track).collect(),
            modified: "m".to_string(),
            ..Fake::default()
        };
        fake.covers.insert("2000".to_string(), Some(COVER.to_string()));
        fake.covers.insert("2001".to_string(), Some(COVER.to_string()));
        fake.covers.insert("2002".to_string(), None);
        let remote = FakeRemote::new(fake);
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        // A step with no other work looks up what publishing left.
        step(&remote, &store, &mut progress, NOW);

        let mut covers: Vec<String> = remote.calls().into_iter().filter(|call| call.starts_with("cover:")).collect();
        covers.sort();
        assert_eq!(covers, ["cover:2000", "cover:2001", "cover:2002"], "only pictureless artists, once each");
        for found in ["2000", "2001"] {
            let artwork = store.artwork(found).unwrap().expect("the lookup is recorded");
            assert_eq!(artwork.image.as_deref(), Some(COVER));
        }
        let empty = store.artwork("2002").unwrap().expect("the empty lookup is recorded");
        assert_eq!(empty.image, None);
        assert_eq!(empty.checked_at, NOW);
        assert_eq!(empty.retry_at, NOW + ARTWORK_RETRY_SECONDS);
        let page = store.query(View::Profiles, &Filters::default(), Order::Added, None, 100).unwrap();
        let card = page.items.iter().find(|item| item["ref"] == "artist:2000").expect("the artist is listed");
        assert_eq!(card["image"], COVER);

        let before = remote.calls().len();
        sync(&remote, &store, &mut progress, NOW + 86_400);
        let calls = calls_since(&remote, before);
        assert!(!calls.iter().any(|call| call.starts_with("cover:")), "nothing is asked again a day later: {calls:?}");
    }

    #[test]
    fn nested_folders_are_walked_in_steps() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(nested_folders());
        let mut progress = Progress::default();
        let reports = sync(&remote, &store, &mut progress, NOW);
        assert!(reports.len() > 1, "the walk spans several steps");
        assert!(reports.iter().all(|report| report.error.is_none()));

        let calls = remote.calls();
        for offset in [0, 50, 100] {
            assert_eq!(times(&calls, &format!("folder:{}:{offset}", uuid(1))), 1);
        }
        let in_folder = |folder: String| count(&store, View::Playlists, &Filters { folder, ..Filters::default() }, Order::Title);
        assert_eq!(in_folder("root".to_string()), 2);
        assert_eq!(in_folder(format!("folder:{}", uuid(1))), 120);
        assert_eq!(in_folder(format!("folder:{}", uuid(2))), 1);
        assert_eq!(in_folder(format!("folder:{}", uuid(3))), 1);
        assert_eq!(count(&store, View::Playlists, &Filters::default(), Order::Title), 124);
        let mut folders = store.folders().unwrap();
        folders.sort();
        let expected: Vec<(String, String)> =
            (1..=3).map(|n| (format!("folder:{}", uuid(n)), format!("Folder {n}"))).collect();
        assert_eq!(folders, expected);
    }

    #[test]
    fn another_publish_during_a_sync_starts_it_over() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        step_until(&remote, &store, &mut progress, NOW, |_, progress| progress.work.is_some());
        // Another writer publishes a generation of its own meanwhile.
        let other = store.begin().unwrap();
        store.publish(other, NOW).unwrap();

        let reports = sync(&remote, &store, &mut progress, NOW);
        assert!(reports.iter().all(|report| report.error.is_none()), "{reports:?}");
        assert_eq!(marks_read(&remote.calls()), 10, "the sync checks again from the start");
        let status = store.status().unwrap();
        assert_eq!(status.generation, other + 1);
        assert_eq!(status.items, LIBRARY_ROWS);
    }

    #[test]
    fn a_dropped_generation_starts_over_without_an_error() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        step_until(&remote, &store, &mut progress, NOW, |_, progress| progress.work.is_some());
        // Another begin drops the generation this sync was building.
        let stray = store.begin().unwrap();

        let reports = sync(&remote, &store, &mut progress, NOW);
        assert!(reports.iter().all(|report| report.error.is_none()), "{reports:?}");
        assert_eq!(marks_read(&remote.calls()), 10, "the sync checks again from the start");
        let status = store.status().unwrap();
        assert_eq!(status.generation, stray + 1);
        assert_eq!(status.items, LIBRARY_ROWS);
    }

    #[test]
    fn a_source_marked_dirty_during_a_sync_is_fetched_again_after_it_publishes() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        step_until(&remote, &store, &mut progress, NOW, |_, progress| progress.work.is_some());
        progress.dirty(Source::Albums);

        let published = step_until(&remote, &store, &mut progress, NOW, |_, _| generation(&store) == 1);
        assert!(published.updating, "the dirty source keeps the copy updating");
        let before = remote.calls().len();
        let reports = sync(&remote, &store, &mut progress, NOW);
        assert!(reports.iter().all(|report| report.error.is_none()));
        let calls = calls_since(&remote, before);
        assert_eq!(marks_read(&calls), 5, "the next round checks again");
        assert_eq!(times(&calls, "favorites:albums:0"), 1, "and downloads the dirty source");
        assert_eq!(generation(&store), 2);
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS);
        assert!(!reports.last().unwrap().updating);
    }

    #[test]
    fn a_failed_round_waits_and_keeps_its_error_until_a_round_succeeds() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        remote.fail("favorites:artists", failure(403, "This account cannot access this content."));
        let mut progress = Progress::default();
        let failed = step_until(&remote, &store, &mut progress, NOW, |report, _| report.error.is_some());
        assert_eq!(failed.error.as_deref(), Some("This account cannot access this content."));
        assert!(!failed.updating, "a failed round does not keep the host asking");
        assert_eq!(failed.retry_after_ms, Some(ERROR_RETRY_SECONDS as u64 * 1000));
        assert!(!failed.offline);
        assert!(progress.work.is_none());
        assert_eq!(generation(&store), 0);

        let before = remote.calls().len();
        let waiting = step(&remote, &store, &mut progress, NOW + ERROR_RETRY_SECONDS - 1);
        assert_eq!(remote.calls().len(), before, "a failed round is not tried again at once");
        assert_eq!(waiting.error, failed.error, "the error stays while the round waits");
        assert!(!waiting.updating);

        let reports = sync(&remote, &store, &mut progress, NOW + ERROR_RETRY_SECONDS);
        assert!(reports.len() > 1);
        assert_eq!(reports[0].error, failed.error, "a request that succeeds does not clear the error");
        assert!(reports.last().unwrap().error.is_none(), "the round that publishes does");
        assert_eq!(generation(&store), 2, "the dropped generation is not reused");
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS);
    }

    #[test]
    fn a_source_over_the_limit_fails_at_its_mark_without_downloading() {
        let (_folder, store) = open();
        let huge = Huge { remote: FakeRemote::new(library()), in_mark: true };
        let mut progress = Progress::default();
        let report = advance(&huge, &store, &mut progress, USER, NOW, false);
        assert_eq!(report.error.as_deref(), Some(TOO_LARGE));
        assert!(!report.updating);
        assert_eq!(huge.remote.calls(), ["mark:albums"], "nothing is downloaded");
        assert_eq!(generation(&store), 0);

        let again = advance(&huge, &store, &mut progress, USER, NOW + 1, false);
        assert_eq!(huge.remote.calls().len(), 1, "nothing is asked while the failure waits");
        assert_eq!(again.error.as_deref(), Some(TOO_LARGE));
    }

    #[test]
    fn a_page_over_the_limit_is_refused() {
        let (_folder, store) = open();
        let huge = Huge { remote: FakeRemote::new(library()), in_mark: false };
        let mut progress = Progress::default();
        let report = advance(&huge, &store, &mut progress, USER, NOW, false);
        assert_eq!(report.error.as_deref(), Some(TOO_LARGE));
        assert!(!report.updating);
        assert_eq!(generation(&store), 0);
    }

    #[test]
    fn a_server_error_waits_and_resumes_at_the_same_page() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        remote.fail("favorites:tracks:500", failure(503, "Tidal could not complete the request."));
        let mut progress = Progress::default();
        let report = step_until(&remote, &store, &mut progress, NOW, |report, _| report.retry_after_ms.is_some());
        assert_eq!(report.retry_after_ms, Some(SERVER_RETRY_SECONDS as u64 * 1000));
        assert!(report.updating);
        assert!(report.error.is_none(), "a server error is not an error of the copy");
        assert!(!report.offline);
        assert!(progress.work.is_some(), "the generation is kept");

        let before = remote.calls().len();
        step(&remote, &store, &mut progress, NOW + SERVER_RETRY_SECONDS - 1);
        assert_eq!(remote.calls().len(), before, "nothing is asked before the wait ends");

        let reports = sync(&remote, &store, &mut progress, NOW + SERVER_RETRY_SECONDS);
        assert_eq!(calls_since(&remote, before).first().map(String::as_str), Some("favorites:tracks:500"));
        let calls = remote.calls();
        assert_eq!(times(&calls, "favorites:tracks:500"), 2, "the failed page is read once more");
        for page in ["favorites:albums:0", "favorites:artists:0", "favorites:tracks:0"] {
            assert_eq!(times(&calls, page), 1, "{page} is not downloaded again");
        }
        assert_eq!(marks_read(&calls), 5);
        assert!(reports.iter().all(|report| report.error.is_none()));
        assert_eq!(generation(&store), 1, "one generation, published once");
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS);
        assert_eq!(reports.last().unwrap().loaded, LIBRARY_ROWS, "no row lost or counted twice");
    }

    #[test]
    fn an_answer_that_cannot_be_read_is_an_error_not_offline() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        remote.fail("favorites:albums", Failure::new("Tidal returned an unreadable response."));
        let mut progress = Progress::default();
        let report = step_until(&remote, &store, &mut progress, NOW, |report, _| report.error.is_some());
        assert!(!report.offline);
        assert_eq!(report.error.as_deref(), Some("Tidal returned an unreadable response."));
        assert_eq!(report.retry_after_ms, Some(ERROR_RETRY_SECONDS as u64 * 1000));
        assert!(progress.work.is_none(), "the generation is dropped");

        assert!(unreached(&unreachable()));
        assert!(unreached(&Failure::new("The optional request ran out of time.").outcome("timeout")));
        assert!(!unreached(&Failure::new("Tidal returned an unexpected redirect.")));
        assert!(!unreached(&Failure::new("The optional request needs a current account.").outcome("no token")));
    }

    #[test]
    fn a_failure_with_a_status_is_not_offline() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        remote.fail("mark:albums", unreachable());
        let mut progress = Progress::default();
        let unreached_report = step(&remote, &store, &mut progress, NOW);
        assert!(unreached_report.offline);
        assert_eq!(unreached_report.retry_after_ms, Some(OFFLINE_RETRY_SECONDS as u64 * 1000));

        remote.fail("mark:albums", limited(1000));
        let limited_report = step(&remote, &store, &mut progress, NOW + OFFLINE_RETRY_SECONDS);
        assert!(!limited_report.offline, "Tidal answered");
        assert_eq!(limited_report.retry_after_ms, Some(1000));
    }

    #[test]
    fn a_folder_walk_interrupted_mid_folder_resumes_at_its_page() {
        for (name, interruption) in [("limited", limited(1000)), ("unreached", unreachable())] {
            let (_folder, store) = open();
            let remote = FakeRemote::new(nested_folders());
            let failing = format!("folder:{}:50", uuid(1));
            remote.fail(&failing, interruption);
            let mut progress = Progress::default();
            let report = step_until(&remote, &store, &mut progress, NOW, |report, _| report.retry_after_ms.is_some());
            assert!(report.updating && report.error.is_none(), "{name}");

            let reports = sync(&remote, &store, &mut progress, NOW + 2);
            assert!(reports.iter().all(|report| report.error.is_none()), "{name}");
            let calls = remote.calls();
            assert_eq!(times(&calls, &failing), 2, "{name}: the failed page is read once more");
            let once = [format!("folder:{ROOT}:0"), format!("folder:{}:0", uuid(1)), format!("folder:{}:100", uuid(1)),
                format!("folder:{}:0", uuid(2)), format!("folder:{}:0", uuid(3))];
            for page in &once {
                assert_eq!(times(&calls, page), 1, "{name}: {page} is read once");
            }
            assert_eq!(calls.iter().filter(|call| call.starts_with("folder:")).count(), 7, "{name}");
            assert_eq!(count(&store, View::Playlists, &Filters::default(), Order::Title), 124, "{name}");
            assert_eq!(store.folders().unwrap().len(), 3, "{name}");
            assert_eq!(generation(&store), 1, "{name}");
        }
    }

    #[test]
    fn an_artist_the_store_will_not_record_is_skipped() {
        let (_folder, store) = open();
        let long = "a".repeat(70);
        let mut fake = Fake {
            artists: vec![json!({"created": ADDED, "item": {"id": long.clone(), "name": "Long", "picture": null}}), artist(0, false)],
            modified: "m".to_string(),
            ..Fake::default()
        };
        fake.covers.insert("2000".to_string(), Some(COVER.to_string()));
        let remote = FakeRemote::new(fake);
        let mut progress = Progress::default();
        let mut reports = sync(&remote, &store, &mut progress, NOW);
        reports.push(step(&remote, &store, &mut progress, NOW));
        reports.extend(sync(&remote, &store, &mut progress, NOW + FRESH_SECONDS));
        assert!(reports.iter().all(|report| report.error.is_none()), "{reports:?}");
        let calls = remote.calls();
        assert_eq!(times(&calls, &format!("cover:{long}")), 1, "asked once, then left out");
        assert_eq!(times(&calls, "cover:2000"), 1);
        assert_eq!(store.artwork("2000").unwrap().and_then(|artwork| artwork.image).as_deref(), Some(COVER));
    }
}
