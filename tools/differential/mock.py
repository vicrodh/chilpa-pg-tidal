"""A deterministic fake Tidal for the differential tests and the real-window test.

Requests arrive as /<original-host>/<original-path>?query, which is how the
plugins address it (CHILPA_TIDAL_MOCK). Every request is recorded in order.
Reads answer from a fixed catalog and from the account's collection: favorite
albums, artists and tracks, playlists in nested folders, and saved mixes.
Favorite writes (v1 and the v2 mixes) and the folder removal change that
collection; each World starts from the same one. Every other write answers
the shape the plugin expects and changes nothing.

Run alone, it serves until stopped and prints its base address first:

    python3 tools/differential/mock.py [--port N] [--log FILE]

CHILPA_TIDAL_MOCK_PORT is the port when --port is not given (default: a free
one). CHILPA_TIDAL_MOCK_LIMITED=<prefix>[,<prefix>...] makes every request
whose path starts with a prefix answer 429 with Retry-After: 2. A prefix is
the API path (/v2/favorites/mixes) or the path after the host segment
(/api.tidal.com/v2/favorites/mixes). Default: none.
"""
import argparse
import base64
import ctypes as C
import ctypes.util
import hashlib
import json
import os
import pathlib
import re
import signal
import sys
import threading
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qsl, unquote, urlsplit

ROOT = pathlib.Path(__file__).resolve().parents[2]
FIXTURE = ROOT / "tests" / "fixtures" / "whole-44100-16.flac"
CDN = "sp-ad-fa.audio.tidal.com"
USER = 5
PLAYLIST_MINE = "aaaaaaaa-0000-4000-8000-000000000001"
PLAYLIST_EDITORIAL = "aaaaaaaa-0000-4000-8000-000000000002"
PLAYLIST_NEW = "cccccccc-0000-4000-8000-000000000001"
# The playlist folders: FOLDER holds FOLDER_A1; FOLDER_B sits beside it, and
# FOLDER_EMPTY is the one a test can delete.
FOLDER = "bbbbbbbb-0000-4000-8000-000000000001"
FOLDER_A1 = "bbbbbbbb-0000-4000-8000-000000000002"
FOLDER_B = "bbbbbbbb-0000-4000-8000-000000000003"
FOLDER_EMPTY = "bbbbbbbb-0000-4000-8000-000000000004"
SEGMENT_PATH = "/mediatracks/fixture/"


# ---------------------------------------------------------------- streaming --

def flac_frames(path):
    """Byte offsets and sample counts of every frame, as libFLAC reads them."""
    lib = C.CDLL(ctypes.util.find_library("FLAC"))
    pointer = C.c_void_p
    write_type = C.CFUNCTYPE(C.c_int, pointer, pointer, C.POINTER(C.POINTER(C.c_int32)), pointer)
    error_type = C.CFUNCTYPE(None, pointer, C.c_int, pointer)
    lib.FLAC__stream_decoder_new.restype = pointer
    lib.FLAC__stream_decoder_init_file.argtypes = [pointer, C.c_char_p, write_type, pointer, error_type, pointer]
    lib.FLAC__stream_decoder_get_decode_position.argtypes = [pointer, C.POINTER(C.c_uint64)]
    lib.FLAC__stream_decoder_get_blocksize.argtypes = [pointer]
    for name in ["process_until_end_of_stream", "finish", "delete"]:
        getattr(lib, "FLAC__stream_decoder_" + name).argtypes = [pointer]
    decoder = lib.FLAC__stream_decoder_new()
    found = []

    @write_type
    def write(handle, frame, planes, _):
        position = C.c_uint64()
        lib.FLAC__stream_decoder_get_decode_position(handle, C.byref(position))
        found.append((position.value, lib.FLAC__stream_decoder_get_blocksize(handle)))
        return 0

    @error_type
    def error(*_):
        raise SystemExit("libFLAC reported a decoding error")

    assert lib.FLAC__stream_decoder_init_file(decoder, str(path).encode(), write, None, error, None) == 0
    assert lib.FLAC__stream_decoder_process_until_end_of_stream(decoder)
    lib.FLAC__stream_decoder_finish(decoder)
    lib.FLAC__stream_decoder_delete(decoder)
    # The position reported in the write callback is the end of the frame just decoded.
    starts = [42] + [position for position, _ in found[:-1]]
    return [(start, end, count) for start, (end, count) in zip(starts, found)]


def box(kind, body):
    return (8 + len(body)).to_bytes(4, "big") + kind + body


def build_stream():
    """The init segment, the media segments and their sample counts."""
    data = FIXTURE.read_bytes()
    assert data[:5] == b"fLaC\x80" and int.from_bytes(data[5:8], "big") == 34
    streaminfo = data[8:42]
    frames = flac_frames(FIXTURE)
    # Two equal segments of two frames, then the rest: the timeline needs a repeat.
    groups = [frames[0:2], frames[2:4], frames[4:]]
    dfla = box(b"dfLa", b"\x00\x00\x00\x00" + b"\x80\x00\x00\x22" + streaminfo)
    sample_entry = box(b"fLaC", bytes(28) + dfla)
    init = box(b"ftyp", b"iso6\x00\x00\x00\x00iso6dash") + box(b"moov", box(b"trak", box(b"stsd", b"\x00\x00\x00\x00\x00\x00\x00\x01" + sample_entry)))
    segments = []
    for number, group in enumerate(groups, start=1):
        payload = data[group[0][0]:group[-1][1]]
        moof = box(b"moof", box(b"mfhd", b"\x00\x00\x00\x00" + number.to_bytes(4, "big")))
        segments.append((moof + box(b"mdat", payload), sum(count for _, _, count in group)))
    return init, segments


INIT, SEGMENTS = build_stream()


def dash_manifest():
    timeline = []
    index = 0
    while index < len(SEGMENTS):
        repeat = 0
        while index + repeat + 1 < len(SEGMENTS) and SEGMENTS[index + repeat + 1][1] == SEGMENTS[index][1]:
            repeat += 1
        entry = f'<S d="{SEGMENTS[index][1]}"' + (f' r="{repeat}"' if repeat else "") + "/>"
        timeline.append(entry)
        index += repeat + 1
    base = f"https://{CDN}{SEGMENT_PATH}"
    xml = ('<?xml version="1.0" encoding="UTF-8"?>\n'
           '<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" '
           'profiles="urn:mpeg:dash:profile:isoff-main:2011" type="static" mediaPresentationDuration="PT0.6S" minBufferTime="PT3.993S">'
           '<Period id="0"><AdaptationSet id="0" contentType="audio" mimeType="audio/mp4" segmentAlignment="true">'
           '<Representation id="FLAC,44100,16" codecs="flac" bandwidth="947000" audioSamplingRate="44100">'
           f'<SegmentTemplate timescale="44100" initialization="{base}0.mp4?token=abc" media="{base}$Number$.mp4?token=abc" startNumber="1">'
           f'<SegmentTimeline>{"".join(timeline)}</SegmentTimeline></SegmentTemplate></Representation></AdaptationSet></Period></MPD>')
    return base64.b64encode(xml.encode()).decode()


# ------------------------------------------------------------------ catalog --

ARTISTS = {
    20: {"id": 20, "name": "Main Artist", "picture": "pp-qq-rr-ss", "popularity": 50, "url": "http://www.tidal.com/artist/20",
         "artistRoles": [{"categoryId": -1, "category": "Artist"}, {"categoryId": 11, "category": "Songwriter"}],
         "mixes": {"ARTIST_MIX": "artmix20"}},
    21: {"id": 21, "name": "Second", "picture": None, "artistRoles": [{"category": "Artist"}], "mixes": {}},
    22: {"id": 22, "name": "Influence One", "picture": "i1-i1-i1-i1"},
    23: {"id": 23, "name": "Influence Two", "picture": "i2-i2-i2-i2"},
}


def short_artist(key, kind="MAIN"):
    return {"id": key, "name": ARTISTS[key]["name"], "type": kind, "picture": ARTISTS[key].get("picture")}


