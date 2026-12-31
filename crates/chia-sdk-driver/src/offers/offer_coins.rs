use std::collections::HashSet;

use chia_protocol::{Bytes32, Coin};
use chia_puzzle_types::{
    Memos,
    offer::{NotarizedPayment, SettlementPaymentsSolution},
};
use chia_puzzles::SETTLEMENT_PAYMENT_HASH;
use chia_sdk_types::conditions::TradePrice;
use clvm_traits::FromClvm;
use clvmr::{Allocator, NodePtr};
use indexmap::{IndexMap, map::Entry};

use crate::{
    AddAsset, AssetInfo, Cat, CatAssetInfo, CostBudget, DriverError, Layer, MetadataSingleton,
    MetadataSingletonAssetInfo, Nft, NftAssetInfo, OLD_SETTLEMENT_PAYMENT_HASH, OfferAmounts,
    OptionAssetInfo, OptionContract, Outputs, Puzzle, RequestedPayments, SettlementLayer, Spends,
};

/// The coins offered by the maker of an offer.
///
/// These are the settlement coins created by the maker's spends (coins with the settlement
/// payments puzzle as their p2 puzzle), which the taker can spend to receive the offered assets.
/// They can be added to [`Spends`] to take the offer.
#[derive(Debug, Default, Clone)]
pub struct OfferCoins {
    /// The offered XCH settlement coins.
    pub xch: Vec<Coin>,
    /// The offered CAT settlement coins, keyed by asset id.
    pub cats: IndexMap<Bytes32, Vec<Cat>>,
    /// The offered NFTs, keyed by launcher id.
    pub nfts: IndexMap<Bytes32, Nft>,
    /// The offered option contracts, keyed by launcher id.
    pub options: IndexMap<Bytes32, OptionContract>,
    /// The offered metadata singletons (such as NFT0 NFTs and data layer stores), keyed by launcher
    /// id.
    pub metadata_singletons: IndexMap<Bytes32, MetadataSingleton>,
    /// The fee paid by the maker's spends. When parsed from spends, this is the total of their
    /// `RESERVE_FEE` conditions.
    pub fee: u64,
    /// The trade prices each offered NFT revealed when it was spent into settlement.
    pub nft_trade_prices: IndexMap<Bytes32, Vec<TradePrice>>,
    /// Royalties paid up front for requested NFTs, in the only form an NFT's royalty assertion
    /// accepts.
    pub prepaid_royalties: RequestedPayments,
}

impl OfferCoins {
    /// Creates an empty [`OfferCoins`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Collects the settlement coins from the [`Outputs`] of the maker's spends, along with the fee.
    ///
    /// The outputs don't include the spends, so [`nft_trade_prices`](Self::nft_trade_prices) and
    /// [`prepaid_royalties`](Self::prepaid_royalties) are left empty.
    pub fn from_outputs(outputs: &Outputs) -> Self {
        let mut coins = Self::default();

        for coin in &outputs.xch {
            if coin.puzzle_hash == SETTLEMENT_PAYMENT_HASH.into() {
                coins.xch.push(*coin);
            }
        }

        for cats in outputs.cats.values() {
            for cat in cats {
                if cat.info.p2_puzzle_hash == SETTLEMENT_PAYMENT_HASH.into() {
                    coins
                        .cats
                        .entry(cat.info.asset_id)
                        .or_insert_with(Vec::new)
                        .push(*cat);
                }
            }
        }

        for nft in outputs.nfts.values() {
            if nft.info.p2_puzzle_hash == SETTLEMENT_PAYMENT_HASH.into() {
                coins.nfts.insert(nft.info.launcher_id, *nft);
            }
        }

        for option in outputs.options.values() {
            if option.info.p2_puzzle_hash == SETTLEMENT_PAYMENT_HASH.into() {
                coins.options.insert(option.info.launcher_id, *option);
            }
        }

        for singleton in outputs.metadata_singletons.values() {
            if singleton.info.p2_puzzle_hash == SETTLEMENT_PAYMENT_HASH.into() {
                coins
                    .metadata_singletons
                    .insert(singleton.info.launcher_id, *singleton);
            }
        }

        coins.fee = outputs.fee;

        coins
    }

    /// The total amounts of the offered XCH and CATs.
    pub fn amounts(&self) -> OfferAmounts {
        OfferAmounts {
            xch: self.xch.iter().map(|c| u128::from(c.amount)).sum(),
            cats: self
                .cats
                .iter()
                .map(|(&asset_id, cats)| {
                    (
                        asset_id,
                        cats.iter().map(|c| u128::from(c.coin.amount)).sum(),
                    )
                })
                .collect(),
        }
    }

