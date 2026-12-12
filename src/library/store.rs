//! The local copy of one account's Tidal collection: a private SQLite file
//! per account, filled one generation at a time and read in keyset pages.

use crate::library::rows::{search_key, source_of, Row, Source};
use crate::library::selection::{orders, Filters, Order, View};
use crate::state::{create_private_dir, Failure, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

pub const STALE_CURSOR: &str = "The library cursor is stale; reload the first page.";
/// What opening a copy fails with when there is no account to name it after.
pub const NO_ACCOUNT: &str = "The library copy needs a signed-in account.";
/// What a write to a generation fails with once it is no longer being built:
/// another `begin`, a publish or a restart dropped it.
pub const INTERRUPTED: &str = "The library update was interrupted; it starts again.";

const MAX_PAGE: usize = 100;
const MAX_CURSOR_BYTES: usize = 16_384;
const MAX_TEXT_WORDS: usize = 16;
const MAX_IMAGE_BYTES: usize = 4096;
const MAX_ARTWORK_BATCH: usize = 1000;
const DISK_BUDGET_BYTES: i64 = 2 * 1024 * 1024 * 1024;

const COLUMNS: &str = "source, kind, reference, payload, added, title, artist, album, release, duration, updated, \
    created, hires, explicit, owner, folder, mix_kind, search_text";

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS metadata (
        id INTEGER PRIMARY KEY CHECK(id = 1), user TEXT NOT NULL,
        current_generation INTEGER NOT NULL DEFAULT 0, next_generation INTEGER NOT NULL DEFAULT 1,
        revision INTEGER NOT NULL DEFAULT 0, checked_at INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE IF NOT EXISTS generations (
        id INTEGER PRIMARY KEY, state TEXT NOT NULL, items INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE IF NOT EXISTS rows (
        generation INTEGER NOT NULL, source TEXT NOT NULL, kind TEXT NOT NULL, reference TEXT NOT NULL,
        payload TEXT NOT NULL, added INTEGER NOT NULL, title TEXT NOT NULL, artist TEXT NOT NULL,
        album TEXT NOT NULL, release INTEGER NOT NULL, duration INTEGER NOT NULL, updated INTEGER NOT NULL,
        created INTEGER NOT NULL, hires INTEGER NOT NULL, explicit INTEGER NOT NULL, owner TEXT NOT NULL,
        folder TEXT NOT NULL, mix_kind TEXT NOT NULL, search_text TEXT NOT NULL,
        PRIMARY KEY(generation, kind, reference)) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS rows_added ON rows(generation, kind, added, reference);
    CREATE INDEX IF NOT EXISTS rows_title ON rows(generation, kind, title, reference);
    CREATE INDEX IF NOT EXISTS rows_all ON rows(generation, added, kind, reference);
    CREATE INDEX IF NOT EXISTS rows_all_title ON rows(generation, title, kind, reference);
    CREATE TABLE IF NOT EXISTS folders (
        generation INTEGER NOT NULL, reference TEXT NOT NULL, name TEXT NOT NULL, parent TEXT NOT NULL,
        PRIMARY KEY(generation, reference)) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS marks (
        source TEXT PRIMARY KEY, total INTEGER NOT NULL, newest TEXT NOT NULL, checked_at INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS artwork (
        artist TEXT PRIMARY KEY, image TEXT, checked_at INTEGER NOT NULL, retry_at INTEGER NOT NULL);";

/// The published generation and how it stands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub generation: i64,
    pub revision: i64,
    pub items: u64,
    pub checked_at: i64,
}

/// One page of a view: the rows for the host, and the cursor of the next page.
#[derive(Clone, Debug)]
pub struct Page {
    pub items: Vec<Value>,
    pub next: Option<String>,
    pub has_more: bool,
    pub status: Status,
}

/// What a lookup of an artist's missing picture found, and when to look again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Artwork {
    pub image: Option<String>,
    pub checked_at: i64,
    pub retry_at: i64,
}

/// What one source of a published copy was built from: Tidal's total and
/// newest entry at the check, and whether this copy downloaded the source or
/// carried its rows over unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    pub source: Source,
    pub total: i64,
    pub newest: String,
    pub downloaded: bool,
}

pub struct Store {
    connection: Mutex<Connection>,
    user: String,
    /// Failures the next calls of an operation answer with, for tests.
    #[cfg(test)]
    faults: Mutex<Vec<(&'static str, Failure)>>,
}

/// Where a page stopped. It carries nothing else: the generation, the query
/// signature, the sort key, and the kind and reference that break ties.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    g: i64,
    q: String,
    k: Key,
    kind: String,
    #[serde(rename = "ref")]
    reference: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
enum Key {
    Number(i64),
    Text(String),
}

/// The column an order reads, whether it holds numbers, and whether it runs
/// from the largest value down.
struct Sort {
    column: &'static str,
    numeric: bool,
    descending: bool,
}

fn sort(order: Order) -> Sort {
    let (column, numeric, descending) = match order {
        Order::Added => ("added", true, true),
        Order::AddedReverse => ("added", true, false),
        Order::Title => ("title", false, false),
        Order::TitleReverse => ("title", false, true),
        Order::Artist => ("artist", false, false),
        Order::ArtistReverse => ("artist", false, true),
        Order::Album => ("album", false, false),
        Order::AlbumReverse => ("album", false, true),
        Order::Release => ("release", true, true),
        Order::ReleaseReverse => ("release", true, false),
        Order::Duration => ("duration", true, false),
        Order::DurationReverse => ("duration", true, true),
        Order::Updated => ("updated", true, true),
        Order::UpdatedReverse => ("updated", true, false),
        Order::Created => ("created", true, true),
        Order::CreatedReverse => ("created", true, false),
    };
    Sort { column, numeric, descending }
}

/// The source a view lists; `None` for All, which lists every source.
fn view_source(view: View) -> Option<Source> {
    match view {
        View::All => None,
        View::Profiles => Some(Source::Artists),
        View::Albums => Some(Source::Albums),
        View::Tracks => Some(Source::Tracks),
        View::Playlists => Some(Source::Playlists),
        View::Mixes => Some(Source::Mixes),
    }
}

/// The filters a view applies: text everywhere, Hi-Res and explicit in Albums
/// and Tracks, owner and folder in Playlists, and the mix kind in Mixes.
/// Anything else is ignored, and "all" means the same as "".
fn effective(view: View, filters: &Filters) -> Filters {
    let choice = |value: &str| if value == "all" { String::new() } else { value.to_string() };
    let words: Vec<String> = search_key(&filters.text).split_whitespace().take(MAX_TEXT_WORDS).map(str::to_string).collect();
    let records = matches!(view, View::Albums | View::Tracks);
    let playlists = view == View::Playlists;
    Filters {
        text: words.join(" "),
        hires: records && filters.hires,
        explicit: records && filters.explicit,
        owner: if playlists { choice(&filters.owner) } else { String::new() },
        folder: if playlists { choice(&filters.folder) } else { String::new() },
        mix_kind: if view == View::Mixes { choice(&filters.mix_kind) } else { String::new() },
    }
}

/// FNV-1a over the JSON of the view, its effective filters and the order.
fn signature(view: View, filters: &Filters, order: Order) -> String {
    let encoded = serde_json::to_vec(&json!({"view": view.id(), "filters": filters, "order": order.value()}))
        .unwrap_or_default();
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in encoded {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn fault(error: rusqlite::Error) -> Failure {
    Failure::new(format!("Library copy: {error}"))
}

fn invalid_cursor() -> Failure {
    Failure::invalid("Invalid library cursor.")
}

/// An account id that is safe as a file name: Tidal's are digits.
fn valid_user(user: &str) -> bool {
    !user.is_empty() && user.len() <= 64 && user.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn copy_path(data: &Path, user: &str) -> PathBuf {
    data.join("library").join(format!("{user}.sqlite"))
}

fn create_private_file(path: &Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    // The copy lists the account's collection: only the owner reads it.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path).map(drop)
}

fn initialize(connection: &Connection, user: &str) -> Result<()> {
    connection.busy_timeout(Duration::from_secs(5)).map_err(fault)?;
    connection.set_prepared_statement_cache_capacity(16);
    connection
        .execute_batch(
            "PRAGMA page_size=4096;
            PRAGMA cache_size=-4096;
            PRAGMA mmap_size=0;
            PRAGMA temp_store=FILE;
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=FULL;
            PRAGMA wal_autocheckpoint=256;
            PRAGMA journal_size_limit=8388608;",
        )
        .map_err(fault)?;
    let page_size: i64 = connection.pragma_query_value(None, "page_size", |row| row.get(0)).map_err(fault)?;
    let maximum = DISK_BUDGET_BYTES / page_size.max(512);
    connection.pragma_update(None, "max_page_count", maximum).map_err(fault)?;
    let actual: i64 = connection.pragma_query_value(None, "max_page_count", |row| row.get(0)).map_err(fault)?;
    if actual > maximum {
        return Err(Failure::new("The library copy exceeds its 2 GiB disk budget."));
    }
    connection.execute_batch(SCHEMA).map_err(fault)?;
    connection.execute("INSERT OR IGNORE INTO metadata(id, user) VALUES(1, ?1)", [user]).map_err(fault)?;
    let stored: String = connection.query_row("SELECT user FROM metadata WHERE id = 1", [], |row| row.get(0)).map_err(fault)?;
    if stored != user {
        return Err(Failure::new("The library copy belongs to another account."));
    }
    // A restarted process cannot finish the previous process's sync.
    connection.execute("UPDATE generations SET state = 'failed' WHERE state = 'building'", []).map_err(fault)?;
    Ok(())
}

fn read_status(connection: &Connection) -> Result<Status> {
    connection
        .query_row(
            "SELECT m.current_generation, m.revision, m.checked_at, COALESCE(g.items, 0)
            FROM metadata m LEFT JOIN generations g ON g.id = m.current_generation WHERE m.id = 1",
            [],
            |row| {
                Ok(Status {
                    generation: row.get(0)?,
                    revision: row.get(1)?,
                    checked_at: row.get(2)?,
                    items: row.get::<_, i64>(3)?.max(0) as u64,
                })
            },
        )
        .map_err(fault)
}

fn current_generation(connection: &Connection) -> Result<i64> {
    connection.query_row("SELECT current_generation FROM metadata WHERE id = 1", [], |row| row.get(0)).map_err(fault)
}

/// Fails unless `generation` is the one being built.
fn building(connection: &Connection, generation: i64) -> Result<()> {
    let state: Option<String> = connection
        .query_row("SELECT state FROM generations WHERE id = ?1", [generation], |row| row.get(0))
        .optional()
        .map_err(fault)?;
    if state.as_deref() == Some("building") {
        Ok(())
    } else {
        Err(Failure::new(INTERRUPTED))
    }
}

/// Drops every generation that is not the published one, with its rows.
fn drop_unpublished(connection: &Connection) -> Result<()> {
    connection
        .execute_batch(
            "DELETE FROM rows WHERE generation IN (SELECT id FROM generations WHERE state != 'published');
            DELETE FROM folders WHERE generation IN (SELECT id FROM generations WHERE state != 'published');
            DELETE FROM generations WHERE state != 'published';",
        )
        .map_err(fault)
}

fn read_cursor(encoded: &str, signature: &str, generation: i64, numeric: bool) -> Result<Cursor> {
    if encoded.len() > MAX_CURSOR_BYTES {
        return Err(invalid_cursor());
    }
    let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid_cursor())?;
    let cursor: Cursor = serde_json::from_slice(&bytes).map_err(|_| invalid_cursor())?;
    if cursor.q != signature {
        return Err(invalid_cursor());
    }
    if cursor.g != generation {
        return Err(Failure::new(STALE_CURSOR));
    }
    if numeric != matches!(cursor.k, Key::Number(_)) {
        return Err(invalid_cursor());
    }
    Ok(cursor)
}

struct Statement {
    sql: String,
    arguments: Vec<SqlValue>,
}

impl Statement {
    fn text(&mut self, clause: &str, value: &str) {
        self.sql.push_str(clause);
        self.arguments.push(SqlValue::Text(value.to_string()));
    }
}

fn statement(view: View, filters: &Filters, sort: &Sort, generation: i64, cursor: Option<&Cursor>, limit: usize) -> Statement {
    let column = sort.column;
    let mut query = Statement {
        sql: format!(
            "SELECT r.payload, r.{column}, r.kind, r.reference, a.image FROM rows r
            LEFT JOIN artwork a ON r.kind = 'artist' AND a.artist = substr(r.reference, 8)
            WHERE r.generation = ?"
        ),
        arguments: vec![SqlValue::Integer(generation)],
    };
    let kinds = view.kinds();
    let single = kinds.len() == 1;
    if single {
        query.text(" AND r.kind = ?", kinds[0]);
    }
    if let Some(source) = view_source(view) {
        query.text(" AND r.source = ?", source.id());
    }
    if filters.hires {
        query.sql.push_str(" AND r.hires = 1");
    }
    if filters.explicit {
        query.sql.push_str(" AND r.explicit = 1");
    }
    if !filters.owner.is_empty() {
        query.text(" AND r.owner = ?", &filters.owner);
    }
    match filters.folder.as_str() {
        "" => {}
        "root" => query.sql.push_str(" AND r.folder = ''"),
        folder if folder.len() > "folder:".len() && folder.starts_with("folder:") => query.text(" AND r.folder = ?", folder),
        // "folder:" without an id, or any other value, names no folder.
        _ => query.sql.push_str(" AND 0"),
    }
    if !filters.mix_kind.is_empty() {
        query.text(" AND r.mix_kind = ?", &filters.mix_kind);
    }
    for word in filters.text.split_whitespace() {
        let escaped = word.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
        query.text(" AND r.search_text LIKE ? ESCAPE '\\'", &format!("%{escaped}%"));
    }
    let direction = if sort.descending { "DESC" } else { "ASC" };
    if let Some(cursor) = cursor {
        let operator = if sort.descending { "<" } else { ">" };
        // In a view of one kind the kind is fixed, so the key and reference
        // alone continue the page and the (generation, kind, key) index serves it.
        if single {
            query.sql.push_str(&format!(" AND (r.{column}, r.reference) {operator} (?, ?)"));
        } else {
            query.sql.push_str(&format!(" AND (r.{column}, r.kind, r.reference) {operator} (?, ?, ?)"));
        }
        query.arguments.push(match &cursor.k {
            Key::Number(value) => SqlValue::Integer(*value),
            Key::Text(value) => SqlValue::Text(value.clone()),
        });
        if !single {
            query.arguments.push(SqlValue::Text(cursor.kind.clone()));
        }
        query.arguments.push(SqlValue::Text(cursor.reference.clone()));
    }
    query.sql.push_str(&format!(
        " ORDER BY r.{column} {direction}, r.kind {direction}, r.reference {direction} LIMIT ?"
    ));
    query.arguments.push(SqlValue::Integer(limit as i64 + 1));
    query
}

impl Store {
    /// Opens or creates `<data>/library/<user>.sqlite`. A file written for
    /// another account is refused, and a generation a previous process left
    /// half built is marked failed.
    pub fn open(data: &Path, user: &str) -> Result<Store> {
        if !valid_user(user) {
            return Err(Failure::new(NO_ACCOUNT));
        }
        let path = copy_path(data, user);
        let folder = path.parent().unwrap_or(data);
        create_private_dir(folder).map_err(|_| Failure::new("The library copy could not be created."))?;
        create_private_file(&path).map_err(|_| Failure::new("The library copy could not be created."))?;
        let connection = Connection::open(&path).map_err(fault)?;
        initialize(&connection, user)?;
        Ok(Store {
            connection: Mutex::new(connection),
            user: user.to_string(),
            #[cfg(test)]
            faults: Mutex::new(Vec::new()),
        })
    }

    pub fn user(&self) -> &str {
        &self.user
    }

    /// Lets go of the copy's file before it is deleted: the connection's
    /// journal files (WAL and shared memory) are removed by name when it
    /// closes, so it must close before a new copy takes those names. Every
    /// later call on this `Store` fails.
    pub fn close(&self) {
        match Connection::open_in_memory() {
            Ok(memory) => drop(std::mem::replace(&mut *self.lock(), memory)),
            Err(error) => eprintln!("The library copy could not be closed: {error}"),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.connection.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Makes the next call of `operation` ("status", "marks", "touch",
    /// "begin", "copy_source", "ingest", "put_folders", "publish" or "query")
    /// fail with `failure`. Each call takes one.
    #[cfg(test)]
    pub(crate) fn fail_next(&self, operation: &'static str, failure: Failure) {
        self.faults.lock().unwrap_or_else(|poison| poison.into_inner()).push((operation, failure));
    }

    #[cfg(test)]
    fn injected(&self, operation: &str) -> Result<()> {
        let mut faults = self.faults.lock().unwrap_or_else(|poison| poison.into_inner());
        match faults.iter().position(|(name, _)| *name == operation) {
            Some(index) => Err(faults.remove(index).1),
            None => Ok(()),
        }
    }

    #[cfg(not(test))]
    fn injected(&self, _operation: &str) -> Result<()> {
        Ok(())
    }

    pub fn status(&self) -> Result<Status> {
        self.injected("status")?;
        read_status(&self.lock())
    }

    /// Rows in one generation, the one being built included.
    pub fn count(&self, generation: i64) -> Result<u64> {
        self.lock()
            .query_row("SELECT COUNT(*) FROM rows WHERE generation = ?1", [generation], |row| row.get::<_, i64>(0))
            .map(|rows| rows.max(0) as u64)
            .map_err(fault)
    }

    /// Starts a new generation to fill. Any other unpublished one is dropped.
    pub fn begin(&self) -> Result<i64> {
        self.injected("begin")?;
        let mut connection = self.lock();
        let transaction = connection.transaction().map_err(fault)?;
        drop_unpublished(&transaction)?;
        let (next, current): (i64, i64) = transaction
            .query_row("SELECT next_generation, current_generation FROM metadata WHERE id = 1", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .map_err(fault)?;
        let id = next.max(current.saturating_add(1));
        transaction.execute("UPDATE metadata SET next_generation = ?1 WHERE id = 1", [id.saturating_add(1)]).map_err(fault)?;
        transaction.execute("INSERT INTO generations(id, state, items) VALUES(?1, 'building', 0)", [id]).map_err(fault)?;
        transaction.commit().map_err(fault)?;
        Ok(id)
    }

    /// Makes one source's rows, and for playlists their folders, in the
    /// generation being built those of another generation: whatever the
    /// source already had there is replaced. From generation 0 the source is
    /// left empty. Returns how many rows it copied.
    pub fn copy_source(&self, from: i64, to: i64, source: Source) -> Result<u64> {
        self.injected("copy_source")?;
        let mut connection = self.lock();
        let transaction = connection.transaction().map_err(fault)?;
        building(&transaction, to)?;
        transaction
            .execute("DELETE FROM rows WHERE generation = ?1 AND source = ?2", params![to, source.id()])
            .map_err(fault)?;
        if source == Source::Playlists {
            transaction.execute("DELETE FROM folders WHERE generation = ?1", [to]).map_err(fault)?;
        }
        let copied = transaction
            .execute(
                &format!(
                    "INSERT OR REPLACE INTO rows(generation, {COLUMNS})
                    SELECT ?2, {COLUMNS} FROM rows WHERE generation = ?1 AND source = ?3"
                ),
                params![from, to, source.id()],
            )
            .map_err(fault)?;
        if source == Source::Playlists {
            transaction
                .execute(
                    "INSERT OR REPLACE INTO folders(generation, reference, name, parent)
                    SELECT ?2, reference, name, parent FROM folders WHERE generation = ?1",
                    params![from, to],
                )
                .map_err(fault)?;
        }
        transaction.commit().map_err(fault)?;
        Ok(copied as u64)
    }

    pub fn ingest(&self, generation: i64, rows: &[Row]) -> Result<()> {
        self.injected("ingest")?;
        let mut connection = self.lock();
        let transaction = connection.transaction().map_err(fault)?;
        building(&transaction, generation)?;
        {
            let mut insert = transaction
                .prepare_cached(&format!(
                    "INSERT OR REPLACE INTO rows(generation, {COLUMNS})
                    VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)"
                ))
                .map_err(fault)?;
            for row in rows {
                let payload = serde_json::to_string(&row.card).map_err(|_| Failure::new("A library row could not be saved."))?;
                insert
                    .execute(params![
                        generation,
                        row.source.id(),
                        row.kind,
                        row.reference,
                        payload,
                        row.keys.added,
                        row.keys.title,
                        row.keys.artist,
                        row.keys.album,
                        row.keys.release,
                        row.keys.duration,
                        row.keys.updated,
                        row.keys.created,
                        i64::from(row.hires),
                        i64::from(row.explicit),
                        row.owner,
                        row.folder,
                        row.mix_kind,
                        row.search_text,
                    ])
                    .map_err(fault)?;
            }
        }
        transaction.commit().map_err(fault)
    }

    /// Records the folders of the generation being built: `(ref, name, parent)`.
    pub fn put_folders(&self, generation: i64, folders: &[(String, String, String)]) -> Result<()> {
        self.injected("put_folders")?;
        let mut connection = self.lock();
        let transaction = connection.transaction().map_err(fault)?;
        building(&transaction, generation)?;
        {
            let mut insert = transaction
                .prepare_cached("INSERT OR REPLACE INTO folders(generation, reference, name, parent) VALUES(?1, ?2, ?3, ?4)")
                .map_err(fault)?;
            for (reference, name, parent) in folders {
                insert.execute(params![generation, reference, name, parent]).map_err(fault)?;
            }
        }
        transaction.commit().map_err(fault)
    }

    /// Makes `generation` the one every view reads, all at once, and drops
    /// the others. Cursors of the previous generation go stale. In the same
    /// transaction the marks become `marks`: a source not listed keeps none,
    /// so no stored mark can claim content the copy does not have. A mark's
    /// time moves to `now` only for a source this copy downloaded. Returns
    /// the rows of the published copy.
    pub fn publish(&self, generation: i64, now: i64, marks: &[Mark]) -> Result<u64> {
        let mut connection = self.lock();
        let transaction = connection.transaction().map_err(fault)?;
        building(&transaction, generation)?;
        transaction
            .execute(
                "UPDATE generations SET state = 'published',
                items = (SELECT COUNT(*) FROM rows WHERE generation = ?1) WHERE id = ?1",
                [generation],
            )
            .map_err(fault)?;
        let items: i64 =
            transaction.query_row("SELECT items FROM generations WHERE id = ?1", [generation], |row| row.get(0)).map_err(fault)?;
        for source in Source::ALL {
            if !marks.iter().any(|mark| mark.source == source) {
                transaction.execute("DELETE FROM marks WHERE source = ?1", [source.id()]).map_err(fault)?;
            }
        }
        for mark in marks {
            transaction
                .execute(
                    "INSERT INTO marks(source, total, newest, checked_at) VALUES(?1, ?2, ?3, ?4)
                    ON CONFLICT(source) DO UPDATE SET total = excluded.total, newest = excluded.newest,
                    checked_at = CASE WHEN ?5 THEN excluded.checked_at ELSE marks.checked_at END",
                    params![mark.source.id(), mark.total, mark.newest, now, mark.downloaded],
                )
                .map_err(fault)?;
        }
        transaction
            .execute(
                "UPDATE metadata SET current_generation = ?1, revision = revision + 1, checked_at = ?2 WHERE id = 1",
                params![generation, now],
            )
            .map_err(fault)?;
        transaction.execute("DELETE FROM rows WHERE generation != ?1", [generation]).map_err(fault)?;
        transaction.execute("DELETE FROM folders WHERE generation != ?1", [generation]).map_err(fault)?;
        transaction.execute("DELETE FROM generations WHERE id != ?1", [generation]).map_err(fault)?;
        transaction
            .execute(
                "DELETE FROM artwork WHERE artist NOT IN
                (SELECT substr(reference, 8) FROM rows WHERE generation = ?1 AND kind = 'artist')",
                [generation],
            )
            .map_err(fault)?;
        // A fault injected here fails after every write: nothing above may stay.
        self.injected("publish")?;
        transaction.commit().map_err(fault)?;
        Ok(items.max(0) as u64)
    }

    /// Drops the generation being built, if any, and failed ones.
    pub fn discard_building(&self) -> Result<()> {
        let mut connection = self.lock();
        let transaction = connection.transaction().map_err(fault)?;
        drop_unpublished(&transaction)?;
        transaction.commit().map_err(fault)
    }

    /// Takes a row out of the published copy, and out of one being built so a
    /// sync in flight cannot bring it back. Returns whether the published copy
    /// had it; then the revision moves.
    pub fn remove(&self, reference: &str) -> Result<bool> {
        let reference = reference.split('@').next().unwrap_or(reference);
        let Some(source) = source_of(reference) else { return Ok(false) };
        let mut connection = self.lock();
        let transaction = connection.transaction().map_err(fault)?;
        let current = current_generation(&transaction)?;
        let found = transaction
            .execute(
                "DELETE FROM rows WHERE generation = ?1 AND kind = ?2 AND reference = ?3",
                params![current, source.kind(), reference],
            )
            .map_err(fault)? as i64;
        transaction
            .execute(
                "DELETE FROM rows WHERE kind = ?1 AND reference = ?2
                AND generation IN (SELECT id FROM generations WHERE state = 'building')",
                params![source.kind(), reference],
            )
            .map_err(fault)?;
        if found > 0 {
            transaction.execute("UPDATE metadata SET revision = revision + 1 WHERE id = 1", []).map_err(fault)?;
            transaction
                .execute("UPDATE generations SET items = MAX(items - ?2, 0) WHERE id = ?1", params![current, found])
                .map_err(fault)?;
        }
        transaction.commit().map_err(fault)?;
        Ok(found > 0)
    }

    /// Records that the copy was checked against Tidal at `now`.
    pub fn touch(&self, now: i64) -> Result<()> {
        self.injected("touch")?;
        self.lock().execute("UPDATE metadata SET checked_at = ?1 WHERE id = 1", [now]).map_err(fault)?;
        Ok(())
    }

    /// The published folders as `(ref, name)`, by name.
    pub fn folders(&self) -> Result<Vec<(String, String)>> {
        let connection = self.lock();
        let mut query = connection
            .prepare_cached(
                "SELECT f.reference, f.name FROM folders f JOIN metadata m ON m.id = 1
                WHERE f.generation = m.current_generation ORDER BY f.name COLLATE NOCASE, f.reference",
            )
            .map_err(fault)?;
        let found = query
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(fault)?
            .collect::<std::result::Result<Vec<(String, String)>, _>>()
            .map_err(fault)?;
        Ok(found)
    }

    /// The total and newest id each source had at its last check.
    pub fn marks(&self) -> Result<Vec<(Source, i64, String)>> {
        self.injected("marks")?;
        let connection = self.lock();
        let mut query = connection.prepare_cached("SELECT source, total, newest FROM marks").map_err(fault)?;
        let found = query
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?)))
            .map_err(fault)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(fault)?;
        let mut marks: Vec<(Source, i64, String)> = found
            .into_iter()
            .filter_map(|(source, total, newest)| Some((Source::parse(&source)?, total, newest)))
            .collect();
        marks.sort_by_key(|(source, _, _)| *source);
        Ok(marks)
    }

    /// When the source the copy has kept longest was last downloaded, in
    /// seconds: the oldest mark's time. `None` without marks.
    pub fn downloaded_at(&self) -> Result<Option<i64>> {
        self.lock().query_row("SELECT MIN(checked_at) FROM marks", [], |row| row.get(0)).map_err(fault)
    }

    /// When `source` was last downloaded, in seconds. `None` without its mark.
    pub fn downloaded_at_of(&self, source: Source) -> Result<Option<i64>> {
        self.lock()
            .query_row("SELECT checked_at FROM marks WHERE source = ?1", [source.id()], |row| row.get(0))
            .optional()
            .map_err(fault)
    }

    pub fn set_mark(&self, source: Source, total: i64, newest: &str) -> Result<()> {
        self.lock()
            .execute(
                "INSERT INTO marks(source, total, newest, checked_at)
                VALUES(?1, ?2, ?3, CAST(strftime('%s', 'now') AS INTEGER))
                ON CONFLICT(source) DO UPDATE SET total = excluded.total, newest = excluded.newest,
                checked_at = excluded.checked_at",
                params![source.id(), total, newest],
            )
            .map_err(fault)?;
        Ok(())
    }

    /// Ids of published artists without a picture that were never looked up,
    /// or whose empty lookup is due again at `now`; most recently added first.
    pub fn artists_missing_art(&self, now: i64, limit: usize) -> Result<Vec<String>> {
        let connection = self.lock();
        let mut query = connection
            .prepare_cached(
                "SELECT substr(r.reference, 8) FROM rows r
                JOIN metadata m ON m.id = 1 AND r.generation = m.current_generation
                LEFT JOIN artwork a ON a.artist = substr(r.reference, 8)
                WHERE r.kind = 'artist' AND COALESCE(json_extract(r.payload, '$.image'), '') = ''
                AND (a.artist IS NULL OR (COALESCE(a.image, '') = '' AND a.retry_at <= ?1))
                ORDER BY r.added DESC, r.reference LIMIT ?2",
            )
            .map_err(fault)?;
        let found = query
            .query_map(params![now, limit.min(MAX_ARTWORK_BATCH) as i64], |row| row.get(0))
            .map_err(fault)?
            .collect::<std::result::Result<Vec<String>, _>>()
            .map_err(fault)?;
        Ok(found)
    }

    /// Records a picture lookup for an artist. Only an https URL on Tidal's
    /// domain is kept; anything else counts as nothing found.
    pub fn set_artwork(&self, artist: &str, image: Option<&str>, now: i64, retry_at: i64) -> Result<()> {
        if artist.is_empty() || artist.len() > 64 {
            return Err(Failure::invalid("Invalid artist reference."));
        }
        let image = image.filter(|url| url.len() <= MAX_IMAGE_BYTES && crate::images::trusted(url));
        self.lock()
            .execute(
                "INSERT INTO artwork(artist, image, checked_at, retry_at) VALUES(?1, ?2, ?3, ?4)
                ON CONFLICT(artist) DO UPDATE SET image = excluded.image, checked_at = excluded.checked_at,
                retry_at = excluded.retry_at",
                params![artist, image, now, retry_at],
            )
            .map_err(fault)?;
        Ok(())
    }

    /// The last picture lookup recorded for an artist.
    pub fn artwork(&self, artist: &str) -> Result<Option<Artwork>> {
        self.lock()
            .query_row("SELECT image, checked_at, retry_at FROM artwork WHERE artist = ?1", [artist], |row| {
                Ok(Artwork { image: row.get(0)?, checked_at: row.get(1)?, retry_at: row.get(2)? })
            })
            .optional()
            .map_err(fault)
    }

    /// One page of a view, at most `limit` rows (1 to 100), after `cursor`.
    /// A cursor of another generation is stale; one of another view, filter
    /// or order is invalid.
    pub fn query(&self, view: View, filters: &Filters, order: Order, cursor: Option<&str>, limit: usize) -> Result<Page> {
        if !orders(view).contains(&order) {
            return Err(Failure::invalid("Invalid library order."));
        }
        self.injected("query")?;
        let filters = effective(view, filters);
        let signature = signature(view, &filters, order);
        let sort = sort(order);
        let limit = limit.clamp(1, MAX_PAGE);
        let mut connection = self.lock();
        // One snapshot for the status and the rows.
        let snapshot = connection.transaction().map_err(fault)?;
        let status = read_status(&snapshot)?;
        let cursor = cursor.map(|encoded| read_cursor(encoded, &signature, status.generation, sort.numeric)).transpose()?;
        let query = statement(view, &filters, &sort, status.generation, cursor.as_ref(), limit);
        let mut prepared = snapshot.prepare_cached(&query.sql).map_err(fault)?;
        let mut found = prepared.query(params_from_iter(query.arguments)).map_err(fault)?;
        let mut items = Vec::with_capacity(limit);
        let mut last = None;
        let mut has_more = false;
        while let Some(row) = found.next().map_err(fault)? {
            if items.len() == limit {
                has_more = true;
                break;
            }
            let payload: String = row.get(0).map_err(fault)?;
            let mut item: Value =
                serde_json::from_str(&payload).map_err(|_| Failure::new("The library copy has an unreadable row."))?;
            let key = if sort.numeric { Key::Number(row.get(1).map_err(fault)?) } else { Key::Text(row.get(1).map_err(fault)?) };
            let kind: String = row.get(2).map_err(fault)?;
            let reference: String = row.get(3).map_err(fault)?;
            let art: Option<String> = row.get(4).map_err(fault)?;
            if kind == "artist" && item["image"].as_str().unwrap_or("").is_empty() {
                if let Some(art) = art.filter(|art| !art.is_empty()) {
                    item["image"] = json!(art);
                    if let Some(fields) = item.as_object_mut() {
                        fields.remove("image_fallback");
                    }
                }
            }
            items.push(item);
            last = Some(Cursor { g: status.generation, q: signature.clone(), k: key, kind, reference });
        }
        let next = match last.filter(|_| has_more) {
            Some(cursor) => Some(URL_SAFE_NO_PAD.encode(
                serde_json::to_vec(&cursor).map_err(|_| Failure::new("The library cursor could not be written."))?,
            )),
            None => None,
        };
        Ok(Page { items, next, has_more, status })
    }
}

/// Deletes an account's copy and its journal files. Nothing to delete is fine.
pub fn delete_account(data: &Path, user: &str) -> std::io::Result<()> {
    if !valid_user(user) {
        return Ok(());
    }
    let path = copy_path(data, user);
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut name = path.clone().into_os_string();
        name.push(suffix);
        match std::fs::remove_file(PathBuf::from(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::rows::SortKeys;
    use std::collections::HashSet;
    use tempfile::TempDir;

    const VIEWS: [View; 6] = [View::All, View::Profiles, View::Albums, View::Tracks, View::Playlists, View::Mixes];

    /// A synthetic row; keys repeat across `n` so that orders meet ties.
    fn sample(source: Source, n: usize) -> Row {
        let kind = source.kind();
        let prefix = if source == Source::Mixes { "mix" } else { kind };
        let reference = format!("{prefix}:{n:04}");
        let title = format!("Title {}", n % 4);
        let n = n as i64;
        Row {
            source,
            kind,
            reference: reference.clone(),
            card: json!({"kind": kind, "ref": reference, "title": title,
                "image": "https://resources.tidal.com/images/aa/bb/640x640.jpg"}),
            keys: SortKeys {
                added: (n % 3) * 1000,
                title: search_key(&title),
                artist: format!("artist {}", n % 5),
                album: format!("album {}", n % 2),
                release: n % 4,
                duration: n % 3,
                updated: n % 5,
                created: n % 6,
            },
            hires: false,
            explicit: false,
            owner: "",
            folder: String::new(),
            mix_kind: "",
            search_text: search_key(&title),
        }
    }

    fn titled(source: Source, n: usize, title: &str, artist: &str) -> Row {
        let mut row = sample(source, n);
        row.card["title"] = json!(title);
        row.keys.title = search_key(title);
        row.search_text = search_key(&format!("{title} {artist} "));
        row
    }

    fn open() -> (TempDir, Store) {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(folder.path(), "7").unwrap();
        (folder, store)
    }

    fn publish(store: &Store, rows: &[Row]) -> i64 {
        let generation = store.begin().unwrap();
        store.ingest(generation, rows).unwrap();
        store.publish(generation, 100, &[]).unwrap();
        generation
    }

    fn refs(page: &Page) -> Vec<String> {
        page.items.iter().map(|item| item["ref"].as_str().unwrap().to_string()).collect()
    }

    /// Every ref of a view, read page by page.
    fn read_all(store: &Store, view: View, filters: &Filters, order: Order, limit: usize) -> Vec<String> {
        let mut found = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = store.query(view, filters, order, cursor.as_deref(), limit).unwrap();
            found.extend(refs(&page));
            assert_eq!(page.has_more, page.next.is_some());
            match page.next {
                Some(next) => cursor = Some(next),
                None => return found,
            }
        }
    }

    fn sorted(mut refs: Vec<String>) -> Vec<String> {
        refs.sort();
        refs
    }

    fn names(refs: &[&str]) -> Vec<String> {
        sorted(refs.iter().map(|reference| reference.to_string()).collect())
    }

    #[derive(Clone, PartialEq, PartialOrd)]
    enum Expected {
        Number(i64),
        Text(String),
    }

    fn expected_key(row: &Row, order: Order) -> Expected {
        use Order::*;
        match order {
            Added | AddedReverse => Expected::Number(row.keys.added),
            Title | TitleReverse => Expected::Text(row.keys.title.clone()),
            Artist | ArtistReverse => Expected::Text(row.keys.artist.clone()),
            Album | AlbumReverse => Expected::Text(row.keys.album.clone()),
            Release | ReleaseReverse => Expected::Number(row.keys.release),
            Duration | DurationReverse => Expected::Number(row.keys.duration),
            Updated | UpdatedReverse => Expected::Number(row.keys.updated),
            Created | CreatedReverse => Expected::Number(row.keys.created),
        }
    }

    fn newest_or_last_first(order: Order) -> bool {
        use Order::*;
        matches!(order, Added | Release | Updated | Created | TitleReverse | ArtistReverse | AlbumReverse | DurationReverse)
    }

    fn lists(view: View, source: Source) -> bool {
        match view {
            View::All => true,
            View::Profiles => source == Source::Artists,
            View::Albums => source == Source::Albums,
            View::Tracks => source == Source::Tracks,
            View::Playlists => source == Source::Playlists,
            View::Mixes => source == Source::Mixes,
        }
    }

    #[test]
    fn each_order_sorts_and_breaks_ties_by_kind_and_reference() {
        let (_folder, store) = open();
        let rows: Vec<Row> = Source::ALL.into_iter().flat_map(|source| (1..=9).map(move |n| sample(source, n))).collect();
        publish(&store, &rows);
        for view in VIEWS {
            for order in orders(view) {
                let mut expected: Vec<&Row> = rows.iter().filter(|row| lists(view, row.source)).collect();
                expected.sort_by(|a, b| {
                    (expected_key(a, *order), a.kind, &a.reference)
                        .partial_cmp(&(expected_key(b, *order), b.kind, &b.reference))
                        .unwrap()
                });
                if newest_or_last_first(*order) {
                    expected.reverse();
                }
                let expected: Vec<String> = expected.iter().map(|row| row.reference.clone()).collect();
                for limit in [4, 100] {
                    assert_eq!(read_all(&store, view, &Filters::default(), *order, limit), expected,
                        "view {} order {} limit {limit}", view.id(), order.value());
                }
            }
        }
        // Newest first; equal dates fall back to kind and reference, also descending.
        let albums = read_all(&store, View::Albums, &Filters::default(), Order::Added, 100);
        assert_eq!(albums[..4], ["album:0008", "album:0005", "album:0002", "album:0007"]);
        let everything = read_all(&store, View::All, &Filters::default(), Order::Added, 100);
        assert_eq!(everything[..3], ["track:0008", "track:0005", "track:0002"]);
        assert_eq!(everything.len(), 45, "All lists every source, mixes included");
    }

    #[test]
    fn the_all_view_reads_its_orders_from_an_index() {
        let (_folder, store) = open();
        let rows: Vec<Row> = Source::ALL.into_iter().flat_map(|source| (1..=3).map(move |n| sample(source, n))).collect();
        let generation = publish(&store, &rows);
        let connection = store.lock();
        for (order, index) in [(Order::Added, "rows_all"), (Order::AddedReverse, "rows_all"), (Order::Title, "rows_all_title"),
                               (Order::TitleReverse, "rows_all_title")] {
            assert!(orders(View::All).contains(&order));
            let query = statement(View::All, &Filters::default(), &sort(order), generation, None, 10);
            let mut prepared = connection.prepare(&format!("EXPLAIN QUERY PLAN {}", query.sql)).unwrap();
            let plan: Vec<String> = prepared.query_map(params_from_iter(query.arguments), |row| row.get::<_, String>(3))
                .unwrap().map(|line| line.unwrap()).collect();
            let plan = plan.join("\n");
            assert!(plan.split_whitespace().any(|word| word == index), "{}: {plan}", order.value());
            assert!(!plan.contains("TEMP B-TREE"), "{} sorts without a temporary tree: {plan}", order.value());
        }
    }

    #[test]
    fn pages_continue_without_gaps_or_repeats() {
        let (_folder, store) = open();
        let rows: Vec<Row> = (1..=250).map(|n| sample(Source::Albums, n)).collect();
        publish(&store, &rows);
        let mut seen = HashSet::new();
        let mut cursor: Option<String> = None;
        let mut sizes = Vec::new();
        loop {
            let page = store.query(View::Albums, &Filters::default(), Order::Added, cursor.as_deref(), 100).unwrap();
            sizes.push(page.items.len());
            for reference in refs(&page) {
                assert!(seen.insert(reference.clone()), "{reference} came twice");
            }
            if !page.has_more {
                assert!(page.next.is_none());
                break;
            }
            cursor = page.next;
        }
        assert_eq!(sizes, [100, 100, 50]);
        assert_eq!(seen.len(), 250);
        let status = store.status().unwrap();
        assert_eq!((status.generation, status.items, status.revision, status.checked_at), (1, 250, 1, 100));
    }

    #[test]
    fn a_cursor_from_an_older_generation_is_stale() {
        let (_folder, store) = open();
        let rows: Vec<Row> = (1..=150).map(|n| sample(Source::Albums, n)).collect();
        let first = publish(&store, &rows);
        let held = store.query(View::Albums, &Filters::default(), Order::Added, None, 100).unwrap().next.unwrap();
        let decoded: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(&held).unwrap()).unwrap();
        let mut fields: Vec<&str> = decoded.as_object().unwrap().keys().map(String::as_str).collect();
        fields.sort();
        assert_eq!(fields, ["g", "k", "kind", "q", "ref"], "a cursor carries only its position");
        assert_eq!(decoded["g"], first);

        let second = store.begin().unwrap();
        assert_eq!(store.copy_source(first, second, Source::Albums).unwrap(), 150);
        store.publish(second, 200, &[]).unwrap();
        let status = store.status().unwrap();
        assert_eq!((status.generation, status.items, status.revision), (second, 150, 2));
        let stale = store.query(View::Albums, &Filters::default(), Order::Added, Some(held.as_str()), 100).unwrap_err();
        assert_eq!((stale.message.as_str(), stale.code), (STALE_CURSOR, -32000));

        let fresh = store.query(View::Albums, &Filters::default(), Order::Added, None, 100).unwrap().next.unwrap();
        let other_order = store.query(View::Albums, &Filters::default(), Order::Title, Some(fresh.as_str()), 100).unwrap_err();
        assert_eq!(other_order.code, -32602);
        let filtered = Filters { text: "title".into(), ..Filters::default() };
        assert_eq!(store.query(View::Albums, &filtered, Order::Added, Some(fresh.as_str()), 100).unwrap_err().code, -32602);
        assert_eq!(store.query(View::Tracks, &Filters::default(), Order::Added, Some(fresh.as_str()), 100).unwrap_err().code, -32602);
        assert_eq!(store.query(View::Albums, &Filters::default(), Order::Added, Some("***"), 100).unwrap_err().code, -32602);
        assert_eq!(store.query(View::Albums, &Filters::default(), Order::Duration, None, 100).unwrap_err().code, -32602);
        assert!(store.query(View::Albums, &Filters::default(), Order::Added, Some(fresh.as_str()), 100).is_ok());
    }

    #[test]
    fn a_removed_row_keeps_the_cursor_valid() {
        let (_folder, store) = open();
        let rows: Vec<Row> = (1..=250).map(|n| sample(Source::Albums, n)).collect();
        publish(&store, &rows);
        let everything = read_all(&store, View::Albums, &Filters::default(), Order::Added, 100);
        let first = store.query(View::Albums, &Filters::default(), Order::Added, None, 100).unwrap();
        let before = store.status().unwrap();
        assert!(store.remove(&everything[149]).unwrap(), "a row of page two");
        assert!(store.remove(&format!("{}@favorites:x", everything[10])).unwrap(), "a row page one already showed");
        assert!(!store.remove("album:9999").unwrap());
        assert!(!store.remove("folder:abc").unwrap());
        let after = store.status().unwrap();
        assert_eq!(after.revision, before.revision + 2);
        assert_eq!(after.items, 248);
        assert_eq!(after.generation, before.generation);

        let second = store.query(View::Albums, &Filters::default(), Order::Added, first.next.as_deref(), 100).unwrap();
        let second = refs(&second);
        let expected: Vec<String> = everything[100..201].iter().filter(|reference| **reference != everything[149]).cloned().collect();
        assert_eq!(second, expected, "page two starts where page one stopped and skips only the removed row");
        let shown: HashSet<String> = refs(&first).into_iter().collect();
        assert!(second.iter().all(|reference| !shown.contains(reference)));
    }

    #[test]
    fn text_filter_treats_wildcards_literally() {
        let (_folder, store) = open();
        publish(&store, &[
            titled(Source::Albums, 1, "100% Pure", ""),
            titled(Source::Albums, 2, "1000 Ways", ""),
            titled(Source::Albums, 3, "axb", ""),
            titled(Source::Albums, 4, "a_b side", ""),
            titled(Source::Albums, 5, "back\\slash", ""),
            titled(Source::Albums, 6, "Don't \"Stop\"", ""),
        ]);
        let find = |text: &str| {
            sorted(read_all(&store, View::Albums, &Filters { text: text.into(), ..Filters::default() }, Order::Added, 100))
        };
        assert_eq!(find("100%"), names(&["album:0001"]));
        assert_eq!(find("100"), names(&["album:0001", "album:0002"]));
        assert_eq!(find("a_b"), names(&["album:0004"]));
        assert_eq!(find("%"), names(&["album:0001"]));
        assert_eq!(find("_"), names(&["album:0004"]));
        assert_eq!(find("k\\s"), names(&["album:0005"]));
        assert_eq!(find("don't"), names(&["album:0006"]));
        assert_eq!(find("\"stop\""), names(&["album:0006"]));
        assert_eq!(find("   "), sorted(read_all(&store, View::Albums, &Filters::default(), Order::Added, 100)));
    }

    #[test]
    fn text_filter_ignores_case_and_accents() {
        let (_folder, store) = open();
        publish(&store, &[
            titled(Source::Albums, 1, "Café", ""),
            titled(Source::Albums, 2, "Cafeteria", ""),
            titled(Source::Tracks, 3, "Halo", "Beyoncé"),
            titled(Source::Albums, 4, "Tea", ""),
        ]);
        let find = |view: View, text: &str| {
            sorted(read_all(&store, view, &Filters { text: text.into(), ..Filters::default() }, Order::Added, 100))
        };
        assert_eq!(find(View::Albums, "cafe"), names(&["album:0001", "album:0002"]));
        assert_eq!(find(View::Albums, "CAFÉ"), names(&["album:0001", "album:0002"]));
        assert_eq!(find(View::Albums, "café"), names(&["album:0001", "album:0002"]));
        assert_eq!(find(View::Tracks, "beyonce halo"), names(&["track:0003"]));
        assert_eq!(find(View::All, "BEYONCÉ"), names(&["track:0003"]));
        assert!(find(View::All, "beyonce tea").is_empty(), "every word must match");
    }

    #[test]
    fn filters_narrow_each_view() {
        let (_folder, store) = open();
        let mut rows = Vec::new();
        for source in [Source::Albums, Source::Tracks] {
            for (n, hires, explicit) in [(1, false, false), (2, true, false), (3, false, true), (4, true, true)] {
                let mut row = sample(source, n);
                row.hires = hires;
                row.explicit = explicit;
                rows.push(row);
            }
        }
        for (n, owner, folder) in [(1, "me", ""), (2, "tidal", "folder:a"), (3, "other", "folder:a"), (4, "me", "folder:b")] {
            let mut row = sample(Source::Playlists, n);
            row.owner = owner;
            row.folder = folder.to_string();
            row.hires = n == 1;
            rows.push(row);
        }
        for (n, kind) in [(1, "mix"), (2, "radio"), (3, "radio")] {
            let mut row = sample(Source::Mixes, n);
            row.mix_kind = kind;
            rows.push(row);
        }
        publish(&store, &rows);
        let find = |view: View, filters: Filters| sorted(read_all(&store, view, &filters, orders(view)[0], 100));
        let hires = || Filters { hires: true, ..Filters::default() };
        let explicit = || Filters { explicit: true, ..Filters::default() };
        let owner = |value: &str| Filters { owner: value.into(), ..Filters::default() };
        let folder = |value: &str| Filters { folder: value.into(), ..Filters::default() };
        let mix_kind = |value: &str| Filters { mix_kind: value.into(), ..Filters::default() };

        assert_eq!(find(View::Albums, hires()), names(&["album:0002", "album:0004"]));
        assert_eq!(find(View::Albums, explicit()), names(&["album:0003", "album:0004"]));
        assert_eq!(find(View::Albums, Filters { hires: true, explicit: true, ..Filters::default() }), names(&["album:0004"]));
        assert_eq!(find(View::Tracks, hires()), names(&["track:0002", "track:0004"]));
        assert_eq!(find(View::Tracks, explicit()), names(&["track:0003", "track:0004"]));
        assert_eq!(find(View::Albums, owner("me")), find(View::Albums, Filters::default()),
            "a filter the view does not offer is ignored");
        assert_eq!(find(View::Albums, Filters::default()).len(), 4);

        assert_eq!(find(View::Playlists, owner("me")), names(&["playlist:0001", "playlist:0004"]));
        assert_eq!(find(View::Playlists, owner("tidal")), names(&["playlist:0002"]));
        assert_eq!(find(View::Playlists, owner("other")), names(&["playlist:0003"]));
        assert_eq!(find(View::Playlists, owner("all")).len(), 4);
        assert_eq!(find(View::Playlists, owner("")).len(), 4);
        assert_eq!(find(View::Playlists, folder("root")), names(&["playlist:0001"]));
        assert_eq!(find(View::Playlists, folder("folder:a")), names(&["playlist:0002", "playlist:0003"]));
        assert_eq!(find(View::Playlists, folder("all")).len(), 4);
        assert!(find(View::Playlists, folder("folder:")).is_empty(), "a folder without an id names none");
        assert_eq!(find(View::Playlists, Filters { owner: "other".into(), folder: "folder:a".into(), ..Filters::default() }),
            names(&["playlist:0003"]));
        assert_eq!(find(View::Playlists, hires()).len(), 4, "Hi-Res is not a playlist filter");
        assert_eq!(find(View::Playlists, explicit()).len(), 4, "explicit is not a playlist filter");
        assert_eq!(find(View::Playlists, mix_kind("radio")).len(), 4, "the mix kind is not a playlist filter");

        assert_eq!(find(View::Mixes, mix_kind("mix")), names(&["mix:0001"]));
        assert_eq!(find(View::Mixes, mix_kind("radio")), names(&["mix:0002", "mix:0003"]));
        assert_eq!(find(View::Mixes, mix_kind("all")).len(), 3);
        assert_eq!(find(View::Mixes, owner("me")).len(), 3, "the owner is not a mix filter");
        assert_eq!(find(View::All, hires()).len(), rows.len(), "All offers no Hi-Res filter");
    }

    #[test]
    fn all_mixes_kinds_by_date_added() {
        let (_folder, store) = open();
        let dated = |source: Source, n: usize, added: i64| {
            let mut row = sample(source, n);
            row.keys.added = added;
            row
        };
        publish(&store, &[
            dated(Source::Albums, 2, 1000),
            dated(Source::Playlists, 1, 2000),
            dated(Source::Artists, 1, 3000),
            dated(Source::Mixes, 1, 2500),
            dated(Source::Tracks, 1, 4000),
            dated(Source::Albums, 1, 5000),
        ]);
        let newest = read_all(&store, View::All, &Filters::default(), Order::Added, 100);
        assert_eq!(newest, ["album:0001", "track:0001", "artist:0001", "mix:0001", "playlist:0001", "album:0002"]);
        let mut oldest = read_all(&store, View::All, &Filters::default(), Order::AddedReverse, 2);
        oldest.reverse();
        assert_eq!(oldest, newest);
    }

    #[test]
    fn another_accounts_file_is_refused() {
        let folder = tempfile::tempdir().unwrap();
        drop(Store::open(folder.path(), "7").unwrap());
        let library = folder.path().join("library");
        for suffix in ["", "-wal", "-shm"] {
            let from = library.join(format!("7.sqlite{suffix}"));
            if from.exists() {
                std::fs::rename(&from, library.join(format!("8.sqlite{suffix}"))).unwrap();
            }
        }
        let refused = Store::open(folder.path(), "8").err().expect("a copy written for account 7 is not account 8's");
        assert_eq!(refused.code, -32000);
        assert!(Store::open(folder.path(), "../7").is_err());
        assert!(Store::open(folder.path(), "").is_err());
    }

    #[test]
    fn the_copy_is_private_and_goes_with_its_account() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(folder.path(), "7").unwrap();
        assert_eq!(store.user(), "7");
        publish(&store, &[sample(Source::Albums, 1)]);
        let path = folder.path().join("library/7.sqlite");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        }
        drop(store);
        delete_account(folder.path(), "7").unwrap();
        assert!(!path.exists());
        delete_account(folder.path(), "7").unwrap();
        delete_account(folder.path(), "").unwrap();
        let reopened = Store::open(folder.path(), "7").unwrap();
        assert_eq!(reopened.status().unwrap(), Status::default());
    }

    #[test]
    fn a_building_generation_does_not_survive_a_restart() {
        let folder = tempfile::tempdir().unwrap();
        let (published, abandoned) = {
            let store = Store::open(folder.path(), "7").unwrap();
            let published = publish(&store, &[sample(Source::Albums, 1)]);
            let abandoned = store.begin().unwrap();
            store.ingest(abandoned, &[sample(Source::Albums, 2)]).unwrap();
            (published, abandoned)
        };
        let store = Store::open(folder.path(), "7").unwrap();
        assert_eq!(store.status().unwrap().generation, published);
        assert!(store.publish(abandoned, 10, &[]).is_err());
        assert!(store.ingest(abandoned, &[sample(Source::Albums, 3)]).is_err());
        assert_eq!(read_all(&store, View::Albums, &Filters::default(), Order::Added, 100), ["album:0001"]);
        let next = store.begin().unwrap();
        assert!(next > abandoned, "a generation id is never reused");
        store.discard_building().unwrap();
        assert!(store.ingest(next, &[sample(Source::Albums, 3)]).is_err());
        assert_eq!(store.status().unwrap().generation, published);
    }

    #[test]
    fn folders_marks_and_artist_pictures_are_kept() {
        let (_folder, store) = open();
        let mut pictureless = sample(Source::Artists, 1);
        pictureless.card["image"] = json!("");
        pictureless.card["image_fallback"] = json!("user-star");
        let pictured = sample(Source::Artists, 2);
        let first = store.begin().unwrap();
        store.ingest(first, &[pictureless, pictured, sample(Source::Playlists, 1)]).unwrap();
        store.put_folders(first, &[
            ("folder:b".to_string(), "Rock".to_string(), String::new()),
            ("folder:a".to_string(), "jazz".to_string(), "folder:b".to_string()),
        ]).unwrap();
        assert!(store.folders().unwrap().is_empty(), "folders show once published");
        store.publish(first, 100, &[]).unwrap();
        let folders = vec![("folder:a".to_string(), "jazz".to_string()), ("folder:b".to_string(), "Rock".to_string())];
        assert_eq!(store.folders().unwrap(), folders);
        let second = store.begin().unwrap();
        assert_eq!(store.copy_source(first, second, Source::Playlists).unwrap(), 1, "folders are not counted as rows");
        assert_eq!(store.copy_source(first, second, Source::Artists).unwrap(), 2);
        store.publish(second, 200, &[]).unwrap();
        assert_eq!(store.folders().unwrap(), folders, "copying playlists keeps their folders");
        assert_eq!(store.status().unwrap().items, 3);

        store.set_mark(Source::Tracks, 12, "7").unwrap();
        store.set_mark(Source::Albums, 3, "4").unwrap();
        store.set_mark(Source::Albums, 4, "5").unwrap();
        assert_eq!(store.marks().unwrap(), vec![(Source::Albums, 4, "5".to_string()), (Source::Tracks, 12, "7".to_string())]);
        store.touch(300).unwrap();
        assert_eq!(store.status().unwrap().checked_at, 300);

        assert_eq!(store.artists_missing_art(1000, 20).unwrap(), ["0001"]);
        store.set_artwork("0001", None, 1000, 1000 + 604_800).unwrap();
        assert!(store.artists_missing_art(2000, 20).unwrap().is_empty(), "an empty answer waits until its retry");
        assert_eq!(store.artists_missing_art(1000 + 604_800, 20).unwrap(), ["0001"]);
        store.set_artwork("0001", Some("https://evil.example/x.jpg"), 1500, 1500 + 604_800).unwrap();
        assert_eq!(store.artwork("0001").unwrap().unwrap().image, None, "an untrusted host is not kept");
        let cover = "https://resources.tidal.com/images/cc/dd/640x640.jpg";
        store.set_artwork("0001", Some(cover), 3000, 3000 + 604_800).unwrap();
        assert_eq!(store.artwork("0001").unwrap(), Some(Artwork { image: Some(cover.into()), checked_at: 3000, retry_at: 3000 + 604_800 }));
        assert!(store.artists_missing_art(10_000_000, 20).unwrap().is_empty(), "a found picture is not looked up again");
        let profiles = store.query(View::Profiles, &Filters::default(), Order::Title, None, 100).unwrap();
        let filled = profiles.items.iter().find(|item| item["ref"] == "artist:0001").unwrap();
        assert_eq!(filled["image"], cover);
        assert!(filled.get("image_fallback").is_none());
        assert!(store.artwork("0404").unwrap().is_none());
    }

    fn mark(source: Source, total: i64, newest: &str, downloaded: bool) -> Mark {
        Mark { source, total, newest: newest.to_string(), downloaded }
    }

    #[test]
    fn a_publish_records_exactly_the_marks_of_its_copy() {
        let (_folder, store) = open();
        assert_eq!(store.downloaded_at().unwrap(), None);
        let first = store.begin().unwrap();
        store.ingest(first, &[sample(Source::Albums, 1), sample(Source::Albums, 2), sample(Source::Tracks, 1)]).unwrap();
        assert_eq!(store.count(first).unwrap(), 3, "rows of the generation being built");
        let published = store
            .publish(first, 100, &[mark(Source::Albums, 2, "a2", true), mark(Source::Tracks, 1, "t1", true)])
            .unwrap();
        assert_eq!(published, 3, "the publish answers the copy's rows");
        assert_eq!(store.marks().unwrap(), vec![(Source::Albums, 2, "a2".to_string()), (Source::Tracks, 1, "t1".to_string())]);
        assert_eq!(store.downloaded_at().unwrap(), Some(100));

        // Albums carried over, tracks downloaded again, playlists new.
        let second = store.begin().unwrap();
        assert_eq!(store.copy_source(first, second, Source::Albums).unwrap(), 2);
        store.ingest(second, &[sample(Source::Tracks, 1), sample(Source::Playlists, 1)]).unwrap();
        store
            .publish(second, 200, &[mark(Source::Albums, 2, "a2", false), mark(Source::Playlists, 1, "p1", true)])
            .unwrap();
        assert_eq!(store.marks().unwrap(), vec![(Source::Albums, 2, "a2".to_string()), (Source::Playlists, 1, "p1".to_string())],
            "a source left out keeps no mark");
        assert_eq!(store.downloaded_at().unwrap(), Some(100), "a source carried over keeps the time it was downloaded");

        // A publish that fails after writing changes nothing.
        let third = store.begin().unwrap();
        store.ingest(third, &[sample(Source::Albums, 9)]).unwrap();
        store.fail_next("publish", Failure::new("Library copy: disk I/O error"));
        assert!(store.publish(third, 300, &[mark(Source::Albums, 1, "a9", true)]).is_err());
        let status = store.status().unwrap();
        assert_eq!((status.generation, status.items), (second, 4));
        assert_eq!(store.marks().unwrap().len(), 2, "the marks are those of the copy still published");
        assert_eq!(store.downloaded_at().unwrap(), Some(100));
    }

    #[test]
    fn copying_a_source_replaces_what_it_had_in_the_new_generation() {
        let (_folder, store) = open();
        let first = store.begin().unwrap();
        store.ingest(first, &[sample(Source::Tracks, 1), sample(Source::Playlists, 1)]).unwrap();
        store.put_folders(first, &[("folder:a".to_string(), "A".to_string(), String::new())]).unwrap();
        store.publish(first, 100, &[]).unwrap();

        let second = store.begin().unwrap();
        store.ingest(second, &[sample(Source::Tracks, 2), sample(Source::Tracks, 3), sample(Source::Playlists, 2)]).unwrap();
        store.put_folders(second, &[("folder:b".to_string(), "B".to_string(), String::new())]).unwrap();
        assert_eq!(store.copy_source(first, second, Source::Tracks).unwrap(), 1);
        assert_eq!(store.copy_source(first, second, Source::Playlists).unwrap(), 1);
        assert_eq!(store.copy_source(0, second, Source::Mixes).unwrap(), 0, "from no copy a source stays empty");
        store.publish(second, 200, &[]).unwrap();
        assert_eq!(read_all(&store, View::Tracks, &Filters::default(), Order::Added, 100), ["track:0001"]);
        assert_eq!(read_all(&store, View::Playlists, &Filters::default(), Order::Title, 100), ["playlist:0001"]);
        assert_eq!(store.folders().unwrap(), [("folder:a".to_string(), "A".to_string())]);
    }
}
