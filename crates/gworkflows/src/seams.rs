//! Checkout observations used during command normalization.

pub mod admission;
mod checkout;
mod latch;
mod local_checkout;
pub mod memory;
mod source;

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
pub use local_checkout::changes::{local_changed_paths, local_conflicted_paths};
pub use source::{CheckoutSourceError, MAX_SOURCE_BYTES, read_checkout_source};

#[cfg(test)]
#[path = "seams/admission_tests.rs"]
mod admission_tests;

#[cfg(test)]
#[path = "seams/checkout_tests.rs"]
mod checkout_tests;

#[cfg(test)]
#[path = "seams/tool_path_tests.rs"]
mod tool_path_tests;
