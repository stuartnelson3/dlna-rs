//! The `SearchCriteria` argument of the ContentDirectory `Search` action:
//! reads the text, and decides whether an entry matches. Pure functions,
//! with no knowledge of where the entries come from.
//!
//! The text comes from any device on the LAN (see docs/THREAT_MODEL.md).
//! Its length and its nesting have limits, and everything outside the
//! supported part of the grammar is an error, never a guess.

use unicode_normalization::UnicodeNormalization;

use crate::core::didl;
use crate::index::Entry;

/// What `GetSearchCapabilities` says.
pub const CAPABILITIES: &str = "dc:title,upnp:artist,upnp:album,upnp:class";

/// Room for about 20 words, each compared with three properties. It bounds
/// how much work one request can ask for.
const MAX_LEN: usize = 2048;

/// The most brackets inside each other. It bounds the recursion.
const MAX_DEPTH: usize = 8;

/// The text is too long, not valid, or uses something we do not support.
#[derive(Debug, PartialEq, Eq)]
pub struct Unsupported;

#[derive(Debug, PartialEq, Eq)]
pub enum Criteria {
    Everything,
    Any(Vec<Criteria>),
    All(Vec<Criteria>),
    Exists(Property, bool),
    /// The text is already folded, see `fold`.
    Equals(Property, String),
    Contains(Property, String),
    ClassDerivedFrom(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Property {
    Title,
    Artist,
    Album,
    Class,
}

pub fn parse(text: &str) -> Result<Criteria, Unsupported> {
    if text.len() > MAX_LEN {
        return Err(Unsupported);
    }
    if text.trim() == "*" {
        return Ok(Criteria::Everything);
    }
    let mut parser = Parser { rest: text };
    let criteria = parser.any(0)?;
    match parser.next()? {
        None => Ok(criteria),
        Some(_) => Err(Unsupported),
    }
}

impl Criteria {
    /// The entries that match: containers first, and both by title. The id
    /// decides between equal titles, so that a client which asks for one
    /// page after the other misses nothing.
    pub fn select(&self, mut entries: Vec<Entry>) -> Vec<Entry> {
        entries.retain(|entry| self.matches(&Values::of(entry)));
        entries.sort_by(|a, b| order(a).cmp(&order(b)));
        entries
    }

    fn matches(&self, values: &Values) -> bool {
        match self {
            Criteria::Everything => true,
            Criteria::Any(parts) => parts.iter().any(|part| part.matches(values)),
            Criteria::All(parts) => parts.iter().all(|part| part.matches(values)),
            Criteria::Exists(property, expected) => values.get(*property).is_some() == *expected,
            Criteria::Equals(property, text) => values.get(*property) == Some(text),
            Criteria::Contains(property, text) => values
                .get(*property)
                .is_some_and(|value| value.contains(text.as_str())),
            // `object.item` is a parent of `object.item.audioItem`, but not
            // of `object.itemList`.
            Criteria::ClassDerivedFrom(text) => values
                .class
                .strip_prefix(text.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.')),
        }
    }
}

fn order(entry: &Entry) -> (bool, &str, &str) {
    let (is_item, title) = match entry {
        Entry::Container(c) => (false, &c.title),
        Entry::Item(i) => (true, &i.title),
    };
    (is_item, title, entry.id().as_str())
}

/// The properties of one entry, folded once for all comparisons. They are
/// the ones that `didl` sends, so a client can see why an entry matches.
struct Values {
    title: String,
    artist: Option<String>,
    album: Option<String>,
    class: String,
}

impl Values {
    fn of(entry: &Entry) -> Values {
        let (title, artist, album) = match entry {
            Entry::Container(c) => (&c.title, &c.artist, &None),
            Entry::Item(i) => (&i.title, &i.artist, &i.album),
        };
        Values {
            title: fold(title),
            artist: artist.as_deref().map(fold),
            album: album.as_deref().map(fold),
            class: fold(didl::class(entry)),
        }
    }

    fn get(&self, property: Property) -> Option<&String> {
        match property {
            Property::Title => Some(&self.title),
            Property::Artist => self.artist.as_ref(),
            Property::Album => self.album.as_ref(),
            Property::Class => Some(&self.class),
        }
    }
}

/// Makes upper and lower case the same, and also the two ways to write a
/// letter with an accent. `to_lowercase` writes a Greek sigma as `ς` at the
/// end of a word and as `σ` elsewhere. Here they are the same, because a
/// client can search for a part of a word.
fn fold(text: &str) -> String {
    let lower = text.nfc().collect::<String>().to_lowercase();
    lower.replace('ς', "σ")
}

#[derive(Debug, PartialEq, Eq)]
enum Token<'a> {
    Open,
    Close,
    Word(&'a str),
    /// The text between quotes, without its escapes.
    Quoted(String),
}

struct Parser<'a> {
    rest: &'a str,
}

impl<'a> Parser<'a> {
    fn next(&mut self) -> Result<Option<Token<'a>>, Unsupported> {
        let text = self.rest.trim_start();
        let Some(first) = text.chars().next() else {
            self.rest = "";
            return Ok(None);
        };
        let (token, rest) = match first {
            '(' => (Token::Open, &text[1..]),
            ')' => (Token::Close, &text[1..]),
            '"' => {
                let (value, rest) = quoted(&text[1..]).ok_or(Unsupported)?;
                (Token::Quoted(value), rest)
            }
            _ => {
                let is_end = |c: char| c.is_whitespace() || matches!(c, '(' | ')' | '"');
                let (word, rest) = text.split_at(text.find(is_end).unwrap_or(text.len()));
                (Token::Word(word), rest)
            }
        };
        self.rest = rest;
        Ok(Some(token))
    }

    fn word(&mut self) -> Result<&'a str, Unsupported> {
        match self.next()? {
            Some(Token::Word(word)) => Ok(word),
            _ => Err(Unsupported),
        }
    }

