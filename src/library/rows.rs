//! Tidal collection entries mapped to the rows the local copy keeps: the card
//! the host shows, plus the keys every order and filter reads.

use crate::items::{card, ident, unbox};
use crate::json::{at, fold, str_at, text};
use serde_json::{json, Value};

/// Longest sort key kept, in bytes, so a cursor that carries one stays small.
const MAX_KEY_BYTES: usize = 512;

/// Where a row comes from in the account's collection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Source {
    Albums,
    Artists,
    Tracks,
    Playlists,
    Mixes,
}

impl Source {
    /// Every source, in the order a sync fetches them.
    pub const ALL: [Source; 5] = [Source::Albums, Source::Artists, Source::Tracks, Source::Playlists, Source::Mixes];

    pub fn id(self) -> &'static str {
        match self {
            Source::Albums => "albums",
            Source::Artists => "artists",
            Source::Tracks => "tracks",
            Source::Playlists => "playlists",
            Source::Mixes => "mixes",
        }
    }

    pub fn parse(id: &str) -> Option<Source> {
        Source::ALL.into_iter().find(|source| source.id() == id)
    }

    /// The kind of row the source lists; to the host a mix is a playlist.
    pub fn kind(self) -> &'static str {
        match self {
            Source::Albums => "album",
            Source::Artists => "artist",
            Source::Tracks => "track",
            Source::Playlists | Source::Mixes => "playlist",
        }
    }
}

/// The values every order sorts by. Text keys are folded; dates are epoch
/// milliseconds, and 0 when unknown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SortKeys {
    pub added: i64,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub release: i64,
    pub duration: i64,
    pub updated: i64,
    pub created: i64,
}

/// One entry of the collection as the local copy stores it.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub source: Source,
    pub kind: &'static str,
    pub reference: String,
    pub card: Value,
    pub keys: SortKeys,
    pub hires: bool,
    pub explicit: bool,
    pub owner: &'static str,
    pub folder: String,
    pub mix_kind: &'static str,
    pub search_text: String,
}

/// The row for one raw collection entry, or `None` when it is not a usable
/// entry of that source. `folder` is the native folder of a playlist: "" for
/// the top level, otherwise `folder:<id>`.
pub fn row(source: Source, entry: &Value, user: &str, folder: &str) -> Option<Row> {
    match source {
        Source::Albums | Source::Artists | Source::Tracks => favorite(source, entry, user),
        Source::Playlists => playlist(entry, user, folder),
        Source::Mixes => mix(entry, user),
    }
}

/// The source a reference belongs to, ignoring any context suffix.
pub fn source_of(reference: &str) -> Option<Source> {
    let base = reference.split('@').next().unwrap_or("");
    let (kind, key) = base.split_once(':')?;
    if key.is_empty() {
        return None;
    }
    match kind {
        "album" => Some(Source::Albums),
        "artist" => Some(Source::Artists),
        "track" => Some(Source::Tracks),
        "playlist" => Some(Source::Playlists),
        "mix" => Some(Source::Mixes),
        _ => None,
    }
}

/// Whether a saved mix is a radio, seeded by one track or artist, or a mix.
pub fn mix_kind(mix_type: &str) -> &'static str {
    if matches!(mix_type, "TRACK_MIX" | "ARTIST_MIX") { "radio" } else { "mix" }
}

/// Text folded for search and sorting: case folded and Latin accents removed.
pub fn search_key(value: &str) -> String {
    let folded = fold(value);
    let mut out = String::with_capacity(folded.len());
    for ch in folded.chars() {
        match plain(ch) {
            Some(base) => out.push_str(base),
            None => out.push(ch),
        }
    }
    out
}

