//! The gcode commands a tool-chat principal may run: reads only, and of `graph` only `view`.

use gobby_core::grant::PrincipalKind;

#[test]
fn tool_chat_admits_reads_only() {
    for words in [
        &["grep"][..],
        &["symbol-at"],
        &["search-symbol"],
        &["graph", "view"],
    ] {
        assert!(PrincipalKind::admits_tool_chat_gcode(words), "{words:?}");
    }
    for words in [
        &["index"][..],
        &["repair"],
        &["graph"],
        &["graph", "rebuild"],
        &["graph", "clear"],
        &[],
    ] {
        assert!(!PrincipalKind::admits_tool_chat_gcode(words), "{words:?}");
    }
}
