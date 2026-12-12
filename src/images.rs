//! Image URLs for Tidal entities, sized for where they are shown.

use crate::json::{at, first, int_at, truthy};
use serde_json::Value;

const HOST_PREFIX: &str = "https://resources.tidal.com/";
const IMAGE_ROOT: &str = "https://resources.tidal.com/images";
/// Smallest width a mix image may have to serve a card.
const MIX_CARD_MIN_WIDTH: i64 = 640;

/// Where an image is shown: a card in a shelf, or the header of its own page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageUse {
    Card,
    Header,
}

/// Only the one image host the manifest allows, over https.
pub fn trusted(url: &str) -> bool {
    url.starts_with(HOST_PREFIX)
}

pub fn image_url(value: &Value, kind: &str, usage: ImageUse) -> String {
    let pick = |card: &'static str, header: &'static str| if usage == ImageUse::Card { card } else { header };
    match kind {
        "artist" => sized(first(value, &["picture"]), "750x750"),
        "album" => sized(first(value, &["cover"]), pick("640x640", "1280x1280")),
        "track" => {
            let own = first(value, &["cover"]);
            if truthy(own) { sized(own, pick("640x640", "1280x1280")) } else { image_url(at(value, "album"), "album", usage) }
        }
        _ => playlist_image(value, usage),
    }
}

/// Playlists and mixes: a square image first, then a rectangular one, then the sized list a mix carries.
fn playlist_image(value: &Value, usage: ImageUse) -> String {
    let square = at(value, "squareImage");
    if truthy(square) {
        return sized(square, if usage == ImageUse::Card { "640x640" } else { "1080x1080" });
    }
    let rectangle = at(value, "image");
    if truthy(rectangle) {
        return sized(rectangle, if usage == ImageUse::Card { "750x500" } else { "1080x720" });
    }
    let listed = listed_image(first(value, &["images", "mixImages"]), usage);
    if !listed.is_empty() {
        return listed;
    }
    sized(first(value, &["cover", "picture"]), if usage == ImageUse::Card { "640x640" } else { "1080x1080" })
}

/// One entry of a `{width, url}` list: the smallest that fits a card, the largest for a header.
fn listed_image(images: &Value, usage: ImageUse) -> String {
    let entries: Vec<&Value> = match images {
        Value::Array(items) => items.iter().collect(),
        Value::Object(fields) => fields.values().collect(),
        _ => return String::new(),
    };
    let mut found: Vec<(i64, &str)> = entries.into_iter()
        .filter_map(|entry| at(entry, "url").as_str().filter(|url| trusted(url)).map(|url| (int_at(entry, "width", 0), url)))
        .collect();
    found.sort_by_key(|(width, _)| *width);
    let chosen = match usage {
        ImageUse::Header => found.last(),
        ImageUse::Card => found.iter().find(|(width, _)| *width >= MIX_CARD_MIN_WIDTH).or(found.last()),
    };
    chosen.map(|(_, url)| url.to_string()).unwrap_or_default()
}

/// A uuid-style key becomes a sized URL; a full URL is kept only from the trusted host.
fn sized(key: &Value, size: &str) -> String {
    let Some(key) = key.as_str().filter(|key| !key.is_empty()) else { return String::new() };
    if key.starts_with("https://") || key.starts_with("http://") {
        return if trusted(key) { key.to_string() } else { String::new() };
    }
    format!("{IMAGE_ROOT}/{}/{size}.jpg", key.replace('-', "/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn album_covers_take_their_card_and_header_sizes() {
        let album = json!({"cover": "ab-cd"});
        assert_eq!(image_url(&album, "album", ImageUse::Card), "https://resources.tidal.com/images/ab/cd/640x640.jpg");
        assert_eq!(image_url(&album, "album", ImageUse::Header), "https://resources.tidal.com/images/ab/cd/1280x1280.jpg");
    }

    #[test]
    fn a_track_uses_its_album_cover() {
        let track = json!({"album": {"cover": "ab-cd"}});
        assert_eq!(image_url(&track, "track", ImageUse::Card), "https://resources.tidal.com/images/ab/cd/640x640.jpg");
    }

    #[test]
    fn artist_pictures_use_750() {
        let artist = json!({"picture": "aa-bb"});
        for usage in [ImageUse::Card, ImageUse::Header] {
            assert_eq!(image_url(&artist, "artist", usage), "https://resources.tidal.com/images/aa/bb/750x750.jpg");
        }
    }

    #[test]
    fn playlists_prefer_the_square_image_and_a_rectangle_keeps_its_shape() {
        let both = json!({"squareImage": "sq-1", "image": "re-1"});
        assert_eq!(image_url(&both, "playlist", ImageUse::Card), "https://resources.tidal.com/images/sq/1/640x640.jpg");
        assert_eq!(image_url(&both, "playlist", ImageUse::Header), "https://resources.tidal.com/images/sq/1/1080x1080.jpg");
        let rectangle = json!({"image": "re-1"});
        assert_eq!(image_url(&rectangle, "playlist", ImageUse::Card), "https://resources.tidal.com/images/re/1/750x500.jpg");
        assert_eq!(image_url(&rectangle, "playlist", ImageUse::Header), "https://resources.tidal.com/images/re/1/1080x720.jpg");
    }

    #[test]
    fn mixes_take_the_smallest_fit_for_cards_and_the_largest_for_headers() {
        let mix = json!({"images": {
            "SMALL": {"width": 320, "url": "https://resources.tidal.com/images/m/320x320.jpg"},
            "MEDIUM": {"width": 640, "url": "https://resources.tidal.com/images/m/640x640.jpg"},
            "LARGE": {"width": 1500, "url": "https://resources.tidal.com/images/m/1500x1500.jpg"}}});
        assert!(image_url(&mix, "mix", ImageUse::Card).ends_with("/640x640.jpg"));
        assert!(image_url(&mix, "mix", ImageUse::Header).ends_with("/1500x1500.jpg"));
        let small = json!({"images": {"SMALL": {"width": 320, "url": "https://resources.tidal.com/images/m/320x320.jpg"}}});
        assert!(image_url(&small, "mix", ImageUse::Card).ends_with("/320x320.jpg"));
    }

    #[test]
    fn untrusted_hosts_are_dropped() {
        assert_eq!(image_url(&json!({"cover": "https://example.com/x.jpg"}), "album", ImageUse::Card), "");
        assert!(!trusted("http://resources.tidal.com/x.jpg"));
        assert!(trusted("https://resources.tidal.com/images/a/b/640x640.jpg"));
    }
}
