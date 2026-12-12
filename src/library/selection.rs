//! What a collection page shows: a view, its filters and order, and where the
//! reader stopped. A selection travels as a `library:v1:` reference.

use crate::i18n::tr;
use crate::state::{Failure, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const MAX_REFERENCE_BYTES: usize = 16_384;
/// The longest search text kept, in bytes; a longer one is cut at a
/// character boundary, never refused.
const MAX_TEXT_BYTES: usize = 256;
/// Folders a choice lists: with "All folders" and "Top level", the 256
/// options a host control takes.
const MAX_FOLDER_OPTIONS: usize = 254;
/// Longest option label a host shows, in bytes.
const MAX_LABEL_BYTES: usize = 256;

/// A part of the collection, with its own kinds, orders and controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum View {
    All,
    Profiles,
    Albums,
    Tracks,
    Playlists,
    Mixes,
}

impl View {
    pub fn id(self) -> &'static str {
        match self {
            View::All => "all",
            View::Profiles => "profiles",
            View::Albums => "albums",
            View::Tracks => "tracks",
            View::Playlists => "playlists",
            View::Mixes => "mixes",
        }
    }

    pub fn parse(id: &str) -> Option<View> {
        [View::All, View::Profiles, View::Albums, View::Tracks, View::Playlists, View::Mixes]
            .into_iter()
            .find(|view| view.id() == id)
    }

    /// The kinds of rows the view lists.
    pub fn kinds(self) -> &'static [&'static str] {
        match self {
            View::All => &["album", "track", "artist", "playlist"],
            View::Profiles => &["artist"],
            View::Albums => &["album"],
            View::Tracks => &["track"],
            View::Playlists | View::Mixes => &["playlist"],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Order {
    Added,
    AddedReverse,
    Title,
    TitleReverse,
    Artist,
    ArtistReverse,
    Album,
    AlbumReverse,
    Release,
    ReleaseReverse,
    Duration,
    DurationReverse,
    Updated,
    UpdatedReverse,
    Created,
    CreatedReverse,
}

const ALL_ORDERS: [Order; 16] = [
    Order::Added,
    Order::AddedReverse,
    Order::Title,
    Order::TitleReverse,
    Order::Artist,
    Order::ArtistReverse,
    Order::Album,
    Order::AlbumReverse,
    Order::Release,
    Order::ReleaseReverse,
    Order::Duration,
    Order::DurationReverse,
    Order::Updated,
    Order::UpdatedReverse,
    Order::Created,
    Order::CreatedReverse,
];

impl Order {
    pub fn value(self) -> &'static str {
        match self {
            Order::Added => "added",
            Order::AddedReverse => "added_reverse",
            Order::Title => "title",
            Order::TitleReverse => "title_reverse",
            Order::Artist => "artist",
            Order::ArtistReverse => "artist_reverse",
            Order::Album => "album",
            Order::AlbumReverse => "album_reverse",
            Order::Release => "release",
            Order::ReleaseReverse => "release_reverse",
            Order::Duration => "duration",
            Order::DurationReverse => "duration_reverse",
            Order::Updated => "updated",
            Order::UpdatedReverse => "updated_reverse",
            Order::Created => "created",
            Order::CreatedReverse => "created_reverse",
        }
    }

    pub fn parse(value: &str) -> Option<Order> {
        ALL_ORDERS.into_iter().find(|order| order.value() == value)
    }

    fn label(self, view: View) -> &'static str {
        match self {
            Order::Added => "Date added (newest first)",
            Order::AddedReverse => "Date added (oldest first)",
            Order::Title if view == View::Profiles => "Name (A\u{2013}Z)",
            Order::TitleReverse if view == View::Profiles => "Name (Z\u{2013}A)",
            Order::Title => "Title (A\u{2013}Z)",
            Order::TitleReverse => "Title (Z\u{2013}A)",
            Order::Artist => "Artist (A\u{2013}Z)",
            Order::ArtistReverse => "Artist (Z\u{2013}A)",
            Order::Album => "Album (A\u{2013}Z)",
            Order::AlbumReverse => "Album (Z\u{2013}A)",
            Order::Release => "Release date (newest first)",
            Order::ReleaseReverse => "Release date (oldest first)",
            Order::Duration => "Duration (shortest first)",
            Order::DurationReverse => "Duration (longest first)",
            Order::Updated => "Last updated (newest first)",
            Order::UpdatedReverse => "Last updated (oldest first)",
            Order::Created => "Created (newest first)",
            Order::CreatedReverse => "Created (oldest first)",
        }
    }
}

