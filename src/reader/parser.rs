//! Contains an implementation of pull-based XML parser.

use crate::common::{is_xml10_char, is_xml11_char, is_xml11_char_not_restricted, is_name_char, is_name_start_char, is_whitespace_char};
use crate::common::{Position, TextPosition, XmlVersion};
use crate::attribute::OwnedAttribute;
use crate::name::OwnedName;
use crate::namespace::{self, Namespace, NamespaceStack};
use crate::reader::config::ParserConfig;
use crate::reader::error::{Error, ImmutableEntitiesError, SyntaxError};
use crate::reader::events::{
    AttrSpan, EventBuf, EventKind, NameSpan, NonEmptySpan, TextSpan, XmlEvent,
    MAX_RETAINED_ATTRS_CAPACITY, MAX_RETAINED_TEXT_CAPACITY,
};
use crate::reader::lexer::{Lexer, Token};
use crate::reader::DoctypeRef;

use std::collections::{HashMap, HashSet};
use std::io::Read;

static STRING_RESERVE_CAPACITY: usize = 20;

macro_rules! gen_takes(
    ($($field:ident -> $method:ident, $t:ty, $def:expr);+) => (
        $(
        impl MarkupData {
            #[inline]
            #[allow(clippy::mem_replace_option_with_none)]
            #[allow(clippy::mem_replace_with_default)]
            fn $method(&mut self) -> $t {
                std::mem::replace(&mut self.$field, $def)
            }
        }
        )+
    )
);

gen_takes!(
    name         -> take_name, String, String::with_capacity(STRING_RESERVE_CAPACITY);

    encoding     -> take_encoding, Option<String>, None;

    element_name -> take_element_name, Option<NameSpan>, None;

    attr_name    -> take_attr_name, Option<NameSpan>, None;
    attr_pos     -> take_attr_pos, Option<TextPosition>, None
);

mod inside_cdata;
mod inside_closing_tag_name;
mod inside_comment;
mod inside_declaration;
mod inside_doctype;
mod inside_opening_tag;
mod inside_processing_instruction;
mod inside_reference;
mod outside_tag;

static DEFAULT_VERSION: XmlVersion = XmlVersion::Version10;
static DEFAULT_STANDALONE: Option<bool> = None;

#[derive(Clone, Copy)]
struct ElementStackEntry {
    name: NameSpan,
    buf_len_before: usize,
}

#[derive(Clone)]
enum FinalResult {
    EndDocument,
    Err(Error),
}

/// Newtype for `XmlEvent` only. If you import this, use `std::result::Result` for other results.
pub type Result = super::Result<XmlEvent>;

/// Internal result type for [`PullParser::next_into`], where the emitted event
/// has been written into an [`EventBuf`].
pub(crate) type EventResult = std::result::Result<(), Error>;

/// Pull-based XML parser.
#[derive(Clone)]
pub(crate) struct PullParser {
    config: ParserConfig,
    lexer: Lexer,
    st: State,
    state_after_reference: State,
    buf: String,
    // Separate scratch space as an optimization avoiding reallocations
    // for parsing qualified names.
    qualified_name_buf: String,

    /// From DTD internal subset
    entities: HashMap<String, String>,
    default_attributes: HashMap<String, Vec<OwnedAttribute>>,
    attlist_element_name: Option<String>,
    attlist_attr_name: Option<OwnedName>,

    nst: NamespaceStack,

    data: MarkupData,
    final_result: Option<FinalResult>,
    /// True when an empty element (`<foo/>`) has emitted `StartElement` and its
    /// matching `EndElement` is still on top of `est` to be emitted next.
    pending_end_element: bool,
    /// Deferred `ProcessingInstruction { name, data: None }` emitted after an
    /// implicit `StartDocument` when a PI precedes the root element.
    pending_pi_name: Option<String>,
    /// Reusable buffer holding the event currently being emitted.
    event_buf: EventBuf,
    est_buf: String,
    est: Vec<ElementStackEntry>,
    pos: Vec<TextPosition>,

    encountered: Encountered,
    inside_whitespace: bool,
    seen_prefix_separator: bool,
    pop_namespace: bool,
    /// The top of `nst` belongs to the element of the event just emitted
    emitted_element_event: bool,
}

// Keeps track when XML declaration can happen
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Encountered {
    None = 0,
    AnyChars, // whitespace before <?xml is not allowed
    Declaration,
    Comment,
    Doctype,
    Element,
}

impl PullParser {
    /// Returns a new parser using the given config.
    #[inline]
    pub fn new(config: impl Into<ParserConfig>) -> Self {
        Self::new_with_config(config.into())
    }

    #[inline]
    fn new_with_config(config: ParserConfig) -> Self {
        let mut lexer = Lexer::new(&config);
        if let Some(enc) = config.override_encoding {
            lexer.set_encoding(enc);
        }

        let mut pos = Vec::with_capacity(16);
        pos.push(TextPosition::new());

        Self {
            config,
            lexer,
            st: State::DocumentStart,
            state_after_reference: State::OutsideTag,
            buf: String::with_capacity(STRING_RESERVE_CAPACITY),
            qualified_name_buf: String::with_capacity(STRING_RESERVE_CAPACITY),
            entities: HashMap::new(),
            default_attributes: HashMap::new(),
            attlist_element_name: None,
            attlist_attr_name: None,
            nst: NamespaceStack::default(),

            data: MarkupData {
                name: String::new(),
                doctype: None,
                doctype_name: None,
                doctype_public_id: None,
                doctype_system_id: None,
                version: None,
                encoding: None,
                standalone: None,
                ref_data: String::new(),
                element_name: None,
                quote: None,
                attr_name: None,
                attr_buf_start: 0,
                attr_val_start: 0,
                attr_pos: None,
                attrs: Vec::with_capacity(8),
                attribute_positions: Vec::with_capacity(8),
            },
            final_result: None,
            pending_end_element: false,
            pending_pi_name: None,
            event_buf: EventBuf::new(),
            est_buf: String::new(),
            est: Vec::new(),
            pos,

            encountered: Encountered::None,
            inside_whitespace: true,
            seen_prefix_separator: false,
            pop_namespace: false,
            emitted_element_event: false,
        }
    }

    /// Checks if this parser ignores the end of stream errors.
    pub fn is_ignoring_end_of_stream(&self) -> bool { self.config.ignore_end_of_stream }

    /// Retrieves the Doctype from the document if any
    #[inline]
    #[deprecated(note = "there is `XmlEvent::Doctype` now")]
    pub fn doctype(&self) -> Option<&str> {
        self.data.doctype.as_deref()
    }

    pub fn doctype_ids(&self) -> Option<DoctypeRef<'_>> {
        Some(DoctypeRef {
            syntax: self.data.doctype.as_deref()?,
            name: self.data.doctype_name.as_deref()?,
            public_id: self.data.doctype_public_id.as_deref(),
            system_id: self.data.doctype_system_id.as_deref(),
        })
    }

    pub fn declared_namespaces(&self) -> Option<&Namespace> {
        // The namespace stack is pushed when an element starts and popped only when
        // the next event is pulled after its `EndElement`, so its top describes the
        // element just reported. In between it may hold a partially parsed namespace
        // of an element that hasn't been reported yet.
        self.emitted_element_event.then(|| self.nst.peek())
    }

    #[inline(never)]
    fn set_encountered(&mut self, new_encounter: Encountered) -> Option<EventResult> {
        if new_encounter <= self.encountered {
            return None;
        }
        let prev_enc = self.encountered;
        self.encountered = new_encounter;

        // If declaration was not parsed and we have encountered an element,
        // emit this declaration as the next event.
        if prev_enc == Encountered::None {
            self.push_pos();
            let Some(encoding) = self.event_buf.push_display(self.lexer.encoding()) else {
                return Some(self.error(SyntaxError::ExceededConfiguredLimit));
            };
            self.event_buf.kind = EventKind::StartDocument {
                version: DEFAULT_VERSION,
                encoding,
                standalone: DEFAULT_STANDALONE,
            };
            Some(Ok(()))
        } else {
            None
        }
    }

    #[inline]
    pub fn add_entities<S: Into<String>, T: Into<String>>(&mut self, entities: impl IntoIterator<Item=(S, T)>) -> std::result::Result<(), ImmutableEntitiesError> {
        if self.data.standalone == Some(true) {
            return Err(ImmutableEntitiesError::StandaloneDocument);
        }
        if self.encountered == Encountered::Element {
            return Err(ImmutableEntitiesError::ElementEncountered);
        }
        self.config.extra_entities.extend(entities.into_iter().map(|(k, v)| (k.into(), v.into())));
        Ok(())
    }
}

