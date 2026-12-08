//! Perl switch parsing: which file operands an inline `perl -i` loop edits in place
//! (`_perl_arguments.py`).

use std::collections::BTreeSet;

/// The value is the rest of the switch cluster, or the next word when the cluster ends.
const SEPARABLE_VALUE_SWITCHES: &str = "eEI";
/// The value is the rest of the switch cluster, possibly empty; -i's value is the backup suffix.
const ATTACHED_VALUE_SWITCHES: &str = "CdDFimMVx";
const INLINE_PROGRAM_SWITCHES: &str = "eE";
/// -p and -n loop over the operands; -a and -F imply -n.
const LOOP_SWITCHES: &str = "pnaF";
/// Compile-only and terminal modes run no loop; -x changes directory before the program runs.
const OPAQUE_SWITCHES: &str = "chvVx";

fn skip(cluster: &[char], mut pos: usize, digits: impl Fn(char) -> bool) -> usize {
    while cluster.get(pos).is_some_and(|&ch| digits(ch)) {
        pos += 1;
    }
    pos
}

/// The operands an inline `perl -i` loop edits, or `None` when perl stays opaque.
///
/// Only `-i` with an implicit `-p`/`-n` loop over an inline `-e`/`-E` program names its
/// writes. A script file, a bare `-i`, compile-only and terminal modes and `-x` give no
/// writer evidence. Switches end at `--` or the first non-switch word.
pub(crate) fn perl_inplace_operands(words: &[String]) -> Option<Vec<String>> {
    let mut seen = BTreeSet::new();
    let mut index = 1;
    while index < words.len() {
        let word = words[index].as_str();
        if word == "--" {
            index += 1;
            break;
        }
        if !word.starts_with('-') || word == "-" {
            break;
        }
        let cluster: Vec<char> = word.chars().skip(1).collect();
        let mut pos = 0;
        while pos < cluster.len() {
            let switch = cluster[pos];
            pos += 1;
            seen.insert(switch);
            if SEPARABLE_VALUE_SWITCHES.contains(switch) {
                if pos == cluster.len() {
                    index += 1;
                }
                break;
            }
            if ATTACHED_VALUE_SWITCHES.contains(switch) {
                break;
            }
            if switch == '0' && cluster.get(pos) == Some(&'x') {
                pos = skip(&cluster, pos + 1, |ch| ch.is_ascii_hexdigit());
            } else if switch == '0' || switch == 'l' {
                pos = skip(&cluster, pos, |ch| ('0'..='7').contains(&ch));
            }
        }
        index += 1;
    }
    let any = |set: &str| set.chars().any(|switch| seen.contains(&switch));
    (seen.contains(&'i')
        && any(INLINE_PROGRAM_SWITCHES)
        && any(LOOP_SWITCHES)
        && !any(OPAQUE_SWITCHES))
    .then(|| words.get(index..).unwrap_or_default().to_vec())
}
