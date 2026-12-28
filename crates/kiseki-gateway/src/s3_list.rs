//! `ListObjects` and `ListObjectsV2`: one page of a bucket's keys as XML.

use std::collections::HashMap;
use std::fmt::Write as _;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;

use crate::ops::ListedObject;
use crate::s3_server::{xml_has, xml_text};

/// S3 gives no more in one answer, whatever a client asks for.
const MAX_KEYS: usize = 1000;

/// All that a listing's query can have.
pub(crate) const QUERY: &[&str] = &[
    "continuation-token",
    "delimiter",
    "encoding-type",
    "fetch-owner",
    "list-type",
    "marker",
    "max-keys",
    "prefix",
    "start-after",
];

/// What a client asks for.
#[derive(Debug)]
pub(crate) struct Listing {
    bucket: String,
    pub(crate) prefix: String,
    delimiter: Option<String>,
    max_keys: usize,
    /// The first entry comes after this key, or this common prefix.
    after: Option<String>,
    /// Names are percent-encoded: XML cannot hold every character of a key.
    encoded: bool,
    version: Version,
}

#[derive(Debug)]
enum Version {
    One,
    Two {
        token: Option<String>,
        start_after: Option<String>,
    },
}

/// A key, or what several have in common up to the delimiter.
enum Entry<'a> {
    Object(&'a ListedObject),
    Prefix(&'a str),
}

impl Entry<'_> {
    fn name(&self) -> &str {
        match self {
            Self::Object(object) => &object.key,
            Self::Prefix(prefix) => prefix,
        }
    }
}

impl Listing {
    /// Read the query of a `GET` on a bucket.
    ///
    /// # Errors
    /// What is wrong with it.
    pub(crate) fn new(bucket: &str, mut query: HashMap<String, String>) -> Result<Self, String> {
        // `?prefix=&delimiter=` is common, and says nothing.
        query.retain(|_, value| !value.is_empty());
        let max_keys = match query.remove("max-keys") {
            None => MAX_KEYS,
            Some(n) => n
                .parse()
                .map_err(|_| format!("max-keys is not a number: {n}"))?,
        };
        let encoded = match query.remove("encoding-type").as_deref() {
            None => false,
            Some("url") => true,
            Some(other) => return Err(format!("unknown encoding-type: {other}")),
        };
        let (after, version) = match query.remove("list-type").as_deref() {
            None | Some("1") => (query.remove("marker"), Version::One),
            Some("2") => {
                let token = query.remove("continuation-token");
                let start_after = query.remove("start-after");
                let after = match &token {
                    None => start_after.clone(),
                    Some(token) => {
                        let name = URL_SAFE_NO_PAD.decode(token).ok();
                        let name = name.and_then(|name| String::from_utf8(name).ok());
                        Some(name.ok_or("the continuation token is not one of ours")?)
                    }
                };
                (after, Version::Two { token, start_after })
            }
            Some(other) => return Err(format!("unknown list-type: {other}")),
        };
        Ok(Self {
            bucket: bucket.to_owned(),
            prefix: query.remove("prefix").unwrap_or_default(),
            delimiter: query.remove("delimiter"),
            max_keys: max_keys.min(MAX_KEYS),
            after,
            encoded,
            version,
        })
    }