/// The orders a view offers; the first one is its default.
pub fn orders(view: View) -> &'static [Order] {
    use Order::*;
    match view {
        View::All | View::Profiles | View::Mixes => &[Added, AddedReverse, Title, TitleReverse],
        View::Albums => &[Added, AddedReverse, Title, TitleReverse, Artist, ArtistReverse, Release, ReleaseReverse],
        View::Tracks => &[
            Added, AddedReverse, Title, TitleReverse, Artist, ArtistReverse, Album, AlbumReverse, Duration,
            DurationReverse,
        ],
        View::Playlists => &[Updated, UpdatedReverse, Created, CreatedReverse, Title, TitleReverse],
    }
}

pub fn order_options(view: View, locale: &str) -> Vec<Value> {
    orders(view).iter().map(|order| json!({"value": order.value(), "label": tr(locale, order.label(view))})).collect()
}

pub fn title(view: View, locale: &str) -> String {
    tr(locale, match view {
        View::All => "All",
        View::Profiles => "Profiles",
        View::Albums => "Albums",
        View::Tracks => "Tracks",
        View::Playlists => "Playlists",
        View::Mixes => "Mixes & Radios",
    })
}

fn choice(key: &str, label: String, options: Vec<(String, String)>) -> Value {
    let options: Vec<Value> = options.into_iter().map(|(value, label)| json!({"value": value, "label": label})).collect();
    json!({"key": key, "type": "choice", "label": label, "options": options})
}

/// A folder name as an option label: without control characters, at most
/// `MAX_LABEL_BYTES`, and never empty.
fn folder_label(name: &str, locale: &str) -> String {
    let shown: String = name.chars().filter(|ch| !ch.is_control()).collect();
    let shown = shown.trim();
    if shown.is_empty() {
        return tr(locale, "Untitled folder");
    }
    let mut end = shown.len().min(MAX_LABEL_BYTES);
    while !shown.is_char_boundary(end) {
        end -= 1;
    }
    shown[..end].to_string()
}

/// The filter controls of a view. `folders` are `(value, name)` pairs.
pub fn filter_controls(view: View, locale: &str, folders: &[(String, String)]) -> Vec<Value> {
    let mut controls = vec![json!({"key": "text", "type": "search", "label": tr(locale, "Search")})];
    let toggle = |key: &str, label: &str| json!({"key": key, "type": "toggle", "label": tr(locale, label)});
    match view {
        View::Albums | View::Tracks => {
            controls.push(toggle("hires", "Hi-Res only"));
            controls.push(toggle("explicit", "Explicit only"));
        }
        View::Playlists => {
            controls.push(choice("owner", tr(locale, "Owner"), vec![
                ("all".into(), tr(locale, "All")),
                ("me".into(), tr(locale, "My playlists")),
                ("tidal".into(), tr(locale, "Tidal")),
                ("other".into(), tr(locale, "Other listeners")),
            ]));
            let mut options = vec![("all".to_string(), tr(locale, "All folders")), ("root".into(), tr(locale, "Top level"))];
            options.extend(
                folders.iter().take(MAX_FOLDER_OPTIONS).map(|(value, name)| (value.clone(), folder_label(name, locale))),
            );
            controls.push(choice("folder", tr(locale, "Folder"), options));
        }
        View::Mixes => controls.push(choice("mix_kind", tr(locale, "Type"), vec![
            ("all".into(), tr(locale, "All")),
            ("mix".into(), tr(locale, "Mixes")),
            ("radio".into(), tr(locale, "Radios")),
        ])),
        View::All | View::Profiles => {}
    }
    controls
}

