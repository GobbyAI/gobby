//! Field parsing for a background command's `<task-notification>` transcript notice.
//!
//! Python parses the notice with `defusedxml.ElementTree.fromstring`, which is expat with
//! namespace processing (src/gobby/sessions/background_notices.py:115-128). No XML crate is
//! available here, so this module carries a restricted XML 1.0 + Namespaces reader that keeps
//! expat's verdict for everything the notice gate can reach: the gate already refuses any `<!`,
//! so comments, CDATA sections and document type declarations never arrive.

use crate::normalize::pyre::py_strip;

const NOTICE_TAG: &str = "<task-notification>";
const ROOT_TAG: &str = "task-notification";
const MAX_NOTICE_CHARS: usize = 16_000;
const XML_NAMESPACE: &str = "http://www.w3.org/XML/1998/namespace";
const XMLNS_NAMESPACE: &str = "http://www.w3.org/2000/xmlns/";

/// The five required fields of one well-formed notice, each Python-stripped
/// (background_notices.py:22, `NOTICE_FIELDS`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoticeFields {
    pub task_id: String,
    pub tool_use_id: String,
    pub output_file: String,
    pub status: String,
    pub summary: String,
}

/// Parse a notice's fields; `None` unless `content` is one well-formed notice.
///
/// Mirrors `notice_fields` (background_notices.py:115-128): the Python-stripped text must start
/// with `<task-notification>`, hold at most 16,000 code points and no `<!`, parse as XML with
/// namespaces, have the root tag `task-notification`, and hold exactly one direct child per
/// field. A field's value is that child's text before its first child element, stripped.
pub fn notice_fields(content: &str) -> Option<NoticeFields> {
    let [task_id, tool_use_id, output_file, status, summary] = notice_values(
        content,
        ["task-id", "tool-use-id", "output-file", "status", "summary"],
    )?;
    Some(NoticeFields {
        task_id,
        tool_use_id,
        output_file,
        status,
        summary,
    })
}

pub(crate) fn notice_values<const N: usize>(
    content: &str,
    fields: [&str; N],
) -> Option<[String; N]> {
    let text = py_strip(content);
    if !text.starts_with(NOTICE_TAG)
        || text.chars().count() > MAX_NOTICE_CHARS
        || text.contains("<!")
    {
        return None;
    }
    let document = parse_document(text)?;
    if document.root_tag != ROOT_TAG {
        return None;
    }
    let mut result = std::array::from_fn(|_| String::new());
    for (slot, name) in result.iter_mut().zip(fields) {
        let mut found = document.children.iter().filter(|(tag, _)| tag == name);
        let (_, value) = found.next()?;
        if found.next().is_some() {
            return None;
        }
        *slot = py_strip(value).to_owned();
    }
    Some(result)
}

/// The parts of the element tree the notice reads: the root's expanded tag and, for each
/// direct child in document order, its expanded tag and its ElementTree `.text`.
struct Document {
    root_tag: String,
    children: Vec<(String, String)>,
}

/// One open element: its raw qualified name (end tags match on it), its expanded tag, the
/// namespace stack length before its declarations, and the text before its first child.
struct Frame {
    qname: String,
    tag: String,
    mark: usize,
    text: String,
    text_open: bool,
}

/// Parse the whole document with an explicit element stack, as expat does: one root element,
/// then only XML whitespace and processing instructions.
fn parse_document(text: &str) -> Option<Document> {
    let mut cursor = Cursor { text, pos: 0 };
    let mut namespaces = Namespaces::default();
    let mut stack: Vec<Frame> = Vec::new();
    let mut children = Vec::new();
    let mut root_tag: Option<String> = None;
    while !cursor.at_end() {
        if cursor.eat("<?") {
            cursor.processing_instruction()?;
        } else if cursor.eat("</") {
            let frame = stack.pop()?;
            if cursor.name()? != frame.qname {
                return None;
            }
            cursor.skip_ws();
            if !cursor.eat(">") {
                return None;
            }
            namespaces.truncate(frame.mark);
            close_element(frame, &stack, &mut children);
        } else if cursor.eat("<") {
            if stack.is_empty() && root_tag.is_some() {
                return None;
            }
            let (frame, empty) = cursor.start_tag(&mut namespaces)?;
            if let Some(parent) = stack.last_mut() {
                parent.text_open = false;
            } else {
                root_tag = Some(frame.tag.clone());
            }
            if empty {
                namespaces.truncate(frame.mark);
                close_element(frame, &stack, &mut children);
            } else {
                stack.push(frame);
            }
        } else if stack.is_empty() {
            // Outside the root only XML whitespace may appear.
            match cursor.bump() {
                Some(' ' | '\t' | '\n' | '\r') => {}
                _ => return None,
            }
        } else {
            let depth = stack.len();
            let frame = stack.last_mut()?;
            if depth == 2 && frame.text_open {
                cursor.char_data(&mut frame.text)?;
            } else {
                cursor.char_data(&mut String::new())?;
            }
        }
    }
    if !stack.is_empty() {
        return None;
    }
    Some(Document {
        root_tag: root_tag?,
        children,
    })
}

