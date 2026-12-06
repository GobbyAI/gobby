//! Checkout observations used during command normalization.

mod checkout;
mod latch;
pub mod memory;

pub use checkout::{
    CheckoutFacts, CheckoutReads, LocalCheckout, LocalProof, NodeCheckoutBackend, NodeGitResult,
    NodeReadError, NodeReply, NodeRequest, PathFact, PathKind,
};
pub use latch::{CheckoutReadCode, CheckoutReadError, CheckoutReadUnavailable};

#[cfg(test)]
#[path = "seams/checkout_tests.rs"]
mod checkout_tests;