    /// Takes the next word if it is this one.
    fn takes(&mut self, expected: &str) -> Result<bool, Unsupported> {
        let before = self.rest;
        match self.next()? {
            Some(Token::Word(word)) if word.eq_ignore_ascii_case(expected) => Ok(true),
            _ => {
                self.rest = before;
                Ok(false)
            }
        }
    }

    /// `and` binds more strongly than `or`.
    fn any(&mut self, depth: usize) -> Result<Criteria, Unsupported> {
        let first = self.all(depth)?;
        let mut parts = vec![first];
        while self.takes("or")? {
            parts.push(self.all(depth)?);
        }
        Ok(one_or(parts, Criteria::Any))
    }

    fn all(&mut self, depth: usize) -> Result<Criteria, Unsupported> {
        let first = self.one(depth)?;
        let mut parts = vec![first];
        while self.takes("and")? {
            parts.push(self.one(depth)?);
        }
        Ok(one_or(parts, Criteria::All))
    }

    fn one(&mut self, depth: usize) -> Result<Criteria, Unsupported> {
        match self.next()? {
            Some(Token::Open) if depth < MAX_DEPTH => {
                let inner = self.any(depth + 1)?;
                match self.next()? {
                    Some(Token::Close) => Ok(inner),
                    _ => Err(Unsupported),
                }
            }
            Some(Token::Word(name)) => self.comparison(property(name)?),
            _ => Err(Unsupported),
        }
    }

    fn comparison(&mut self, property: Property) -> Result<Criteria, Unsupported> {
        let operator = self.word()?.to_ascii_lowercase();
        if operator == "exists" {
            return match self.word()? {
                "true" => Ok(Criteria::Exists(property, true)),
                "false" => Ok(Criteria::Exists(property, false)),
                _ => Err(Unsupported),
            };
        }
        let Some(Token::Quoted(value)) = self.next()? else {
            return Err(Unsupported);
        };
        let value = fold(&value);
        match (operator.as_str(), property) {
            ("=", _) => Ok(Criteria::Equals(property, value)),
            ("contains", _) => Ok(Criteria::Contains(property, value)),
            ("derivedfrom", Property::Class) => Ok(Criteria::ClassDerivedFrom(value)),
            _ => Err(Unsupported),
        }
    }
}

