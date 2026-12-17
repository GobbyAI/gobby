//! Telegram outbound formatting vectors, each computed by running the Python
//! formatter (`markdown_to_telegram_html_chunks` and `_labeled_chunks`) on the input.

use gobby_comms::telegram_formatting::{
    FormattingError, TELEGRAM_MAX_MESSAGE_LENGTH, labeled_chunks, markdown_to_telegram_html_chunks,
};

fn chunks(content: &str, limit: usize) -> Result<Vec<String>, FormattingError> {
    markdown_to_telegram_html_chunks(content, limit)
}

fn owned(expected: Result<Vec<&str>, FormattingError>) -> Result<Vec<String>, FormattingError> {
    expected.map(|items| items.into_iter().map(str::to_owned).collect())
}

#[test]
fn the_limit_is_pythons() {
    assert_eq!(TELEGRAM_MAX_MESSAGE_LENGTH, 4096);
}

#[test]
fn chunks_empty() {
    assert_eq!(chunks("", 10), owned(Ok(vec![""])));
}

#[test]
fn chunks_plain_escape() {
    assert_eq!(
        chunks("a < b & c > d \"q\" 'x'", 4096),
        owned(Ok(vec!["a &lt; b &amp; c &gt; d \"q\" 'x'"]))
    );
}

#[test]
fn chunks_bold_star() {
    assert_eq!(
        chunks("**bold** text", 4096),
        owned(Ok(vec!["<b>bold</b> text"]))
    );
}

#[test]
fn chunks_bold_underscore() {
    assert_eq!(chunks("__bold__", 4096), owned(Ok(vec!["<b>bold</b>"])));
}

#[test]
fn chunks_italic_star() {
    assert_eq!(
        chunks("*it* and _it_", 4096),
        owned(Ok(vec!["<i>it</i> and <i>it</i>"]))
    );
}

#[test]
fn chunks_underscore_inside_word() {
    assert_eq!(
        chunks("snake_case_name here", 4096),
        owned(Ok(vec!["snake_case_name here"]))
    );
}

#[test]
fn chunks_star_inside_word() {
    assert_eq!(chunks("a*b*c", 4096), owned(Ok(vec!["a<i>b</i>c"])));
}

#[test]
fn chunks_open_before_space() {
    assert_eq!(
        chunks("* not italic*", 4096),
        owned(Ok(vec!["* not italic*"]))
    );
}

#[test]
fn chunks_close_after_space() {
    assert_eq!(
        chunks("*not italic *", 4096),
        owned(Ok(vec!["*not italic *"]))
    );
}

#[test]
fn chunks_unclosed_bold() {
    assert_eq!(
        chunks("**never closed", 4096),
        owned(Ok(vec!["<i></i>never closed"]))
    );
}

#[test]
fn chunks_escaped_star() {
    assert_eq!(
        chunks("\\*literal\\* and \\\\*it*", 4096),
        owned(Ok(vec!["*literal* and \\<i>it</i>"]))
    );
}

#[test]
fn chunks_trailing_backslash() {
    assert_eq!(chunks("end\\", 4096), owned(Ok(vec!["end\\"])));
}

#[test]
fn chunks_inline_code() {
    assert_eq!(
        chunks("use `a < b` here", 4096),
        owned(Ok(vec!["use <code>a &lt; b</code> here"]))
    );
}

#[test]
fn chunks_empty_backticks() {
    assert_eq!(chunks("``", 4096), owned(Ok(vec!["``"])));
}

#[test]
fn chunks_code_no_markdown_inside() {
    assert_eq!(
        chunks("`**not bold**`", 4096),
        owned(Ok(vec!["<code>**not bold**</code>"]))
    );
}

#[test]
fn chunks_fence_with_lang() {
    assert_eq!(
        chunks("```rust\nfn main() {}\n```", 4096),
        owned(Ok(vec!["<pre><code>fn main() {}\n</code></pre>"]))
    );
}

#[test]
fn chunks_fence_lang_with_space() {
    assert_eq!(
        chunks("```two words\nbody\n```", 4096),
        owned(Ok(vec!["<pre><code>two words\nbody\n</code></pre>"]))
    );
}

