//! Interpret only input with known composer semantics.

use std::sync::LazyLock;

use regex::Regex;

use super::{Edit, EditSource, EditSummary, HumanInput, InputEffect};
use crate::write::{Kind, Step};

const MAX_EDIT_COUNT: u32 = 4 * 1024 * 1024;
const MAX_EDIT_OPERATIONS: usize = 128;

static INPUT_CONTROLS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\x1b\[M(?s:.){3}|\x1b\[<\d+;\d+;\d+[Mm]|\x1b\[[IO]|",
        r"\x1b\[\d+;\d+R|\x1b\[0n|\x1b\[>[\d;]*c|\x1b\[\?[\d;]*c|",
        r"\x1b\[\?[\d;]*\$y|\x1b\[\?\d+u|\x1bP[^\x1b]*\x1b\\|",
        r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|(?P<cursor>\x1b\[[\d;]*[ABCD]|\x1bO[ABCD])",
    ))
    .expect("static composer control regex")
});

static ENTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b(?:OM|\[13(?:;1(?::[12])?)?u|\[27;1;13~)")
        .expect("static composer Enter regex")
});

pub(super) struct OperatorInput {
    pub activity: HumanInput<'static>,
    pub edits: Option<Vec<Edit>>,
}

pub(super) fn operator(step: &Step, received_at: f64) -> OperatorInput {
    let payload = step.payload.as_str();
    let text = INPUT_CONTROLS.replace_all(payload, "");
    let cursor = INPUT_CONTROLS
        .captures_iter(payload)
        .any(|capture| capture.name("cursor").is_some());
    let submit = step.submit
        || (step.kind == Kind::Key && matches!(payload, "enter" | "kpenter"))
        || (step.kind == Kind::Input
            && (text.contains('\r') || text.contains("\x1bOM"))
            && !payload.contains("\x1b[200~"));
    let interrupt = step.kind == Kind::Key && matches!(payload, "escape" | "ctrl_c");
    let typed = if step.kind == Kind::Key {
        !matches!(
            payload,
            "enter"
                | "kpenter"
                | "escape"
                | "ctrl_c"
                | "ctrl_k"
                | "ctrl_l"
                | "ctrl_u"
                | "backspace"
                | "delete"
                | "up"
                | "down"
                | "left"
                | "right"
        )
    } else {
        text.chars().any(|ch| !matches!(ch, '\0'..='\x1f' | '\x7f'))
    };
    let effect = if typed {
        InputEffect::Edit
    } else if step.kind == Kind::Input && text.is_empty() && !cursor {
        InputEffect::Control
    } else {
        InputEffect::Cursor
    };
    OperatorInput {
        activity: HumanInput {
            effect,
            submit: Some(submit),
            interrupt,
            edits: EditSummary::Unknown,
            source: EditSource::Operator,
            received_at,
        },
        edits: summarize(step),
    }
}

fn summarize(step: &Step) -> Option<Vec<Edit>> {
    let text = match step.kind {
        Kind::Paste => return None,
        Kind::Key => match step.payload.as_str() {
            "enter" | "kpenter" => "\r",
            "backspace" => "\x7f",
            _ => "",
        },
        Kind::Input | Kind::Text => &step.payload,
    };
    let normalized = ENTER.replace_all(text, "\r");
    let mut edits = Vec::new();
    for byte in normalized.bytes().chain(step.submit.then_some(b'\r')) {
        match (byte, edits.last_mut()) {
            (b' '..=b'~', Some(Edit::Insert(count))) | (b'\x7f', Some(Edit::EraseLeft(count))) => {
                if *count >= MAX_EDIT_COUNT {
                    return None;
                }
                *count += 1;
            }
            (b' '..=b'~', _) => edits.push(Edit::Insert(1)),
            (b'\x7f', _) => edits.push(Edit::EraseLeft(1)),
            (b'\r', _) => edits.push(Edit::Submit),
            _ => return None,
        }
        if edits.len() > MAX_EDIT_OPERATIONS {
            return None;
        }
    }
    (!edits.is_empty()).then_some(edits)
}
