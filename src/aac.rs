//! Clear AAC fragments from fragmented MP4, laid out as one plain M4A.
//!
//! A segmented stream does not say how many bytes its fragments take, and a
//! player that opens fragmented MP4 walks every fragment before the first
//! sound. So each access unit gets a slot of the largest size the codec
//! allows and is padded to it: the place of every unit is known before any
//! is read, and a seek reads only the fragment it lands on. A decoder stops
//! at the end element of a unit and never reaches the padding. The audio is
//! the provider's own, neither decoded nor encoded again.

use crate::state::{Failure, Result};

/// Samples per channel an access unit codes. HE-AAC plays twice as many: it
/// codes at half its rate ([`Init::unit`]).
const CODED: u64 = 1024;
/// The most bytes one channel takes in an access unit: 6144 bits.
const CHANNEL_MAX: usize = 768;

/// What the init segment says about the stream.
#[derive(Debug)]
pub struct Init {
    /// The sample description box, exactly as the provider wrote it.
    stsd: Vec<u8>,
    pub channels: usize,
    /// Samples per channel an access unit lasts, at the rate of the stream.
    pub unit: u64,
    /// The ticks a second of its boxes, and the rate of the stream.
    clock: (u32, u32),
    track: u32,
    default_duration: u32,
    default_size: u32,
    /// Samples at the start that the encoder added and a player leaves out.
    priming: u32,
}

/// The access units of one fragment, each padded to its slot.
#[derive(Clone, Debug)]
pub struct Laid {
    pub data: Vec<u8>,
    pub units: u64,
    /// The samples the last of them lasts; every other one is whole.
    pub last: u32,
}

impl Init {
    /// A length its boxes state, in samples.
    fn samples(&self, ticks: u32) -> Option<u32> {
        let scaled = u64::from(ticks) * u64::from(self.clock.1);
        let whole = scaled % u64::from(self.clock.0) == 0;
        whole.then(|| u32::try_from(scaled / u64::from(self.clock.0)).ok()).flatten()
    }

    /// The bytes every access unit takes in the file served.
    pub fn slot(&self) -> usize {
        self.channels * CHANNEL_MAX
    }
}

fn invalid() -> Failure {
    Failure::new("Invalid AAC audio fragment.")
}

fn u32_at(data: &[u8], at: usize) -> Result<u32> {
    let bytes = data.get(at..at.checked_add(4).ok_or_else(invalid)?).ok_or_else(invalid)?;
    Ok(u32::from_be_bytes(bytes.try_into().unwrap()))
}

struct Atom<'a> {
    kind: &'a [u8],
    /// Where the box starts in the data that was listed.
    start: usize,
    whole: &'a [u8],
    body: &'a [u8],
}

/// The boxes laid one after another in `data`.
fn atoms(data: &[u8]) -> Result<Vec<Atom<'_>>> {
    let (mut found, mut start) = (Vec::new(), 0usize);
    while start < data.len() {
        let (mut size, mut header) = (u32_at(data, start)? as u64, 8usize);
        let kind = data.get(start + 4..start + 8).ok_or_else(invalid)?;
        if size == 1 {
            size = (u64::from(u32_at(data, start + 8)?) << 32) | u64::from(u32_at(data, start + 12)?);
            header = 16;
        } else if size == 0 {
            size = (data.len() - start) as u64;
        }
        if size < header as u64 || size > (data.len() - start) as u64 {
            return Err(invalid());
        }
        let whole = &data[start..start + size as usize];
        found.push(Atom { kind, start, whole, body: &whole[header..] });
        start += size as usize;
    }
    Ok(found)
}

fn child<'a>(data: &'a [u8], kind: &[u8]) -> Result<Atom<'a>> {
    atoms(data)?.into_iter().find(|atom| atom.kind == kind).ok_or_else(invalid)
}