#[test]
fn chunks_fence_single_line() {
    assert_eq!(
        chunks("```inline```", 4096),
        owned(Ok(vec!["<pre><code>inline</code></pre>"]))
    );
}

#[test]
fn chunks_fence_unclosed() {
    assert_eq!(
        chunks("```never closed", 4096),
        owned(Ok(vec!["```never closed"]))
    );
}

#[test]
fn chunks_escaped_backtick() {
    assert_eq!(chunks("\\`not code`", 4096), owned(Ok(vec!["`not code`"])));
}

#[test]
fn chunks_link_https() {
    assert_eq!(
        chunks("see [docs](https://example.com/a?b=1&c=2)", 4096),
        owned(Ok(vec![
            "see <a href=\"https://example.com/a?b=1&amp;c=2\">docs</a>"
        ]))
    );
}

#[test]
fn chunks_link_mailto() {
    assert_eq!(
        chunks("[mail](mailto:a@b.c)", 4096),
        owned(Ok(vec!["<a href=\"mailto:a@b.c\">mail</a>"]))
    );
}

#[test]
fn chunks_link_tg() {
    assert_eq!(
        chunks("[tg](tg://resolve?domain=x)", 4096),
        owned(Ok(vec!["<a href=\"tg://resolve?domain=x\">tg</a>"]))
    );
}

#[test]
fn chunks_link_upper_scheme() {
    assert_eq!(
        chunks("[x](HTTPS://EXAMPLE.COM)", 4096),
        owned(Ok(vec!["<a href=\"HTTPS://EXAMPLE.COM\">x</a>"]))
    );
}

#[test]
fn chunks_link_javascript() {
    assert_eq!(
        chunks("[x](javascript:alert(1))", 4096),
        owned(Ok(vec!["[x](javascript:alert(1))"]))
    );
}

#[test]
fn chunks_link_no_scheme() {
    assert_eq!(
        chunks("[x](example.com)", 4096),
        owned(Ok(vec!["[x](example.com)"]))
    );
}

#[test]
fn chunks_link_space_in_url() {
    assert_eq!(
        chunks("[x](https://a b)", 4096),
        owned(Ok(vec!["[x](https://a b)"]))
    );
}

#[test]
fn chunks_link_padded_url() {
    assert_eq!(
        chunks("[x]( https://a.b )", 4096),
        owned(Ok(vec!["<a href=\"https://a.b\">x</a>"]))
    );
}

#[test]
fn chunks_link_empty_url() {
    assert_eq!(chunks("[x]()", 4096), owned(Ok(vec!["[x]()"])));
}

#[test]
fn chunks_link_quote_in_url() {
    assert_eq!(
        chunks("[x](https://a.b/\"onmouseover=\")", 4096),
        owned(Ok(vec![
            "<a href=\"https://a.b/&quot;onmouseover=&quot;\">x</a>"
        ]))
    );
}

#[test]
fn chunks_link_bold_label() {
    assert_eq!(
        chunks("[**b** and *i*](https://a.b)", 4096),
        owned(Ok(vec![
            "<a href=\"https://a.b\"><b>b</b> and <i>i</i></a>"
        ]))
    );
}

#[test]
fn chunks_link_nested_link_label() {
    assert_eq!(
        chunks("[[in](https://i.j)](https://a.b)", 4096),
        owned(Ok(vec!["<a href=\"https://i.j\">[in</a>](https://a.b)"]))
    );
}

#[test]
fn chunks_link_unclosed() {
    assert_eq!(
        chunks("[x](https://a.b", 4096),
        owned(Ok(vec!["[x](https://a.b"]))
    );
}

#[test]
fn chunks_link_ipv6_ok() {
    assert_eq!(
        chunks("[x](http://[::1]:8080/p)", 4096),
        owned(Ok(vec!["<a href=\"http://[::1]:8080/p\">x</a>"]))
    );
}

#[test]
fn chunks_link_ipv6_scope_ok() {
    assert_eq!(
        chunks("[x](http://[fe80::1%25eth0]/)", 4096),
        owned(Ok(vec!["<a href=\"http://[fe80::1%25eth0]/\">x</a>"]))
    );
}