impl Position for PullParser {
    /// Returns the position of the last event produced by the parser
    #[inline]
    fn position(&self) -> TextPosition {
        self.pos.first().copied().unwrap_or_else(TextPosition::new)
    }
}

#[derive(Copy, Clone, PartialEq, Debug)]
pub(crate) enum State {
    OutsideTag,
    InsideOpeningTag(OpeningTagSubstate),
    InsideClosingTag(ClosingTagSubstate),
    InsideProcessingInstruction(ProcessingInstructionSubstate),
    InsideComment,
    InsideCData,
    InsideDeclaration(DeclarationSubstate),
    InsideDoctype(DoctypeSubstate),
    InsideReference,
    DocumentStart,
}

#[derive(Copy, Clone, PartialEq, Debug)]
pub(crate) enum DoctypeSubstate {
    BeforeDoctypeName,
    DoctypeName,
    Outside,
    // PUBLIC ... SYSTEM... public and system literal parts.
    ExternalIdKeyword,
    BeforeSystemLiteral,
    SystemLiteral,
    BeforePubId,
    PubId,
    // Internal Subset related bits, parts inside [...].
    InternalSubset,
    String,
    InsideName,
    BeforeEntityName,
    EntityName,
    BeforeEntityValue,
    EntityValue,
    NumericReferenceStart,
    NumericReference,
    /// expansion
    PEReferenceInValue,
    PEReferenceInDtd,
    /// name definition
    PEReferenceDefinitionStart,
    PEReferenceDefinition,
    PI(ProcessingInstructionSubstate),
    SkipDeclaration,
    Comment,
    AttlistElementName,
    AttlistInside,
    AttlistAttributeName,
    AttlistType,
    AttlistDefaultDeclKeyword,
    AttlistDefaultValue,
}

#[derive(Copy, Clone, PartialEq, Debug)]
pub(crate) enum OpeningTagSubstate {
    InsideName,

    InsideTag,

    InsideAttributeName,
    AfterAttributeName,

    InsideAttributeValue,
    AfterAttributeValue,
}

#[derive(Copy, Clone, PartialEq, Debug)]
pub(crate) enum ClosingTagSubstate {
    CTInsideName,
    CTAfterName,
}

#[derive(Copy, Clone, PartialEq, Debug)]
pub(crate) enum ProcessingInstructionSubstate {
    PIReadingName,
    PIReadingData,
}

#[derive(Copy, Clone, PartialEq, Debug)]
pub(crate) enum DeclarationSubstate {
    BeforeVersion,
    InsideVersion,
    AfterVersion,

    InsideVersionValue,
    AfterVersionValue,

    BeforeEncoding,
    InsideEncoding,
    AfterEncoding,

    InsideEncodingValue,
    AfterEncodingValue,

    BeforeStandaloneDecl,
    InsideStandaloneDecl,
    AfterStandaloneDecl,

    InsideStandaloneDeclValue,
    AfterStandaloneDeclValue,
}

#[derive(Copy, Clone, PartialEq, Debug)]
enum QualifiedNameTarget {
    Attribute,
    OpeningTag,
    ClosingTag,
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum QuoteToken {
    SingleQuoteToken,
    DoubleQuoteToken,
}

impl QuoteToken {
    #[inline]
    fn from_token(t: Token) -> Option<Self> {
        match t {
            Token::SingleQuote => Some(Self::SingleQuoteToken),
            Token::DoubleQuote => Some(Self::DoubleQuoteToken),
            _ => {
                debug_assert!(false);
                None
            },
        }
    }

    const fn as_token(self) -> Token {
        match self {
            Self::SingleQuoteToken => Token::SingleQuote,
            Self::DoubleQuoteToken => Token::DoubleQuote,
        }
    }
}

#[derive(Clone)]
struct MarkupData {
    name: String,     // used for processing instruction name
    ref_data: String,  // used for reference content

    doctype: Option<String>, // keeps a copy of the original doctype
    doctype_name: Option<Box<str>>,
    doctype_public_id: Option<Box<str>>,
    doctype_system_id: Option<Box<str>>,
    version: Option<XmlVersion>,  // used for XML declaration version
    encoding: Option<String>,  // used for XML declaration encoding
    standalone: Option<bool>,  // used for XML declaration standalone parameter

    element_name: Option<NameSpan>,  // used for element name (spans into PullParser::buf)

    quote: Option<QuoteToken>,  // used to hold opening quote for attribute value
    attr_name: Option<NameSpan>,  // used to hold attribute name (spans into PullParser::buf)
    attr_buf_start: usize,  // start offset in PullParser::buf for current attribute
    attr_val_start: usize,  // start offset in PullParser::buf for current attribute value
    attr_pos: Option<TextPosition>, // used to hold attribute name start position
    attrs: Vec<AttrSpan>,   // used to hold all accumulated attributes (spans into PullParser::buf)
    attribute_positions: Vec<TextPosition>, // used to hold all accumulated attributes start positions
}

impl MarkupData {
    #[inline]
    fn clear_ref_data(&mut self) {
        self.ref_data.clear();
        if self.ref_data.capacity() > MAX_RETAINED_TEXT_CAPACITY {
            self.ref_data.shrink_to(MAX_RETAINED_TEXT_CAPACITY);
        }
    }

    #[inline]
    fn take_ref_data(&mut self) -> String {
        let res = self.ref_data.clone();
        self.clear_ref_data();
        res
    }
}

impl PullParser {
    /// Returns next event read from the given buffer.
    ///
    /// This method should be always called with the same buffer. If you call it
    /// providing different buffers each time, the result will be undefined.
    pub fn next<R: Read>(&mut self, r: &mut R) -> Result {
        self.next_event(r)?;
        Ok(self.event_buf.take_owned_event().expect("next_event populates event_buf on Ok"))
    }

    /// Reads the next event into `out`, reusing its internal storage to avoid
    /// per-event heap allocations.
    pub fn next_into<R: Read>(&mut self, r: &mut R, out: &mut EventBuf) -> EventResult {
        std::mem::swap(&mut self.event_buf, out);
        let res = self.next_event(r);
        std::mem::swap(&mut self.event_buf, out);
        res
    }

