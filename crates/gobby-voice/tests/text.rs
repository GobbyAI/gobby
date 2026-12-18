//! Sentence buffering and speech text parity with the Python voice helpers.

use gobby_voice::text::{SentenceBuffer, normalize_tts_text};

#[test]
fn each_fixed_normalizer_pattern_matches_python() {
    let cases = [
        (
            "quote translation",
            "‘Don't’ “stop” — ’word’",
            "Don't stop — word",
            "Plain words stay plain.",
            "Plain words stay plain.",
        ),
        (
            "image",
            "one![hidden](pic.png)two",
            "one two",
            "one[caption](pic.png)two",
            "onecaptiontwo",
        ),
        (
            "link",
            "before [useful words](https://example.invalid) after",
            "before useful words after",
            "before [label] after",
            "before label after",
        ),
        (
            "code fence marker",
            "```rust\nsay hello\n```",
            "say hello",
            "one ```rust two",
            "one rust two",
        ),
        (
            "heading",
            "  ### Headline\nNext",
            "Headline Next",
            "Midline ### Headline",
            "Midline Headline",
        ),
        (
            "blockquote",
            "  > Quoted words\nNext",
            "Quoted words Next",
            "one>two",
            "one two",
        ),
        (
            "unordered list",
            "- item\n+ second\n* third",
            "item second third",
            "before - item",
            "before - item",
        ),
        (
            "ordered list",
            "12) item\n4. next",
            "item next",
            "version 4. next",
            "version 4. next",
        ),
        (
            "task marker",
            "[X]Task and [ ] empty",
            "Task and empty",
            "[y]Task",
            "y Task",
        ),
        (
            "hash number",
            "#12 see:#3 and (#٤)",
            "number 12 see: number 3 and (number ٤)",
            "hash #word",
            "hash word",
        ),
        (
            "markdown marker",
            "alpha**beta_gamma~delta`epsilon",
            "alpha beta gamma delta epsilon",
            "alpha-beta",
            "alpha-beta",
        ),
        (
            "boundary apostrophe",
            "'say' don’t O’Neil ’word’",
            "say don't O'Neil word",
            "don't 3'4",
            "don't 3'4",
        ),
        ("double quote", "a\"b\"c", "abc", "a-b", "a-b"),
        (
            "brackets",
            "aa[bb]{cc}<dd>",
            "aa bb cc dd",
            "aa(bb)",
            "aa(bb)",
        ),
        ("word joiner", "a\\b/c|d", "a b c d", "a-b", "a-b"),
        ("symbol spacer", "a@$b^=c", "a b c", "a+b", "a+b"),
        (
            "okay token",
            "OK o.k. ok!",
            "okay okay okay!",
            "token okay book",
            "token okay book",
        ),
        (
            "spaces",
            "  two\t\n  words  ",
            "two words",
            "single space",
            "single space",
        ),
        (
            "spaces before punctuation",
            "Hi , yes ! who ? end . wait ; now :",
            "Hi, yes! who? end. wait; now:",
            "a b",
            "a b",
        ),
        (
            "replacement order",
            "#7 & 10% [O.K.](https://example.invalid) \"don’t\" ![hidden](image)",
            "number 7 and 10 percent okay don't",
            "already clean",
            "already clean",
        ),
    ];
    for (label, matching, match_output, nonmatching, nonmatch_output) in cases {
        assert_eq!(normalize_tts_text(matching), match_output, "{label}: match");
        assert_eq!(
            normalize_tts_text(nonmatching),
            nonmatch_output,
            "{label}: nonmatch"
        );
    }
}

#[test]
fn boundaries_and_protocol_text_match_python() {
    type Case = (
        &'static str,
        usize,
        &'static [&'static str],
        &'static [&'static [&'static str]],
        &'static [&'static str],
    );
    let cases: &[Case] = &[
        (
            "boundary split across feeds",
            180,
            &["Hello world.", " Next sentence?", " Yes."],
            &[&[], &["Hello world."], &["Next sentence?"]],
            &["Yes."],
        ),
        (
            "too-short prefix joins next sentence",
            180,
            &["Dr. Smith arrived. Next item!"],
            &[&["Dr. Smith arrived."]],
            &["Next item!"],
        ),
        (
            "Unicode length",
            180,
            &["猫。 é. Ça va? 后续"],
            &[&["猫。 é.", "Ça va?"]],
            &["后续"],
        ),
        (
            "short CJK sentence carries by character count",
            180,
            &["猫猫. 好的. "],
            &[&["猫猫. 好的."]],
            &[],
        ),
        (
            "clause then whitespace split",
            10,
            &["short, second; third word."],
            &[&[]],
            &["short,", "second;", "third", "word."],
        ),
        (
            "forced prefix and flush",
            8,
            &["abcdefghijklmnopqrstuvwxyz0123456789", ""],
            &[&["abcdefgh"], &[]],
            &["ijklmnopqrstuvwxyz0123456789"],
        ),
        (
            "whitespace-only flush",
            180,
            &["  \n  ", ""],
            &[&[], &[]],
            &[],
        ),
    ];
    for &(label, limit, fragments, emissions, remaining) in cases {
        let mut buffer = SentenceBuffer::new(4, limit);
        for (fragment, expected) in fragments.iter().zip(emissions) {
            assert_eq!(
                buffer.feed(fragment),
                *expected,
                "{label}: feed {fragment:?}"
            );
        }
        assert_eq!(buffer.flush(), remaining, "{label}: flush");
        assert!(buffer.flush().is_empty(), "{label}: repeated flush");
    }
}
