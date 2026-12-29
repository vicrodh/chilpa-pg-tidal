//! The works of a classical album, read from its track titles.
//!
//! The provider has no field for a work or a movement: the title carries both,
//! as releases print them ("Symphony No. 5 in C minor, Op. 67: I. Allegro").
//! Chilpa groups the rows that share a `work` under a header, and those that
//! share a `section` under a second one, so here a title becomes those fields
//! and what is left of it.
//!
//! Only runs of two tracks or more change. A single movement on a compilation
//! keeps its whole title, which is the only place that names its work.

use crate::json::{at, list_at, text};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::LazyLock;

const NUMERAL: &str = r"(?:XL[IVX]{0,4}|[IVX]{1,6})[a-h]?";
const COUNT: &str = r"(?i:one|two|three|four|five|six|seven|eight|nine|ten)";
const SECTION: &str = r"(?i:act|akt|acte|atto|acto|aufzug|scene|szene|scène|scena|escena|tableau|bild|part|pt|teil|partie|parte|abteilung)";
const ORDINAL: &str = r"(?i:first|second|third|fourth|fifth|erste[rs]?|zweite[rs]?|dritte[rs]?|vierte[rs]?|fünfte[rs]?)";
const PART: &str = r"(?i:no|nr|nº|n°|num|number|movement|satz|variation|variatio|var)";

/// "Act I", "Scene 2", "Pt. 1", "Part Two", "Erster Aufzug", "1. Teil".
static SECTION_MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(
    r"^(?:{SECTION}\.?\s*(?:{NUMERAL}|\d{{1,3}}|{COUNT})\b|{ORDINAL}\s+{SECTION}\b|\d{{1,2}}\.\s*{SECTION}\b)")).unwrap());
/// "I. ", "IVa. ", "12. ", "3) ", "No. 2", "Variation 5".
static PART_MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(
    r"^(?:(?:{NUMERAL}|\d{{1,3}})(?:[.):]|\s[-–—])|{PART}\.?\s*(?:{NUMERAL}|\d{{1,3}}[a-z]?|{COUNT})\b)")).unwrap());
static ROMAN_MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"^{NUMERAL}[.)]\s")).unwrap());
/// What may stand between a section and what follows it.
static AFTER_SECTION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(?:[:,./]|[-–—]\s)\s*").unwrap());
static CATALOGUE: LazyLock<Regex> = LazyLock::new(|| Regex::new(
    r"\b(?:(?i:op|opus|bwv|kv|hob|rv|hwv|wwv|buxwv|twv|woo|sz|jlb|wq|fwv|swv|mwv|wab|zwv|trv|bb)\.?\s?|[KDSLHBZPT]\.\s?)(?:\d|[IVX]+[a-z]?:)").unwrap());
static KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(
    r"(?i)\bin [a-h](?:[- ]?(?:flat|sharp|moll|dur))?(?:[- ](?:major|minor|dur|moll))?\b").unwrap());
static KEY_NAMED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b(?:major|minor|dur|moll)\b").unwrap());

/// Letters and digits only, in lower case and without the accents of the composers' names.
fn tokens(name: &str) -> Vec<String> {
    let mut plain = String::with_capacity(name.len());
    for letter in name.chars().flat_map(char::to_lowercase) {
        match letter {
            'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'ą' => plain.push('a'),
            'é' | 'è' | 'ê' | 'ë' | 'ě' | 'ę' => plain.push('e'),
            'í' | 'ì' | 'î' | 'ï' => plain.push('i'),
            'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' | 'ő' => plain.push('o'),
            'ú' | 'ù' | 'û' | 'ü' | 'ů' | 'ű' => plain.push('u'),
            'ç' | 'ć' | 'č' => plain.push('c'),
            'ñ' | 'ń' | 'ň' => plain.push('n'),
            'ř' => plain.push('r'),
            'š' | 'ś' => plain.push('s'),
            'ž' | 'ż' | 'ź' => plain.push('z'),
            'ý' => plain.push('y'),
            'ł' => plain.push('l'),
            other if other.is_alphanumeric() => plain.push(other),
            _ => plain.push(' '),
        }
    }
    plain.split_whitespace().map(str::to_string).collect()
}

