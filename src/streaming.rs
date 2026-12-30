//! Ranged temporary playback for clear DASH audio, without an offline library.
//!
//! I decode independent FLAC fragments to their original integer PCM samples
//! and serve a virtual WAV. Its exact sample count makes any seek a direct
//! segment read. AAC fragments stay AAC: they are served as a virtual M4A whose
//! layout is as exact (`crate::aac`). No sample-rate conversion, gain, lossy
//! encoding or persistent music file is involved. The host's usual preloader, decoder and casting
//! proxy consume it.

use crate::aac;
use crate::account::Account;
use crate::client::Client;
use crate::flac;
use crate::items::reference;
use crate::json::{at, str_at, text};
use crate::pcm::{self, Pcm};
use crate::reporting::token_urlsafe;
use crate::state::{Failure, Result};
use base64::Engine;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

const WINDOW: u64 = 512 * 1024;
/// The most bytes one `stream.read` returns.
const READ_MAX: u64 = 1024 * 1024;

pub fn stream_url(address: &str) -> Result<String> {
    let unsupported = || Failure::new("Tidal returned an unsupported streaming address.");
    let parsed = url::Url::parse(address).map_err(|_| unsupported())?;
    let host = parsed.host_str().unwrap_or("");
    let trusted = ["tidal.com", "tidalhifi.com", "akamaized.net", "cloudfront.net"].iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")));
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() || !trusted {
        return Err(unsupported());
    }
    Ok(address.to_string())
}

/// A segment body. Never sends account credentials to a CDN or follows an
/// unvalidated redirect.
pub fn fetch(http: &reqwest::blocking::Client, address: &str) -> Result<Vec<u8>> {
    let mut address = address.to_string();
    for _ in 0..5 {
        let response = http.get(crate::client::endpoint(&stream_url(&address)?)).timeout(Duration::from_secs(60)).send()
            .map_err(|_| Failure::new("The audio segment could not be read."))?;
        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            let location = response.headers().get("location").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            address = url::Url::parse(&address).and_then(|base| base.join(&location)).map(|joined| joined.to_string())
                .map_err(|_| Failure::new("Tidal returned an unsupported streaming address."))?;
            continue;
        }
        if status != 200 || response.content_length().is_some_and(|length| length > 32 * 1024 * 1024) {
            return Err(Failure::new("The audio segment is unavailable."));
        }
        let body = response.bytes().map_err(|_| Failure::new("The audio segment could not be read."))?;
        if body.len() > 32 * 1024 * 1024 {
            return Err(Failure::new("The audio segment is unavailable."));
        }
        return Ok(body.to_vec());
    }
    Err(Failure::new("Too many streaming redirects."))
}

fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64().filter(|n| n.is_finite()),
        _ => None,
    }
}

pub fn normalization(raw: &Value, track: &Value) -> Value {
    let gain = raw.get("trackReplayGain").unwrap_or_else(|| at(track, "replayGain"));
    let peak = raw.get("trackPeakAmplitude").unwrap_or_else(|| at(track, "peak"));
    let Some(_) = number(gain) else { return Value::Null };
    let mut result = json!({"gain_db": gain, "source": "provider", "scope": "track"});
    if number(peak).is_some_and(|peak| peak > 0.0) {
        result["peak"] = peak.clone();
    }
    result
}

static TEMPLATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$(Number|Time)(?:%0(\d+)d)?\$").unwrap());

pub fn template_url(template: &str, number: u64, timestamp: u64, representation: &str, bandwidth: &str) -> String {
    let template = template.replace("$$", "\u{0}").replace("$RepresentationID$", representation).replace("$Bandwidth$", bandwidth);
    let replaced = TEMPLATE.replace_all(&template, |found: &regex::Captures| {
        let value = if &found[1] == "Number" { number } else { timestamp };
        let width: usize = found.get(2).and_then(|w| w.as_str().parse().ok()).unwrap_or(0);
        format!("{value:0width$}")
    });
    replaced.replace('\u{0}', "$")
}

fn manifest(raw: &Value) -> Result<Vec<u8>> {
    let data = base64::engine::general_purpose::STANDARD.decode(str_at(raw, "manifest"))
        .map_err(|_| Failure::new("Tidal returned an unsupported audio manifest."))?;
    if data.len() > 2 * 1024 * 1024 {
        return Err(Failure::new("The audio manifest is too large."));
    }
    Ok(data)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Codec {
    Flac,
    Aac,
}

struct Representation {
    codec: Codec,
    rate: u32,
    init_url: String,
    segments: Vec<(String, u64)>,
    /// The bitrate the manifest states, in kbps.
    kbps: Option<u64>,
}

fn local<'a>(node: roxmltree::Node<'a, 'a>, name: &str) -> Option<roxmltree::Node<'a, 'a>> {
    node.children().find(|child| child.is_element() && child.tag_name().name() == name)
}

fn child_text<'a>(node: roxmltree::Node<'a, 'a>, name: &str) -> Option<&'a str> {
    local(node, name).and_then(|child| child.text()).filter(|value| !value.is_empty())
}