    /// Returns every offered coin, of any asset.
    pub fn flatten(&self) -> Vec<Coin> {
        let mut coins = self.xch.clone();

        for cats in self.cats.values() {
            for cat in cats {
                coins.push(cat.coin);
            }
        }

        for nft in self.nfts.values() {
            coins.push(nft.coin);
        }

        for option in self.options.values() {
            coins.push(option.coin);
        }

        for singleton in self.metadata_singletons.values() {
            coins.push(singleton.coin);
        }

        coins
    }

    /// Adds the coins, fee, NFT trade prices, and prepaid royalties from another [`OfferCoins`], for
    /// example when combining offers.
    ///
    /// Returns [`DriverError::ConflictingOfferInputs`] if a coin or singleton is in both,
    /// [`DriverError::IncompatibleAssetInfo`] if revocable and non-revocable CATs with the same
    /// asset id are combined, or [`DriverError::FeeOverflow`] if the total fee overflows.
    pub fn extend(&mut self, other: Self) -> Result<(), DriverError> {
        let mut coin_ids: HashSet<Bytes32> = self.xch.iter().map(Coin::coin_id).collect();

        for coin in other.xch {
            if !coin_ids.insert(coin.coin_id()) {
                return Err(DriverError::ConflictingOfferInputs);
            }

            self.xch.push(coin);
        }

        for (asset_id, cats) in other.cats {
            let existing = self.cats.entry(asset_id).or_default();

            // Revocable and non-revocable CATs with the same asset id are different assets, but
            // offered amounts are keyed by asset id alone.
            let hidden_puzzle_hashes: HashSet<Option<Bytes32>> = existing
                .iter()
                .chain(&cats)
                .map(|cat| cat.info.hidden_puzzle_hash)
                .collect();

            if hidden_puzzle_hashes.len() > 1 {
                return Err(DriverError::IncompatibleAssetInfo);
            }

            let mut coin_ids: HashSet<Bytes32> =
                existing.iter().map(|cat| cat.coin.coin_id()).collect();

            for cat in cats {
                if !coin_ids.insert(cat.coin.coin_id()) {
                    return Err(DriverError::ConflictingOfferInputs);
                }

                existing.push(cat);
            }
        }

        for (launcher_id, nft) in other.nfts {
            if self.nfts.insert(launcher_id, nft).is_some() {
                return Err(DriverError::ConflictingOfferInputs);
            }
        }

        self.nft_trade_prices.extend(other.nft_trade_prices);
        self.prepaid_royalties.extend(other.prepaid_royalties);

        for (launcher_id, option) in other.options {
            if self.options.insert(launcher_id, option).is_some() {
                return Err(DriverError::ConflictingOfferInputs);
            }
        }

        for (launcher_id, singleton) in other.metadata_singletons {
            if self
                .metadata_singletons
                .insert(launcher_id, singleton)
                .is_some()
            {
                return Err(DriverError::ConflictingOfferInputs);
            }
        }

        self.fee = self
            .fee
            .checked_add(other.fee)
            .ok_or(DriverError::FeeOverflow)?;

        Ok(())
    }

    /// Adds the settlement coins that the spend creates, which aren't spent in the same bundle.
    ///
    /// The asset info of the CATs, NFTs, option contracts, and metadata singletons that are
    /// created is added to the [`AssetInfo`], and the `RESERVE_FEE` conditions are added to the
    /// fee. The trade prices that an offered NFT reveals are added to
    /// [`nft_trade_prices`](Self::nft_trade_prices), and if the spend is of an XCH or CAT
    /// settlement coin, the notarized payments in its solution that look like royalties (a single
    /// payment, hinted to its own puzzle hash) are added to
    /// [`prepaid_royalties`](Self::prepaid_royalties).
    ///
    /// Fails with [`DriverError::OldSettlementPayment`] if the spend creates a coin with the old
    /// settlement payments puzzle, since the offer would be insecure. Returns
    /// [`DriverError::ConflictingOfferInputs`] for a second unspent settlement NFT or option
    /// with the same launcher id and matching asset info.
    pub fn parse(
        &mut self,
        allocator: &mut Allocator,
        asset_info: &mut AssetInfo,
        spent_coin_ids: &HashSet<Bytes32>,
        parent_coin: Coin,
        parent_puzzle: Puzzle,
        parent_solution: NodePtr,
    ) -> Result<(), DriverError> {
        self.parse_with_budget(
            allocator,
            asset_info,
            spent_coin_ids,
            parent_coin,
            parent_puzzle,
            parent_solution,
            &mut Self::parse_budget(),
        )
    }

