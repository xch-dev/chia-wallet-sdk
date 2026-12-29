// This lint does not have a span, so it's unclear what is causing it
// For context, see https://github.com/rust-lang/rust-clippy/issues/13774
#![allow(clippy::large_stack_arrays)]
#![doc = include_str!("../docs.md")]
#![cfg_attr(not(test), warn(missing_docs))]
#![cfg_attr(test, allow(clippy::disallowed_methods))]

pub mod action_system;
mod actions;
mod clear_signing;
mod cost_budget;
mod driver_error;
mod hashed_ptr;
mod internal_custody;
mod layer;
mod layers;
mod offers;
mod primitives;
mod puzzle;
mod spend;
mod spend_bundle_cost;
mod spend_context;
mod spend_with_conditions;

pub use action_system::*;
pub use actions::*;
pub use clear_signing::*;
pub use cost_budget::run_conditions;
pub(crate) use cost_budget::{CostBudget, PUZZLE_HASH_COST, STEP_COST};
#[cfg(feature = "action-layer")]
pub(crate) use cost_budget::{is_over_budget, ok_within_budget};
pub use driver_error::*;
pub use hashed_ptr::*;
pub use internal_custody::*;
pub use layer::*;
pub use layers::*;
pub use offers::*;
pub use primitives::*;
pub use puzzle::*;
pub use spend::*;
pub use spend_bundle_cost::*;
pub use spend_context::*;
pub use spend_with_conditions::*;

#[cfg(test)]
mod test_wallet;

#[cfg(test)]
pub use test_wallet::*;
