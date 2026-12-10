use super::{GenerationError, finish};

#[test]
fn blank_result_is_refused() {
    let stream = br#"{"type":"result","result":"  \n\t"}"#;
    assert!(matches!(
        finish(stream),
        Err(GenerationError::Failed(message)) if message == "Claude returned blank content"
    ));
}

#[test]
fn nonblank_result_is_returned() {
    let stream = br#"{"type":"result","result":" ordinary text "}"#;
    let result = finish(stream).expect("nonblank result succeeds");
    assert_eq!(result.text, " ordinary text ");
}