/// The rate the access units are coded at, as the sample entry's decoder
/// configuration states it: half the one heard for HE-AAC.
fn coded_rate(entry: &[u8]) -> Option<u32> {
    const RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];
    // Descriptors nest: ES (3), decoder (4), its configuration (5). Each
    // states its length in up to four bytes of seven bits.
    fn inside(data: &[u8], tag: u8) -> Option<&[u8]> {
        let mut at = 0;
        while *data.get(at)? != tag {
            let (length, start) = length(data, at + 1)?;
            at = start + length;
        }
        let (length, start) = length(data, at + 1)?;
        data.get(start..start.checked_add(length)?)
    }
    fn length(data: &[u8], mut at: usize) -> Option<(usize, usize)> {
        let mut length = 0;
        for _ in 0..4 {
            let byte = *data.get(at)?;
            (length, at) = (length << 7 | usize::from(byte & 0x7f), at + 1);
            if byte & 0x80 == 0 { break; }
        }
        Some((length, at))
    }
    let esds = child(entry.get(28..)?, b"esds").ok()?.body;
    let stream = inside(esds.get(4..)?, 3)?;
    let flags = *stream.get(2)?;
    let mut at = 3 + if flags & 0x80 != 0 { 2 } else { 0 };
    if flags & 0x40 != 0 { at += 1 + usize::from(*stream.get(at)?); }
    if flags & 0x20 != 0 { at += 2; }
    let config = inside(inside(stream.get(at..)?, 4)?.get(13..)?, 5)?;
    // Five bits of object type, four of rate.
    RATES.get(usize::from((config.first()? & 7) << 1 | config.get(1)? >> 7)).copied()
}

/// Reads the init segment of a stream sampled at `rate`.
pub fn init(data: &[u8], rate: u32) -> Result<Init> {
    let moov = child(data, b"moov")?.body;
    let trak = child(moov, b"trak")?.body;
    let minf = child(child(trak, b"mdia")?.body, b"minf")?.body;
    let stsd = child(child(minf, b"stbl")?.body, b"stsd")?;
    let entry = atoms(stsd.body.get(8..).ok_or_else(invalid)?)?.into_iter().next().ok_or_else(invalid)?;
    if entry.kind == b"enca" {
        return Err(Failure::new("This stream requires DRM. Choose a different available quality."));
    }
    let body = entry.body;
    if entry.kind != b"mp4a" || body.len() < 28 {
        return Err(invalid());
    }
    let channels = usize::from(u16::from_be_bytes([body[16], body[17]]));
    let (stated, coded) = (u32_at(body, 24)? >> 16, coded_rate(body).unwrap_or(rate));
    // The entry of HE-AAC may state either of its rates.
    if !(1..=8).contains(&channels) || (stated != rate && stated != coded) || (coded != rate && coded * 2 != rate) {
        return Err(Failure::new("The AAC stream does not match its manifest."));
    }
    let unit = CODED * u64::from(rate / coded);
    let mdhd = child(child(trak, b"mdia")?.body, b"mdhd")?.body;
    let ticks = u32_at(mdhd, if mdhd.first() == Some(&1) { 20 } else { 12 })?;
    if ticks == 0 {
        return Err(invalid());
    }
    let track = trak_id(child(trak, b"tkhd")?.body)?;
    // The defaults a fragment falls back to when it does not state its own.
    let (mut default_duration, mut default_size) = (0, 0);
    if let Ok(mvex) = child(moov, b"mvex") {
        for trex in atoms(mvex.body)?.iter().filter(|atom| atom.kind == b"trex") {
            if u32_at(trex.body, 4)? == track {
                (default_duration, default_size) = (u32_at(trex.body, 12)?, u32_at(trex.body, 16)?);
            }
        }
    }
    let priming = child(trak, b"edts").and_then(|edts| child(edts.body, b"elst")).and_then(|elst| {
        // One edit that starts a little into the track; any other says nothing about priming.
        let wide = elst.body.first() == Some(&1);
        match (u32_at(elst.body, 4)?, u32_at(elst.body, if wide { 20 } else { 12 })?) {
            (1, start) => u32::try_from(u64::from(start) * u64::from(rate) / u64::from(ticks)).ok().filter(|start| u64::from(*start) <= 8 * unit).ok_or_else(invalid),
            _ => Err(invalid()),
        }
    }).unwrap_or(0);
    Ok(Init { stsd: stsd.whole.to_vec(), channels, unit, clock: (ticks, rate), track, default_duration, default_size, priming })
}

