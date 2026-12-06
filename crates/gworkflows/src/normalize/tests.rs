use super::syntax::{
    ShellText, command_substitution, fd_duplication, fd_duplication_word, fd_output_word,
};
use super::{
    HeredocBody, ShellDialect, ShellParseError, ShellToken, extract_heredoc_bodies,
    scan_shell_command, tokenize_shell_command,
};
use crate::normalize as normalize_api;
use serde_json::{Value, json};

#[path = "../../tests/normalize_support/mod.rs"]
mod normalize_support;

// The pair 6 entries are crate-private, so only the unit tests replay them. Declaring
// the pair 6 support here keeps it out of the integration target, which cannot use it.
#[path = "../../tests/normalize_support/pair6.rs"]
mod normalize_pair6;
#[path = "tests/pair6.rs"]
mod pair6;
#[path = "tests/pair6_hand.rs"]
mod pair6_hand;

use normalize_support::fixture::{self, Call, Route};

#[test]
fn shell_scan_oracle_restarts_the_nesting_counter_for_each_scan() {
    let nested = format!("{}a\nb{}", "$(".repeat(24), ")".repeat(24));
    let group = format!("({nested})");
    assert_eq!(
        scan_shell_command(&group, ShellDialect::Bash)
            .expect("Python scans the complete group")
            .tokens,
        [ShellToken {
            value: group,
            quoted: false,
        }],
    );

    let command = format!("echo \"$(cat >out.txt; {nested})\"");
    let scan = scan_shell_command(&command, ShellDialect::Bash)
        .expect("Python scans the quoted substitution");
    let words: Vec<_> = scan
        .tokens
        .iter()
        .map(|token| token.value.as_str())
        .collect();
    assert_eq!(&words[2..], [">", "out.txt"]);
    assert_eq!(
        scan.spans[2..]
            .iter()
            .map(|&(start, end)| &command[start..end])
            .collect::<Vec<_>>(),
        [">", "out.txt"],
    );
}

#[test]
fn shell_scan_oracle_provider_checks_nesting_only_at_expansions() {
    use super::syntax::providers::prepare;

    let command = format!("{}1{}", "$((".repeat(25), "))".repeat(25));
    assert_eq!(
        prepare(&command, 0, false),
        Ok(("__gobby_arithmetic__".to_owned(), Vec::new())),
    );
    assert_eq!(
        prepare("$(echo ok)", 25, true),
        Err(ShellParseError::NestingLimit),
    );
    let loop_lists = |depth| {
        format!(
            "{}echo ok{}",
            "foreach item (".repeat(depth),
            ")".repeat(depth)
        )
    };
    assert_eq!(
        prepare(&loop_lists(64), 0, false),
        Ok(("foreach item __gobby_loop_list__".to_owned(), Vec::new())),
    );
    assert_eq!(
        prepare(&loop_lists(65), 0, false),
        Err(ShellParseError::NestingLimit),
    );
}

#[test]
fn shell_scan_oracle_surrogates_fail_closed_even_in_quoted_children() {
    for command in [
        r"echo $'\ud800'",
        r#"echo "$(printf %s $'\ud800'; cat >out.txt)""#,
        "echo \"$(printf %s $'\\ud800'\ncat >out.txt)\"",
    ] {
        assert_eq!(
            scan_shell_command(command, ShellDialect::Bash),
            Err(ShellParseError::UnrepresentableAnsiScalar),
        );
    }
    let scan = scan_shell_command(r"echo $'\U00110000'", ShellDialect::Bash)
        .expect("Bash preserves an out-of-range escape literally");
    assert_eq!(scan.tokens[1].value, r"\U00110000");
    let scan = scan_shell_command(
        r#"echo "$(printf %s $'\U00110000'; cat >out.txt)""#,
        ShellDialect::Bash,
    )
    .expect("literal child escapes keep sibling redirects");
    assert_eq!(scan.tokens[2].value, ">");
    assert_eq!(scan.tokens[3].value, "out.txt");
}

#[test]
fn shell_scan_oracle_provider_data_distinguishes_word_expansions() {
    use super::syntax::providers::prepare;

    assert_eq!(
        prepare("$(do${x", 0, true),
        Err(ShellParseError::UnclosedWordExpansion),
    );
    assert_eq!(
        prepare("$(echo x", 0, true),
        Ok(("__gobby_expansion__".to_owned(), vec!["echo x".to_owned()])),
    );
}

