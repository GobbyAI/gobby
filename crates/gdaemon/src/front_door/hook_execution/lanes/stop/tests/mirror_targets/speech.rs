use super::*;
use crate::front_door::hook_execution::lanes::test_speech::EndlessSpeech;

/// The engine never finishes the reply, so the joined Stop job proves it does not wait.
#[test]
fn completed_stop_speaks_the_final_reply_without_waiting_for_it() -> anyhow::Result<()> {
    run(PLAIN, async |mut fixture| {
        let speech = EndlessSpeech::new();
        speech.listen(1, &SESSION.to_string()).await;
        fixture.handles.attached_speech = Some(Arc::clone(&speech.voice));
        let owner = LiveOwner::open(&fixture).await?;
        let mut mirror = MirrorFixture::new(fixture, Some(owner), false, None).await?;
        mirror.stop(TurnDisposition::Completed, false).await?;
        mirror.join_jobs().await?;
        assert_eq!(
            mirror.complete_frames(),
            1,
            "a listener's Stop must flush the turn"
        );
        speech.wait_spoken(1).await?;
        assert_eq!(speech.spoken(), [(SESSION.to_string(), ANSWER.to_owned())]);
        assert!(speech.ended().is_empty(), "the reply is still speaking");
        mirror.assert_worker_healthy();
        Ok(())
    })
}

#[test]
fn stop_without_a_listener_neither_flushes_nor_speaks() -> anyhow::Result<()> {
    run(PLAIN, async |mut fixture| {
        let speech = EndlessSpeech::new();
        fixture.handles.attached_speech = Some(Arc::clone(&speech.voice));
        let owner = LiveOwner::open(&fixture).await?;
        let mut mirror = MirrorFixture::new(fixture, Some(owner), false, None).await?;
        mirror.stop(TurnDisposition::Completed, false).await?;
        mirror.join_jobs().await?;
        assert_eq!(mirror.complete_frames(), 0);
        assert!(speech.spoken().is_empty());
        Ok(())
    })
}