/// The audio representation of a DASH manifest, with its finite timeline.
fn dash(xml: &[u8], declared_rate: Option<u32>, bits: Option<i64>, require_timeline: bool) -> Result<Representation> {
    let text = std::str::from_utf8(xml).map_err(|_| Failure::new("Unsupported segmented audio manifest."))?;
    let document = roxmltree::Document::parse(text).map_err(|_| Failure::new("Unsupported segmented audio manifest."))?;
    let root = document.root_element();
    if root.descendants().any(|node| node.tag_name().name() == "ContentProtection") {
        return Err(Failure::new("This stream requires DRM. Choose a different available quality."));
    }
    let adaptation = root.descendants().filter(|node| node.tag_name().name() == "AdaptationSet")
        .find(|node| node.attribute("contentType") == Some("audio") || node.attribute("mimeType").unwrap_or("").starts_with("audio/"))
        .ok_or_else(|| Failure::new("No audio representation was returned."))?;
    let representation = local(adaptation, "Representation");
    let codecs = representation.and_then(|r| r.attribute("codecs")).or(adaptation.attribute("codecs")).unwrap_or("");
    let named = codecs.to_lowercase();
    let codec = if named.contains("flac") {
        Some(Codec::Flac)
    } else if matches!(named.trim(), "mp4a.40.2" | "mp4a.40.5" | "mp4a.40.29") {
        Some(Codec::Aac)
    } else {
        None
    };
    let (Some(representation), Some(codec)) = (representation, codec) else {
        return Err(Failure::new(if require_timeline { "This segmented codec is unavailable. Choose FLAC quality." } else { "No supported audio representation was returned." }));
    };
    let rate_text = representation.attribute("audioSamplingRate").or(adaptation.attribute("audioSamplingRate"))
        .map(str::to_string).unwrap_or_else(|| declared_rate.unwrap_or(0).to_string());
    let rate: u32 = rate_text.trim().parse().map_err(|_| Failure::new("Invalid audio resolution."))?;
    // A lossy stream has no bit depth to state.
    if (codec == Codec::Flac && !matches!(bits, Some(16 | 24 | 32))) || !(8000..=768000).contains(&rate) {
        return Err(Failure::new("Invalid audio resolution."));
    }
    let kbps = representation.attribute("bandwidth").and_then(|stated| stated.trim().parse().ok()).and_then(nominal_kbps);
    if !require_timeline {
        return Ok(Representation { codec, rate, init_url: String::new(), segments: Vec::new(), kbps });
    }
    let unsupported = || Failure::new("Unsupported segmented audio manifest.");
    let segment = local(representation, "SegmentTemplate").or_else(|| local(adaptation, "SegmentTemplate")).ok_or_else(unsupported)?;
    let mut base: Option<url::Url> = None;
    let period = local(root, "Period");
    for node in [Some(root), period, Some(adaptation), Some(representation)].into_iter().flatten() {
        if let Some(found) = child_text(node, "BaseURL") {
            base = Some(match &base {
                Some(current) => current.join(found).map_err(|_| unsupported())?,
                None => url::Url::parse(found).map_err(|_| unsupported())?,
            });
        }
    }
    let join = |relative: &str| -> Result<String> {
        let joined = match &base {
            Some(base) => base.join(relative).map(|u| u.to_string()),
            None => url::Url::parse(relative).map(|u| u.to_string()),
        };
        stream_url(&joined.map_err(|_| Failure::new("Tidal returned an unsupported streaming address."))?)
    };
    let (rep_id, bandwidth) = (representation.attribute("id").unwrap_or(""), representation.attribute("bandwidth").unwrap_or(""));
    let init_url = join(&template_url(segment.attribute("initialization").unwrap_or(""), 0, 0, rep_id, bandwidth))?;
    let timescale: u64 = segment.attribute("timescale").unwrap_or("1").parse().map_err(|_| unsupported())?;
    let mut number: u64 = segment.attribute("startNumber").unwrap_or("1").parse().map_err(|_| unsupported())?;
    let media = segment.attribute("media").unwrap_or("");
    let timeline = local(segment, "SegmentTimeline");
    let (Some(timeline), true) = (timeline, timescale != 0) else { return Err(Failure::new("The stream has no finite audio timeline.")) };
    let mut segments = Vec::new();
    let mut timestamp: u64 = 0;
    for entry in timeline.children().filter(|node| node.is_element()) {
        if let Some(start) = entry.attribute("t") {
            timestamp = start.parse().map_err(|_| Failure::new("Unsupported audio timeline."))?;
        }
        let duration: i64 = entry.attribute("d").unwrap_or("0").parse().map_err(|_| Failure::new("Unsupported audio timeline."))?;
        let repeat: i64 = entry.attribute("r").unwrap_or("0").parse().map_err(|_| Failure::new("Unsupported audio timeline."))?;
        if duration <= 0 || !(0..=10000).contains(&repeat) {
            return Err(Failure::new("Unsupported audio timeline."));
        }
        for _ in 0..=repeat {
            let scaled = duration as u64 * u64::from(rate);
            if scaled % timescale != 0 || segments.len() >= 20000 {
                return Err(Failure::new("The stream has an invalid sample timeline."));
            }
            segments.push((join(&template_url(media, number, timestamp, rep_id, bandwidth))?, scaled / timescale));
            number += 1;
            timestamp += duration as u64;
        }
    }
    if segments.is_empty() {
        return Err(Failure::new("The audio timeline is empty."));
    }
    Ok(Representation { codec, rate, init_url, segments, kbps })
}

/// A manifest's bandwidth as the bitrate an encoder is set to: it states a
/// little more than that, 321 for 320.
fn nominal_kbps(bandwidth: u64) -> Option<u64> {
    let kbps = (bandwidth + 500) / 1000;
    [64, 96, 128, 160, 192, 256, 320].into_iter().find(|usual| kbps.abs_diff(*usual) * 50 <= *usual).or(Some(kbps)).filter(|kbps| *kbps > 0)
}

/// Inspect delivery metadata without opening a stream or decoding audio. The
/// codec is the provider's, not the one it is served in.
pub fn stream_format(raw: &Value) -> Result<Value> {
    if at(raw, "assetPresentation").as_str().unwrap_or("FULL") != "FULL" {
        return Err(Failure::new("This account only has a preview of this track."));
    }
    let data = manifest(raw)?;
    let mut bits = at(raw, "bitDepth").clone();
    let mut rate = at(raw, "sampleRate").clone();
    let mime = str_at(raw, "manifestMimeType");
    let mut kbps = None;
    let codec = if mime.contains("dash+xml") {
        let found = dash(&data, rate.as_u64().map(|r| r as u32), bits.as_i64(), false)?;
        kbps = found.kbps;
        rate = json!(found.rate);
        match found.codec { Codec::Flac => "flac", Codec::Aac => "m4a" }.to_string()
    } else if mime.contains("bts") || mime.contains("json") {
        let value: Value = serde_json::from_slice(&data).map_err(|_| Failure::new("Tidal returned an unsupported audio manifest."))?;
        if !matches!(at(&value, "encryptionType"), Value::Null) && at(&value, "encryptionType") != &json!("NONE") {
            return Err(Failure::new("This stream requires DRM. Choose a different available quality."));
        }
        let codec = text(at(&value, "codecs")).to_lowercase().split('.').next().unwrap_or("").to_string();
        if codec == "mp4a" { "m4a".to_string() } else { codec }
    } else {
        return Err(Failure::new("Tidal returned an unsupported audio manifest."));
    };
    if codec == "m4a" {
        bits = Value::Null;
    }
    let mut format = json!({"codec": codec, "bits": bits, "rate": rate});
    if let (true, Some(kbps)) = (codec == "m4a", kbps) { format["bitrate_kbps"] = json!(kbps); }
    Ok(format)
}