    /// The budget for parsing the spends of an offer with [`parse_with_budget`](Self::parse_with_budget). The maker's
    /// spends have to fit in a block together for the offer to be taken, and each one is run twice: its inner spend
    /// (and metadata updater) to parse the child coins, and then the whole spend for the XCH coins and fee.
    pub(crate) fn parse_budget() -> CostBudget {
        CostBudget::for_runs(2)
    }

    /// Adds the settlement coins that the spend creates like [`parse`](Self::parse), drawing the cost of running it
    /// from the budget.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn parse_with_budget(
        &mut self,
        allocator: &mut Allocator,
        asset_info: &mut AssetInfo,
        spent_coin_ids: &HashSet<Bytes32>,
        parent_coin: Coin,
        parent_puzzle: Puzzle,
        parent_solution: NodePtr,
        budget: &mut CostBudget,
    ) -> Result<(), DriverError> {
        if let Some(cats) = Cat::parse_children_with_budget(
            allocator,
            parent_coin,
            parent_puzzle,
            parent_solution,
            budget,
        )? {
            for cat in cats {
                check_not_old_settlement(cat.info.p2_puzzle_hash)?;

                if !spent_coin_ids.contains(&cat.coin.coin_id())
                    && cat.info.p2_puzzle_hash == SETTLEMENT_PAYMENT_HASH.into()
                {
                    self.cats.entry(cat.info.asset_id).or_default().push(cat);
                }

                let info = CatAssetInfo::new(cat.info.hidden_puzzle_hash);
                asset_info.insert_cat(cat.info.asset_id, info)?;
            }
        }

        let nft = Nft::parse_child_with_transfer(
            allocator,
            parent_coin,
            parent_puzzle,
            parent_solution,
            budget,
        )?;

        if let Some((nft, _)) = &nft {
            check_not_old_settlement(nft.info.p2_puzzle_hash)?;
        }

        if let Some((nft, transfer)) = nft
            && !spent_coin_ids.contains(&nft.coin.coin_id())
            && nft.info.p2_puzzle_hash == SETTLEMENT_PAYMENT_HASH.into()
        {
            let info = NftAssetInfo::new(
                nft.info.metadata,
                nft.info.metadata_updater_puzzle_hash,
                nft.info.royalty_puzzle_hash,
                nft.info.royalty_basis_points,
            );
            asset_info.insert_nft(nft.info.launcher_id, info)?;

            let Entry::Vacant(entry) = self.nfts.entry(nft.info.launcher_id) else {
                return Err(DriverError::ConflictingOfferInputs);
            };
            entry.insert(nft);
            self.nft_trade_prices.insert(
                nft.info.launcher_id,
                transfer
                    .map(|transfer| transfer.trade_prices)
                    .unwrap_or_default(),
            );
        }

        let option = OptionContract::parse_child_with_budget(
            allocator,
            parent_coin,
            parent_puzzle,
            parent_solution,
            budget,
        )?;

        if let Some(option) = option {
            check_not_old_settlement(option.info.p2_puzzle_hash)?;
        }

        if let Some(option) = option
            && !spent_coin_ids.contains(&option.coin.coin_id())
            && option.info.p2_puzzle_hash == SETTLEMENT_PAYMENT_HASH.into()
        {
            let info = OptionAssetInfo::new(
                option.info.underlying_coin_id,
                option.info.underlying_delegated_puzzle_hash,
            );
            asset_info.insert_option(option.info.launcher_id, info)?;

            let Entry::Vacant(entry) = self.options.entry(option.info.launcher_id) else {
                return Err(DriverError::ConflictingOfferInputs);
            };
            entry.insert(option);
        }

        let singleton = MetadataSingleton::parse_child_with_budget(
            allocator,
            parent_coin,
            parent_puzzle,
            parent_solution,
            budget,
        )?;

        if let Some(singleton) = singleton {
            check_not_old_settlement(singleton.info.p2_puzzle_hash)?;
        }

        if let Some(singleton) = singleton
            && !spent_coin_ids.contains(&singleton.coin.coin_id())
            && singleton.info.p2_puzzle_hash == SETTLEMENT_PAYMENT_HASH.into()
        {
            self.metadata_singletons
                .insert(singleton.info.launcher_id, singleton);

            let info = MetadataSingletonAssetInfo::new(
                singleton.info.metadata,
                singleton.info.metadata_updater_puzzle_hash,
            );
            asset_info.insert_metadata_singleton(singleton.info.launcher_id, info)?;
        }

        if let Some((asset_id, settlement_solution)) =
            settlement_spend(allocator, parent_coin, parent_puzzle, parent_solution)?
        {
            // Many payments can share nodes, and each of them is copied.
            budget.charge_copied(allocator, settlement_solution)?;

            // Prepaid royalties are informational, so unparseable settlement solutions are ignored
            if let Ok(solution) =
                SettlementPaymentsSolution::from_clvm(allocator, settlement_solution)
            {
                self.prepaid_royalties.fungible_mut(asset_id).extend(
                    solution
                        .notarized_payments
                        .into_iter()
                        .filter(|notarized_payment| {
                            is_royalty_payment(allocator, notarized_payment)
                        }),
                );
            }
        }

        let conditions = budget.run_conditions(allocator, parent_puzzle.ptr(), parent_solution)?;

        for condition in conditions {
            if let Some(reserve_fee) = condition.as_reserve_fee() {
                self.fee = self
                    .fee
                    .checked_add(reserve_fee.amount)
                    .ok_or(DriverError::FeeOverflow)?;
            }

            let Some(create_coin) = condition.into_create_coin() else {
                continue;
            };

            check_not_old_settlement(create_coin.puzzle_hash)?;

            let coin = Coin::new(
                parent_coin.coin_id(),
                create_coin.puzzle_hash,
                create_coin.amount,
            );

            if !spent_coin_ids.contains(&coin.coin_id())
                && coin.puzzle_hash == SETTLEMENT_PAYMENT_HASH.into()
            {
                self.xch.push(coin);
            }
        }

        Ok(())
    }
}