ALBUMS = {
    10: {"id": 10, "title": "First Album", "cover": "aa-bb-cc-dd", "releaseDate": "2019-05-01", "type": "ALBUM",
         "numberOfTracks": 3, "duration": 600, "explicit": False, "copyright": "℗ 2019 Indie Records", "upc": "000000000010",
         "audioQuality": "LOSSLESS", "mediaMetadata": {"tags": ["LOSSLESS", "HIRES_LOSSLESS"]},
         "artist": short_artist(20), "artists": [short_artist(20), short_artist(21, "FEATURED")], "streamReady": True,
         "version": None},
    11: {"id": 11, "title": "Jazz EP", "cover": "ee-ff-00-11", "releaseDate": "2021-02-03", "type": "EP",
         "numberOfTracks": 3, "explicit": True, "copyright": "© 2021 Blue Things", "audioQuality": "HIGH",
         "mediaMetadata": {"tags": ["LOSSLESS"]}, "artist": short_artist(20), "artists": [short_artist(20)],
         "version": "Deluxe"},
    12: {"id": 12, "title": "Big Box", "cover": "bb-00-11-22", "releaseDate": "2008-01-01", "type": "COMPILATION",
         "numberOfTracks": 120, "copyright": "(P) 2005-2007, Box Label / © 2008 Other", "audioQuality": "LOSSLESS",
         "artist": short_artist(21), "artists": [short_artist(21)]},
    13: {"id": 13, "title": "Sparse", "cover": None, "numberOfTracks": 150, "artist": short_artist(21), "artists": []},
}


def embedded_album(key, full=False):
    value = ALBUMS.get(key) or album(key)
    if full:
        return dict(value)
    return {"id": key, "title": value["title"], "cover": value["cover"], "releaseDate": value.get("releaseDate")}


def make_track(key, album, number, title=None, artist=20, **extra):
    track = {"id": key, "title": title or f"Track {key}", "duration": 200 + key % 7, "trackNumber": number,
             "volumeNumber": 1 + (number - 1) // 60, "explicit": key % 5 == 0, "isrc": f"USAAA{key:07d}",
             "audioQuality": "LOSSLESS", "mediaMetadata": {"tags": ["LOSSLESS"]}, "streamReady": True,
             "replayGain": -6.5, "peak": 0.95, "artist": short_artist(artist), "artists": [short_artist(artist)],
             "album": embedded_album(album), "version": None, "popularity": 10}
    track.update(extra)
    return track


TRACKS = {
    100: make_track(100, 10, 1, "Sine Song", duration=1, copyright="℗ 2019 Indie Records",
                    mediaMetadata={"tags": ["LOSSLESS", "HIRES_LOSSLESS"]}, audioQuality="HI_RES_LOSSLESS"),
    101: make_track(101, 11, 1, "Aac Song", audioQuality="HIGH", mediaMetadata={"tags": []}),
    102: make_track(102, 10, 2, "Second Song", version="Live"),
    103: make_track(103, 10, 3, "Third Song", artist=21),
    111: make_track(111, 11, 2, "Blue One"),
    112: make_track(112, 11, 3, "Blue Two"),
}
for index in range(120):
    TRACKS[12000 + index] = make_track(12000 + index, 12, index + 1, artist=21)
for index in range(150):
    TRACKS[13000 + index] = make_track(13000 + index, 13, index + 1, artist=21)
ALBUM_TRACKS = {10: [100, 102, 103], 11: [101, 111, 112], 12: list(range(12000, 12120)), 13: list(range(13000, 13150))}


def generated_album(key):
    album = {"id": key, "title": f"Album {key}", "cover": f"c{key}-00-11-22", "releaseDate": f"20{10 + key % 10}-01-01",
             "type": "SINGLE" if key % 3 == 0 else "ALBUM", "numberOfTracks": 10, "artist": short_artist(20),
             "artists": [short_artist(20)], "audioQuality": "LOSSLESS", "explicit": False}
    if key % 2 == 0:
        album["copyright"] = f"℗ 2020 Label {key % 3}"
    return album


def album(key):
    return ALBUMS.get(key) or FAVORITE_ALBUMS.get(key) or (generated_album(key) if 500 <= key < 630 else None)


PLAYLISTS = {
    PLAYLIST_MINE: {"uuid": PLAYLIST_MINE, "title": "Mine", "description": "My <b>own</b> list", "type": "USER",
                    "creator": {"id": USER, "name": "Tester"}, "publicPlaylist": False, "numberOfTracks": 105,
                    "lastUpdated": "2024-03-01T10:00:00.000+0000", "created": "2023-01-01T00:00:00.000+0000",
                    "squareImage": "11-22-33-44", "duration": 20000},
    PLAYLIST_EDITORIAL: {"uuid": PLAYLIST_EDITORIAL, "title": "Editors Choice", "description": "Picked by people",
                         "type": "EDITORIAL", "creator": {"id": 0}, "publicPlaylist": True, "numberOfTracks": 2,
                         "lastUpdated": "2024-04-01T10:00:00Z", "image": "55-66-77-88"},
}


def playlist_items(key):
    if key == PLAYLIST_MINE:
        entries = [{"type": "track", "cut": None, "item": TRACKS[100]}, {"type": "track", "item": TRACKS[102]},
                   {"type": "track", "item": TRACKS[100]}, {"type": "video", "item": {"id": 9000, "title": "Clip"}}]
        entries += [{"type": "track", "item": TRACKS[12000 + index]} for index in range(101)]
        return entries
    if key == PLAYLIST_EDITORIAL:
        return [{"type": "track", "item": TRACKS[101]}, {"type": "track", "item": TRACKS[111]}]
    if key in PLAYLIST_TRACKS:
        return [{"type": "track", "cut": None, "item": TRACKS[track]} for track in PLAYLIST_TRACKS[key]]
    return []


MIXES = {"mix1": {"id": "mix1", "title": "My Mix 1", "subTitle": "Main Artist and more", "mixType": "DISCOVERY_MIX",
                  "images": {"SMALL": {"width": 320, "url": "https://resources.tidal.com/images/mix1/320x320.jpg"},
                             "MEDIUM": {"width": 640, "url": "https://resources.tidal.com/images/mix1/640x640.jpg"}}},
         "mix2": {"id": "mix2", "title": "My Mix 2", "mixImages": [{"url": "https://resources.tidal.com/images/mix2/640x640.jpg"}]}}


# --------------------------------------------------------------- collection --
# The account's collection, as the Library sync and the playlist folders read
# it: favorite albums, artists and tracks with the date each was saved,
# playlists in nested folders, and saved mixes. Every value comes from its
# index, so every run serves the same collection. A World keeps its own copy
# of the parts a write changes.

COLLECTION_START = datetime(2023, 1, 15, 9, 0, tzinfo=timezone.utc)
# The collection's lastModifiedAt before any write.
COLLECTION_MODIFIED = "2026-11-30T12:00:00.000+0000"
# A World's first write happens a minute after this, each next one a minute
# later: newer than anything in the collection.
WRITES_START = datetime(2026, 12, 1, tzinfo=timezone.utc)
# Saved mixes per answer, whatever the limit: the listing pages by cursor, so
# the six saved mixes take two pages even at the limit of 50 the sync asks.
MIXES_SERVER_PAGE = 4


def v1_time(moment):
    return moment.strftime("%Y-%m-%dT%H:%M:%S.000+0000")


def v2_time(moment):
    return moment.strftime("%Y-%m-%dT%H:%M:%S.000Z")


def collection_day(days, hours=0):
    return v1_time(COLLECTION_START + timedelta(days=days, hours=hours))


def image_key(prefix, number):
    """A picture id in Tidal's uuid form, served from resources.tidal.com/images/<its parts>/<size>.jpg."""
    return f"{prefix}{number:06x}-0000-4000-8000-{number:012x}"


