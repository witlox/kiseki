//! The text of an audit record (I-A3): what may be in it.
//!
//! The audit log is read by people who may not read a tenant's data, so
//! nothing a tenant stored may be in it: no object's content, name or
//! attribute (`I_A3`, `theorem.md` D12). Every record's text is an
//! [`AuditText`], which is put together from pieces by [`audit_text!`]. A
//! piece is a fixed text, a number, an id, or a text whose source is named:
//! [`Typed`], [`Named`], [`Reported`] or [`Principal`]. A plain `String` is none of
//! these, so an emitter that passes one does not compile.

use std::fmt;

use kiseki_common::ids::{ChunkId, CompositionId, NamespaceId, NodeId, OrgId, ShardId};
use serde::{Deserialize, Deserializer, Serialize};

/// The text of an audit record. It is stored as a string. It is not
/// `Deserialize`: a field of a request would then be audit text without a
/// label. Only the audit log reads one back ([`stored`]).
#[derive(Clone, Default, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct AuditText(String);

/// A piece of an audit record's text. Implement it only for a type that
/// cannot hold what a tenant stored.
pub trait Auditable {
    /// Append this piece to `text`.
    fn append_to(&self, text: &mut String);
}

/// What somebody typed into the request that is recorded: a reason, an
/// address, who asks. They chose to put it there; Kiseki did not take it from
/// an object. It is quoted.
#[derive(Clone, Copy, Debug)]
pub struct Typed<'a>(pub &'a str);

/// A name the control plane keeps: of a namespace, a hold, a request, a knob.
/// Configuration, which every cluster admin sees, and no object's name.
#[derive(Clone, Copy, Debug)]
pub struct Named<'a>(pub &'a str);

/// An error as a component reports it that has no tenant's plaintext at hand:
/// the control plane, the repair, the key store, the audit group.
#[derive(Clone, Copy, Debug)]
pub struct Reported<T>(pub T);

/// Who acted, as authenticated.
#[derive(Clone, Copy, Debug)]
pub struct Principal<'a>(pub &'a str);

/// Read the text of a record that is in the audit log, or in its snapshot.
pub(crate) fn stored<'de, D: Deserializer<'de>>(from: D) -> Result<AuditText, D::Error> {
    String::deserialize(from).map(AuditText)
}

/// Put an [`AuditText`] together from [`Auditable`] pieces.
///
/// ```
/// # use kiseki_audit::audit_text;
/// let (shards, open) = (3_u64, true);
/// let text = audit_text!["split into ", shards, " shards, open=", open];
/// assert_eq!(text, "split into 3 shards, open=true");
/// ```
#[macro_export]
macro_rules! audit_text {
    ($($piece:expr),* $(,)?) => {{
        #[allow(unused_mut)]
        let mut text = ::std::string::String::new();
        $($crate::text::Auditable::append_to(&$piece, &mut text);)*
        $crate::text::AuditText::of_pieces(text)
    }};
}

impl AuditText {
    /// For [`audit_text!`] only.
    #[doc(hidden)]
    #[must_use]
    pub fn of_pieces(text: String) -> Self {
        Self(text)
    }

    /// The text of a record that is in the audit log, or that another node
    /// sends to be put there. Its emitter made it from pieces.
    #[must_use]
    pub fn of_record(text: String) -> Self {
        Self(text)
    }

    /// As a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The string, for the log's own format.
    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }

    /// The first `max` bytes at most, cut on a character boundary.
    #[must_use]
    pub fn cut(mut self, max: usize) -> Self {
        let mut end = self.0.len().min(max);
        while !self.0.is_char_boundary(end) {
            end -= 1;
        }
        self.0.truncate(end);
        self
    }
}

impl From<&'static str> for AuditText {
    fn from(text: &'static str) -> Self {
        Self(text.to_owned())
    }
}

impl std::ops::Deref for AuditText {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AuditText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for AuditText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl PartialEq<str> for AuditText {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for AuditText {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<String> for AuditText {
    fn eq(&self, other: &String) -> bool {
        &self.0 == other
    }
}

impl<T: Auditable + ?Sized> Auditable for &T {
    fn append_to(&self, text: &mut String) {
        (**self).append_to(text);
    }
}

/// A fixed text. (`str` itself is not a piece: any `&String` would be one.)
impl Auditable for &'static str {
    fn append_to(&self, text: &mut String) {
        text.push_str(self);
    }
}

impl Auditable for Principal<'_> {
    fn append_to(&self, text: &mut String) {
        text.push_str(self.0);
    }
}

impl Auditable for Named<'_> {
    fn append_to(&self, text: &mut String) {
        text.push_str(self.0);
    }
}

