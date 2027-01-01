//! Python's nested replacement fields in a `str.format` spec, as in `'{:{w}}'.format(x, w=3)`.
//! minijinja's formatter does not parse them (`formatting.rs`, `parse_format_spec`), so each
//! nested field is resolved through minijinja's own field lookup and written into the spec
//! before the format runs, with automatic numbering made explicit in Python's order: a field's
//! own argument first, then the fields nested in its spec (CPython `unicode_format.h`,
//! `output_markup`).

use minijinja::formatting::{FormatStyle, format};
use minijinja::{Error, ErrorKind, Value};

use super::sandbox::{refusal, unsafe_name};

/// How many replacement fields are nested in the specs of `text`'s fields.
pub(super) fn nested_fields(text: &str) -> usize {
    fields(text).map(|field| field.matches('{').count()).sum()
}

/// Jinja2's refusal of the first field of `text` that reads on from an unsafe attribute, as in
/// `'{0.__class__.name}'`. A field that ends at the attribute formats as an undefined value.
pub(super) fn refused_field(text: &str, args: &[Value]) -> Option<String> {
    let mut numbering = Numbering::default();
    for field in fields(text) {
        let name = numbering.name(split_field(field).0).ok()?;
        let name = name.split('!').next().unwrap_or_default();
        let (argument, mut accessors) = name.split_at(name.find(['.', '[']).unwrap_or(name.len()));
        let mut owner = match argument.parse::<usize>() {
            Ok(index) => args.get(index).cloned(),
            Err(_) => args.last().and_then(|named| named.get_attr(argument).ok()),
        };
        while let Some(rest) = accessors.strip_prefix(['.', '[']) {
            let item = accessors.starts_with('[');
            let end = rest
                .find(if item { &[']'][..] } else { &['.', '['][..] })
                .unwrap_or(rest.len());
            let (step, tail) = rest.split_at(end);
            accessors = if item {
                tail.strip_prefix(']').unwrap_or_default()
            } else {
                tail
            };
            if unsafe_name(owner.as_ref(), step, item) {
                if accessors.is_empty() {
                    break;
                }
                return Some(refusal(owner.as_ref(), step));
            }
            owner = owner.and_then(|owner| match step.parse::<usize>() {
                Ok(index) if item => owner.get_item_by_index(index).ok(),
                _ => owner.get_attr(step).ok(),
            });
        }
    }
    None
}

/// `text` with every nested field in a spec replaced by its value's text and every automatic
/// field number written out, or `None` when no spec holds a nested field, so such text reaches
/// the formatter unchanged. A malformed field is copied as it stands for the formatter to report.
pub(super) fn expand(text: &str, args: &[Value]) -> Result<Option<String>, Error> {
    if nested_fields(text) == 0 {
        return Ok(None);
    }
    let mut expanded = String::with_capacity(text.len());
    let mut numbering = Numbering::default();
    let mut rest = text;
    while let Some(at) = rest.find(['{', '}']) {
        let (literal, tail) = rest.split_at(at);
        expanded.push_str(literal);
        if tail.starts_with("{{") || tail.starts_with("}}") {
            expanded.push_str(&tail[..2]);
            rest = &tail[2..];
            continue;
        }
        let Some(end) = tail.starts_with('{').then(|| field_end(tail)).flatten() else {
            expanded.push_str(tail);
            return Ok(Some(expanded));
        };
        let (name, spec) = split_field(&tail[1..end]);
        expanded.push('{');
        expanded.push_str(&numbering.name(name)?);
        if let Some(spec) = spec {
            expanded.push(':');
            expand_spec(spec, args, &mut numbering, &mut expanded)?;
        }
        expanded.push('}');
        rest = &tail[end + 1..];
    }
    expanded.push_str(rest);
    Ok(Some(expanded))
}

/// Writes `spec` into `expanded` with each nested field formatted by minijinja on its own.
///
/// Python formats a spec one level deep: a field nested inside a nested field is refused, and
/// so is a nested value whose text holds a brace, which no built-in type takes as a spec.
/// Refusing it here also keeps a value's braces from becoming format markup when the
/// formatter parses the expanded text.
fn expand_spec(
    spec: &str,
    args: &[Value],
    numbering: &mut Numbering,
    expanded: &mut String,
) -> Result<(), Error> {
    let mut rest = spec;
    while let Some(open) = rest.find('{') {
        let (literal, tail) = rest.split_at(open);
        expanded.push_str(literal);
        let Some(close) = field_end(tail) else {
            expanded.push_str(tail);
            return Ok(());
        };
        let nested = &tail[1..close];
        if nested.contains('{') {
            return Err(invalid("Max string recursion exceeded"));
        }
        let (name, inner_spec) = split_field(nested);
        let mut field = format!("{{{}", numbering.name(name)?);
        if let Some(inner_spec) = inner_spec {
            field.push(':');
            field.push_str(inner_spec);
        }
        field.push('}');
        let value = format(FormatStyle::StrFormat, &field, args)?;
        if value.contains(['{', '}']) {
            return Err(invalid("Invalid format specifier"));
        }
        expanded.push_str(&value);
        rest = &tail[close + 1..];
    }
    expanded.push_str(rest);
    Ok(())
}

/// The text inside each replacement field of `text`, in order, skipping escaped braces.
fn fields(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        loop {
            let at = rest.find(['{', '}'])?;
            let tail = &rest[at..];
            if tail.starts_with("{{") || tail.starts_with("}}") {
                rest = &tail[2..];
                continue;
            }
            if let Some(after) = tail.strip_prefix('}') {
                rest = after;
                continue;
            }
            let Some(end) = field_end(tail) else {
                rest = "";
                return None;
            };
            rest = &tail[end + 1..];
            return Some(&tail[1..end]);
        }
    })
}

