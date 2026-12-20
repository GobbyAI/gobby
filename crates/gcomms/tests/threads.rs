//! Thread map vectors. `fixtures/threads.json` holds series of calls with what Python's
//! `ThreadManager` (`src/gobby/communications/threads.py`) returned.

use gobby_comms::threads::ThreadMap;
use serde::Deserialize;
use uuid::Uuid;

#[derive(Deserialize)]
struct Case {
    name: String,
    size: usize,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Step {
    Track {
        track: Uuid,
        session: String,
        thread: String,
    },
    Get {
        get: Uuid,
        session: String,
        thread: Option<String>,
    },
}

#[test]
fn threads_are_kept_as_in_python() {
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("fixtures/threads.json")).expect("fixture");
    assert_eq!(cases.len(), 5);
    for case in cases {
        let mut threads = ThreadMap::new(case.size);
        for (index, step) in case.steps.into_iter().enumerate() {
            match step {
                Step::Track {
                    track,
                    session,
                    thread,
                } => threads.track(track, &session, &thread),
                Step::Get {
                    get,
                    session,
                    thread,
                } => assert_eq!(
                    threads.get(get, &session),
                    thread.as_deref(),
                    "{}, step {index}",
                    case.name
                ),
            }
        }
    }
}
