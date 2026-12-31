//! Reconcile the compatibility view without inferring the funder of external
//! payments. An incoming assertion is a separate claim, never a signing input.
use std::collections::HashSet;

use chia_protocol::Bytes32;

use crate::{AssetFlow, ClearSigningAsset, DriverError};

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq)]
pub(in crate::clear_signing) enum FlowKey {
    Xch,
    Cat(Bytes32, Option<Bytes32>),
    Nft(Bytes32),
    Did(Bytes32),
    Option(Bytes32, Bytes32, Bytes32),
}

pub(in crate::clear_signing) fn asset_flow_key(asset: ClearSigningAsset) -> FlowKey {
    match asset {
        ClearSigningAsset::Xch => FlowKey::Xch,
        ClearSigningAsset::Cat {
            asset_id,
            hidden_puzzle_hash,
        } => FlowKey::Cat(asset_id, hidden_puzzle_hash),
        ClearSigningAsset::Did { launcher_id } => FlowKey::Did(launcher_id),
        ClearSigningAsset::Option {
            launcher_id,
            underlying_coin_id,
            underlying_delegated_puzzle_hash,
        } => FlowKey::Option(
            launcher_id,
            underlying_coin_id,
            underlying_delegated_puzzle_hash,
        ),
        ClearSigningAsset::Nft { launcher_id, .. } => FlowKey::Nft(launcher_id),
    }
}

#[cfg(any(feature = "clear-signing-core", test))]
pub(in crate::clear_signing) fn check_flows(
    flows: &[AssetFlow],
    fee: u64,
) -> Result<(), DriverError> {
    check_flows_with_mints(flows, fee, HashSet::new())
}

pub(in crate::clear_signing) fn check_flows_with_mints(
    flows: &[AssetFlow],
    fee: u64,
    mut minted: HashSet<Bytes32>,
) -> Result<(), DriverError> {
    let invalid = || DriverError::Custom("clear signing asset totals do not balance".into());
    let mut seen = HashSet::new();
    let mut converted = 0_u128;
    let mut cat_melted = 0_u128;
    let mut xch_issued = 0;
    let mut xch_melted = 0;
    for flow in flows {
        let key = asset_flow_key(flow.asset);
        if !seen.insert(key) {
            return Err(invalid());
        }
        match key {
            FlowKey::Xch => {
                xch_issued = flow.issued_amount;
                xch_melted = flow.melted_amount;
            }
            FlowKey::Cat(..) => {
                converted = converted
                    .checked_add(flow.issued_amount)
                    .ok_or_else(invalid)?;
                cat_melted = cat_melted
                    .checked_add(flow.melted_amount)
                    .ok_or_else(invalid)?;
            }
            FlowKey::Did(_) | FlowKey::Option(..) => {
                if flow.melted_amount != 0 {
                    return Err(invalid());
                }
                converted = converted
                    .checked_add(flow.issued_amount)
                    .ok_or_else(invalid)?;
            }
            FlowKey::Nft(id) => {
                let issued = u128::from(minted.remove(&id));
                if flow.issued_amount != issued || flow.melted_amount != 0 {
                    return Err(invalid());
                }
                converted = converted.checked_add(issued).ok_or_else(invalid)?;
            }
        }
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
    // Check both sides of each conversion independently of per-asset
    // surpluses. XCH may also fund NFT launches. External payments never
    // explain an unmatched conversion.
    if !minted.is_empty() || cat_melted != xch_issued || converted > xch_melted {
        return Err(invalid());
    }
    Ok(())
}
