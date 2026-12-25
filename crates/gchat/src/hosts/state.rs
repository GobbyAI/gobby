//! Provider clients retain a lookup, not a turn's authority.
use crate::turn_hooks::{ToolRefusal, TurnHooks};

#[derive(Clone)]
pub struct Callbacks;

impl Callbacks {
    pub fn hooks(&self, _request_id: &str) -> Result<TurnHooks, ToolRefusal> {
        Err(ToolRefusal::Stopped)
    }
}