    /// Reads the next event into `self.event_buf`, reusing its internal storage
    /// to avoid per-event heap allocations.
    fn next_event<R: Read>(&mut self, r: &mut R) -> EventResult {
        self.event_buf.clear();

        // Every event invalidates it; only element events are emitted while the
        // element's own namespace declarations are on top of `nst`.
        self.emitted_element_event = false;

        if let Some(ref final_res) = self.final_result {
            return match final_res {
                FinalResult::EndDocument => {
                    self.event_buf.kind = EventKind::EndDocument;
                    Ok(())
                },
                FinalResult::Err(err) => Err(err.clone()),
            };
        }

        if self.pending_end_element {
            self.pending_end_element = false;
            if let Some(entry) = self.est.pop() {
                let name = self.event_buf.push_name(entry.name.as_name(&self.est_buf));
                self.pop_element_stack_buf(entry.buf_len_before);
                let Some(name) = name else {
                    self.event_buf.clear();
                    return self.set_final_error(Error::syntax(
                        SyntaxError::ExceededConfiguredLimit.to_cow(),
                        self.lexer.position(),
                    ));
                };
                self.emitted_element_event = true;
                self.event_buf.kind = EventKind::EndElement { name };
                return Ok(());
            }
        }

        if let Some(pi_name) = self.pending_pi_name.take() {
            let Some(name) = self.event_buf.push_str(&pi_name) else {
                self.event_buf.clear();
                return self.set_final_error(Error::syntax(
                    SyntaxError::ExceededConfiguredLimit.to_cow(),
                    self.lexer.position(),
                ));
            };
            self.event_buf.kind = EventKind::ProcessingInstruction { name, data: None };
            return Ok(());
        }

        if self.pop_namespace {
            self.pop_namespace = false;
            self.nst.pop();
        }

        loop {
            debug_assert!(!self.pending_end_element);
            debug_assert!(self.pending_pi_name.is_none());
            debug_assert!(!self.pop_namespace);

            // While lexer gives us Ok(maybe_token) -- we loop.
            // Upon having a complete XML-event -- we return from the whole function.
            match self.lexer.next_token(r) {
                Ok(Token::Eof) => {
                    // Forward pos to the lexer head
                    self.next_pos();
                    return self.handle_eof();
                },
                Ok(token) => match self.dispatch_token(token) {
                    None => continue,
                    Some(Ok(())) => {
                        self.next_pos();
                        self.emitted_element_event = matches!(
                            self.event_buf.kind,
                            EventKind::StartElement { .. } | EventKind::EndElement { .. }
                        );
                        return Ok(());
                    },
                    Some(Err(xml_error)) => {
                        self.event_buf.clear();
                        self.next_pos();
                        return self.set_final_error(xml_error);
                    },
                },
                Err(lexer_error) => {
                    self.event_buf.clear();
                    self.next_pos();
                    if self.config.ignore_end_of_stream {
                        self.lexer.reset_eof_handled();
                        return Err(lexer_error);
                    }
                    return self.set_final_error(lexer_error);
                },
            }
        }
    }

    /// Handle end of stream
    #[cold]
    fn handle_eof(&mut self) -> EventResult {
        if self.depth() == 0 {
            if self.encountered == Encountered::Element && self.st == State::OutsideTag {  // all is ok
                self.final_result = Some(FinalResult::EndDocument);
                self.event_buf.kind = EventKind::EndDocument;
                Ok(())
            } else if self.config.ignore_end_of_stream {
                self.final_result = None;
                self.lexer.reset_eof_handled();
                if self.encountered < Encountered::Element {
                    self.error(SyntaxError::NoRootElement)
                } else {
                    self.error(SyntaxError::UnexpectedEof)
                }
            } else if self.encountered < Encountered::Element {
                let err = Error::syntax(SyntaxError::NoRootElement.to_cow(), self.lexer.position());
                self.set_final_error(err)
            } else {  // self.st != State::OutsideTag
                let err = Error::syntax(SyntaxError::UnexpectedEof.to_cow(), self.lexer.position());
                self.set_final_error(err)
            }
        } else if self.config.ignore_end_of_stream {
            self.final_result = None;
            self.lexer.reset_eof_handled();
            self.error(SyntaxError::UnbalancedRootElement)
        } else {
            let err = Error::syntax(SyntaxError::UnbalancedRootElement.to_cow(), self.lexer.position());
            self.set_final_error(err)
        }
    }

    // This function is to be called when a terminal error is reached.
    #[inline]
    fn set_final_error(&mut self, err: Error) -> EventResult {
        self.final_result = Some(FinalResult::Err(err.clone()));
        Err(err)
    }

    #[cold]
    #[allow(clippy::needless_pass_by_value)]
    fn error(&self, e: SyntaxError) -> EventResult {
        Err(Error::syntax(e.to_cow(), self.lexer.position()))
    }

    #[cold]
    #[allow(clippy::needless_pass_by_value)]
    fn error_at(e: SyntaxError, pos: TextPosition) -> EventResult {
        Err(Error::syntax(e.to_cow(), pos))
    }

    #[inline]
    fn next_pos(&mut self) {
        // unfortunately calls to next_pos will never be perfectly balanced with push_pos,
        // at very least because parse errors and EOF can happen unexpectedly without a prior push.
        if !self.pos.is_empty() {
            if self.pos.len() > 1 {
                self.pos.remove(0);
            } else {
                self.pos[0] = self.lexer.position();
            }
        }
    }