ARTIST_NAMES = ["Aurora Vale", "Bastian Kroll", "Cielo Rojo", "Dana Whitlock", "Élodie Marchand", "Fenwick Hollow",
                "Greta Lindqvist", "Quiet Harbor", "Hiroshi Tanabe", "Inês Duarte", "Jonah Pike", "Kalinda Ross",
                "Lumen Choir", "Mateo Ibáñez", "Nadia Okafor", "Oskar Brandt", "Paloma Ríos", "Rafael Lindo",
                "Saffron Tide", "Nobody Twice", "Tomás Herrera", "Ulla Berg", "Velvet Static", "Wren Adair",
                "Xochitl Mendoza", "Yara Selene", "Zeno Park", "The Low Lanterns", "Ana María Soto", "Björn Ek"]
# The two favorite artists with "picture": null and no other image field. The
# first has albums, so the Library finds a cover for it; the second has none.
ARTIST_WITH_COVER = 3007
ARTIST_WITHOUT_ALBUMS = 3019


def favorite_artists():
    artists = {}
    for index, name in enumerate(ARTIST_NAMES):
        key = 3000 + index
        pictureless = key in (ARTIST_WITH_COVER, ARTIST_WITHOUT_ALBUMS)
        artists[key] = {"id": key, "name": name, "picture": None if pictureless else image_key("a7", key),
                        "url": f"http://www.tidal.com/artist/{key}", "popularity": 20 + index * 7 % 80,
                        "artistTypes": ["ARTIST", "CONTRIBUTOR"], "artistRoles": [{"categoryId": -1, "category": "Artist"}],
                        "mixes": {"ARTIST_MIX": f"artmix{key}"}}
    return artists


FAVORITE_ARTISTS = favorite_artists()
ARTISTS.update(FAVORITE_ARTISTS)

ALBUM_WORDS = (["Amber", "Broken", "Crimson", "Distant", "Electric", "Faded", "Golden", "Hollow", "Iron", "Jade",
                "Kinetic", "Lunar", "Midnight", "Northern", "Open", "Paper", "Quiet", "Rust", "Silver", "Velvet"],
               ["Atlas", "Bloom", "Coast", "Dreams", "Echoes", "Fields", "Gardens", "Hours", "Islands", "Lights"])
# Titles a folded, accent-blind order has to place.
ALBUM_TITLES = {3: "Éclat", 11: "zero hour", 42: "1999 Nights", 77: "Ñandú"}
TRACK_WORDS = (["After", "Before", "Carry", "Dancing", "Every", "Falling", "Give", "Holding", "Into", "Just", "Keep",
                "Leaving", "Morning", "Never", "Over", "Running"],
               ["Me Home", "the Light", "Your Name", "the River", "Tonight", "Again", "the Rain", "Slowly", "Forever",
                "the Line", "Away", "Alone"])
LABELS = ["Northwind Records", "Blue Harbor", "Lantern Music", "Solstice Audio", "Indie Records"]


def favorite_albums():
    """160 albums, 700 to 859, by every favorite artist but ARTIST_WITHOUT_ALBUMS. Their tracks join TRACKS."""
    pool = [key for key in FAVORITE_ARTISTS if key != ARTIST_WITHOUT_ALBUMS]
    albums = {}
    for index in range(160):
        key = 700 + index
        artist = pool[index * 7 % len(pool)]
        year = 1968 + index * 13 % 58
        if index % 4 == 0:
            quality, tags = "HI_RES_LOSSLESS", ["LOSSLESS", "HIRES_LOSSLESS"]
        elif index % 8 == 1:
            # Hi-res by its tags alone.
            quality, tags = "LOSSLESS", ["LOSSLESS", "HIRES_LOSSLESS"]
        elif index % 10 == 7:
            quality, tags = "HIGH", []
        else:
            quality, tags = "LOSSLESS", ["LOSSLESS"]
        if index % 11 == 0:
            tags = tags + ["DOLBY_ATMOS"]
        kind = "EP" if index % 9 == 4 else "SINGLE" if index % 13 == 6 else "COMPILATION" if index % 17 == 8 else "ALBUM"
        title = ALBUM_TITLES.get(index) or f"{ALBUM_WORDS[0][index % 20]} {ALBUM_WORDS[1][(index // 20 + index) % 10]}"
        value = {"id": key, "title": title, "cover": image_key("c0", key),
                 "releaseDate": f"{year}-{1 + index % 12:02d}-{1 + index * 7 % 28:02d}", "type": kind,
                 "numberOfTracks": 3 + index * 5 % 10, "numberOfVolumes": 1, "explicit": index % 5 == 1,
                 "copyright": f"℗ {year} {LABELS[index % len(LABELS)]}", "upc": f"{key:012d}", "audioQuality": quality,
                 "mediaMetadata": {"tags": tags}, "artist": short_artist(artist), "artists": [short_artist(artist)],
                 "streamReady": True, "version": "Remastered" if index % 23 == 5 else None,
                 "popularity": index * 37 % 100, "url": f"http://www.tidal.com/album/{key}"}
        if index % 6 == 2:
            value["artists"].append(short_artist(pool[(index * 7 + 3) % len(pool)], "FEATURED"))
        embedded = {"id": key, "title": title, "cover": value["cover"], "releaseDate": value["releaseDate"]}
        tracks = []
        for number in range(1, value["numberOfTracks"] + 1):
            track = key * 100 + number
            TRACKS[track] = {"id": track, "title": f"{TRACK_WORDS[0][(index + number) % 16]} {TRACK_WORDS[1][(index * 3 + number * 5) % 12]}",
                             "duration": 150 + track * 37 % 270, "trackNumber": number, "volumeNumber": 1,
                             "explicit": value["explicit"] and number % 2 == 1, "isrc": f"QZAAA{track:07d}",
                             "audioQuality": quality, "mediaMetadata": {"tags": list(tags)}, "streamReady": True,
                             "replayGain": -7.0 + number % 4, "peak": 0.9, "artist": short_artist(artist),
                             "artists": [short_artist(artist)], "album": embedded,
                             "version": "Live" if track % 19 == 0 else None, "popularity": track % 100,
                             "url": f"http://www.tidal.com/track/{track}"}
            tracks.append(track)
        value["duration"] = sum(TRACKS[track]["duration"] for track in tracks)
        ALBUM_TRACKS[key] = tracks
        albums[key] = value
    return albums


FAVORITE_ALBUMS = favorite_albums()
ARTIST_ALBUMS = {key: [album_key for album_key, value in FAVORITE_ALBUMS.items() if value["artist"]["id"] == key]
                 for key in FAVORITE_ARTISTS}
# The first track of every favorite album and the second of the first 100: 260.
FAVORITE_TRACK_IDS = [key * 100 + 1 for key in FAVORITE_ALBUMS] + [key * 100 + 2 for key in list(FAVORITE_ALBUMS)[:100]]

OTHER_USER = {"id": 7001, "name": "Mara Quintana"}


def playlist_key(number):
    return f"aaaaaaaa-0000-4000-8000-{number:012d}"


# The playlists the collection adds to PLAYLIST_MINE (top level) and
# PLAYLIST_EDITORIAL (in FOLDER): number, title, owner (own, tidal or other)
# and folder. Each has a square picture; PLAYLIST_EDITORIAL has only the
# rectangular "image".
COLLECTION_PLAYLISTS = [
    (3, "Night Drive", "own", FOLDER),
    (4, "Jazz Essentials", "tidal", "root"),
    (5, "Beach Mornings", "own", FOLDER_A1),
    (6, "Festival Warmup", "other", FOLDER_A1),
    (7, "Deep Focus", "tidal", FOLDER_B),
    (8, "Writing Sessions", "own", FOLDER_B),
    (9, "Lo-fi Study", "other", FOLDER_B),
    (10, "Sunday Vinyl", "other", "root"),
    (11, "Gym Rotation", "own", "root"),
    (12, "Ñu Wave Picks", "other", "root"),
]
PLAYLIST_TRACKS = {}
# When each playlist joined the collection.
PLAYLIST_ADDED = {PLAYLIST_MINE: "2023-01-01T00:00:00.000+0000", PLAYLIST_EDITORIAL: "2024-04-02T10:00:00.000+0000"}