/// Record a closed element when its parent, still on the stack, is the root.
fn close_element(frame: Frame, stack: &[Frame], children: &mut Vec<(String, String)>) {
    if stack.len() == 1 {
        children.push((frame.tag, frame.text));
    }
}

/// In-scope namespace declarations, innermost last; the prefix `""` is the default namespace.
#[derive(Default)]
struct Namespaces {
    bindings: Vec<(String, String)>,
}

impl Namespaces {
    fn len(&self) -> usize {
        self.bindings.len()
    }

    fn truncate(&mut self, mark: usize) {
        self.bindings.truncate(mark);
    }

    /// Declare one binding under expat's reserved-name rules.
    fn bind(&mut self, prefix: &str, uri: &str) -> Option<()> {
        if prefix == "xmlns" || uri == XMLNS_NAMESPACE {
            return None;
        }
        if (prefix == "xml") != (uri == XML_NAMESPACE) {
            return None;
        }
        if !prefix.is_empty() && uri.is_empty() {
            return None;
        }
        self.bindings.push((prefix.to_owned(), uri.to_owned()));
        Some(())
    }

    fn lookup(&self, prefix: &str) -> Option<&str> {
        let bound = self
            .bindings
            .iter()
            .rev()
            .find(|(name, _)| name == prefix)
            .map(|(_, uri)| uri.as_str());
        match bound {
            None if prefix == "xml" => Some(XML_NAMESPACE),
            other => other,
        }
    }

    /// ElementTree's `{uri}local` form; unprefixed attributes take no default namespace.
    fn expand(&self, qname: &str, is_element: bool) -> Option<String> {
        let (prefix, local) = split_qname(qname)?;
        let uri = match prefix {
            Some(prefix) => Some(self.lookup(prefix)?),
            None if is_element => self.lookup("").filter(|uri| !uri.is_empty()),
            None => None,
        };
        Some(match uri {
            Some(uri) => format!("{{{uri}}}{local}"),
            None => local.to_owned(),
        })
    }
}

/// Split a QName into its optional prefix and local part; more than one colon, or an empty
/// side of the colon, is not a QName.
fn split_qname(qname: &str) -> Option<(Option<&str>, &str)> {
    match qname.split_once(':') {
        None => Some((None, qname)),
        Some((prefix, local)) => {
            let valid = !prefix.is_empty() && !local.is_empty() && !local.contains(':');
            valid.then_some((Some(prefix), local))
        }
    }
}