/// The composers of the classical tradition, one list of tokens per name or alias.
static KNOWN: LazyLock<BTreeSet<Vec<String>>> = LazyLock::new(|| {
    include_str!("../data/classical-composers.txt").lines().filter(|line| !line.starts_with('#'))
        .flat_map(|line| line.split('|')).map(tokens).filter(|name| !name.is_empty()).collect()
});

/// Whether `short` abbreviates `full`: the same surname, and its other words
/// are words or initials of the name, in order ("J.S. Bach").
fn abbreviates(short: &[String], full: &[String]) -> bool {
    let (Some((surname, given)), Some((full_surname, full_given))) = (short.split_last(), full.split_last()) else { return false };
    let mut rest = full_given.iter();
    surname == full_surname && given.iter().all(|word| rest.any(|name| name == word || (word.len() == 1 && name.starts_with(word.as_str()))))
}

fn is_known(name: &str) -> bool {
    let name = tokens(name);
    KNOWN.contains(&name) || (name.len() > 1 && KNOWN.iter().any(|known| known.len() > 1 && abbreviates(&name, known)))
}

/// A title without the composer some releases print first ("Wagner: Das
/// Rheingold: Prelude"), and whether that name is a classical composer's.
fn without_composer<'a>(title: &'a str, composers: &[String]) -> (&'a str, bool) {
    let cut = [": ", " - ", " – "].iter().filter_map(|separator| title.find(separator).map(|place| (place, separator.len()))).min();
    let Some((place, width)) = cut else { return (title, false) };
    let (name, rest) = (tokens(&title[..place]), title[place + width..].trim());
    if name.is_empty() || rest.is_empty() {
        return (title, false);
    }
    let known = is_known(&title[..place]);
    let named = known || composers.iter().any(|composer| abbreviates(&name, &tokens(composer)))
        || KNOWN.iter().any(|composer| composer.len() > 1 && abbreviates(&name, composer));
    if named { (rest, known) } else { (title, false) }
}

fn names_a_work(text: &str) -> bool {
    text.chars().filter(|letter| letter.is_alphabetic()).count() >= 3
}

fn trim_work(text: &str) -> &str {
    text.trim().trim_end_matches([',', ';', ':']).trim()
}

/// Where a title stops naming its work and starts naming a part of it.
fn split_at_part(title: &str) -> Option<(&str, &str)> {
    let mut places: Vec<(usize, usize, bool)> = Vec::new();
    for (separator, comma) in [(": ", false), (" - ", false), (" – ", false), (" — ", false), (", ", true), (" / ", true)] {
        places.extend(title.match_indices(separator).map(|(place, _)| (place, separator.len(), comma)));
    }
    places.sort_unstable();
    places.into_iter().find_map(|(place, width, comma)| {
        let part = title[place + width..].trim_start();
        // After a comma or a slash ", No. 2" is still the work: "Op. 27, No. 2".
        let opens = SECTION_MARK.is_match(part) || if comma { ROMAN_MARK.is_match(part) } else { PART_MARK.is_match(part) };
        let work = trim_work(&title[..place]);
        (opens && names_a_work(work)).then_some((work, part))
    })
}

/// The sections a part opens with ("Act I, Scene 2"), and the movement left.
fn split_sections(part: &str) -> (String, &str) {
    let (mut sections, mut rest): (Vec<&str>, &str) = (Vec::new(), part.trim());
    while let Some(mark) = SECTION_MARK.find(rest) {
        let Some(gap) = AFTER_SECTION.find(&rest[mark.end()..]) else { break };
        let next = &rest[mark.end() + gap.end()..];
        if next.is_empty() {
            break;
        }
        sections.push(mark.as_str());
        rest = next;
    }
    (sections.join(", "), rest)
}

/// Whether a work's title alone says it is classical: a catalogue number or a key.
fn reads_classical(work: &str) -> bool {
    CATALOGUE.is_match(work) || (KEY.is_match(work) && KEY_NAMED.is_match(work))
}