fn check_not_old_settlement(p2_puzzle_hash: Bytes32) -> Result<(), DriverError> {
    if p2_puzzle_hash == OLD_SETTLEMENT_PAYMENT_HASH.into() {
        return Err(DriverError::OldSettlementPayment);
    }

    Ok(())
}

fn is_royalty_payment(allocator: &Allocator, notarized_payment: &NotarizedPayment) -> bool {
    let [payment] = notarized_payment.payments.as_slice() else {
        return false;
    };

    let Memos::Some(memos) = payment.memos else {
        return false;
    };

    <(Bytes32, ())>::from_clvm(allocator, memos).is_ok_and(|(memo, ())| memo == payment.puzzle_hash)
}

fn settlement_spend(
    allocator: &Allocator,
    coin: Coin,
    puzzle: Puzzle,
    solution: NodePtr,
) -> Result<Option<(Option<Bytes32>, NodePtr)>, DriverError> {
    if SettlementLayer::parse_puzzle(allocator, puzzle)?.is_some() {
        return Ok(Some((None, solution)));
    }

    let Some(cat) = Cat::parse(allocator, coin, puzzle, solution)? else {
        return Ok(None);
    };

    Ok(SettlementLayer::parse_puzzle(allocator, cat.p2_puzzle)?
        .is_some()
        .then_some((Some(cat.cat.info.asset_id), cat.p2_solution)))
}

impl AddAsset for OfferCoins {
    fn add(self, spends: &mut Spends) {
        for coin in self.xch {
            spends.add(coin);
        }

        for cats in self.cats.into_values() {
            for cat in cats {
                spends.add(cat);
            }
        }

        for nft in self.nfts.into_values() {
            spends.add(nft);
        }

        for option in self.options.into_values() {
            spends.add(option);
        }

        for singleton in self.metadata_singletons.into_values() {
            spends.add(singleton);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::CatInfo;

    use super::*;

    #[test]
    fn test_offered_cats_with_different_revocation_layers_are_not_merged() {
        let asset_id = Bytes32::new([1; 32]);
        let cat = |hidden_puzzle_hash: Option<Bytes32>, parent: u8| {
            let info = CatInfo::new(asset_id, hidden_puzzle_hash, SETTLEMENT_PAYMENT_HASH.into());
            Cat::new(
                Coin::new(Bytes32::new([parent; 32]), info.puzzle_hash().into(), 1),
                None,
                info,
            )
        };

        let mut coins = OfferCoins::new();
        coins.cats.insert(asset_id, vec![cat(None, 1)]);

        let mut other = OfferCoins::new();
        other
            .cats
            .insert(asset_id, vec![cat(Some(Bytes32::new([2; 32])), 2)]);

        assert!(matches!(
            coins.extend(other),
            Err(DriverError::IncompatibleAssetInfo)
        ));
    }
}
