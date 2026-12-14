//! Contains `XmlEvent` datatype, instances of which are emitted by the parser.

use crate::attribute::{Attribute, OwnedAttribute};
use crate::common::XmlVersion;
use crate::name::{Name, OwnedName};
use crate::namespace::Namespace;
use std::fmt;
use std::num::NonZeroU32;

/// An element of an XML input stream.
///
/// Items of this enum are emitted by `reader::EventReader`. They correspond to different
/// elements of an XML document.
#[derive(PartialEq, Clone)]
pub enum XmlEvent {
    /// Corresponds to XML document declaration.
    ///
    /// This event is always emitted before any other event. It is emitted
    /// even if the actual declaration is not present in the document.
    StartDocument {
        /// XML version.
        ///
        /// If XML declaration is not present, defaults to `Version10`.
        version: XmlVersion,

        /// XML document encoding.
        ///
        /// If XML declaration is not present or does not contain `encoding` attribute,
        /// defaults to `"UTF-8"`. This field is currently used for no other purpose than
        /// informational.
        encoding: String,

        /// XML standalone declaration.
        ///
        /// If XML document is not present or does not contain `standalone` attribute,
        /// defaults to `None`. This field is currently used for no other purpose than
        /// informational.
        standalone: Option<bool>,
    },

    /// Denotes to the end of the document stream.
    ///
    /// This event is always emitted after any other event (except `Error`). After it
    /// is emitted for the first time, it will always be emitted on next event pull attempts.
    EndDocument,

    /// Denotes an XML processing instruction.
    ///
    /// This event contains a processing instruction target (`name`) and opaque `data`. It
    /// is up to the application to process them.
    ProcessingInstruction {
        /// Processing instruction target.
        name: String,

        /// Processing instruction content.
        data: Option<String>,
    },

    /// Denotes a beginning of an XML element.
    ///
    /// This event is emitted after parsing opening tags or after parsing bodiless tags. In the
    /// latter case `EndElement` event immediately follows.
    StartElement {
        /// Qualified name of the element.
        name: OwnedName,

        /// A list of attributes associated with the element.
        ///
        /// Currently attributes are not checked for duplicates (TODO)
        attributes: Vec<OwnedAttribute>,

        /// Contents of the namespace mapping at this point of the document.
        namespace: Namespace,
    },

    /// Denotes an end of an XML element.
    ///
    /// This event is emitted after parsing closing tags or after parsing bodiless tags. In the
    /// latter case it is emitted immediately after corresponding `StartElement` event.
    EndElement {
        /// Qualified name of the element.
        name: OwnedName,
    },

    /// Denotes CDATA content.
    ///
    /// This event contains unparsed data. No unescaping will be performed.
    ///
    /// It is possible to configure a parser to emit `Characters` event instead of `CData`. See
    /// `pull::ParserConfiguration` structure for more information.
    CData(String),

    /// Denotes a comment.
    ///
    /// It is possible to configure a parser to ignore comments, so this event will never be emitted.
    /// See `pull::ParserConfiguration` structure for more information.
    Comment(String),

    /// Denotes character data outside of tags.
    ///
    /// Contents of this event will always be unescaped, so no entities like `&lt;` or `&amp;` or `&#123;`
    /// will appear in it.
    ///
    /// It is possible to configure a parser to trim leading and trailing whitespace for this event.
    /// See `pull::ParserConfiguration` structure for more information.
    Characters(String),

    /// Denotes a chunk of whitespace outside of tags.
    ///
    /// It is possible to configure a parser to emit `Characters` event instead of `Whitespace`.
    /// See `pull::ParserConfiguration` structure for more information. When combined with whitespace
    /// trimming, it will eliminate standalone whitespace from the event stream completely.
    Whitespace(String),
    /// The whole DOCTYPE markup
    Doctype {
        /// Everything including `<` and `>`
        syntax: String,
    },
}

