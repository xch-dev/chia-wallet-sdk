use std::collections::HashSet;

use chia_protocol::Bytes32;
use chia_puzzle_types::Memos;
use chia_sdk_types::Condition;
use clvm_traits::FromClvm;

use super::Links;
use crate::{
    DriverError, OptionBacking, OptionContract, OptionUnderlying, ParsedAsset, Reveals,
    SpendContext, TransferType, WalletTransaction,
};

impl Links {
    // The signed launcher output hints the creator. Neither the hint nor
    // the launcher's metadata alone proves what the option actually locks.
    pub(super) fn verify_option_launch(
        &self,
        ctx: &mut SpendContext,
        reveals: &mut Reveals,
        tx: &WalletTransaction,
        destinations: &HashSet<Bytes32>,
        removals: &HashSet<Bytes32>,
        option: &OptionContract,
    ) -> Result<OptionBacking, DriverError> {
        let invalid = || {
            DriverError::Custom(
                "cannot verify option launch funding, creator, lock or change".into(),
            )
        };
        let id = option.info.launcher_id;
        let solution = reveals
            .coin_spend(id)
            .ok_or_else(|| DriverError::Custom(format!("missing option launcher {id:?}")))?
            .solution;
        reveals.budget_mut().charge_tree(ctx, solution)?;
        let metadata = OptionContract::parse_metadata(ctx, solution)?;
        let encoded = ctx.alloc(&metadata)?;
        let launcher = self.launcher(ctx, reveals, option.coin, id, option.proof, encoded)?;
        let mut creator = None;
        let mut lock = None;
        // The CAT ring creates its own coin announcements. Only the
        // XCH launcher parent can supply the delegated launcher assertion.
        if removals.len() != tx.committed_spends.len() + 1
            || self
                .announcements
                .iter()
                .filter(|(parent, _)| *parent == launcher.parent_coin_info)
                .count()
                != 1
        {
            return Err(invalid());
        }
        for spend in &tx.committed_spends {
            let coin = spend.asset.coin();
            let funding_p2 = match &spend.asset {
                ParsedAsset::Option(eve) if eve == option => {
                    let [child] = spend.children.as_slice() else {
                        return Err(invalid());
                    };
                    if !destinations.contains(&child.memos.p2_puzzle_hash)
                        || child.transfer_type != TransferType::Sent
                    {
                        return Err(invalid());
                    }
                    continue;
                }
                ParsedAsset::Xch(_) => coin.puzzle_hash,
                ParsedAsset::Cat(cat)
                    if cat.info.hidden_puzzle_hash.is_none() && cat.lineage_proof.is_some() =>
                {
                    cat.info.p2_puzzle_hash
                }
                _ => return Err(invalid()),
            };
            if !destinations.contains(&funding_p2) {
                return Err(invalid());
            }
            for condition in &self.delegated[&coin.coin_id()] {
                match condition {
                    Condition::CreateCoin(c)
                        if matches!(spend.asset, ParsedAsset::Xch(_))
                            && coin.coin_id() == launcher.parent_coin_info
                            && c.amount == launcher.amount
                            && c.puzzle_hash == launcher.puzzle_hash =>
                    {
                        let Memos::Some(memos) = c.memos else {
                            return Err(invalid());
                        };
                        let [hint] = <[Bytes32; 1]>::from_clvm(&**ctx, memos)?;
                        if !destinations.contains(&hint) || creator.replace(hint).is_some() {
                            return Err(invalid());
                        }
                    }
                    Condition::AssertCoinAnnouncement(_)
                        if coin.coin_id() == launcher.parent_coin_info => {}
                    Condition::AssertBeforeSecondsAbsolute(_)
                    | Condition::CreateCoin(_)
                    | Condition::AssertConcurrentSpend(_)
                    | Condition::Remark(_)
                    | Condition::ReserveFee(_) => {}
                    _ => return Err(invalid()),
                }
            }
            for child in &spend.children {
                let output = child.asset.coin();
                if child.transfer_type != TransferType::Sent
                    || child.memos.clawback.is_some()
                    || child.memos.fixed_conditions.is_some()
                {
                    return Err(invalid());
                }
                if output == launcher {
                    if !matches!(child.asset, ParsedAsset::Xch(_))
                        || funding_p2 != option.info.p2_puzzle_hash
                    {
                        return Err(invalid());
                    }
                } else if output.coin_id() == option.info.underlying_coin_id {
                    let asset_id = match &child.asset {
                        ParsedAsset::Xch(_) => None,
                        ParsedAsset::Cat(cat) if cat.info.hidden_puzzle_hash.is_none() => {
                            Some(cat.info.asset_id)
                        }
                        _ => return Err(invalid()),
                    };
                    if lock.replace((output, asset_id)).is_some() {
                        return Err(invalid());
                    }
                } else if !destinations.contains(&child.memos.p2_puzzle_hash)
                    || removals.contains(&output.coin_id())
                {
                    return Err(invalid());
                }
            }
        }
        let (coin, asset_id) = lock.ok_or_else(invalid)?;
        let terms = OptionUnderlying::new(
            id,
            creator.ok_or_else(invalid)?,
            metadata.expiration_seconds,
            coin.amount,
            metadata.strike_type,
        );
        Ok(OptionBacking {
            terms,
            coin,
            asset_id,
            hidden_puzzle_hash: None,
            minted: true,
        })
    }
}
