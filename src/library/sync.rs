//! The sync that fills the local copy of the collection, one bounded step per
//! host request. There is no background thread: each page the host asks for
//! runs `advance` once, and while the copy is updating the host asks again.
//!
//! A step first checks each source with one cheap read (its total and newest
//! entry). When nothing changed it only records the check. Otherwise it
//! starts a new generation, copies the unchanged sources from the published
//! one, downloads the changed ones page by page across steps, and publishes
//! once every source is in, with the marks it was built from. Each step
//! starts at most `MAX_REQUESTS_PER_STEP` requests, and none after
//! `STEP_BUDGET`; its first request checks the account's token first.
//!
//! **Failures.** `classify` is the only code that reads a failure; one policy
//! decides what each class does. A step ends at its first failure.
//! - Limited, Server, Unreached, Late and Account hold the round: everything
//!   read so far stays, and the failed request is the first one asked after
//!   the wait. Nothing is asked during a wait.
//! - Refused, Broken and Limit fail one source: it keeps the rows the
//!   published copy has for it (none on a first sync) and loses its mark,
//!   the rest of the round publishes (a round whose every changed source
//!   failed publishes nothing and only records the check), and the source
//!   is fetched again in the next round, after a wait. A refresh or a change
//!   of the user's own (`Progress::dirty`) ends any wait but a limit.
//! - Local (the copy could not be read or written) drops the round being
//!   built, never the published copy; Moved (the generation was dropped or
//!   another was published) checks again at once, three times in a row at most.
//! - Artist pictures have their own waits and never hold a round, except a
//!   limited answer, which every request waits for.
//!
//! **Locking.** `Store::begin` drops any generation another caller is
//! building, and `Store::open` marks one as failed. So there is one `Store`
//! per account and one sync at a time: the caller holds its `Progress` under
//! its own lock (a `Mutex<Progress>` around each `advance`) and never runs two
//! steps for one account at once.

use crate::client::Client;
use crate::folders::{folder_id, PATH as FOLDERS_PATH};
use crate::images::{image_url, ImageUse};
use crate::items::{ident, unbox};
use crate::json::{at, first, int_at, list_at, sha256_hex, text};
use crate::library::rows::{row, Row, Source};
use crate::library::store::{Mark, Store, INTERRUPTED};
use crate::state::{Failure, Result};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// No new request starts after this much time in one step.
pub const STEP_BUDGET: Duration = Duration::from_secs(2);
/// Each request may take this long, wherever in the step it starts.
pub const NETWORK_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_REQUESTS_PER_STEP: usize = 8;
/// Picture lookups a step may make when the user opened the page: the
/// lookups never hold up a page the user waits for.
pub const OPEN_PICTURE_REQUESTS: usize = 2;
/// A copy checked this recently, in seconds, is current.
pub const FRESH_SECONDS: i64 = 300;
/// The playlists are walked again once their last walk is older than this,
/// in seconds, even when their mark did not move: the mark only sees the
/// collection, not a change inside a playlist (its title, picture or tracks).
pub const PLAYLISTS_REWALK: i64 = 3600;
/// A Refresh downloads every source again once the copy holds a source
/// downloaded this long ago, in seconds.
pub const REFETCH_SECONDS: i64 = 86_400;
/// Favorites per request. The offset always moves by what came back.
pub const SYNC_PAGE: i64 = 500;
/// Entries per request of the folder walk, like `folders::collection`.
pub const FOLDER_PAGE: i64 = 50;
/// Saved mixes per request, as Tidal's own clients ask for them; the mark
/// reads one such page too.
pub const MIXES_PAGE: i64 = 50;
pub const MAX_FOLDERS: usize = 1000;
pub const MAX_SOURCE_ROWS: i64 = 100_000;
/// Artists whose missing picture a step may look up.
pub const ARTWORK_PER_STEP: usize = 20;
/// An artist Tidal says has no picture is looked up again after a week.
pub const ARTWORK_RETRY_SECONDS: i64 = 604_800;
/// An artist whose lookup failed on Tidal's side is left out this long.
pub const ARTWORK_SKIP_SECONDS: i64 = 600;
/// The first wait after a limited answer that does not say how long; each
/// one in a row doubles it, up to `LIMITED_CAP_SECONDS`.
pub const DEFAULT_RETRY_SECONDS: i64 = 2;
pub const LIMITED_CAP_SECONDS: i64 = 300;
/// The longest wait a limited answer may ask for.
pub const MAX_RETRY_SECONDS: i64 = 3600;
/// The first wait when Tidal could not be reached, doubling up to a minute.
pub const OFFLINE_RETRY_SECONDS: i64 = 2;
pub const OFFLINE_CAP_SECONDS: i64 = 60;
/// The first wait after a server error (5xx, 408), doubling up to five minutes.
pub const SERVER_RETRY_SECONDS: i64 = 10;
pub const SERVER_CAP_SECONDS: i64 = 300;
/// The first wait after a round that failed a source or was dropped,
/// doubling up to five minutes until a round succeeds.
pub const ERROR_RETRY_SECONDS: i64 = 10;
pub const ERROR_CAP_SECONDS: i64 = 300;
/// The wait after a request that never left: the session was busy, or the
/// step's time had run out.
pub const LATE_RETRY_SECONDS: i64 = 2;
/// The wait after the account was refused.
pub const ACCOUNT_RETRY_SECONDS: i64 = 30;
/// A sync with no copy yet that is held this long by Tidal says why.
pub const BLOCKED_SECONDS: i64 = 30;
/// The restart that drops the round instead of checking again.
const MAX_RESTARTS: u32 = 3;

const TOO_LARGE: &str = "This collection is too large to load at once.";
const TOO_MANY_FOLDERS: &str = "The folder collection exceeds the current limit.";
/// A favorites list that does not say how long it is.
const INCOMPLETE: &str = "Tidal returned an incomplete list.";
const SIGN_IN_AGAIN: &str = "Sign in to Tidal again.";
const NOT_SAVED: &str = "The library copy could not be saved.";
const BLOCKED_LIMITED: &str = "Tidal is limiting requests. The library will load as soon as Tidal allows it.";
const BLOCKED_SERVER: &str = "Tidal is not answering. The library will load when it answers again.";
const BLOCKED_UNREACHED: &str = "Tidal could not be reached. The library will load when the connection is back.";

// What client.rs fails with. Only `classify` compares them.
const UNREACHED_MESSAGE: &str = "Tidal could not be reached. Try again.";
const ACCOUNT_NOT_SAVED: &str = "The account could not be saved.";
const SIGN_IN_CANCELLED: &str = "This sign-in attempt was cancelled.";
const NO_ACCESS_TOKEN: &str = "The sign-in response did not contain an access token.";
/// The JSON-RPC code of a refused account (401, or no session).
const ACCOUNT_CODE: i64 = -32001;

const ROOT: &str = "root";
/// The saved mixes and radios, on v2.
const MIXES_PATH: &str = "favorites/mixes";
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
    /// Makes sure the account's token is current, refreshing it when it is
    /// about to expire. A step asks it once, right before its first request.
    fn ready(&self) -> Result<()>;
    /// A page of favorites, newest first: `kind` is "albums", "artists" or "tracks".
    fn favorites(&self, kind: &str, offset: i64, limit: i64, deadline: Instant) -> Result<SourcePage>;
    /// A page of one playlist folder, by name: `folder` is "root" or a folder uuid.
    fn folder(&self, folder: &str, offset: i64, limit: i64, deadline: Instant) -> Result<SourcePage>;
    /// A page of saved mixes and radios, newest first: `cursor` is the
    /// `next` of the page before, and `None` asks for the first page.
    fn mixes(&self, cursor: Option<&str>, deadline: Instant) -> Result<SourcePage>;
    /// The total and the newest id of a source, from a one-entry read. A
    /// favorites list that does not say its total answers -1. The saved
    /// mixes answer a count and a fingerprint of their first page instead.
    fn mark(&self, source: Source, deadline: Instant) -> Result<(i64, String)>;
    /// The cover of an artist's first album, as a picture for the artist.
    fn artist_cover(&self, artist: &str, deadline: Instant) -> Result<Option<String>>;
}

/// The Tidal API with the signed-in account's token. Plain requests that
/// never refresh the token and never go through the page cache; each one
/// fails unless the session still belongs to `user`. `ready` is the one
/// place the token is refreshed.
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

/// The query of a read of the saved mixes, newest first. The listing pages
/// by cursor: the first page sends none, each later one the cursor the page
/// before it gave.
fn mixes_params(cursor: Option<&str>, limit: i64) -> Value {
    let mut params = json!({"limit": limit, "order": "DATE", "orderDirection": "DESC"});
    if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
        params["cursor"] = json!(cursor);
    }
    params
}

/// The mark of the saved mixes, from their first page. The listing says no
/// total, so the count is what came back, and the newest is a fingerprint of
/// each mix on the page: its id, when it was saved and when Tidal last
/// updated it, sorted, so the order Tidal lists them in does not move it. A
/// mix saved or removed among the first page, saved again, or refreshed by
/// Tidal (with new picture links) moves the mark.
fn mixes_mark(page: &Value) -> (i64, String) {
    let items = list_at(page, "items");
    if items.is_empty() {
        return (0, String::new());
    }
    let mut entries: Vec<(String, String, String)> = items
        .iter()
        .map(unbox)
        .map(|mix| (ident(mix), text(at(mix, "dateAdded")), text(at(mix, "updated"))))
        .collect();
    entries.sort();
    let entries: Vec<Value> = entries.into_iter().map(|(id, added, updated)| json!([id, added, updated])).collect();
    let fingerprint = sha256_hex(&Value::Array(entries).to_string())[..24].to_string();
    (items.len() as i64, fingerprint)
}

impl Remote for TidalRemote {
    fn ready(&self) -> Result<()> {
        self.client.token().map(drop)
    }

    fn favorites(&self, kind: &str, offset: i64, limit: i64, deadline: Instant) -> Result<SourcePage> {
        let params = json!({"limit": limit, "offset": offset, "order": "DATE", "orderDirection": "DESC"});
        Ok(listing(&self.get(&self.favorites_path(kind)?, &params, false, deadline)?))
    }

    fn folder(&self, folder: &str, offset: i64, limit: i64, deadline: Instant) -> Result<SourcePage> {
        let folder = folder_id(&Value::String(folder.to_string()))?;
        let params = json!({"folderId": folder, "limit": limit, "offset": offset, "order": "NAME"});
        Ok(listing(&self.get(FOLDERS_PATH, &params, true, deadline)?))
    }

    fn mixes(&self, cursor: Option<&str>, deadline: Instant) -> Result<SourcePage> {
        Ok(listing(&self.get(MIXES_PATH, &mixes_params(cursor, MIXES_PAGE), true, deadline)?))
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
            Source::Mixes => Ok(mixes_mark(&self.get(MIXES_PATH, &mixes_params(None, MIXES_PAGE), true, deadline)?)),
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

/// Where a failure came from: the same failure means different things in each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    /// A request of a round: a mark, a page, the root folder.
    Request,
    /// A page of a playlist folder below the root.
    Subfolder,
    /// An artist's picture.
    Picture,
    /// The token check before a step's first request.
    Token,
    /// The local copy.
    Store,
}

/// What a failure means to the sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    /// The generation being built was dropped, or another one was published.
    Moved,
    /// The local copy could not be read or written.
    Local,
    /// A source larger than a copy keeps; raised by the sync.
    Limit,
    /// Tidal limits requests (429).
    Limited,
    /// Tidal failed on its side (5xx, 408).
    Server,
    /// The account must sign in again.
    Account,
    /// Tidal refused the request (any other 4xx).
    Refused,
    /// A folder below the root that is gone: it lists nothing.
    Gone,
    /// No answer came back.
    Unreached,
    /// The request never left: the session was busy or its time had run out.
    Late,
    /// Something came back that cannot be used.
    Broken,
}

/// Whether the failed request reached Tidal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Contact {
    Answered,
    Unreached,
    /// Nothing was asked, or nothing about the connection is known.
    Unasked,
}

/// A failure as the sync reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Verdict {
    pub(crate) class: Class,
    pub(crate) contact: Contact,
    /// The wait a limited answer asked for, in whole seconds from 1 to 3,600.
    pub(crate) pause: Option<i64>,
    /// The English text the user reads when this failure is shown.
    pub(crate) text: String,
}

impl Verdict {
    fn new(class: Class, contact: Contact, text: &str) -> Verdict {
        Verdict { class, contact, pause: None, text: text.to_string() }
    }
}

/// The one reader of a failure's status, code, outcome, data and message.
/// First match wins.
pub(crate) fn classify(failure: &Failure, phase: Phase) -> Verdict {
    let message = failure.message.as_str();
    if phase == Phase::Store {
        return if message == INTERRUPTED {
            Verdict::new(Class::Moved, Contact::Unasked, INTERRUPTED)
        } else {
            Verdict::new(Class::Local, Contact::Unasked, NOT_SAVED)
        };
    }
    if phase == Phase::Token && message == ACCOUNT_NOT_SAVED {
        return Verdict::new(Class::Local, Contact::Unasked, NOT_SAVED);
    }
    match failure.status {
        Some(429) => Verdict { pause: pause_seconds(failure), ..Verdict::new(Class::Limited, Contact::Answered, message) },
        Some(status) if status >= 500 || status == 408 => Verdict::new(Class::Server, Contact::Answered, message),
        // A 401 anywhere, no session, or a token that is not this account's
        // or has expired. The user reads what to do, never the developer text.
        status if failure.code == ACCOUNT_CODE || failure.outcome == Some("no token") => {
            let contact = if status.is_some() { Contact::Answered } else { Contact::Unasked };
            Verdict::new(Class::Account, contact, SIGN_IN_AGAIN)
        }
        // A refresh token Tidal no longer takes answers 400 or another 4xx.
        Some(400..=499) if phase == Phase::Token => Verdict::new(Class::Account, Contact::Answered, SIGN_IN_AGAIN),
        // A folder deleted while the walk ran.
        Some(404) if phase == Phase::Subfolder => Verdict::new(Class::Gone, Contact::Answered, message),
        Some(400..=499) => Verdict::new(Class::Refused, Contact::Answered, message),
        Some(_) => Verdict::new(Class::Broken, Contact::Answered, message),
        None if phase == Phase::Token && (message == SIGN_IN_CANCELLED || message == NO_ACCESS_TOKEN) => {
            Verdict::new(Class::Account, Contact::Answered, SIGN_IN_AGAIN)
        }
        None if message == UNREACHED_MESSAGE => Verdict::new(Class::Unreached, Contact::Unreached, message),
        // The session lock or the deadline ran out before anything was sent.
        None if failure.outcome == Some("timeout") => Verdict::new(Class::Late, Contact::Unasked, message),
        None => Verdict::new(Class::Broken, Contact::Answered, message),
    }
}

/// The wait a limited answer asks for, in whole seconds from 1 to 3,600.
fn pause_seconds(failure: &Failure) -> Option<i64> {
    failure
        .data
        .as_ref()
        .and_then(|data| at(data, "retry_after_ms").as_f64())
        .filter(|ms| ms.is_finite() && *ms > 0.0)
        .map(|ms| ((ms / 1000.0).ceil() as i64).clamp(1, MAX_RETRY_SECONDS))
}

/// `first` doubled `times` times, at most `cap`.
fn doubled(first: i64, cap: i64, times: u32) -> i64 {
    (first << times.min(20)).min(cap)
}

/// No request starts before `end`, in seconds. `length` is how long the wait
/// was; `class` what started it; `firm` when a refresh may end it.
#[derive(Clone, Copy, Debug)]
struct Wait {
    end: i64,
    length: i64,
    class: Class,
    /// Until when no refresh or change of the user's own ends the wait: the
    /// end of a limit Tidal set, which every request waits for.
    firm: i64,
}

impl Wait {
    fn starting(at: i64, length: i64, class: Class) -> Wait {
        let firm = if class == Class::Limited { at + length } else { at };
        Wait { end: at + length, length, class, firm }
    }

    /// Whether the wait still runs at `now`. A clock moved back never makes
    /// it longer than its length from `now`.
    fn running(&mut self, now: i64) -> bool {
        let over = self.end - now - self.length;
        if over > 0 {
            self.end -= over;
            self.firm -= over;
        }
        self.end > now
    }
}

/// How long an error stays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// A round failed a source or was dropped: until a round publishes or
    /// finds nothing changed.
    Ended,
    /// The round waits for the account or its token: until the next answer.
    Waiting,
}

/// The marks being read before a generation starts.
struct Check {
    /// The sources marked dirty when the check started.
    dirty: BTreeSet<Source>,
    /// A refresh started this round.
    forced: bool,
    /// Each source's marks, in `Source::ALL` order; `None` for one that failed.
    marks: Vec<(Source, Option<(i64, String)>)>,
    /// The last source failure of the round, to report when it ends.
    failure: Option<(Class, String)>,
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
    /// The published generation unchanged and failed sources are copied from.
    from: i64,
    /// The marks of the sources whose marks were read, recorded with the publish.
    marks: Vec<(Source, i64, String)>,
    changed: Vec<Source>,
    /// Sources that failed this round: they keep their previous rows and lose their marks.
    failed: BTreeSet<Source>,
    failure: Option<(Class, String)>,
    dirty: BTreeSet<Source>,
    forced: bool,
    /// Index into `Source::ALL` of the source being filled.
    source: usize,
    offset: i64,
    /// Entries of the current source read so far.
    rows: i64,
    walk: Option<Walk>,
    cursor: Option<String>,
    /// Every cursor the mixes listing has given so far: one given again
    /// would list the same pages forever.
    cursors: HashSet<String>,
    /// The favorites page at `offset` is the one asked past an empty page
    /// that came before the list's total.
    probing: bool,
}

