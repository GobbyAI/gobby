//! The interim closure-policy evaluator (D41): native closes, ancestor auto-closes and
//! landings ask Python's `evaluate_closure_policy` through one dormant worker op.

#[cfg(test)]
mod tests;
