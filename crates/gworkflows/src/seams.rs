//! Checkout observations used during command normalization.

mod checkout;
mod latch;
mod local_checkout;
pub mod memory;

pub use checkout::{
    CheckoutFacts, CheckoutReads, LocalProof, NodeCheckoutBackend, NodeGitResult, NodeReadError,
    NodeReply, NodeRequest, PathFact, PathKind,
};
pub use latch::{CheckoutReadCode, CheckoutReadError, CheckoutReadUnavailable};
#[cfg(any(test, feature = "test-support"))]
pub use local_checkout::ApplyReads;
pub use local_checkout::LocalCheckout;
#[cfg(test)]
pub(crate) use local_checkout::TestProofs;

#[cfg(test)]
#[path = "seams/checkout_tests.rs"]
mod checkout_tests;

#[cfg(test)]
#[path = "seams/tool_path_tests.rs"]
mod tool_path_tests;