fn one_or(mut parts: Vec<Criteria>, join: fn(Vec<Criteria>) -> Criteria) -> Criteria {
    match parts.pop() {
        Some(only) if parts.is_empty() => only,
        Some(last) => {
            parts.push(last);
            join(parts)
        }
        None => join(parts),
    }
}

fn property(name: &str) -> Result<Property, Unsupported> {
    match name {
        "dc:title" => Ok(Property::Title),
        "upnp:artist" => Ok(Property::Artist),
        "upnp:album" => Ok(Property::Album),
        "upnp:class" => Ok(Property::Class),
        _ => Err(Unsupported),
    }
}

/// Reads up to the closing quote. Only a quote and a backslash have an
/// escape. Returns the value and what follows the quote.
fn quoted(text: &str) -> Option<(String, &str)> {
    let mut value = String::new();
    let mut chars = text.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => return Some((value, &text[at + 1..])),
            '\\' => match chars.next()?.1 {
                escaped @ ('"' | '\\') => value.push(escaped),
                _ => return None,
            },
            _ => value.push(c),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{Container, IndexBuilder, ObjectId, TrackTags};
    use proptest::prelude::*;
    use std::path::PathBuf;
    use std::time::SystemTime;

    fn song(title: &str, artist: Option<&str>, album: Option<&str>) -> Entry {
        let mut builder = IndexBuilder::new();
        let id = builder.add_item_with_tags(
            &ObjectId::root(),
            title.to_string(),
            PathBuf::from("/m/a.flac"),
            1,
            SystemTime::UNIX_EPOCH,
            TrackTags {
                artist: artist.map(str::to_string),
                album: album.map(str::to_string),
                ..Default::default()
            },
        );
        builder.build().entry(&id).unwrap()
    }

    fn album(title: &str, artist: &str) -> Entry {
        Entry::Container(Container {
            id: ObjectId::new("a"),
            parent_id: None,
            title: title.to_string(),
            child_count: 1,
            artist: Some(artist.to_string()),
        })
    }

    fn matches(criteria: &str, entry: &Entry) -> bool {
        let criteria = parse(criteria).unwrap_or_else(|_| panic!("{criteria}"));
        !criteria.select(vec![entry.clone()]).is_empty()
    }

    #[test]
    fn each_property_and_operator_is_compared() {
        let song = song("Slack Water", Some("The Paper Boats"), None);
        for (criteria, expected) in [
            ("*", true),
            (" * ", true),
            (r#"dc:title contains "slack""#, true),
            (r#"dc:title contains "SLACK W""#, true),
            (r#"dc:title contains "boats""#, false),
            (r#"dc:title = "slack water""#, true),
            (r#"dc:title = "slack""#, false),
            (r#"upnp:artist contains "paper""#, true),
            // The song has no album, so nothing is in it.
            (r#"upnp:album contains """#, false),
            ("upnp:album exists false", true),
            ("upnp:artist exists true", true),
            ("upnp:artist exists false", false),
            (r#"upnp:class derivedfrom "object.item.audioItem""#, true),
            (r#"upnp:class derivedFrom "object.item""#, true),
            (r#"upnp:class derivedfrom "object.item.audio""#, false),
            (r#"upnp:class derivedfrom "object.container""#, false),
            (r#"upnp:class = "object.item.audioItem.musicTrack""#, true),
        ] {
            assert_eq!(matches(criteria, &song), expected, "{criteria}");
        }
        let album = album("Low Tide", "The Paper Boats");
        assert!(matches(r#"upnp:artist contains "boats""#, &album));
        assert!(matches(
            r#"upnp:class derivedfrom "object.container""#,
            &album
        ));
    }

    #[test]
    fn containers_come_first_and_equal_titles_have_a_fixed_order() {
        let with_id = |id: &str, title: &str| {
            let Entry::Container(mut container) = album(title, "x") else {
                unreachable!()
            };
            container.id = ObjectId::new(id);
            Entry::Container(container)
        };
        let entries = vec![
            song("a", None, None),
            with_id("2", "b"),
            with_id("1", "b"),
            with_id("3", "a"),
        ];
        let found = parse("*").unwrap().select(entries);
        let ids: Vec<&str> = found.iter().map(|entry| entry.id().as_str()).collect();
        assert_eq!(ids[..3], ["3", "1", "2"]);
        assert_eq!(found.len(), 4);
    }

    #[test]
    fn and_binds_more_strongly_than_or() {
        let song = song("a", Some("b"), Some("c"));
        let yes = r#"dc:title = "a""#;
        let no = r#"dc:title = "x""#;
        for (criteria, expected) in [
            (format!("{yes} and {no}"), false),
            (format!("{yes} or {no}"), true),
            (format!("{yes} or {no} and {no}"), true),
            (format!("({yes} or {no}) and {no}"), false),
            (format!("{no} and {no} or {yes}"), true),
            (format!("( ({yes}) and ({no} or {yes}) )"), true),
        ] {
            assert_eq!(matches(&criteria, &song), expected, "{criteria}");
        }
    }

    #[test]
    fn quotes_accents_and_words_inside_a_value_are_text() {
        let song = song("Say \"or\" (B\u{101}r) \\ and", None, None);
        for value in [
            r#"\"or\""#,
            "(ba\u{304}r)",
            r"\\ and",
            r#"say \"or\" (bār) \\ and"#,
        ] {
            let criteria = format!("dc:title contains \"{value}\"");
            assert!(matches(&criteria, &song), "{criteria}");
        }
    }

    /// `to_lowercase` writes the Greek sigma in another way at the end of a
    /// word, and a part of a word can end anywhere.
    #[test]
    fn a_part_of_a_greek_word_in_capitals_is_found() {
        let song = song("ΟΔΥΣΣΕΑΣ", None, None);
        for part in ["ΟΔΥΣ", "οδυς", "οδυσ", "ΣΕΑΣ", "ΣΕΑσ"] {
            let criteria = format!("dc:title contains \"{part}\"");
            assert!(matches(&criteria, &song), "{part}");
        }
    }

    #[test]
    fn everything_else_is_refused() {
        for criteria in [
            "",
            " ",
            "* *",
            "dc:title",
            "dc:title contains",
            "dc:title contains slack",
            r#"dc:title contains "slack"#,
            r#"dc:title contains "\n""#,
            r#"dc:title contains "a" "b""#,
            r#"dc:title contains "a" and"#,
            r#"dc:title contains "a" xor dc:title contains "b""#,
            r#"dc:title doesNotContain "a""#,
            r#"dc:title != "a""#,
            r#"dc:title derivedfrom "object""#,
            r#"dc:date > "2000""#,
            r#"(dc:title = "a""#,
            r#"dc:title = "a")"#,
            "()",
            "dc:title exists maybe",
        ] {
            assert_eq!(parse(criteria), Err(Unsupported), "{criteria}");
        }
    }

    #[test]
    fn length_and_nesting_have_limits() {
        let nested = |depth: usize| {
            let (open, close) = ("(".repeat(depth), ")".repeat(depth));
            parse(&format!("{open}dc:title exists true{close}"))
        };
        assert!(nested(MAX_DEPTH).is_ok());
        assert_eq!(nested(MAX_DEPTH + 1), Err(Unsupported));
        assert_eq!(parse(&"(".repeat(MAX_LEN)), Err(Unsupported));

        let long = |len: usize| {
            let frame = r#"dc:title = """#.len();
            parse(&format!(r#"dc:title = "{}""#, "a".repeat(len - frame)))
        };
        assert!(long(MAX_LEN).is_ok());
        assert_eq!(long(MAX_LEN + 1), Err(Unsupported));
    }

    proptest! {
        #[test]
        fn no_text_stops_the_reader(text in r#"([()"\\ a*é]|and |or |dc:title |= |"a" ){0,40}"#) {
            if let Ok(criteria) = parse(&text) {
                criteria.select(vec![song("a", None, None)]);
            }
        }

        #[test]
        fn a_title_is_found_by_itself(title in ".{0,40}") {
            let value = title.replace('\\', r"\\").replace('"', "\\\"");
            let criteria = format!("dc:title = \"{value}\"");
            prop_assert!(matches(&criteria, &song(&title, None, None)));
        }
    }
}