struct Cursor<'a> {
    text: &'a str,
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn at_end(&self) -> bool {
        self.pos >= self.text.len()
    }

    fn rest(&self) -> &'a str {
        self.text.get(self.pos..).unwrap_or("")
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn eat(&mut self, literal: &str) -> bool {
        let matched = self.rest().starts_with(literal);
        if matched {
            self.pos += literal.len();
        }
        matched
    }

    /// Skip XML whitespace (`S`); report whether any was present.
    fn skip_ws(&mut self) -> bool {
        let start = self.pos;
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r')) {
            self.pos += 1;
        }
        self.pos > start
    }

    fn name(&mut self) -> Option<&'a str> {
        let start = self.pos;
        if !self.peek().is_some_and(is_name_start) {
            return None;
        }
        while self.peek().is_some_and(is_name_char) {
            self.bump();
        }
        self.text.get(start..self.pos)
    }

    /// The rest of a start tag after `<`; returns the opened frame and whether it was empty.
    fn start_tag(&mut self, namespaces: &mut Namespaces) -> Option<(Frame, bool)> {
        let qname = self.name()?;
        let mut attributes: Vec<(&str, String)> = Vec::new();
        let empty = loop {
            let spaced = self.skip_ws();
            if self.eat("/>") {
                break true;
            }
            if self.eat(">") {
                break false;
            }
            if !spaced {
                return None;
            }
            let name = self.name()?;
            self.skip_ws();
            if !self.eat("=") {
                return None;
            }
            self.skip_ws();
            let value = self.attribute_value()?;
            if attributes.iter().any(|(seen, _)| *seen == name) {
                return None;
            }
            attributes.push((name, value));
        };
        let mark = namespaces.len();
        for (name, value) in &attributes {
            if *name == "xmlns" {
                namespaces.bind("", value)?;
            } else if let Some(prefix) = name.strip_prefix("xmlns:") {
                split_qname(name)?;
                namespaces.bind(prefix, value)?;
            }
        }
        let tag = namespaces.expand(qname, true)?;
        let mut expanded: Vec<String> = Vec::new();
        for (name, _) in &attributes {
            if *name == "xmlns" || name.starts_with("xmlns:") {
                continue;
            }
            let attribute = namespaces.expand(name, false)?;
            if expanded.contains(&attribute) {
                return None;
            }
            expanded.push(attribute);
        }
        let frame = Frame {
            qname: qname.to_owned(),
            tag,
            mark,
            text: String::new(),
            text_open: true,
        };
        Some((frame, empty))
    }

    /// A quoted attribute value with expat's normalization of literal whitespace to spaces.
    fn attribute_value(&mut self) -> Option<String> {
        let quote = self.bump()?;
        if quote != '"' && quote != '\'' {
            return None;
        }
        let mut value = String::new();
        loop {
            match self.bump()? {
                ch if ch == quote => return Some(value),
                '<' => return None,
                '&' => value.push(self.reference()?),
                '\r' => {
                    self.eat("\n");
                    value.push(' ');
                }
                '\t' | '\n' => value.push(' '),
                ch if is_xml_char(ch) => value.push(ch),
                _ => return None,
            }
        }
    }

    /// Character data up to the next `<`, decoding references and normalizing line ends.
    fn char_data(&mut self, out: &mut String) -> Option<()> {
        while let Some(ch) = self.peek() {
            match ch {
                '<' => break,
                '&' => {
                    self.pos += 1;
                    out.push(self.reference()?);
                }
                '\r' => {
                    self.pos += 1;
                    self.eat("\n");
                    out.push('\n');
                }
                ']' if self.rest().starts_with("]]>") => return None,
                ch if is_xml_char(ch) => {
                    self.pos += ch.len_utf8();
                    out.push(ch);
                }
                _ => return None,
            }
        }
        Some(())
    }

    /// A reference after `&`: the five predefined entities or a character reference.
    fn reference(&mut self) -> Option<char> {
        if self.eat("#") {
            let radix = if self.eat("x") { 16 } else { 10 };
            let start = self.pos;
            while self.peek().is_some_and(|ch| ch.is_digit(radix)) {
                self.pos += 1;
            }
            let digits = self.text.get(start..self.pos)?;
            if digits.is_empty() || !self.eat(";") {
                return None;
            }
            let code = u32::from_str_radix(digits, radix).ok()?;
            return char::from_u32(code).filter(|ch| is_xml_char(*ch));
        }
        let name = self.name()?;
        if !self.eat(";") {
            return None;
        }
        match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => None,
        }
    }

    /// A processing instruction after `<?`, skipped as ElementTree's default builder does.
    /// expat refuses the target `xml` in any letter case.
    fn processing_instruction(&mut self) -> Option<()> {
        let target = self.name()?;
        if target.eq_ignore_ascii_case("xml") {
            return None;
        }
        if self.eat("?>") {
            return Some(());
        }
        if !self.skip_ws() {
            return None;
        }
        loop {
            if self.eat("?>") {
                return Some(());
            }
            if !is_xml_char(self.bump()?) {
                return None;
            }
        }
    }
}

/// XML 1.0 `Char`. Rust chars exclude surrogates already.
fn is_xml_char(ch: char) -> bool {
    matches!(ch, '\t' | '\n' | '\r' | '\u{20}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}')
}

/// XML 1.0 (Fifth Edition) `NameStartChar`, limited to the Basic Multilingual Plane because
/// expat's UTF-8 tokenizer admits no four-byte character in a name.
fn is_name_start(ch: char) -> bool {
    matches!(
        ch,
        ':' | 'A'..='Z'
            | '_'
            | 'a'..='z'
            | '\u{C0}'..='\u{D6}'
            | '\u{D8}'..='\u{F6}'
            | '\u{F8}'..='\u{2FF}'
            | '\u{370}'..='\u{37D}'
            | '\u{37F}'..='\u{1FFF}'
            | '\u{200C}'..='\u{200D}'
            | '\u{2070}'..='\u{218F}'
            | '\u{2C00}'..='\u{2FEF}'
            | '\u{3001}'..='\u{D7FF}'
            | '\u{F900}'..='\u{FDCF}'
            | '\u{FDF0}'..='\u{FFFD}'
    )
}

/// XML 1.0 (Fifth Edition) `NameChar`, with the same plane limit as [`is_name_start`].
fn is_name_char(ch: char) -> bool {
    is_name_start(ch)
        || matches!(
            ch,
            '-' | '.' | '0'..='9' | '\u{B7}' | '\u{300}'..='\u{36F}' | '\u{203F}'..='\u{2040}'
        )
}
