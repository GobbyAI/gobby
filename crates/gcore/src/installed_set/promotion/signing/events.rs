//! An owning reader of libyaml's event stream for one in-memory input.
//!
//! Only what the codesign_identity decision needs leaves this module: each event's kind, a
//! scalar's tag, value and plain-implicit flag, and a mapping's tag. Anchors are dropped, and
//! nothing here implements `Debug`, so no value can reach a log line through it.

use std::ffi::CStr;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::slice;

use libyaml_rs as sys;

/// One parser event, reduced to what the decision reads.
pub(super) enum Event {
    StreamStart,
    StreamEnd,
    DocumentStart,
    DocumentEnd,
    Alias,
    Scalar(Scalar),
    SequenceStart,
    SequenceEnd,
    MappingStart { tag: Option<Vec<u8>> },
    MappingEnd,
}

/// A scalar: its explicit tag, its bytes, and whether it was plain and untagged (or tagged `!`).
pub(super) struct Scalar {
    pub(super) tag: Option<Vec<u8>>,
    pub(super) value: Vec<u8>,
    pub(super) plain_implicit: bool,
}

/// Every event of the stream through StreamEnd, or `None` when the input is not well-formed.
///
/// No parser error leaves this function: its problem text and context can quote the input.
pub(super) fn parse(input: &[u8]) -> Option<Vec<Event>> {
    let mut parser = Parser::new(input)?;
    let mut events = Vec::new();
    loop {
        let event = parser.next()?;
        let end = matches!(event, Event::StreamEnd);
        events.push(event);
        if end {
            return Some(events);
        }
    }
}

/// A libyaml parser on the heap, so its address never changes once initialized, reading
/// `'input`, which outlives it.
struct Parser<'input> {
    raw: Box<MaybeUninit<sys::yaml_parser_t>>,
    input: PhantomData<&'input [u8]>,
}

impl<'input> Parser<'input> {
    fn new(input: &'input [u8]) -> Option<Self> {
        let mut raw = Box::new(MaybeUninit::<sys::yaml_parser_t>::uninit());
        let parser = raw.as_mut_ptr();
        // SAFETY: `parser` points at heap memory owned by `raw` that never moves.
        if unsafe { sys::yaml_parser_initialize(parser) }.fail {
            return None;
        }
        // SAFETY: the parser is initialized, and `input` outlives it through `'input`.
        unsafe { sys::yaml_parser_set_input_string(parser, input.as_ptr(), input.len() as u64) };
        Some(Self {
            raw,
            input: PhantomData,
        })
    }

    fn next(&mut self) -> Option<Event> {
        let parser = self.raw.as_mut_ptr();
        let mut event = MaybeUninit::<sys::yaml_event_t>::uninit();
        // SAFETY: the parser is initialized. A successful parse initializes `event`, which is
        // read before it is deleted and never used after; a failed one leaves nothing to free.
        unsafe {
            if (&(*parser)).error != sys::YAML_NO_ERROR {
                return None;
            }
            if sys::yaml_parser_parse(parser, event.as_mut_ptr()).fail {
                return None;
            }
            let converted = convert(&*event.as_ptr());
            sys::yaml_event_delete(event.as_mut_ptr());
            converted
        }
    }
}

impl Drop for Parser<'_> {
    fn drop(&mut self) {
        // SAFETY: the parser was initialized in `new`, the only constructor, and is deleted once.
        unsafe { sys::yaml_parser_delete(self.raw.as_mut_ptr()) };
    }
}

/// Copy what the decision reads out of a parsed event.
///
/// # Safety
///
/// `event` must be an initialized event from `yaml_parser_parse`, not yet deleted.
unsafe fn convert(event: &sys::yaml_event_t) -> Option<Event> {
    Some(match event.type_ {
        sys::YAML_STREAM_START_EVENT => Event::StreamStart,
        sys::YAML_STREAM_END_EVENT => Event::StreamEnd,
        sys::YAML_DOCUMENT_START_EVENT => Event::DocumentStart,
        sys::YAML_DOCUMENT_END_EVENT => Event::DocumentEnd,
        sys::YAML_ALIAS_EVENT => Event::Alias,
        sys::YAML_SCALAR_EVENT => {
            // SAFETY: the event's type says `scalar` is the live member.
            let scalar = unsafe { &event.data.scalar };
            let length = usize::try_from(scalar.length).ok()?;
            let value = if length == 0 {
                Vec::new()
            } else {
                // SAFETY: libyaml owns `length` bytes at `value` until the event is deleted.
                // The length is used, never a terminator, so an escaped NUL is kept.
                unsafe { slice::from_raw_parts(scalar.value, length) }.to_vec()
            };
            Event::Scalar(Scalar {
                // SAFETY: a scalar's tag is null or a NUL-terminated string the event owns.
                tag: unsafe { owned_tag(scalar.tag) },
                value,
                plain_implicit: scalar.plain_implicit,
            })
        }
        sys::YAML_SEQUENCE_START_EVENT => Event::SequenceStart,
        sys::YAML_SEQUENCE_END_EVENT => Event::SequenceEnd,
        sys::YAML_MAPPING_START_EVENT => Event::MappingStart {
            // SAFETY: the event's type says `mapping_start` is the live member, and its tag is
            // null or a NUL-terminated string the event owns.
            tag: unsafe { owned_tag(event.data.mapping_start.tag) },
        },
        sys::YAML_MAPPING_END_EVENT => Event::MappingEnd,
        _ => return None,
    })
}

/// # Safety
///
/// `tag` must be null or point at a NUL-terminated string that outlives the call.
unsafe fn owned_tag(tag: *const u8) -> Option<Vec<u8>> {
    if tag.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees a live NUL-terminated string.
    Some(unsafe { CStr::from_ptr(tag.cast()) }.to_bytes().to_vec())
}
