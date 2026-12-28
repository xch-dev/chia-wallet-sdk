mod catalog;
mod delegated_state;
mod reward_distributor;
mod xchandles;

pub use catalog::*;
pub use delegated_state::*;
pub use reward_distributor::*;
pub use xchandles::*;

use crate::DriverError;

/// Adds two values, failing with [`DriverError::ArithmeticOverflow`] instead of wrapping.
fn checked_add(a: u64, b: u64) -> Result<u64, DriverError> {
    a.checked_add(b).ok_or(DriverError::ArithmeticOverflow)
}