    /// What `key` is listed under, if not under its own name.
    fn common<'a>(&self, key: &'a str) -> Option<&'a str> {
        let delimiter = self.delimiter.as_deref()?;
        let at = key.get(self.prefix.len()..)?.find(delimiter)?;
        Some(&key[..self.prefix.len() + at + delimiter.len()])
    }

    /// The entries of this page, and whether there are more.
    fn page<'a>(&self, objects: &'a [ListedObject]) -> (Vec<Entry<'a>>, bool) {
        let mut entries: Vec<Entry<'a>> = Vec::new();
        if self.max_keys == 0 {
            return (entries, false);
        }
        for object in objects {
            let key = object.key.as_str();
            let common = self.common(key);
            // A prefix goes by its own place in the order. A page can end with
            // one, and all that it stands for was listed then.
            if self
                .after
                .as_deref()
                .is_some_and(|after| common.unwrap_or(key) <= after)
            {
                continue;
            }
            let entry = common.map_or(Entry::Object(object), Entry::Prefix);
            if common.is_some() && entries.last().map(Entry::name) == common {
                continue;
            }
            if entries.len() == self.max_keys {
                return (entries, true);
            }
            entries.push(entry);
        }
        (entries, false)
    }

    /// The answer. `objects` are those with the prefix.
    ///
    /// # Errors
    /// The client could not ask for the next page.
    pub(crate) fn answer(&self, mut objects: Vec<ListedObject>) -> Result<String, String> {
        objects.sort_unstable_by(|a, b| a.key.cmp(&b.key));
        let (entries, more) = self.page(&objects);
        let mut xml = Xml::default();
        xml.field("Name", &self.bucket);
        xml.field("Prefix", &self.name(&self.prefix));
        if let Some(delimiter) = &self.delimiter {
            xml.field("Delimiter", &self.name(delimiter));
        }
        xml.field("MaxKeys", &self.max_keys.to_string());
        if self.encoded {
            xml.field("EncodingType", "url");
        }
        xml.field("IsTruncated", if more { "true" } else { "false" });
        let last = entries.last().filter(|_| more).map(Entry::name);
        match &self.version {
            Version::One => {
                let marker = self.after.as_deref().unwrap_or_default();
                xml.field("Marker", &self.name(marker));
                if let Some(last) = last {
                    let last = self.name(last);
                    if !last.chars().all(xml_has) {
                        return Err("the last key of this page cannot be written in XML; \
                             ask with encoding-type=url"
                            .into());
                    }
                    xml.field("NextMarker", &last);
                }
            }
            Version::Two { token, start_after } => {
                xml.field("KeyCount", &entries.len().to_string());
                if let Some(token) = token {
                    xml.field("ContinuationToken", token);
                }
                if let Some(start_after) = start_after {
                    xml.field("StartAfter", &self.name(start_after));
                }
                if let Some(last) = last {
                    xml.field("NextContinuationToken", &URL_SAFE_NO_PAD.encode(last));
                }
            }
        }
        for entry in &entries {
            match entry {
                Entry::Object(object) => xml.group("Contents", |xml| {
                    xml.field("Key", &self.name(&object.key));
                    xml.field("LastModified", &iso_time(object.written_ms));
                    xml.field("ETag", &format!("\"{}\"", object.object.0));
                    xml.field("Size", &object.size.to_string());
                    xml.field("StorageClass", "STANDARD");
                }),
                Entry::Prefix(prefix) => xml.group("CommonPrefixes", |xml| {
                    xml.field("Prefix", &self.name(prefix));
                }),
            }
        }
        Ok(xml.root("ListBucketResult"))
    }

    fn name(&self, name: &str) -> String {
        if !self.encoded {
            return name.to_owned();
        }
        let mut out = String::with_capacity(name.len());
        for byte in name.bytes() {
            if byte.is_ascii_alphanumeric() || b"-_.~/*".contains(&byte) {
                out.push(char::from(byte));
            } else {
                let _ = write!(out, "%{byte:02X}");
            }
        }
        out
    }
}

#[derive(Default)]
struct Xml(String);

impl Xml {
    fn field(&mut self, name: &str, value: &str) {
        self.0
            .extend(["<", name, ">", &xml_text(value), "</", name, ">"]);
    }

    fn group(&mut self, name: &str, fields: impl FnOnce(&mut Self)) {
        self.0.extend(["<", name, ">"]);
        fields(self);
        self.0.extend(["</", name, ">"]);
    }

    fn root(&self, name: &str) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <{name} xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">{}</{name}>",
            self.0
        )
    }
}

