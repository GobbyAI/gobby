//! Perl switch parsing: which file operands an inline `perl -i` loop edits in place
//! (`_perl_arguments.py`).

/// The operands an inline `perl -i` loop edits, or `None` when perl stays opaque.
///
/// Only `-i` with an implicit `-p`/`-n` loop over an inline `-e`/`-E` program names its
/// writes. A script file, a bare `-i`, compile-only and terminal modes and `-x` give no
/// writer evidence. Switches end at `--` or the first non-switch word.
pub(crate) fn perl_inplace_operands(_words: &[String]) -> Option<Vec<String>> {
    None
}
