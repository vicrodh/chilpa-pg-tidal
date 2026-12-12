//! Image URLs for Tidal entities, sized for where they are shown.

use crate::json::{at, first, int_at};
use serde_json::Value;

const TRUSTED_DOMAIN: &str = "tidal.com";
const IMAGE_ROOT: &str = "https://resources.tidal.com/images";
/// Smallest width a mix image may have to serve a card.
const MIX_CARD_MIN_WIDTH: i64 = 640;

/// Where an image is shown: a card in a shelf, or the header of its own page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageUse {
    Card,
    Header,
}

/// An https URL on `tidal.com` or one of its subdomains, the domain the
/// manifest approves: read as a browser reads it, without a user name, a
/// password or a port other than https's own.
pub fn trusted(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else { return false };
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() || parsed.port().is_some() {
        return false;
    }
    let host = parsed.host_str().unwrap_or("");
    host == TRUSTED_DOMAIN || host.ends_with(&format!(".{TRUSTED_DOMAIN}"))
}

pub fn image_url(value: &Value, kind: &str, usage: ImageUse) -> String {
    image_candidates(value, kind, usage).unwrap_or_default()
}

/// The first candidate that yields a usable URL; an unusable one falls through to the next.
fn image_candidates(value: &Value, kind: &str, usage: ImageUse) -> Option<String> {
    let pick = |card: &'static str, header: &'static str| if usage == ImageUse::Card { card } else { header };
    match kind {
        "artist" => candidate(at(value, "picture"), "750x750", usage)
            .or_else(|| candidate(at(value, "selectedAlbumCoverFallback"), pick("640x640", "1280x1280"), usage)),
        "album" => candidate(at(value, "cover"), pick("640x640", "1280x1280"), usage),
        "track" => candidate(at(value, "cover"), pick("640x640", "1280x1280"), usage)
            .or_else(|| image_candidates(at(value, "album"), "album", usage)),
        _ => candidate(at(value, "squareImage"), pick("640x640", "1080x1080"), usage)
            .or_else(|| candidate(at(value, "image"), pick("750x500", "1080x720"), usage))
            .or_else(|| listed_image(first(value, &["images", "mixImages"]), usage))
            .or_else(|| image_candidates(value, "album", usage))
            .or_else(|| image_candidates(value, "artist", usage)),
    }
}

/// A field is either a key or URL, or an object or list of `{width, url}` entries.
fn candidate(field: &Value, size: &str, usage: ImageUse) -> Option<String> {
    match field {
        Value::Object(_) | Value::Array(_) => listed_image(field, usage),
        _ => sized(field, size),
    }
}

/// One entry of a `{width, url}` list: the smallest that fits a card, the largest for a header.
fn listed_image(images: &Value, usage: ImageUse) -> Option<String> {
    let entries: Vec<&Value> = match images {
        Value::Array(items) => items.iter().collect(),
        Value::Object(_) if at(images, "url").is_string() => vec![images],
        Value::Object(fields) => fields.values().collect(),
        _ => return None,
    };
    let mut found: Vec<(i64, &str)> = entries.into_iter()
        .filter_map(|entry| at(entry, "url").as_str().filter(|url| trusted(url)).map(|url| (int_at(entry, "width", 0), url)))
        .collect();
    found.sort_by_key(|(width, _)| *width);
    let chosen = match usage {
        ImageUse::Header => found.last(),
        ImageUse::Card => found.iter().find(|(width, _)| *width >= MIX_CARD_MIN_WIDTH).or(found.last()),
    };
    chosen.map(|(_, url)| url.to_string())
}

