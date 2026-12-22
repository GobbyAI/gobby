//! The handoff continuation lane. Its parts are bound where their hooks run: the session-start
//! lane schedules a compact restart's continuation (S16), the compaction lane continues a Grok
//! handoff after its compact (M12), and the worker handoff lane hops every staged handoff into
//! Python (T17, A22, M8, A27). Native pane delivery of a staged handoff (Owner::bind and the
//! continuation ladder) binds with TERM-HOST at CP-WAVE5-CUT; until then Python delivers
//! through the D75 handoff_delivery op.

use super::LaneHandles;

pub(super) fn bind(_handles: &LaneHandles) {}