/// What the reader narrowed the view to. For `owner`, `folder` and
/// `mix_kind`, an empty string and `"all"` both mean everything. A key this
/// version does not know is ignored, so a saved route never stops opening.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Filters {
    pub text: String,
    pub hires: bool,
    pub explicit: bool,
    pub owner: String,
    pub folder: String,
    pub mix_kind: String,
}

impl Filters {
    /// The choices must name one the view offers. The search text is never
    /// refused: it was cut to `MAX_TEXT_BYTES` when read, and the copy reads
    /// its first sixteen words.
    fn check(&self) -> Result<()> {
        let folder = matches!(self.folder.as_str(), "" | "all" | "root") || self.folder.starts_with("folder:");
        let valid = matches!(self.owner.as_str(), "" | "all" | "me" | "tidal" | "other")
            && matches!(self.mix_kind.as_str(), "" | "all" | "mix" | "radio")
            && folder;
        if valid { Ok(()) } else { Err(Failure::invalid("Invalid library filters.")) }
    }
}

/// `text` cut to at most `MAX_TEXT_BYTES`, at a character boundary.
fn clipped(mut text: String) -> String {
    if text.len() > MAX_TEXT_BYTES {
        let mut end = MAX_TEXT_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub view: View,
    pub filters: Filters,
    pub order: Order,
    pub cursor: Option<String>,
    pub generation: Option<i64>,
}

impl Selection {
    fn default_for(view: View) -> Selection {
        Selection { view, filters: Filters::default(), order: orders(view)[0], cursor: None, generation: None }
    }

    /// The selection a request asks for: its reference, then its filters and
    /// order. New filters or a new order restart the listing. A search text
    /// too long is cut, and an order the view does not offer becomes its
    /// default one, so a saved route always opens.
    pub fn read(request: &Value) -> Result<Selection> {
        let reference = request["ref"].as_str().unwrap_or("library:all");
        let invalid = || Failure::invalid("Invalid library reference.");
        let mut selection = if let Some(encoded) = reference.strip_prefix("library:v1:") {
            if encoded.len() > MAX_REFERENCE_BYTES {
                return Err(invalid());
            }
            let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid())?;
            serde_json::from_slice::<Selection>(&bytes).map_err(|_| invalid())?
        } else {
            let view = reference.strip_prefix("library:").and_then(View::parse).ok_or_else(invalid)?;
            Selection::default_for(view)
        };
        if request["filters"].is_object() {
            selection.filters = serde_json::from_value(request["filters"].clone())
                .map_err(|_| Failure::invalid("Invalid library filters."))?;
            selection.cursor = None;
            selection.generation = None;
        }
        if let Some(order) = request.get("order").filter(|value| !value.is_null()) {
            selection.order = order.as_str().and_then(Order::parse).unwrap_or(orders(selection.view)[0]);
            selection.cursor = None;
            selection.generation = None;
        }
        selection.filters.text = clipped(std::mem::take(&mut selection.filters.text));
        selection.filters.check()?;
        if !orders(selection.view).contains(&selection.order) {
            selection.order = orders(selection.view)[0];
            selection.cursor = None;
            selection.generation = None;
        }
        Ok(selection)
    }

    /// The reference that reopens this selection.
    pub fn reference(&self) -> String {
        let bytes = serde_json::to_vec(self).unwrap_or_default();
        format!("library:v1:{}", URL_SAFE_NO_PAD.encode(bytes))
    }

    /// A reference to a view's default selection; it has no cursor, so it
    /// never goes stale.
    pub fn link(view: View) -> String {
        Selection::default_for(view).reference()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(result: Result<Selection>) -> i64 {
        result.err().expect("the input must be rejected").code
    }

    fn encode(value: &Value) -> String {
        format!("library:v1:{}", URL_SAFE_NO_PAD.encode(serde_json::to_vec(value).unwrap()))
    }

    #[test]
    fn a_plain_reference_opens_the_view_with_its_default_order() {
        let selection = Selection::read(&json!({"ref": "library:playlists"})).unwrap();
        assert_eq!(selection.view, View::Playlists);
        assert_eq!(selection.order, Order::Updated);
        assert_eq!(selection.cursor, None);
        assert_eq!(selection.generation, None);
    }

    #[test]
    fn a_selection_round_trips_through_its_reference() {
        let selection = Selection {
            view: View::Albums,
            filters: Filters { text: "blue note".into(), hires: true, ..Filters::default() },
            order: Order::ReleaseReverse,
            cursor: Some("c".into()),
            generation: Some(3),
        };
        let reference = selection.reference();
        assert!(reference.starts_with("library:v1:"));
        let read = Selection::read(&json!({"ref": reference})).unwrap();
        assert_eq!(read, selection);
    }

    #[test]
    fn a_view_link_is_its_default_selection() {
        let read = Selection::read(&json!({"ref": Selection::link(View::Mixes)})).unwrap();
        assert_eq!(read.view, View::Mixes);
        assert_eq!(read.order, Order::Added);
        assert_eq!(read.cursor, None);
        assert_eq!(read.generation, None);
    }

    #[test]
    fn new_filters_or_order_drop_the_cursor() {
        let held = Selection {
            view: View::Tracks,
            filters: Filters::default(),
            order: Order::Added,
            cursor: Some("c".into()),
            generation: Some(3),
        }
        .reference();
        let filtered = Selection::read(&json!({"ref": held, "filters": {"text": "x"}})).unwrap();
        assert_eq!(filtered.filters.text, "x");
        assert!(filtered.cursor.is_none() && filtered.generation.is_none());
        let ordered = Selection::read(&json!({"ref": held, "order": "title"})).unwrap();
        assert_eq!(ordered.order, Order::Title);
        assert!(ordered.cursor.is_none() && ordered.generation.is_none());
        let kept = Selection::read(&json!({"ref": held})).unwrap();
        assert_eq!(kept.cursor.as_deref(), Some("c"));
    }

    #[test]
    fn invalid_input_is_rejected() {
        assert_eq!(code(Selection::read(&json!({"ref": "library:videos"}))), -32602);
        assert_eq!(code(Selection::read(&json!({"ref": "library:playlists", "filters": {"owner": "x"}}))), -32602);
        assert_eq!(code(Selection::read(&json!({"ref": "library:mixes", "filters": {"mix_kind": "x"}}))), -32602);
        assert_eq!(code(Selection::read(&json!({"ref": "library:playlists", "filters": {"folder": "x"}}))), -32602);
        assert_eq!(code(Selection::read(&json!({"ref": "library:v1:***"}))), -32602);
        let unknown = encode(&json!({"view": "all", "filters": {}, "order": "added", "cursor": null, "generation": null, "extra": 1}));
        assert_eq!(code(Selection::read(&json!({"ref": unknown}))), -32602);
        let huge = format!("library:v1:{}", "A".repeat(16385));
        assert_eq!(code(Selection::read(&json!({"ref": huge}))), -32602);
    }

    #[test]
    fn a_search_never_strands_a_route() {
        // A long search text is cut at a character boundary, never refused.
        let cjk = "\u{97f3}".repeat(300);
        let read = Selection::read(&json!({"ref": "library:all", "filters": {"text": cjk}})).unwrap();
        assert!(read.filters.text.len() <= MAX_TEXT_BYTES, "{} bytes", read.filters.text.len());
        assert_eq!(read.filters.text, "\u{97f3}".repeat(MAX_TEXT_BYTES / 3), "cut at a character boundary");
        assert!(cjk.starts_with(&read.filters.text));
        let saved = encode(&json!({"view": "all", "filters": {"text": "a".repeat(300)}, "order": "added", "cursor": null,
            "generation": null}));
        assert_eq!(Selection::read(&json!({"ref": saved})).unwrap().filters.text, "a".repeat(MAX_TEXT_BYTES),
            "a saved route with a long text opens too");
        // More than sixteen words are accepted; the copy reads the first sixteen.
        let words = vec!["w"; 20].join(" ");
        assert_eq!(Selection::read(&json!({"ref": "library:all", "filters": {"text": words.clone()}})).unwrap().filters.text, words);
        // A filter key this version does not know is ignored.
        let unknown_filter = encode(&json!({"view": "all", "filters": {"nope": 1, "text": "x"}, "order": "added", "cursor": null,
            "generation": null}));
        assert_eq!(Selection::read(&json!({"ref": unknown_filter})).unwrap().filters.text, "x");
        let asked = Selection::read(&json!({"ref": "library:albums", "filters": {"nope": true, "hires": true}})).unwrap();
        assert!(asked.filters.hires);
        // An order the view does not offer opens its default order.
        let ordered = Selection::read(&json!({"ref": "library:albums", "order": "duration"})).unwrap();
        assert_eq!(ordered.order, orders(View::Albums)[0]);
        let unknown_order = Selection::read(&json!({"ref": "library:tracks", "order": "loudest"})).unwrap();
        assert_eq!(unknown_order.order, orders(View::Tracks)[0]);
        let saved_order = encode(&json!({"view": "albums", "filters": {}, "order": "duration", "cursor": "c", "generation": 3}));
        let reopened = Selection::read(&json!({"ref": saved_order})).unwrap();
        assert_eq!(reopened.order, Order::Added);
        assert!(reopened.cursor.is_none() && reopened.generation.is_none(), "the listing restarts in its default order");
    }

    #[test]
    fn all_and_empty_mean_the_same_for_choices() {
        let filters = json!({"owner": "all", "folder": "all", "mix_kind": "all"});
        assert!(Selection::read(&json!({"ref": "library:playlists", "filters": filters})).is_ok());
        let folder = json!({"folder": "folder:abc", "owner": "me"});
        assert!(Selection::read(&json!({"ref": "library:playlists", "filters": folder})).is_ok());
        assert!(Selection::read(&json!({"ref": "library:playlists", "filters": {"folder": "root"}})).is_ok());
    }

    const VIEWS: [View; 6] = [View::All, View::Profiles, View::Albums, View::Tracks, View::Playlists, View::Mixes];

    #[test]
    fn controls_and_orders_follow_the_table() {
        let keys = |view: View| -> Vec<String> {
            filter_controls(view, "en", &[]).iter().map(|c| c["key"].as_str().unwrap().to_string()).collect()
        };
        let values = |view: View| -> Vec<String> {
            order_options(view, "en").iter().map(|o| o["value"].as_str().unwrap().to_string()).collect()
        };
        assert_eq!(keys(View::All), ["text"]);
        assert_eq!(keys(View::Profiles), ["text"]);
        assert_eq!(keys(View::Albums), ["text", "hires", "explicit"]);
        assert_eq!(keys(View::Tracks), ["text", "hires", "explicit"]);
        assert_eq!(keys(View::Playlists), ["text", "owner", "folder"]);
        assert_eq!(keys(View::Mixes), ["text", "mix_kind"]);
        assert_eq!(values(View::All), ["added", "added_reverse", "title", "title_reverse"]);
        assert_eq!(values(View::Profiles), ["added", "added_reverse", "title", "title_reverse"]);
        assert_eq!(values(View::Albums), [
            "added", "added_reverse", "title", "title_reverse", "artist", "artist_reverse", "release", "release_reverse"
        ]);
        assert_eq!(values(View::Tracks), [
            "added", "added_reverse", "title", "title_reverse", "artist", "artist_reverse", "album", "album_reverse",
            "duration", "duration_reverse"
        ]);
        assert_eq!(values(View::Playlists), [
            "updated", "updated_reverse", "created", "created_reverse", "title", "title_reverse"
        ]);
        assert_eq!(values(View::Mixes), ["added", "added_reverse", "title", "title_reverse"]);
    }

    #[test]
    fn control_shapes_match_the_contract() {
        let controls = filter_controls(View::Playlists, "en", &[]);
        assert_eq!(controls[0], json!({"key": "text", "type": "search", "label": "Search"}));
        assert_eq!(controls[1]["type"], "choice");
        let owners: Vec<&str> = controls[1]["options"].as_array().unwrap().iter().map(|o| o["value"].as_str().unwrap()).collect();
        assert_eq!(owners, ["all", "me", "tidal", "other"]);
        let toggle = &filter_controls(View::Albums, "en", &[])[1];
        assert_eq!(*toggle, json!({"key": "hires", "type": "toggle", "label": "Hi-Res only"}));
        assert_eq!(order_options(View::Profiles, "en")[2], json!({"value": "title", "label": "Name (A\u{2013}Z)"}));
        let mixes = filter_controls(View::Mixes, "en", &[]);
        let kinds: Vec<&str> = mixes[1]["options"].as_array().unwrap().iter()
            .map(|o| o["value"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["all", "mix", "radio"]);
    }

    #[test]
    fn the_folder_choice_lists_known_folders() {
        let controls = filter_controls(View::Playlists, "en", &[("folder:1".into(), "Rock".into())]);
        let options = controls[2]["options"].as_array().unwrap();
        let values: Vec<&str> = options.iter().map(|o| o["value"].as_str().unwrap()).collect();
        assert_eq!(values, ["all", "root", "folder:1"]);
        assert_eq!(options[2]["label"], "Rock");
        let many: Vec<(String, String)> = (0..300).map(|i| (format!("folder:{i}"), format!("F{i}"))).collect();
        let controls = filter_controls(View::Playlists, "en", &many);
        assert_eq!(controls[2]["options"].as_array().unwrap().len(), 2 + 254);
    }

    #[test]
    fn folder_options_stay_within_the_host_limits() {
        let mut folders: Vec<(String, String)> = (0..300).map(|i| (format!("folder:{i}"), format!("F{i}"))).collect();
        folders[0].1 = " \t ".into();
        folders[1].1 = "\u{20ac}".repeat(134);
        folders[2].1 = "Rock\nPop".into();
        let controls = filter_controls(View::Playlists, "en", &folders);
        let options = controls[2]["options"].as_array().unwrap();
        assert!(options.len() <= 256, "{} options", options.len());
        for option in options {
            let label = option["label"].as_str().unwrap();
            assert!(!label.is_empty(), "{option}");
            assert!(label.len() <= 256, "{} bytes", label.len());
            assert!(!label.chars().any(char::is_control), "{label:?}");
        }
        assert_eq!(options[2]["label"], "Untitled folder");
        assert_eq!(options[2]["value"], "folder:0");
        assert_eq!(options[3]["label"], "\u{20ac}".repeat(85), "a long name is cut at a character boundary");
        assert_eq!(options[4]["label"], "RockPop");
    }

    #[test]
    fn every_view_has_a_kind_title_and_default_order() {
        for view in VIEWS {
            assert_eq!(View::parse(view.id()), Some(view));
            assert!(!view.kinds().is_empty());
            assert!(!title(view, "en").is_empty());
            for order in orders(view) {
                assert_eq!(Order::parse(order.value()), Some(*order));
            }
        }
        assert_eq!(View::All.kinds(), ["album", "track", "artist", "playlist"]);
        assert_eq!(title(View::Mixes, "en"), "Mixes & Radios");
        assert_eq!(title(View::Playlists, "xx"), "Playlists");
    }
}