    #[inline]
    #[track_caller]
    fn push_pos(&mut self) {
        debug_assert!(self.pos.len() != self.pos.capacity(), "You've found a bug in xml-rs, caused by calls to push_pos() in states that don't end up emitting events.
            This case is ignored in release mode, and merely causes document positions to be out of sync.
            Please file a bug and include the XML document that triggers this assert.");

        // it has capacity preallocated for more than it ever needs, so this reduces code size
        if self.pos.len() != self.pos.capacity() {
            self.pos.push(self.lexer.position());
        } else if self.pos.len() > 1 {
            self.pos.remove(0); // this mitigates the excessive push_pos() call
        }
    }

    #[inline(never)]
    fn dispatch_token(&mut self, t: Token) -> Option<EventResult> {
        match self.st {
            State::OutsideTag                     => self.outside_tag(t),
            State::InsideOpeningTag(s)            => self.inside_opening_tag(t, s),
            State::InsideClosingTag(s)            => self.inside_closing_tag_name(t, s),
            State::InsideReference                => self.inside_reference(t),
            State::InsideComment                  => self.inside_comment(t),
            State::InsideCData                    => self.inside_cdata(t),
            State::InsideProcessingInstruction(s) => self.inside_processing_instruction(t, s),
            State::InsideDoctype(s)               => self.inside_doctype(t, s),
            State::InsideDeclaration(s)           => self.inside_declaration(t, s),
            State::DocumentStart                  => self.document_start(t),
        }
    }

    #[inline]
    fn depth(&self) -> usize {
        self.est.len()
    }

    #[inline]
    fn buf_has_data(&self) -> bool {
        !self.buf.is_empty()
    }

    #[inline]
    fn take_buf(&mut self) -> String {
        let res = self.buf.clone();
        self.buf.clear();
        res
    }

    #[inline]
    fn take_buf_boxed(&mut self) -> Box<str> {
        let res = self.buf.as_str().into();
        self.buf.clear();
        res
    }

    #[inline]
    fn emit_buf(&mut self, make_kind: impl FnOnce(TextSpan) -> EventKind) -> Option<EventResult> {
        let Some(span) = TextSpan::try_new(0, self.buf.len()) else {
            return Some(self.error(SyntaxError::ExceededConfiguredLimit));
        };
        std::mem::swap(&mut self.buf, &mut self.event_buf.text);
        self.event_buf.kind = make_kind(span);
        Some(Ok(()))
    }

    #[inline]
    #[allow(clippy::wrong_self_convention)]
    fn into_state(&mut self, st: State, ev: Option<EventResult>) -> Option<EventResult> {
        self.st = st;
        ev
    }

    #[inline]
    #[allow(clippy::wrong_self_convention)]
    fn into_state_continue(&mut self, st: State) -> Option<EventResult> {
        self.into_state(st, None)
    }

    #[inline]
    #[allow(clippy::wrong_self_convention)]
    fn into_state_emit(&mut self, st: State, ev: EventResult) -> Option<EventResult> {
        self.into_state(st, Some(ev))
    }

    #[inline]
    fn parse_qualified_name_spans(s: &str) -> std::result::Result<(TextSpan, Option<TextSpan>), ()> {
        if let Some(colon) = s.find(':') {
            let prefix_part = &s[..colon];
            let rest = &s[colon + 1..];
            if !prefix_part.is_empty() && !rest.is_empty() && !rest.contains(':') {
                let local = TextSpan::try_new(colon + 1, s.len()).ok_or(())?;
                let prefix = TextSpan::try_new(0, colon).ok_or(())?;
                Ok((local, Some(prefix)))
            } else {
                Err(())
            }
        } else if !s.is_empty() {
            Ok((TextSpan::try_new(0, s.len()).ok_or(())?, None))
        } else {
            Err(())
        }
    }

    #[inline(always)]
    fn push_qualified_name_to_buf(&mut self, local: TextSpan, prefix: Option<TextSpan>) -> Option<NameSpan> {
        let local_start = self.buf.len();
        self.buf.push_str(local.as_str(&self.qualified_name_buf));
        let local_name = NonEmptySpan::new(local_start, self.buf.len())?;
        let prefix = match prefix {
            Some(p) => {
                let start = self.buf.len();
                self.buf.push_str(p.as_str(&self.qualified_name_buf));
                Some(NonEmptySpan::new(start, self.buf.len())?)
            },
            None => None,
        };
        Some(NameSpan { local_name, prefix, namespace: None })
    }

    #[inline]
    fn push_element_stack(&mut self, name: NameSpan) -> bool {
        let buf_len_before = self.est_buf.len();
        let local_start = self.est_buf.len();
        self.est_buf.push_str(name.local_name.as_str(&self.buf));
        let Some(local_name) = NonEmptySpan::new(local_start, self.est_buf.len()) else {
            self.est_buf.truncate(buf_len_before);
            return false;
        };
        let prefix = match name.prefix {
            Some(s) => {
                let start = self.est_buf.len();
                self.est_buf.push_str(s.as_str(&self.buf));
                match NonEmptySpan::new(start, self.est_buf.len()) {
                    Some(span) => Some(span),
                    None => {
                        self.est_buf.truncate(buf_len_before);
                        return false;
                    },
                }
            },
            None => None,
        };
        let namespace = match name.namespace {
            Some(s) => {
                let start = self.est_buf.len();
                self.est_buf.push_str(s.as_str(&self.buf));
                match NonEmptySpan::new(start, self.est_buf.len()) {
                    Some(span) => Some(span),
                    None => {
                        self.est_buf.truncate(buf_len_before);
                        return false;
                    },
                }
            },
            None => None,
        };
        self.est.push(ElementStackEntry {
            name: NameSpan { local_name, prefix, namespace },
            buf_len_before,
        });
        true
    }

    #[inline]
    fn pop_element_stack_buf(&mut self, buf_len_before: usize) {
        self.est_buf.truncate(buf_len_before);
        if self.est_buf.len() <= MAX_RETAINED_TEXT_CAPACITY / 2
            && self.est_buf.capacity() > MAX_RETAINED_TEXT_CAPACITY
        {
            self.est_buf.shrink_to(MAX_RETAINED_TEXT_CAPACITY);
        }
    }

    /// Dispatches tokens in order to process qualified name. If qualified name cannot be parsed,
    /// an error is returned.
    ///
    /// # Parameters
    /// * `t`       --- next token;
    /// * `on_name` --- a callback which is executed when whitespace is encountered.
    fn read_qualified_name<F>(
        &mut self,
        t: Token,
        target: QualifiedNameTarget,
        on_name: F,
    ) -> Option<EventResult>
      where F: Fn(&mut Self, Token, TextSpan, Option<TextSpan>) -> Option<EventResult> {

        let try_consume_name = move |this: &mut Self, t| {

            let has_colon = this.seen_prefix_separator;
            this.seen_prefix_separator = false;
            let parsed = if !has_colon {
                if !this.qualified_name_buf.is_empty() {
                    TextSpan::try_new(0, this.qualified_name_buf.len())
                        .map(|local| (local, None))
                        .ok_or(())
                } else {
                    Err(())
                }
            } else {
                Self::parse_qualified_name_spans(&this.qualified_name_buf)
            };
            let result = match parsed {
                Ok((local, prefix)) => on_name(this, t, local, prefix),
                Err(()) => Some(this.error(SyntaxError::InvalidQualifiedName(this.qualified_name_buf.as_str().into()))),
            };
            this.qualified_name_buf.clear();
            result
        };

        match t {
            // There can be only one colon, and not as the first character
            Token::Character(':') if !self.qualified_name_buf.is_empty() && !self.seen_prefix_separator => {
                self.qualified_name_buf.push(':');
                self.seen_prefix_separator = true;
                None
            },

            Token::Character(c) if c != ':' && (self.qualified_name_buf.is_empty() && is_name_start_char(c) ||
                                          !self.qualified_name_buf.is_empty() && is_name_char(c)) => {
                if self.qualified_name_buf.len() > self.config.max_name_length {
                    return Some(self.error(SyntaxError::ExceededConfiguredLimit));
                }
                self.qualified_name_buf.push(c);
                None
            },

            Token::EqualsSign if target == QualifiedNameTarget::Attribute => try_consume_name(self, t),

            Token::EmptyTagEnd if target == QualifiedNameTarget::OpeningTag => try_consume_name(self, t),

            Token::TagEnd if target == QualifiedNameTarget::OpeningTag ||
                      target == QualifiedNameTarget::ClosingTag => try_consume_name(self, t),

            Token::Character(c) if is_whitespace_char(c) => try_consume_name(self, t),

            _ => Some(self.error(SyntaxError::UnexpectedQualifiedName(t))),
        }
    }

    /// Dispatches tokens in order to process attribute value.
    ///
    /// # Parameters
    /// * `t`        --- next token;
    /// * `on_value` --- a callback which is called when terminating quote is encountered.
    fn read_attribute_value<F>(&mut self, t: Token, on_value: F) -> Option<EventResult>
      where F: Fn(&mut Self, TextSpan) -> Option<EventResult> {
        match t {
            Token::Character(c) if self.data.quote.is_none() && is_whitespace_char(c) => None, // skip leading whitespace

            Token::DoubleQuote | Token::SingleQuote => match self.data.quote {
                None => {  // Entered attribute value
                    self.data.quote = QuoteToken::from_token(t);
                    self.data.attr_val_start = self.buf.len();
                    None
                },
                Some(q) if q.as_token() == t => {
                    self.data.quote = None;
                    let Some(value_span) = TextSpan::try_new(self.data.attr_val_start, self.buf.len()) else {
                        return Some(self.error(SyntaxError::ExceededConfiguredLimit));
                    };
                    on_value(self, value_span)
                },
                _ => {
                    if let Token::Character(c) = t {
                        if !self.is_valid_xml_char_not_restricted(c) {
                            return Some(self.error(SyntaxError::InvalidCharacterEntity(c as u32)));
                        }
                    }
                    if self.buf.len() - self.data.attr_val_start > self.config.max_attribute_length {
                        return Some(self.error(SyntaxError::ExceededConfiguredLimit));
                    }
                    t.push_to_string(&mut self.buf);
                    None
                },
            },

            Token::ReferenceStart if self.data.quote.is_some() => {
                self.state_after_reference = self.st;
                self.into_state_continue(State::InsideReference)
            },

            Token::OpeningTagStart | Token::ProcessingInstructionStart => {
                Some(self.error(SyntaxError::UnexpectedOpeningTag))
            },

            Token::Character(c) if !self.is_valid_xml_char_not_restricted(c) => {
                Some(self.error(SyntaxError::InvalidCharacterEntity(c as u32)))
            },

            // Every character except " and ' and < is okay
            _ if self.data.quote.is_some() => {
                if self.buf.len() - self.data.attr_val_start > self.config.max_attribute_length {
                    return Some(self.error(SyntaxError::ExceededConfiguredLimit));
                }
                match t {
                    Token::Character(c) if is_whitespace_char(c) => self.buf.push(' '),
                    _ => t.push_to_string(&mut self.buf),
                }
                None
            },

            _ => Some(self.error(SyntaxError::UnexpectedToken(t))),
        }
    }

    fn emit_start_element(&mut self, emit_end_element: bool) -> Option<EventResult> {
        let mut name = self.data.take_element_name()?;

        // Apply default attributes defined in DTD ATTLIST declarations for this element.
        if !self.default_attributes.is_empty() {
            let defaults = if let Some(pfx) = name.prefix {
                self.qualified_name_buf.clear();
                self.qualified_name_buf.push_str(pfx.as_str(&self.buf));
                self.qualified_name_buf.push(':');
                self.qualified_name_buf.push_str(name.local_name.as_str(&self.buf));
                self.default_attributes.get(&self.qualified_name_buf)
            } else {
                self.default_attributes.get(name.local_name.as_str(&self.buf))
            };
            if let Some(defaults) = defaults {
                for default_attr in defaults {
                    let is_present = self.data.attrs.iter().any(|attr| {
                        attr.name.local_name.as_str(&self.buf) == default_attr.name.local_name
                            && attr.name.prefix.map(|s| s.as_str(&self.buf))
                                == default_attr.name.prefix.as_deref()
                    });
                    if !is_present {
                        if default_attr.name.prefix.as_deref() == Some(namespace::NS_XMLNS_PREFIX) {
                            self.nst.put(default_attr.name.local_name.clone(), default_attr.value.clone());
                        } else if default_attr.name.prefix.is_none() && default_attr.name.local_name == namespace::NS_XMLNS_PREFIX {
                            self.nst.put(namespace::NS_NO_PREFIX, default_attr.value.clone());
                        } else {
                            if self.data.attrs.len() >= self.config.max_attributes {
                                let pos = self.lexer.position();
                                return Some(Self::error_at(SyntaxError::ExceededConfiguredLimit, pos));
                            }
                            let local_start = self.buf.len();
                            self.buf.push_str(&default_attr.name.local_name);
                            let Some(local_name) = NonEmptySpan::new(local_start, self.buf.len()) else {
                                let pos = self.lexer.position();
                                return Some(Self::error_at(SyntaxError::ExceededConfiguredLimit, pos));
                            };
                            let prefix = match default_attr.name.prefix.as_deref() {
                                Some(p) => {
                                    let start = self.buf.len();
                                    self.buf.push_str(p);
                                    match NonEmptySpan::new(start, self.buf.len()) {
                                        Some(span) => Some(span),
                                        None => {
                                            let pos = self.lexer.position();
                                            return Some(Self::error_at(SyntaxError::ExceededConfiguredLimit, pos));
                                        },
                                    }
                                },
                                None => None,
                            };
                            let val_start = self.buf.len();
                            self.buf.push_str(&default_attr.value);
                            let Some(value) = TextSpan::try_new(val_start, self.buf.len()) else {
                                let pos = self.lexer.position();
                                return Some(Self::error_at(SyntaxError::ExceededConfiguredLimit, pos));
                            };
                            self.data.attrs.push(AttrSpan {
                                name: NameSpan { local_name, prefix, namespace: None },
                                value,
                            });
                            self.data.attribute_positions.push(self.lexer.position());
                        }
                    }
                }
            }
            self.qualified_name_buf.clear();
        }

        // check whether the name prefix is bound and fix its namespace
        let elem_prefix = name.prefix.map_or(namespace::NS_NO_PREFIX, |s| s.as_str(&self.buf));
        match self.nst.get(elem_prefix) {
            Some("") => name.namespace = None, // default namespace
            Some(ns) => {
                let start = self.buf.len();
                self.buf.push_str(ns);
                let Some(span) = NonEmptySpan::new(start, self.buf.len()) else {
                    return Some(self.error(SyntaxError::ExceededConfiguredLimit));
                };
                name.namespace = Some(span);
            },
            None => {
                let err_name = name.as_name(&self.buf).to_string();
                return Some(self.error(SyntaxError::UnboundElementPrefix(err_name.into())));
            },
        }

        // Fix attribute namespaces
        for i in 0..self.data.attrs.len() {
            if let Some(pfx) = self.data.attrs[i].name.prefix {
                let pfx_str = pfx.as_str(&self.buf);
                match self.nst.get(pfx_str) {
                    Some("") => self.data.attrs[i].name.namespace = None, // default namespace
                    Some(ns) => {
                        let start = self.buf.len();
                        self.buf.push_str(ns);
                        let Some(span) = NonEmptySpan::new(start, self.buf.len()) else {
                            let pos = self.data.attribute_positions[i];
                            return Some(Self::error_at(SyntaxError::ExceededConfiguredLimit, pos));
                        };
                        self.data.attrs[i].name.namespace = Some(span);
                    },
                    None => {
                        let err_name = self.data.attrs[i].name.as_name(&self.buf).to_string();
                        let pos = self.data.attribute_positions[i];
                        return Some(Self::error_at(SyntaxError::UnboundAttribute(err_name.into()), pos));
                    },
                }
            }
        }

        // check for duplicates (namespace-aware)
        if let Some(idx) = Self::find_duplicate_attribute(&self.buf, &self.data.attrs) {
            let err_name = self.data.attrs[idx].name.as_name(&self.buf).to_string();
            let pos = self.data.attribute_positions[idx];
            return Some(Self::error_at(SyntaxError::RedefinedAttribute(err_name.into()), pos));
        }

        self.data.attribute_positions.clear();
        if self.data.attribute_positions.capacity() > MAX_RETAINED_ATTRS_CAPACITY {
            self.data.attribute_positions.shrink_to(MAX_RETAINED_ATTRS_CAPACITY);
        }

        if !self.push_element_stack(name) {
            return Some(self.error(SyntaxError::ExceededConfiguredLimit));
        }
        if emit_end_element {
            self.pop_namespace = true;
            self.pending_end_element = true;
        }
        self.event_buf.namespace = self.nst.squash();
        std::mem::swap(&mut self.buf, &mut self.event_buf.text);
        std::mem::swap(&mut self.data.attrs, &mut self.event_buf.attrs);
        self.event_buf.kind = EventKind::StartElement { name };
        self.into_state_emit(State::OutsideTag, Ok(()))
    }

    fn emit_end_element(&mut self) -> Option<EventResult> {
        let mut name = self.data.take_element_name()?;

        // check whether the name prefix is bound and fix its namespace
        let elem_prefix = name.prefix.map_or(namespace::NS_NO_PREFIX, |s| s.as_str(&self.buf));
        match self.nst.get(elem_prefix) {
            Some("") => name.namespace = None, // default namespace
            Some(ns) => {
                let start = self.buf.len();
                self.buf.push_str(ns);
                let Some(span) = NonEmptySpan::new(start, self.buf.len()) else {
                    return Some(self.error(SyntaxError::ExceededConfiguredLimit));
                };
                name.namespace = Some(span);
            },
            None => {
                let err_name = name.as_name(&self.buf).to_string();
                return Some(self.error(SyntaxError::UnboundElementPrefix(err_name.into())));
            },
        }

        let op_entry = self.est.pop()?;

        if name.as_name(&self.buf) == op_entry.name.as_name(&self.est_buf) {
            self.pop_element_stack_buf(op_entry.buf_len_before);
            self.pop_namespace = true;
            std::mem::swap(&mut self.buf, &mut self.event_buf.text);
            self.event_buf.kind = EventKind::EndElement { name };
            self.into_state_emit(State::OutsideTag, Ok(()))
        } else {
            let msg = format!("{} != {}", name.as_name(&self.buf), op_entry.name.as_name(&self.est_buf));
            self.pop_element_stack_buf(op_entry.buf_len_before);
            Some(self.error(SyntaxError::UnexpectedClosingTag(msg.into())))
        }
    }

    fn find_duplicate_attribute(buf: &str, attributes: &[AttrSpan]) -> Option<usize> {
        if attributes.len() >= 16 {
            let mut seen = HashSet::with_capacity(attributes.len());
            attributes.iter().enumerate().find(|(_, attr)| {
                !seen.insert((attr.name.namespace.map(|s| s.as_str(buf)), attr.name.local_name.as_str(buf)))
            }).map(|(i, _)| i)
        } else {
            // Linear search for duplicates for small number of attributes.
            attributes.iter().enumerate().find(|&(i, attr)| {
                let identity = (attr.name.namespace.map(|s| s.as_str(buf)), attr.name.local_name.as_str(buf));
                attributes[..i].iter().any(|prev| {
                    identity == (prev.name.namespace.map(|s| s.as_str(buf)), prev.name.local_name.as_str(buf))
                })
            }).map(|(i, _)| i)
        }
    }

    #[inline]
    fn is_valid_xml_char(&self, c: char) -> bool {
        if Some(XmlVersion::Version11) == self.data.version {
            is_xml11_char(c)
        } else {
            is_xml10_char(c)
        }
    }

    #[inline]
    fn is_valid_xml_char_not_restricted(&self, c: char) -> bool {
        if Some(XmlVersion::Version11) == self.data.version {
            is_xml11_char_not_restricted(c)
        } else {
            is_xml10_char(c)
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::attribute::OwnedAttribute;
    use crate::common::TextPosition;
    use crate::name::OwnedName;
    use crate::reader::events::XmlEvent;
    use crate::reader::parser::PullParser;
    use crate::reader::ParserConfig;
    use std::io::BufReader;

    fn new_parser() -> PullParser {
        PullParser::new(ParserConfig::new())
    }

    macro_rules! expect_event(
        ($r:expr, $p:expr, $t:pat) => (
            match $p.next(&mut $r) {
                $t => {}
                e => panic!("Unexpected event: {e:?}\nExpected: {}", stringify!($t))
            }
        );
        ($r:expr, $p:expr, $t:pat => $c:expr ) => (
            match $p.next(&mut $r) {
                $t if $c => {}
                e => panic!("Unexpected event: {e:?}\nExpected: {} if {}", stringify!($t), stringify!($c))
            }
        )
    );

    macro_rules! test_data(
        ($d:expr) => ({
            static DATA: &'static str = $d;
            let r = BufReader::new(DATA.as_bytes());
            let p = new_parser();
            (r, p)
        })
    );

    #[test]
    fn issue_3_semicolon_in_attribute_value() {
        let (mut r, mut p) = test_data!(r#"
            <a attr="zzz;zzz" />
        "#);

        expect_event!(r, p, Ok(XmlEvent::StartDocument { .. }));
        expect_event!(r, p, Ok(XmlEvent::StartElement { ref name, ref attributes, ref namespace }) =>
            *name == OwnedName::local("a") &&
             attributes.len() == 1 &&
             attributes[0] == OwnedAttribute::new(OwnedName::local("attr"), "zzz;zzz") &&
             namespace.is_essentially_empty()
        );
        expect_event!(r, p, Ok(XmlEvent::EndElement { ref name }) => *name == OwnedName::local("a"));
        expect_event!(r, p, Ok(XmlEvent::EndDocument));
    }

    #[test]
    fn issue_140_entity_reference_inside_tag() {
        let (mut r, mut p) = test_data!(r"
            <bla>&#9835;</bla>
        ");

        expect_event!(r, p, Ok(XmlEvent::StartDocument { .. }));
        expect_event!(r, p, Ok(XmlEvent::StartElement { ref name, .. }) => *name == OwnedName::local("bla"));
        expect_event!(r, p, Ok(XmlEvent::Characters(ref s)) => s == "\u{266b}");
        expect_event!(r, p, Ok(XmlEvent::EndElement { ref name, .. }) => *name == OwnedName::local("bla"));
        expect_event!(r, p, Ok(XmlEvent::EndDocument));
    }

    #[test]
    fn issue_220_comment() {
        let (mut r, mut p) = test_data!(r"<x><!-- <!--></x>");
        expect_event!(r, p, Ok(XmlEvent::StartDocument { .. }));
        expect_event!(r, p, Ok(XmlEvent::StartElement { .. }));
        expect_event!(r, p, Ok(XmlEvent::EndElement { .. }));
        expect_event!(r, p, Ok(XmlEvent::EndDocument));

        let (mut r, mut p) = test_data!(r"<x><!-- <!---></x>");
        expect_event!(r, p, Ok(XmlEvent::StartDocument { .. }));
        expect_event!(r, p, Ok(XmlEvent::StartElement { .. }));
        expect_event!(r, p, Err(_)); // ---> is forbidden in comments

        let (mut r, mut p) = test_data!(r"<x><!--<text&x;> <!--></x>");
        p.config.ignore_comments = false;
        expect_event!(r, p, Ok(XmlEvent::StartDocument { .. }));
        expect_event!(r, p, Ok(XmlEvent::StartElement { .. }));
        expect_event!(r, p, Ok(XmlEvent::Comment(s)) => s == "<text&x;> <!");
        expect_event!(r, p, Ok(XmlEvent::EndElement { .. }));
        expect_event!(r, p, Ok(XmlEvent::EndDocument));
    }

    #[test]
    fn malformed_declaration_attrs() {
        let (mut r, mut p) = test_data!(r#"<?xml version x="1.0"?>"#);
        expect_event!(r, p, Err(_));

        let (mut r, mut p) = test_data!(r#"<?xml version="1.0" version="1.0"?>"#);
        expect_event!(r, p, Err(_));

        let (mut r, mut p) = test_data!(r#"<?xml version="1.0"encoding="utf-8"?>"#);
        expect_event!(r, p, Err(_));

        let (mut r, mut p) = test_data!(r#"<?xml version="1.0"standalone="yes"?>"#);
        expect_event!(r, p, Err(_));

        let (mut r, mut p) = test_data!(r#"<?xml version="1.0" encoding="utf-8"standalone="yes"?>"#);
        expect_event!(r, p, Err(_));
    }

    #[test]
    fn opening_tag_in_attribute_value() {
        use crate::reader::error::{SyntaxError, Error};

        let (mut r, mut p) = test_data!(r#"
            <a attr="zzz<zzz" />
        "#);

        expect_event!(r, p, Ok(XmlEvent::StartDocument { .. }));
        expect_event!(r, p, Err(ref e) =>
            *e == Error::syntax(SyntaxError::UnexpectedOpeningTag.to_cow(), TextPosition { row: 1, column: 24 }));
    }

    #[test]
    fn processing_instruction_in_attribute_value() {
        use crate::reader::error::{Error, SyntaxError};

        let (mut r, mut p) = test_data!(r#"
            <y F="<?abc"><x G="/">
        "#);

        expect_event!(r, p, Ok(XmlEvent::StartDocument { .. }));
        expect_event!(r, p, Err(ref e) =>
            *e == Error::syntax(SyntaxError::UnexpectedOpeningTag.to_cow(),
                TextPosition { row: 1, column: 18 }));
    }

    #[test]
    fn reference_err() {
        let (mut r, mut p) = test_data!(r"
            <a>&&amp;</a>
        ");

        expect_event!(r, p, Ok(XmlEvent::StartDocument { .. }));
        expect_event!(r, p, Ok(XmlEvent::StartElement { .. }));
        expect_event!(r, p, Err(_));
    }

    #[test]
    fn state_size() {
        assert_eq!(2, std::mem::size_of::<super::State>());
        assert_eq!(1, std::mem::size_of::<super::DoctypeSubstate>());
    }

    #[test]
    fn next_into_matches_next_all_event_types() {
        use crate::reader::{EventBuf, EventReader, XmlEventRef};
        use std::io::Cursor;

        let xml = concat!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="no"?>"#,
            r#"<!DOCTYPE root [<!ENTITY greet "hi"><!ATTLIST item def CDATA "dval"><!ATTLIST p:child pdef CDATA "pdval">]>"#,
            r#"<?pi-only?>"#,
            r#"<?pi-data   hello ?>"#,
            r#"<!-- a comment -->"#,
            r#"<root xmlns="urn:default" xmlns:p="urn:p" a="1" p:b="&greet;&amp;&lt;2&gt;">"#,
            r#"  text &greet; <![CDATA[raw <cdata>]]>"#,
            "  \t trimmed \n ",
            r#"  <empty k="v"/>"#,
            r#"  <item/>"#,
            r#"  <p:child p:x="10" y="20">inner</p:child>"#,
            r#"</root>"#,
        );

        for trim_whitespace in [false, true] {
            let make_cfg = || {
                ParserConfig::new()
                    .ignore_comments(false)
                    .trim_whitespace(trim_whitespace)
            };
            let mut r_owned = EventReader::new_with_config(Cursor::new(xml.as_bytes()), make_cfg());
            let mut r_ref = EventReader::new_with_config(Cursor::new(xml.as_bytes()), make_cfg());
            let mut buf = EventBuf::new();
            let mut saw_nonempty_ns = false;
            let mut saw_prefixed_default_attr = false;
            let mut saw_trimmed_chars = false;
            let mut cleared_ns_after_start = false;

            loop {
                let owned = r_owned.next().unwrap();
                let borrowed = {
                    let ev = r_ref.next_into(&mut buf).unwrap();
                    match ev {
                        XmlEventRef::StartElement { name, attributes, namespace } => {
                            if name.local_name == "root" {
                                assert_eq!(namespace.get("p"), Some("urn:p"));
                                saw_nonempty_ns = true;
                            }
                            if name.prefix == Some("p") && name.local_name == "child" {
                                assert!(attributes.iter().any(|a| a.name.local_name == "pdef" && a.value == "pdval"));
                                saw_prefixed_default_attr = true;
                            }
                        },
                        XmlEventRef::Characters(s) if trim_whitespace && s == "trimmed" => {
                            saw_trimmed_chars = true;
                        },
                        _ => {},
                    }
                    let is_start = matches!(ev, XmlEventRef::StartElement { .. });
                    let owned_copy = ev.to_owned();
                    if !is_start && saw_nonempty_ns {
                        assert!(buf.namespace.is_empty());
                        cleared_ns_after_start = true;
                    }
                    owned_copy
                };
                assert_eq!(owned, borrowed);
                assert_eq!(r_owned.declared_namespaces(), r_ref.declared_namespaces());
                if matches!(owned, XmlEvent::EndDocument) {
                    // Calling again after EndDocument returns EndDocument consistently.
                    assert_eq!(r_owned.next().unwrap(), XmlEvent::EndDocument);
                    assert_eq!(r_ref.next_into(&mut buf).unwrap().to_owned(), XmlEvent::EndDocument);
                    break;
                }
            }
            assert!(saw_nonempty_ns);
            assert!(cleared_ns_after_start);
            assert!(saw_prefixed_default_attr);
            assert_eq!(saw_trimmed_chars, trim_whitespace);
        }
    }

    #[test]
    fn next_into_standalone_pi_before_root() {
        use crate::reader::{EventBuf, EventReader};
        use std::io::Cursor;

        let xml = r#"<?pi-only?><a/>"#;
        let mut r_owned = EventReader::new(Cursor::new(xml.as_bytes()));
        let mut r_ref = EventReader::new(Cursor::new(xml.as_bytes()));
        let mut buf = EventBuf::new();
        let mut events = Vec::new();

        loop {
            let owned = r_owned.next().unwrap();
            let borrowed = r_ref.next_into(&mut buf).unwrap().to_owned();
            assert_eq!(owned, borrowed);
            let done = matches!(owned, XmlEvent::EndDocument);
            events.push(owned);
            if done {
                break;
            }
        }

        assert!(matches!(events[0], XmlEvent::StartDocument { .. }));
        assert_eq!(
            events[1],
            XmlEvent::ProcessingInstruction { name: "pi-only".into(), data: None }
        );
        assert!(matches!(events[2], XmlEvent::StartElement { ref name, .. } if name.local_name == "a"));
        assert!(matches!(events[3], XmlEvent::EndElement { ref name } if name.local_name == "a"));
        assert_eq!(events[4], XmlEvent::EndDocument);
    }

    #[test]
    fn next_into_fatal_error_repeatability() {
        use crate::reader::{EventBuf, EventReader};
        use std::io::Cursor;

        let xml = r#"<root><child></root>"#;
        let mut r_owned = EventReader::new(Cursor::new(xml.as_bytes()));
        let mut r_ref = EventReader::new(Cursor::new(xml.as_bytes()));
        let mut buf = EventBuf::new();

        // StartDocument, StartElement(root), StartElement(child)
        for _ in 0..3 {
            let owned = r_owned.next().unwrap();
            let borrowed = r_ref.next_into(&mut buf).unwrap().to_owned();
            assert_eq!(owned, borrowed);
            assert!(buf.as_event().is_some());
        }

        let err_owned_1 = r_owned.next().unwrap_err();
        let err_ref_1 = r_ref.next_into(&mut buf).unwrap_err();
        assert_eq!(err_owned_1, err_ref_1);
        assert!(buf.as_event().is_none());

        // Subsequent calls repeat the same fatal FinalResult::Err and leave buf empty.
        let err_owned_2 = r_owned.next().unwrap_err();
        let err_ref_2 = r_ref.next_into(&mut buf).unwrap_err();
        assert_eq!(err_ref_1, err_ref_2);
        assert_eq!(err_owned_1, err_owned_2);
        assert!(buf.as_event().is_none());
    }

    #[test]
    fn next_into_chunked_resumable_and_trimming() {
        use crate::reader::error::{ErrorKind, SyntaxError};
        use crate::reader::{EventBuf, EventReader, XmlEventRef};
        use std::io::Cursor;

        let big_val = "x".repeat(100_000);
        let xml = format!(r#"<root xmlns="urn:r"><a big="{big_val}"/><b k="1">ok</b></root>"#);

        let cfg = ParserConfig::new()
            .ignore_end_of_stream(true);
        let mut reader = EventReader::new_with_config(Cursor::new(Vec::<u8>::new()), cfg);
        let mut buf = EventBuf::new();
        let mut saw_big = false;
        let mut saw_b = false;
        let mut saw_end = false;

        // Feed small chunks so reads stop mid-tag, mid-attribute, and mid-closing-tag.
        for chunk in xml.as_bytes().chunks(7) {
            reader.source_mut().get_mut().extend_from_slice(chunk);
            loop {
                match reader.next_into(&mut buf) {
                    Ok(XmlEventRef::StartElement { name, attributes, .. }) => {
                        if name.local_name == "a" {
                            let attr = attributes.iter().next().unwrap();
                            assert_eq!(attr.value, big_val);
                            saw_big = true;
                        } else if name.local_name == "b" {
                            let attr = attributes.iter().next().unwrap();
                            assert_eq!(attr.name.local_name, "k");
                            assert_eq!(attr.value, "1");
                            saw_b = true;
                        }
                    },
                    Ok(XmlEventRef::EndDocument) => {
                        saw_end = true;
                        break;
                    },
                    Ok(_) => {},
                    Err(e) => {
                        assert!(buf.as_event().is_none());
                        let is_resumable_eof = matches!(e.kind(), ErrorKind::UnexpectedEof)
                            || matches!(
                                e.kind(),
                                ErrorKind::Syntax(msg)
                                    if *msg == SyntaxError::NoRootElement.to_cow()
                                        || *msg == SyntaxError::UnexpectedEof.to_cow()
                                        || *msg == SyntaxError::UnbalancedRootElement.to_cow()
                            );
                        assert!(is_resumable_eof, "unexpected non-EOF error during chunked parse: {e:?}");
                        break;
                    },
                }
                if saw_b {
                    assert!(buf.text.capacity() <= crate::reader::events::MAX_RETAINED_TEXT_CAPACITY);
                }
            }
        }
        assert!(saw_big);
        assert!(saw_b);
        assert!(saw_end);
    }

    #[test]
    fn take_owned_event_moves_large_text_and_clears_buffer() {
        use crate::reader::events::{MAX_RETAINED_ATTRS_CAPACITY, MAX_RETAINED_TEXT_CAPACITY};
        use std::io::Cursor;

        let big_text = "a".repeat(100_000);
        let big_attr = "b".repeat(100_000);
        let mut many_attrs = String::new();
        for i in 0..80 {
            many_attrs.push_str(&format!(r#" k{i}="v{i}""#));
        }
        let xml = format!(r#"<root><big>{big_text}</big><el a="{big_attr}"{many_attrs}/><tail>end</tail></root>"#);

        let mut cursor = Cursor::new(xml.as_bytes());
        let mut parser = PullParser::new(ParserConfig::new());

        // StartDocument, <root>, <big>
        assert!(matches!(parser.next(&mut cursor).unwrap(), XmlEvent::StartDocument { .. }));
        assert!(matches!(parser.next(&mut cursor).unwrap(), XmlEvent::StartElement { .. }));
        assert!(matches!(parser.next(&mut cursor).unwrap(), XmlEvent::StartElement { .. }));

        // Large Characters event should move out of event_buf without retaining or duplicating it.
        match parser.next(&mut cursor).unwrap() {
            XmlEvent::Characters(s) => assert_eq!(s, big_text),
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(parser.event_buf.text.is_empty());
        assert_eq!(parser.event_buf.text.capacity(), 0);
        assert!(parser.event_buf.attrs.is_empty());

        // </big>
        assert!(matches!(parser.next(&mut cursor).unwrap(), XmlEvent::EndElement { .. }));

        // Oversized StartElement should leave event_buf empty and within retention caps.
        match parser.next(&mut cursor).unwrap() {
            XmlEvent::StartElement { attributes, .. } => {
                assert_eq!(attributes.len(), 81);
                assert_eq!(attributes[0].value, big_attr);
            },
            other => panic!("unexpected event: {other:?}"),
        }
        assert!(parser.event_buf.text.is_empty());
        assert!(parser.event_buf.text.capacity() <= MAX_RETAINED_TEXT_CAPACITY);
        assert!(parser.event_buf.attrs.is_empty());
        assert!(parser.event_buf.attrs.capacity() <= MAX_RETAINED_ATTRS_CAPACITY);

        // Cloning after next() does not carry stale event bytes.
        let cloned_parser = parser.clone();
        assert!(cloned_parser.event_buf.text.is_empty());
        assert_eq!(cloned_parser.event_buf.text.capacity(), 0);
        assert!(cloned_parser.event_buf.attrs.is_empty());
        assert_eq!(cloned_parser.event_buf.attrs.capacity(), 0);

        // Drain the rest of the document to verify parser state remains intact.
        assert!(matches!(parser.next(&mut cursor).unwrap(), XmlEvent::EndElement { .. }));
        assert!(matches!(parser.next(&mut cursor).unwrap(), XmlEvent::StartElement { .. }));
        assert_eq!(parser.next(&mut cursor).unwrap(), XmlEvent::Characters("end".into()));
        assert!(matches!(parser.next(&mut cursor).unwrap(), XmlEvent::EndElement { .. }));
        assert!(matches!(parser.next(&mut cursor).unwrap(), XmlEvent::EndElement { .. }));
        assert_eq!(parser.next(&mut cursor).unwrap(), XmlEvent::EndDocument);
    }

    #[test]
    fn parser_shrinks_est_buf_and_ref_data_after_spike() {
        use crate::reader::events::{EventBuf, MAX_RETAINED_TEXT_CAPACITY};
        use crate::reader::XmlEventRef;
        use std::io::Cursor;

        // Build a deep subtree inside <root> whose element stack exceeds 64 KiB,
        // unwind back to <root> (depth == 1) to test emit_end_element shrinking,
        // then test a huge self-closing element inside <root> (pending_end_element path),
        // and finally an oversized entity reference name (clear_ref_data path).
        let long_ns = format!("urn:{}", "n".repeat(1024));
        let mut xml = format!(r#"<root xmlns:p="{long_ns}">"#);
        for _ in 0..80 {
            xml.push_str("<p:nested>");
        }
        xml.push_str("<p:leaf/>");
        for _ in 0..80 {
            xml.push_str("</p:nested>");
        }
        let big_self_closing = format!("s{}", "x".repeat(70_000));
        let big_entity = "e".repeat(80_000);
        xml.push_str(&format!("<after><{big_self_closing}/>&{big_entity};</after></root>"));

        let cfg = ParserConfig::new()
            .replace_unknown_entity_references(true);
        let mut cursor = Cursor::new(xml.as_bytes());
        let mut parser = PullParser::new(cfg);
        let mut buf = EventBuf::new();

        let mut saw_peak = false;
        let mut saw_shrunk_inside_root = false;
        let mut saw_self_closing_peak = false;
        let mut saw_self_closing_shrunk = false;
        let mut saw_after_chars = false;
        loop {
            parser.next_into(&mut cursor, &mut buf).unwrap();
            if parser.est_buf.capacity() > MAX_RETAINED_TEXT_CAPACITY {
                saw_peak = true;
            }
            match buf.as_event().unwrap() {
                XmlEventRef::StartElement { name, .. } if name.local_name == "after" => {
                    assert!(parser.depth() >= 1);
                    assert!(parser.est_buf.capacity() <= MAX_RETAINED_TEXT_CAPACITY);
                    saw_shrunk_inside_root = true;
                },
                XmlEventRef::StartElement { name, .. } if name.local_name == big_self_closing => {
                    assert!(parser.est_buf.capacity() > MAX_RETAINED_TEXT_CAPACITY);
                    saw_self_closing_peak = true;
                },
                XmlEventRef::EndElement { name } if name.local_name == big_self_closing => {
                    assert!(parser.depth() >= 1);
                    assert!(parser.est_buf.capacity() <= MAX_RETAINED_TEXT_CAPACITY);
                    saw_self_closing_shrunk = true;
                },
                XmlEventRef::Characters(s) => {
                    assert_eq!(s, "\u{fffd}");
                    assert!(parser.data.ref_data.is_empty());
                    assert!(parser.data.ref_data.capacity() <= MAX_RETAINED_TEXT_CAPACITY);
                    saw_after_chars = true;
                },
                XmlEventRef::EndDocument => break,
                _ => {},
            }
        }
        assert!(saw_peak);
        assert!(saw_shrunk_inside_root);
        assert!(saw_self_closing_peak);
        assert!(saw_self_closing_shrunk);
        assert!(saw_after_chars);
    }

    #[test]
    fn event_ref_traits_eq_debug_and_double_ended_iter() {
        use crate::reader::{EventBuf, EventReader, XmlEventRef};
        use std::io::Cursor;

        // First element has an xmlns attribute stripped before regular attributes,
        // giving different internal buffer layout than the second element.
        let mut r1 = EventReader::new(Cursor::new(r#"<a x="1" y="2"/>"#.as_bytes()));
        let mut r2 = EventReader::new(Cursor::new(r#"<a xmlns:unused="urn:u" x="1" y="2"/>"#.as_bytes()));
        let mut b1 = EventBuf::new();
        let mut b2 = EventBuf::new();

        // StartDocument
        assert_eq!(r1.next_into(&mut b1).unwrap(), r2.next_into(&mut b2).unwrap());

        let ev1 = r1.next_into(&mut b1).unwrap();
        let ev2 = r2.next_into(&mut b2).unwrap();
        match (ev1, ev2) {
            (
                XmlEventRef::StartElement { attributes: a1, .. },
                XmlEventRef::StartElement { attributes: a2, .. },
            ) => {
                assert_eq!(a1, a2);
                let fwd: Vec<_> = (&a1).into_iter().map(|a| (a.name.local_name, a.value)).collect();
                let rev: Vec<_> = a1.iter().rev().map(|a| (a.name.local_name, a.value)).collect();
                assert_eq!(fwd, [("x", "1"), ("y", "2")]);
                assert_eq!(rev, [("y", "2"), ("x", "1")]);
                let dbg = format!("{a1:?}");
                assert!(dbg.contains("\"x\"") && dbg.contains("\"2\""), "unexpected Debug: {dbg}");
            },
            other => panic!("unexpected events: {other:?}"),
        }
    }
}