#[test]
fn malformed_shell_input_matches_python() {
    let malformed_heredoc = "cat <<EOF\nx\nEOF\n'";
    assert!(extract_heredoc_bodies(malformed_heredoc).is_empty());
    assert_eq!(
        tokenize_shell_command(malformed_heredoc, None),
        Err(ShellParseError::UnclosedQuoteOrEscape),
    );

    for command in ["echo 'unterminated", "echo \"unterminated", "echo \\"] {
        assert_eq!(
            scan_shell_command(command, ShellDialect::Bash),
            Err(ShellParseError::UnclosedQuoteOrEscape),
            "{command:?}",
        );
    }

    let command = "cat <<'OUT'\ncat <<IN\nhello\nIN\nOUT\n";
    let result = scan_shell_command(command, ShellDialect::Bash);
    assert_eq!(
        result.map(|scan| scan.heredocs),
        Ok(vec![HeredocBody {
            text: "cat <<IN\nhello\nIN".into(),
            quoted: true,
            terminated: true,
            opener: 2,
            start: 12,
            end: command.chars().count(),
        }]),
    );

    let command = "echo é '🙂'";
    assert_eq!(
        scan_shell_command(command, ShellDialect::Bash).map(|scan| scan.spans),
        Ok(vec![(0, 4), (5, 6), (7, 10)]),
        "shell source spans use Unicode code points",
    );
}

#[test]
fn shell_patterns_match_python_cases() {
    // _normalization_shell.py:67
    for (text, expected) in [
        ("echo $(printf ok)", Some(5)),
        ("$\\\n(printf ok)", Some(0)),
        ("echo \u{60}printf ok\u{60}", Some(5)),
        ("$((3 + 4))", None),
        ("$(\\\n(3 + 4))", None),
        ("plain", None),
    ] {
        assert_eq!(command_substitution(text), Ok(expected), "{text:?}");
    }

    // _shell_syntax.py:8-10
    for (text, start, expected) in [
        (">&2 ", 0, Some(3)),
        ("x>&-", 1, Some(4)),
        (">\\\n&\\\n12;", 0, Some(8)),
        (">&2x", 0, None),
        (">&", 0, None),
    ] {
        assert_eq!(
            fd_duplication(&ShellText::new(text), start),
            Ok(expected),
            "{text:?}"
        );
    }

    // _normalization_shell.py:56,59 and _normalization_redirects.py:274.
    assert!(fd_output_word("1>\n"));
    assert!(fd_output_word("2>>|\n"));
    assert!(!fd_output_word("1>\n\n"));
    assert!(fd_duplication_word("1>&-\n"));
    assert!(!fd_duplication_word("1>&-\n\n"));
}

#[test]
fn normalizer_corpus_accounts_for_every_owned_vector() {
    let corpus = fixture::load();
    fixture::verify_inventory(&corpus);
    fixture::verify_known_bad_ownership();
    normalize_support::entry::assert_rows(&corpus.vectors, Route::Private, private_entry);
}

