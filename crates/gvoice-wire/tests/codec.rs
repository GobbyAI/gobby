use std::io::ErrorKind;

use gobby_voice_wire::{
    Command, Event, FailureClass, MAX_FRAME_BYTES, PROTOCOL_VERSION, WireError, read_command,
    read_event, write_command, write_event,
};

fn frame(tag: u8, data: &[u8]) -> Vec<u8> {
    let length = u32::try_from(1 + data.len()).unwrap();
    let mut bytes = length.to_be_bytes().to_vec();
    bytes.push(tag);
    bytes.extend_from_slice(data);
    bytes
}

#[tokio::test]
async fn commands_round_trip_and_match_wire() -> Result<(), WireError> {
    let mut bytes = Vec::new();
    write_command(&mut bytes, &Command::Cancel { id: 17 }).await?;
    assert_eq!(bytes, frame(1, br#"{"type":"cancel","id":17}"#));

    let commands = [
        Command::Speak {
            id: u64::MAX,
            text: "Time to go.".into(),
            reference_wav: "/fixture/reference.wav".into(),
            reference_text: "Synthetic voice reference.".into(),
        },
        Command::Cancel { id: u64::MAX },
        Command::Shutdown,
    ];
    bytes.clear();
    for command in &commands {
        write_command(&mut bytes, command).await?;
    }
    let mut reader = bytes.as_slice();
    for command in commands {
        assert_eq!(read_command(&mut reader).await?, Some(command));
    }
    assert_eq!(read_command(&mut reader).await?, None);
    Ok(())
}

#[tokio::test]
async fn engine_events_and_pcm_round_trip() -> Result<(), WireError> {
    let id: u64 = 0x0102_0304_0506_0708;
    let samples = vec![0x34, 0x12, 0xfe, 0xff];
    let mut raw_pcm = id.to_be_bytes().to_vec();
    raw_pcm.extend_from_slice(&samples);
    let mut encoded_pcm = Vec::new();
    write_event(
        &mut encoded_pcm,
        &Event::Pcm {
            id,
            samples: samples.clone(),
        },
    )
    .await?;
    assert_eq!(encoded_pcm, frame(2, &raw_pcm));

    let events = [
        Event::Ready {
            protocol: PROTOCOL_VERSION,
            sample_rate: 24000,
        },
        Event::Pcm { id, samples },
        Event::Done { id },
        Event::Failed {
            id,
            class: FailureClass::InvalidReference,
        },
        Event::Failed {
            id,
            class: FailureClass::Synthesis,
        },
        Event::Failed {
            id,
            class: FailureClass::Cancelled,
        },
    ];
    let mut bytes = Vec::new();
    for event in &events {
        write_event(&mut bytes, event).await?;
    }
    let mut reader = bytes.as_slice();
    for event in events {
        assert_eq!(read_event(&mut reader).await?, Some(event));
    }
    assert_eq!(read_event(&mut reader).await?, None);
    Ok(())
}

#[tokio::test]
async fn bounded_header_and_clean_eof() -> Result<(), WireError> {
    assert_eq!(read_event(&mut &[][..]).await?, None);
    let oversized = u32::try_from(MAX_FRAME_BYTES + 1).unwrap().to_be_bytes();
    let untouched = b"body must not be read";
    let bytes = [oversized.as_slice(), untouched].concat();
    let mut reader = bytes.as_slice();
    assert!(matches!(
        read_event(&mut reader).await,
        Err(WireError::FrameTooLarge)
    ));
    assert_eq!(reader, untouched);

    for mut truncated in [&[0, 0][..], &[0, 0, 0, 2, 1][..]] {
        assert!(matches!(
            read_command(&mut truncated).await,
            Err(WireError::Io(error)) if error.kind() == ErrorKind::UnexpectedEof
        ));
    }
    assert!(matches!(
        read_event(&mut &[0, 0, 0, 0][..]).await,
        Err(WireError::EmptyFrame)
    ));
    Ok(())
}

#[tokio::test]
async fn rejects_malformed_and_wrong_direction() {
    assert!(matches!(
        read_event(&mut frame(0xff, &[]).as_slice()).await,
        Err(WireError::UnknownTag)
    ));
    for payload in [&[0; 7][..], &[0; 9][..]] {
        assert!(matches!(
            read_event(&mut frame(2, payload).as_slice()).await,
            Err(WireError::InvalidPcm)
        ));
    }
    assert!(matches!(
        read_event(
            &mut frame(1, br#"{"type":"ready","protocol":2,"sample_rate":24000}"#).as_slice()
        )
        .await,
        Err(WireError::UnsupportedProtocol)
    ));
    for payload in [
        br#"{"type":"shutdown"}"#.as_slice(),
        br#"{"type":"failed","id":4,"class":"raw-private-details"}"#.as_slice(),
        b"not JSON".as_slice(),
    ] {
        let error = read_event(&mut frame(1, payload).as_slice())
            .await
            .unwrap_err();
        assert!(matches!(error, WireError::InvalidControl));
        assert_eq!(error.to_string(), "invalid voice control message");
    }
    assert!(matches!(
        read_command(&mut frame(1, br#"{"type":"done","id":4}"#).as_slice()).await,
        Err(WireError::InvalidControl)
    ));
    assert!(matches!(
        read_command(&mut frame(2, &[0; 10]).as_slice()).await,
        Err(WireError::InvalidControl)
    ));
}

#[tokio::test]
async fn refuses_bad_writes_before_output() {
    let mut bytes = Vec::new();
    assert!(matches!(
        write_event(
            &mut bytes,
            &Event::Pcm {
                id: 1,
                samples: vec![1]
            }
        )
        .await,
        Err(WireError::InvalidPcm)
    ));
    assert!(matches!(
        write_event(
            &mut bytes,
            &Event::Pcm {
                id: 1,
                samples: vec![0; MAX_FRAME_BYTES]
            }
        )
        .await,
        Err(WireError::FrameTooLarge)
    ));
    assert!(matches!(
        write_event(
            &mut bytes,
            &Event::Ready {
                protocol: 2,
                sample_rate: 24000
            }
        )
        .await,
        Err(WireError::UnsupportedProtocol)
    ));
    assert!(matches!(
        write_command(
            &mut bytes,
            &Command::Speak {
                id: 1,
                text: "x".repeat(MAX_FRAME_BYTES),
                reference_wav: "/fixture/reference.wav".into(),
                reference_text: String::new(),
            }
        )
        .await,
        Err(WireError::FrameTooLarge)
    ));
    assert!(bytes.is_empty());
}