/// Supplement to the Doctype event (use the event if you want the full syntax)
pub struct DoctypeRef<'tmp> {
    pub(crate) syntax: &'tmp str,
    /// Doctype name, following `<?DOCTYPE `…
    pub(crate) name: &'tmp str,
    /// [Public id](https://www.w3.org/TR/xml/#NT-ExternalID) of Doctype, if available.
    pub(crate) public_id: Option<&'tmp str>,
    /// [System id](https://www.w3.org/TR/xml/#NT-ExternalID) of Doctype, if available
    pub(crate) system_id: Option<&'tmp str>,
}

impl DoctypeRef<'_> {
    /// Doctype name, following <?DOCTYPE ...
    #[must_use]
    pub fn name(&self) -> &str {
        self.name
    }

    /// [Public id](https://www.w3.org/TR/xml/#NT-ExternalID) of Doctype, if available.
    #[must_use]
    pub fn public_id(&self) -> Option<&str> {
        self.public_id
    }

    /// [System id](https://www.w3.org/TR/xml/#NT-ExternalID) of Doctype, if available
    #[must_use]
    pub fn system_id(&self) -> Option<&str> {
        self.system_id
    }
}

impl std::ops::Deref for DoctypeRef<'_> {
    type Target = str;

    /// Don't use it. It's for back-compat with v0.8
    fn deref(&self) -> &Self::Target {
        self.syntax
    }
}

impl fmt::Debug for XmlEvent {
    #[cold]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StartDocument { version, encoding, standalone } =>
                write!(f, "StartDocument({}, {}, {:?})", version, *encoding, standalone),
            Self::EndDocument =>
                write!(f, "EndDocument"),
            Self::ProcessingInstruction { name, data } =>
                write!(f, "ProcessingInstruction({}{})", *name, match data {
                    Some(data) => format!(", {data}"),
                    None       => String::new()
                }),
            Self::StartElement { name, attributes, namespace: Namespace(namespace) } =>
                write!(f, "StartElement({}, {:?}{})", name, namespace, if attributes.is_empty() {
                    String::new()
                } else {
                    let attributes: Vec<String> = attributes.iter().map(
                        |a| format!("{} -> {}", a.name, a.value)
                    ).collect();
                    format!(", [{}]", attributes.join(", "))
                }),
            Self::EndElement { name } =>
                write!(f, "EndElement({name})"),
            Self::Comment(data) =>
                write!(f, "Comment({data})"),
            Self::CData(data) =>
                write!(f, "CData({data})"),
            Self::Characters(data) =>
                write!(f, "Characters({data})"),
            Self::Whitespace(data) =>
                write!(f, "Whitespace({data})"),
            Self::Doctype { syntax } =>
                write!(f, "Doctype({syntax})"),
        }
    }
}

impl XmlEvent {
    /// Obtains a writer event from this reader event.
    ///
    /// This method is useful for streaming processing of XML documents where the output
    /// is also an XML document. With this method it is possible to process some events
    /// while passing other events through to the writer unchanged:
    ///
    /// ```rust
    /// use std::str;
    ///
    /// use xml::reader::XmlEvent as ReaderEvent;
    /// use xml::writer::XmlEvent as WriterEvent;
    /// use xml::{EventReader, EventWriter};
    ///
    /// let mut input: &[u8] = b"<hello>world</hello>";
    /// let mut output: Vec<u8> = Vec::new();
    ///
    /// {
    ///     let mut reader = EventReader::new(&mut input);
    ///     let mut writer = EventWriter::new(&mut output);
    ///
    ///     for e in reader {
    ///         match e.unwrap() {
    ///             ReaderEvent::Characters(s) => {
    ///                 writer.write(WriterEvent::characters(&s.to_uppercase())).unwrap()
    ///             },
    ///             e => {
    ///                 if let Some(e) = e.as_writer_event() {
    ///                     writer.write(e).unwrap()
    ///                 }
    ///             },
    ///         }
    ///     }
    /// }
    ///
    /// assert_eq!(
    ///     str::from_utf8(&output).unwrap(),
    ///     r#"<?xml version="1.0" encoding="UTF-8"?><hello>WORLD</hello>"#
    /// );
    /// ```
    ///
    /// Note that this API may change or get additions in future to improve its ergonomics.
    #[must_use]
    pub fn as_writer_event(&self) -> Option<crate::writer::events::XmlEvent<'_>> {
        match self {
            Self::StartDocument { version, encoding, standalone } =>
                Some(crate::writer::events::XmlEvent::StartDocument {
                    version: *version,
                    encoding: Some(encoding),
                    standalone: *standalone
                }),
            Self::ProcessingInstruction { name, data } =>
                Some(crate::writer::events::XmlEvent::ProcessingInstruction {
                    name,
                    data: data.as_ref().map(|s| &**s)
                }),
            Self::StartElement { name, attributes, namespace } =>
                Some(crate::writer::events::XmlEvent::StartElement {
                    name: name.borrow(),
                    attributes: attributes.iter().map(|a| a.borrow()).collect(),
                    namespace: namespace.borrow(),
                }),
            Self::EndElement { name } =>
                Some(crate::writer::events::XmlEvent::EndElement { name: Some(name.borrow()) }),
            Self::Comment(data) => Some(crate::writer::events::XmlEvent::Comment(data)),
            Self::CData(data) => Some(crate::writer::events::XmlEvent::CData(data)),
            Self::Characters(data) |
            Self::Whitespace(data) => Some(crate::writer::events::XmlEvent::Characters(data)),
            Self::Doctype { syntax, .. } => Some(crate::writer::events::XmlEvent::Doctype(syntax)),
            Self::EndDocument => None,
        }
    }
}

