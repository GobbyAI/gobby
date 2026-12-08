//! In-process tool dispatch: one native family calling another family's tool inside the
//! daemon, under the authority the gateway verified for the invocation it serves.
//!
//! The authority travels as a [`DispatchAuthority`], an opaque carrier only the gateway
//! can fill. A family passes on the carrier it received in its `ToolContext` and never
//! builds one: an empty carrier, or one holding anything but the gateway's receipt, is
//! refused before any backend is contacted.

use serde_json::{Map, Value};

pub use crate::mcp::DispatchAuthority;
use crate::route_family::BoxFut;

/// Why an in-process call returned no tool result.
#[derive(Clone, Debug, PartialEq)]
pub enum InProcessDispatchError {
    /// The carrier holds no live receipt: it is empty, holds something else, or the
    /// invocation it was minted for has ended. Nothing was dispatched.
    Unauthorized,
    /// The caller class cannot dispatch in process. Nothing was minted or dispatched.
    Refused {
        /// The HTTP status the gateway answers this refusal with.
        status: u16,
        /// The refusal code.
        code: &'static str,
    },
    /// The dispatcher or its backend is not available: before the daemon bound it, after
    /// it dropped, or the backend could not be reached before the call was sent.
    SeamUnavailable,
    /// A call with no effect got no answer in time.
    Timeout,
    /// The call may have run and its answer was lost. It is never retried.
    DispatchUnknown,
    /// The native target refused the arguments before its handler ran, with the
    /// refusal it renders.
    ArgumentsRefused(Value),
    /// The proxied target refused with this status and body.
    Status {
        /// The HTTP status.
        status: u16,
        /// The refusal body.
        body: Value,
    },
    /// The call or its answer exceeds its bound.
    TooLarge,
    /// The answer did not decode.
    Decode,
    /// The credential behind the receipt has no form the proxied backend verifies.
    NoOutboundForm,
}

/// A daemon dispatcher a native family calls another family's tool through.
pub trait InProcessDispatch: Send + Sync {
    /// Calls `server`'s `tool` with `args` under `authority`, the carrier the calling
    /// family received. Returns the tool's whole result. The dispatcher selects the
    /// tool's backend once and never retries or switches backend.
    fn call<'a>(
        &'a self,
        server: &'a str,
        tool: &'a str,
        args: Map<String, Value>,
        authority: &'a DispatchAuthority,
    ) -> BoxFut<'a, Result<Value, InProcessDispatchError>>;
}
