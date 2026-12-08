//! Unicode properties and casing pinned to the condition language's Python oracle.

mod data;

fn in_ranges(character: char, ranges: &[(u32, u32)]) -> bool {
    let code = u32::from(character);
    let index = ranges.partition_point(|&(_, end)| end < code);
    ranges.get(index).is_some_and(|&(start, _)| start <= code)
}

pub(super) fn is_printable(character: char) -> bool {
    in_ranges(character, data::PRINTABLE)
}

pub(crate) fn is_space(character: char) -> bool {
    character.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&character)
}

pub(super) fn decimal(character: char) -> Option<u32> {
    let code = u32::from(character);
    let after = data::DECIMAL_ZEROS.partition_point(|&zero| zero <= code);
    let digit = code - *data::DECIMAL_ZEROS.get(after.checked_sub(1)?)?;
    (digit <= 9).then_some(digit)
}

fn push_mapping(
    output: &mut String,
    character: char,
    deltas: &[(u32, u32, i32)],
    expansions: &[(u32, &str)],
) {
    let code = u32::from(character);
    if let Ok(index) = expansions.binary_search_by_key(&code, |&(code, _)| code) {
        output.push_str(expansions[index].1);
        return;
    }
    let index = deltas.partition_point(|&(_, end, _)| end < code);
    let mapped = deltas.get(index).and_then(|&(start, _, delta)| {
        (start <= code)
            .then(|| char::from_u32(code.wrapping_add_signed(delta)))
            .flatten()
    });
    output.push(mapped.unwrap_or(character));
}

pub(super) fn uppercase(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    for character in text.chars() {
        push_mapping(
            &mut output,
            character,
            data::UPPER_DELTAS,
            data::UPPER_EXPANSIONS,
        );
    }
    output
}

pub(super) fn lowercase(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut previous_cased = false;
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        if character == 'Σ'
            && previous_cased
            && !characters
                .clone()
                .find(|&next| !in_ranges(next, data::IGNORABLE))
                .is_some_and(|next| in_ranges(next, data::CASED))
        {
            output.push('ς');
        } else {
            push_mapping(
                &mut output,
                character,
                data::LOWER_DELTAS,
                data::LOWER_EXPANSIONS,
            );
        }
        if !in_ranges(character, data::IGNORABLE) {
            previous_cased = in_ranges(character, data::CASED);
        }
    }
    output
}