/// The unaccented form of a Latin letter; combining marks become nothing.
fn plain(ch: char) -> Option<&'static str> {
    Some(match ch {
        '\u{300}'..='\u{36f}' => "",
        '\u{c0}'..='\u{c5}' | '\u{e0}'..='\u{e5}' | '\u{100}'..='\u{105}' | '\u{1cd}'..='\u{1ce}' => "a",
        '\u{1ea0}'..='\u{1eb7}' => "a",
        '\u{c6}' | '\u{e6}' => "ae",
        '\u{c7}' | '\u{e7}' | '\u{106}'..='\u{10d}' => "c",
        '\u{d0}' | '\u{f0}' | '\u{10e}'..='\u{111}' => "d",
        '\u{c8}'..='\u{cb}' | '\u{e8}'..='\u{eb}' | '\u{112}'..='\u{11b}' | '\u{1eb8}'..='\u{1ec7}' => "e",
        '\u{11c}'..='\u{123}' => "g",
        '\u{124}'..='\u{127}' => "h",
        '\u{cc}'..='\u{cf}' | '\u{ec}'..='\u{ef}' | '\u{128}'..='\u{131}' | '\u{1cf}'..='\u{1d0}' => "i",
        '\u{1ec8}'..='\u{1ecb}' => "i",
        '\u{132}'..='\u{133}' => "ij",
        '\u{134}'..='\u{135}' => "j",
        '\u{136}'..='\u{138}' => "k",
        '\u{139}'..='\u{142}' => "l",
        '\u{d1}' | '\u{f1}' | '\u{143}'..='\u{14b}' => "n",
        '\u{d2}'..='\u{d6}' | '\u{d8}' | '\u{f2}'..='\u{f6}' | '\u{f8}' | '\u{14c}'..='\u{151}' => "o",
        '\u{1a0}'..='\u{1a1}' | '\u{1d1}'..='\u{1d2}' | '\u{1ecc}'..='\u{1ee3}' => "o",
        '\u{152}'..='\u{153}' => "oe",
        '\u{154}'..='\u{159}' => "r",
        '\u{15a}'..='\u{161}' | '\u{17f}' | '\u{218}'..='\u{219}' => "s",
        '\u{162}'..='\u{167}' | '\u{21a}'..='\u{21b}' => "t",
        '\u{de}' | '\u{fe}' => "th",
        '\u{d9}'..='\u{dc}' | '\u{f9}'..='\u{fc}' | '\u{168}'..='\u{173}' | '\u{1af}'..='\u{1b0}' => "u",
        '\u{1d3}'..='\u{1dc}' | '\u{1ee4}'..='\u{1ef1}' => "u",
        '\u{174}'..='\u{175}' => "w",
        '\u{dd}' | '\u{fd}' | '\u{ff}' | '\u{176}'..='\u{178}' | '\u{1ef2}'..='\u{1ef9}' => "y",
        '\u{179}'..='\u{17e}' => "z",
        _ => return None,
    })
}

/// Epoch milliseconds of a date Tidal sends: ISO 8601 with an offset ("+0000",
/// "+00:00" or "Z", with or without a fraction), a bare "YYYY-MM-DD" at 00:00
/// UTC, or a number of seconds or milliseconds. Anything else is 0.
pub fn millis(value: &Value) -> i64 {
    match value {
        Value::Number(number) => number.as_i64()
            .map(|found| if found.abs() >= 100_000_000_000 { found } else { found.saturating_mul(1000) })
            .unwrap_or(0),
        Value::String(raw) => parse_millis(raw.trim()).unwrap_or(0),
        _ => 0,
    }
}

fn parse_millis(raw: &str) -> Option<i64> {
    if raw.is_empty() {
        return None;
    }
    if let Ok(date) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(date.timestamp_millis());
    }
    let zoned = match raw.strip_suffix('Z') {
        Some(rest) => format!("{rest}+0000"),
        None => raw.to_string(),
    };
    for format in ["%Y-%m-%dT%H:%M:%S%.f%z", "%Y-%m-%d %H:%M:%S%.f%z"] {
        if let Ok(date) = chrono::DateTime::parse_from_str(&zoned, format) {
            return Some(date.timestamp_millis());
        }
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(raw, format) {
            return Some(naive.and_utc().timestamp_millis());
        }
    }
    let day = chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok()?;
    Some(day.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis())
}