fn trak_id(tkhd: &[u8]) -> Result<u32> {
    u32_at(tkhd, if tkhd.first() == Some(&1) { 20 } else { 12 })
}

fn mismatch() -> Failure {
    Failure::new("The AAC fragment does not match its sample timeline.")
}

/// The `expected` access units of a fragment that is not the last one.
pub fn units(segment: &[u8], init: &Init, expected: u64) -> Result<Vec<u8>> {
    let laid = lay(segment, init, expected)?;
    if laid.units != expected || u64::from(laid.last) != init.unit {
        return Err(mismatch());
    }
    Ok(laid.data)
}

/// Every access unit of a fragment, which may be no more than `limit`.
pub fn lay(segment: &[u8], init: &Init, limit: u64) -> Result<Laid> {
    let mut laid = Laid { data: Vec::new(), units: 0, last: 0 };
    for moof in atoms(segment)?.iter().filter(|atom| atom.kind == b"moof") {
        for traf in atoms(moof.body)?.iter().filter(|atom| atom.kind == b"traf") {
            let parts = atoms(traf.body)?;
            let tfhd = parts.iter().find(|atom| atom.kind == b"tfhd").ok_or_else(invalid)?.body;
            if u32_at(tfhd, 4)? != init.track {
                continue;
            }
            if parts.iter().any(|atom| atom.kind == b"senc") {
                return Err(Failure::new("This stream requires DRM. Choose a different available quality."));
            }
            let flags = u32_at(tfhd, 0)?;
            // An absolute position counts from the start of a file this
            // segment is not in.
            if flags & 0x1 != 0 {
                return Err(invalid());
            }
            let mut at = 8 + if flags & 0x2 != 0 { 4 } else { 0 };
            let (mut duration, mut size) = (init.default_duration, init.default_size);
            if flags & 0x8 != 0 {
                duration = u32_at(tfhd, at)?;
                at += 4;
            }
            if flags & 0x10 != 0 {
                size = u32_at(tfhd, at)?;
            }
            let mut position = None;
            for trun in parts.iter().filter(|atom| atom.kind == b"trun") {
                position = Some(run(segment, moof.start, trun.body, (duration, size), position, init, limit, &mut laid)?);
            }
        }
    }
    if laid.units == 0 {
        return Err(invalid());
    }
    Ok(laid)
}

/// Copies one run of units; gives back where the next run starts.
#[allow(clippy::too_many_arguments)]
fn run(segment: &[u8], moof: usize, trun: &[u8], defaults: (u32, u32), follows: Option<usize>, init: &Init, limit: u64,
    laid: &mut Laid) -> Result<usize> {
    let slot = init.slot();
    let (flags, count) = (u32_at(trun, 0)?, u32_at(trun, 4)?);
    let mut at = 8;
    let mut position = follows;
    if flags & 0x1 != 0 {
        let offset = u32_at(trun, at)? as i32;
        position = Some(usize::try_from(moof as i64 + i64::from(offset)).map_err(|_| invalid())?);
        at += 4;
    }
    if flags & 0x4 != 0 {
        at += 4;
    }
    let mut position = position.ok_or_else(invalid)?;
    for _ in 0..count {
        let (mut duration, mut size) = defaults;
        if flags & 0x100 != 0 {
            duration = u32_at(trun, at)?;
            at += 4;
        }
        if flags & 0x200 != 0 {
            size = u32_at(trun, at)?;
            at += 4;
        }
        at += if flags & 0x400 != 0 { 4 } else { 0 };
        at += if flags & 0x800 != 0 { 4 } else { 0 };
        let size = size as usize;
        // Nothing may follow a unit cut short: it ends the track.
        let follows_short = laid.units > 0 && u64::from(laid.last) != init.unit;
        let duration = init.samples(duration).unwrap_or(0);
        if size == 0 || size > slot || !(1..=init.unit).contains(&u64::from(duration)) || follows_short || laid.units == limit {
            return Err(mismatch());
        }
        let end = position.checked_add(size).ok_or_else(invalid)?;
        laid.data.extend_from_slice(segment.get(position..end).ok_or_else(invalid)?);
        laid.units += 1;
        laid.last = duration;
        laid.data.resize(laid.units as usize * slot, 0);
        position = end;
    }
    Ok(position)
}