/// What the fragments of a stream hold, and what decoding one needs.
enum Media {
    Flac { header: Vec<u8>, bits: u32, channels: usize },
    Aac(aac::Init),
}

/// The first and last fragments of an AAC stream, read at the same time.
fn ends(http: &reqwest::blocking::Client, init: &aac::Init, segments: &[(String, u64)]) -> Result<(aac::Laid, Option<aac::Laid>)> {
    /// Units a fragment may hold beyond its timeline: what an encoder adds.
    const EXTRA: u64 = 8;
    let read = |(address, samples): &(String, u64)| aac::lay(&fetch(http, address)?, init, samples.div_ceil(init.unit) + EXTRA);
    let [first, rest @ ..] = segments else { return Err(Failure::new("The audio timeline is empty.")) };
    let Some(last) = rest.last() else { return Ok((read(first)?, None)) };
    std::thread::scope(|scope| {
        let last = scope.spawn(|| read(last));
        let first = read(first)?;
        let last = last.join().map_err(|_| Failure::new("The audio segment could not be read."))??;
        Ok((first, Some(last)))
    })
}

type Flight = Arc<(Mutex<Option<Result<Arc<Vec<u8>>>>>, Condvar)>;

pub struct Dash {
    http: reqwest::blocking::Client,
    pub rate: u32,
    media: Media,
    /// Each fragment and the frames it holds: samples, or AAC access units.
    segments: Vec<(String, u64)>,
    starts: Vec<u64>,
    /// The bytes of one frame in the file served.
    width: u64,
    header: Vec<u8>,
    pub length: u64,
    /// Fragments being fetched. Held while the decoded store is asked, never after it.
    flights: Mutex<HashMap<usize, Flight>>,
    pcm: Arc<Pcm>,
    id: u64,
}

impl Drop for Dash {
    fn drop(&mut self) {
        self.pcm.forget(self.id);
    }
}

impl Dash {
    pub fn new(http: reqwest::blocking::Client, pcm: Arc<Pcm>, xml: &[u8], bits: Option<u32>, declared_rate: Option<u32>) -> Result<Arc<Dash>> {
        if xml.len() > 2 * 1024 * 1024 {
            return Err(Failure::new("The audio manifest is too large."));
        }
        let found = dash(xml, declared_rate, bits.map(i64::from), true)?;
        let init = fetch(&http, &found.init_url)?;
        let asset = match found.codec {
            Codec::Flac => {
                let init = flac::metadata(&init)?;
                let (channels, declared_bits, declared_rate) = flac::stream_info(&init).ok_or_else(|| Failure::new("Invalid FLAC initialization metadata."))?;
                if Some(declared_bits) != bits || declared_rate != found.rate || !(1..=8).contains(&channels) {
                    return Err(Failure::new("The FLAC fragment does not match its sample timeline."));
                }
                Dash::build(http, pcm, found.rate, declared_bits, channels, init, found.segments)?
            }
            Codec::Aac => {
                let init = aac::init(&init, found.rate)?;
                let (first, last) = ends(&http, &init, &found.segments)?;
                Dash::build_aac(http, pcm, found.rate, init, found.segments, first, last)?
            }
        };
        // A stream whose first fragment cannot be read fails here, where the
        // host expects it, not halfway through its first read.
        asset.pcm.reading(asset.id, 0);
        asset.segment(0)?;
        asset.prefetch(1);
        Ok(asset)
    }

    /// The virtual WAV over a checked fragment timeline; nothing is read yet.
    fn build(http: reqwest::blocking::Client, pcm: Arc<Pcm>, rate: u32, bits: u32, channels: usize, init: Vec<u8>,
        segments: Vec<(String, u64)>) -> Result<Arc<Dash>> {
        let samples: u64 = segments.iter().map(|(_, frames)| frames).sum();
        let width = (channels as u64) * u64::from(bits / 8);
        let size = samples * width;
        if size + 36 > 0xFFFF_FFFF {
            return Err(Failure::new("This audio stream exceeds the supported WAV size."));
        }
        let mut header = Vec::with_capacity(44);
        header.extend_from_slice(b"RIFF");
        header.extend_from_slice(&((size + 36) as u32).to_le_bytes());
        header.extend_from_slice(b"WAVEfmt ");
        header.extend_from_slice(&16u32.to_le_bytes());
        header.extend_from_slice(&1u16.to_le_bytes());
        header.extend_from_slice(&(channels as u16).to_le_bytes());
        header.extend_from_slice(&rate.to_le_bytes());
        header.extend_from_slice(&((u64::from(rate) * width) as u32).to_le_bytes());
        header.extend_from_slice(&(width as u16).to_le_bytes());
        header.extend_from_slice(&(bits as u16).to_le_bytes());
        header.extend_from_slice(b"data");
        header.extend_from_slice(&(size as u32).to_le_bytes());
        Ok(Dash::laid(http, pcm, rate, Media::Flac { header: init, bits, channels }, segments, width, header))
    }

    /// The virtual M4A over a fragment timeline in samples. Its first and last
    /// fragments are at hand: they state how many access units they hold,
    /// which the timeline does not, for it leaves out what the encoder added.
    /// `last` is none when the stream is a single fragment.
    fn build_aac(http: reqwest::blocking::Client, pcm: Arc<Pcm>, rate: u32, init: aac::Init, segments: Vec<(String, u64)>,
        first: aac::Laid, last: Option<aac::Laid>) -> Result<Arc<Dash>> {
        let (end, unit) = (segments.len() - 1, init.unit);
        let mut units = Vec::with_capacity(segments.len());
        for (index, (address, samples)) in segments.into_iter().enumerate() {
            let count = match &last {
                _ if index == 0 => first.units,
                Some(last) if index == end => last.units,
                _ if samples % unit == 0 => samples / unit,
                _ => return Err(Failure::new("The stream has an invalid sample timeline.")),
            };
            units.push((address, count));
        }
        if last.is_some() && u64::from(first.last) != unit {
            return Err(Failure::new("The stream has an invalid sample timeline."));
        }
        let total: u64 = units.iter().map(|(_, units)| units).sum();
        let samples = (total - 1) * unit + u64::from(last.as_ref().unwrap_or(&first).last);
        let header = aac::header(&init, rate, total, samples)?;
        let width = init.slot() as u64;
        let asset = Dash::laid(http, pcm, rate, Media::Aac(init), units, width, header);
        asset.pcm.reading(asset.id, 0);
        asset.pcm.keep(asset.id, 0, Arc::new(first.data));
        if let Some(last) = last {
            asset.pcm.keep(asset.id, end, Arc::new(last.data));
        }
        Ok(asset)
    }