fn sort_key(value: &str) -> String {
    let mut key = search_key(value);
    if key.len() > MAX_KEY_BYTES {
        let mut end = MAX_KEY_BYTES;
        while !key.is_char_boundary(end) {
            end -= 1;
        }
        key.truncate(end);
    }
    key
}

fn key_of(value: &Value) -> String {
    sort_key(&text(value))
}

/// The first date among `values` that parses.
fn first_date(values: &[&Value]) -> i64 {
    values.iter().map(|value| millis(value)).find(|found| *found != 0).unwrap_or(0)
}

/// An album, artist or track favorite: `{"created", "item": {...}}`.
fn favorite(source: Source, entry: &Value, user: &str) -> Option<Row> {
    if ident(unbox(entry)).is_empty() {
        return None;
    }
    let mut item = card(entry, Some(source.kind()), user);
    let keys = SortKeys {
        added: millis(at(entry, "created")),
        title: key_of(&item["title"]),
        artist: key_of(&item["artist"]),
        album: key_of(&item["album"]),
        release: millis(&item["release_date"]),
        duration: item["duration_ms"].as_i64().unwrap_or(0),
        updated: 0,
        created: 0,
    };
    item["favorite"] = json!(true);
    if source == Source::Artists && item["image"].as_str().unwrap_or("").is_empty() {
        item["image_fallback"] = json!("user-star");
    }
    let artist = text(&item["artist"]);
    finish(source, item, keys, "", "", "", &artist)
}

/// A playlist entry of `my-collection/playlists/folders`, with the playlist in `data`.
fn playlist(entry: &Value, user: &str, folder: &str) -> Option<Row> {
    let item_type = text(at(entry, "itemType")).to_uppercase();
    if !item_type.is_empty() && item_type != "PLAYLIST" {
        return None;
    }
    let data = if at(entry, "data").is_object() { at(entry, "data") } else { entry };
    if ident(data).is_empty() {
        return None;
    }
    let mut item = card(data, Some("playlist"), user);
    let belongs = owner(data, user);
    // A playlist of the collection that is not the account's own is one it
    // follows: Tidal's heart for a playlist.
    item["favorite"] = json!(belongs != "me");
    let keys = SortKeys {
        added: first_date(&[at(entry, "addedAt"), at(data, "created")]),
        title: key_of(&item["title"]),
        artist: key_of(&item["artist"]),
        album: String::new(),
        release: 0,
        duration: item["duration_ms"].as_i64().unwrap_or(0),
        updated: first_date(&[at(data, "lastUpdated"), at(entry, "lastModifiedAt")]),
        created: millis(at(data, "created")),
    };
    let artist = text(&item["artist"]);
    finish(Source::Playlists, item, keys, belongs, folder, "", &artist)
}

/// Who a playlist belongs to: the account, Tidal, or another listener.
fn owner(playlist: &Value, user: &str) -> &'static str {
    let creator = text(at(at(playlist, "creator"), "id"));
    if !user.is_empty() && creator == user {
        "me"
    } else if str_at(playlist, "type").eq_ignore_ascii_case("EDITORIAL") || creator == "0" {
        "tidal"
    } else {
        "other"
    }
}

/// A saved mix, the mix itself: `{"id", "mixType", "dateAdded", "title", "subTitle", "images", "updated"}`.
fn mix(entry: &Value, user: &str) -> Option<Row> {
    let found = unbox(entry);
    if ident(found).is_empty() {
        return None;
    }
    let mut item = card(entry, Some("mix"), user);
    let mut subtitle = text(at(found, "subTitle"));
    if subtitle.is_empty() {
        subtitle = text(at(at(found, "subTitleTextInfo"), "text"));
    }
    if !subtitle.is_empty() {
        item["subtitle"] = json!(subtitle);
    }
    item["favorite"] = json!(true);
    let keys = SortKeys {
        added: first_date(&[at(found, "dateAdded"), at(entry, "created"), at(entry, "addedAt")]),
        title: key_of(&item["title"]),
        artist: sort_key(&subtitle),
        album: String::new(),
        release: 0,
        duration: 0,
        updated: millis(at(found, "updated")),
        created: 0,
    };
    finish(Source::Mixes, item, keys, "", "", mix_kind(str_at(found, "mixType")), &subtitle)
}