fn boxed(kind: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let size = 8 + parts.iter().map(|part| part.len()).sum::<usize>();
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(&(size as u32).to_be_bytes());
    out.extend_from_slice(kind);
    for part in parts {
        out.extend_from_slice(part);
    }
    out
}

fn words(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|value| value.to_be_bytes()).collect()
}

/// Everything before the first access unit of an M4A holding `units` of
/// them, which last `samples` in all.
pub fn header(init: &Init, rate: u32, units: u64, samples: u64) -> Result<Vec<u8>> {
    let too_long = || Failure::new("This audio stream is too long.");
    let count = u32::try_from(units).ok().filter(|count| *count > 0).ok_or_else(too_long)?;
    let duration = u32::try_from(samples).map_err(|_| too_long())?;
    let slot = init.slot() as u32;
    let media = units.checked_mul(u64::from(slot)).and_then(|size| u32::try_from(size + 8).ok()).ok_or_else(too_long)?;
    let last = samples.checked_sub((units - 1) * init.unit).filter(|last| (1..=init.unit).contains(last)).ok_or_else(invalid)? as u32;
    const MATRIX: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];

    let ftyp = boxed(b"ftyp", &[b"M4A ", &words(&[0]), b"M4A mp42isom"]);
    // What a player hears; the media also holds the priming.
    let heard = duration.checked_sub(init.priming).filter(|heard| *heard > 0).ok_or_else(invalid)?;
    let mvhd = boxed(b"mvhd", &[&words(&[0, 0, 0, rate, heard, 0x10000, 0x0100_0000, 0, 0]), &words(&MATRIX), &words(&[0, 0, 0, 0, 0, 0, 2])]);
    let tkhd = boxed(b"tkhd", &[&words(&[7, 0, 0, 1, 0, heard, 0, 0, 0, 0x0100_0000]), &words(&MATRIX), &words(&[0, 0])]);
    let edts = if init.priming > 0 { boxed(b"edts", &[&boxed(b"elst", &[&words(&[0, 1, heard, init.priming, 0x10000])])]) } else { Vec::new() };
    let mdhd = boxed(b"mdhd", &[&words(&[0, 0, 0, rate, duration, 0x55c4_0000])]);
    let hdlr = boxed(b"hdlr", &[&words(&[0, 0]), b"soun", &words(&[0, 0, 0]), b"\0"]);
    let smhd = boxed(b"smhd", &[&words(&[0, 0])]);
    let dinf = boxed(b"dinf", &[&boxed(b"dref", &[&words(&[0, 1]), &boxed(b"url ", &[&words(&[1])])])]);
    let stts = if last == init.unit as u32 {
        boxed(b"stts", &[&words(&[0, 1, count, init.unit as u32])])
    } else if count == 1 {
        boxed(b"stts", &[&words(&[0, 1, 1, last])])
    } else {
        boxed(b"stts", &[&words(&[0, 2, count - 1, init.unit as u32, 1, last])])
    };
    let stsc = boxed(b"stsc", &[&words(&[0, 1, 1, count, 1])]);
    let stsz = boxed(b"stsz", &[&words(&[0, slot, count])]);
    let moov = |first: u32| {
        let stco = boxed(b"stco", &[&words(&[0, 1, first])]);
        let stbl = boxed(b"stbl", &[&init.stsd, &stts, &stsc, &stsz, &stco]);
        let minf = boxed(b"minf", &[&smhd, &dinf, &stbl]);
        let mdia = boxed(b"mdia", &[&mdhd, &hdlr, &minf]);
        boxed(b"moov", &[&mvhd, &boxed(b"trak", &[&tkhd, &edts, &mdia])])
    };
    let first = ftyp.len() + moov(0).len() + 8;
    let mut out = ftyp;
    out.extend(moov(first as u32));
    out.extend_from_slice(&media.to_be_bytes());
    out.extend_from_slice(b"mdat");
    Ok(out)
}