    fn laid(http: reqwest::blocking::Client, pcm: Arc<Pcm>, rate: u32, media: Media, segments: Vec<(String, u64)>, width: u64,
        header: Vec<u8>) -> Arc<Dash> {
        let mut starts = Vec::with_capacity(segments.len());
        let mut frames = 0u64;
        for (_, count) in &segments {
            starts.push(frames);
            frames += count;
        }
        let length = header.len() as u64 + frames * width;
        let id = pcm.stream();
        Arc::new(Dash { http, rate, media, segments, starts, width, header, length, flights: Mutex::default(), pcm, id })
    }

    /// The media type of the file served.
    fn content_type(&self) -> &'static str {
        match self.media { Media::Flac { .. } => "audio/wav", Media::Aac(_) => "audio/mp4" }
    }

    /// What the provider sent, which a WAV made here does not say.
    fn source(&self) -> &'static str {
        match self.media { Media::Flac { .. } => "flac", Media::Aac(_) => "aac" }
    }

    /// What the file served is, as `resolve` states it.
    fn format(&self) -> Value {
        match self.media {
            Media::Flac { bits, .. } => json!({"codec": "wav", "bits": bits, "rate": self.rate}),
            Media::Aac(_) => json!({"codec": "m4a", "bits": null, "rate": self.rate}),
        }
    }

    fn decode(&self, index: usize) -> Result<Vec<u8>> {
        let (address, frames) = &self.segments[index];
        let fetched = fetch(&self.http, address)?;
        match &self.media {
            Media::Flac { header, bits, channels: expected } => {
                let mut data = header.clone();
                data.extend_from_slice(&flac::payload(&fetched)?);
                let (pcm, channels) = flac::decode(data, *bits, self.rate, *frames)?;
                if channels != *expected {
                    return Err(Failure::new("The stream changed its channel count."));
                }
                Ok(pcm)
            }
            // The last fragment may end inside a unit.
            Media::Aac(init) if index + 1 == self.segments.len() => {
                let laid = aac::lay(&fetched, init, *frames)?;
                if laid.units != *frames {
                    return Err(Failure::new("The AAC fragment does not match its sample timeline."));
                }
                Ok(laid.data)
            }
            Media::Aac(init) => aac::units(&fetched, init, *frames),
        }
    }

    /// One decoded fragment; a fragment already being fetched is waited for,
    /// never fetched twice.
    fn segment(&self, index: usize) -> Result<Arc<Vec<u8>>> {
        let flight = {
            let mut flights = self.flights.lock().unwrap();
            if let Some(found) = self.pcm.get(self.id, index) {
                return Ok(found);
            }
            match flights.get(&index) {
                Some(flight) => Err(flight.clone()),
                None => {
                    let flight: Flight = Arc::new((Mutex::new(None), Condvar::new()));
                    flights.insert(index, flight.clone());
                    Ok(flight)
                }
            }
        };
        let flight = match flight {
            Err(running) => {
                let (result, done) = &*running;
                let mut result = result.lock().unwrap();
                while result.is_none() {
                    result = done.wait(result).unwrap();
                }
                return result.clone().unwrap();
            }
            Ok(flight) => flight,
        };
        let decoded = self.decode(index).map(Arc::new);
        {
            let mut flights = self.flights.lock().unwrap();
            flights.remove(&index);
            if let Ok(pcm) = &decoded {
                self.pcm.keep(self.id, index, pcm.clone());
            }
        }
        let (result, done) = &*flight;
        *result.lock().unwrap() = Some(decoded.clone());
        done.notify_all();
        decoded
    }

    /// Starts reading a fragment in the background unless it is cached or in flight.
    fn prefetch(self: &Arc<Self>, index: usize) {
        if index >= self.segments.len() {
            return;
        }
        {
            let flights = self.flights.lock().unwrap();
            if flights.contains_key(&index) || self.pcm.contains(self.id, index) {
                return;
            }
        }
        let this = self.clone();
        let _ = std::thread::Builder::new().name("segment".into()).spawn(move || {
            let _ = this.segment(index);
        });
    }

    pub fn read(self: &Arc<Self>, mut start: u64, end: u64) -> Result<Vec<u8>> {
        let mut output = Vec::with_capacity((end - start) as usize);
        let header = self.header.len() as u64;
        if start < header {
            output.extend_from_slice(&self.header[start as usize..end.min(header) as usize]);
            start = header;
        }
        while start < end {
            let byte = start - header;
            let frame = byte / self.width;
            let index = self.starts.partition_point(|first| *first <= frame) - 1;
            self.pcm.reading(self.id, index);
            let pcm = self.segment(index)?;
            // Playing forward reads the next fragment before it is needed.
            self.prefetch(index + 1);
            let offset = (byte - self.starts[index] * self.width) as usize;
            let take = ((end - start) as usize).min(pcm.len().saturating_sub(offset));
            if take == 0 {
                return Err(Failure::new("Invalid audio range."));
            }
            output.extend_from_slice(&pcm[offset..offset + take]);
            start += take as u64;
        }
        Ok(output)
    }
}

struct Assets {
    entries: Vec<(String, Instant, Arc<Dash>)>,
}

pub struct Streams {
    client: Arc<Client>,
    account: Arc<Account>,
    assets: Arc<Mutex<Assets>>,
    pcm: Arc<Pcm>,
    port: u16,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl Streams {
    pub fn new(client: Arc<Client>, account: Arc<Account>) -> std::io::Result<Streams> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        let assets = Arc::new(Mutex::new(Assets { entries: Vec::new() }));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (served, stopped) = (assets.clone(), stop.clone());
        std::thread::Builder::new().name("stream-server".into()).spawn(move || {
            for connection in listener.incoming() {
                if stopped.load(std::sync::atomic::Ordering::Acquire) {
                    return;
                }
                let Ok(connection) = connection else { continue };
                let assets = served.clone();
                let _ = std::thread::Builder::new().name("stream-client".into()).spawn(move || serve(connection, &assets));
            }
        })?;
        Ok(Streams { client, account, assets, pcm: Pcm::new(pcm::BUDGET), port, stop })
    }

