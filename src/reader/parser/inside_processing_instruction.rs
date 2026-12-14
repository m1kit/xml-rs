use crate::common::{is_name_char, is_name_start_char, is_whitespace_char};
use crate::reader::error::SyntaxError;

use crate::reader::events::{EventKind, TextSpan};
use crate::reader::lexer::Token;

use super::{DeclarationSubstate, DoctypeSubstate, Encountered, EventResult, ProcessingInstructionSubstate, PullParser, State};

impl PullParser {
    pub fn inside_processing_instruction(&mut self, t: Token, s: ProcessingInstructionSubstate) -> Option<EventResult> {
        match s {
            ProcessingInstructionSubstate::PIReadingName => match t {
                Token::Character(c) if self.buf.is_empty() && is_name_start_char(c) ||
                                 self.buf_has_data() && is_name_char(c) => {
                    if self.buf.len() > self.config.max_name_length {
                        return Some(self.error(SyntaxError::ExceededConfiguredLimit));
                    }
                    self.buf.push(c);
                    None
                },

                Token::ProcessingInstructionEnd => {
                    // self.buf contains PI name
                    // Don't need to check for declaration because it has mandatory attributes
                    // but there is none
                    match self.buf.as_str() {
                        // Name is empty, it is an error
                        "" => Some(self.error(SyntaxError::ProcessingInstructionWithoutName)),

                        // Found <?xml-like PI not at the beginning of a document,
                        // it is an error - see section 2.6 of XML 1.1 spec
                        n if "xml".eq_ignore_ascii_case(n) => {
                            let name = self.take_buf_boxed();
                            Some(self.error(SyntaxError::InvalidXmlProcessingInstruction(name)))
                        },

                        // All is ok, emitting event
                        _ => {
                            if matches!(self.st, State::InsideDoctype(_)) {
                                // PIs are allowed inside DOCTYPE internal subset, but we currently ignore them
                                self.buf.clear();
                                return self.into_state_continue(State::InsideDoctype(DoctypeSubstate::InternalSubset));
                            }

                            debug_assert!(self.pending_pi_name.is_none());
                            // can't have a PI before `<?xml`
                            let event1 = self.set_encountered(Encountered::Declaration);
                            if event1.is_some() {
                                self.pending_pi_name = Some(self.take_buf());
                                self.into_state(State::OutsideTag, event1)
                            } else {
                                let event = self.emit_buf(|name| EventKind::ProcessingInstruction { name, data: None });
                                self.into_state(State::OutsideTag, event)
                            }
                        },
                    }
                },

                Token::Character(c) if is_whitespace_char(c) => {
                    // self.buf contains PI name
                    match self.buf.as_str() {
                        // Name is empty, it is an error
                        "" => Some(self.error(SyntaxError::ProcessingInstructionWithoutName)),

                        // We have not ever encountered an element and have not parsed XML declaration
                        "xml" if self.encountered == Encountered::None => {
                            self.buf.clear();
                            self.into_state_continue(State::InsideDeclaration(DeclarationSubstate::BeforeVersion))
                        },

                        // Found <?xml-like PI after the beginning of a document,
                        // it is an error - see section 2.6 of XML 1.1 spec
                        n if "xml".eq_ignore_ascii_case(n) => {
                            let name = self.take_buf_boxed();
                            Some(self.error(SyntaxError::InvalidXmlProcessingInstruction(name)))
                        },

                        // All is ok, starting parsing PI data
                        _ => {
                            self.data.name = self.take_buf();
                            if matches!(self.st, State::InsideDoctype(_)) {
                                // PIs are allowed inside DOCTYPE internal subset, but we currently ignore them
                                return self.into_state_continue(State::InsideDoctype(DoctypeSubstate::PI(ProcessingInstructionSubstate::PIReadingData)));
                            }
                            // can't have a PI before `<?xml`
                            let next_event = self.set_encountered(Encountered::Declaration);
                            self.into_state(State::InsideProcessingInstruction(ProcessingInstructionSubstate::PIReadingData), next_event)
                        },
                    }
                },

                _ => {
                    let buf = self.take_buf_boxed();
                    Some(self.error(SyntaxError::UnexpectedProcessingInstruction(buf, t)))
                },
            },

            ProcessingInstructionSubstate::PIReadingData => match t {
                Token::ProcessingInstructionEnd => {
                    let name = self.data.take_name();
                    if matches!(self.st, State::InsideDoctype(_)) {
                        // PIs are allowed inside DOCTYPE internal subset, but we currently ignore them
                        self.buf.clear();
                        return self.into_state_continue(State::InsideDoctype(DoctypeSubstate::InternalSubset));
                    }
                    let Some(data) = TextSpan::try_new(0, self.buf.len()) else {
                        return Some(self.error(SyntaxError::ExceededConfiguredLimit));
                    };
                    std::mem::swap(&mut self.buf, &mut self.event_buf.text);
                    let Some(name) = self.event_buf.push_str(&name) else {
                        return Some(self.error(SyntaxError::ExceededConfiguredLimit));
                    };
                    self.event_buf.kind = EventKind::ProcessingInstruction { name, data: Some(data) };
                    self.into_state_emit(State::OutsideTag, Ok(()))
                },

                Token::Character(c) if !self.is_valid_xml_char(c) => {
                    Some(self.error(SyntaxError::InvalidCharacterEntity(c as u32)))
                },

                // Any other token should be treated as plain characters
                _ => {
                    if self.buf.len() > self.config.max_data_length {
                        return Some(self.error(SyntaxError::ExceededConfiguredLimit));
                    }
                    t.push_to_string(&mut self.buf);
                    None
                },
            },
        }
    }
}