#[test]
fn chunks_link_ipv6_bad() {
    assert_eq!(
        chunks("[x](http://[nothex]/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_ipv4_bracketed() {
    assert_eq!(
        chunks("[x](http://[127.0.0.1]/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_bracket_open_only() {
    assert_eq!(
        chunks("[x](http://[::1/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_bracket_close_only() {
    assert_eq!(
        chunks("[x](http://::1]/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_bracket_prefix() {
    assert_eq!(
        chunks("[x](http://a[::1]/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_bracket_bad_port() {
    assert_eq!(
        chunks("[x](http://[::1]x/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_ipvfuture_ok() {
    assert_eq!(
        chunks("[x](http://[v1.abc]/)", 4096),
        owned(Ok(vec!["<a href=\"http://[v1.abc]/\">x</a>"]))
    );
}

#[test]
fn chunks_link_ipvfuture_bad() {
    assert_eq!(
        chunks("[x](http://[v.abc]/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_userinfo_bracket() {
    assert_eq!(
        chunks("[x](http://[a]@host/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_unsafe_scheme_bad_netloc() {
    assert_eq!(
        chunks("[x](ftp://[::1/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_nfkc_expands() {
    assert_eq!(
        chunks("[x](http://ex\u{2100}ample.com/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_nfkc_harmless() {
    assert_eq!(
        chunks("[x](http://b\u{fc}cher.de/)", 4096),
        owned(Ok(vec!["<a href=\"http://b\u{fc}cher.de/\">x</a>"]))
    );
}

#[test]
fn chunks_link_fullwidth_host() {
    assert_eq!(
        chunks("[x](http://\u{ff45}xample.com/)", 4096),
        owned(Ok(vec!["<a href=\"http://\u{ff45}xample.com/\">x</a>"]))
    );
}

#[test]
fn chunks_link_ipv6_mapped_v4() {
    assert_eq!(
        chunks("[x](http://[::ffff:1.2.3.4]/)", 4096),
        owned(Ok(vec!["<a href=\"http://[::ffff:1.2.3.4]/\">x</a>"]))
    );
}

#[test]
fn chunks_link_ipv6_double_gap() {
    assert_eq!(
        chunks("[x](http://[1::2::3]/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_ipv6_v4_leading_zero() {
    assert_eq!(
        chunks("[x](http://[::01.2.3.4]/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_ipv6_long_hextet() {
    assert_eq!(
        chunks("[x](http://[12345::]/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_ipv6_leading_colon() {
    assert_eq!(
        chunks("[x](http://[:1]/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_ipv6_nine_parts() {
    assert_eq!(
        chunks("[x](http://[1:2:3:4:5:6:7:8:9]/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_ipv6_full() {
    assert_eq!(
        chunks("[x](http://[1:2:3:4:5:6:7:8]/)", 4096),
        owned(Ok(vec!["<a href=\"http://[1:2:3:4:5:6:7:8]/\">x</a>"]))
    );
}

#[test]
fn chunks_link_ipv6_v4_tail_full() {
    assert_eq!(
        chunks("[x](http://[1:2:3:4:5:6:1.2.3.4]/)", 4096),
        owned(Ok(vec!["<a href=\"http://[1:2:3:4:5:6:1.2.3.4]/\">x</a>"]))
    );
}

#[test]
fn chunks_link_ipv6_unspecified() {
    assert_eq!(
        chunks("[x](http://[::]/)", 4096),
        owned(Ok(vec!["<a href=\"http://[::]/\">x</a>"]))
    );
}

#[test]
fn chunks_link_ipv6_leading_zero_hextet() {
    assert_eq!(
        chunks("[x](http://[0001::0002]/)", 4096),
        owned(Ok(vec!["<a href=\"http://[0001::0002]/\">x</a>"]))
    );
}

#[test]
fn chunks_link_ipv6_empty_scope() {
    assert_eq!(
        chunks("[x](http://[::1%]/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_ipv6_double_scope() {
    assert_eq!(
        chunks("[x](http://[::1%a%b]/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_ipv6_scope_unicode() {
    assert_eq!(
        chunks("[x](http://[::1%\u{e9}]/)", 4096),
        owned(Ok(vec!["<a href=\"http://[::1%\u{e9}]/\">x</a>"]))
    );
}

#[test]
fn chunks_link_ipv6_upper_hex() {
    assert_eq!(
        chunks("[x](http://[FE80::ABCD]/)", 4096),
        owned(Ok(vec!["<a href=\"http://[FE80::ABCD]/\">x</a>"]))
    );
}

#[test]
fn chunks_link_ipv6_trailing_single_colon() {
    assert_eq!(
        chunks("[x](http://[1:2:3:4:5:6:7:]/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_ipv6_gap_eight_parts() {
    assert_eq!(
        chunks("[x](http://[1:2:3:4::5:6:7:8]/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_ipv6_gap_seven_parts() {
    assert_eq!(
        chunks("[x](http://[1:2:3::4:5:6:7]/)", 4096),
        owned(Ok(vec!["<a href=\"http://[1:2:3::4:5:6:7]/\">x</a>"]))
    );
}

#[test]
fn chunks_link_ipv6_port_ok() {
    assert_eq!(
        chunks("[x](http://[::1]:99999/)", 4096),
        owned(Ok(vec!["<a href=\"http://[::1]:99999/\">x</a>"]))
    );
}

#[test]
fn chunks_link_ipv6_empty_brackets() {
    assert_eq!(
        chunks("[x](http://[]/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_userinfo_ipv4_host() {
    assert_eq!(
        chunks("[x](http://[a]@1.2.3.4/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_query_before_bracket() {
    assert_eq!(
        chunks("[x](http://a.b?[)", 4096),
        owned(Ok(vec!["<a href=\"http://a.b?[\">x</a>"]))
    );
}

#[test]
fn chunks_link_no_scheme_netloc_bad() {
    assert_eq!(
        chunks("[x](//[::1/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_nfkc_at_sign() {
    assert_eq!(
        chunks("[x](http://a\u{fe6b}b/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_nfkc_in_userinfo() {
    assert_eq!(
        chunks("[x](http://\u{2100}@a.b/)", 4096),
        owned(Err(FormattingError::InvalidLinkUrl))
    );
}

#[test]
fn chunks_link_nfkc_in_path_ok() {
    assert_eq!(
        chunks("[x](http://a.b/\u{2100})", 4096),
        owned(Ok(vec!["<a href=\"http://a.b/\u{2100}\">x</a>"]))
    );
}

#[test]
fn chunks_underscore_after_vowel_sign() {
    assert_eq!(
        chunks("\u{915}\u{93e}_x_", 4096),
        owned(Ok(vec!["\u{915}\u{93e}<i>x</i>"]))
    );
}

#[test]
fn chunks_underscore_after_roman_numeral() {
    assert_eq!(chunks("\u{2160}_x_", 4096), owned(Ok(vec!["\u{2160}_x_"])));
}

#[test]
fn chunks_underscore_after_combining_mark() {
    assert_eq!(
        chunks("e\u{301}_x_", 4096),
        owned(Ok(vec!["e\u{301}<i>x</i>"]))
    );
}

#[test]
fn chunks_link_scheme_digit_first() {
    assert_eq!(
        chunks("[x](1http://a.b)", 4096),
        owned(Ok(vec!["[x](1http://a.b)"]))
    );
}

#[test]
fn chunks_link_scheme_bad_char() {
    assert_eq!(
        chunks("[x](ht_tp://a.b)", 4096),
        owned(Ok(vec!["[x](ht_tp://a.b)"]))
    );
}

#[test]
fn chunks_link_control_char() {
    assert_eq!(
        chunks("[x](https://a.b/\u{7f})", 4096),
        owned(Ok(vec!["<a href=\"https://a.b/\u{7f}\">x</a>"]))
    );
}

#[test]
fn chunks_nested_depth_limit() {
    assert_eq!(
        chunks(
            "*_*_*_*_*_*_*_*_*_*_*_*_*_*_*_*_*_*_*_*_*_x_*_*_*_*_*_*_*_*_*_*_*_*_*_*_*_*_*_*_*_*_*",
            4096
        ),
        owned(Ok(vec![
            "<i>_</i><i>*</i><i>_</i><i>*</i><i>_</i><i>*</i><i>_</i><i>*</i><i>_</i><i>*</i><i>_</i><i>*</i><i>_</i><i>*</i>x_<i>_</i><i>*</i><i>_</i><i>*</i><i>_</i><i>*</i><i>_</i><i>*</i><i>_</i><i>*</i><i>_</i><i>*</i><i>_</i>_*"
        ]))
    );
}

#[test]
fn chunks_deep_bold_nesting() {
    assert_eq!(
        chunks(
            "[0](https://a.b/0) [1](https://a.b/1) [2](https://a.b/2) ",
            4096
        ),
        owned(Ok(vec![
            "<a href=\"https://a.b/0\">0</a> <a href=\"https://a.b/1\">1</a> <a href=\"https://a.b/2\">2</a> "
        ]))
    );
}

#[test]
fn chunks_deep_links() {
    assert_eq!(
        chunks(
            "[[[[[[[[[[[[[[[[[[x](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)",
            4096
        ),
        owned(Ok(vec![
            "<a href=\"https://a.b\">[[[[[[[[[[[[[[[[[x</a>](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)](https://a.b)"
        ]))
    );
}

#[test]
fn chunks_unicode_plain() {
    assert_eq!(
        chunks("h\u{e9}llo w\u{f6}rld \u{1f600}", 4096),
        owned(Ok(vec!["h\u{e9}llo w\u{f6}rld \u{1f600}"]))
    );
}

#[test]
fn chunks_chunk_words() {
    assert_eq!(
        chunks("alpha beta gamma delta", 10),
        owned(Ok(vec!["alpha", "beta", "gamma", "delta"]))
    );
}

#[test]
fn chunks_chunk_exact_fit() {
    assert_eq!(chunks("abcdefghij", 10), owned(Ok(vec!["abcdefghij"])));
}

#[test]
fn chunks_chunk_no_space() {
    assert_eq!(
        chunks("abcdefghijklmnopqrstuvwxyz", 10),
        owned(Ok(vec!["abcdefghij", "klmnopqrst", "uvwxyz"]))
    );
}

#[test]
fn chunks_chunk_bold_reopen() {
    assert_eq!(
        chunks("**alpha beta gamma delta epsilon**", 12),
        owned(Ok(vec![
            "<b>alpha beta</b>",
            "<b>gamma delta</b>",
            "<b>epsilon</b>"
        ]))
    );
}

#[test]
fn chunks_chunk_code_no_trim() {
    assert_eq!(
        chunks("`aaaa bbbb cccc dddd`", 7),
        owned(Ok(vec![
            "<code>aaaa bb</code>",
            "<code>bb cccc</code>",
            "<code> dddd</code>"
        ]))
    );
}

#[test]
fn chunks_chunk_pre_no_trim() {
    assert_eq!(
        chunks("```\nline one\nline two\n```", 6),
        owned(Ok(vec![
            "<pre><code>\nline </code></pre>",
            "<pre><code>one\nli</code></pre>",
            "<pre><code>ne two</code></pre>",
            "<pre><code>\n</code></pre>"
        ]))
    );
}

#[test]
fn chunks_chunk_escape_counts_visible() {
    assert_eq!(
        chunks("<<<<<<<<<<&&&&&", 5),
        owned(Ok(vec![
            "&lt;&lt;&lt;&lt;&lt;",
            "&lt;&lt;&lt;&lt;&lt;",
            "&amp;&amp;&amp;&amp;&amp;"
        ]))
    );
}

#[test]
fn chunks_chunk_astral() {
    assert_eq!(
        chunks(
            "\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}",
            3
        ),
        owned(Ok(vec![
            "\u{1f600}\u{1f600}\u{1f600}",
            "\u{1f600}\u{1f600}\u{1f600}",
            "\u{1f600}"
        ]))
    );
}

#[test]
fn chunks_chunk_leading_spaces() {
    assert_eq!(chunks("     word", 3), owned(Ok(vec!["   ", "  w", "ord"])));
}

#[test]
fn chunks_chunk_only_spaces() {
    assert_eq!(
        chunks("          ", 4),
        owned(Ok(vec!["    ", "    ", "  "]))
    );
}

#[test]
fn chunks_chunk_newlines() {
    assert_eq!(
        chunks("one\ntwo\nthree\nfour", 5),
        owned(Ok(vec!["one", "two", "three", "four"]))
    );
}

#[test]
fn chunks_chunk_link_reopen() {
    assert_eq!(
        chunks("[alpha beta gamma](https://a.b)", 6),
        owned(Ok(vec![
            "<a href=\"https://a.b\">alpha</a>",
            "<a href=\"https://a.b\">beta</a>",
            "<a href=\"https://a.b\">gamma</a>"
        ]))
    );
}

#[test]
fn chunks_chunk_size_one() {
    assert_eq!(chunks("ab c", 1), owned(Ok(vec!["a", "b", "c"])));
}

#[test]
fn chunks_chunk_nbsp_split() {
    assert_eq!(chunks("aaaa\u{a0}bbbb", 6), owned(Ok(vec!["aaaa", "bbbb"])));
}

#[test]
fn chunks_chunk_fs_split() {
    assert_eq!(chunks("aaaa\u{1c}bbbb", 6), owned(Ok(vec!["aaaa", "bbbb"])));
}

#[test]
fn chunks_open_on_unit_separator() {
    assert_eq!(chunks("*\u{1f}x*", 4096), owned(Ok(vec!["*\u{1f}x*"])));
}

#[test]
fn chunks_underscore_after_digit() {
    assert_eq!(chunks("1_x_", 4096), owned(Ok(vec!["1_x_"])));
}

#[test]
fn chunks_underscore_after_superscript() {
    assert_eq!(chunks("\u{b2}_x_", 4096), owned(Ok(vec!["\u{b2}_x_"])));
}

#[test]
fn chunks_zero_limit() {
    assert_eq!(
        chunks("abc", 0),
        owned(Err(FormattingError::MaxLengthNotPositive))
    );
}

#[test]
fn chunks_zero_limit_empty() {
    assert_eq!(
        chunks("", 0),
        owned(Err(FormattingError::MaxLengthNotPositive))
    );
}

#[test]
fn labeled_no_label_single() {
    assert_eq!(
        labeled_chunks("short", 4096, None),
        owned(Ok(vec!["short"]))
    );
}

#[test]
fn labeled_no_label_multi() {
    assert_eq!(
        labeled_chunks("alpha beta gamma", 6, None),
        owned(Err(FormattingError::UnlabeledChunks))
    );
}

#[test]
fn labeled_blank_label_multi() {
    assert_eq!(
        labeled_chunks("alpha beta gamma", 6, Some("   ")),
        owned(Err(FormattingError::UnlabeledChunks))
    );
}

#[test]
fn labeled_label_escaped() {
    assert_eq!(
        labeled_chunks("hi", 4096, Some("A<b>&\"c'")),
        owned(Ok(vec!["<b>A&lt;b&gt;&amp;&quot;c&#x27;:</b>\nhi"]))
    );
}

#[test]
fn labeled_label_chunks() {
    assert_eq!(
        labeled_chunks("alpha beta gamma delta", 16, Some("bot")),
        owned(Ok(vec![
            "<b>bot:</b>\nalpha beta",
            "<b>bot:</b>\ngamma delta"
        ]))
    );
}

#[test]
fn labeled_label_too_long() {
    assert_eq!(
        labeled_chunks("x", 4, Some("abc")),
        owned(Err(FormattingError::MaxLengthNotPositive))
    );
}

#[test]
fn labeled_label_exact_zero() {
    assert_eq!(
        labeled_chunks("x", 5, Some("abc")),
        owned(Err(FormattingError::MaxLengthNotPositive))
    );
}

#[test]
fn labeled_label_one_left() {
    assert_eq!(
        labeled_chunks("xy", 6, Some("abc")),
        owned(Ok(vec!["<b>abc:</b>\nx", "<b>abc:</b>\ny"]))
    );
}

#[test]
fn labeled_label_astral() {
    assert_eq!(
        labeled_chunks("hello", 9, Some("\u{1f600}\u{1f600}")),
        owned(Ok(vec!["<b>\u{1f600}\u{1f600}:</b>\nhello"]))
    );
}