/// Milliseconds since 1970 as S3 writes a time: `2026-12-26T09:05:08.880Z`.
pub(crate) fn iso_time(ms: u64) -> String {
    let (seconds, ms) = (ms / 1000, ms % 1000);
    let (days, seconds) = (seconds / 86_400, seconds % 86_400);
    // A year that starts in March has its leap day at the end. 400 of them
    // have 146,097 days, and the first of these is 1 March of the year 0.
    let days = days + 719_468;
    let (era, day) = (days / 146_097, days % 146_097);
    let year = (day - day / 1_460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let from_march = (5 * day + 2) / 153;
    let day = day - (153 * from_march + 2) / 5 + 1;
    let month = if from_march < 10 {
        from_march + 3
    } else {
        from_march - 9
    };
    let year = era * 400 + year + u64::from(month <= 2);
    let (hour, minute, second) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{ms:03}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_common::ids::CompositionId;

    fn objects(keys: &[&str]) -> Vec<ListedObject> {
        let object = |key: &&str| ListedObject {
            key: (*key).to_owned(),
            file: CompositionId(uuid::Uuid::from_u128(6)),
            object: CompositionId(uuid::Uuid::from_u128(7)),
            size: 5,
            written_ms: 1_798_275_908_880,
        };
        keys.iter().map(object).collect()
    }

    fn listing(query: &[(&str, &str)]) -> Result<Listing, String> {
        let owned = |(k, v): &(&str, &str)| ((*k).to_owned(), (*v).to_owned());
        Listing::new("b", query.iter().map(owned).collect())
    }

    /// The values of all elements with this path under the root.
    fn all(xml: &str, path: &str) -> Vec<String> {
        let doc = roxmltree::Document::parse(xml).unwrap();
        let mut found = vec![doc.root_element()];
        for name in path.split('/') {
            let children = found.iter().flat_map(roxmltree::Node::children);
            found = children.filter(|c| c.tag_name().name() == name).collect();
        }
        let text = |node: &roxmltree::Node<'_, '_>| node.text().unwrap_or_default().to_owned();
        found.iter().map(text).collect()
    }

    /// All keys and prefixes, page by page, as a client reads them.
    fn read_all(query: &[(&str, &str)], keys: &[&str]) -> (Vec<String>, Vec<String>) {
        let two = query.contains(&("list-type", "2"));
        let (next, token) = if two {
            ("NextContinuationToken", "continuation-token")
        } else {
            ("NextMarker", "marker")
        };
        let (mut got, mut prefixes) = (Vec::new(), Vec::new());
        let mut from: Option<String> = None;
        for _ in 0..=keys.len() {
            let mut query = query.to_vec();
            query.extend(from.as_deref().map(|from| (token, from)));
            let xml = listing(&query).unwrap().answer(objects(keys)).unwrap();
            got.extend(all(&xml, "Contents/Key"));
            prefixes.extend(all(&xml, "CommonPrefixes/Prefix"));
            from = all(&xml, next).pop();
            assert_eq!(all(&xml, "IsTruncated"), [from.is_some().to_string()]);
            if from.is_none() {
                return (got, prefixes);
            }
        }
        panic!("the listing does not end");
    }

    #[test]
    fn an_object_is_listed_with_all_that_clients_read() {
        let xml = listing(&[("list-type", "2")])
            .unwrap()
            .answer(objects(&["z", "a&<b>"]))
            .unwrap();
        assert_eq!(all(&xml, "Contents/Key"), ["a&<b>", "z"]);
        assert_eq!(all(&xml, "Contents/Size"), ["5", "5"]);
        let time = "2026-12-26T09:05:08.880Z";
        assert_eq!(all(&xml, "Contents/LastModified"), [time, time]);
        let etag = format!("\"{}\"", uuid::Uuid::from_u128(7));
        assert_eq!(all(&xml, "Contents/ETag"), [etag.as_str(), etag.as_str()]);
        for (field, value) in [
            ("Name", "b"),
            ("KeyCount", "2"),
            ("MaxKeys", "1000"),
            ("IsTruncated", "false"),
        ] {
            assert_eq!(all(&xml, field), [value], "{field}");
        }
    }

    /// Whatever the size of a page, a client gets every entry once.
    #[test]
    fn pages_have_every_entry_once() {
        let keys = ["a", "d/1", "d/2", "d/e/3", "d0", "f/4", "g", "g/5"];
        for version in ["1", "2"] {
            for size in ["1", "2", "3", "7", "8", "5000"] {
                let query = [("list-type", version), ("max-keys", size)];
                assert_eq!(read_all(&query, &keys).0, keys, "{query:?}");
                let query = [query[0], query[1], ("delimiter", "/")];
                let (got, prefixes) = read_all(&query, &keys);
                assert_eq!(got, ["a", "d0", "g"], "{query:?}");
                assert_eq!(prefixes, ["d/", "f/", "g/"], "{query:?}");
                let below = [query[0], query[1], query[2], ("prefix", "d/")];
                let (got, prefixes) = read_all(&below, &keys[1..4]);
                assert_eq!(got, ["d/1", "d/2"], "{below:?}");
                assert_eq!(prefixes, ["d/e/"], "{below:?}");
            }
        }
    }

    /// What was deleted or made between two pages moves nothing else.
    #[test]
    fn a_page_goes_on_after_the_last_key() {
        let first = [("list-type", "2"), ("max-keys", "2")];
        let xml = listing(&first)
            .unwrap()
            .answer(objects(&["a", "b", "c"]))
            .unwrap();
        let next = all(&xml, "NextContinuationToken").pop().unwrap();
        let second = [first[0], first[1], ("continuation-token", next.as_str())];
        let xml = listing(&second)
            .unwrap()
            .answer(objects(&["b", "c"]))
            .unwrap();
        assert_eq!(all(&xml, "Contents/Key"), ["c"]);
        let after = [("list-type", "2"), ("start-after", "a")];
        let xml = listing(&after)
            .unwrap()
            .answer(objects(&["a", "b", "c"]))
            .unwrap();
        assert_eq!(all(&xml, "Contents/Key"), ["b", "c"]);
    }

    #[test]
    fn a_page_has_a_limit() {
        let keys: Vec<String> = (0..1_200).map(|i| format!("{i:04}")).collect();
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        let xml = listing(&[("max-keys", "100000")])
            .unwrap()
            .answer(objects(&keys))
            .unwrap();
        assert_eq!(all(&xml, "Contents/Key").len(), 1_000);
        assert_eq!(all(&xml, "IsTruncated"), ["true"]);
        let xml = listing(&[("max-keys", "0")])
            .unwrap()
            .answer(objects(&keys))
            .unwrap();
        assert_eq!(all(&xml, "Contents/Key").len(), 0);
        assert_eq!(all(&xml, "IsTruncated"), ["false"]);
    }

    #[test]
    fn names_are_encoded_if_asked_for() {
        let key = "a b+c\u{1}/é";
        let query = [
            ("list-type", "2"),
            ("encoding-type", "url"),
            ("delimiter", "+"),
        ];
        let xml = listing(&query).unwrap().answer(objects(&[key])).unwrap();
        assert_eq!(all(&xml, "EncodingType"), ["url"]);
        assert_eq!(all(&xml, "Delimiter"), ["%2B"]);
        assert_eq!(all(&xml, "CommonPrefixes/Prefix"), ["a%20b%2B"]);
        let xml = listing(&query[..2])
            .unwrap()
            .answer(objects(&[key]))
            .unwrap();
        assert_eq!(all(&xml, "Contents/Key"), ["a%20b%2Bc%01/%C3%A9"]);
    }

    #[test]
    fn what_cannot_be_read_is_refused() {
        for query in [
            ("max-keys", "-1"),
            ("max-keys", "many"),
            ("encoding-type", "gzip"),
            ("list-type", "3"),
        ] {
            assert!(listing(&[query]).is_err(), "{query:?}");
        }
        for token in ["?", "_w"] {
            let query = [("list-type", "2"), ("continuation-token", token)];
            assert!(listing(&query).is_err(), "{token}");
        }
        let nothing = [("prefix", ""), ("delimiter", ""), ("marker", "")];
        let xml = listing(&nothing)
            .unwrap()
            .answer(objects(&["a/b"]))
            .unwrap();
        assert_eq!(all(&xml, "Contents/Key"), ["a/b"]);
        assert_eq!(all(&xml, "Delimiter").len(), 0);
    }

    #[test]
    fn times_are_written_as_dates() {
        for (seconds, date) in [
            (0, "1970-01-01T00:00:00.000Z"),
            (951_782_400, "2000-02-29T00:00:00.000Z"),
            (1_709_251_199, "2024-02-29T23:59:59.000Z"),
            (1_709_251_200, "2024-03-01T00:00:00.000Z"),
            (4_107_542_399, "2100-02-28T23:59:59.000Z"),
            (4_107_542_400, "2100-03-01T00:00:00.000Z"),
        ] {
            assert_eq!(iso_time(seconds * 1_000), date);
        }
    }

    /// A prefix that comes before `start-after` is not listed, though keys
    /// under it are after.
    #[test]
    fn a_prefix_goes_by_its_own_place() {
        let keys = ["c", "d/1", "d/3", "e/1", "f"];
        let query = [
            ("list-type", "2"),
            ("delimiter", "/"),
            ("start-after", "d/2"),
        ];
        let xml = listing(&query).unwrap().answer(objects(&keys)).unwrap();
        assert!(!xml.contains("<Prefix>d/</Prefix>"), "{xml}");
        assert!(xml.contains("<Prefix>e/</Prefix>"), "{xml}");
        assert!(xml.contains("<Key>f</Key>"), "{xml}");
    }

    /// In version 1 the next page is asked for by the last key of this one. If
    /// XML cannot say it, keys would be left out.
    #[test]
    fn a_marker_that_xml_cannot_say_is_refused() {
        let keys = ["a\u{1}", "ab"];
        let page = |query: &[_]| listing(query).unwrap().answer(objects(&keys));
        assert!(page(&[("max-keys", "1")]).is_err());
        let xml = page(&[("max-keys", "1"), ("encoding-type", "url")]).unwrap();
        assert!(xml.contains("<NextMarker>a%01</NextMarker>"), "{xml}");
        // The token of version 2 can say every key, and a last page needs none.
        assert!(page(&[("max-keys", "1"), ("list-type", "2")]).is_ok());
        assert!(page(&[]).is_ok());
    }
}