def collection_playlists():
    for number, title, owner, _ in COLLECTION_PLAYLISTS:
        key = playlist_key(number)
        start = number * 17 % 200
        tracks = FAVORITE_TRACK_IDS[start:start + 4 + number * 3 % 17]
        PLAYLIST_TRACKS[key] = tracks
        creator = {"id": USER, "name": "Tester"} if owner == "own" else {"id": 0} if owner == "tidal" else dict(OTHER_USER)
        PLAYLISTS[key] = {"uuid": key, "title": title, "description": f"{title}, a playlist of the collection fixture.",
                          "type": "EDITORIAL" if owner == "tidal" else "USER", "creator": creator,
                          "publicPlaylist": owner != "own" or number % 2 == 1, "numberOfTracks": len(tracks),
                          "numberOfVideos": 0, "duration": sum(TRACKS[track]["duration"] for track in tracks),
                          "created": collection_day(number * 41),
                          "lastUpdated": collection_day(number * 41 + 300 + number * 13 % 90, number),
                          "squareImage": image_key("5a", number), "image": image_key("4e", number),
                          "url": f"http://www.tidal.com/playlist/{key}", "popularity": number * 9 % 100}
        PLAYLIST_ADDED[key] = collection_day(number * 41 + 20)


collection_playlists()

COLLECTION_FOLDERS = {
    FOLDER: {"name": "Road Trips", "parent": "root", "createdAt": collection_day(100), "lastModifiedAt": collection_day(1000)},
    FOLDER_A1: {"name": "Summer 2024", "parent": FOLDER, "createdAt": collection_day(480), "lastModifiedAt": collection_day(990)},
    FOLDER_B: {"name": "Focus", "parent": "root", "createdAt": collection_day(200), "lastModifiedAt": collection_day(950)},
    FOLDER_EMPTY: {"name": "Old Stuff", "parent": "root", "createdAt": collection_day(30), "lastModifiedAt": collection_day(30)},
}


def collection_tree():
    """What each folder holds, by "root" or folder id: {"kind", "id", "addedAt"} entries."""
    tree = {"root": [], **{key: [] for key in COLLECTION_FOLDERS}}
    for key, folder in COLLECTION_FOLDERS.items():
        tree[folder["parent"]].append({"kind": "FOLDER", "id": key, "addedAt": folder["createdAt"]})
    placed = [(PLAYLIST_MINE, "root"), (PLAYLIST_EDITORIAL, FOLDER)]
    placed += [(playlist_key(number), folder) for number, _, _, folder in COLLECTION_PLAYLISTS]
    for key, folder in placed:
        tree[folder].append({"kind": "PLAYLIST", "id": key, "addedAt": PLAYLIST_ADDED[key]})
    return tree


COLLECTION_TREE = collection_tree()


def collection_favorites():
    """The v1 favorites, newest first: {"created", "item"} entries per kind."""
    albums = [{"created": collection_day(index * 61 % 160 * 7, index * 37 % 24), "item": FAVORITE_ALBUMS[700 + index]}
              for index in range(160)]
    artists = [{"created": collection_day(index * 11 % 30 * 35, index % 24), "item": FAVORITE_ARTISTS[3000 + index]}
               for index in range(30)]
    tracks = [{"created": collection_day(index * 97 % 260 * 4, index * 13 % 24), "item": TRACKS[key]}
              for index, key in enumerate(FAVORITE_TRACK_IDS)]
    # The playlists of others and of Tidal in the collection are its favorite playlists.
    playlists = [{"created": entry["addedAt"], "item": PLAYLISTS[entry["id"]]}
                 for entries in COLLECTION_TREE.values() for entry in entries
                 if entry["kind"] == "PLAYLIST" and PLAYLISTS[entry["id"]]["creator"].get("id") != USER]
    return {kind: sorted(entries, key=lambda entry: entry["created"], reverse=True)
            for kind, entries in [("albums", albums), ("artists", artists), ("tracks", tracks), ("playlists", playlists)]}


FAVORITES = collection_favorites()

# Daily, discovery, new release and history mixes, and two radios.
SAVED_MIX_SPECS = [
    ("DAILY_MIX", "Daily Mix 1", "Aurora Vale, Cielo Rojo and more"),
    ("DISCOVERY_MIX", "Discovery Mix", "New to you, picked every week"),
    ("NEW_RELEASE_MIX", "New Arrivals", "Fresh releases from artists you follow"),
    ("ARTIST_MIX", "Paloma Ríos", "Artist radio"),
    ("TRACK_MIX", "Golden Coast", "Tomás Herrera"),
    ("HISTORY_ALLTIME_MIX", "My All-Time Mix", "The tracks you play the most"),
]


def mix_images(key, detail=False):
    digest = hashlib.sha256((("detail:" if detail else "") + key).encode()).hexdigest()
    return {name: {"url": f"https://resources.tidal.com/images/{digest[:8]}/{digest[8:16]}/{size}x{size}.jpg",
                   "width": size, "height": size} for name, size in [("SMALL", 320), ("MEDIUM", 640), ("LARGE", 1500)]}


def saved_mix(key, added, updated=None):
    """A saved mix as v2 favorites/mixes lists it, from the mix in MIXES."""
    mix = MIXES[key]
    return {"id": key, "mixType": mix.get("mixType", "DISCOVERY_MIX"), "dateAdded": v2_time(added),
            "title": mix.get("title", ""), "subTitle": mix.get("subTitle", ""),
            "images": mix.get("images") or mix_images(key), "detailImages": mix.get("detailImages") or mix_images(key, True),
            "updated": v2_time(updated or added)}


def saved_mixes():
    mixes = []
    for number, (kind, title, subtitle) in enumerate(SAVED_MIX_SPECS):
        key = "00" + hashlib.sha256(f"saved-mix-{number}".encode()).hexdigest()[:28]
        MIXES[key] = {"id": key, "title": title, "subTitle": subtitle, "mixType": kind, "images": mix_images(key),
                      "detailImages": mix_images(key, True)}
        added = datetime(2026, 6, 1, 8, tzinfo=timezone.utc) + timedelta(days=number * 29, hours=number)
        mixes.append(saved_mix(key, added, added + timedelta(days=3 + number)))
    return mixes


SAVED_MIXES = saved_mixes()


def page(items, query, default_limit=50):
    limit = int(query.get("limit", default_limit))
    offset = int(query.get("offset", 0))
    return {"limit": limit, "offset": offset, "totalNumberOfItems": len(items), "items": items[offset:offset + limit]}


def module(kind, title, items, more=None, **extra):
    value = {"type": kind, "title": title, "pagedList": {"limit": 50, "offset": 0, "totalNumberOfItems": len(items), "items": items}}
    if more:
        value["showMore"] = {"apiPath": more, "title": "View all"}
    value.update(extra)
    return value


def document(title, *modules):
    return {"id": title.lower().replace(" ", "_"), "title": title, "rows": [{"modules": [entry]} for entry in modules]}


def links(*names):
    return [{"title": name, "apiPath": f"pages/{name.lower().replace(' ', '_')}", "icon": None} for name in names]


