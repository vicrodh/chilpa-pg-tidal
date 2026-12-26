//! The M4A served must carry the provider's own access units, each where its
//! table says it is.

use sha2::{Digest, Sha256};
use std::path::PathBuf;
use tidal_plugin::aac;

fn folder() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/aac")
}

fn segment(index: usize) -> Vec<u8> {
    std::fs::read(folder().join(format!("{}.mp4", index + 1))).unwrap()
}

#[test]
fn every_unit_is_the_one_another_container_states() {
    let reference: serde_json::Value = serde_json::from_slice(&std::fs::read(folder().join("aac.json")).unwrap()).unwrap();
    let durations: Vec<u64> = reference["durations"].as_array().unwrap().iter().map(|d| d.as_u64().unwrap()).collect();
    let init = aac::init(&std::fs::read(folder().join("init.mp4")).unwrap(), 44100).unwrap();
    assert_eq!((init.channels, init.slot()), (2, 1536));
    let mut laid = Vec::new();
    for index in 0..durations.len() {
        laid.extend(aac::lay(&segment(index), &init, 60).unwrap().data);
    }
    assert_eq!(aac::units(&segment(1), &init, durations[1] / aac::UNIT).unwrap().len() as u64, durations[1] / aac::UNIT * 1536);
    let units = reference["units"].as_array().unwrap();
    assert_eq!(laid.len(), units.len() * init.slot());
    for (index, (slot, unit)) in laid.chunks(init.slot()).zip(units).enumerate() {
        let size = unit["size"].as_u64().unwrap() as usize;
        let digest: String = Sha256::digest(&slot[..size]).iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(digest, unit["sha256"].as_str().unwrap(), "unit {index}");
        assert!(slot[size..].iter().all(|byte| *byte == 0), "unit {index} is padded");
    }
}

#[test]
fn the_header_places_the_first_unit_right_after_it() {
    let init = aac::init(&std::fs::read(folder().join("init.mp4")).unwrap(), 44100).unwrap();
    let header = aac::header(&init, 44100, 10, 9 * 1024 + 7).unwrap();
    let stco = header.windows(4).position(|window| window == b"stco").unwrap();
    assert_eq!(u32::from_be_bytes(header[stco + 12..stco + 16].try_into().unwrap()) as usize, header.len());
    let media = header.len() - 8;
    assert_eq!(u32::from_be_bytes(header[media..media + 4].try_into().unwrap()) as usize, 8 + 10 * init.slot());
    assert!(aac::header(&init, 44100, 10, 11 * 1024).is_err(), "more samples than the units hold");
    assert!(aac::header(&init, 44100, u64::from(u32::MAX), u64::from(u32::MAX)).is_err());
}

#[test]
fn a_fragment_that_is_not_the_one_expected_is_refused() {
    let data = std::fs::read(folder().join("init.mp4")).unwrap();
    assert!(aac::init(&data, 48000).is_err(), "another rate");
    let init = aac::init(&data, 44100).unwrap();
    let whole = segment(0);
    let count = aac::lay(&whole, &init, 60).unwrap().units;
    let end = aac::lay(&segment(2), &init, 60).unwrap();
    assert!(u64::from(end.last) < aac::UNIT && aac::units(&segment(2), &init, end.units).is_err(), "only the last may end short");
    for expected in [count - 1, count + 1] {
        assert!(aac::units(&whole, &init, expected).is_err());
    }
    for cut in 0..whole.len().min(1200) {
        assert!(aac::units(&whole[..cut], &init, count).is_err(), "cut at {cut}");
    }
    for cut in 0..data.len() {
        let _ = aac::init(&data[..cut], 44100);
    }
    let encrypted = data.windows(4).position(|window| window == b"mp4a").unwrap();
    let mut protected = data.clone();
    protected[encrypted..encrypted + 4].copy_from_slice(b"enca");
    assert!(aac::init(&protected, 44100).unwrap_err().to_string().contains("DRM"));
}