struct Row {
    disc: i64,
    title: String,
    composers: Vec<String>,
    /// The title opens with a classical composer's name.
    printed: bool,
    work: String,
    part: String,
}

fn after_work<'a>(title: &'a str, work: &str) -> Option<&'a str> {
    let rest = title.strip_prefix(work)?.trim_start();
    let part = rest.strip_prefix([':', ',', '-', '–', '—'])?.trim();
    (!part.is_empty()).then_some(part)
}

fn first_colon(title: &str) -> Option<(&str, &str)> {
    let (work, part) = title.split_once(": ")?;
    let (work, part) = (trim_work(work), part.trim());
    (names_a_work(work) && !part.is_empty()).then_some((work, part))
}

fn read_rows(tracks: &[Value]) -> Vec<Row> {
    let mut rows: Vec<Row> = tracks.iter().map(|track| {
        let composers: Vec<String> = list_at(track, "composers").iter().filter_map(Value::as_str).map(str::to_string).collect();
        let whole = text(at(track, "title"));
        let (title, printed) = without_composer(whole.trim(), &composers);
        let (work, part) = split_at_part(title).map(|(work, part)| (work.to_string(), part.to_string())).unwrap_or_default();
        Row { disc: at(track, "disc_number").as_i64().unwrap_or(1).max(1), title: title.to_string(), composers, printed, work, part }
    }).collect();
    // A part without a number belongs to the work beside it when it opens with its name.
    let count = rows.len();
    let beside: Vec<(usize, usize)> = (1..count).map(|index| (index, index - 1)).chain((1..count).rev().map(|index| (index - 1, index))).collect();
    for (index, next) in beside {
        if rows[index].work.is_empty() && !rows[next].work.is_empty() && rows[index].disc == rows[next].disc {
            let work = rows[next].work.clone();
            if let Some(part) = after_work(&rows[index].title, &work).map(str::to_string) {
                (rows[index].work, rows[index].part) = (work, part);
            }
        }
    }
    // Neighbours that share what stands before their first colon share a work.
    let shared: Vec<Option<(String, String)>> = rows.iter()
        .map(|row| first_colon(&row.title).filter(|_| row.work.is_empty()).map(|(work, part)| (work.to_string(), part.to_string()))).collect();
    for index in 0..count {
        let Some((work, part)) = &shared[index] else { continue };
        let same = |other: usize| rows[other].disc == rows[index].disc && shared[other].as_ref().is_some_and(|(name, _)| name == work);
        if (index > 0 && same(index - 1)) || (index + 1 < count && same(index + 1)) {
            (rows[index].work, rows[index].part) = (work.clone(), part.clone());
        }
    }
    rows
}

/// Whether the tracks that credit composers credit the same ones. The host
/// draws no header otherwise, and a shortened title would lose its work.
fn composers_agree(run: &[Row]) -> bool {
    let mut credited = run.iter().filter(|row| !row.composers.is_empty())
        .map(|row| row.composers.iter().map(|name| tokens(name)).collect::<BTreeSet<_>>());
    let Some(first) = credited.next() else { return true };
    credited.all(|names| names == first)
}

fn classical_genre(name: &str) -> bool {
    let name = name.to_lowercase();
    ["classical", "opera", "clásica", "klassik", "classique", "classica"].iter().any(|word| name.contains(word))
}