PAGES = {
    "pages/staff_picks": document("Staff Picks",
        module("ALBUM_LIST", "Staff albums", [ALBUMS[10], ALBUMS[11]], "pages/single-module-page/staff/1"),
        module("PLAYLIST_LIST", "Editorial", [PLAYLISTS[PLAYLIST_EDITORIAL]]),
        module("TRACK_LIST", "Tracks", [TRACKS[100], TRACKS[102]]),
        module("VIDEO_LIST", "Videos", [{"type": "VIDEO", "id": 77, "title": "A video"}])),
    "pages/explore": document("Explore",
        module("PAGE_LINKS_CLOUD", "Genres", links("Rock", "Jazz")),
        module("ARTIST_LIST", "Artists", [ARTISTS[20], ARTISTS[21]])),
    "pages/explore_new_music": document("New",
        module("ALBUM_LIST", "New albums", [ALBUMS[11], ALBUMS[10]], "pages/new_albums"),
        module("TRACK_LIST", "New tracks", [TRACKS[111]])),
    "pages/explore_top_music": document("Top", module("TRACK_LIST", "Top 20", [TRACKS[100], TRACKS[101], TRACKS[103]])),
    "pages/hires": document("Hi-Res", module("ALBUM_LIST", "Hi-Res albums", [ALBUMS[10]])),
    "pages/my_collection_my_mixes": document("My Mixes", module("MIX_LIST", "My Mixes", [MIXES["mix1"], MIXES["mix2"]])),
    "pages/genre_page": document("Genres", module("PAGE_LINKS_CLOUD", "Genres", links("Rock", "Jazz", "Blues"))),
    "pages/moods_page": document("Moods", module("PAGE_LINKS_CLOUD", "Moods",
        links("Chill", "Record Labels", "TIDAL Magazine", "Artist Experiences", "acoustic", "Party"))),
    "pages/m_1950s": document("1950s", module("ALBUM_LIST", "Fifties", [ALBUMS[12]]), module("PAGE_LINKS", "More", links("Fifties Jazz"))),
    "pages/m_1960s": document("1960s", module("ALBUM_LIST", "Sixties", [ALBUMS[11]])),
    "pages/chill": document("Chill", module("PLAYLIST_LIST", "Chill", [PLAYLISTS[PLAYLIST_EDITORIAL]])),
    "pages/rock": document("Rock", module("ALBUM_LIST", "Rock albums", [ALBUMS[10]])),
}

HOME_FIRST = {"page": {"cursor": "c2"}, "items": [
    {"moduleId": "m1", "type": "HORIZONTAL_LIST_WITH_CONTEXT", "title": "Because you listened",
     "items": [{"type": "ALBUM", "data": ALBUMS[10]}, {"type": "TRACK", "data": TRACKS[100]},
               {"type": "PLAYLIST", "data": PLAYLISTS[PLAYLIST_EDITORIAL]}, {"type": "TRACK", "data": TRACKS[102]}],
     "viewAll": "home/pages/m1/view-all", "header": {"type": "ARTIST", "data": ARTISTS[20]}},
    {"moduleId": "dup", "type": "HORIZONTAL_LIST", "title": "Albums", "items": [{"type": "ALBUM", "data": ALBUMS[10]}]},
    {"moduleId": "dup", "type": "HORIZONTAL_LIST", "title": "Albums",
     "items": [{"type": "ALBUM", "data": ALBUMS[11]}, {"type": "ALBUM", "data": ALBUMS[10]}], "viewAll": "home/pages/dup/view-all"},
    {"type": "SHORTCUT_LIST", "title": "Shortcuts", "items": [{"type": "MIX", "data": MIXES["mix1"]},
     {"type": "VIDEO", "data": {"id": 5, "title": "skip"}}]},
    {"type": "TEXT", "title": "Just a heading", "items": []},
]}
HOME_SECOND = {"page": {}, "items": [
    {"moduleId": "m5", "type": "TRACK_LIST", "title": "More tracks", "items": [{"type": "TRACK", "data": TRACKS[103]}],
     "viewAll": "/v2/home/pages/m5/view-all"},
]}


def credits_items(key):
    rows = []
    for track_key in ALBUM_TRACKS.get(key, []):
        track = dict(TRACKS[track_key])
        track["album"] = embedded_album(key, full=True)
        if key == 11:
            credits = []
        else:
            credits = [{"type": "Composer", "contributors": [{"name": f"Composer {track_key % 3}", "id": 1}]},
                       {"type": "Lyricist", "contributors": [{"name": "Lyric Person"}]},
                       {"type": "Producer", "contributors": [{"name": "Prod"}]}]
            if track_key % 4 == 0:
                credits.append({"type": "Composer", "contributors": [{"name": " Second Composer "}, {"name": f"Composer {track_key % 3}"}]})
        rows.append({"type": "track", "item": track, "credits": credits})
    return rows


def album_page(key):
    header = {"id": key}
    if key == 10:
        header["genre"] = "Rock"
    elif key == 11:
        header["genres"] = ["Jazz", "Music"]
    elif key == 12:
        header["genre"] = None
    elif 500 <= key < 630:
        header["genre"] = "Pop" if key % 2 == 0 else None
    elif key in FAVORITE_ALBUMS:
        header["genre"] = ["Rock", "Jazz", "Electronic", "Folk", "Classical", "Soul"][key % 6]
    else:
        return None
    return {"rows": [{"modules": [{"type": "ALBUM_HEADER", "album": header}]}, {"modules": [{"type": "ALBUM_ITEMS"}]}]}


# ------------------------------------------------------------------- server --

def item_id(item):
    return str(item.get("id", item.get("uuid", "")))


def favorite_item(kind, key):
    """The catalog entry a v1 favorite write names, or None when the mock does not know it."""
    if kind == "playlists":
        return PLAYLISTS.get(key)
    if not key.isdigit():
        return None
    return {"albums": album, "artists": ARTISTS.get, "tracks": TRACKS.get}[kind](int(key))


def favorite_artist_listing(key, kind, query):
    """artists/<id>/albums or toptracks of a favorite artist, from its albums in the collection."""
    albums = [FAVORITE_ALBUMS[album_key] for album_key in ARTIST_ALBUMS[key]]
    if kind == "toptracks":
        tracks = [TRACKS[track] for value in albums for track in ALBUM_TRACKS[value["id"]]]
        return page(sorted(tracks, key=lambda track: (-track["popularity"], track["id"])), query)
    kinds = {None: ("ALBUM",), "EPSANDSINGLES": ("EP", "SINGLE"), "COMPILATIONS": ("COMPILATION",)}.get(query.get("filter"), ())
    found = [value for value in albums if value["type"] in kinds]
    return page(sorted(found, key=lambda value: (value["releaseDate"], value["id"]), reverse=True), query)


def failure(status, message):
    return status, {}, {"status": status, "subStatus": 2001 if status == 404 else 1002, "userMessage": message}