impl Work {
    fn next_source(&mut self) {
        self.source += 1;
        self.offset = 0;
        self.rows = 0;
        self.walk = None;
        self.cursor = None;
        self.cursors.clear();
        self.probing = false;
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
    /// The wait every request of a round (and every picture) respects.
    wait: Option<Wait>,
    /// A change of the user's own arrived since the last step.
    nudged: bool,
    /// Limited (without a wait of its own), Server and Unreached failures
    /// since the last answer: the index of their doubling waits.
    transient_streak: u32,
    /// Since when, in seconds, and by what class the sync has had no answer.
    blocked: Option<(i64, Class)>,
    /// Rounds in a row that failed a source or were dropped.
    round_failures: u32,
    /// Restarts since the last round that published or touched.
    restarts: u32,
    error: Option<(Kind, String)>,
    /// The last request that failed got no answer at all.
    offline: bool,
    /// Rows in the generation being built, or in the published one.
    loaded: u64,
    /// The published generation and its rows, as of the last step.
    published: (i64, u64),
    /// No artist needed a picture at the last look; none is looked up before this time.
    artwork_rest: Option<i64>,
    artwork_wait: Option<Wait>,
    /// Picture failures since the last picture answer.
    artwork_streak: u32,
    /// Artists left out of picture lookups: until a time, or until `reset`.
    artwork_skipped: HashMap<String, Option<i64>>,
}

/// What one step left: whether the copy is still updating, how many rows the
/// generation in progress has (or the published one), how long until the
/// next request may start, the error to show, and whether Tidal could not be
/// reached. `error` is the English text; the caller translates it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StepReport {
    pub updating: bool,
    pub loaded: u64,
    pub retry_after_ms: Option<u64>,
    pub error: Option<String>,
    pub offline: bool,
}

impl Progress {
    /// Marks a source the user's own action changed: the next check
    /// downloads it even if its marks did not move, and the next step ends
    /// any wait but a limit, as a refresh does (without its full download).
    /// During a sync it stays marked for the round after it.
    pub fn dirty(&mut self, source: Source) {
        self.dirty_sources.insert(source);
        self.nudged = true;
    }

    /// Forgets everything, as for another account. A generation left
    /// building is dropped by the next `Store::begin`.
    pub fn reset(&mut self) {
        *self = Progress::default();
    }

    fn start_check(&mut self) {
        let forced = std::mem::take(&mut self.again);
        self.check =
            Some(Check { dirty: std::mem::take(&mut self.dirty_sources), forced, marks: Vec::new(), failure: None });
    }

    /// The token check passed. An error that waits came from the account or
    /// its token (`hold` sets no other), so it no longer stands; the request
    /// that follows sets it again if Tidal still refuses the account.
    fn token_ready(&mut self) {
        if matches!(self.error, Some((Kind::Waiting, _))) {
            self.error = None;
        }
    }

    /// A request got a 2xx answer.
    fn answered(&mut self) {
        self.offline = false;
        self.transient_streak = 0;
        self.blocked = None;
        if matches!(self.error, Some((Kind::Waiting, _))) {
            self.error = None;
        }
    }

    /// What a failed request says about the connection.
    fn contact(&mut self, contact: Contact) {
        match contact {
            Contact::Answered => self.offline = false,
            Contact::Unreached => self.offline = true,
            Contact::Unasked => {}
        }
    }

    /// The next wait of the doubling waits that one answer resets.
    fn transient(&mut self, first: i64, cap: i64) -> i64 {
        let length = doubled(first, cap, self.transient_streak);
        self.transient_streak += 1;
        length
    }

    /// The next wait after a round that failed: it grows until a round succeeds.
    fn round_length(&mut self) -> i64 {
        let length = doubled(ERROR_RETRY_SECONDS, ERROR_CAP_SECONDS, self.round_failures);
        self.round_failures += 1;
        length
    }

    /// Puts back what made the round under way due: its dirty sources, and
    /// the refresh if one started it. The sources whose marks moved need
    /// nothing: their stored marks did not move, so the next check finds them.
    fn put_back(&mut self) {
        if let Some(work) = self.work.take() {
            self.dirty_sources.extend(work.dirty);
            self.again |= work.forced;
        }
        if let Some(check) = self.check.take() {
            self.dirty_sources.extend(check.dirty);
            self.again |= check.forced;
        }
    }

    /// A round published or found nothing changed. A source that failed in
    /// it is fetched again in the next round, after the round's wait.
    fn round_ended(&mut self, failure: Option<(Class, String)>, failed: BTreeSet<Source>, at: i64) {
        self.restarts = 0;
        match failure {
            None => {
                self.round_failures = 0;
                self.error = None;
            }
            Some((class, text)) => {
                self.dirty_sources.extend(failed);
                self.error = Some((Kind::Ended, text));
                let length = self.round_length();
                self.wait = Some(Wait::starting(at, length, class));
            }
        }
    }

    /// Drops the round under way, never the published copy; what made it due
    /// comes back after the round's wait.
    fn discard(&mut self, store: &Store, text: String, at: i64) {
        if self.work.is_some() {
            // The next begin drops it as well; this only frees the space sooner.
            let _ = store.discard_building();
        }
        self.put_back();
        self.error = Some((Kind::Ended, text));
        let length = self.round_length();
        self.wait = Some(Wait::starting(at, length, Class::Local));
    }

    /// The generation being built is gone or out of date: check again from
    /// the start, unless that keeps happening.
    fn restart(&mut self, store: &Store, at: i64) {
        self.restarts += 1;
        if self.restarts >= MAX_RESTARTS {
            return self.discard(store, INTERRUPTED.to_string(), at);
        }
        self.put_back();
        self.start_check();
    }

    /// Holds what was under way until the wait the class calls for ends.
    fn hold(&mut self, verdict: Verdict, at: i64) {
        let class = verdict.class;
        let length = match class {
            Class::Limited => match verdict.pause {
                Some(seconds) => seconds,
                None => self.transient(DEFAULT_RETRY_SECONDS, LIMITED_CAP_SECONDS),
            },
            Class::Server => self.transient(SERVER_RETRY_SECONDS, SERVER_CAP_SECONDS),
            Class::Unreached => self.transient(OFFLINE_RETRY_SECONDS, OFFLINE_CAP_SECONDS),
            Class::Late => LATE_RETRY_SECONDS,
            Class::Account => ACCOUNT_RETRY_SECONDS,
            // A token that cannot be had for another reason (or anything
            // unexpected here): the round's own doubling wait.
            _ => self.round_length(),
        };
        match class {
            Class::Limited | Class::Server | Class::Unreached | Class::Late => {
                let since = self.blocked.map_or(at, |(since, _)| since);
                self.blocked = Some((since, class));
            }
            Class::Account => self.error = Some((Kind::Waiting, verdict.text)),
            // With a copy the round waits without a word.
            _ if self.published.0 == 0 => self.error = Some((Kind::Waiting, verdict.text)),
            _ => {}
        }
        let wait = Wait::starting(at, length, class);
        self.wait = Some(match self.wait {
            // A limited picture after a round that ended with a longer wait
            // in this step: the round's wait stays, firm until the limit ends.
            Some(round) if class == Class::Limited && round.end > wait.end => Wait { firm: wait.end, ..round },
            _ => wait,
        });
    }

    fn report(&self, now: i64) -> StepReport {
        let held = self.check.is_some() || self.work.is_some();
        let owed = self.again || !self.dirty_sources.is_empty();
        // After a failed round the host stops asking by itself; the next
        // page request after the wait starts the round that is owed.
        let ended = matches!(self.error, Some((Kind::Ended, _)));
        let wait = self.wait.filter(|wait| wait.end > now);
        StepReport {
            updating: held || (owed && !ended),
            loaded: self.loaded,
            retry_after_ms: wait.map(|wait| (wait.end - now) as u64 * 1000),
            error: self.error.as_ref().map(|(_, text)| text.clone()).or_else(|| self.blocked_text(now)),
            offline: self.offline
                && (held || owed || wait.is_some_and(|wait| wait.class == Class::Unreached)),
        }
    }

    /// Why a sync with no copy yet gets nowhere, once Tidal has held it for
    /// `BLOCKED_SECONDS`. The report that starts the hold never says it, so
    /// the host keeps the pace of that report.
    fn blocked_text(&self, now: i64) -> Option<String> {
        let (since, class) = self.blocked?;
        if self.published.0 != 0 || now - since < BLOCKED_SECONDS {
            return None;
        }
        let text = match class {
            Class::Limited => BLOCKED_LIMITED,
            Class::Server => BLOCKED_SERVER,
            _ => BLOCKED_UNREACHED,
        };
        Some(text.to_string())
    }
}

/// Why a step stopped before its end.
enum Halt {
    /// Out of requests or time, or a source failed: the round goes on at the
    /// next step.
    Spent,
    /// A failure the round cannot go past, and where it came from.
    Fault(Verdict, Phase),
}

/// A failure of the local copy.
fn store_fault(failure: Failure) -> Halt {
    Halt::Fault(classify(&failure, Phase::Store), Phase::Store)
}

