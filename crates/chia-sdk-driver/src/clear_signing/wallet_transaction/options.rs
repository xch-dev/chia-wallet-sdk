//! Bind option terms to the committed outer puzzles. This cannot establish
//! liveness. The option may expire, or the issuer of a revocable CAT may
//! remove the underlying independently of the option holder.
use std::collections::{HashMap, HashSet};

use chia_protocol::{Bytes32, Coin};
use clvm_utils::ToTreeHash;

use super::{WalletTransaction, launch};
use crate::{
    CatInfo, ClearSigningAsset, DriverError, OptionInfo, OptionType, OptionUnderlying, ParsedAsset,
    Reveals, TransferType,
};

/// Terms checked against a signed option or an asserted option payment.
/// Always check the current chain state and disclose any revocation terms.
/// If the signed expiration time is missing or later than the option expiry,
/// delivery may occur after the creator can reclaim the underlying.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OptionBacking {
    /// Launcher, creator, expiration time, locked amount and strike.
    pub terms: OptionUnderlying,
    /// Exact coin committed by the option. Its continued availability is not guaranteed.
    pub coin: Coin,
    /// Underlying CAT id, or none for XCH.
    pub asset_id: Option<Bytes32>,
    /// Revocable underlying CATs can be taken back even before expiration.
    pub hidden_puzzle_hash: Option<Bytes32>,
    /// True only for a verified launch in this transaction.
    pub minted: bool,
}

impl OptionBacking {
    fn check(self, info: OptionInfo, spent: &HashSet<Bytes32>) -> Result<(), DriverError> {
        let lock = self.terms.tree_hash().into();
        let expected = self.asset_id.map_or(lock, |id| {
            CatInfo::new(id, self.hidden_puzzle_hash, lock)
                .puzzle_hash()
                .into()
        });
        let strike = self.terms.strike_type;
        let invalid = |reason: &str| {
            DriverError::Custom(format!("{reason} for option {:?}", info.launcher_id))
        };
        match strike {
            OptionType::Nft { .. } => return Err(invalid("unsupported NFT strike")),
            // A hidden path can announce settlement without paying the creator.
            OptionType::RevocableCat { .. } if self.minted => {
                return Err(invalid(
                    "cannot guarantee payment of a revocable CAT strike at launch",
                ));
            }
            OptionType::Cat { asset_id, .. } | OptionType::RevocableCat { asset_id, .. }
                if asset_id == Bytes32::default() =>
            {
                return Err(invalid("invalid strike CAT id"));
            }
            _ => {}
        }
        if strike.amount() == 0 || self.terms.amount == 0 || self.terms.seconds == 0 {
            return Err(invalid("zero strike, underlying amount or expiry"));
        }
        if self.asset_id == Some(Bytes32::default())
            || (self.asset_id.is_none() && self.hidden_puzzle_hash.is_some())
            || self.coin.puzzle_hash != expected
            || !info.is_backed_by(&self.terms, self.coin, lock)
        {
            return Err(invalid(
                "underlying coin or terms do not match the commitment",
            ));
        }
        if spent.contains(&self.coin.coin_id()) {
            return Err(invalid("spent option backing"));
        }
        Ok(())
    }
}

impl WalletTransaction {
    pub(super) fn check_options(
        &mut self,
        reveals: &Reveals,
        spent: &HashSet<Bytes32>,
        destinations: &HashSet<Bytes32>,
    ) -> Result<(), DriverError> {
        let mut seen = HashSet::new();
        let mut offered = HashMap::new();
        let invalid =
            || DriverError::Custom("ambiguous option input, payment or destination".into());
        for spend in &self.committed_spends {
            let ParsedAsset::Option(option) = spend.asset else {
                continue;
            };
            let [child] = spend.children.as_slice() else {
                return Err(invalid());
            };
            if !seen.insert(option.info.launcher_id)
                || !destinations.contains(&option.info.p2_puzzle_hash)
                || !matches!(
                    child.transfer_type,
                    TransferType::Sent | TransferType::Offered
                )
                || child.memos.clawback.is_some()
                || child.memos.fixed_conditions.is_some()
            {
                return Err(invalid());
            }
            if child.transfer_type == TransferType::Offered {
                offered.insert(
                    option.info.launcher_id,
                    super::asset_from_parsed(&child.asset),
                );
            }
            if launch::is_eve(&spend.asset) {
                let [backing] = self.option_backings.as_slice() else {
                    return Err(invalid());
                };
                if !backing.minted {
                    return Err(invalid());
                }
                backing.check(option.info, spent)?;
            } else {
                self.option_backings
                    .push(existing(reveals, option.info, spent)?);
            }
        }
        for payment in &self.asserted_payments {
            let ClearSigningAsset::Option {
                launcher_id,
                underlying_coin_id,
                underlying_delegated_puzzle_hash,
            } = payment.asset
            else {
                continue;
            };
            let [output] = payment.notarized_payment.payments.as_slice() else {
                return Err(DriverError::Custom(
                    "option settlement requires exactly one payment".into(),
                ));
            };
            if output.amount != 1 {
                return Err(DriverError::Custom(
                    "option payment must be one mojo".into(),
                ));
            }
            // A seller taking a bid can assert delivery of their own offered
            // singleton. Its lock was already checked on the signed spend.
            if !seen.insert(launcher_id) {
                if offered.remove(&launcher_id) == Some(payment.asset) {
                    continue;
                }
                return Err(DriverError::Custom(
                    "duplicate or conflicting option settlement".into(),
                ));
            }
            let info = OptionInfo::new(
                launcher_id,
                underlying_coin_id,
                underlying_delegated_puzzle_hash,
                output.puzzle_hash,
            );
            self.option_backings.push(existing(reveals, info, spent)?);
        }
        if let Some(start) = self.earliest_time {
            for backing in &self.option_backings {
                if start >= backing.terms.seconds {
                    return Err(DriverError::Custom(format!(
                        "option {:?} expires before the signed trade can settle",
                        backing.terms.launcher_id
                    )));
                }
            }
        }
        Ok(())
    }
}

fn existing(
    reveals: &Reveals,
    info: OptionInfo,
    spent: &HashSet<Bytes32>,
) -> Result<OptionBacking, DriverError> {
    let backing = *reveals
        .option_backings
        .get(&info.launcher_id)
        .ok_or_else(|| {
            DriverError::Custom(format!(
                "missing underlying coin and terms for option {:?}",
                info.launcher_id
            ))
        })?;
    backing.check(info, spent)?;
    Ok(backing)
}