/// The index of the brace that closes the field `tail` opens, counting nested braces.
fn field_end(tail: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (index, byte) in tail.bytes().enumerate() {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// A field's name and its spec, split at the first `:` outside an index in brackets.
fn split_field(field: &str) -> (&str, Option<&str>) {
    let mut bracketed = false;
    for (index, byte) in field.bytes().enumerate() {
        match byte {
            b'[' => bracketed = true,
            b']' => bracketed = false,
            b':' if !bracketed => return (&field[..index], Some(&field[index + 1..])),
            _ => {}
        }
    }
    (field, None)
}

/// Python's field numbering: a field whose argument part (before any `.`, `[` or `!`) is empty
/// takes the next argument; one starting with a digit numbers manually; the two cannot mix in
/// one format.
#[derive(Default)]
struct Numbering {
    next: usize,
    automatic: bool,
    manual: bool,
}

impl Numbering {
    fn name(&mut self, name: &str) -> Result<String, Error> {
        let (argument, accessors) = name.split_at(name.find(['.', '[', '!']).unwrap_or(name.len()));
        if argument.is_empty() {
            self.automatic = true;
            if self.manual {
                return Err(switch(
                    "manual field specification",
                    "automatic field numbering",
                ));
            }
            self.next += 1;
            return Ok(format!("{}{accessors}", self.next - 1));
        }
        if argument.starts_with(|c: char| c.is_ascii_digit()) {
            self.manual = true;
            if self.automatic {
                return Err(switch(
                    "automatic field numbering",
                    "manual field specification",
                ));
            }
        }
        Ok(name.to_owned())
    }
}

/// A format Python refuses, with fixed text that quotes nothing from the arguments.
fn invalid(message: &'static str) -> Error {
    Error::new(ErrorKind::InvalidOperation, message)
}

fn switch(from: &str, to: &str) -> Error {
    Error::new(
        ErrorKind::InvalidOperation,
        format!("cannot switch from {from} to {to}"),
    )
}

#[cfg(test)]
mod tests {
    use minijinja::Value;
    use minijinja::value::Kwargs;

    use super::super::{RenderError, TemplateMode, Templates};
    use super::{expand, nested_fields};

    #[test]
    fn every_nested_field_is_counted() {
        assert_eq!(nested_fields("{:{}.{}} {{:{x}}} {:{w}} {}"), 3);
    }

    fn expanded(text: &str, args: &[Value]) -> Option<String> {
        expand(text, args).expect("expands")
    }

    #[test]
    fn text_without_a_nested_field_is_left_alone() {
        assert_eq!(expanded("{:>5} {{x}} {0}", &[Value::from(1)]), None);
    }

    #[test]
    fn a_nested_keyword_field_is_written_into_the_spec() {
        let kwargs = Value::from(Kwargs::from_iter([("w", Value::from(3))]));
        assert_eq!(
            expanded("{:{w}}", &[Value::from(1), kwargs]).as_deref(),
            Some("{0:3}")
        );
    }

    #[test]
    fn automatic_numbering_takes_the_field_before_its_nested_fields() {
        let args = [
            Value::from(1),
            Value::from(4),
            Value::from(2),
            Value::from(9),
        ];
        assert_eq!(
            expanded("{:{}.{}} {}", &args).as_deref(),
            Some("{0:4.2} {3}")
        );
    }

    #[test]
    fn an_accessor_or_conversion_alone_numbers_automatically() {
        let args = [
            Value::from(1),
            Value::from(3),
            Value::from(5),
            Value::from(9),
        ];
        assert_eq!(
            expanded("{.real:{}} {!r:{}}", &args).as_deref(),
            Some("{0.real:3} {2!r:9}")
        );
    }

    #[test]
    fn a_nested_value_holding_a_brace_is_refused_without_quoting_it() {
        for value in ["}{0}{", "{", "}"] {
            let kwargs = Value::from(Kwargs::from_iter([("w", Value::from(value))]));
            let error = expand("{:{w}}", &[Value::from(1), kwargs]).expect_err(value);
            assert_eq!(error.detail(), Some("Invalid format specifier"));
        }
    }

    #[test]
    fn a_brace_in_a_nested_value_is_refused_at_runtime_and_in_validation() {
        let context = serde_json::Map::new();
        let control = "{{ '{:{w}}'.format(1, w=3) }}";
        let injected = "{{ '{:{w}}'.format(1, w='}{0}{') }}";
        let runtime =
            |source: &str| Templates::new().render(TemplateMode::StrictWorkflow, source, &context);
        let validation = |source: &str| Templates::new().render_bounded(source, &context, &[]);
        type Render<'a> = &'a dyn Fn(&str) -> Result<String, RenderError>;
        let renders: [(&str, Render<'_>); 2] = [("runtime", &runtime), ("validation", &validation)];
        for (path, render) in renders {
            assert_eq!(render(control), Ok("  1".to_owned()), "{path} control");
            let refused = render(injected).expect_err(path).to_string();
            assert!(
                refused.contains("Invalid format specifier") && !refused.contains("{0}"),
                "{path}: {refused}"
            );
        }
    }

    #[test]
    fn a_field_nested_two_deep_is_refused() {
        let args = [Value::from(1), Value::from(2), Value::from(3)];
        let error = expand("{:{:{}}}", &args).expect_err("two deep");
        assert_eq!(error.detail(), Some("Max string recursion exceeded"));
    }

    #[test]
    fn mixing_numbering_styles_is_refused() {
        let args = [Value::from(1), Value::from(3)];
        assert!(expand("{:{1}}", &args).is_err());
        assert!(expand("{0:{}}", &args).is_err());
    }
}