    pub fn clear(&self) {
        self.assets.lock().unwrap().entries.clear();
    }

    pub fn close(&self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }

    pub fn resolve(&self, params: &Value) -> Result<Value> {
        let (_, key) = reference(str_at(params, "ref"), Some("track"))?;
        let quality = self.account.quality();
        let raw = self.client.get(&format!("tracks/{key}/playbackinfopostpaywall"),
            &json!({"playbackmode": "STREAM", "audioquality": quality, "assetpresentation": "FULL"}))?;
        if at(&raw, "assetPresentation").as_str().unwrap_or("FULL") != "FULL" {
            return Err(Failure::new("This account only has a preview of this track."));
        }
        let data = manifest(&raw)?;
        let (bits, rate) = (at(&raw, "bitDepth").clone(), at(&raw, "sampleRate").clone());
        let audio_mode = match raw.get("audioMode") { Some(mode) => mode.clone(), None => json!("STEREO") };
        let mut result = json!({"preview": false, "delivery": "direct", "normalization": normalization(&raw, &Value::Null),
            "reporting": {"quality": at(&raw, "audioQuality"), "audio_mode": audio_mode,
                "actual_product_id": raw.get("trackId").cloned().unwrap_or(json!(key))}});
        let mime = str_at(&raw, "manifestMimeType");
        if mime.contains("dash+xml") {
            let bits = bits.as_u64().filter(|bits| *bits > 0).map(|bits| bits as u32);
            let asset = Dash::new(self.client.http().clone(), self.pcm.clone(), &data, bits, rate.as_u64().map(|rate| rate as u32))?;
            let ticket = token_urlsafe(32);
            {
                let mut assets = self.assets.lock().unwrap();
                assets.entries.push((ticket.clone(), Instant::now(), asset.clone()));
                trim(&mut assets);
            }
            result["url"] = json!(format!("http://127.0.0.1:{}/{ticket}", self.port));
            result["format"] = asset.format();
            result["format"]["source_codec"] = json!(asset.source());
            if asset.source() == "aac" {
                let stated = dash(&data, rate.as_u64().map(|rate| rate as u32), None, false)?.kbps;
                if let Some(kbps) = stated { result["format"]["bitrate_kbps"] = json!(kbps); }
            }
        } else if mime.contains("bts") || mime.contains("json") {
            let value: Value = serde_json::from_slice(&data).map_err(|_| Failure::new("Tidal returned an unsupported audio manifest."))?;
            if !matches!(at(&value, "encryptionType"), Value::Null) && at(&value, "encryptionType") != &json!("NONE") {
                return Err(Failure::new("This stream requires DRM. Choose a different available quality."));
            }
            let address = crate::json::list_at(&value, "urls").first().map(text).filter(|u| !u.is_empty())
                .ok_or_else(|| Failure::new("No streaming address was returned."))?;
            let codec = text(at(&value, "codecs")).to_lowercase().split('.').next().unwrap_or("").to_string();
            result["url"] = json!(stream_url(&address)?);
            // Chilpa takes an m4a with a bit depth for ALAC.
            result["format"] = if codec == "mp4a" { json!({"codec": "m4a", "bits": null, "rate": rate}) }
                else { json!({"codec": codec, "bits": bits, "rate": rate}) };
            result["format"]["source_codec"] = json!(if codec == "mp4a" { "aac" } else { codec.as_str() });
        } else {
            return Err(Failure::new("Tidal returned an unsupported audio manifest."));
        }
        Ok(result)
    }

    /// `stream.read`: bytes of a stream `resolve` serves on the loopback, for
    /// a host that cannot connect to that port. `url` is the address exactly
    /// as resolved; at most [`READ_MAX`] bytes from `offset`, the same bytes
    /// an HTTP range of it carries. A stream this process no longer serves is
    /// status 404; a fragment that cannot be read is a plain failure, as the
    /// server then closes the connection without an answer.
    pub fn read(&self, params: &Value) -> Result<Value> {
        let (Some(offset), Some(length)) = (at(params, "offset").as_u64(), at(params, "length").as_u64()) else {
            return Err(Failure::invalid("stream.read needs a whole offset and length."));
        };
        if length > READ_MAX {
            return Err(Failure::invalid(format!("stream.read returns at most {READ_MAX} bytes.")));
        }
        let gone = || {
            let mut gone = Failure::new("This stream is no longer available. Play the track again.");
            gone.status = Some(404);
            gone
        };
        let served = format!("http://127.0.0.1:{}/", self.port);
        let ticket = str_at(params, "url").strip_prefix(served.as_str()).ok_or_else(gone)?;
        let asset = find_asset(&self.assets, ticket).ok_or_else(gone)?;
        let end = offset.saturating_add(length).min(asset.length);
        let data = if offset < end {
            asset.read(offset, end).map_err(|mut failure| {
                failure.status = None;
                failure
            })?
        } else {
            Vec::new()
        };
        Ok(json!({"total": asset.length, "type": asset.content_type(),
            "data": base64::engine::general_purpose::STANDARD.encode(data)}))
    }
}

/// A returned URL remains usable across range reads and pauses: the decoded
/// fragments leave by their budget, the stream only after an hour unread.
fn trim(assets: &mut Assets) {
    let now = Instant::now();
    assets.entries.retain(|(_, accessed, _)| now.duration_since(*accessed) <= Duration::from_secs(3600));
}

fn find_asset(assets: &Mutex<Assets>, ticket: &str) -> Option<Arc<Dash>> {
    let mut assets = assets.lock().unwrap();
    let position = assets.entries.iter().position(|(known, _, _)| known == ticket)?;
    let (key, _, asset) = assets.entries.remove(position);
    assets.entries.push((key, Instant::now(), asset.clone()));
    Some(asset)
}