class World:
    def __init__(self, sink=None):
        self.log = []
        self.lock = threading.Lock()
        # Where each request and its status is traced when the mock runs alone.
        self.sink = sink
        # The collection the writes change; every request to the API holds it.
        self.state = threading.RLock()
        self.writes = 0
        self.favorites = {kind: list(entries) for kind, entries in FAVORITES.items()}
        self.folders = {key: dict(folder) for key, folder in COLLECTION_FOLDERS.items()}
        self.tree = {key: [dict(entry) for entry in entries] for key, entries in COLLECTION_TREE.items()}
        self.modified = COLLECTION_MODIFIED
        self.mixes = [dict(mix) for mix in SAVED_MIXES]
        prefixes = os.environ.get("CHILPA_TIDAL_MOCK_LIMITED", "")
        self.limited = ["/" + prefix.strip().lstrip("/") for prefix in prefixes.split(",") if prefix.strip()]

    def record(self, entry):
        with self.lock:
            self.log.append(entry)

    def snapshot(self):
        with self.lock:
            return list(self.log)

    def trace(self, entry, status):
        if self.sink is None:
            return
        line = json.dumps({"method": entry["method"], "host": entry["host"], "path": entry["path"],
                           "query": entry["query"], "status": status}, ensure_ascii=False)
        with self.lock:
            self.sink.write(line + "\n")
            self.sink.flush()

    def tick(self):
        """When the next write happens."""
        self.writes += 1
        return WRITES_START + timedelta(minutes=self.writes)

    def answer(self, method, host, path, query, form):
        """Status, extra headers and a body (bytes, or a value sent as JSON)."""
        if any(path.startswith(prefix) or f"/{host}{path}".startswith(prefix) for prefix in self.limited):
            return 429, {"Retry-After": "2"}, {"status": 429, "subStatus": 1002, "userMessage": "Too many requests"}
        if host == CDN:
            if path.startswith(SEGMENT_PATH):
                number = path[len(SEGMENT_PATH):].removesuffix(".mp4")
                if number == "0":
                    return 200, {"Content-Type": "audio/mp4"}, INIT
                if number.isdigit() and 1 <= int(number) <= len(SEGMENTS):
                    return 200, {"Content-Type": "audio/mp4"}, SEGMENTS[int(number) - 1][0]
            return 404, {}, b""
        if host == "sp-pr-fa.audio.tidal.com":
            return 200, {"Content-Type": "audio/mp4"}, b"\x00" * 64
        if host == "auth.tidal.com" and path == "/v1/oauth2/token":
            if form.get("grant_type") == "refresh_token":
                return 200, {}, {"access_token": "t2", "refresh_token": "r2", "expires_in": 3600, "token_type": "Bearer",
                                 "user": {"userId": USER, "countryCode": "US", "username": "Tester"}}
            return 400, {}, {"error": "invalid_grant"}
        if host == "ec.tidal.com" and path == "/api/event-batch":
            ident = form.get("SendMessageBatchRequestEntry.1.Id", "")
            body = ('<?xml version="1.0"?><SendMessageBatchResponse xmlns="http://queue.amazonaws.com/doc/2012-11-05/">'
                    f'<SendMessageBatchResult><SendMessageBatchResultEntry><Id>{ident}</Id><MessageId>m-1</MessageId>'
                    '</SendMessageBatchResultEntry></SendMessageBatchResult></SendMessageBatchResponse>')
            return 200, {"Content-Type": "text/xml"}, body.encode()
        if host != "api.tidal.com":
            return 404, {}, {"status": 404}
        with self.state:
            if method != "GET":
                return self.write(method, path, query, form)
            if path.startswith("/v1/"):
                return self.v1(path[4:], query)
            if path.startswith("/v2/"):
                return self.v2(path[4:], query)
        return 404, {}, {"status": 404}

    def write(self, method, path, query, form):
        if path == "/v2/my-collection/playlists/folders/create-playlist":
            return 200, {}, {"trn": f"trn:playlist:{PLAYLIST_NEW}", "itemType": "PLAYLIST",
                             "data": {"uuid": PLAYLIST_NEW, "title": query.get("name"), "creator": {"id": USER}}}
        if method == "PUT" and path == "/v2/my-collection/playlists/folders/remove":
            return self.remove_folders(query)
        if path.startswith("/v2/my-collection/playlists/folders/"):
            return 200, {}, {}
        if method == "PUT" and path in ("/v2/favorites/mixes/add", "/v2/favorites/mixes/remove"):
            return self.save_mixes(path.endswith("/add"), query)
        if re.fullmatch(r"/v2/playlists/[\w-]+/set-(public|private)", path):
            return 200, {}, b""
        favorites = f"/v1/users/{USER}/favorites/"
        if path.startswith(favorites):
            self.favorite(method, path[len(favorites):].split("/"), form)
            return 200, {"ETag": '"etag-after-write"'}, b""
        if path.startswith("/v1/playlists/"):
            return 200, {"ETag": '"etag-after-write"'}, b""
        return 404, {}, {"status": 404}

    def place(self, key):
        """The folder ("root" or an id) holding the playlist or folder `key`, or None."""
        return next((folder for folder, entries in self.tree.items() if any(entry["id"] == key for entry in entries)), None)

    def favorite(self, method, parts, form):
        """A v1 favorite write: POST <kind> saves the ids its form names, newest first, and DELETE
        <kind>/<id> removes one. Saving or removing a playlist adds it to, or takes it from, the
        collection's folders too, unless it is the account's own. An id the mock does not know, or
        one already in that state, changes nothing; the answer is the same."""
        kind = parts[0]
        if kind not in self.favorites:
            return
        if method == "POST" and len(parts) == 1:
            field = "uuids" if kind == "playlists" else kind[:-1] + "Ids"
            for key in [key.strip() for key in form.get(field, "").split(",") if key.strip()]:
                item = favorite_item(kind, key)
                if item is None or any(item_id(entry["item"]) == key for entry in self.favorites[kind]):
                    continue
                moment = v1_time(self.tick())
                self.favorites[kind].insert(0, {"created": moment, "item": item})
                if kind == "playlists" and self.place(key) is None:
                    self.tree["root"].append({"kind": "PLAYLIST", "id": key, "addedAt": moment})
                    self.modified = moment
        elif method == "DELETE" and len(parts) == 2:
            key = parts[1]
            kept = [entry for entry in self.favorites[kind] if item_id(entry["item"]) != key]
            if len(kept) == len(self.favorites[kind]):
                return
            self.favorites[kind] = kept
            moment = v1_time(self.tick())
            folder = self.place(key) if kind == "playlists" else None
            if folder is not None and PLAYLISTS[key]["creator"].get("id") != USER:
                self.tree[folder] = [entry for entry in self.tree[folder] if entry["id"] != key]
                if folder in self.folders:
                    self.folders[folder]["lastModifiedAt"] = moment
                self.modified = moment

    def remove_folders(self, query):
        """PUT my-collection/playlists/folders/remove?trns=trn:folder:<id>[,...]. An unknown folder
        answers 404, as Tidal does for one already gone. A folder that still holds anything answers
        400, the refusal the plugin explains as "Move or delete the playlists in this folder first"."""
        keys = []
        for name in [name.strip() for name in query.get("trns", "").split(",") if name.strip()]:
            if not name.startswith("trn:folder:"):
                return failure(400, "Only folders can be removed here")
            key = name[len("trn:folder:"):]
            if key not in self.folders:
                return failure(404, "Folder not found")
            if self.tree.get(key):
                return failure(400, "Folder is not empty")
            if key not in keys:
                keys.append(key)
        if not keys:
            return failure(400, "No folder to remove")
        moment = v1_time(self.tick())
        for key in keys:
            parent = self.folders.pop(key)["parent"]
            self.tree.pop(key, None)
            self.tree[parent] = [entry for entry in self.tree[parent] if entry["id"] != key]
            if parent in self.folders:
                self.folders[parent]["lastModifiedAt"] = moment
        self.modified = moment
        return 200, {}, {}

    def save_mixes(self, add, query):
        """PUT favorites/mixes/add|remove?mixIds=<id>[,...]&onArtifactNotFound=FAIL. Saving puts the
        mix first (saving it again moves it there); with FAIL, an id not in MIXES answers 404.
        Removing a mix that is not saved changes nothing."""
        keys = [key.strip() for key in query.get("mixIds", "").split(",") if key.strip()]
        if not keys:
            return failure(400, "No mix named")
        if not add:
            self.mixes = [mix for mix in self.mixes if mix["id"] not in keys]
            return 200, {}, b""
        if query.get("onArtifactNotFound", "FAIL") == "FAIL" and any(key not in MIXES for key in keys):
            return failure(404, "Mix not found")
        for key in keys:
            if key in MIXES:
                moment = self.tick()
                self.mixes = [mix for mix in self.mixes if mix["id"] != key] + [saved_mix(key, moment)]
        return 200, {}, b""

    def folder_item(self, entry, parent):
        """One entry of a folder listing: a folder, or a playlist with the playlist in "data"."""
        key = entry["id"]
        if entry["kind"] == "FOLDER":
            folder = self.folders[key]
            return {"trn": f"trn:folder:{key}", "itemType": "FOLDER", "addedAt": entry["addedAt"],
                    "lastModifiedAt": folder["lastModifiedAt"], "name": folder["name"], "parent": parent,
                    "data": {"trn": f"trn:folder:{key}", "itemType": "FOLDER", "id": key, "name": folder["name"],
                             "createdAt": folder["createdAt"], "lastModifiedAt": folder["lastModifiedAt"],
                             "totalNumberOfItems": len(self.tree.get(key, []))}}
        playlist = PLAYLISTS[key]
        return {"trn": f"trn:playlist:{key}", "itemType": "PLAYLIST", "addedAt": entry["addedAt"],
                "lastModifiedAt": playlist.get("lastUpdated") or entry["addedAt"], "name": playlist["title"],
                "parent": parent, "data": dict(playlist, itemType="PLAYLIST")}

    def folder_page(self, query):
        """GET my-collection/playlists/folders?folderId=root|<id>&limit&offset&order=NAME|DATE
        [&orderDirection]: folders first, then playlists, each in that order, paged by offset. The
        page's lastModifiedAt is the collection's for root (it moves with every change in the tree),
        the folder's own otherwise. An unknown folder answers 404."""
        folder = query.get("folderId") or "root"
        if folder != "root" and folder not in self.folders:
            return failure(404, "Folder not found")
        parent = None if folder == "root" else {"trn": f"trn:folder:{folder}", "id": folder, "name": self.folders[folder]["name"]}
        entries = [self.folder_item(entry, parent) for entry in self.tree.get(folder, [])]
        by_date = query.get("order") == "DATE"
        descending = query.get("orderDirection", "ASC").upper() == "DESC"
        ranked = []
        for kind in ("FOLDER", "PLAYLIST"):
            group = [entry for entry in entries if entry["itemType"] == kind]
            ranked += sorted(group, key=lambda entry: (entry["addedAt"] if by_date else entry["name"].casefold(), entry["trn"]),
                             reverse=descending)
        value = page(ranked, query)
        value["lastModifiedAt"] = self.modified if folder == "root" else self.folders[folder]["lastModifiedAt"]
        return 200, {}, value

    def mixes_page(self, query):
        """GET favorites/mixes?limit&order=DATE&orderDirection=DESC[&cursor]: {"items", "cursor"}, newest
        first unless orderDirection=ASC, at most MIXES_SERVER_PAGE per page. "cursor" is null on the
        last page; a cursor this mock did not give answers 400."""
        try:
            size = max(1, min(int(query.get("limit", MIXES_SERVER_PAGE)), MIXES_SERVER_PAGE))
        except ValueError:
            return failure(400, "Invalid limit")
        cursor = query.get("cursor") or ""
        if cursor and not re.fullmatch(r"mixes-\d+", cursor):
            return failure(400, "Invalid cursor")
        start = int(cursor[len("mixes-"):]) if cursor else 0
        newest = query.get("orderDirection", "DESC").upper() != "ASC"
        entries = sorted(self.mixes, key=lambda mix: (mix["dateAdded"], mix["id"]), reverse=newest)
        items = entries[start:start + size]
        after = start + len(items)
        return 200, {}, {"items": items, "cursor": f"mixes-{after}" if after < len(entries) else None}

    def favorites_page(self, kind, query):
        """GET users/<user>/favorites/<kind>?limit&offset[&order=DATE|NAME&orderDirection]: DATE by
        when each was saved, NAME by title or name; without order, newest first."""
        entries = list(self.favorites.get(kind, []))
        descending = query.get("orderDirection", "ASC").upper() == "DESC"
        if query.get("order") == "DATE":
            entries.sort(key=lambda entry: (entry["created"], item_id(entry["item"])), reverse=descending)
        elif query.get("order") == "NAME":
            entries.sort(key=lambda entry: (str(entry["item"].get("title") or entry["item"].get("name") or "").casefold(),
                                            item_id(entry["item"])), reverse=descending)
        return page(entries, query)

    def membership(self):
        """GET users/<user>/favorites/ids: the id of every favorite by kind, as strings."""
        kinds = {"ALBUM": "albums", "ARTIST": "artists", "TRACK": "tracks", "PLAYLIST": "playlists"}
        value = {field: [item_id(entry["item"]) for entry in self.favorites[kind]] for field, kind in kinds.items()}
        value["VIDEO"] = []
        return value

    def v2(self, path, query):
        if path == "home/feed/static":
            return 200, {}, HOME_SECOND if query.get("cursor") == "c2" else HOME_FIRST
        if path.startswith("home/pages/"):
            return 200, {}, {"title": "View all", "items": [{"type": "ALBUM", "data": ALBUMS[10]}, {"type": "ALBUM", "data": ALBUMS[11]}]}
        if path == "my-collection/playlists/folders":
            return self.folder_page(query)
        if path == "favorites/mixes":
            return self.mixes_page(query)
        return 404, {}, {"status": 404}

    def v1(self, path, query):
        parts = path.split("/")
        if path == "sessions":
            return 200, {}, {"sessionId": "s", "userId": USER, "countryCode": "US", "channelId": 1}
        if path == "genres":
            return 200, {}, [{"name": "Rock", "path": "rock", "hasAlbums": True}, {"name": "Jazz", "path": "jazz"}]
        if len(parts) == 3 and parts[0] == "genres" and parts[2] in {"albums", "playlists"}:
            items = [ALBUMS[10], ALBUMS[11]] if parts[2] == "albums" else [PLAYLISTS[PLAYLIST_EDITORIAL]]
            return 200, {}, page(items if parts[1] == "rock" else items[:1], query)
        if path in PAGES:
            return 200, {}, PAGES[path]
        if path.startswith("pages/") and path.endswith(("_jazz", "_blues", "acoustic", "party")):
            return 200, {}, document("Linked", module("ALBUM_LIST", "Linked albums", [ALBUMS[11]]))
        if path == "pages/album":
            value = album_page(int(query.get("albumId", "0")))
            return (200, {}, value) if value else (404, {}, {"status": 404})
        if path == "pages/artist":
            if query.get("artistId") != "20":
                return 404, {}, {"status": 404}
            return 200, {}, {"rows": [{"modules": [{"type": "ARTIST_HEADER", "artist": ARTISTS[20]}]},
                                      {"modules": [module("ARTIST_LIST", "Influencers", [ARTISTS[22], ARTISTS[23]])]},
                                      {"modules": [module("ARTIST_LIST", "Fans also like", [ARTISTS[21]])]},
                                      {"modules": [module("ALBUM_LIST", "Influences albums", [ALBUMS[10]])]}]}
        if path == "pages/mix":
            key = query.get("mixId")
            if key not in MIXES:
                return 200, {}, {"rows": []}
            return 200, {}, {"rows": [{"modules": [{"type": "MIX_HEADER", "mix": MIXES[key]}]}]}
        if parts[0] == "mixes" and len(parts) == 3 and parts[2] == "items":
            return 200, {}, page([{"type": "track", "item": TRACKS[100]}, {"type": "track", "item": TRACKS[111]}], query, 100)
        if path == "search":
            text = query.get("query", "")
            found = [TRACKS[100], TRACKS[102]] if "sine" in text.lower() or "song" in text.lower() else []
            limit = int(query.get("limit", 20))
            return 200, {}, {"albums": {"items": [ALBUMS[10]][:limit], "totalNumberOfItems": 7},
                             "artists": {"items": [ARTISTS[20]][:limit], "totalNumberOfItems": 1},
                             "tracks": {"items": found[:limit]},
                             "playlists": {"items": [PLAYLISTS[PLAYLIST_EDITORIAL]], "totalNumberOfItems": 1},
                             "videos": {"items": []}, "topHit": {"type": "ARTISTS", "value": ARTISTS[20]}}
        if path == "search/albums":
            return 200, {}, page([ALBUMS[10], ALBUMS[12], dict(ALBUMS[11], copyright="℗ indie records")], query)
        if parts[0] == "users" and len(parts) == 4 and parts[1] == str(USER) and parts[2] == "favorites":
            if parts[3] == "ids":
                return 200, {}, self.membership()
            return 200, {}, self.favorites_page(parts[3], query)
        if parts[0] == "tracks" and len(parts) >= 2 and parts[1].isdigit():
            return self.track(int(parts[1]), parts[2:], query)
        if parts[0] == "albums" and len(parts) >= 2 and parts[1].isdigit():
            return self.album(int(parts[1]), parts[2:], query)
        if parts[0] == "artists" and len(parts) >= 2 and parts[1].isdigit():
            return self.artist(int(parts[1]), parts[2:], query)
        if parts[0] == "playlists" and len(parts) >= 2:
            key = parts[1]
            if key == PLAYLIST_NEW and len(parts) == 2:
                return 200, {"ETag": '"etag-new"'}, {"uuid": PLAYLIST_NEW, "title": "New", "creator": {"id": USER}, "type": "USER"}
            if key not in PLAYLISTS:
                return 404, {}, {"status": 404}
            if len(parts) == 2:
                return 200, {"ETag": '"etag-1"'}, PLAYLISTS[key]
            if parts[2:] == ["items"]:
                return 200, {"ETag": '"etag-1"'}, page(playlist_items(key), query)
        return 404, {}, {"status": 404, "subStatus": 2001, "userMessage": "Not found"}

    def track(self, key, rest, query):
        if key not in TRACKS:
            return 404, {}, {"status": 404}
        if not rest:
            return 200, {}, TRACKS[key]
        if rest == ["lyrics"]:
            if key != 100:
                return 404, {}, {"status": 404, "subStatus": 2001}
            return 200, {}, {"trackId": 100, "lyricsProvider": "Fixture", "lyrics": "Line one\nLine two",
                             "subtitles": "[00:00.10] Line one\n[00:00.40] Line two", "isRightToLeft": False}
        if rest == ["radio"]:
            return 200, {}, page([TRACKS[102], TRACKS[103]], query, 100)
        if rest == ["playbackinfopostpaywall"]:
            if key == 100:
                return 200, {}, {"trackId": 100, "assetPresentation": "FULL", "audioMode": "STEREO", "audioQuality": "LOSSLESS",
                                 "manifestMimeType": "application/dash+xml", "manifestHash": "h", "manifest": dash_manifest(),
                                 "albumReplayGain": -7.0, "albumPeakAmplitude": 1.0, "trackReplayGain": -6.5,
                                 "trackPeakAmplitude": 0.95, "bitDepth": 16, "sampleRate": 44100}
            manifest = {"mimeType": "audio/mp4", "codecs": "mp4a.40.2", "encryptionType": "NONE",
                        "urls": ["https://sp-pr-fa.audio.tidal.com/mediatracks/aac/101.m4a?token=x"]}
            return 200, {}, {"trackId": key, "assetPresentation": "FULL", "audioMode": "STEREO", "audioQuality": "HIGH",
                             "manifestMimeType": "application/vnd.tidal.bts", "manifest": base64.b64encode(json.dumps(manifest).encode()).decode(),
                             "bitDepth": None, "sampleRate": 44100}
        return 404, {}, {"status": 404}

    def album(self, key, rest, query):
        value = album(key)
        if value is None:
            return 404, {}, {"status": 404, "subStatus": 2001}
        if not rest:
            return 200, {}, value
        if rest == ["tracks"]:
            tracks = [TRACKS[track] for track in ALBUM_TRACKS.get(key, [])]
            if key == 10:
                tracks = [{k: v for k, v in track.items() if k != "album"} if track["id"] == 103 else track for track in tracks]
            return 200, {}, page(tracks, query, 100)
        if rest == ["review"]:
            if key != 10:
                return 404, {}, {"status": 404}
            return 200, {}, {"source": "TiVo", "text": 'A <i>fine</i> record by [wimpLink artistId="20"]Main Artist[/wimpLink].'}
        if rest == ["similar"]:
            return (200, {}, page([ALBUMS[11]], query)) if key == 10 else (404, {}, {"status": 404})
        if rest == ["items", "credits"]:
            if key == 13:
                return 404, {}, {"status": 404}
            return 200, {}, page(credits_items(key), query, 100)
        return 404, {}, {"status": 404}

    def artist(self, key, rest, query):
        if key not in ARTISTS:
            return 404, {}, {"status": 404}
        if not rest:
            return 200, {}, ARTISTS[key]
        if key in FAVORITE_ARTISTS and rest in (["albums"], ["toptracks"]):
            return 200, {}, favorite_artist_listing(key, rest[0], query)
        if rest == ["bio"]:
            if key != 20:
                return 404, {}, {"status": 404}
            return 200, {}, {"source": "TiVo", "lastUpdated": "2023-01-02T03:04:05.000+0000",
                             "text": 'Formed with [wimpLink artistId="21"]Second[/wimpLink] in <b>2001</b>.\n'
                                     'See <a href="https://tidal.com/browse/album/10">the album</a> &amp; '
                                     '<a href="https://tidal.com/browse/track/100">a song</a> or <a href="javascript:x">this</a>.'}
        if rest == ["links"]:
            if key != 20:
                return 404, {}, {"status": 404}
            return 200, {}, {"items": [{"url": "https://example.org/main", "siteName": "Homepage"}, {"url": "https://example.org/wiki"}, {"siteName": "no url"}]}
        if rest == ["toptracks"]:
            return 200, {}, page([TRACKS[100], TRACKS[102]] if key == 20 else [TRACKS[103]], query)
        if rest == ["albums"]:
            groups = {None: [ALBUMS[10], ALBUMS[11]] + [generated_album(600 + index) for index in range(38)],
                      "EPSANDSINGLES": [ALBUMS[11]], "COMPILATIONS": [ALBUMS[12]]}
            items = groups.get(query.get("filter"), [])
            if key != 20:
                items = [ALBUMS[12]] if query.get("filter") is None else []
            if query.get("order") == "DATE":
                items = sorted(items, key=lambda entry: entry.get("releaseDate") or "", reverse=True)
            return 200, {}, page(items, query)
        if rest == ["similar"]:
            return 200, {}, page([ARTISTS[21], ARTISTS[22]], query)
        if rest == ["mix"]:
            return 200, {}, {"id": f"artmix{key}"}
        if rest == ["radio"]:
            return 200, {}, page([TRACKS[100], TRACKS[103]], query, 100)
        return 404, {}, {"status": 404}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def handle_any(self):
        parsed = urlsplit(self.path)
        segments = parsed.path.lstrip("/").split("/", 1)
        host = segments[0]
        path = "/" + (segments[1] if len(segments) > 1 else "")
        query = dict(parse_qsl(parsed.query, keep_blank_values=True))
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else b""
        form = dict(parse_qsl(body.decode("utf-8", "replace"), keep_blank_values=True)) if body else {}
        entry = {"method": self.command, "host": host, "path": unquote(path), "query": sorted(parse_qsl(parsed.query, keep_blank_values=True)),
                 "form": sorted(form.items()), "if_none_match": self.headers.get("If-None-Match"),
                 "authorization": self.headers.get("Authorization")}
        self.server.world.record(entry)
        status, headers, value = self.server.world.answer(self.command, host, unquote(path), query, form)
        self.server.world.trace(entry, status)
        data = value if isinstance(value, bytes) else json.dumps(value).encode()
        self.send_response(status)
        if not isinstance(value, bytes):
            self.send_header("Content-Type", "application/json")
        for name, header in headers.items():
            self.send_header(name, header)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)

    do_GET = do_POST = do_PUT = do_DELETE = do_HEAD = handle_any


