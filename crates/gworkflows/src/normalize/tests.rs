use super::shell::patterns::{
    command_substitution, fd_duplication, fd_duplication_word, fd_output_word,
};
use super::{
    HeredocBody, ShellDialect, ShellParseError, extract_heredoc_bodies, scan_shell_command,
    tokenize_shell_command,
};
use crate::normalize as normalize_api;
use serde_json::{Value, json};

#[path = "../../tests/normalize_support/mod.rs"]
mod normalize_support;

use normalize_support::fixture::{self, Call, Route};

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
        assert_eq!(fd_duplication(text, start), Ok(expected), "{text:?}");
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

fn private_entry(entry: &str, _call: &Call) -> Result<Value, String> {
    let short = entry
        .strip_prefix("gobby.hooks.")
        .ok_or("not a hook entry")?;
    // Neutral results until the pair's green ports each helper. Keep this dispatch
    // explicit so the replay cannot accept an owned but unimplemented entry.
    let outcome = match short {
        "_ansi_c._digits"
        | "_shell_execution_words.option_word_count"
        | "_shell_syntax.skip_line_continuations" => json!(0),
        "_ansi_c.opens_ansi_c_quote"
        | "_normalization_shell._contains_unexpanded_shell_reference"
        | "_normalization_shell._is_env_assignment"
        | "_normalization_shell._looks_file_like"
        | "_normalization_shell._looks_path_target"
        | "_normalization_shell._quoted_tilde_word"
        | "_normalization_shell.has_shell_input_redirection"
        | "_normalization_shell.is_dynamic_program_word"
        | "_normalization_shell.is_fd_duplication_token"
        | "_normalization_shell.is_shell_input_redirection_token"
        | "_normalization_shell.is_shell_output_redirection_token"
        | "_normalization_shell.is_unquoted_shell_control_token"
        | "_normalization_shell_stdin._safe_stdin_options" => json!(false),
        "_normalization_shell._input_redirection_paths"
        | "_normalization_shell._shell_positional_args"
        | "_normalization_shell._substitution_output_redirects"
        | "_normalization_shell.shell_token_values"
        | "_normalization_shell.strip_input_redirections"
        | "_normalization_shell.strip_output_redirections"
        | "_shell_execution_words._split_env_argv"
        | "_shell_execution_words._unwrap"
        | "_shell_syntax._compound_comparison_operators" => json!([]),
        "_normalization_shell.backtick_body" | "_normalization_shell_stdin._literal_printf" => {
            json!("")
        }
        "_ansi_c._zsh_modified"
        | "_ansi_c.decode_ansi_c_escape"
        | "_case_syntax._balanced_parens_end"
        | "_case_syntax._word_end"
        | "_case_syntax._word_expansion_end"
        | "_case_syntax.case_pattern_end"
        | "_case_syntax.pid_parameter_end"
        | "_normalization_shell._cached_substitution_end"
        | "_normalization_shell._compound_word_end"
        | "_normalization_shell._double_bracket_end"
        | "_normalization_shell._find_substitution_end"
        | "_normalization_shell._quoted_substitution_close"
        | "_normalization_shell._skip_heredocs"
        | "_normalization_shell._substitution_end"
        | "_provider_shell_syntax._group_spans"
        | "_provider_shell_syntax._prepare"
        | "_shell_syntax._scan_unquoted_shell_operator"
        | "_shell_syntax.joined_prefix_end" => Value::Null,
        _ => return Err(format!("no private lexical dispatcher for {short}")),
    };
    Ok(outcome)
}