fn respond_error(stream: &mut TcpStream, status: u16, reason: &str) {
    let _ = write!(stream, "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
}

fn serve(stream: TcpStream, assets: &Mutex<Assets>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(300)));
    let Ok(mut writer) = stream.try_clone() else { return };
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 {
            respond_error(&mut writer, 400, "Bad Request");
            return;
        }
        let (method, path, version) = (parts[0].to_string(), parts[1].to_string(), parts[2].to_string());
        let (mut range, mut close) = (None::<String>, version == "HTTP/1.0");
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 {
                return;
            }
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                match name.trim().to_ascii_lowercase().as_str() {
                    "range" => range = Some(value.trim().to_string()),
                    "connection" => close = close || value.trim().eq_ignore_ascii_case("close"),
                    _ => {}
                }
            }
        }
        if method != "GET" && method != "HEAD" {
            respond_error(&mut writer, 501, "Not Implemented");
            return;
        }
        let Some(asset) = find_asset(assets, path.trim_start_matches('/')) else {
            respond_error(&mut writer, 404, "Not Found");
            return;
        };
        let (mut start, mut end) = (0u64, asset.length);
        if let Some(value) = &range {
            let parsed = value.strip_prefix("bytes=").and_then(|spec| spec.split_once('-')).and_then(|(first, last)| {
                let first: u64 = first.parse().ok()?;
                let last = if last.is_empty() { asset.length } else { last.parse::<u64>().ok()?.saturating_add(1).min(asset.length) };
                Some((first, last))
            });
            match parsed {
                Some((first, last)) if first < last => (start, end) = (first, last),
                _ => {
                    respond_error(&mut writer, 416, "Range Not Satisfiable");
                    return;
                }
            }
        }
        let head = method == "HEAD";
        // Fill the first window before committing a successful HTTP response.
        let first_end = end.min(start + WINDOW);
        let first = if head { Ok(Vec::new()) } else { asset.read(start, first_end) };
        let Ok(first) = first else { return };
        let mut response = format!("HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n",
            if range.is_some() { "206 Partial Content" } else { "200 OK" }, asset.content_type(), end - start);
        if range.is_some() {
            response.push_str(&format!("Content-Range: bytes {start}-{}/{}\r\n", end - 1, asset.length));
        }
        response.push_str("\r\n");
        if writer.write_all(response.as_bytes()).is_err() {
            return;
        }
        if !head {
            if writer.write_all(&first).is_err() {
                return;
            }
            let mut position = first_end;
            while position < end {
                let next = end.min(position + WINDOW);
                let Ok(chunk) = asset.read(position, next) else { return };
                if writer.write_all(&chunk).is_err() {
                    return;
                }
                position = next;
            }
        }
        if close {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_fill_numbers_with_their_width() {
        assert_eq!(template_url("seg-$Number%05d$-$RepresentationID$-$$.mp4", 7, 0, "r1", "9"), "seg-00007-r1-$.mp4");
        assert_eq!(template_url("t/$Time$/$Bandwidth$", 0, 42, "r", "320"), "t/42/320");
    }

    #[test]
    fn only_provider_and_cdn_hosts_are_streamed() {
        assert!(stream_url("https://sp-pr-fa.audio.tidal.com/x").is_ok());
        assert!(stream_url("http://sp-pr-fa.audio.tidal.com/x").is_err());
        assert!(stream_url("https://user:pw@audio.tidal.com/x").is_err());
        assert!(stream_url("https://tidal.com.example.org/x").is_err());
    }

    #[test]
    fn provider_gain_is_kept_with_a_positive_peak() {
        assert_eq!(normalization(&json!({"trackReplayGain": -7.5, "trackPeakAmplitude": 0.9}), &Value::Null),
            json!({"gain_db": -7.5, "source": "provider", "scope": "track", "peak": 0.9}));
        assert_eq!(normalization(&json!({"trackReplayGain": true}), &Value::Null), Value::Null);
        assert_eq!(normalization(&json!({}), &json!({"replayGain": -3})), json!({"gain_db": -3, "source": "provider", "scope": "track"}));
    }

    #[test]
    fn a_dash_timeline_lists_every_segment_with_its_frames() {
        let xml = br#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"><Period><AdaptationSet contentType="audio" mimeType="audio/mp4">
            <Representation id="FLAC,44100,16" codecs="flac" bandwidth="1000" audioSamplingRate="44100">
            <SegmentTemplate timescale="44100" initialization="https://sp-ad-fa.audio.tidal.com/init.mp4" media="https://sp-ad-fa.audio.tidal.com/$Number$.mp4" startNumber="1">
            <SegmentTimeline><S d="176128" r="1"/><S d="1000"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#;
        let found = dash(xml, None, Some(16), true).unwrap();
        assert_eq!(found.rate, 44100);
        assert_eq!(found.segments.iter().map(|s| s.1).collect::<Vec<_>>(), vec![176128, 176128, 1000]);
        assert_eq!(found.segments[2].0, "https://sp-ad-fa.audio.tidal.com/3.mp4");
        assert!(dash(br#"<MPD><ContentProtection/></MPD>"#, None, Some(16), true).is_err());
    }

    use std::io::Read;

    /// Frames per fragment of the served test stream, 16-bit stereo.
    const FRAMES: [u64; 3] = [1000, 1000, 357];

    fn streams(folder: &std::path::Path) -> Streams {
        let client = Arc::new(Client::new(folder));
        Streams::new(client.clone(), Arc::new(Account::new(client, folder))).unwrap()
    }

    /// A stream served as `resolve` serves one, its fragments already decoded
    /// except those in `unread`: nothing is fetched, and an unread fragment
    /// fails at once (its address is refused before any connection).
    fn served(streams: &Streams, unread: &[usize]) -> (String, Arc<Dash>) {
        let segments = FRAMES.iter().enumerate().map(|(index, frames)| (format!("http://fragments.invalid/{index}"), *frames)).collect();
        let asset = Dash::build(crate::client::http_client(), streams.pcm.clone(), 44100, 16, 2, Vec::new(), segments).unwrap();
        for (index, frames) in FRAMES.iter().enumerate().filter(|(index, _)| !unread.contains(index)) {
            let pcm = (0..frames * 4).map(|byte| (byte as usize * 7 + index * 13) as u8).collect::<Vec<u8>>();
            asset.pcm.keep(asset.id, index, Arc::new(pcm));
        }
        let ticket = token_urlsafe(32);
        streams.assets.lock().unwrap().entries.push((ticket.clone(), Instant::now(), asset.clone()));
        (format!("http://127.0.0.1:{}/{ticket}", streams.port), asset)
    }

    /// Everything the server sends for one request.
    fn fetched(url: &str, range: Option<&str>) -> Vec<u8> {
        let (host, path) = url.strip_prefix("http://").unwrap().split_once('/').unwrap();
        let mut connection = TcpStream::connect(host).unwrap();
        connection.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let range = range.map(|range| format!("Range: {range}\r\n")).unwrap_or_default();
        write!(connection, "GET /{path} HTTP/1.1\r\nHost: {host}\r\n{range}Connection: close\r\n\r\n").unwrap();
        let mut out = Vec::new();
        let _ = connection.read_to_end(&mut out);
        out
    }

    fn split(out: &[u8]) -> (String, Vec<u8>) {
        let at = out.windows(4).position(|window| window == b"\r\n\r\n").expect("an answer");
        (String::from_utf8(out[..at].to_vec()).unwrap(), out[at + 4..].to_vec())
    }

    /// What `stream.read` returns: the stream's length and the bytes.
    fn read(streams: &Streams, url: &str, offset: u64, length: u64) -> Result<(u64, Vec<u8>)> {
        let answer = streams.read(&json!({"url": url, "offset": offset, "length": length}))?;
        assert_eq!(answer["type"], "audio/wav");
        let data = base64::engine::general_purpose::STANDARD.decode(answer["data"].as_str().unwrap()).unwrap();
        Ok((answer["total"].as_u64().unwrap(), data))
    }

    #[test]
    fn stream_read_returns_the_bytes_the_server_sends() {
        let folder = tempfile::tempdir().unwrap();
        let streams = streams(folder.path());
        let (url, asset) = served(&streams, &[]);
        let total = asset.length;
        assert_eq!(total, 44 + FRAMES.iter().sum::<u64>() * 4);
        let (head, whole) = split(&fetched(&url, None));
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert_eq!((whole.len() as u64, &whole[..4]), (total, &b"RIFF"[..]));

        let mut pieced = Vec::new();
        while (pieced.len() as u64) < total {
            let offset = pieced.len() as u64;
            let (length, data) = read(&streams, &url, offset, 1000).unwrap();
            assert_eq!((length, data.len() as u64), (total, 1000u64.min(total - offset)));
            pieced.extend(data);
        }
        assert!(pieced == whole, "read in pieces across the header and every fragment, the same bytes");

        for (first, last) in [(0, 43), (40, 4100), (4043, 4044), (total - 5, total - 1)] {
            let (head, body) = split(&fetched(&url, Some(&format!("bytes={first}-{last}"))));
            assert!(head.contains(&format!("Content-Range: bytes {first}-{last}/{total}")), "{head}");
            assert_eq!(read(&streams, &url, first, last + 1 - first).unwrap().1, body, "{first}-{last}");
        }
        assert_eq!(read(&streams, &url, total - 3, 100).unwrap().1, whole[whole.len() - 3..], "cut at the end, as a range is");
        assert_eq!(read(&streams, &url, 0, READ_MAX).unwrap().1, whole, "the most it returns");
        for offset in [total, total + 50] {
            assert_eq!(read(&streams, &url, offset, 10).unwrap(), (total, Vec::new()), "nothing past the end");
        }
        streams.close();
    }

    #[test]
    fn stream_read_refuses_what_the_server_would_not_serve() {
        let folder = tempfile::tempdir().unwrap();
        let streams = streams(folder.path());
        let (url, _) = served(&streams, &[]);
        let refused = |params: Value| streams.read(&params).map(|_| ()).unwrap_err();
        let elsewhere = url.replace(&format!(":{}/", streams.port), ":1/");
        for other in [format!("{url}x"), elsewhere, "https://example.org/x".into(), String::new()] {
            let gone = refused(json!({"url": other, "offset": 0, "length": 10}));
            assert_eq!((gone.code, gone.status), (-32000, Some(404)), "{other}");
        }
        for params in [json!({"url": url, "offset": 0, "length": READ_MAX + 1}), json!({"url": url, "length": 10}),
                       json!({"url": url, "offset": -1, "length": 10}), json!({"url": url, "offset": 0, "length": "10"})] {
            let invalid = refused(params.clone());
            assert_eq!((invalid.code, invalid.status), (-32602, None), "{params}");
        }
        streams.clear();
        assert_eq!(refused(json!({"url": url, "offset": 0, "length": 10})).status, Some(404), "a cleared stream is gone");
        assert!(split(&fetched(&url, Some("bytes=0-9"))).0.starts_with("HTTP/1.1 404 Not Found"), "as over HTTP");
        streams.close();
    }

    #[test]
    fn every_stream_shares_one_budget_and_a_cleared_one_frees_its_audio() {
        let folder = tempfile::tempdir().unwrap();
        let streams = streams(folder.path());
        let (first, second) = (served(&streams, &[]), served(&streams, &[]));
        let one = FRAMES.iter().sum::<u64>() as usize * 4;
        assert_eq!(streams.pcm.held(), one * 2);
        assert!(read(&streams, &first.0, 0, 100).is_ok() && read(&streams, &second.0, 0, 100).is_ok());
        drop((first, second));
        streams.clear();
        assert_eq!(streams.pcm.held(), 0);
        streams.close();
    }

    #[test]
    fn a_stream_keeps_the_fragments_around_the_place_it_is_read() {
        // Nothing can be fetched here, so a fragment let go of fails to read.
        let segments = (0..5).map(|index| (format!("http://fragments.invalid/{index}"), 1000)).collect();
        let pcm = Pcm::new(5000);
        let asset = Dash::build(crate::client::http_client(), pcm.clone(), 44100, 16, 2, Vec::new(), segments).unwrap();
        let place = |index: u64| 44 + index * 4000;
        for index in 0..4u64 {
            pcm.keep(asset.id, index as usize, Arc::new(vec![index as u8; 4000]));
            assert_eq!(asset.read(place(index), place(index) + 10).unwrap(), vec![index as u8; 10]);
        }
        pcm.keep(asset.id, 4, Arc::new(vec![4; 4000]));
        assert!(asset.read(place(3), place(3) + 10).is_ok() && asset.read(place(0), place(0) + 10).is_ok());
        assert!(asset.read(place(1), place(1) + 10).is_err(), "an old one left, and is asked for again");
    }

    #[test]
    fn a_fragment_that_cannot_be_read_fails_without_a_status_as_the_server_answers_nothing() {
        let folder = tempfile::tempdir().unwrap();
        let streams = streams(folder.path());
        let (url, _) = served(&streams, &[1]);
        let second = 44 + FRAMES[0] * 4;
        assert_eq!(read(&streams, &url, 0, 100).unwrap().1.len(), 100, "the first fragment still reads");
        let failed = read(&streams, &url, second - 10, 100).unwrap_err();
        assert_eq!((failed.code, failed.status), (-32000, None));
        assert!(fetched(&url, Some(&format!("bytes={}-{}", second - 10, second + 89))).is_empty());
        streams.close();
    }

    const AAC_MANIFEST: &[u8] = br#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011"><Period><AdaptationSet contentType="audio" mimeType="audio/mp4">
        <Representation id="0" codecs="mp4a.40.2" bandwidth="321000" audioSamplingRate="44100">
        <SegmentTemplate timescale="44100" initialization="https://sp-ad-cf.audio.tidal.com/init.mp4" media="https://sp-ad-cf.audio.tidal.com/$Number$.mp4" startNumber="1">
        <SegmentTimeline><S d="176128" r="1"/><S d="1000"/></SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>"#;

    #[test]
    fn a_segmented_aac_stream_is_accepted_and_said_to_be_aac() {
        let found = dash(AAC_MANIFEST, None, None, true).unwrap();
        assert_eq!((found.codec, found.rate, found.segments.len()), (Codec::Aac, 44100, 3));
        assert_eq!(found.kbps, Some(320));
        assert_eq!([96_000, 97_000, 110_000, 0].map(nominal_kbps), [Some(96), Some(96), Some(110), None]);
        let raw = |mime: &str, manifest: &[u8]| json!({"manifestMimeType": mime, "bitDepth": 16, "sampleRate": 44100,
            "manifest": base64::engine::general_purpose::STANDARD.encode(manifest)});
        let aac = json!({"codec": "m4a", "bits": null, "rate": 44100});
        let segmented = json!({"codec": "m4a", "bits": null, "rate": 44100, "bitrate_kbps": 320});
        assert_eq!(stream_format(&raw("application/dash+xml", AAC_MANIFEST)).unwrap(), segmented);
        let direct = br#"{"mimeType":"audio/mp4","codecs":"mp4a.40.2","encryptionType":"NONE","urls":[]}"#;
        assert_eq!(stream_format(&raw("application/vnd.tidal.bts", direct)).unwrap(), aac, "a bit depth would make it ALAC");
        let protected = String::from_utf8(AAC_MANIFEST.to_vec()).unwrap().replace("<Representation", "<ContentProtection/><Representation");
        assert!(dash(protected.as_bytes(), None, None, true).is_err_and(|error| error.to_string().contains("DRM")));
        for named in ["mp4a.40.5", "mp4a.40.29"] {
            let halved = String::from_utf8(AAC_MANIFEST.to_vec()).unwrap().replace("mp4a.40.2", named);
            assert_eq!(dash(halved.as_bytes(), None, None, true).unwrap().codec, Codec::Aac, "{named}");
            assert_eq!(stream_format(&raw("application/dash+xml", halved.as_bytes())).unwrap(), segmented);
        }
        let flac = String::from_utf8(AAC_MANIFEST.to_vec()).unwrap().replace("mp4a.40.2", "flac");
        assert_eq!(stream_format(&raw("application/dash+xml", flac.as_bytes())).unwrap(), json!({"codec": "flac", "bits": 16, "rate": 44100}));
        let other = String::from_utf8(AAC_MANIFEST.to_vec()).unwrap().replace("mp4a.40.2", "ec-3");
        assert!(dash(other.as_bytes(), None, None, true).is_err());
    }

    #[test]
    fn a_segmented_aac_stream_is_served_as_one_m4a() {
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/aac");
        let reference: Value = serde_json::from_slice(&std::fs::read(fixtures.join("aac.json")).unwrap()).unwrap();
        let init = aac::init(&std::fs::read(fixtures.join("init.mp4")).unwrap(), 44100).unwrap();
        let durations: Vec<u64> = reference["durations"].as_array().unwrap().iter().map(|d| d.as_u64().unwrap()).collect();
        let folder = tempfile::tempdir().unwrap();
        let streams = streams(folder.path());
        let addresses = || durations.iter().map(|duration| ("http://fragments.invalid/x".to_string(), *duration)).collect::<Vec<_>>();
        let laid: Vec<aac::Laid> = (1..=durations.len())
            .map(|index| aac::lay(&std::fs::read(fixtures.join(format!("{index}.mp4"))).unwrap(), &init, 60).unwrap()).collect();
        let (first, last) = (laid[0].clone(), laid[laid.len() - 1].clone());
        assert_eq!(first.units, durations[0] / 1024 + 1, "the encoder's own unit is not in the timeline");
        let asset = Dash::build_aac(crate::client::http_client(), streams.pcm.clone(), 44100, init, addresses(), first.clone(), Some(last.clone())).unwrap();
        for (index, laid) in laid.iter().enumerate().skip(1) {
            asset.pcm.keep(asset.id, index, Arc::new(laid.data.clone()));
        }
        let units: Vec<Vec<u8>> = laid.into_iter().map(|laid| laid.data).collect();
        streams.assets.lock().unwrap().entries.push(("aac".into(), Instant::now(), asset.clone()));
        let url = format!("http://127.0.0.1:{}/aac", streams.port);
        let (head, whole) = split(&fetched(&url, None));
        assert!(head.contains("Content-Type: audio/mp4"), "{head}");
        assert_eq!(asset.source(), "aac");
        assert_eq!(whole.len() as u64, asset.length);
        assert_eq!(whole, [asset.header.clone(), units.concat()].concat());
        let answer = streams.read(&json!({"url": url, "offset": 100, "length": 50_000})).unwrap();
        assert_eq!((answer["type"].as_str(), answer["total"].as_u64()), (Some("audio/mp4"), Some(asset.length)));
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(answer["data"].as_str().unwrap()).unwrap(), whole[100..50_100]);
        let mut uneven = addresses();
        uneven[1].1 += 1;
        let init = aac::init(&std::fs::read(fixtures.join("init.mp4")).unwrap(), 44100).unwrap();
        assert!(Dash::build_aac(crate::client::http_client(), streams.pcm.clone(), 44100, init, uneven, first, Some(last)).is_err());
        streams.close();
    }
}