/// Runs one step of the sync of `store`'s account. `user` is that account,
/// `store.user()`, the same one the remote was made for. `now` is in seconds
/// since the epoch; `force` asks for a check even when the copy is current,
/// and ends any wait but a limit, as a source marked dirty since the last
/// step does. The caller holds `progress` under its lock for the whole call
/// (module docs). `pictures` caps the artist picture lookups of the step:
/// `OPEN_PICTURE_REQUESTS` when the user opened the page,
/// `MAX_REQUESTS_PER_STEP` while the host asks again by itself.
pub fn advance(remote: &dyn Remote, store: &Store, progress: &mut Progress, user: &str, now: i64,
               force: bool, pictures: usize) -> StepReport {
    debug_assert_eq!(store.user(), user, "a sync step fills its own account's copy");
    if force {
        progress.again = true;
    }
    // A refresh or a change of the user's own ends a wait, past any limit in it.
    let ends = std::mem::take(&mut progress.nudged) || force;
    if let Some(wait) = progress.wait.as_mut() {
        if wait.running(now) && !(ends && now >= wait.firm) {
            return progress.report(now);
        }
    }
    progress.wait = None;
    let mut step =
        Step { remote, store, user, now, started: start(), requests: 0, ready: false, wrote: false, pictures };
    let result = step.run(progress);
    let at = step.failed_at();
    if let Err(Halt::Fault(verdict, phase)) = result {
        progress.contact(verdict.contact);
        let class = verdict.class;
        match class {
            Class::Moved => progress.restart(store, at),
            // A token that cannot be saved holds the round; the copy is fine.
            Class::Local if phase != Phase::Token => progress.discard(store, verdict.text, at),
            _ => progress.hold(verdict, at),
        }
    }
    match &progress.work {
        Some(work) => {
            if step.wrote {
                // Counted, not added up: rows a page repeats are one row.
                if let Ok(rows) = store.count(work.generation) {
                    progress.loaded = rows;
                }
            }
        }
        None if progress.check.is_none() => progress.loaded = progress.published.1,
        None => {}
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
    /// The token was checked in this step.
    ready: bool,
    /// The step wrote to the generation being built.
    wrote: bool,
    /// Picture lookups the step may still make.
    pictures: usize,
}

/// When a step starts. Tests run steps on a clock that only the fake
/// remote's slow answers move, so a slow machine changes no wait or budget.
fn start() -> Instant {
    #[cfg(test)]
    tests::CLOCK.with(|clock| clock.set(Duration::ZERO));
    Instant::now()
}

/// How long the step that started at `started` has run.
#[cfg(not(test))]
fn ran(started: Instant) -> Duration {
    started.elapsed()
}

#[cfg(test)]
fn ran(_started: Instant) -> Duration {
    tests::CLOCK.with(std::cell::Cell::get)
}

impl Step<'_> {
    fn can_request(&self) -> bool {
        self.requests < MAX_REQUESTS_PER_STEP && ran(self.started) < STEP_BUDGET
    }

    /// When a failure that arrives now happened, in whole seconds: a wait
    /// starts there, not when the step started.
    fn failed_at(&self) -> i64 {
        self.now + ran(self.started).as_secs() as i64
    }

    /// Counts a request about to start and gives its deadline. The step's
    /// first request checks the token first.
    fn request(&mut self, progress: &mut Progress) -> std::result::Result<Instant, Halt> {
        if !self.can_request() {
            return Err(Halt::Spent);
        }
        if !self.ready {
            self.ready = true;
            if let Err(failure) = self.remote.ready() {
                return Err(Halt::Fault(classify(&failure, Phase::Token), Phase::Token));
            }
            progress.token_ready();
            if !self.can_request() {
                return Err(Halt::Spent);
            }
        }
        self.requests += 1;
        Ok(Instant::now() + NETWORK_TIMEOUT)
    }

    fn run(&mut self, progress: &mut Progress) -> std::result::Result<(), Halt> {
        let status = self.store.status().map_err(store_fault)?;
        progress.published = (status.generation, status.items);
        if progress.check.is_none() && progress.work.is_none() && self.due(progress, status.checked_at) {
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
    fn due(&self, progress: &Progress, checked_at: i64) -> bool {
        progress.again
            || !progress.dirty_sources.is_empty()
            || progress.published.0 == 0
            || !(0..FRESH_SECONDS).contains(&(self.now - checked_at))
    }

    /// Reads the marks still missing, then starts the round.
    fn check(&mut self, progress: &mut Progress) -> std::result::Result<(), Halt> {
        loop {
            let read = progress.check.as_ref().expect(CHECKING).marks.len();
            let Some(&source) = Source::ALL.get(read) else { break };
            let deadline = self.request(progress)?;
            let favorites = matches!(source, Source::Albums | Source::Artists | Source::Tracks);
            let outcome = match self.remote.mark(source, deadline) {
                Ok((total, newest)) => {
                    progress.answered();
                    // A favorites list always says how long it is; one over
                    // the limit fails here, before anything is downloaded.
                    if favorites && total < 0 {
                        Err((Class::Broken, INCOMPLETE.to_string()))
                    } else if favorites && total > MAX_SOURCE_ROWS {
                        Err((Class::Limit, TOO_LARGE.to_string()))
                    } else {
                        Ok((total, newest))
                    }
                }
                Err(failure) => {
                    let verdict = classify(&failure, Phase::Request);
                    if !matches!(verdict.class, Class::Refused | Class::Broken) {
                        return Err(Halt::Fault(verdict, Phase::Request));
                    }
                    progress.contact(verdict.contact);
                    Err((verdict.class, verdict.text))
                }
            };
            let check = progress.check.as_mut().expect(CHECKING);
            match outcome {
                Ok(mark) => check.marks.push((source, Some(mark))),
                Err(failure) => {
                    check.marks.push((source, None));
                    check.failure = Some(failure);
                    return Err(Halt::Spent);
                }
            }
        }
        self.start_round(progress)
    }

    /// With every mark read: starts a generation for the sources whose marks
    /// moved or that are dirty, or records the check. A refresh of a copy
    /// holding a source downloaded `REFETCH_SECONDS` ago or more (or in the
    /// future) downloads them all. The playlists are walked again once their
    /// last walk is more than `PLAYLISTS_REWALK` old (or in the future).
    fn start_round(&mut self, progress: &mut Progress) -> std::result::Result<(), Halt> {
        let known = self.store.marks().map_err(store_fault)?;
        let generation = progress.published.0;
        let check = progress.check.as_ref().expect(CHECKING);
        let full = check.forced
            && generation != 0
            && self
                .store
                .downloaded_at()
                .map_err(store_fault)?
                .is_some_and(|at| !(0..REFETCH_SECONDS).contains(&(self.now - at)));
        let rewalk = generation != 0
            && self
                .store
                .downloaded_at_of(Source::Playlists)
                .map_err(store_fault)?
                .is_some_and(|at| !(0..=PLAYLISTS_REWALK).contains(&(self.now - at)));
        let failed: BTreeSet<Source> =
            check.marks.iter().filter(|(_, mark)| mark.is_none()).map(|(source, _)| *source).collect();
        let marks: Vec<(Source, i64, String)> = check
            .marks
            .iter()
            .filter_map(|(source, mark)| mark.as_ref().map(|(total, newest)| (*source, *total, newest.clone())))
            .collect();
        let changed: Vec<Source> = marks
            .iter()
            .filter(|(source, total, newest)| {
                generation == 0
                    || full
                    || (rewalk && *source == Source::Playlists)
                    || check.dirty.contains(source)
                    || !known.iter().any(|(stored, count, id)| stored == source && count == total && id == newest)
            })
            .map(|(source, _, _)| *source)
            .collect();
        if changed.is_empty() {
            self.store.touch(self.now).map_err(store_fault)?;
            let check = progress.check.take().expect(CHECKING);
            progress.round_ended(check.failure, failed, self.failed_at());
            return Ok(());
        }
        let begun = self.store.begin().map_err(store_fault)?;
        self.wrote = true;
        let check = progress.check.take().expect(CHECKING);
        progress.work = Some(Work {
            generation: begun,
            from: generation,
            marks,
            changed,
            failed,
            failure: check.failure,
            dirty: check.dirty,
            forced: check.forced,
            source: 0,
            offset: 0,
            rows: 0,
            walk: None,
            cursor: None,
            cursors: HashSet::new(),
            probing: false,
        });
        Ok(())
    }

    /// Fills the generation source by source, in `Source::ALL` order, and
    /// publishes it once every source is in.
    fn fetch(&mut self, progress: &mut Progress) -> std::result::Result<(), Halt> {
        // Unchanged sources are copied from the generation published when
        // this one began; another one published since means starting over.
        if progress.published.0 != progress.work.as_ref().expect(WORKING).from {
            return Err(Halt::Fault(Verdict::new(Class::Moved, Contact::Unasked, INTERRUPTED), Phase::Store));
        }
        loop {
            let work = progress.work.as_mut().expect(WORKING);
            let Some(&source) = Source::ALL.get(work.source) else {
                return self.publish(progress);
            };
            if !work.changed.contains(&source) {
                // Unchanged, or failed at its mark: the published rows stay.
                self.store.copy_source(work.from, work.generation, source).map_err(store_fault)?;
                self.wrote = true;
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

    /// The source being filled failed on its own: it keeps the rows the
    /// published copy has for it (none on a first sync), and the round goes
    /// on with the next source at the next step.
    fn fail_source(&mut self, progress: &mut Progress, class: Class, text: &str) -> std::result::Result<bool, Halt> {
        let work = progress.work.as_mut().expect(WORKING);
        let source = Source::ALL[work.source];
        self.store.copy_source(work.from, work.generation, source).map_err(store_fault)?;
        self.wrote = true;
        work.failed.insert(source);
        work.failure = Some((class, text.to_string()));
        work.next_source();
        Err(Halt::Spent)
    }

    /// A request of the source being filled failed. Tidal's refusal, or an
    /// answer that cannot be used, fails that source alone; anything else
    /// holds the round.
    fn source_failed(&mut self, progress: &mut Progress, verdict: Verdict, phase: Phase)
                     -> std::result::Result<bool, Halt> {
        let class = verdict.class;
        match class {
            Class::Refused | Class::Broken => {
                progress.contact(verdict.contact);
                self.fail_source(progress, class, &verdict.text)
            }
            _ => Err(Halt::Fault(verdict, phase)),
        }
    }

    /// One page of favorites. Returns whether the source is complete.
    fn favorites(&mut self, progress: &mut Progress, source: Source) -> std::result::Result<bool, Halt> {
        let offset = progress.work.as_ref().expect(WORKING).offset;
        let deadline = self.request(progress)?;
        let page = match self.remote.favorites(source.id(), offset, SYNC_PAGE, deadline) {
            Ok(page) => page,
            Err(failure) => return self.source_failed(progress, classify(&failure, Phase::Request), Phase::Request),
        };
        progress.answered();
        // A favorites page always says how long the list is.
        let Some(total) = page.total else {
            return self.fail_source(progress, Class::Broken, INCOMPLETE);
        };
        if total > MAX_SOURCE_ROWS {
            return self.fail_source(progress, Class::Limit, TOO_LARGE);
        }
        let rows: Vec<Row> = page.items.iter().filter_map(|entry| row(source, entry, self.user, "")).collect();
        let work = progress.work.as_mut().expect(WORKING);
        if page.items.is_empty() {
            // An empty page before the total may be a gap Tidal leaves (it
            // counts entries it never pages, such as unavailable ones) or
            // the end of a list that shrank: the page after it tells, at the
            // next step. A second empty page in a row ends the list.
            if work.probing || work.offset >= total {
                return Ok(true);
            }
            work.offset += SYNC_PAGE;
            work.probing = true;
            return Err(Halt::Spent);
        }
        work.probing = false;
        self.store.ingest(work.generation, &rows).map_err(store_fault)?;
        self.wrote = true;
        // A silent cap on the page size cannot skip entries: the offset
        // moves by what came back. A list that shrank ends at its new length.
        work.offset += page.items.len() as i64;
        Ok(work.offset >= total)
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
        let deadline = self.request(progress)?;
        let phase = if folder == ROOT { Phase::Request } else { Phase::Subfolder };
        let page = match self.remote.folder(&folder, offset, FOLDER_PAGE, deadline) {
            Ok(page) => {
                progress.answered();
                page
            }
            Err(failure) => {
                let verdict = classify(&failure, phase);
                if verdict.class != Class::Gone {
                    return self.source_failed(progress, verdict, phase);
                }
                // A folder deleted while the walk ran has nothing left to list.
                progress.contact(verdict.contact);
                SourcePage::default()
            }
        };
        let parent = if folder == ROOT { String::new() } else { format!("folder:{folder}") };
        let work = progress.work.as_mut().expect(WORKING);
        let seen = &work.walk.as_ref().expect("a folder walk").seen;
        // The page is read whole first; the walk moves only once it is stored.
        let mut rows = Vec::new();
        let mut folders = Vec::new();
        let mut found: Vec<String> = Vec::new();
        for entry in &page.items {
            let data = at(entry, "data");
            let own = at(entry, "itemType");
            let kind = text(if own.is_null() { at(data, "itemType") } else { own }).to_uppercase();
            if kind == "FOLDER" {
                // A folder Tidal names without a usable id cannot be walked.
                let Ok(key) = folder_id(at(data, "id")) else { continue };
                if key == ROOT || seen.contains(&key) || found.contains(&key) {
                    continue;
                }
                let name = first(entry, &["name"]);
                let name = if name.is_null() { text(at(data, "name")) } else { text(name) };
                folders.push((format!("folder:{key}"), name, parent.clone()));
                found.push(key);
            } else if kind == "PLAYLIST" {
                if let Some(playlist) = row(Source::Playlists, entry, self.user, &parent) {
                    rows.push(playlist);
                }
            }
        }
        if seen.len() + found.len() > MAX_FOLDERS {
            return self.fail_source(progress, Class::Limit, TOO_MANY_FOLDERS);
        }
        self.store.put_folders(work.generation, &folders).map_err(store_fault)?;
        self.store.ingest(work.generation, &rows).map_err(store_fault)?;
        self.wrote = true;
        work.rows += page.items.len() as i64;
        let walk = work.walk.as_mut().expect("a folder walk");
        walk.seen.extend(found.iter().cloned());
        walk.queue.extend(found);
        walk.offset += page.items.len() as i64;
        let finished = page.items.is_empty() || page.total.is_some_and(|total| walk.offset >= total);
        if finished {
            walk.queue.pop_front();
            walk.offset = 0;
        }
        let over = work.rows > MAX_SOURCE_ROWS || (!finished && walk.offset >= MAX_SOURCE_ROWS);
        let walked = walk.queue.is_empty();
        if over {
            return self.fail_source(progress, Class::Limit, TOO_LARGE);
        }
        Ok(walked)
    }

    /// One page of saved mixes. Returns whether the source is complete.
    fn mixes(&mut self, progress: &mut Progress) -> std::result::Result<bool, Halt> {
        let cursor = progress.work.as_ref().expect(WORKING).cursor.clone();
        let deadline = self.request(progress)?;
        let page = match self.remote.mixes(cursor.as_deref(), deadline) {
            Ok(page) => page,
            Err(failure) => return self.source_failed(progress, classify(&failure, Phase::Request), Phase::Request),
        };
        progress.answered();
        let rows: Vec<Row> = page.items.iter().filter_map(|entry| row(Source::Mixes, entry, self.user, "")).collect();
        let work = progress.work.as_mut().expect(WORKING);
        self.store.ingest(work.generation, &rows).map_err(store_fault)?;
        self.wrote = true;
        work.rows += page.items.len() as i64;
        // A cursor that does not move ends the listing rather than looping.
        let done = page.items.is_empty() || page.next.is_none() || page.next == cursor;
        if let Some(cursor) = cursor {
            work.cursors.insert(cursor);
        }
        // A cursor given before would list the same pages again, forever.
        let repeated = !done && page.next.as_ref().is_some_and(|next| work.cursors.contains(next));
        let over = !done && (repeated || work.rows >= MAX_SOURCE_ROWS);
        work.cursor = page.next;
        if over {
            return self.fail_source(progress, Class::Limit, TOO_LARGE);
        }
        Ok(done)
    }

    /// Publishes the generation with the marks it was built from, in one
    /// transaction: a source that failed keeps no mark, so the next check
    /// fetches it. Nothing after the publish can fail the step. A round
    /// whose every changed source failed would publish the same rows again:
    /// it drops its generation and records the check instead.
    fn publish(&mut self, progress: &mut Progress) -> std::result::Result<(), Halt> {
        let work = progress.work.as_ref().expect(WORKING);
        if work.changed.iter().all(|source| work.failed.contains(source)) {
            // The next begin drops it as well; this only frees the space sooner.
            let _ = self.store.discard_building();
            self.store.touch(self.now).map_err(store_fault)?;
            let work = progress.work.take().expect(WORKING);
            progress.round_ended(work.failure, work.failed, self.failed_at());
            return Ok(());
        }
        let marks: Vec<Mark> = work
            .marks
            .iter()
            .filter(|(source, _, _)| !work.failed.contains(source))
            .map(|(source, total, newest)| Mark {
                source: *source,
                total: *total,
                newest: newest.clone(),
                downloaded: work.changed.contains(source),
            })
            .collect();
        let items = self.store.publish(work.generation, self.now, &marks).map_err(store_fault)?;
        let work = progress.work.take().expect(WORKING);
        progress.published = (work.generation, items);
        progress.loaded = items;
        progress.artwork_rest = None;
        progress.round_ended(work.failure, work.failed, self.failed_at());
        Ok(())
    }

    /// Looks up pictures for published artists that have none, within what
    /// is left of the step's requests. Only Tidal's answer about an artist is
    /// recorded: a cover, or none (asked again after `ARTWORK_RETRY_SECONDS`).
    /// A failure stops the lookups for the step and starts the pictures' own
    /// wait; only a limited answer makes every request wait. A store that
    /// cannot list or record pictures fails nothing.
    fn artwork(&mut self, progress: &mut Progress) -> std::result::Result<(), Halt> {
        let now = self.now;
        // A round that ended with a wait this step leaves its requests to the
        // pictures; a limit Tidal set does not.
        if progress.wait.is_some_and(|wait| wait.class == Class::Limited)
            || progress.artwork_rest.is_some_and(|until| until > now)
            || progress.artwork_wait.as_mut().is_some_and(|wait| wait.running(now))
            || !self.can_request()
        {
            return Ok(());
        }
        progress.artwork_wait = None;
        progress.artwork_skipped.retain(|_, until| until.is_none_or(|until| until > now));
        let wanted = ARTWORK_PER_STEP + progress.artwork_skipped.len();
        let artists: Vec<String> = match self.store.artists_missing_art(now, wanted) {
            Ok(found) => found
                .into_iter()
                .filter(|artist| !progress.artwork_skipped.contains_key(artist))
                .take(ARTWORK_PER_STEP)
                .collect(),
            Err(_) => Vec::new(),
        };
        if artists.is_empty() {
            progress.artwork_rest = Some(now + FRESH_SECONDS);
            return Ok(());
        }
        for artist in artists {
            if self.pictures == 0 {
                return Ok(());
            }
            self.pictures -= 1;
            let deadline = match self.request(progress) {
                Ok(deadline) => deadline,
                Err(Halt::Spent) => return Ok(()),
                Err(halt) => return Err(halt),
            };
            let image = match self.remote.artist_cover(&artist, deadline) {
                Ok(image) => {
                    progress.answered();
                    progress.artwork_streak = 0;
                    image
                }
                Err(failure) => {
                    let verdict = classify(&failure, Phase::Picture);
                    progress.contact(verdict.contact);
                    let class = verdict.class;
                    let length = match class {
                        // Tidal's answer about this artist: it has no picture.
                        Class::Refused => None,
                        Class::Limited => return Err(Halt::Fault(verdict, Phase::Picture)),
                        Class::Account => Some(ACCOUNT_RETRY_SECONDS),
                        Class::Server | Class::Broken => {
                            // This artist may be what fails: the others go first.
                            progress.artwork_skipped.insert(artist.clone(), Some(now + ARTWORK_SKIP_SECONDS));
                            Some(doubled(SERVER_RETRY_SECONDS, SERVER_CAP_SECONDS, progress.artwork_streak))
                        }
                        _ => Some(doubled(OFFLINE_RETRY_SECONDS, OFFLINE_CAP_SECONDS, progress.artwork_streak)),
                    };
                    if let Some(length) = length {
                        if class != Class::Account {
                            progress.artwork_streak += 1;
                        }
                        progress.artwork_wait = Some(Wait::starting(self.failed_at(), length, class));
                        return Ok(());
                    }
                    None
                }
            };
            let retry_at = now + ARTWORK_RETRY_SECONDS;
            let recorded = self.store.set_artwork(&artist, image.as_deref(), now, retry_at).is_ok()
                || (image.is_some() && self.store.set_artwork(&artist, None, now, retry_at).is_ok());
            if !recorded {
                // Not recorded, it would come back first every time.
                progress.artwork_skipped.insert(artist, None);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::selection::{Filters, Order, View};
    use std::sync::{Mutex, MutexGuard};
    use tempfile::TempDir;

    thread_local! {
        /// How long the running step has taken: the fake remote's slow
        /// answers move it, and nothing else does.
        pub(super) static CLOCK: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
    }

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
        /// Requests that answer without a total: a page of nothing, a mark of -1.
        hollow: Vec<String>,
        /// Pages that answer no entries with the list's real total.
        short: Vec<String>,
        /// A request that takes this long to answer.
        slow: Option<(String, Duration)>,
        /// Every token check, as the number of requests made before it.
        readies: Vec<usize>,
        /// The cursor a mixes page gives, by the cursor it was asked with
        /// ("" for the first page), in place of the next offset.
        mix_cursors: HashMap<String, String>,
        /// What the next token checks fail with, in order.
        token: Vec<Failure>,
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

        fn readies(&self) -> usize {
            self.lock().readies.len()
        }

        fn fail(&self, prefix: &str, failure: Failure) {
            self.lock().failures.push((prefix.to_string(), failure));
        }

        fn fail_token(&self, failure: Failure) {
            self.lock().token.push(failure);
        }

        /// Records a request and answers with its programmed failure, if any.
        fn answer(&self, call: String) -> Result<MutexGuard<'_, Fake>> {
            let pause = self.lock().slow.as_ref().filter(|(name, _)| *name == call).map(|(_, pause)| *pause);
            if let Some(pause) = pause {
                CLOCK.with(|clock| clock.set(clock.get() + pause));
            }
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
        fn ready(&self) -> Result<()> {
            let mut fake = self.lock();
            let made = fake.calls.len();
            fake.readies.push(made);
            if fake.token.is_empty() { Ok(()) } else { Err(fake.token.remove(0)) }
        }

        fn favorites(&self, kind: &str, offset: i64, limit: i64, _deadline: Instant) -> Result<SourcePage> {
            let call = format!("favorites:{kind}:{offset}");
            let fake = self.answer(call.clone())?;
            if fake.hollow.contains(&call) {
                return Ok(SourcePage::default());
            }
            let items = match kind {
                "albums" => &fake.albums,
                "artists" => &fake.artists,
                _ => &fake.tracks,
            };
            let mut page = slice(items, offset, limit);
            if fake.short.contains(&call) {
                page.items.clear();
            }
            Ok(page)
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
            if let Some(next) = fake.mix_cursors.get(cursor.unwrap_or("")) {
                page.next = Some(next.clone());
            }
            Ok(page)
        }

        fn mark(&self, source: Source, _deadline: Instant) -> Result<(i64, String)> {
            let call = format!("mark:{}", source.id());
            let fake = self.answer(call.clone())?;
            if fake.hollow.contains(&call) {
                return Ok((-1, String::new()));
            }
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

    /// A remote whose requests a test can read.
    trait Probe: Remote {
        fn fake(&self) -> &FakeRemote;
    }

    impl Probe for FakeRemote {
        fn fake(&self) -> &FakeRemote {
            self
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

    /// The rows each source of `library()` has.
    fn library_rows(source: Source) -> u64 {
        match source {
            Source::Albums => 450,
            Source::Artists => 120,
            Source::Tracks => 900,
            Source::Playlists => 60,
            Source::Mixes => 30,
        }
    }

    /// `library()` with forty more playlists in the first folder, so that
    /// folder takes two pages.
    fn wide_library() -> Fake {
        let mut fake = library();
        fake.folders.get_mut(&uuid(1)).unwrap().extend((60..100).map(playlist));
        fake
    }

    const WIDE_ROWS: u64 = LIBRARY_ROWS + 40;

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

    /// One artist without a picture, and nothing else.
    fn pictureless(artists: usize) -> Fake {
        let mut fake =
            Fake { artists: (0..artists).map(|n| artist(n, false)).collect(), modified: "m".to_string(), ..Fake::default() };
        for n in 0..artists {
            fake.covers.insert((2000 + n).to_string(), Some(COVER.to_string()));
        }
        fake
    }

    fn open() -> (TempDir, Store) {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(folder.path(), USER).unwrap();
        (folder, store)
    }

    fn step<R: Probe>(remote: &R, store: &Store, progress: &mut Progress, now: i64) -> StepReport {
        let before = remote.fake().calls().len();
        let report = advance(remote, store, progress, USER, now, false, MAX_REQUESTS_PER_STEP);
        let made = remote.fake().calls().len() - before;
        assert!(made <= MAX_REQUESTS_PER_STEP, "a step made {made} requests");
        report
    }

    /// A step of a page request with `refresh: true`.
    fn forced<R: Probe>(remote: &R, store: &Store, progress: &mut Progress, now: i64) -> StepReport {
        advance(remote, store, progress, USER, now, true, MAX_REQUESTS_PER_STEP)
    }

    /// Steps until the copy stops updating; every report, in order.
    fn sync<R: Probe>(remote: &R, store: &Store, progress: &mut Progress, now: i64) -> Vec<StepReport> {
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

    /// Steps until the copy stops updating, moving the clock to the end of
    /// each wait; every report, and the time of the last.
    fn settle<R: Probe>(remote: &R, store: &Store, progress: &mut Progress, start: i64) -> (Vec<StepReport>, i64) {
        let mut now = start;
        let mut reports = Vec::new();
        for _ in 0..300 {
            let report = step(remote, store, progress, now);
            let (updating, wait) = (report.updating, report.retry_after_ms);
            reports.push(report);
            if !updating {
                return (reports, now);
            }
            now += wait.map_or(0, |ms| (ms / 1000) as i64);
        }
        panic!("the sync did not settle in 300 steps");
    }

    /// Steps until `stop` holds for the report or the progress; the last report.
    fn step_until<R: Probe>(remote: &R, store: &Store, progress: &mut Progress, now: i64,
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

    /// The published rows of one source.
    fn rows_of(store: &Store, source: Source) -> usize {
        let (view, order) = match source {
            Source::Albums => (View::Albums, Order::Added),
            Source::Artists => (View::Profiles, Order::Added),
            Source::Tracks => (View::Tracks, Order::Added),
            Source::Playlists => (View::Playlists, Order::Title),
            Source::Mixes => (View::Mixes, Order::Added),
        };
        count(store, view, &Filters::default(), order)
    }

    /// Whether the published copy lists `reference` in `view`.
    fn lists(store: &Store, view: View, reference: &str) -> bool {
        let mut cursor: Option<String> = None;
        loop {
            let page = store.query(view, &Filters::default(), Order::Added, cursor.as_deref(), 100).unwrap();
            if page.items.iter().any(|item| item["ref"] == reference) {
                return true;
            }
            match page.next {
                Some(next) => cursor = Some(next),
                None => return false,
            }
        }
    }

    fn marked(store: &Store, source: Source) -> bool {
        store.marks().unwrap().iter().any(|(stored, _, _)| *stored == source)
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

    fn bare_limited() -> Failure {
        let mut failure = limited(0);
        failure.data = None;
        failure
    }

    fn unreachable() -> Failure {
        Failure::new("Tidal could not be reached. Try again.")
    }

    fn timed_out() -> Failure {
        unreachable().outcome("timeout")
    }

    /// The session lock or the deadline ran out before anything was sent.
    fn late() -> Failure {
        Failure::new("The optional request ran out of time.").outcome("timeout")
    }

    fn failure(status: u16, message: &str) -> Failure {
        let mut failure = Failure::new(message);
        failure.status = Some(status);
        failure
    }

    fn refused() -> Failure {
        failure(403, "This account cannot access this content.")
    }

    fn server() -> Failure {
        failure(503, "Tidal could not complete the request.")
    }

    fn signed_out() -> Failure {
        failure(401, "Sign in to Tidal again.").code(-32001)
    }

    /// No token for this account, or an expired one: nothing was sent.
    fn no_session() -> Failure {
        Failure::new("The optional request needs a current account.").outcome("no token")
    }

    fn redirect() -> Failure {
        Failure::new("Tidal returned an unexpected redirect.")
    }

    fn unreadable() -> Failure {
        Failure::new("Tidal returned an unreadable response.")
    }

    fn disk_error() -> Failure {
        Failure::new("Library copy: disk I/O error")
    }

    /// Every failure that holds a round.
    fn holding() -> Vec<(&'static str, Failure)> {
        vec![
            ("limited", limited(3000)),
            ("bare limited", bare_limited()),
            ("503", server()),
            ("408", failure(408, "Tidal could not complete the request.")),
            ("unreached", unreachable()),
            ("timed out", timed_out()),
            ("late", late()),
            ("401", signed_out()),
            ("no session", no_session()),
        ]
    }

    /// The fake, with the albums claimed larger than a copy keeps: in their
    /// mark, or in the total of their pages.
    struct Huge {
        remote: FakeRemote,
        in_mark: bool,
    }

    impl Remote for Huge {
        fn ready(&self) -> Result<()> {
            self.remote.ready()
        }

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

    impl Probe for Huge {
        fn fake(&self) -> &FakeRemote {
            &self.remote
        }
    }

    /// The fake, with saved mixes that never end and never say how many
    /// there are: a thousand entries a page.
    struct Endless(FakeRemote);

    impl Remote for Endless {
        fn ready(&self) -> Result<()> {
            self.0.ready()
        }

        fn favorites(&self, kind: &str, offset: i64, limit: i64, deadline: Instant) -> Result<SourcePage> {
            self.0.favorites(kind, offset, limit, deadline)
        }

        fn folder(&self, folder: &str, offset: i64, limit: i64, deadline: Instant) -> Result<SourcePage> {
            self.0.folder(folder, offset, limit, deadline)
        }

        fn mixes(&self, cursor: Option<&str>, _deadline: Instant) -> Result<SourcePage> {
            let page: i64 = cursor.and_then(|cursor| cursor.parse().ok()).unwrap_or(0);
            self.0.lock().calls.push(format!("mixes:{page}"));
            Ok(SourcePage { items: vec![json!({}); 1000], total: None, next: Some((page + 1).to_string()) })
        }

        fn mark(&self, source: Source, deadline: Instant) -> Result<(i64, String)> {
            self.0.mark(source, deadline)
        }

        fn artist_cover(&self, artist: &str, deadline: Instant) -> Result<Option<String>> {
            self.0.artist_cover(artist, deadline)
        }
    }

    impl Probe for Endless {
        fn fake(&self) -> &FakeRemote {
            &self.0
        }
    }

    fn generation(store: &Store) -> i64 {
        store.status().unwrap().generation
    }

    /// After a reported wait: nothing, not even the token, is asked a second
    /// before it ends; when it ends, `expected` is the first request, after
    /// one token check.
    fn expect_wait<R: Probe>(remote: &R, store: &Store, progress: &mut Progress, now: i64, expected: &str, case: &str) {
        let wait = progress.report(now).retry_after_ms.unwrap_or_else(|| panic!("{case}: a wait runs"));
        let end = now + (wait / 1000) as i64;
        let fake = remote.fake();
        let (calls, readies) = (fake.calls().len(), fake.readies());
        step(remote, store, progress, end - 1);
        assert_eq!(fake.calls().len(), calls, "{case}: nothing is asked inside the wait");
        assert_eq!(fake.readies(), readies, "{case}: nor is the token checked");
        step(remote, store, progress, end);
        assert_eq!(fake.calls().get(calls).map(String::as_str), Some(expected), "{case}: asked when the wait ends");
        assert_eq!(fake.readies(), readies + 1, "{case}: after one token check");
    }

    #[test]
    fn classify_maps_every_failure_the_sync_can_meet() {
        let rounds = [Phase::Request, Phase::Subfolder, Phase::Picture];
        let every = [Phase::Request, Phase::Subfolder, Phase::Picture, Phase::Token];
        let class = |failure: &Failure, phase: Phase| classify(failure, phase).class;

        // C1: no answer came back, timed out or not.
        for phase in every {
            for failure in [unreachable(), timed_out()] {
                let verdict = classify(&failure, phase);
                assert_eq!((verdict.class, verdict.contact), (Class::Unreached, Contact::Unreached), "{phase:?}");
            }
        }
        // C2: 401 is the account everywhere; the user reads what to do.
        for phase in every {
            let verdict = classify(&signed_out(), phase);
            assert_eq!((verdict.class, verdict.contact), (Class::Account, Contact::Answered), "{phase:?}");
            assert_eq!(verdict.text, SIGN_IN_AGAIN);
        }
        for phase in rounds {
            assert_eq!(class(&failure(400, "Tidal could not complete the request."), phase), Class::Refused, "{phase:?}");
            assert_eq!(class(&refused(), phase), Class::Refused, "{phase:?}");
            assert_eq!(class(&failure(409, "The playlist changed. Refresh it before editing."), phase), Class::Refused);
        }
        let refusal = classify(&refused(), Phase::Request);
        assert_eq!(refusal.text, "This account cannot access this content.", "a refusal says Tidal's words");
        assert_eq!(refusal.contact, Contact::Answered);
        let gone = failure(404, "This item is no longer available.");
        assert_eq!(class(&gone, Phase::Request), Class::Refused, "the root folder is not gone");
        assert_eq!(class(&gone, Phase::Subfolder), Class::Gone);
        assert_eq!(class(&gone, Phase::Picture), Class::Refused);
        for phase in every {
            for status in [408, 500, 502, 503] {
                assert_eq!(class(&failure(status, "Tidal could not complete the request."), phase), Class::Server);
            }
        }
        let hinted = classify(&limited(1500), Phase::Request);
        assert_eq!((hinted.class, hinted.pause), (Class::Limited, Some(2)), "a wait is rounded up to whole seconds");
        assert_eq!(classify(&limited(90_000_000), Phase::Picture).pause, Some(MAX_RETRY_SECONDS));
        assert_eq!(classify(&bare_limited(), Phase::Token).pause, None);
        // C3, C4, C7: something came back that cannot be used.
        for failure in [redirect(), unreadable(), Failure::invalid("Invalid catalog link.")] {
            let verdict = classify(&failure, Phase::Request);
            assert_eq!((verdict.class, verdict.contact), (Class::Broken, Contact::Answered), "{}", failure.message);
        }
        // C5: nothing was sent.
        let verdict = classify(&late(), Phase::Request);
        assert_eq!((verdict.class, verdict.contact), (Class::Late, Contact::Unasked));
        // C6: no current session for this account; never its developer text.
        let verdict = classify(&no_session(), Phase::Picture);
        assert_eq!((verdict.class, verdict.contact, verdict.text.as_str()), (Class::Account, Contact::Unasked, SIGN_IN_AGAIN));
        // C8 and C9: the token check.
        let signed_off = Failure::new("Sign in to Tidal first.").code(-32001).outcome("no token");
        assert_eq!(classify(&signed_off, Phase::Token).class, Class::Account);
        assert_eq!(classify(&signed_off, Phase::Token).contact, Contact::Unasked);
        for status in [400, 401, 403, 404] {
            assert_eq!(class(&failure(status, "Tidal could not complete the request."), Phase::Token), Class::Account, "{status}");
        }
        for message in ["This sign-in attempt was cancelled.", "The sign-in response did not contain an access token."] {
            assert_eq!(class(&Failure::new(message), Phase::Token), Class::Account, "{message}");
        }
        assert_eq!(class(&Failure::new("Tidal did not return the account and country information."), Phase::Token), Class::Broken);
        let unsaved = classify(&Failure::new("The account could not be saved."), Phase::Token);
        assert_eq!((unsaved.class, unsaved.text.as_str()), (Class::Local, NOT_SAVED));
        // S1, S2, S4: the local copy.
        for failure in [disk_error(), Failure::new("A library row could not be saved."), Failure::invalid("Invalid artist reference.")] {
            let verdict = classify(&failure, Phase::Store);
            assert_eq!((verdict.class, verdict.text.as_str()), (Class::Local, NOT_SAVED), "{}", failure.message);
        }
        assert_eq!(class(&Failure::new(INTERRUPTED), Phase::Store), Class::Moved);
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

    /// A saved mix as `v2/favorites/mixes` lists it (the ledger's M1 shape,
    /// after tidalapi's MixV2): the mix itself, not wrapped in an entry.
    fn saved_mix(id: &str, mix_type: &str, added: &str) -> Value {
        let image = |width: i64| json!({"url": format!("https://images.tidal.com/0/{id}/{width}.jpg"), "width": width,
            "height": width});
        json!({"id": id, "mixType": mix_type, "dateAdded": added, "title": format!("Mix {id}"),
            "subTitle": "Artist One, Artist Two",
            "images": {"SMALL": image(320), "MEDIUM": image(640), "LARGE": image(1500)},
            "detailImages": {"SMALL": image(320), "MEDIUM": image(640), "LARGE": image(1500)},
            "titleTextInfo": {"text": format!("Mix {id}"), "color": "#FFFFFF"},
            "subTitleTextInfo": {"text": "Artist One, Artist Two", "color": "#FFFFFF"},
            "updated": "2026-12-01T12:30:00.000+0000"})
    }

    #[test]
    fn saved_mixes_are_read_by_cursor_newest_first() {
        let ordered = json!({"limit": MIXES_PAGE, "order": "DATE", "orderDirection": "DESC"});
        assert_eq!(mixes_params(None, MIXES_PAGE), ordered, "the first page sends no cursor");
        assert_eq!(mixes_params(Some(""), MIXES_PAGE), ordered, "an empty cursor is no cursor");
        let mut next = ordered.clone();
        next["cursor"] = json!("c2");
        assert_eq!(mixes_params(Some("c2"), MIXES_PAGE), next);
        assert_eq!(mixes_params(None, 1)["limit"], 1);

        let page = listing(&json!({"items": [saved_mix("001abc", "TRACK_MIX", ADDED),
            saved_mix("002def", "DISCOVERY_MIX", ADDED)], "cursor": "c2"}));
        assert_eq!(page.items.len(), 2);
        assert_eq!((page.total, page.next.as_deref()), (None, Some("c2")), "no total, the next page by cursor");
        let last = listing(&json!({"items": [], "cursor": null}));
        assert!(last.items.is_empty() && last.total.is_none() && last.next.is_none(), "{last:?}");
    }

    #[test]
    fn the_mixes_mark_follows_the_first_page_of_saved_mixes() {
        let mark = |mixes: &[Value]| mixes_mark(&json!({"items": mixes, "cursor": null}));
        assert_eq!(mark(&[]), (0, String::new()), "no saved mixes");
        assert_eq!(mixes_mark(&json!({})), (0, String::new()), "an empty answer marks nothing");
        let saved: Vec<Value> = ["001abc", "002def", "003ghi"].iter().map(|id| saved_mix(id, "DAILY_MIX", ADDED)).collect();
        let (count, fingerprint) = mark(&saved);
        assert_eq!(count, 3);
        assert_eq!(fingerprint.len(), 24);
        assert!(fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()), "{fingerprint}");
        assert_eq!(mark(&saved), (count, fingerprint.clone()), "the same page gives the same mark");

        let removed = [saved[0].clone(), saved[2].clone()];
        assert_eq!(mark(&removed).0, 2);
        assert_ne!(mark(&removed).1, fingerprint, "removing one of three moves the mark");
        let swapped = [saved[0].clone(), saved_mix("004jkl", "DAILY_MIX", ADDED), saved[2].clone()];
        assert_eq!(mark(&swapped).0, 3);
        assert_ne!(mark(&swapped).1, fingerprint, "one removed and one saved moves it at the same count");
        let reordered = [saved[1].clone(), saved[0].clone(), saved[2].clone()];
        assert_eq!(mark(&reordered), (3, fingerprint.clone()), "the order Tidal lists them in is not part of the mark");

        let mut updated = saved.clone();
        updated[2]["updated"] = json!("2026-12-08T06:00:00.000+0000");
        assert_eq!(mark(&updated).0, 3);
        assert_ne!(mark(&updated).1, fingerprint, "a mix Tidal updated moves the mark");
        let mut again = saved.clone();
        again[0]["dateAdded"] = json!("2026-12-02T08:00:00.000+0000");
        assert_ne!(mark(&again).1, fingerprint, "a mix saved again moves the mark");
        let mut renamed = saved.clone();
        renamed[1]["title"] = json!("Another title");
        assert_eq!(mark(&renamed), (count, fingerprint), "only the id and the dates make the mark");
    }

    #[test]
    fn a_round_lists_saved_mixes_and_radios() {
        let (_folder, store) = open();
        let mut fake = library();
        let types = ["TRACK_MIX", "ARTIST_MIX", "DISCOVERY_MIX", "DAILY_MIX", "HISTORY_MONTHLY_MIX", "NEW_RELEASE_MIX"];
        fake.mixes = (0..24).map(|n| saved_mix(&format!("{n:04x}abc"), types[n % types.len()], ADDED)).collect();
        let remote = FakeRemote::new(fake);
        let mut progress = Progress::default();
        let last = sync(&remote, &store, &mut progress, NOW).pop().unwrap();
        assert!(last.error.is_none() && !last.updating, "{last:?}");
        let calls = remote.calls();
        assert_eq!(times(&calls, "mixes:"), 1);
        assert_eq!(times(&calls, "mixes:10"), 1);
        assert_eq!(times(&calls, "mixes:20"), 1);
        assert_eq!(rows_of(&store, Source::Mixes), 24);
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS - 30 + 24);
        let kind = |value: &str| Filters { mix_kind: value.into(), ..Filters::default() };
        assert_eq!(count(&store, View::Mixes, &kind("radio"), Order::Added), 8, "track and artist radios");
        assert_eq!(count(&store, View::Mixes, &kind("mix"), Order::Added), 16);
        assert!(lists(&store, View::Mixes, "mix:0000abc"));
        assert_eq!(rows_of(&store, Source::Playlists), 60, "a saved mix is not a playlist of the collection");
        let page = store.query(View::Mixes, &Filters::default(), Order::Added, None, 100).unwrap();
        let card = page.items.iter().find(|item| item["ref"] == "mix:0000abc").expect("the saved mix is listed");
        assert_eq!(card["kind"], "playlist");
        assert_eq!(card["title"], "Mix 0000abc");
        assert_eq!(card["subtitle"], "Artist One, Artist Two");
        assert_eq!(card["image"], "https://images.tidal.com/0/0000abc/640.jpg");
        assert_eq!(card["added_at"], crate::library::rows::millis(&json!(ADDED)) / 1000);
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
    fn a_refresh_refetches_every_source_once_the_copy_is_a_day_old() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);

        let before = remote.calls().len();
        forced(&remote, &store, &mut progress, NOW + 3600);
        sync(&remote, &store, &mut progress, NOW + 3600);
        let calls = calls_since(&remote, before);
        assert_eq!(calls.len(), 5, "a Refresh of a recent copy only checks: {calls:?}");

        let before = remote.calls().len();
        forced(&remote, &store, &mut progress, NOW + REFETCH_SECONDS);
        let reports = sync(&remote, &store, &mut progress, NOW + REFETCH_SECONDS);
        assert!(reports.iter().all(|report| report.error.is_none()));
        let calls = calls_since(&remote, before);
        for page in ["favorites:albums:0", "favorites:artists:0", "favorites:tracks:0", "favorites:tracks:500",
                     "folder:root:0", "mixes:"] {
            assert_eq!(times(&calls, page), 1, "a Refresh of a day-old copy downloads {page} again");
        }
        assert_eq!(generation(&store), 2);
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS);
        assert_eq!(store.downloaded_at().unwrap(), Some(NOW + REFETCH_SECONDS));

        let before = remote.calls().len();
        forced(&remote, &store, &mut progress, NOW + REFETCH_SECONDS + 10);
        sync(&remote, &store, &mut progress, NOW + REFETCH_SECONDS + 10);
        assert_eq!(calls_since(&remote, before).len(), 5, "the copy is recent again");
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
        store.publish(other, NOW, &[]).unwrap();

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
        let failed = sync(&remote, &store, &mut progress, NOW).pop().unwrap();
        assert_eq!(failed.error.as_deref(), Some("This account cannot access this content."));
        assert!(!failed.updating, "a failed round does not keep the host asking");
        assert_eq!(failed.retry_after_ms, Some(ERROR_RETRY_SECONDS as u64 * 1000));
        assert!(!failed.offline);
        assert!(progress.work.is_none());
        assert_eq!(generation(&store), 1, "the other sources are published");
        assert_eq!(rows_of(&store, Source::Artists), 0, "the refused source has nothing on a first sync");
        assert!(!marked(&store, Source::Artists), "and no mark");

        let before = remote.calls().len();
        let waiting = step(&remote, &store, &mut progress, NOW + ERROR_RETRY_SECONDS - 1);
        assert_eq!(remote.calls().len(), before, "a failed round is not tried again at once");
        assert_eq!(waiting.error, failed.error, "the error stays while the round waits");
        assert!(!waiting.updating);

        let reports = sync(&remote, &store, &mut progress, NOW + ERROR_RETRY_SECONDS);
        assert!(reports.last().unwrap().error.is_none(), "the round that publishes clears it");
        assert_eq!(times(&calls_since(&remote, before), "favorites:artists:0"), 1, "the failed source is fetched again");
        assert_eq!(generation(&store), 2);
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS);
    }

    #[test]
    fn a_source_over_the_limit_fails_at_its_mark_without_downloading() {
        let (_folder, store) = open();
        let huge = Huge { remote: FakeRemote::new(library()), in_mark: true };
        let mut progress = Progress::default();
        let report = sync(&huge, &store, &mut progress, NOW).pop().unwrap();
        assert_eq!(report.error.as_deref(), Some(TOO_LARGE));
        assert!(!report.updating);
        let calls = huge.remote.calls();
        assert!(!calls.iter().any(|call| call.starts_with("favorites:albums")), "nothing of it is downloaded: {calls:?}");
        assert_eq!(generation(&store), 1, "the rest of the library is published");
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS - 450);

        let again = step(&huge, &store, &mut progress, NOW + 1);
        assert_eq!(huge.remote.calls().len(), calls.len(), "nothing is asked while the failure waits");
        assert_eq!(again.error.as_deref(), Some(TOO_LARGE));
    }

    #[test]
    fn a_page_over_the_limit_is_refused() {
        let (_folder, store) = open();
        let huge = Huge { remote: FakeRemote::new(library()), in_mark: false };
        let mut progress = Progress::default();
        let report = sync(&huge, &store, &mut progress, NOW).pop().unwrap();
        assert_eq!(report.error.as_deref(), Some(TOO_LARGE));
        assert!(!report.updating);
        assert_eq!(times(&huge.remote.calls(), "favorites:albums:0"), 1, "one page tells");
        assert_eq!(rows_of(&store, Source::Albums), 0);
        assert_eq!(generation(&store), 1);
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS - 450);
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
        remote.fail("favorites:albums", unreadable());
        let mut progress = Progress::default();
        let reports = sync(&remote, &store, &mut progress, NOW);
        assert!(reports.iter().all(|report| !report.offline), "{reports:?}");
        let report = reports.last().unwrap();
        assert_eq!(report.error.as_deref(), Some("Tidal returned an unreadable response."));
        assert_eq!(report.retry_after_ms, Some(ERROR_RETRY_SECONDS as u64 * 1000));
        assert!(progress.work.is_none());
        assert_eq!(rows_of(&store, Source::Albums), 0, "the source is not taken from that answer");
        assert_eq!(generation(&store), 1, "the other sources are");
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

    // Rounds in every phase.

    #[test]
    fn transient_classes_hold_the_round_in_every_phase() {
        let phases = ["mark:tracks".to_string(), "favorites:tracks:500".to_string(), format!("folder:{ROOT}:0"),
            format!("folder:{}:50", uuid(1)), "mark:mixes".to_string(), "mixes:10".to_string()];
        for (name, interruption) in holding() {
            for phase in &phases {
                let case = format!("{name} at {phase}");
                let (_folder, store) = open();
                let remote = FakeRemote::new(wide_library());
                remote.fail(phase, interruption.clone());
                let mut progress = Progress::default();
                let (reports, _) = settle(&remote, &store, &mut progress, NOW);
                assert!(reports.iter().any(|report| report.retry_after_ms.is_some()), "{case}: the round waited");
                let calls = remote.calls();
                assert_eq!(times(&calls, phase), 2, "{case}: the failed request is asked once more");
                for call in calls.iter().filter(|call| *call != phase) {
                    assert_eq!(times(&calls, call), 1, "{case}: {call} is asked once");
                }
                assert_eq!(generation(&store), 1, "{case}: one publish");
                assert_eq!(store.status().unwrap().items, WIDE_ROWS, "{case}");
                assert!(reports.last().unwrap().error.is_none(), "{case}");
            }
        }
    }

    #[test]
    fn refusals_and_broken_answers_fail_one_source_in_every_phase() {
        let refusals = [("403", refused()), ("400", failure(400, "Tidal could not complete the request.")),
            ("redirect", redirect()), ("unreadable", unreadable())];
        let phases = [("mark:tracks", Source::Tracks), ("favorites:tracks:500", Source::Tracks),
            ("folder:root:0", Source::Playlists), ("mark:mixes", Source::Mixes), ("mixes:10", Source::Mixes)];
        for (name, refusal) in &refusals {
            for (phase, source) in phases {
                let case = format!("{name} at {phase}");
                let (_folder, store) = open();
                let remote = FakeRemote::new(library());
                remote.fail(phase, refusal.clone());
                let mut progress = Progress::default();
                let last = sync(&remote, &store, &mut progress, NOW).pop().unwrap();
                assert_eq!(last.error.as_deref(), Some(refusal.message.as_str()), "{case}");
                assert!(!last.updating, "{case}");
                assert_eq!(last.retry_after_ms, Some(ERROR_RETRY_SECONDS as u64 * 1000), "{case}");
                assert!(progress.check.is_none() && progress.work.is_none(), "{case}: nothing is left building");
                assert_eq!(generation(&store), 1, "{case}: the rest is published");
                assert_eq!(rows_of(&store, source), 0, "{case}: the failed source has nothing on a first sync");
                assert_eq!(store.status().unwrap().items, LIBRARY_ROWS - library_rows(source), "{case}");
                assert!(!marked(&store, source), "{case}: and no mark");

                let before = remote.calls().len();
                let reports = sync(&remote, &store, &mut progress, NOW + ERROR_RETRY_SECONDS);
                assert_eq!(marks_read(&calls_since(&remote, before)), 5, "{case}: the next round reads all five marks");
                assert!(reports.last().unwrap().error.is_none(), "{case}");
                assert_eq!(store.status().unwrap().items, LIBRARY_ROWS, "{case}: and fetches the source whole");
                assert_eq!(generation(&store), 2, "{case}");
            }
        }
    }

    #[test]
    fn a_failed_source_keeps_its_previous_rows() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        remote.lock().tracks.insert(0, track(900));
        // Another source that changed makes the round publish.
        remote.lock().albums.insert(0, album(450));
        remote.fail("favorites:tracks:500", refused());

        let last = sync(&remote, &store, &mut progress, NOW + FRESH_SECONDS).pop().unwrap();
        assert_eq!(last.error.as_deref(), Some("This account cannot access this content."));
        assert_eq!(generation(&store), 2);
        assert_eq!(rows_of(&store, Source::Tracks), 900, "the tracks of the copy stay, not the 500 read this round");
        assert!(!lists(&store, View::Tracks, "track:3900"));
        assert_eq!(rows_of(&store, Source::Albums), 451, "the album saved since is published");
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS + 1);
        assert!(!marked(&store, Source::Tracks));

        let last = sync(&remote, &store, &mut progress, NOW + FRESH_SECONDS + ERROR_RETRY_SECONDS).pop().unwrap();
        assert!(last.error.is_none());
        assert_eq!(rows_of(&store, Source::Tracks), 901);
        assert!(store.marks().unwrap().contains(&(Source::Tracks, 901, "3900".to_string())));
    }

    #[test]
    fn a_404_on_a_subfolder_is_an_empty_folder() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(nested_folders());
        remote.fail(&format!("folder:{}:0", uuid(3)), failure(404, "This item is no longer available."));
        let mut progress = Progress::default();
        let reports = sync(&remote, &store, &mut progress, NOW);
        assert!(reports.iter().all(|report| report.error.is_none()), "{reports:?}");
        assert_eq!(generation(&store), 1);
        assert_eq!(count(&store, View::Playlists, &Filters::default(), Order::Title), 123, "every other folder's playlists");
        assert!(marked(&store, Source::Playlists));
    }

    #[test]
    fn a_404_on_the_root_folder_fails_the_playlists_alone() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        remote.fail("folder:root:0", failure(404, "This item is no longer available."));
        let mut progress = Progress::default();
        let last = sync(&remote, &store, &mut progress, NOW).pop().unwrap();
        assert_eq!(last.error.as_deref(), Some("This item is no longer available."));
        assert_eq!(rows_of(&store, Source::Playlists), 0);
        assert_eq!(generation(&store), 1);
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS - 60);
    }

    /// After a store failure: the round is dropped with the one text, waits
    /// ten seconds, and leaves nothing building.
    fn expect_dropped(report: &StepReport, progress: &Progress, store: &Store, building: Option<i64>, case: &str) {
        assert_eq!(report.error.as_deref(), Some(NOT_SAVED), "{case}");
        assert_eq!(report.retry_after_ms, Some(ERROR_RETRY_SECONDS as u64 * 1000), "{case}");
        assert!(!report.updating, "{case}");
        assert!(progress.check.is_none() && progress.work.is_none(), "{case}: no round is left");
        if let Some(building) = building {
            assert_eq!(store.count(building).unwrap(), 0, "{case}: the generation being built is dropped");
        }
    }

    #[test]
    fn store_failures_discard_with_the_fixed_text_at_every_call() {
        let has_error = |report: &StepReport, _: &Progress| report.error.is_some();
        // Reading the copy's state: with no round, mid-check and mid-download.
        {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            let mut progress = Progress::default();
            sync(&remote, &store, &mut progress, NOW);
            store.fail_next("status", disk_error());
            let report = step(&remote, &store, &mut progress, NOW + 10);
            expect_dropped(&report, &progress, &store, None, "status with no round");
            assert_eq!(generation(&store), 1, "the published copy stays");
        }
        {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            remote.fail("mark:albums", server());
            let mut progress = Progress::default();
            step(&remote, &store, &mut progress, NOW);
            assert!(progress.check.is_some());
            store.fail_next("status", disk_error());
            let report = step(&remote, &store, &mut progress, NOW + SERVER_RETRY_SECONDS);
            expect_dropped(&report, &progress, &store, None, "status mid-check");
        }
        {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            let mut progress = Progress::default();
            step_until(&remote, &store, &mut progress, NOW, |_, progress| progress.work.is_some());
            let building = progress.work.as_ref().unwrap().generation;
            store.fail_next("status", disk_error());
            let report = step(&remote, &store, &mut progress, NOW);
            expect_dropped(&report, &progress, &store, Some(building), "status mid-download");
        }
        // Every other call of a first sync.
        for operation in ["marks", "begin", "ingest", "put_folders", "publish"] {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            let mut progress = Progress::default();
            store.fail_next(operation, disk_error());
            let report = step_until(&remote, &store, &mut progress, NOW, has_error);
            let building = (operation != "marks" && operation != "begin").then_some(1);
            expect_dropped(&report, &progress, &store, building, operation);
            assert_eq!(generation(&store), 0, "{operation}");
        }
        // The calls of a round over a copy.
        for operation in ["touch", "copy_source"] {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            let mut progress = Progress::default();
            sync(&remote, &store, &mut progress, NOW);
            if operation == "copy_source" {
                remote.lock().tracks.insert(0, track(900));
            }
            store.fail_next(operation, disk_error());
            let report = step_until(&remote, &store, &mut progress, NOW + FRESH_SECONDS, has_error);
            let building = (operation == "copy_source").then_some(2);
            expect_dropped(&report, &progress, &store, building, operation);
            assert_eq!(generation(&store), 1, "{operation}: the published copy stays");
            assert_eq!(store.status().unwrap().items, LIBRARY_ROWS, "{operation}");
        }
    }

    #[test]
    fn limits_fail_their_source_and_back_off() {
        // Over the limit at the mark and in a page's total: each round fails
        // the source again, ten then twenty seconds apart.
        for in_mark in [true, false] {
            let case = if in_mark { "mark" } else { "page" };
            let (_folder, store) = open();
            let huge = Huge { remote: FakeRemote::new(library()), in_mark };
            let mut progress = Progress::default();
            let first = sync(&huge, &store, &mut progress, NOW).pop().unwrap();
            assert_eq!(first.error.as_deref(), Some(TOO_LARGE), "{case}");
            assert_eq!(first.retry_after_ms, Some(10_000), "{case}");
            assert!(progress.work.is_none(), "{case}");
            assert_eq!(rows_of(&store, Source::Albums), 0, "{case}");
            assert_eq!(store.status().unwrap().items, LIBRARY_ROWS - 450, "{case}: the rest is published");
            let second = sync(&huge, &store, &mut progress, NOW + 10).pop().unwrap();
            assert_eq!(second.error.as_deref(), Some(TOO_LARGE), "{case}");
            assert_eq!(second.retry_after_ms, Some(20_000), "{case}: the next wait doubles");
        }
        // 100,000 entries of a listing that never ends.
        {
            let (_folder, store) = open();
            let endless = Endless(FakeRemote::new(library()));
            let mut progress = Progress::default();
            let last = sync(&endless, &store, &mut progress, NOW).pop().unwrap();
            assert_eq!(last.error.as_deref(), Some(TOO_LARGE));
            assert_eq!(last.retry_after_ms, Some(10_000));
            assert_eq!(rows_of(&store, Source::Mixes), 0);
            assert_eq!(store.status().unwrap().items, LIBRARY_ROWS - 30);
        }
        // More folders than a copy keeps.
        {
            let (_folder, store) = open();
            let mut fake = library();
            fake.folders.insert(ROOT.to_string(), (1..=MAX_FOLDERS + 1).map(folder).collect());
            let remote = FakeRemote::new(fake);
            let mut progress = Progress::default();
            let last = sync(&remote, &store, &mut progress, NOW).pop().unwrap();
            assert_eq!(last.error.as_deref(), Some(TOO_MANY_FOLDERS));
            assert_eq!(last.retry_after_ms, Some(10_000));
            assert_eq!(rows_of(&store, Source::Playlists), 0);
            assert!(store.folders().unwrap().is_empty(), "no folder of the failed walk is kept");
            assert_eq!(store.status().unwrap().items, LIBRARY_ROWS - 60);
        }
    }

    #[test]
    fn a_third_restart_in_a_row_backs_off() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        for _ in 0..MAX_RESTARTS {
            store.fail_next("ingest", Failure::new(INTERRUPTED));
        }
        let mut progress = Progress::default();
        let report = step_until(&remote, &store, &mut progress, NOW, |report, _| report.error.is_some());
        assert_eq!(report.error.as_deref(), Some(INTERRUPTED));
        assert_eq!(report.retry_after_ms, Some(ERROR_RETRY_SECONDS as u64 * 1000));
        assert!(!report.updating);
        assert_eq!(marks_read(&remote.calls()), 15, "three rounds started, no more");

        let reports = sync(&remote, &store, &mut progress, NOW + ERROR_RETRY_SECONDS);
        assert!(reports.last().unwrap().error.is_none());
        assert_ne!(generation(&store), 0);
        assert_eq!(progress.restarts, 0, "a publish resets the count");
        store.fail_next("ingest", Failure::new(INTERRUPTED));
        progress.dirty(Source::Albums);
        let reports = sync(&remote, &store, &mut progress, NOW + ERROR_RETRY_SECONDS);
        assert!(reports.iter().all(|report| report.error.is_none()), "one more restart is only a restart: {reports:?}");
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS);
    }

    // Lists that end short.

    #[test]
    fn an_empty_favorites_page_before_its_total_ends_the_source() {
        // Tidal's total counts entries it never pages, such as unavailable ones.
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        remote.lock().short.push("favorites:tracks:500".to_string());
        let mut progress = Progress::default();
        let last = sync(&remote, &store, &mut progress, NOW).pop().unwrap();
        assert!(last.error.is_none(), "{last:?}");
        assert!(last.retry_after_ms.is_none(), "{last:?}");
        assert_eq!(rows_of(&store, Source::Tracks), 500, "what the pages listed is published");
        assert!(marked(&store, Source::Tracks), "the source ended normally");
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS - 400);
        assert_eq!(times(&remote.calls(), "favorites:tracks:500"), 1, "the empty page is asked once");
        assert_eq!(times(&remote.calls(), "favorites:tracks:1000"), 1, "the page after it is asked once, and is empty too");
    }

    #[test]
    fn an_empty_favorites_page_before_its_total_asks_the_next_page_once() {
        // A gap Tidal leaves in the list: the page after it goes on.
        let (_folder, store) = open();
        let mut fake = library();
        fake.tracks = (0..1600).map(track).collect();
        fake.short.push("favorites:tracks:500".to_string());
        let remote = FakeRemote::new(fake);
        let mut progress = Progress::default();
        // The step that met the empty page asks nothing more.
        let mut met = None;
        for _ in 0..50 {
            let report = step(&remote, &store, &mut progress, NOW);
            if remote.calls().last().is_some_and(|call| call == "favorites:tracks:500") {
                met = Some(report);
                break;
            }
        }
        let met = met.expect("the empty page is asked");
        assert!(met.updating, "{met:?}");
        let before = remote.calls().len();
        step(&remote, &store, &mut progress, NOW);
        assert_eq!(remote.calls().get(before).map(String::as_str), Some("favorites:tracks:1000"),
            "the next step asks one page further");
        let last = sync(&remote, &store, &mut progress, NOW).pop().unwrap();
        assert!(last.error.is_none(), "{last:?}");
        assert_eq!(rows_of(&store, Source::Tracks), 1100, "the list goes on after the gap");
        assert!(marked(&store, Source::Tracks), "the source ended normally");
        let calls = remote.calls();
        for page in ["favorites:tracks:500", "favorites:tracks:1000", "favorites:tracks:1500"] {
            assert_eq!(times(&calls, page), 1, "{page}");
        }
    }

    #[test]
    fn a_favorites_answer_without_a_total_is_broken() {
        // On a first sync the source is not published empty as if complete.
        {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            remote.lock().hollow.push("favorites:albums:0".to_string());
            let mut progress = Progress::default();
            let last = sync(&remote, &store, &mut progress, NOW).pop().unwrap();
            assert_eq!(last.error.as_deref(), Some(INCOMPLETE));
            assert!(!marked(&store, Source::Albums), "no mark claims the empty list");
        }
        // Over a copy, a mark and a page that say nothing each keep the copy's albums.
        for hollow in ["mark:albums", "favorites:albums:0"] {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            let mut progress = Progress::default();
            sync(&remote, &store, &mut progress, NOW);
            remote.lock().albums.insert(0, album(450));
            remote.lock().hollow.push(hollow.to_string());
            let last = sync(&remote, &store, &mut progress, NOW + FRESH_SECONDS).pop().unwrap();
            assert_eq!(last.error.as_deref(), Some(INCOMPLETE), "{hollow}");
            assert_eq!(rows_of(&store, Source::Albums), 450, "{hollow}: the albums the copy had stay");
            assert!(!store.marks().unwrap().contains(&(Source::Albums, 451, "1450".to_string())), "{hollow}");
        }
    }

    #[test]
    fn a_source_that_shrinks_mid_round_ends_on_its_new_total() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        step_until(&remote, &store, &mut progress, NOW, |_, _| remote.calls().contains(&"favorites:tracks:0".to_string()));
        remote.lock().tracks.truncate(400);
        let reports = sync(&remote, &store, &mut progress, NOW);
        assert!(reports.iter().all(|report| report.error.is_none()), "{reports:?}");
        assert_eq!(times(&remote.calls(), "favorites:tracks:500"), 1);
        assert_eq!(generation(&store), 1);
    }

    // Waits.

    #[test]
    fn nothing_is_asked_inside_any_wait() {
        for (name, interruption) in holding() {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            remote.fail("mark:albums", interruption);
            let mut progress = Progress::default();
            step(&remote, &store, &mut progress, NOW);
            expect_wait(&remote, &store, &mut progress, NOW, "mark:albums", name);
        }
        for (name, refusal) in [("403", refused()), ("unreadable", unreadable())] {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            remote.fail("mark:albums", refusal);
            let mut progress = Progress::default();
            sync(&remote, &store, &mut progress, NOW);
            expect_wait(&remote, &store, &mut progress, NOW, "mark:albums", name);
        }
        {
            let (_folder, store) = open();
            let huge = Huge { remote: FakeRemote::new(library()), in_mark: true };
            let mut progress = Progress::default();
            sync(&huge, &store, &mut progress, NOW);
            expect_wait(&huge, &store, &mut progress, NOW, "mark:albums", "limit");
        }
        {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            store.fail_next("begin", disk_error());
            let mut progress = Progress::default();
            step(&remote, &store, &mut progress, NOW);
            expect_wait(&remote, &store, &mut progress, NOW, "mark:albums", "local");
        }
    }

    /// The waits of `failure` at the first mark, failing each time it is asked.
    fn waits_of(failure: &Failure, times: usize) -> Vec<u64> {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        let mut now = NOW;
        let mut waits = Vec::new();
        for _ in 0..times {
            remote.fail("mark:albums", failure.clone());
            let report = step(&remote, &store, &mut progress, now);
            let wait = report.retry_after_ms.expect("a wait") / 1000;
            waits.push(wait);
            now += wait as i64;
        }
        waits
    }

    #[test]
    fn server_waits_double_to_five_minutes_and_reset_on_any_answer() {
        assert_eq!(waits_of(&server(), 7), [10, 20, 40, 80, 160, 300, 300]);
        // An answer in the round resets them.
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        remote.fail("mark:albums", server());
        remote.fail("mark:albums", server());
        step(&remote, &store, &mut progress, NOW);
        assert_eq!(step(&remote, &store, &mut progress, NOW + 10).retry_after_ms, Some(20_000));
        remote.fail("favorites:tracks:500", server());
        step(&remote, &store, &mut progress, NOW + 30);
        let report = step(&remote, &store, &mut progress, NOW + 30);
        assert_eq!(report.retry_after_ms, Some(10_000), "after an answer the waits start over");
        // A picture's answer resets them too.
        let (_folder, store) = open();
        let remote = FakeRemote::new(pictureless(1));
        remote.fail("cover:2000", bare_limited());
        let mut progress = Progress::default();
        let report = sync(&remote, &store, &mut progress, NOW).pop().unwrap();
        assert_eq!(report.retry_after_ms, Some(2000), "a limited picture makes every request wait");
        step(&remote, &store, &mut progress, NOW + 2);
        assert_eq!(store.artwork("2000").unwrap().and_then(|artwork| artwork.image).as_deref(), Some(COVER));
        remote.fail("mark:albums", server());
        progress.dirty(Source::Albums);
        let report = step(&remote, &store, &mut progress, NOW + 2);
        assert_eq!(report.retry_after_ms, Some(10_000), "the picture's answer started the waits over");
    }

    #[test]
    fn unreached_waits_double_to_a_minute_and_reset_on_any_answer() {
        assert_eq!(waits_of(&unreachable(), 7), [2, 4, 8, 16, 32, 60, 60]);
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        remote.fail("mark:albums", unreachable());
        remote.fail("mark:albums", unreachable());
        step(&remote, &store, &mut progress, NOW);
        assert_eq!(step(&remote, &store, &mut progress, NOW + 2).retry_after_ms, Some(4000));
        remote.fail("favorites:tracks:500", unreachable());
        step(&remote, &store, &mut progress, NOW + 6);
        let report = step(&remote, &store, &mut progress, NOW + 6);
        assert_eq!(report.retry_after_ms, Some(2000), "after an answer the waits start over");
    }

    #[test]
    fn a_bare_limit_backs_off_and_a_hinted_one_is_obeyed() {
        assert_eq!(waits_of(&bare_limited(), 10), [2, 4, 8, 16, 32, 64, 128, 256, 300, 300]);
        for (hint, seconds) in [(1, 1), (1000, 1), (7000, 7), (3_600_000, 3600), (90_000_000, 3600)] {
            assert_eq!(waits_of(&limited(hint), 3), [seconds; 3], "a hint of {hint} ms");
        }
    }

    #[test]
    fn round_failures_back_off_until_a_publish_or_touch() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        // Tidal keeps refusing one source: each round fails it again, and the
        // marks that answer in between do not reset the waits.
        let mut now = NOW + FRESH_SECONDS;
        let mut waits = Vec::new();
        for _ in 0..7 {
            remote.fail("mark:albums", refused());
            let last = sync(&remote, &store, &mut progress, now).pop().unwrap();
            let wait = last.retry_after_ms.expect("a wait") / 1000;
            waits.push(wait);
            now += wait as i64;
        }
        assert_eq!(waits, [10, 20, 40, 80, 160, 300, 300]);
        // A round that finds nothing to fail resets them.
        progress.dirty_sources.clear();
        let clean = sync(&remote, &store, &mut progress, now + FRESH_SECONDS).pop().unwrap();
        assert!(clean.error.is_none() && clean.retry_after_ms.is_none());
        remote.fail("mark:albums", refused());
        let last = sync(&remote, &store, &mut progress, now + 2 * FRESH_SECONDS).pop().unwrap();
        assert_eq!(last.retry_after_ms, Some(10_000));
    }

    #[test]
    fn an_account_failure_waits_thirty_seconds() {
        assert_eq!(waits_of(&signed_out(), 4), [30, 30, 30, 30]);
        assert_eq!(waits_of(&no_session(), 2), [30, 30]);
    }

    #[test]
    fn a_wait_starts_when_the_failure_arrives() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        remote.lock().slow = Some(("mark:albums".to_string(), Duration::from_millis(1200)));
        remote.fail("mark:albums", server());
        let mut progress = Progress::default();
        let report = step(&remote, &store, &mut progress, NOW);
        assert_eq!(report.retry_after_ms, Some(11_000), "the ten seconds start a second into the step");
        remote.lock().slow = None;
        let before = remote.calls().len();
        step(&remote, &store, &mut progress, NOW + 10);
        assert_eq!(remote.calls().len(), before);
        step(&remote, &store, &mut progress, NOW + 11);
        assert_eq!(remote.calls().get(before).map(String::as_str), Some("mark:albums"));
    }

    #[test]
    fn the_reported_wait_is_when_the_next_request_may_start() {
        for (name, interruption) in holding() {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            remote.fail("favorites:artists:0", interruption);
            let mut progress = Progress::default();
            let failed = step_until(&remote, &store, &mut progress, NOW, |report, _| report.retry_after_ms.is_some());
            let end = NOW + (failed.retry_after_ms.unwrap() / 1000) as i64;
            let later = step(&remote, &store, &mut progress, NOW + 1);
            assert_eq!(later.retry_after_ms, Some((end - NOW - 1) as u64 * 1000), "{name}");
            let calls = remote.calls().len();
            let left = later.retry_after_ms.unwrap() as i64 / 1000;
            step(&remote, &store, &mut progress, NOW + left);
            assert_eq!(remote.calls().len(), calls, "{name}: a second early asks nothing");
            step(&remote, &store, &mut progress, NOW + 1 + left);
            assert_eq!(remote.calls().get(calls).map(String::as_str), Some("favorites:artists:0"), "{name}");
        }
    }

    #[test]
    fn a_clock_moved_back_does_not_stretch_a_wait() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        remote.fail("mark:albums", server());
        let mut progress = Progress::default();
        step(&remote, &store, &mut progress, NOW);
        let back = NOW - 3600;
        let before = remote.calls().len();
        let report = step(&remote, &store, &mut progress, back);
        assert_eq!(report.retry_after_ms, Some(10_000), "the wait is no longer than it was");
        step(&remote, &store, &mut progress, back + 9);
        assert_eq!(remote.calls().len(), before);
        step(&remote, &store, &mut progress, back + 10);
        assert_eq!(remote.calls().get(before).map(String::as_str), Some("mark:albums"));
    }

    // Force, dirty sources and refreshes owed.

    #[test]
    fn force_skips_every_wait_but_a_limit() {
        let held = [("503", server()), ("unreached", unreachable()), ("late", late()), ("401", signed_out()),
            ("limited", limited(60_000))];
        for (name, interruption) in held {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            remote.fail("mark:albums", interruption);
            let mut progress = Progress::default();
            step(&remote, &store, &mut progress, NOW);
            let before = remote.calls().len();
            forced(&remote, &store, &mut progress, NOW + 1);
            if name == "limited" {
                assert_eq!(remote.calls().len(), before, "a Refresh still waits for Tidal's limit");
            } else {
                assert_eq!(remote.calls().get(before).map(String::as_str), Some("mark:albums"), "{name}");
            }
        }
        for (name, refusal) in [("403", refused()), ("unreadable", unreadable())] {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            remote.fail("mark:albums", refusal);
            let mut progress = Progress::default();
            sync(&remote, &store, &mut progress, NOW);
            let before = remote.calls().len();
            forced(&remote, &store, &mut progress, NOW + 1);
            assert_eq!(remote.calls().get(before).map(String::as_str), Some("mark:albums"), "{name}");
        }
        {
            let (_folder, store) = open();
            let huge = Huge { remote: FakeRemote::new(library()), in_mark: true };
            let mut progress = Progress::default();
            sync(&huge, &store, &mut progress, NOW);
            let before = huge.remote.calls().len();
            forced(&huge, &store, &mut progress, NOW + 1);
            assert_eq!(huge.remote.calls().get(before).map(String::as_str), Some("mark:albums"), "limit");
        }
        {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            store.fail_next("begin", disk_error());
            let mut progress = Progress::default();
            step(&remote, &store, &mut progress, NOW);
            let before = remote.calls().len();
            forced(&remote, &store, &mut progress, NOW + 1);
            assert_eq!(remote.calls().get(before).map(String::as_str), Some("mark:albums"), "local");
        }
    }

    #[test]
    fn force_does_not_reset_any_backoff() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        remote.fail("mark:albums", server());
        remote.fail("mark:albums", server());
        let mut progress = Progress::default();
        step(&remote, &store, &mut progress, NOW);
        let report = forced(&remote, &store, &mut progress, NOW + 1);
        assert_eq!(report.retry_after_ms, Some(20_000), "the forced retry failed again and waits longer");
    }

    #[test]
    fn a_forced_round_that_fails_is_owed_after_its_wait() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        remote.fail("mark:albums", refused());
        forced(&remote, &store, &mut progress, NOW + 10);
        let failed = sync(&remote, &store, &mut progress, NOW + 10).pop().unwrap();
        assert_eq!(failed.retry_after_ms, Some(10_000));
        let before = remote.calls().len();
        step(&remote, &store, &mut progress, NOW + 20);
        assert_eq!(remote.calls().get(before).map(String::as_str), Some("mark:albums"),
            "an unforced page request checks again once the wait ends");
    }

    #[test]
    fn dirty_sources_survive_a_discard() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        progress.dirty(Source::Albums);
        store.fail_next("ingest", disk_error());
        let dropped = step(&remote, &store, &mut progress, NOW + 10);
        assert_eq!(dropped.error.as_deref(), Some(NOT_SAVED));
        let before = remote.calls().len();
        sync(&remote, &store, &mut progress, NOW + 20);
        assert_eq!(times(&calls_since(&remote, before), "favorites:albums:0"), 1,
            "the dirty source is downloaded although its marks did not move");
        assert_eq!(generation(&store), 3, "the dropped generation 2 is not reused");
    }

    #[test]
    fn a_discard_does_not_force_sources_that_did_not_change() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        remote.lock().tracks.insert(0, track(900));
        store.fail_next("ingest", disk_error());
        let dropped = step(&remote, &store, &mut progress, NOW + FRESH_SECONDS + 1);
        assert_eq!(dropped.error.as_deref(), Some(NOT_SAVED));
        remote.lock().tracks.remove(0);
        let before = remote.calls().len();
        sync(&remote, &store, &mut progress, NOW + FRESH_SECONDS + 11);
        let calls = calls_since(&remote, before);
        assert_eq!(calls.len(), 5, "only the marks are read: {calls:?}");
        assert_eq!(generation(&store), 1);
        assert_eq!(store.status().unwrap().checked_at, NOW + FRESH_SECONDS + 11, "the check is recorded");
    }

    // What a step reports.

    #[test]
    fn a_held_round_reports_updating_and_the_remaining_wait() {
        for (name, interruption) in holding() {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            remote.fail("favorites:tracks:500", interruption);
            let mut progress = Progress::default();
            let report = step_until(&remote, &store, &mut progress, NOW, |report, _| report.retry_after_ms.is_some());
            let wait = report.retry_after_ms.unwrap();
            assert!(report.updating, "{name}");
            let later = step(&remote, &store, &mut progress, NOW + 1);
            assert!(later.updating, "{name}");
            assert_eq!(later.retry_after_ms, Some(wait - 1000), "{name}");
        }
    }

    #[test]
    fn a_round_error_reports_updating_false_even_with_work_owed() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        remote.lock().tracks.insert(0, track(900));
        remote.fail("favorites:tracks:0", refused());
        step_until(&remote, &store, &mut progress, NOW + FRESH_SECONDS,
            |_, progress| progress.work.as_ref().is_some_and(|work| !work.failed.is_empty()));
        // A change and a Refresh arrive while the round runs.
        progress.dirty(Source::Albums);
        let report = forced(&remote, &store, &mut progress, NOW + FRESH_SECONDS);
        assert_eq!(generation(&store), 1, "the round ended: its one changed source failed, so nothing was republished");
        assert!(progress.work.is_none() && progress.check.is_none(), "the round ended");
        assert!(!report.updating);
        assert_eq!(report.error.as_deref(), Some("This account cannot access this content."));
        assert_eq!(report.retry_after_ms, Some(10_000));
        assert!(progress.again && progress.dirty_sources.contains(&Source::Albums), "the work owed stays owed");
    }

    #[test]
    fn transient_failures_never_report_an_error_with_a_copy() {
        for (name, interruption) in [("limited", limited(3_600_000)), ("503", server()), ("unreached", unreachable()),
            ("late", late())] {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            let mut progress = Progress::default();
            sync(&remote, &store, &mut progress, NOW);
            let start = NOW + FRESH_SECONDS;
            let mut now = start;
            while now < start + 7200 {
                remote.fail("mark:albums", interruption.clone());
                let report = step(&remote, &store, &mut progress, now);
                assert!(report.error.is_none(), "{name} at +{}: {report:?}", now - start);
                let inside = step(&remote, &store, &mut progress, now + 1);
                assert!(inside.error.is_none(), "{name} at +{}: {inside:?}", now + 1 - start);
                now += report.retry_after_ms.map_or(1, |ms| (ms / 1000) as i64);
            }
        }
    }

    #[test]
    fn a_first_sync_says_why_it_is_blocked_after_thirty_seconds() {
        let cases = [(limited(1000), BLOCKED_LIMITED), (server(), BLOCKED_SERVER), (unreachable(), BLOCKED_UNREACHED),
            (late(), BLOCKED_UNREACHED)];
        for (interruption, text) in cases {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            let mut progress = Progress::default();
            let mut now = NOW;
            let last = loop {
                remote.fail("mark:albums", interruption.clone());
                let report = step(&remote, &store, &mut progress, now);
                let blocked = now - NOW >= BLOCKED_SECONDS;
                assert_eq!(report.error.as_deref(), blocked.then_some(text), "{text} at +{}", now - NOW);
                if blocked {
                    break report;
                }
                now += report.retry_after_ms.unwrap() as i64 / 1000;
            };
            now += last.retry_after_ms.unwrap() as i64 / 1000;
            let answered = step(&remote, &store, &mut progress, now);
            assert!(answered.error.is_none(), "{text}: the first answer clears it");
        }
    }

    #[test]
    fn the_first_report_of_a_streak_never_carries_an_error() {
        for (name, interruption) in [("limited", limited(1000)), ("503", server()), ("unreached", unreachable()),
            ("late", late())] {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            remote.fail("mark:albums", interruption.clone());
            let mut progress = Progress::default();
            let report = step(&remote, &store, &mut progress, NOW);
            assert!(report.error.is_none(), "{name}");
            // A streak that starts after an answer, long after the first one, starts clean too.
            remote.fail("favorites:tracks:500", interruption);
            let report = step_until(&remote, &store, &mut progress, NOW + 40,
                |_, _| remote.calls().contains(&"favorites:tracks:500".to_string()));
            assert!(report.error.is_none(), "{name}: {report:?}");
            assert!(report.retry_after_ms.is_some(), "{name}");
        }
    }

    #[test]
    fn round_errors_last_until_a_publish_or_touch() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        remote.fail("favorites:artists:0", refused());
        progress.dirty(Source::Artists);
        let failed = sync(&remote, &store, &mut progress, NOW + 10).pop().unwrap();
        let text = Some("This account cannot access this content.".to_string());
        assert_eq!(failed.error, text);
        // The next round answers over several steps before it publishes.
        remote.lock().albums.insert(0, album(450));
        remote.lock().tracks.insert(0, track(900));
        let reports = sync(&remote, &store, &mut progress, NOW + 20);
        let (published, before) = reports.split_last().unwrap();
        assert!(!before.is_empty(), "the round takes several steps");
        assert!(before.iter().all(|report| report.error == text), "answers do not clear it: {reports:?}");
        assert!(published.error.is_none(), "the publish does");
        // A touch clears it as well.
        remote.fail("mark:albums", refused());
        let failed = sync(&remote, &store, &mut progress, NOW + 20 + FRESH_SECONDS).pop().unwrap();
        assert_eq!(failed.error, text);
        progress.dirty_sources.clear();
        let touched = sync(&remote, &store, &mut progress, NOW + 20 + 2 * FRESH_SECONDS).pop().unwrap();
        assert!(touched.error.is_none());
        assert_eq!(store.status().unwrap().checked_at, NOW + 20 + 2 * FRESH_SECONDS);
    }

    #[test]
    fn an_account_error_clears_on_the_next_answer() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        remote.fail("mark:albums", signed_out());
        let mut progress = Progress::default();
        let refused = step(&remote, &store, &mut progress, NOW);
        assert_eq!(refused.error.as_deref(), Some(SIGN_IN_AGAIN));
        assert!(refused.updating, "the round waits for the account");
        let answered = step(&remote, &store, &mut progress, NOW + ACCOUNT_RETRY_SECONDS);
        assert!(answered.error.is_none());
        assert_eq!(generation(&store), 0, "before any publish");
    }

    #[test]
    fn offline_is_true_only_after_an_unreached_failure_until_an_answer() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        remote.fail("mark:albums", unreachable());
        assert!(step(&remote, &store, &mut progress, NOW).offline);
        remote.fail("mark:albums", limited(1000));
        assert!(!step(&remote, &store, &mut progress, NOW + 2).offline, "a status is an answer");
        remote.fail("mark:albums", unreachable());
        assert!(step(&remote, &store, &mut progress, NOW + 3).offline);
        remote.fail("mark:albums", late());
        assert!(step(&remote, &store, &mut progress, NOW + 7).offline, "a request that never left changes nothing");
        assert!(!step(&remote, &store, &mut progress, NOW + 9).offline, "the next answer clears it");
        // A picture that cannot be reached, with nothing owed.
        let (_folder, store) = open();
        let remote = FakeRemote::new(pictureless(1));
        remote.fail("cover:2000", unreachable());
        let mut progress = Progress::default();
        let last = sync(&remote, &store, &mut progress, NOW).pop().unwrap();
        assert!(remote.calls().contains(&"cover:2000".to_string()));
        assert!(!last.offline, "nothing owed: the copy is not offline");
        assert!(!step(&remote, &store, &mut progress, NOW + 1).offline);
    }

    #[test]
    fn a_lock_timeout_is_not_offline() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        remote.fail("mark:albums", late());
        let mut progress = Progress::default();
        let report = step(&remote, &store, &mut progress, NOW);
        assert!(!report.offline);
        assert_eq!(report.retry_after_ms, Some(LATE_RETRY_SECONDS as u64 * 1000));
        assert!(report.updating && progress.check.is_some(), "the round is held");
    }

    #[test]
    fn loaded_is_the_building_count_without_duplicates() {
        let (_folder, store) = open();
        let mut fake = library();
        // Tidal repeats the first hundred albums at the end of the list.
        let repeated: Vec<Value> = fake.albums[..100].to_vec();
        fake.albums.extend(repeated);
        let remote = FakeRemote::new(fake);
        let mut progress = Progress::default();
        for _ in 0..200 {
            let report = step(&remote, &store, &mut progress, NOW);
            if let Some(work) = &progress.work {
                assert_eq!(report.loaded, store.count(work.generation).unwrap());
            }
            if !report.updating {
                assert_eq!(report.loaded, LIBRARY_ROWS, "450 albums, not 550");
                assert_eq!(store.status().unwrap().items, LIBRARY_ROWS);
                return;
            }
        }
        panic!("the sync did not finish");
    }

    #[test]
    fn a_failure_never_zeroes_loaded() {
        // A dropped round with a copy reports the copy's rows.
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        store.fail_next("touch", disk_error());
        let dropped = step(&remote, &store, &mut progress, NOW + FRESH_SECONDS);
        assert_eq!(dropped.error.as_deref(), Some(NOT_SAVED));
        assert_eq!(dropped.loaded, LIBRARY_ROWS);
        // A restart mid-round reports what the round had built.
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        let built = step_until(&remote, &store, &mut progress, NOW, |_, progress| progress.work.is_some()).loaded;
        assert!(built > 0);
        store.begin().unwrap();
        let restarted = step(&remote, &store, &mut progress, NOW);
        assert!(progress.check.is_some(), "the round checks again");
        assert_eq!(restarted.loaded, built);
    }

    // Publishing.

    #[test]
    fn marks_are_recorded_with_the_publish_or_not_at_all() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        let marks = store.marks().unwrap();
        remote.lock().tracks.insert(0, track(900));
        store.fail_next("publish", disk_error());
        let report = step_until(&remote, &store, &mut progress, NOW + FRESH_SECONDS, |report, _| report.error.is_some());
        assert_eq!(report.error.as_deref(), Some(NOT_SAVED));
        assert_eq!(generation(&store), 1);
        assert_eq!(store.marks().unwrap(), marks, "the marks are those of the copy still published");
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS);
    }

    #[test]
    fn a_reverted_change_is_never_left_in_the_copy() {
        // A publish that fails leaves the old copy and its old marks: once the
        // change is undone on Tidal, the check finds nothing to fetch.
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        remote.lock().tracks.insert(0, track(900));
        store.fail_next("publish", disk_error());
        step_until(&remote, &store, &mut progress, NOW + FRESH_SECONDS, |report, _| report.error.is_some());
        remote.lock().tracks.remove(0);
        sync(&remote, &store, &mut progress, NOW + FRESH_SECONDS + ERROR_RETRY_SECONDS);
        assert!(!lists(&store, View::Tracks, "track:3900"));
        assert_eq!(rows_of(&store, Source::Tracks), 900);
        // A publish that succeeds records the new marks with the new rows:
        // undoing the change moves them, and the next check fetches tracks.
        remote.lock().tracks.insert(0, track(900));
        let later = NOW + 3 * FRESH_SECONDS;
        sync(&remote, &store, &mut progress, later);
        assert!(lists(&store, View::Tracks, "track:3900"));
        remote.lock().tracks.remove(0);
        let before = remote.calls().len();
        sync(&remote, &store, &mut progress, later + FRESH_SECONDS);
        assert_eq!(times(&calls_since(&remote, before), "favorites:tracks:0"), 1);
        assert!(!lists(&store, View::Tracks, "track:3900"), "the row is gone");
        assert_eq!(rows_of(&store, Source::Tracks), 900);
    }

    #[test]
    fn a_publish_reports_no_error_and_the_published_count() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        let published = step_until(&remote, &store, &mut progress, NOW, |_, _| generation(&store) == 1);
        assert!(published.error.is_none());
        assert_eq!(published.loaded, store.status().unwrap().items);
        assert_eq!(published.retry_after_ms, None);
        assert!(!published.updating);
    }

    // Artist pictures.

    #[test]
    fn pictures_are_recorded_only_from_an_answer_about_the_artist() {
        let answers: [(&str, Option<Failure>, Option<Option<&str>>); 14] = [
            ("cover", None, Some(Some(COVER))),
            ("none", None, Some(None)),
            ("400", Some(failure(400, "Tidal could not complete the request.")), Some(None)),
            ("403", Some(refused()), Some(None)),
            ("404", Some(failure(404, "This item is no longer available.")), Some(None)),
            ("401", Some(signed_out()), None),
            ("no session", Some(no_session()), None),
            ("429", Some(limited(1000)), None),
            ("503", Some(server()), None),
            ("unreached", Some(unreachable()), None),
            ("late", Some(late()), None),
            ("redirect", Some(redirect()), None),
            ("unreadable", Some(unreadable()), None),
            ("timed out", Some(timed_out()), None),
        ];
        for (name, answer, recorded) in answers {
            let (_folder, store) = open();
            let mut fake = pictureless(1);
            if name == "none" {
                fake.covers.insert("2000".to_string(), None);
            }
            let remote = FakeRemote::new(fake);
            if let Some(failure) = answer {
                remote.fail("cover:2000", failure);
            }
            let mut progress = Progress::default();
            let last = sync(&remote, &store, &mut progress, NOW).pop().unwrap();
            assert!(remote.calls().contains(&"cover:2000".to_string()), "{name}");
            assert!(last.error.is_none() && !last.updating, "{name}");
            let artwork = store.artwork("2000").unwrap();
            match recorded {
                None => assert!(artwork.is_none(), "{name}: nothing is recorded"),
                Some(image) => {
                    let artwork = artwork.unwrap_or_else(|| panic!("{name}: the answer is recorded"));
                    assert_eq!(artwork.image.as_deref(), image, "{name}");
                    if image.is_none() {
                        assert_eq!(artwork.retry_at, NOW + ARTWORK_RETRY_SECONDS, "{name}: asked again in a week");
                    }
                }
            }
        }
    }

    #[test]
    fn an_artist_failing_on_tidals_side_is_skipped_for_ten_minutes() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(pictureless(3));
        remote.fail("cover:2000", failure(500, "Tidal could not complete the request."));
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        step(&remote, &store, &mut progress, NOW + SERVER_RETRY_SECONDS);
        let calls = remote.calls();
        assert_eq!(times(&calls, "cover:2001"), 1, "the others are looked up next");
        assert_eq!(times(&calls, "cover:2002"), 1);
        for later in [20, 300, ARTWORK_SKIP_SECONDS - 1] {
            step(&remote, &store, &mut progress, NOW + later);
            assert_eq!(times(&remote.calls(), "cover:2000"), 1, "not again at +{later}");
        }
        step(&remote, &store, &mut progress, NOW + 2 * ARTWORK_SKIP_SECONDS);
        assert_eq!(times(&remote.calls(), "cover:2000"), 2, "again after ten minutes");
        assert_eq!(store.artwork("2000").unwrap().and_then(|artwork| artwork.image).as_deref(), Some(COVER));
    }

    #[test]
    fn an_outage_costs_one_picture_request_per_picture_wait() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(pictureless(5));
        for _ in 0..5 {
            remote.fail("cover:", server());
        }
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        let covers = || remote.calls().iter().filter(|call| call.starts_with("cover:")).count();
        assert_eq!(covers(), 1);
        let mut now = NOW;
        for (asked, wait) in [(2, 10), (3, 20), (4, 40)] {
            step(&remote, &store, &mut progress, now + wait - 1);
            assert_eq!(covers(), asked - 1, "nothing inside the {wait} s wait");
            step(&remote, &store, &mut progress, now + wait);
            assert_eq!(covers(), asked, "one request when the {wait} s wait ends");
            now += wait;
        }
    }

    #[test]
    fn a_picture_failure_never_delays_a_round_except_a_limit() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(pictureless(1));
        remote.fail("cover:2000", server());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        progress.dirty(Source::Albums);
        let before = remote.calls().len();
        step(&remote, &store, &mut progress, NOW + 1);
        assert_eq!(remote.calls().get(before).map(String::as_str), Some("mark:albums"), "the round starts at once");

        let (_folder, store) = open();
        let remote = FakeRemote::new(pictureless(1));
        remote.fail("cover:2000", limited(5000));
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        progress.dirty(Source::Albums);
        let before = remote.calls().len();
        step(&remote, &store, &mut progress, NOW + 4);
        assert_eq!(remote.calls().len(), before, "a limit holds every request");
        step(&remote, &store, &mut progress, NOW + 5);
        assert_eq!(remote.calls().get(before).map(String::as_str), Some("mark:albums"));
    }

    #[test]
    fn a_picture_failure_sets_no_error_and_no_updating() {
        for failure in [signed_out(), limited(1000), server(), unreachable(), late(), unreadable()] {
            let (_folder, store) = open();
            let remote = FakeRemote::new(pictureless(1));
            remote.fail("cover:2000", failure.clone());
            let mut progress = Progress::default();
            let last = sync(&remote, &store, &mut progress, NOW).pop().unwrap();
            assert!(last.error.is_none() && !last.updating, "{}: {last:?}", failure.message);
            let next = step(&remote, &store, &mut progress, NOW + 1);
            assert!(next.error.is_none() && !next.updating, "{}: {next:?}", failure.message);
        }
    }

    // The token check.

    #[test]
    fn the_token_is_checked_only_before_a_request() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        let readies = remote.readies();
        step(&remote, &store, &mut progress, NOW + 10);
        assert_eq!(remote.readies(), readies, "a current copy with pictures resting asks nothing, not even the token");

        remote.fail("mark:albums", server());
        let made = remote.calls().len();
        step(&remote, &store, &mut progress, NOW + FRESH_SECONDS);
        assert_eq!(remote.readies(), readies + 1, "one check for a step that asks");
        assert_eq!(remote.lock().readies.last(), Some(&made), "before its first request");
        step(&remote, &store, &mut progress, NOW + FRESH_SECONDS + 5);
        assert_eq!(remote.readies(), readies + 1, "none inside a wait");

        let made = remote.calls().len();
        step(&remote, &store, &mut progress, NOW + FRESH_SECONDS + SERVER_RETRY_SECONDS);
        assert!(remote.calls().len() > made + 1, "the step asks several things");
        assert_eq!(remote.readies(), readies + 2, "with one token check");
        assert_eq!(remote.lock().readies.last(), Some(&made));
    }

    /// The token check's failures, and what each does: its class, the wait,
    /// whether the round says offline, and the error with a copy.
    fn token_table() -> Vec<(&'static str, Failure, Class, u64, bool, Option<&'static str>)> {
        vec![
            ("unreached", unreachable(), Class::Unreached, 2, true, None),
            ("400", failure(400, "Tidal could not complete the request."), Class::Account, 30, false, Some(SIGN_IN_AGAIN)),
            ("401", signed_out(), Class::Account, 30, false, Some(SIGN_IN_AGAIN)),
            ("signed off", Failure::new("Sign in to Tidal first.").code(-32001).outcome("no token"), Class::Account, 30, false,
                Some(SIGN_IN_AGAIN)),
            ("cancelled", Failure::new("This sign-in attempt was cancelled."), Class::Account, 30, false, Some(SIGN_IN_AGAIN)),
            ("503", server(), Class::Server, 10, false, None),
            ("429", limited(7000), Class::Limited, 7, false, None),
            ("unreadable", unreadable(), Class::Broken, 10, false, None),
            ("not saved", Failure::new("The account could not be saved."), Class::Local, 10, false, None),
        ]
    }

    #[test]
    fn token_failures_follow_the_token_table() {
        for (name, failure, class, wait, offline, error) in token_table() {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            let mut progress = Progress::default();
            sync(&remote, &store, &mut progress, NOW);
            remote.fail_token(failure.clone());
            let calls = remote.calls().len();
            let report = step(&remote, &store, &mut progress, NOW + FRESH_SECONDS);
            assert_eq!(classify(&failure, Phase::Token).class, class, "{name}");
            assert_eq!(remote.calls().len(), calls, "{name}: nothing is asked without a token");
            assert!(report.updating && progress.check.is_some(), "{name}: the round is held, not dropped");
            assert_eq!(report.retry_after_ms, Some(wait * 1000), "{name}");
            assert_eq!(report.offline, offline, "{name}");
            assert_eq!(report.error.as_deref(), error, "{name}");
        }
        // With no copy yet, a token that cannot be read or saved says so.
        for (failure, text) in [(unreadable(), "Tidal returned an unreadable response."),
            (Failure::new("The account could not be saved."), NOT_SAVED)] {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            remote.fail_token(failure);
            let mut progress = Progress::default();
            let report = step(&remote, &store, &mut progress, NOW);
            assert_eq!(report.error.as_deref(), Some(text));
            assert!(report.updating && progress.check.is_some());
        }
    }

    #[test]
    fn a_failing_token_is_tried_once_per_wait() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        for _ in 0..20 {
            remote.fail_token(signed_out());
        }
        let readies = remote.readies();
        for second in 0..20 {
            step(&remote, &store, &mut progress, NOW + FRESH_SECONDS + second);
        }
        assert_eq!(remote.readies(), readies + 1, "one check for twenty page requests inside the wait");
    }

    #[test]
    fn a_token_failure_never_discards_or_records() {
        for (name, failure, ..) in token_table() {
            // A generation being built survives it.
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            let mut progress = Progress::default();
            step_until(&remote, &store, &mut progress, NOW, |_, progress| progress.work.is_some());
            let building = progress.work.as_ref().unwrap().generation;
            remote.fail_token(failure.clone());
            step(&remote, &store, &mut progress, NOW);
            assert_eq!(progress.work.as_ref().map(|work| work.generation), Some(building), "{name}");
            settle(&remote, &store, &mut progress, NOW);
            assert_eq!(generation(&store), building, "{name}: the same generation publishes");
            assert_eq!(store.status().unwrap().items, LIBRARY_ROWS, "{name}");

            // Pictures waiting for a lookup are not recorded.
            let (_folder, store) = open();
            let remote = FakeRemote::new(pictureless(1));
            remote.fail("cover:2000", unreachable());
            let mut progress = Progress::default();
            sync(&remote, &store, &mut progress, NOW);
            remote.fail_token(failure.clone());
            let calls = remote.calls().len();
            step(&remote, &store, &mut progress, NOW + OFFLINE_RETRY_SECONDS);
            assert_eq!(remote.calls().len(), calls, "{name}");
            assert!(store.artwork("2000").unwrap().is_none(), "{name}: no picture recorded");
        }
    }

    // A sign-in that holds again, a change inside a failed round's wait,
    // pictures after a failed round, and a clock moved back.

    #[test]
    fn a_current_token_clears_the_sign_in_error() {
        for copy in [false, true] {
            for (name, busy) in [("503", server()), ("429", limited(5000))] {
                let (_folder, store) = open();
                let remote = FakeRemote::new(library());
                let mut progress = Progress::default();
                let mut now = NOW;
                if copy {
                    sync(&remote, &store, &mut progress, now);
                    now += FRESH_SECONDS;
                }
                remote.fail_token(signed_out());
                let signed_off = step(&remote, &store, &mut progress, now);
                assert_eq!(signed_off.error.as_deref(), Some(SIGN_IN_AGAIN), "{name}, copy {copy}");
                // The user signs in again, and Tidal is busy.
                remote.fail("mark:albums", busy);
                let readies = remote.readies();
                let held = step(&remote, &store, &mut progress, now + ACCOUNT_RETRY_SECONDS);
                assert_eq!(remote.readies(), readies + 1, "{name}, copy {copy}: the token was checked");
                assert!(held.updating && held.retry_after_ms.is_some(), "{name}, copy {copy}: the round waits: {held:?}");
                assert!(held.error.is_none(), "{name}, copy {copy}: the account is fine now: {held:?}");
            }
        }
    }

    #[test]
    fn a_change_of_the_users_own_ends_a_failed_rounds_wait() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        // Tidal keeps refusing the tracks until a round waits 300 s.
        let mut now = NOW + FRESH_SECONDS;
        loop {
            remote.fail("mark:tracks", refused());
            let last = sync(&remote, &store, &mut progress, now).pop().unwrap();
            let wait = (last.retry_after_ms.expect("a wait") / 1000) as i64;
            if wait == ERROR_CAP_SECONDS {
                break;
            }
            now += wait;
        }
        let before = remote.calls().len();
        step(&remote, &store, &mut progress, now + 1);
        assert_eq!(remote.calls().len(), before, "inside the wait nothing is asked");
        // A new favorite, a second into the wait.
        remote.lock().albums.insert(0, album(450));
        progress.dirty(Source::Albums);
        remote.fail("mark:tracks", refused());
        let reports = sync(&remote, &store, &mut progress, now + 1);
        let calls = calls_since(&remote, before);
        assert_eq!(marks_read(&calls), 5, "the change starts a round at once: {calls:?}");
        assert_eq!(times(&calls, "favorites:albums:0"), 1);
        assert_eq!(times(&calls, "favorites:artists:0"), 0, "a change is no refresh: the rest is not downloaded again");
        assert!(lists(&store, View::Albums, "album:1450"), "the new favorite shows up");
        assert_eq!(reports.last().unwrap().retry_after_ms, Some(ERROR_CAP_SECONDS as u64 * 1000), "the tracks still fail");

        // A limit Tidal set is waited for all the same.
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        remote.fail("mark:albums", limited(60_000));
        step(&remote, &store, &mut progress, NOW + FRESH_SECONDS);
        progress.dirty(Source::Albums);
        let before = remote.calls().len();
        step(&remote, &store, &mut progress, NOW + FRESH_SECONDS + 1);
        assert_eq!(remote.calls().len(), before, "a change does not end a limit");
        step(&remote, &store, &mut progress, NOW + FRESH_SECONDS + 60);
        assert_eq!(remote.calls().get(before).map(String::as_str), Some("mark:albums"));
    }

    /// A copy with no artists, then one without a picture added at Tidal.
    fn copy_then_pictureless_artist() -> (TempDir, Store, FakeRemote, Progress) {
        let (folder, store) = open();
        let remote = FakeRemote::new(pictureless(0));
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        remote.lock().artists.push(artist(0, false));
        remote.lock().covers.insert("2000".to_string(), Some(COVER.to_string()));
        (folder, store, remote, progress)
    }

    #[test]
    fn a_round_that_fails_a_source_leaves_its_spare_requests_to_pictures() {
        let (_folder, store, remote, mut progress) = copy_then_pictureless_artist();
        remote.fail("mark:albums", refused());
        // The refused mark ends its step; the next one ends the round. No
        // picture is looked up while a round runs, so any lookup comes from
        // the step that published.
        let refused_step = step(&remote, &store, &mut progress, NOW + FRESH_SECONDS);
        assert!(refused_step.updating && generation(&store) == 1, "the round goes on: {refused_step:?}");
        assert_eq!(times(&remote.calls(), "cover:2000"), 0);
        let report = step(&remote, &store, &mut progress, NOW + FRESH_SECONDS);
        assert_eq!(generation(&store), 2, "the round published the new artist");
        assert_eq!(report.error.as_deref(), Some("This account cannot access this content."));
        assert_eq!(report.retry_after_ms, Some(10_000), "the round failed the albums");
        assert_eq!(times(&remote.calls(), "cover:2000"), 1, "the step's spare requests look up the picture");
        assert_eq!(store.artwork("2000").unwrap().and_then(|artwork| artwork.image).as_deref(), Some(COVER));
    }

    #[test]
    fn a_limited_picture_after_a_failed_round_keeps_the_round_wait() {
        let (_folder, store, remote, mut progress) = copy_then_pictureless_artist();
        remote.fail("mark:albums", refused());
        remote.fail("cover:2000", limited(2000));
        let start = NOW + FRESH_SECONDS;
        // The refused mark ends its step; the next one publishes and looks up
        // the picture.
        step(&remote, &store, &mut progress, start);
        let report = step(&remote, &store, &mut progress, start);
        assert_eq!(generation(&store), 2, "the round published");
        assert_eq!(times(&remote.calls(), "cover:2000"), 1);
        assert_eq!(report.retry_after_ms, Some(10_000), "the round's wait stays");
        let before = remote.calls().len();
        forced(&remote, &store, &mut progress, start + 1);
        progress.dirty(Source::Albums);
        step(&remote, &store, &mut progress, start + 1);
        assert_eq!(remote.calls().len(), before, "inside the limit neither a refresh nor a change asks");
        step(&remote, &store, &mut progress, start + 5);
        assert_eq!(remote.calls().len(), before, "past the limit the round's wait still runs");
        forced(&remote, &store, &mut progress, start + 5);
        assert_eq!(remote.calls().get(before).map(String::as_str), Some("mark:albums"), "and a refresh ends it");
    }

    #[test]
    fn a_refresh_after_the_clock_moved_back_refetches_every_source() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        let before = remote.calls().len();
        forced(&remote, &store, &mut progress, NOW - 3600);
        let reports = sync(&remote, &store, &mut progress, NOW - 3600);
        assert!(reports.iter().all(|report| report.error.is_none()));
        let calls = calls_since(&remote, before);
        for page in ["favorites:albums:0", "favorites:artists:0", "favorites:tracks:0", "favorites:tracks:500",
                     "folder:root:0", "mixes:"] {
            assert_eq!(times(&calls, page), 1, "a copy downloaded in the future is downloaded again: {page}");
        }
        assert_eq!(generation(&store), 2);
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS);
        assert_eq!(store.downloaded_at().unwrap(), Some(NOW - 3600));
    }

    #[test]
    fn the_playlists_are_walked_again_once_their_last_walk_is_over_an_hour_old() {
        for (minutes, walked) in [(59, false), (61, true)] {
            let (_folder, store) = open();
            let remote = FakeRemote::new(library());
            let mut progress = Progress::default();
            sync(&remote, &store, &mut progress, NOW);
            assert_eq!(store.downloaded_at_of(Source::Playlists).unwrap(), Some(NOW));
            let later = NOW + minutes * 60;
            let before = remote.calls().len();
            let reports = sync(&remote, &store, &mut progress, later);
            assert!(reports.iter().all(|report| report.error.is_none()), "{minutes} min: {reports:?}");
            let calls = calls_since(&remote, before);
            assert_eq!(marks_read(&calls), 5, "{minutes} min: {calls:?}");
            let downloads: Vec<&String> = calls.iter().filter(|call| !call.starts_with("mark:")).collect();
            if walked {
                assert_eq!(times(&calls, "folder:root:0"), 1, "{minutes} min: the playlists are walked again: {calls:?}");
                assert!(downloads.iter().all(|call| call.starts_with("folder:")), "{minutes} min: only them: {downloads:?}");
                assert_eq!(generation(&store), 2, "{minutes} min: the walk is published");
                assert_eq!(store.status().unwrap().items, LIBRARY_ROWS);
                assert_eq!(store.downloaded_at_of(Source::Playlists).unwrap(), Some(later));
                assert_eq!(store.downloaded_at_of(Source::Albums).unwrap(), Some(NOW), "the other sources were not downloaded");
            } else {
                assert!(downloads.is_empty(), "{minutes} min: an unchanged collection walked recently is only checked: {calls:?}");
                assert_eq!(generation(&store), 1, "{minutes} min");
                assert_eq!(store.downloaded_at_of(Source::Playlists).unwrap(), Some(NOW));
            }
        }
    }

    #[test]
    fn a_round_whose_every_changed_source_failed_publishes_nothing() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(library());
        let mut progress = Progress::default();
        sync(&remote, &store, &mut progress, NOW);
        let published = store.status().unwrap();
        remote.lock().tracks.insert(0, track(900));
        remote.fail("favorites:tracks:500", refused());

        let last = sync(&remote, &store, &mut progress, NOW + FRESH_SECONDS).pop().unwrap();
        assert_eq!(last.error.as_deref(), Some("This account cannot access this content."));
        assert!(!last.updating, "{last:?}");
        assert_eq!(last.retry_after_ms, Some(ERROR_RETRY_SECONDS as u64 * 1000));
        assert!(progress.work.is_none() && progress.check.is_none(), "nothing is left building");
        let status = store.status().unwrap();
        assert_eq!((status.generation, status.revision, status.items), (published.generation, published.revision, published.items),
            "the same rows are not published again");
        assert_eq!(status.checked_at, NOW + FRESH_SECONDS, "the check is recorded");
        assert_eq!(rows_of(&store, Source::Tracks), 900);
        assert!(store.marks().unwrap().contains(&(Source::Tracks, 900, "3000".to_string())),
            "the tracks keep the mark of the rows the copy has");

        // After the round's wait the failed source is fetched again, and published.
        let before = remote.calls().len();
        let last = sync(&remote, &store, &mut progress, NOW + FRESH_SECONDS + ERROR_RETRY_SECONDS).pop().unwrap();
        assert!(last.error.is_none(), "{last:?}");
        assert_eq!(times(&calls_since(&remote, before), "favorites:tracks:0"), 1);
        assert!(generation(&store) > published.generation, "the round that downloaded the tracks published");
        assert_eq!(rows_of(&store, Source::Tracks), 901);
        assert!(store.marks().unwrap().contains(&(Source::Tracks, 901, "3900".to_string())));
    }

    #[test]
    fn a_mixes_cursor_given_again_fails_the_mixes_alone() {
        let (_folder, store) = open();
        let mut fake = library();
        // The first page gives A, A gives B, and B gives A again.
        for (asked, next) in [("", "A"), ("A", "B"), ("B", "A")] {
            fake.mix_cursors.insert(asked.to_string(), next.to_string());
        }
        let remote = FakeRemote::new(fake);
        let mut progress = Progress::default();
        let last = sync(&remote, &store, &mut progress, NOW).pop().unwrap();
        assert_eq!(last.error.as_deref(), Some(TOO_LARGE));
        assert!(!last.updating, "{last:?}");
        let calls = remote.calls();
        for page in ["mixes:", "mixes:A", "mixes:B"] {
            assert_eq!(times(&calls, page), 1, "{page}: {calls:?}");
        }
        assert_eq!(rows_of(&store, Source::Mixes), 0, "the mixes have nothing on a first sync");
        assert!(!marked(&store, Source::Mixes));
        assert_eq!(store.status().unwrap().items, LIBRARY_ROWS - library_rows(Source::Mixes), "the rest is published");
    }

    #[test]
    fn a_step_for_a_page_the_user_opened_looks_up_two_pictures_at_most() {
        let (_folder, store) = open();
        let remote = FakeRemote::new(pictureless(5));
        let mut progress = Progress::default();
        for _ in 0..10 {
            if !advance(&remote, &store, &mut progress, USER, NOW, false, 0).updating {
                break;
            }
        }
        assert_eq!(generation(&store), 1);
        let covers = |remote: &FakeRemote| remote.calls().iter().filter(|call| call.starts_with("cover:")).count();
        assert_eq!(covers(&remote), 0, "a step without a picture budget looks up none");
        advance(&remote, &store, &mut progress, USER, NOW, false, OPEN_PICTURE_REQUESTS);
        assert_eq!(covers(&remote), OPEN_PICTURE_REQUESTS, "a page the user opened looks up two pictures");
        advance(&remote, &store, &mut progress, USER, NOW, false, MAX_REQUESTS_PER_STEP);
        assert_eq!(covers(&remote), 5, "a step the host asked for by itself looks up the rest");
    }
}