/// Maximum backing string capacity retained by [`EventBuf`] between events,
/// preventing a single large attribute or text node from pinning memory.
pub(crate) const MAX_RETAINED_TEXT_CAPACITY: usize = 64 * 1024;

/// Maximum attribute list capacity retained by [`EventBuf`] between events.
pub(crate) const MAX_RETAINED_ATTRS_CAPACITY: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TextSpan {
    pub(crate) start: u32,
    pub(crate) end: u32,
}

impl TextSpan {
    #[inline]
    pub(crate) fn try_new(start: usize, end: usize) -> Option<Self> {
        if start <= end {
            Some(Self {
                start: u32::try_from(start).ok()?,
                end: u32::try_from(end).ok()?,
            })
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn as_str(self, text: &str) -> &str {
        &text[self.start as usize..self.end as usize]
    }
}

/// Non-empty byte span (`start < end <= u32::MAX`) so `Option<NonEmptySpan>`
/// uses the `NonZeroU32` niche (8 bytes instead of 24 bytes for `Option<(usize, usize)>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NonEmptySpan {
    start: u32,
    end: NonZeroU32,
}

impl NonEmptySpan {
    #[inline]
    pub(crate) fn new(start: usize, end: usize) -> Option<Self> {
        if start < end {
            Some(Self {
                start: u32::try_from(start).ok()?,
                end: NonZeroU32::new(u32::try_from(end).ok()?)?,
            })
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn as_str(self, text: &str) -> &str {
        &text[self.start as usize..self.end.get() as usize]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NameSpan {
    pub(crate) local_name: NonEmptySpan,
    pub(crate) prefix: Option<NonEmptySpan>,
    pub(crate) namespace: Option<NonEmptySpan>,
}

impl NameSpan {
    #[inline]
    pub(crate) fn as_name(self, text: &str) -> Name<'_> {
        Name {
            local_name: self.local_name.as_str(text),
            namespace: self.namespace.map(|s| s.as_str(text)),
            prefix: self.prefix.map(|s| s.as_str(text)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AttrSpan {
    pub(crate) name: NameSpan,
    pub(crate) value: TextSpan,
}

#[derive(Clone, Copy, Default, Debug)]
pub(crate) enum EventKind {
    #[default]
    Empty,
    StartDocument {
        version: XmlVersion,
        encoding: TextSpan,
        standalone: Option<bool>,
    },
    EndDocument,
    ProcessingInstruction {
        name: TextSpan,
        data: Option<TextSpan>,
    },
    StartElement {
        name: NameSpan,
    },
    EndElement {
        name: NameSpan,
    },
    CData(TextSpan),
    Comment(TextSpan),
    Characters(TextSpan),
    Whitespace(TextSpan),
    Doctype(TextSpan),
}

/// Reusable buffer holding the storage for a single borrowed XML event.
///
/// Passing the same `EventBuf` to repeated calls to
/// [`EventReader::next_into`](crate::reader::EventReader::next_into) reuses its
/// internal string and attribute storage across events, avoiding per-event heap
/// allocations.
#[derive(Clone, Debug)]
pub struct EventBuf {
    pub(crate) kind: EventKind,
    pub(crate) text: String,
    pub(crate) attrs: Vec<AttrSpan>,
    pub(crate) namespace: Namespace,
}

impl Default for EventBuf {
    #[inline]
    fn default() -> Self {
        Self {
            kind: EventKind::Empty,
            text: String::new(),
            attrs: Vec::new(),
            namespace: Namespace::empty(),
        }
    }
}

impl EventBuf {
    /// Creates an empty reusable event buffer.
    #[must_use]
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears the stored event while retaining moderate buffer capacities for
    /// reuse across subsequent events.
    #[inline]
    pub fn clear(&mut self) {
        self.kind = EventKind::Empty;
        self.text.clear();
        if self.text.capacity() > MAX_RETAINED_TEXT_CAPACITY {
            self.text.shrink_to(MAX_RETAINED_TEXT_CAPACITY);
        }
        self.attrs.clear();
        if self.attrs.capacity() > MAX_RETAINED_ATTRS_CAPACITY {
            self.attrs.shrink_to(MAX_RETAINED_ATTRS_CAPACITY);
        }
        if !self.namespace.is_empty() {
            self.namespace = Namespace::empty();
        }
    }

    /// Returns a borrowed view of the event currently stored in this buffer.
    #[must_use]
    #[inline]
    pub fn as_event(&self) -> Option<XmlEventRef<'_>> {
        match self.kind {
            EventKind::Empty => None,
            EventKind::StartDocument { version, encoding, standalone } => {
                Some(XmlEventRef::StartDocument {
                    version,
                    encoding: encoding.as_str(&self.text),
                    standalone,
                })
            },
            EventKind::EndDocument => Some(XmlEventRef::EndDocument),
            EventKind::ProcessingInstruction { name, data } => {
                Some(XmlEventRef::ProcessingInstruction {
                    name: name.as_str(&self.text),
                    data: data.map(|s| s.as_str(&self.text)),
                })
            },
            EventKind::StartElement { name } => Some(XmlEventRef::StartElement {
                name: name.as_name(&self.text),
                attributes: AttributesRef { text: &self.text, attrs: &self.attrs },
                namespace: &self.namespace,
            }),
            EventKind::EndElement { name } => Some(XmlEventRef::EndElement {
                name: name.as_name(&self.text),
            }),
            EventKind::CData(span) => Some(XmlEventRef::CData(span.as_str(&self.text))),
            EventKind::Comment(span) => Some(XmlEventRef::Comment(span.as_str(&self.text))),
            EventKind::Characters(span) => Some(XmlEventRef::Characters(span.as_str(&self.text))),
            EventKind::Whitespace(span) => Some(XmlEventRef::Whitespace(span.as_str(&self.text))),
            EventKind::Doctype(span) => Some(XmlEventRef::Doctype {
                syntax: span.as_str(&self.text),
            }),
        }
    }

    #[inline]
    pub(crate) fn push_str(&mut self, s: &str) -> Option<TextSpan> {
        let start = self.text.len();
        self.text.push_str(s);
        TextSpan::try_new(start, self.text.len())
    }

    #[inline]
    pub(crate) fn push_non_empty(&mut self, s: &str) -> Option<NonEmptySpan> {
        let start = self.text.len();
        self.text.push_str(s);
        NonEmptySpan::new(start, self.text.len())
    }

    #[inline]
    pub(crate) fn push_display(&mut self, value: impl fmt::Display) -> Option<TextSpan> {
        use std::fmt::Write as _;
        let start = self.text.len();
        let _ = write!(self.text, "{value}");
        TextSpan::try_new(start, self.text.len())
    }

    #[inline]
    pub(crate) fn push_name(&mut self, name: Name<'_>) -> Option<NameSpan> {
        let local_name = self.push_non_empty(name.local_name)?;
        let prefix = match name.prefix {
            Some(p) => Some(self.push_non_empty(p)?),
            None => None,
        };
        let namespace = match name.namespace {
            Some(n) => Some(self.push_non_empty(n)?),
            None => None,
        };
        Some(NameSpan { local_name, prefix, namespace })
    }

    #[inline]
    fn take_span_string(&mut self, span: TextSpan) -> String {
        if span.start == 0
            && span.end as usize == self.text.len()
            && span.end as usize > MAX_RETAINED_TEXT_CAPACITY
        {
            std::mem::take(&mut self.text)
        } else {
            span.as_str(&self.text).to_owned()
        }
    }

    /// Converts the stored event into an owned [`XmlEvent`], moving `namespace`
    /// (and oversized whole-buffer text) out without cloning while clearing and
    /// bounding retained capacities.
    pub(crate) fn take_owned_event(&mut self) -> Option<XmlEvent> {
        let kind = std::mem::replace(&mut self.kind, EventKind::Empty);
        let event = match kind {
            EventKind::Empty => {
                self.clear();
                return None;
            },
            EventKind::StartDocument { version, encoding, standalone } => XmlEvent::StartDocument {
                version,
                encoding: encoding.as_str(&self.text).to_owned(),
                standalone,
            },
            EventKind::EndDocument => XmlEvent::EndDocument,
            EventKind::ProcessingInstruction { name, data } => XmlEvent::ProcessingInstruction {
                name: name.as_str(&self.text).to_owned(),
                data: data.map(|s| s.as_str(&self.text).to_owned()),
            },
            EventKind::StartElement { name } => {
                let mut attributes = Vec::with_capacity(self.attrs.len());
                for attr in &self.attrs {
                    attributes.push(OwnedAttribute {
                        name: attr.name.as_name(&self.text).to_owned(),
                        value: attr.value.as_str(&self.text).to_owned(),
                    });
                }
                let namespace = std::mem::replace(&mut self.namespace, Namespace::empty());
                XmlEvent::StartElement {
                    name: name.as_name(&self.text).to_owned(),
                    attributes,
                    namespace,
                }
            },
            EventKind::EndElement { name } => XmlEvent::EndElement {
                name: name.as_name(&self.text).to_owned(),
            },
            EventKind::CData(span) => XmlEvent::CData(self.take_span_string(span)),
            EventKind::Comment(span) => XmlEvent::Comment(self.take_span_string(span)),
            EventKind::Characters(span) => XmlEvent::Characters(self.take_span_string(span)),
            EventKind::Whitespace(span) => XmlEvent::Whitespace(self.take_span_string(span)),
            EventKind::Doctype(span) => XmlEvent::Doctype {
                syntax: self.take_span_string(span),
            },
        };
        self.clear();
        Some(event)
    }
}

/// Borrowed list of attributes belonging to a [`XmlEventRef::StartElement`].
#[derive(Clone, Copy)]
pub struct AttributesRef<'a> {
    text: &'a str,
    attrs: &'a [AttrSpan],
}

impl<'a> AttributesRef<'a> {
    /// Returns the number of attributes.
    #[must_use]
    #[inline]
    pub fn len(&self) -> usize {
        self.attrs.len()
    }

    /// Returns `true` if there are no attributes.
    #[must_use]
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.attrs.is_empty()
    }

    /// Returns an iterator over the borrowed [`Attribute`] values.
    #[must_use]
    #[inline]
    pub fn iter(&self) -> AttributesIter<'a> {
        AttributesIter {
            text: self.text,
            attrs: self.attrs.iter(),
        }
    }
}

impl PartialEq for AttributesRef<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.attrs.len() == other.attrs.len() && self.iter().eq(other.iter())
    }
}

impl Eq for AttributesRef<'_> {}

impl fmt::Debug for AttributesRef<'_> {
    #[cold]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<'a> IntoIterator for AttributesRef<'a> {
    type Item = Attribute<'a>;
    type IntoIter = AttributesIter<'a>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for &AttributesRef<'a> {
    type Item = Attribute<'a>;
    type IntoIter = AttributesIter<'a>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Iterator over borrowed [`Attribute`] values stored in an [`EventBuf`].
#[derive(Clone)]
pub struct AttributesIter<'a> {
    text: &'a str,
    attrs: std::slice::Iter<'a, AttrSpan>,
}

impl fmt::Debug for AttributesIter<'_> {
    #[cold]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.clone()).finish()
    }
}