/// The row around a finished card. `artist` is the second part of the
/// searchable text: the artist, the playlist's creator or the mix's subtitle.
fn finish(source: Source, mut item: Value, keys: SortKeys, owner: &'static str, folder: &str, mix_kind: &'static str,
          artist: &str) -> Option<Row> {
    let reference = item["ref"].as_str().filter(|reference| source_of(reference).is_some())?.to_string();
    if keys.added > 0 {
        item["added_at"] = json!(keys.added / 1000);
    } else if let Some(fields) = item.as_object_mut() {
        fields.remove("added_at");
    }
    let hires = item["quality"]["tier"] == "hi_res";
    item["hires"] = json!(hires);
    let explicit = item["explicit"] == true;
    let search_text = search_key(&format!("{} {} {}", text(&item["title"]), artist, text(&item["album"])));
    Some(Row {
        source,
        kind: source.kind(),
        reference,
        card: item,
        keys,
        hires,
        explicit,
        owner,
        folder: folder.to_string(),
        mix_kind,
        search_text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CREATED: &str = "2026-11-18T13:08:16.380+0000";
    const CREATED_MS: i64 = 1_795_007_296_380;

    fn favorite_entry(item: Value) -> Value {
        json!({"created": CREATED, "item": item})
    }

    #[test]
    fn rows_map_tidal_entries() {
        let album = favorite_entry(json!({"id": 4, "title": "Record", "cover": "ab-cd", "releaseDate": "2019-05-17",
            "artist": {"id": 3, "name": "Artist"}, "explicit": true, "duration": 3000, "numberOfTracks": 10,
            "audioQuality": "LOSSLESS", "mediaMetadata": {"tags": ["LOSSLESS", "HIRES_LOSSLESS"]}}));
        let album = row(Source::Albums, &album, "7", "").expect("an album favorite is a row");
        assert_eq!((album.kind, album.reference.as_str()), ("album", "album:4"));
        assert_eq!(album.keys.added, CREATED_MS);
        assert_eq!(album.keys.release, 1_558_051_200_000);
        assert_eq!(album.keys.title, "record");
        assert_eq!(album.keys.artist, "artist");
        assert_eq!(album.keys.duration, 3_000_000);
        assert!(album.hires && album.explicit);
        assert_eq!((album.owner, album.folder.as_str(), album.mix_kind), ("", "", ""));
        assert_eq!(album.card["added_at"], CREATED_MS / 1000);
        assert_eq!(album.card["favorite"], true);
        assert_eq!(album.card["hires"], true);
        assert_eq!(album.search_text, "record artist ");

        let track = favorite_entry(json!({"id": 7, "title": "Canción", "version": "Live", "duration": 245,
            "artist": {"id": 3, "name": "Artist"}, "album": {"id": 4, "title": "Récord", "cover": "ab-cd"},
            "audioQuality": "LOSSLESS"}));
        let track = row(Source::Tracks, &track, "7", "").expect("a track favorite is a row");
        assert_eq!((track.kind, track.reference.as_str()), ("track", "track:7"));
        assert_eq!(track.keys.title, "cancion (live)");
        assert_eq!(track.keys.album, "record");
        assert_eq!(track.keys.duration, 245_000);
        assert!(!track.hires && !track.explicit);
        assert_eq!(track.search_text, "cancion (live) artist record");

        let pictureless = row(Source::Artists, &favorite_entry(json!({"id": 9, "name": "Néstor", "picture": null})), "7", "")
            .expect("an artist favorite is a row");
        assert_eq!((pictureless.kind, pictureless.reference.as_str()), ("artist", "artist:9"));
        assert_eq!(pictureless.keys.title, "nestor");
        assert_eq!(pictureless.card["image"], "");
        assert_eq!(pictureless.card["image_fallback"], "user-star");
        let pictured = row(Source::Artists, &favorite_entry(json!({"id": 10, "name": "Pictured", "picture": "aa-bb"})), "7", "")
            .unwrap();
        assert!(pictured.card.get("image_fallback").is_none(), "an artist with a picture needs no fallback");
        let covered = json!({"id": 11, "name": "Covered", "selectedAlbumCoverFallback": "cc-dd"});
        let covered = row(Source::Artists, &favorite_entry(covered), "7", "").unwrap();
        assert!(covered.card.get("image_fallback").is_none(), "the album cover fallback fills the image");

        let own = json!({"addedAt": "2026-10-01T09:00:00Z", "lastModifiedAt": "2026-12-01T12:30:00.000+0000",
            "itemType": "PLAYLIST", "name": "Mine", "parent": null, "trn": "trn:playlist:aaa",
            "data": {"uuid": "aaa", "title": "Mine", "created": "2025-03-02T10:00:00.000+0000",
                "lastUpdated": "2026-11-30T08:00:00.000+0000", "creator": {"id": 7}, "type": "USER", "squareImage": "sq-1"}});
        let own = row(Source::Playlists, &own, "7", "folder:f1").expect("a collection playlist is a row");
        assert_eq!((own.kind, own.reference.as_str()), ("playlist", "playlist:aaa"));
        assert_eq!(own.keys.added, 1_790_845_200_000);
        assert_eq!(own.keys.created, 1_740_909_600_000);
        assert_eq!(own.keys.updated, 1_796_025_600_000);
        assert_eq!((own.owner, own.folder.as_str()), ("me", "folder:f1"));
        assert_eq!(own.card["added_at"], 1_790_845_200);
        assert_eq!(own.card["editable"], true);
        assert_eq!(own.card["favorite"], false, "the account's own playlist is not one it follows");

        let editorial = json!({"addedAt": "2026-10-01T09:00:00Z", "lastModifiedAt": "2026-12-01T12:30:00.000+0000",
            "itemType": "PLAYLIST", "data": {"uuid": "bbb", "title": "Hits", "created": "2025-03-02T10:00:00.000+0000",
                "creator": {"id": 0}, "type": "EDITORIAL"}});
        let editorial = row(Source::Playlists, &editorial, "7", "").unwrap();
        assert_eq!((editorial.owner, editorial.folder.as_str()), ("tidal", ""));
        assert_eq!(editorial.card["favorite"], true, "a followed editorial playlist shows its heart");
        assert_eq!(editorial.keys.updated, 1_796_128_200_000, "without lastUpdated the entry's change date is used");
        let shared = json!({"itemType": "PLAYLIST", "data": {"uuid": "ccc", "title": "Theirs", "creator": {"id": 12}, "type": "USER"}});
        let shared = row(Source::Playlists, &shared, "7", "").unwrap();
        assert_eq!(shared.owner, "other");
        assert_eq!(shared.card["favorite"], true, "a followed playlist of another listener shows its heart");
        let folder = json!({"itemType": "FOLDER", "data": {"id": "f2", "name": "Rock"}});
        assert!(row(Source::Playlists, &folder, "7", "").is_none(), "a folder is not a playlist row");

        let large = "https://resources.tidal.com/images/m/1500x1500.jpg";
        let radio = json!({"id": "001abc", "mixType": "TRACK_MIX", "dateAdded": CREATED, "title": "Song Radio",
            "subTitle": "Artist", "updated": "2026-12-01T12:30:00.000+0000",
            "images": {"SMALL": {"url": "https://resources.tidal.com/images/m/320x320.jpg", "width": 320, "height": 320},
                "MEDIUM": {"url": "https://resources.tidal.com/images/m/640x640.jpg", "width": 640, "height": 640},
                "LARGE": {"url": large, "width": 1500, "height": 1500}}});
        let radio = row(Source::Mixes, &radio, "7", "").expect("a saved mix is a row");
        assert_eq!((radio.kind, radio.reference.as_str(), radio.mix_kind), ("playlist", "mix:001abc", "radio"));
        assert_eq!(radio.keys.added, CREATED_MS);
        assert_eq!(radio.keys.updated, 1_796_128_200_000);
        assert_eq!(radio.card["kind"], "playlist");
        assert_eq!(radio.card["ref"], "mix:001abc");
        assert_eq!(radio.card["title"], "Song Radio");
        assert_eq!(radio.card["subtitle"], "Artist");
        assert_eq!(radio.card["image"], "https://resources.tidal.com/images/m/640x640.jpg");
        assert_eq!(radio.search_text, "song radio artist ");
        let mix = json!({"id": "002def", "mixType": "DISCOVERY_MIX", "title": "My Daily Discovery"});
        let mix = row(Source::Mixes, &mix, "7", "").unwrap();
        assert_eq!((mix.mix_kind, mix.keys.added), ("mix", 0));
        assert!(mix.card.get("added_at").is_none(), "an unknown date leaves the card without one");

        assert!(row(Source::Albums, &json!({"created": CREATED, "item": {"title": "No id"}}), "7", "").is_none());
        assert!(row(Source::Mixes, &json!({"title": "No id"}), "7", "").is_none());
    }

    /// A saved mix as `v2/favorites/mixes` lists it (the ledger's M1 shape,
    /// after tidalapi's MixV2): the mix itself, not wrapped in an entry.
    fn saved_mix(id: &str, mix_type: &str) -> Value {
        let image = |width: i64| json!({"url": format!("https://images.tidal.com/0/{id}/{width}.jpg"), "width": width,
            "height": width});
        json!({"id": id, "mixType": mix_type, "dateAdded": CREATED, "title": format!("Mix {id}"), "subTitle": "Artist",
            "images": {"SMALL": image(320), "MEDIUM": image(640), "LARGE": image(1500)},
            "detailImages": {"SMALL": image(320), "MEDIUM": image(640), "LARGE": image(1500)},
            "titleTextInfo": {"text": format!("Mix {id}"), "color": "#FFFFFF"},
            "subTitleTextInfo": {"text": "Artist", "color": "#FFFFFF"},
            "updated": "2026-12-01T12:30:00.000+0000"})
    }

    #[test]
    fn mix_entries_map_to_rows() {
        let kinds = [("TRACK_MIX", "radio"), ("ARTIST_MIX", "radio"), ("DISCOVERY_MIX", "mix"), ("DAILY_MIX", "mix"),
            ("NEW_RELEASE_MIX", "mix"), ("WELCOME_MIX", "mix"), ("SONGWRITER_MIX", "mix"), ("PRODUCER_MIX", "mix"),
            ("HISTORY_ALLTIME_MIX", "mix"), ("HISTORY_MONTHLY_MIX", "mix"), ("HISTORY_YEARLY_MIX", "mix")];
        for (n, (mix_type, kind)) in kinds.into_iter().enumerate() {
            let id = format!("{n:03}abc");
            let found = row(Source::Mixes, &saved_mix(&id, mix_type), "7", "").expect("a saved mix is a row");
            let reference = format!("mix:{id}");
            assert_eq!((found.source, found.kind, found.reference.as_str()), (Source::Mixes, "playlist", reference.as_str()),
                "{mix_type}");
            assert_eq!(found.mix_kind, kind, "{mix_type}");
            assert_eq!(found.keys.added, CREATED_MS, "{mix_type}: added is the date it was saved");
            assert_eq!(found.card["added_at"], CREATED_MS / 1000, "{mix_type}");
            assert_eq!(found.keys.updated, 1_796_128_200_000, "{mix_type}");
            assert_eq!(found.card["ref"], format!("mix:{id}"), "{mix_type}");
            assert_eq!(found.card["title"], format!("Mix {id}"), "{mix_type}");
            assert_eq!(found.card["subtitle"], "Artist", "{mix_type}");
            assert_eq!(found.card["favorite"], true, "{mix_type}: a saved mix is saved");
            assert_eq!(found.card["image"], format!("https://images.tidal.com/0/{id}/640.jpg"), "{mix_type}");
            assert_eq!((found.owner, found.folder.as_str()), ("", ""), "{mix_type}");
        }

        // Only the text infos name it, and the date ends in Z.
        let mut spare = saved_mix("abc999", "ARTIST_MIX");
        for field in ["title", "subTitle"] {
            spare.as_object_mut().unwrap().remove(field);
        }
        spare["dateAdded"] = json!("2026-11-18T13:08:16.380Z");
        let spare = row(Source::Mixes, &spare, "7", "").expect("a saved mix named by its text infos is a row");
        assert_eq!(spare.card["title"], "Mix abc999");
        assert_eq!(spare.card["subtitle"], "Artist");
        assert_eq!(spare.keys.added, CREATED_MS);
        assert_eq!(spare.search_text, "mix abc999 artist ");
    }

    #[test]
    fn dates_become_epoch_milliseconds() {
        assert_eq!(millis(&json!(CREATED)), CREATED_MS);
        assert_eq!(millis(&json!("2026-11-18T13:08:16.380Z")), CREATED_MS);
        assert_eq!(millis(&json!("2026-11-18T13:08:16.380+00:00")), CREATED_MS);
        assert_eq!(millis(&json!("2026-10-01T09:00:00Z")), 1_790_845_200_000);
        assert_eq!(millis(&json!("2026-10-01T09:00:00+0000")), 1_790_845_200_000);
        assert_eq!(millis(&json!("2026-10-01T11:00:00+02:00")), 1_790_845_200_000);
        assert_eq!(millis(&json!("2019-05-17")), 1_558_051_200_000);
        assert_eq!(millis(&json!("someday")), 0);
        assert_eq!(millis(&json!("")), 0);
        assert_eq!(millis(&Value::Null), 0);
        assert_eq!(millis(&json!(1_790_845_200)), 1_790_845_200_000);
        assert_eq!(millis(&json!(1_790_845_200_000_i64)), 1_790_845_200_000);
    }

    #[test]
    fn search_keys_drop_case_and_accents() {
        assert_eq!(search_key("Café"), "cafe");
        assert_eq!(search_key("CAFÉ"), "cafe");
        assert_eq!(search_key("cafe\u{301}"), "cafe");
        assert_eq!(search_key("Ñandú Œuvre Straße"), "nandu oeuvre strasse");
        assert_eq!(search_key("Beyoncé, Sigur Rós & Mötley Crüe"), "beyonce, sigur ros & motley crue");
        assert_eq!(search_key("Đặng Thái Sơn"), "dang thai son");
        assert_eq!(search_key("100% a_b"), "100% a_b");
    }

    #[test]
    fn references_name_their_source() {
        assert_eq!(source_of("album:4"), Some(Source::Albums));
        assert_eq!(source_of("artist:3"), Some(Source::Artists));
        assert_eq!(source_of("track:7@favorites:MY_TRACKS"), Some(Source::Tracks));
        assert_eq!(source_of("playlist:aaa"), Some(Source::Playlists));
        assert_eq!(source_of("mix:001abc"), Some(Source::Mixes));
        assert_eq!(source_of("folder:abc"), None);
        assert_eq!(source_of("album:"), None);
        assert_eq!(source_of("album"), None);
        for source in Source::ALL {
            assert_eq!(Source::parse(source.id()), Some(source));
        }
        let ids: Vec<&str> = Source::ALL.iter().map(|source| source.id()).collect();
        assert_eq!(ids, ["albums", "artists", "tracks", "playlists", "mixes"]);
        assert_eq!(mix_kind("ARTIST_MIX"), "radio");
        assert_eq!(mix_kind("HISTORY_ALLTIME_MIX"), "mix");
    }
}