/// A uuid-style key becomes a sized URL; a full URL is kept only from the trusted host.
fn sized(key: &Value, size: &str) -> Option<String> {
    let key = key.as_str().filter(|key| !key.is_empty())?;
    if key.starts_with("https://") || key.starts_with("http://") {
        return trusted(key).then(|| key.to_string());
    }
    Some(format!("{IMAGE_ROOT}/{}/{size}.jpg", key.replace('-', "/")))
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

    #[test]
    fn an_unusable_candidate_falls_through_to_the_next() {
        let playlist = json!({"squareImage": "https://example.com/a.jpg", "image": "re-1"});
        assert_eq!(image_url(&playlist, "playlist", ImageUse::Card), "https://resources.tidal.com/images/re/1/750x500.jpg");
        let object = json!({"image": {"MEDIUM": {"url": "https://example.com/m.jpg"}},
            "images": {"LARGE": {"width": 1500, "url": "https://resources.tidal.com/images/m/1500x1500.jpg"}}});
        assert!(image_url(&object, "mix", ImageUse::Card).ends_with("/1500x1500.jpg"));
        let legacy = json!({"cover": {"MEDIUM": {"url": "https://resources.tidal.com/images/l/640x640.jpg"}}});
        assert!(image_url(&legacy, "album", ImageUse::Card).ends_with("/l/640x640.jpg"));
        let track = json!({"cover": "https://example.com/x", "album": {"cover": "ab-cd"}});
        assert_eq!(image_url(&track, "track", ImageUse::Card), "https://resources.tidal.com/images/ab/cd/640x640.jpg");
    }

    #[test]
    fn a_playlist_cover_or_picture_fallback_uses_the_sizes_tidal_serves() {
        assert_eq!(image_url(&json!({"cover": "ab-cd"}), "playlist", ImageUse::Header), "https://resources.tidal.com/images/ab/cd/1280x1280.jpg");
        assert_eq!(image_url(&json!({"picture": "aa-bb"}), "playlist", ImageUse::Card), "https://resources.tidal.com/images/aa/bb/750x750.jpg");
    }

    #[test]
    fn trust_is_the_tidal_domain_over_https_and_nothing_else() {
        assert!(trusted("https://images.tidal.com/0/x.jpg?token=ab"));
        assert!(trusted("https://resources.tidal.com/images/a/b/640x640.jpg"));
        assert!(trusted("https://Images.Tidal.com:443/x"));
        for url in ["http://images.tidal.com/x", "https://evil.com/x", "https://tidal.com.evil.com/x",
            "https://images.tidal.com@evil.com/x", "https://eviltidal.com/x", "https://evil.com/?https://tidal.com/"] {
            assert!(!trusted(url), "{url}");
        }
    }

    #[test]
    fn trust_reads_the_url_as_a_browser_does() {
        assert!(trusted("https://resources.tidal.com/images/a/b/640x640.jpg"));
        assert!(trusted("https://tidal.com/x"));
        // A backslash ends the host, so this is evil.com.
        for url in ["https://evil.com\\.tidal.com/x", "https://user@x.tidal.com/", "https://user:pass@x.tidal.com/",
            "https://:pass@x.tidal.com/", "http://resources.tidal.com/", "https://resources.tidal.com:8443/x",
            "https://resources.tidal.com./x", "not a url", ""] {
            assert!(!trusted(url), "{url}");
        }
    }

    #[test]
    fn an_artist_without_a_picture_uses_the_album_fallback() {
        let artist = json!({"picture": null, "selectedAlbumCoverFallback": "ab-cd"});
        assert_eq!(image_url(&artist, "artist", ImageUse::Card), "https://resources.tidal.com/images/ab/cd/640x640.jpg");
        assert_eq!(image_url(&artist, "artist", ImageUse::Header), "https://resources.tidal.com/images/ab/cd/1280x1280.jpg");
    }

    #[test]
    fn a_v2_mix_uses_its_medium_card_and_large_header() {
        let entry = |size: &str, width: i64| json!({"size": size, "width": width, "height": width,
            "url": format!("https://images.tidal.com/0/{width}.jpg?token=x")});
        let home = json!({"mixImages": [entry("SMALL", 320), entry("LARGE", 1500), entry("MEDIUM", 640)]});
        let saved = json!({"images": {"SMALL": entry("SMALL", 320), "MEDIUM": entry("MEDIUM", 640), "LARGE": entry("LARGE", 1500)}});
        for mix in [home, saved] {
            assert_eq!(image_url(&mix, "mix", ImageUse::Card), "https://images.tidal.com/0/640.jpg?token=x");
            assert_eq!(image_url(&mix, "mix", ImageUse::Header), "https://images.tidal.com/0/1500.jpg?token=x");
        }
    }
}