def serve(port=0, sink=None):
    """A started mock on 127.0.0.1:`port` (0: a free one): (server, world, base URL). Stop it
    with server.shutdown(). `sink`, a text file, receives each request and its status."""
    world = World(sink)
    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    server.daemon_threads = True
    server.world = world
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, world, f"http://127.0.0.1:{server.server_port}"


SEGMENT_FRAMES = [frames for _, frames in SEGMENTS]


def main():
    parser = argparse.ArgumentParser(description="Serve the fake Tidal until stopped. The first line on stdout is "
                                                 "its base address, the value for CHILPA_TIDAL_MOCK.")
    parser.add_argument("--port", type=int, default=int(os.environ.get("CHILPA_TIDAL_MOCK_PORT") or 0),
                        help="port on 127.0.0.1 (default: CHILPA_TIDAL_MOCK_PORT, else a free one)")
    parser.add_argument("--log", type=pathlib.Path, help="append each request and its status to this file, one JSON line each")
    args = parser.parse_args()
    sink = args.log.open("a", encoding="utf-8") if args.log else None
    server, _, base = serve(args.port, sink)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    print(base, flush=True)
    try:
        while True:
            signal.pause()
    except (KeyboardInterrupt, SystemExit):
        pass
    finally:
        server.shutdown()
        server.server_close()
        if sink:
            sink.close()


if __name__ == "__main__":
    main()
