fn diagnostic_excerpt(_text: &str, _credentials: &[&str], _limit: usize, _tail: bool) -> String {
    String::new()
}

#[test]
fn diagnostic_excerpt_lengths_stay_bounded_after_redaction() {
    let credential = "synthetic-prefix".repeat(6) + "synthetic-suffix";
    for limit in [80, 200, 300] {
        let visible = "é".repeat(limit - "[REDACTED]".len());
        let trim_head = "h".repeat(limit);
        let trim_tail = "t".repeat(limit);
        let head = format!("{visible}{credential}{trim_tail}");
        let tail = format!("{trim_head}{credential}{visible}");
        assert_eq!(
            diagnostic_excerpt(&head, &[&credential], limit, false),
            format!("{visible}[REDACTED]"),
        );
        assert_eq!(
            diagnostic_excerpt(&tail, &[&credential], limit, true),
            format!("[REDACTED]{visible}"),
        );
    }
}
