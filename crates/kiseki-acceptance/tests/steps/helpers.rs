#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Shared test helpers for step definitions.
//! Utility functions used across multiple step files.

/// The id in the answer to a `CreateMultipartUpload`. It is letters, digits, `-`
/// and `.`, so nothing in it is escaped.
pub fn upload_id_in(answer: &str) -> String {
    let id = answer.split_once("<UploadId>").and_then(|(_, rest)| {
        let (id, _) = rest.split_once("</UploadId>")?;
        Some(id.to_owned())
    });
    id.unwrap_or_else(|| panic!("no upload id in {answer}"))
}

/// The body of a `CompleteMultipartUpload` with these parts: number and `ETag`.
pub fn part_list(parts: &std::collections::BTreeMap<usize, String>) -> String {
    let part = |(number, etag): (&usize, &String)| {
        format!("<Part><PartNumber>{number}</PartNumber><ETag>{etag}</ETag></Part>")
    };
    let parts: String = parts.iter().map(part).collect();
    format!("<CompleteMultipartUpload>{parts}</CompleteMultipartUpload>")
}

/// The keys of an S3 listing, in its order.
pub(crate) fn listed_keys(xml: &str) -> Vec<String> {
    let after = xml.split("<Key>").skip(1);
    let key = |rest: &str| rest.split_once("</Key>").expect("a key's end").0.to_owned();
    after.map(key).collect()
}
