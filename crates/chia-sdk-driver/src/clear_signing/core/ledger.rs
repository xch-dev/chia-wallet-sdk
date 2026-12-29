//! Reconcile the compatibility view without inferring the funder of external
//! payments. An incoming assertion is a separate claim, never a signing input.
use crate::{AssetFlow, ClearSigningAsset, DriverError};

pub(in crate::clear_signing) fn check_flows(
    flows: &[AssetFlow],
    fee: u64,
) -> Result<(), DriverError> {
    let invalid = || DriverError::Custom("clear signing asset totals do not balance".into());
    for flow in flows {
        let fee = if flow.asset == ClearSigningAsset::Xch {
            u128::from(fee)
        } else {
            0
        };
        let available = flow
            .input_amount
            .checked_add(flow.issued_amount)
            .ok_or_else(invalid)?;
        let applied = flow
            .output_amount
            .checked_add(flow.melted_amount)
            .and_then(|v| v.checked_add(flow.paid_amount))
            .and_then(|v| v.checked_add(fee))
            .ok_or_else(invalid)?;
        // Other parties may supply the difference. They cannot explain away
        // any surplus from the wallet's own inputs.
        let external = applied.saturating_sub(available);
        let total = available.checked_add(external).ok_or_else(invalid)?;
        if applied.checked_add(flow.unaccounted_amount) != Some(total) {
            return Err(invalid());
        }
    }
    Ok(())
}