impl<'a> Iterator for AttributesIter<'a> {
    type Item = Attribute<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.attrs.next().map(|span| Attribute {
            name: span.name.as_name(self.text),
            value: span.value.as_str(self.text),
        })
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.attrs.size_hint()
    }
}

impl DoubleEndedIterator for AttributesIter<'_> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.attrs.next_back().map(|span| Attribute {
            name: span.name.as_name(self.text),
            value: span.value.as_str(self.text),
        })
    }
}

impl ExactSizeIterator for AttributesIter<'_> {}

impl std::iter::FusedIterator for AttributesIter<'_> {}

/// A borrowed view of an XML event backed by an [`EventBuf`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum XmlEventRef<'a> {
    /// Corresponds to [`XmlEvent::StartDocument`].
    StartDocument {
        /// XML version.
        version: XmlVersion,
        /// XML document encoding.
        encoding: &'a str,
        /// XML standalone declaration.
        standalone: Option<bool>,
    },
    /// Corresponds to [`XmlEvent::EndDocument`].
    EndDocument,
    /// Corresponds to [`XmlEvent::ProcessingInstruction`].
    ProcessingInstruction {
        /// Processing instruction target.
        name: &'a str,
        /// Processing instruction content.
        data: Option<&'a str>,
    },
    /// Corresponds to [`XmlEvent::StartElement`].
    StartElement {
        /// Qualified name of the element.
        name: Name<'a>,
        /// Attributes associated with the element.
        attributes: AttributesRef<'a>,
        /// Namespace mappings in scope.
        namespace: &'a Namespace,
    },
    /// Corresponds to [`XmlEvent::EndElement`].
    EndElement {
        /// Qualified name of the element.
        name: Name<'a>,
    },
    /// Corresponds to [`XmlEvent::CData`].
    CData(&'a str),
    /// Corresponds to [`XmlEvent::Comment`].
    Comment(&'a str),
    /// Corresponds to [`XmlEvent::Characters`].
    Characters(&'a str),
    /// Corresponds to [`XmlEvent::Whitespace`].
    Whitespace(&'a str),
    /// Corresponds to [`XmlEvent::Doctype`].
    Doctype {
        /// Everything including `<` and `>`.
        syntax: &'a str,
    },
}

impl XmlEventRef<'_> {
    /// Converts this borrowed event into an owned [`XmlEvent`].
    #[must_use]
    pub fn to_owned(&self) -> XmlEvent {
        match *self {
            Self::StartDocument { version, encoding, standalone } => XmlEvent::StartDocument {
                version,
                encoding: encoding.to_owned(),
                standalone,
            },
            Self::EndDocument => XmlEvent::EndDocument,
            Self::ProcessingInstruction { name, data } => XmlEvent::ProcessingInstruction {
                name: name.to_owned(),
                data: data.map(str::to_owned),
            },
            Self::StartElement { name, attributes, namespace } => XmlEvent::StartElement {
                name: name.to_owned(),
                attributes: attributes.iter().map(|a| a.to_owned()).collect(),
                namespace: namespace.clone(),
            },
            Self::EndElement { name } => XmlEvent::EndElement { name: name.to_owned() },
            Self::CData(data) => XmlEvent::CData(data.to_owned()),
            Self::Comment(data) => XmlEvent::Comment(data.to_owned()),
            Self::Characters(data) => XmlEvent::Characters(data.to_owned()),
            Self::Whitespace(data) => XmlEvent::Whitespace(data.to_owned()),
            Self::Doctype { syntax } => XmlEvent::Doctype { syntax: syntax.to_owned() },
        }
    }
}