impl Auditable for Typed<'_> {
    /// Quoted and escaped, so it cannot pass for the record's own text.
    fn append_to(&self, text: &mut String) {
        let _ = fmt::Write::write_fmt(text, format_args!("{:?}", self.0));
    }
}

impl<T: fmt::Display> Auditable for Reported<T> {
    fn append_to(&self, text: &mut String) {
        text.push_str(&self.0.to_string());
    }
}

macro_rules! displayed {
    ($($t:ty),*) => {$(
        impl Auditable for $t {
            fn append_to(&self, text: &mut String) {
                text.push_str(&self.to_string());
            }
        }
    )*};
}
macro_rules! uuid_ids {
    ($($t:ty),*) => {$(
        impl Auditable for $t {
            fn append_to(&self, text: &mut String) {
                self.0.append_to(text);
            }
        }
    )*};
}
uuid_ids!(OrgId, NamespaceId, ShardId, CompositionId, NodeId);

// A chunk id says which of a tenant's chunks are equal, which is
// declassified (D12 (b), (c)).
displayed!(
    u8,
    u16,
    u32,
    u64,
    u128,
    usize,
    i32,
    i64,
    bool,
    uuid::Uuid,
    uuid::fmt::Simple,
    AuditText,
    ChunkId
);

#[cfg(test)]
mod tests {
    use super::*;

    /// `piece!(T)` is whether `T` can be a piece of a record's text: the
    /// inherent method wins where its bound holds.
    struct Ask<T: ?Sized>(std::marker::PhantomData<T>);
    trait No {
        fn piece(&self) -> bool {
            false
        }
    }
    impl<T: ?Sized> No for Ask<T> {}
    impl<T: Auditable + ?Sized> Ask<T> {
        #[allow(clippy::unused_self)] // so that it hides `No::piece`
        fn piece(&self) -> bool {
            true
        }
    }
    macro_rules! piece {
        ($t:ty) => {
            Ask::<$t>(std::marker::PhantomData).piece()
        };
    }

    /// I-A3: what a tenant's names and content come in as is no piece.
    #[test]
    fn a_plain_text_is_no_piece() {
        assert!(!piece!(String));
        assert!(!piece!(&String));
        assert!(!piece!(str));
        assert!(!piece!(Box<str>));
        assert!(!piece!(std::borrow::Cow<'static, str>));
        assert!(!piece!(fmt::Arguments<'static>));
        assert!(!piece!(Vec<u8>));
        assert!(!piece!(&[u8]));
        assert!(!piece!(bytes_of::Name));
        // The check can say yes.
        assert!(piece!(&'static str));
        assert!(piece!(OrgId));
        assert!(piece!(&u64));
        assert!(piece!(Typed<'static>));
    }

    mod bytes_of {
        /// Stands for any type of another crate that holds a name.
        pub struct Name(#[allow(dead_code)] pub String);
    }

    #[test]
    fn a_text_is_its_pieces_in_order() {
        let id = uuid::Uuid::from_u128(7);
        let text = audit_text!["of ", OrgId(id), ", ", &3_u64, "/", true];
        assert_eq!(text, format!("of {id}, 3/true"));
        assert_eq!(audit_text![text.clone(), "."], format!("{text}."));
        assert_eq!(audit_text![Named("h"), Reported(4)], "h4");
    }

    /// What somebody typed cannot pass for the record's own words.
    #[test]
    fn a_typed_text_is_quoted() {
        let text = audit_text!["reason ", Typed("x\": applied\n"), ": requested"];
        assert_eq!(text, "reason \"x\\\": applied\\n\": requested");
    }

    /// The log's format is a string, as before the type.
    #[test]
    fn it_is_stored_as_a_string() {
        let text = AuditText::from("a");
        let json = serde_json::to_string(&text).unwrap();
        assert_eq!(json, "\"a\"");
        let mut from = serde_json::Deserializer::from_str(&json);
        assert_eq!(stored(&mut from).unwrap(), text);
        assert_eq!(AuditText::of_record("é".repeat(3)).cut(3), "é");
    }
}
