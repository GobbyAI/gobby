//! Python's character predicates and launcher path names, as the classifier's
//! Python source reads them.
//!
//! Categories come from the Unicode Character Database bundled with
//! `unicode-properties`, so a character assigned in a newer Unicode version than the
//! running Python's can answer differently.

use unicode_properties::{GeneralCategory, GeneralCategoryGroup, UnicodeGeneralCategory};

/// Characters whose Numeric_Type is Digit: `str.isdigit` accepts them, `\d` does not.
///
/// Generated from Python 3.14's `unicodedata` (Unicode 16.0) as the characters for
/// which `isdigit()` holds and `isdecimal()` does not.
const DIGIT_NOT_DECIMAL: [(char, char); 20] = [
    ('\u{B2}', '\u{B3}'),
    ('\u{B9}', '\u{B9}'),
    ('\u{1369}', '\u{1371}'),
    ('\u{19DA}', '\u{19DA}'),
    ('\u{2070}', '\u{2070}'),
    ('\u{2074}', '\u{2079}'),
    ('\u{2080}', '\u{2089}'),
    ('\u{2460}', '\u{2468}'),
    ('\u{2474}', '\u{247C}'),
    ('\u{2488}', '\u{2490}'),
    ('\u{24EA}', '\u{24EA}'),
    ('\u{24F5}', '\u{24FD}'),
    ('\u{24FF}', '\u{24FF}'),
    ('\u{2776}', '\u{277E}'),
    ('\u{2780}', '\u{2788}'),
    ('\u{278A}', '\u{2792}'),
    ('\u{10A40}', '\u{10A43}'),
    ('\u{10E60}', '\u{10E68}'),
    ('\u{11052}', '\u{1105A}'),
    ('\u{1F100}', '\u{1F10A}'),
];

/// Python's `\d` in a `str` pattern: a decimal digit (category Nd).
pub(super) fn is_decimal(c: char) -> bool {
    c.general_category() == GeneralCategory::DecimalNumber
}

/// Python's `str.isdigit` for one character.
pub(super) fn is_digit(c: char) -> bool {
    is_decimal(c)
        || DIGIT_NOT_DECIMAL
            .iter()
            .any(|&(first, last)| (first..=last).contains(&c))
}

/// Python's `str.isdigit` for a whole word (false when empty).
pub(super) fn is_digits(word: &str) -> bool {
    !word.is_empty() && word.chars().all(is_digit)
}

/// Python's `str.isalnum` for one character: a letter or a number category.
pub(super) fn is_alnum(c: char) -> bool {
    matches!(
        c.general_category_group(),
        GeneralCategoryGroup::Letter | GeneralCategoryGroup::Number
    )
}

/// `pathlib.Path(token).name` on this platform.
pub(super) fn path_name(token: &str) -> String {
    path_name_for(token, cfg!(windows))
}

/// `PureWindowsPath(token).name` when `windows`, else `PurePosixPath(token).name`.
fn path_name_for(token: &str, windows: bool) -> String {
    let normalized;
    let mut rest = token;
    if windows {
        normalized = token.replace('\\', "/");
        rest = strip_windows_drive(&normalized);
    }
    rest.split('/')
        .rfind(|part| !part.is_empty() && *part != ".")
        .unwrap_or_default()
        .to_owned()
}

/// The path after a Windows drive (`C:`) or UNC share (`//server/share`), with `/`
/// as the only separator.
fn strip_windows_drive(path: &str) -> &str {
    let mut chars = path.char_indices();
    if let (Some(_), Some((colon, ':'))) = (chars.next(), chars.next()) {
        return &path[colon + 1..];
    }
    let Some(unc) = path
        .strip_prefix("//")
        .filter(|rest| !rest.starts_with('/'))
    else {
        return path;
    };
    let mut components = unc.splitn(3, '/');
    let (_server, _share) = (components.next(), components.next());
    components.next().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digit_predicates_follow_python() {
        // `\d`: decimal digits only.
        assert!(is_decimal('7') && is_decimal('\u{663}'));
        assert!(!is_decimal('\u{B2}') && !is_decimal('\u{BD}'));
        // `str.isdigit`: decimal digits and Numeric_Type=Digit, never fractions.
        assert!(is_digits("12") && is_digits("\u{663}") && is_digits("\u{B2}"));
        assert!(!is_digits("\u{BD}") && !is_digits("\u{2160}") && !is_digits(""));
        // `str.isalnum`: letters and numbers, never combining marks or symbols.
        assert!(is_alnum('a') && is_alnum('\u{BD}') && is_alnum('\u{2160}'));
        assert!(!is_alnum('\u{345}') && !is_alnum('\u{93E}') && !is_alnum('_'));
    }

    #[test]
    fn path_names_follow_pathlib() {
        // PurePosixPath(x).name.
        for (token, name) in [
            ("/usr/bin/setsid", "setsid"),
            ("a/./.", "a"),
            ("/bin/../setsid", "setsid"),
            ("..", ".."),
            (".", ""),
            ("", ""),
            ("C:\\bin\\setsid", "C:\\bin\\setsid"),
        ] {
            assert_eq!(path_name_for(token, false), name, "posix {token:?}");
        }
        // PureWindowsPath(x).name.
        for (token, name) in [
            ("C:\\bin\\setsid", "setsid"),
            ("C:setsid", "setsid"),
            ("1:setsid", "setsid"),
            ("x:/a/setsid", "setsid"),
            ("C:", ""),
            ("C:\\", ""),
            ("\\\\server\\share", ""),
            ("\\\\server", ""),
            ("\\\\server\\share\\setsid", "setsid"),
            ("\\\\?\\C:\\setsid", "setsid"),
            ("//server/share/setsid", "setsid"),
            ("setsid\\", "setsid"),
            ("bin\\.\\setsid", "setsid"),
            ("bin\\..", ".."),
            ("/usr/bin/setsid", "setsid"),
            ("SetSid.EXE", "SetSid.EXE"),
        ] {
            assert_eq!(path_name_for(token, true), name, "windows {token:?}");
        }
    }
}