fn private_entry(entry: &str, call: &Call) -> Result<Value, String> {
    use super::ansi_c;
    use super::shell::{self, heredoc, substitution};
    use super::syntax::{self, case, providers};
    use super::{ShellToken, stdin, words};
    use serde::de::DeserializeOwned;

    fn decode<T: DeserializeOwned>(value: &Value) -> Result<T, String> {
        serde_json::from_value(value.clone()).map_err(|err| err.to_string())
    }

    fn argument<T: DeserializeOwned>(call: &Call, index: usize) -> Result<T, String> {
        decode(
            call.args
                .get(index)
                .ok_or_else(|| format!("missing argument {index}"))?,
        )
    }

    fn keyword<T: DeserializeOwned>(call: &Call, name: &str, default: T) -> Result<T, String> {
        call.kwargs.get(name).map_or(Ok(default), decode)
    }

    fn token(value: &Value) -> Result<ShellToken, String> {
        Ok(ShellToken {
            value: decode(value.get("value").ok_or("missing token value")?)?,
            quoted: decode(value.get("quoted").ok_or("missing quote flag")?)?,
        })
    }

    fn tokens(value: &Value) -> Result<Vec<ShellToken>, String> {
        value
            .as_array()
            .ok_or("expected token list")?
            .iter()
            .map(token)
            .collect()
    }

    fn token_value(token: &ShellToken) -> Value {
        json!({"value": token.value, "quoted": token.quoted})
    }

    fn result<T: serde::Serialize, E>(result: Result<T, E>) -> Value {
        match result {
            Ok(value) => json!(value),
            Err(_) => json!({"raised": "ValueError"}),
        }
    }

    let name = entry
        .strip_prefix("gobby.hooks.")
        .ok_or("not a hook entry")?;
    let first = || {
        call.args
            .first()
            .ok_or_else(|| "missing argument 0".to_string())
    };
    let indexed = |index| {
        call.args
            .get(index)
            .ok_or_else(|| format!("missing argument {index}"))
    };
    let word = || {
        first()?
            .as_str()
            .ok_or_else(|| "expected a string".to_string())
    };
    let text = || word().map(ShellText::new);
    let index = || argument::<usize>(call, 1);
    let depth = || keyword(call, "depth", 0);
    let backtick = || keyword(call, "backtick", false);
    let allowed: &[&str] = match name {
        "_ansi_c.decode_ansi_c_escape" => &["dialect"],
        "_case_syntax._balanced_parens_end" | "_case_syntax._word_expansion_end" => &["depth"],
        "_case_syntax._word_end" => &["depth", "backtick"],
        "_normalization_shell._compound_word_end" => &["word_start"],
        "_provider_shell_syntax._prepare" => &["data"],
        "_shell_execution_words.option_word_count" => &["infer_long_options", "flag_options"],
        _ => &[],
    };
    if let Some(unexpected) = call
        .kwargs
        .keys()
        .find(|key| !allowed.contains(&key.as_str()))
    {
        return Err(format!("unexpected keyword {unexpected} for {entry}"));
    }

    Ok(match name {
        "_ansi_c._digits" => {
            let alphabet: String = argument(call, 2)?;
            json!(ansi_c::digits(
                text()?.chars(),
                index()?,
                &alphabet,
                argument(call, 3)?
            ))
        }
        "_ansi_c._zsh_modified" => result(ansi_c::zsh_modified(text()?.chars(), index()?)),
        "_ansi_c.decode_ansi_c_escape" => {
            let dialect = match call
                .kwargs
                .get("dialect")
                .and_then(Value::as_str)
                .unwrap_or("bash")
            {
                "bash" => ShellDialect::Bash,
                "zsh" => ShellDialect::Zsh,
                _ => return Err("unknown shell dialect".into()),
            };
            result(ansi_c::decode_ansi_c_escape(
                text()?.chars(),
                index()?,
                dialect,
            ))
        }
        "_ansi_c.opens_ansi_c_quote" => {
            result(ansi_c::opens_ansi_c_quote(text()?.chars(), index()?))
        }
        "_case_syntax._balanced_parens_end" => {
            result(case::balanced_parens_end(&text()?, index()?, depth()?))
        }
        "_case_syntax._word_end" => {
            result(case::word_end(&text()?, index()?, depth()?, backtick()?))
        }
        "_case_syntax._word_expansion_end" => {
            result(case::word_expansion_end(&text()?, index()?, depth()?))
        }
        "_case_syntax.case_pattern_end" => result(case::case_pattern_end(
            &text()?,
            index()?,
            argument(call, 2)?,
        )),
        "_case_syntax.pid_parameter_end" => json!(case::pid_parameter_end(&text()?, index()?)),
        "_normalization_shell._cached_substitution_end"
        | "_normalization_shell._find_substitution_end"
        | "_normalization_shell._substitution_end" => result(substitution::substitution_end(
            &text()?,
            index()?,
            argument(call, 2)?,
            argument(call, 3)?,
        )),
        "_normalization_shell._compound_word_end" => result(substitution::compound_word_end(
            &text()?,
            index()?,
            keyword(call, "word_start", false)?,
        )),
        "_normalization_shell._contains_unexpanded_shell_reference" => {
            json!(shell::contains_unexpanded_shell_reference(word()?))
        }
        "_normalization_shell._double_bracket_end" => {
            json!(substitution::double_bracket_end(&text()?, index()?))
        }
        "_normalization_shell._input_redirection_paths" => {
            json!(shell::input_redirection_paths(&tokens(first()?)?))
        }
        "_normalization_shell._is_env_assignment" => json!(shell::is_env_assignment(word()?)),
        "_normalization_shell._looks_file_like" => json!(
            argument::<Option<String>>(call, 0)?
                .as_deref()
                .is_some_and(shell::looks_file_like)
        ),
        "_normalization_shell._looks_path_target" => json!(
            argument::<Option<String>>(call, 0)?
                .as_deref()
                .is_some_and(shell::looks_path_target)
        ),
        "_normalization_shell._quoted_substitution_close" => {
            result(substitution::quoted_substitution_close(&text()?, index()?))
        }
        "_normalization_shell._quoted_tilde_word" => {
            let raw: String = argument(call, 1)?;
            json!(shell::quoted_tilde_word(word()?, &raw))
        }
        "_normalization_shell._shell_positional_args" => {
            let words: Vec<String> = argument(call, 0)?;
            json!(shell::shell_positional_args(&words))
        }
        "_normalization_shell._skip_heredocs" => {
            let tokens = tokens(indexed(1)?)?;
            if tokens.len() < 2 {
                indexed(2)?.clone()
            } else {
                json!(heredoc::skip_heredocs(
                    &text()?,
                    &tokens,
                    argument(call, 2)?
                ))
            }
        }
        "_normalization_shell._substitution_output_redirects" => {
            let redirects =
                substitution::substitution_output_redirects(&text()?, index()?, argument(call, 2)?);
            result(redirects.map(|redirects| {
                redirects
                    .iter()
                    .map(|(token, span)| json!([token_value(token), span]))
                    .collect::<Vec<_>>()
            }))
        }
        "_normalization_shell.backtick_body" => json!(substitution::backtick_body(word()?)),
        "_normalization_shell.has_shell_input_redirection" => {
            json!(shell::has_shell_input_redirection(&tokens(first()?)?))
        }
        "_normalization_shell.is_dynamic_program_word" => {
            json!(shell::is_dynamic_program_word(word()?))
        }
        "_normalization_shell.is_fd_duplication_token" => {
            json!(shell::is_fd_duplication_token(&token(first()?)?))
        }
        "_normalization_shell.is_shell_input_redirection_token" => {
            json!(shell::is_shell_input_redirection_token(&token(first()?)?))
        }
        "_normalization_shell.is_shell_output_redirection_token" => {
            json!(shell::is_shell_output_redirection_token(&token(first()?)?))
        }
        "_normalization_shell.is_unquoted_shell_control_token" => {
            json!(shell::is_unquoted_shell_control_token(&token(first()?)?))
        }
        "_normalization_shell.shell_token_values" => json!(
            tokens(first()?)?
                .into_iter()
                .map(|token| token.value)
                .collect::<Vec<_>>()
        ),
        "_normalization_shell.strip_input_redirections"
        | "_normalization_shell.strip_output_redirections" => {
            let output = name.ends_with("strip_output_redirections");
            json!(
                shell::strip_redirections(&tokens(first()?)?, output)
                    .iter()
                    .map(token_value)
                    .collect::<Vec<_>>()
            )
        }
        "_normalization_shell_stdin._literal_printf" => {
            let args: Vec<String> = argument(call, 0)?;
            json!(stdin::literal_printf(&args))
        }
        "_normalization_shell_stdin._safe_stdin_options" => {
            let args: Vec<String> = argument(call, 0)?;
            let shell: String = argument(call, 1)?;
            json!(stdin::safe_stdin_options(&args, &shell))
        }
        "_provider_shell_syntax._group_spans" => match providers::group_spans(&text()?) {
            Ok(groups) => {
                let braces: serde_json::Map<_, _> = groups
                    .braces
                    .iter()
                    .map(|(start, end)| {
                        (start.to_string(), end.map_or(json!(-1), |end| json!(end)))
                    })
                    .collect();
                json!([
                    braces,
                    groups.compounds,
                    groups.functions,
                    groups.loop_lists
                ])
            }
            Err(_) => json!({"raised": "ValueError"}),
        },
        "_provider_shell_syntax._prepare" => result(providers::prepare(
            word()?,
            index()?,
            keyword(call, "data", false)?,
        )),
        "_shell_execution_words._split_env_argv" => result(words::split_env_argv(word()?)),
        "_shell_execution_words._unwrap" => {
            let args: Vec<String> = argument(call, 0)?;
            json!(words::unwrap(&args, words::UnwrapOptions::default()).words)
        }
        "_shell_execution_words.option_word_count" => {
            let values: Vec<String> = argument(call, 1)?;
            let flags: Vec<String> = keyword(call, "flag_options", Vec::new())?;
            let values: Vec<_> = values.iter().map(String::as_str).collect();
            let flags: Vec<_> = flags.iter().map(String::as_str).collect();
            json!(words::option_word_count(
                word()?,
                &values,
                keyword(call, "infer_long_options", false)?,
                &flags
            ))
        }
        "_shell_syntax._compound_comparison_operators" => {
            let mut positions: Vec<_> =
                syntax::compound_comparison_operators(&text()?, index()?, argument(call, 2)?)
                    .into_iter()
                    .collect();
            positions.sort_unstable();
            json!(positions)
        }
        "_shell_syntax._scan_unquoted_shell_operator" => {
            let text = text()?;
            let index = index()?;
            if index >= text.len() {
                json!({"raised": "IndexError"})
            } else {
                result(syntax::scan_unquoted_operator(&text, index))
            }
        }
        "_shell_syntax.joined_prefix_end" => {
            let prefix: String = argument(call, 2)?;
            json!(syntax::joined_prefix_end(&text()?, index()?, &prefix))
        }
        "_shell_syntax.skip_line_continuations" => {
            json!(syntax::skip_line_continuations(&text()?, index()?))
        }
        _ => return Err(format!("no private lexical dispatcher for {name}")),
    })
}
