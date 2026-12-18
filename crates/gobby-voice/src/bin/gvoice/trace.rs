use std::fs::File;
use std::io::Write;
use std::path::Path;

use anyhow::Result;
use serde::Serialize;

use crate::files::private_output;

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum TraceEvent {
    Frame { step: usize },
    Pcm { first_sample: usize, samples: usize },
    AwaitReader { step: usize },
    Backpressure,
    CancelledDuringBackpressure,
    Done { samples: usize },
}

pub(crate) struct Trace(Option<File>);

impl Trace {
    pub(crate) fn open(path: Option<&Path>) -> Result<Self> {
        Ok(Self(path.map(private_output).transpose()?))
    }

    pub(crate) fn record(&mut self, id: u64, event: TraceEvent) -> Result<()> {
        if let Some(file) = &mut self.0 {
            #[derive(Serialize)]
            struct Row {
                id: u64,
                #[serde(flatten)]
                event: TraceEvent,
            }
            let mut line = serde_json::to_vec(&Row { id, event })?;
            line.push(b'\n');
            file.write_all(&line)?;
        }
        Ok(())
    }
}
