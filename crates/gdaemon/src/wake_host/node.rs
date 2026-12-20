//! Node composer reports for terminals on other machines.
//!
//! Named limit: no native store of node-reported panes exists. Python keeps one in memory
//! (`hub/remote_pane.py`), and map-v2 chunk NODEHUB moves it into the hub. Until then every
//! node terminal reads Unknown, which is Python's answer for a missing report. The dispatcher
//! withholds a node terminal on every answer, so no node pane takes input either way.

use gobby_agents::host::NodeComposer;

pub(super) fn composer(_terminal_id: &str, _machine_id: &str) -> NodeComposer {
    NodeComposer::Unknown
}
