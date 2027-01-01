use std::net::SocketAddr;

use axum::http::HeaderMap;
use gobby_terminals::write_api::Fence;

use super::NativeWs;

impl NativeWs {
    pub(crate) fn worker_fence(&self, headers: &HeaderMap, peer: SocketAddr) -> Option<Fence> {
        let presented = self.prove(headers, peer)?;
        let slot = self.inner.token.as_ref()?;
        let token = slot.admit(Some(&presented)).ok()?;
        Some(Fence::new(slot.clone(), token))
    }
}