/// Gives the tracks of an opened album their `work` and `section`, and leaves
/// in `title` what those do not say. An album that is mostly works and has no
/// genre is named Classical, which is what makes Chilpa name its composers.
///
/// Every track carries both fields, empty when it has none: the host keeps the
/// last value of a field that stops coming.
pub fn apply(album: &mut Value, tracks: &mut [Value]) {
    let genres: Vec<&str> = list_at(album, "genres").iter().filter_map(Value::as_str).collect();
    let (no_genre, classical_album) = (genres.is_empty(), genres.iter().any(|name| classical_genre(name)));
    let rows = read_rows(tracks);
    let (mut start, mut grouped) = (0, 0);
    while start < rows.len() {
        let mut end = start + 1;
        while end < rows.len() && !rows[start].work.is_empty() && rows[end].work == rows[start].work && rows[end].disc == rows[start].disc {
            end += 1;
        }
        let run = &rows[start..end];
        let classical = || classical_album || reads_classical(&run[0].work)
            || run.iter().any(|row| row.printed || row.composers.iter().any(|name| is_known(name)));
        let kept = run.len() > 1 && composers_agree(run) && classical();
        for (track, row) in tracks[start..end].iter_mut().zip(run) {
            let (section, movement) = if kept { split_sections(&row.part) } else { Default::default() };
            track["work"] = json!(if kept { row.work.as_str() } else { "" });
            track["section"] = json!(section);
            if kept {
                track["title"] = json!(movement);
            }
        }
        if kept {
            grouped += run.len();
        }
        start = end;
    }
    if no_genre && grouped * 2 > tracks.len() {
        album["genre"] = json!("Classical");
        album["genres"] = json!(["Classical"]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(tracks: &[(&str, &[&str])]) -> (Value, Vec<Value>) {
        let mut card = json!({"ref": "album:1"});
        let mut rows: Vec<Value> = tracks.iter().map(|(title, composers)| json!({"title": title, "disc_number": 1, "composers": composers})).collect();
        apply(&mut card, &mut rows);
        (card, rows)
    }

    fn read(titles: &[&str]) -> Vec<(String, String, String)> {
        let tracks: Vec<(&str, &[&str])> = titles.iter().map(|title| (*title, &[][..])).collect();
        album(&tracks).1.iter().map(|row| (text(&row["work"]), text(&row["section"]), text(&row["title"]))).collect()
    }

    fn row(work: &str, section: &str, title: &str) -> (String, String, String) {
        (work.into(), section.into(), title.into())
    }

    #[test]
    fn movements_go_under_their_work() {
        assert_eq!(read(&["Clarinet Concerto in A Major, K. 622: I. Allegro", "Clarinet Concerto in A Major, K. 622: II. Adagio (Live)"]),
            [row("Clarinet Concerto in A Major, K. 622", "", "I. Allegro"), row("Clarinet Concerto in A Major, K. 622", "", "II. Adagio (Live)")]);
    }

    #[test]
    fn a_number_after_a_comma_stays_in_the_work() {
        assert_eq!(read(&["Piano Sonata, Op. 27, No. 2: I. Adagio", "Piano Sonata, Op. 27, No. 2: II. Allegretto"])[0],
            row("Piano Sonata, Op. 27, No. 2", "", "I. Adagio"));
    }

    #[test]
    fn acts_and_scenes_are_sections() {
        assert_eq!(read(&["Das Rheingold, WWV 86A, Scene 1: Vorspiel", "Das Rheingold, WWV 86A, Scene 2: Wotan, Gemahl, erwache!"]),
            [row("Das Rheingold, WWV 86A", "Scene 1", "Vorspiel"), row("Das Rheingold, WWV 86A", "Scene 2", "Wotan, Gemahl, erwache!")]);
        assert_eq!(read(&["Wagner: Das Rheingold, WWV 86A / Dritte Szene: Ihr", "Wagner: Das Rheingold, WWV 86A / Vierte Szene: Bin ich nun frei?"])[1],
            row("Das Rheingold, WWV 86A", "Vierte Szene", "Bin ich nun frei?"));
        let (_, rows) = album(&[("Tosca, Act I: Scene 2: No. 3, Aria", &["Giacomo Puccini"]), ("Tosca, Act II", &["Giacomo Puccini"])]);
        assert_eq!((&rows[0]["section"], &rows[0]["title"]), (&json!("Act I, Scene 2"), &json!("No. 3, Aria")));
        assert_eq!((&rows[1]["section"], &rows[1]["title"]), (&json!(""), &json!("Act II")), "a track never loses its whole title");
    }

    #[test]
    fn a_printed_composer_leaves_the_work() {
        assert_eq!(read(&["Beethoven: Piano Concerto No. 4 in G Major, Op. 58: I. Allegro", "J.S. Bach: Suite No. 1: I. Prélude", "J.S. Bach: Suite No. 1: II. Allemande"]),
            [row("", "", "Beethoven: Piano Concerto No. 4 in G Major, Op. 58: I. Allegro"), row("Suite No. 1", "", "I. Prélude"), row("Suite No. 1", "", "II. Allemande")]);
    }

    #[test]
    fn a_part_without_a_number_joins_its_neighbour() {
        let rows = read(&["Symphony No. 9 in D Minor, Op. 125: IV. Presto", "Symphony No. 9 in D Minor, Op. 125: An die Freude"]);
        assert_eq!(rows[1], row("Symphony No. 9 in D Minor, Op. 125", "", "An die Freude"));
        let rows = read(&["Das Rheingold, WWV 86A: Vorspiel", "Das Rheingold, WWV 86A: Weia! Waga!"]);
        assert_eq!(rows[0], row("Das Rheingold, WWV 86A", "", "Vorspiel"));
    }

    #[test]
    fn a_rock_suite_keeps_its_titles() {
        let titles: [(&str, &[&str]); 2] = [("2112: I. Overture", &["Geddy Lee", "Alex Lifeson"]), ("2112: II. The Temples of Syrinx", &["Geddy Lee", "Alex Lifeson"])];
        let (card, rows) = album(&titles);
        assert_eq!((&rows[0]["work"], &rows[0]["title"]), (&json!(""), &json!("2112: I. Overture")));
        assert!(card.get("genres").is_none());
        let shine = read(&["Shine On You Crazy Diamond, Pt. 1", "Shine On You Crazy Diamond, Pt. 2"]);
        assert_eq!(shine[0], row("", "", "Shine On You Crazy Diamond, Pt. 1"));
    }

    #[test]
    fn composers_that_differ_keep_the_titles() {
        let (_, rows) = album(&[("Requiem in D Minor, K. 626: I. Introitus", &["Mozart"]), ("Requiem in D Minor, K. 626: II. Kyrie", &["Mozart", "Süssmayr"])]);
        assert_eq!((&rows[0]["work"], &rows[0]["title"]), (&json!(""), &json!("Requiem in D Minor, K. 626: I. Introitus")));
    }

    #[test]
    fn a_work_stops_at_its_disc() {
        let mut rows = vec![json!({"title": "Suite, BWV 1: I. A", "disc_number": 1}), json!({"title": "Suite, BWV 1: II. B", "disc_number": 2})];
        apply(&mut json!({}), &mut rows);
        assert_eq!(rows[0]["title"], "Suite, BWV 1: I. A");
    }

    #[test]
    fn only_an_album_of_works_without_a_genre_is_named_classical() {
        let works: [(&str, &[&str]); 2] = [("Suite, BWV 1: I. A", &[]), ("Suite, BWV 1: II. B", &[])];
        assert_eq!(album(&works).0["genres"], json!(["Classical"]));
        let mut card = json!({"genres": ["Soundtrack"]});
        apply(&mut card, &mut works.map(|(title, _)| json!({"title": title})));
        assert_eq!(card["genres"], json!(["Soundtrack"]));
        let mixed: [(&str, &[&str]); 5] = [works[0], works[1], ("One", &[]), ("Two", &[]), ("Three", &[])];
        assert!(album(&mixed).0.get("genres").is_none());
    }

    #[test]
    #[ignore = "reads titles from CORPUS: {album: [[album title, track title], ...]}"]
    fn corpus() {
        let raw = std::fs::read_to_string(std::env::var("CORPUS").unwrap()).unwrap();
        let albums: Value = serde_json::from_str(&raw).unwrap();
        for (key, tracks) in albums.as_object().unwrap() {
            let mut rows: Vec<Value> = tracks.as_array().unwrap().iter().map(|track| json!({"title": track[1],
                "composers": std::env::var("COMPOSER").map(|name| vec![name]).unwrap_or_default()})).collect();
            apply(&mut json!({}), &mut rows);
            for (track, row) in tracks.as_array().unwrap().iter().zip(&rows) {
                println!("{}", json!([key, track[0], track[1], row["work"], row["section"], row["title"]]));
            }
        }
    }
}
