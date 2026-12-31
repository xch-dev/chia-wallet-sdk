use std::collections::{HashMap, HashSet};

use chia_protocol::{Bytes32, Coin, CoinSpend, SpendBundle};
use chia_puzzle_types::offer::SettlementPaymentsSolution;
use chia_puzzles::SETTLEMENT_PAYMENT_HASH;
use chia_sdk_types::{conditions::TradePrice, puzzles::SettlementPayment};
use clvm_traits::ToClvm;
use clvm_utils::ToTreeHash;
use clvmr::{Allocator, NodePtr};
use hex_literal::hex;
use indexmap::IndexSet;

use crate::{
    Arbitrage, AssetInfo, CatInfo, CostBudget, DriverError, Layer, MetadataSingletonInfo, NftInfo,
    OfferAmounts, OfferCoins, OptionInfo, Puzzle, RequestedPayments, RoyaltyInfo, SingletonInfo,
    SpendContext, calculate_min_trade_price, calculate_nft_royalty, coin_amount,
};

/// The tree hash of the retired `settlement_payments_old.clsp` puzzle. Offers that use it are
/// insecure, so they are rejected when parsed.
pub const OLD_SETTLEMENT_PAYMENT_HASH: [u8; 32] =
    hex!("bae24162efbd568f89bc7a340798a6118df0189eb9e3f8697bcea27af99f8f79");

/// A payment in an offer that pays the royalty of an NFT, if it matches the NFT's royalty info.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct PrepaidRoyalty {
    launcher_id: Bytes32,
    puzzle_hash: Bytes32,
    asset_id: Option<Bytes32>,
    amount: u64,
}

/// A parsed offer, which is a partial spend bundle that trades the offered coins for the
/// requested payments.
///
/// The maker spends their coins into settlement coins (coins with the settlement payments puzzle
/// as their p2 puzzle), which anyone can spend, and asserts the announcements of the payments that
/// they request in return. The offer can only be completed by a taker whose spends make those
/// payments, using settlement coins of the requested assets.
///
/// An offer is shared as a spend bundle, which includes a spend of a placeholder coin (with a
/// parent coin id of zero) for each kind of requested payment. The `offer-compression` feature
/// adds `encode_offer` and `decode_offer` to convert it to and from the bech32m `offer1...` format.
///
/// # Example
///
/// Alice offers a CAT for XCH, and Bob takes the offer:
///
/// ```
/// use chia_sdk_driver::{
///     Action, AssetInfo, Id, Offer, Relation, RequestedPayments, SpendContext, Spends,
/// };
/// use chia_sdk_test::{Simulator, sign_transaction};
/// use chia_protocol::SpendBundle;
/// use chia_puzzle_types::{Memos, offer::{NotarizedPayment, Payment}};
/// use chia_puzzles::SETTLEMENT_PAYMENT_HASH;
/// use indexmap::indexmap;
///
/// let mut sim = Simulator::new();
/// let mut ctx = SpendContext::new();
///
/// let alice = sim.bls(100);
/// let bob = sim.bls(50);
/// let alice_hint = ctx.hint(alice.puzzle_hash)?;
/// let alice_keys = indexmap! { alice.puzzle_hash => alice.pk };
/// let bob_keys = indexmap! { bob.puzzle_hash => bob.pk };
///
/// // Alice issues 100 of a CAT
/// let mut spends = Spends::new(alice.puzzle_hash);
/// spends.add(alice.coin);
/// let deltas = spends.apply(
///     &mut ctx,
///     &[
///         Action::single_issue_cat(None, 100),
///         Action::send(Id::New(0), alice.puzzle_hash, 100, alice_hint),
///     ],
/// )?;
/// let outputs = spends.finish_with_keys(&mut ctx, &deltas, Relation::None, &alice_keys)?;
/// sim.spend_coins(ctx.take(), &[alice.sk.clone()])?;
///
/// let cat = outputs.cats[&Id::New(0)][0];
/// let asset_id = cat.info.asset_id;
///
/// // Alice requests 50 mojos, notarized with the nonce of the coin she offers
/// let mut requested_payments = RequestedPayments::new();
/// requested_payments.xch.push(NotarizedPayment::new(
///     Offer::nonce(vec![cat.coin.coin_id()]),
///     vec![Payment::new(alice.puzzle_hash, 50, alice_hint)],
/// ));
/// let asset_info = AssetInfo::new();
///
/// // She sends the CAT to the settlement payments puzzle, asserting the requested payments
/// let mut spends = Spends::new(alice.puzzle_hash);
/// spends.add(cat);
/// spends.conditions.required = spends
///     .conditions
///     .required
///     .extend(requested_payments.assertions(&mut ctx, &asset_info)?);
/// let deltas = spends.apply(
///     &mut ctx,
///     &[Action::send(Id::Existing(asset_id), SETTLEMENT_PAYMENT_HASH.into(), 100, Memos::None)],
/// )?;
/// spends.finish_with_keys(&mut ctx, &deltas, Relation::AssertConcurrent, &alice_keys)?;
///
/// let coin_spends = ctx.take();
/// let signature = sign_transaction(&coin_spends, &[alice.sk])?;
/// let offer = Offer::from_input_spend_bundle(
///     &mut ctx,
///     SpendBundle::new(coin_spends, signature),
///     requested_payments,
///     asset_info,
/// )?;
///
/// // The offer is shared as a spend bundle, and the taker parses it
/// let spend_bundle = offer.to_spend_bundle(&mut ctx)?;
/// # #[cfg(feature = "offer-compression")]
/// # let spend_bundle = chia_sdk_driver::decode_offer(&chia_sdk_driver::encode_offer(&spend_bundle)?)?;
/// let offer = Offer::from_spend_bundle(&mut ctx, &spend_bundle)?;
/// assert_eq!(offer.offered_coins().amounts().cats[&asset_id], 100);
/// assert_eq!(offer.requested_payments().amounts().xch, 50);
///
/// // Bob spends the offered coins along with his own, and makes the requested payments.
/// // The offered CAT isn't sent anywhere else, so it goes to Bob as change.
/// let mut spends = Spends::new(bob.puzzle_hash);
/// spends.add(offer.offered_coins().clone());
/// spends.add(bob.coin);
/// let deltas = spends.apply(&mut ctx, &offer.requested_payments().actions())?;
/// let outputs = spends.finish_with_keys(&mut ctx, &deltas, Relation::AssertConcurrent, &bob_keys)?;
///
/// let coin_spends = ctx.take();
/// let signature = sign_transaction(&coin_spends, &[bob.sk])?;
/// sim.new_transaction(offer.take(SpendBundle::new(coin_spends, signature)))?;
///
/// assert_eq!(outputs.cats[&Id::Existing(asset_id)][0].info.p2_puzzle_hash, bob.puzzle_hash);
/// assert_eq!(sim.unspent_coins(alice.puzzle_hash, false)[0].amount, 50);
/// # Ok::<(), anyhow::Error>(())
/// ```
#[derive(Debug, Clone)]
pub struct Offer {
    spend_bundle: SpendBundle,
    offered_coins: OfferCoins,
    requested_payments: RequestedPayments,
    asset_info: AssetInfo,
}

impl Offer {
    /// Creates an [`Offer`] from its parts, which aren't checked against each other.
    ///
    /// The spend bundle only contains the maker's spends, not the requested payments. Usually,
    /// [`Offer::from_input_spend_bundle`] or [`Offer::from_spend_bundle`] is used instead.
    pub fn new(
        spend_bundle: SpendBundle,
        offered_coins: OfferCoins,
        requested_payments: RequestedPayments,
        asset_info: AssetInfo,
    ) -> Self {
        Self {
            spend_bundle,
            offered_coins,
            requested_payments,
            asset_info,
        }
    }

    /// The spends of the coins that the maker spends in the offer, other than the coins created
    /// within it.
    ///
    /// Spending any of these coins in a separate transaction cancels the offer, since the offer's
    /// spend bundle can no longer be included in a block.
    pub fn cancellable_coin_spends(&self) -> Result<Vec<CoinSpend>, DriverError> {
        let mut allocator = Allocator::new();
        let mut budget = CostBudget::for_runs(1);
        let mut created_coin_ids = HashSet::new();

        for coin_spend in &self.spend_bundle.coin_spends {
            let puzzle = coin_spend.puzzle_reveal.to_clvm(&mut allocator)?;
            let solution = coin_spend.solution.to_clvm(&mut allocator)?;

            let conditions = budget.run_conditions(&mut allocator, puzzle, solution)?;

            for condition in conditions {
                if let Some(create_coin) = condition.into_create_coin() {
                    created_coin_ids.insert(
                        Coin::new(
                            coin_spend.coin.coin_id(),
                            create_coin.puzzle_hash,
                            create_coin.amount,
                        )
                        .coin_id(),
                    );
                }
            }
        }

        Ok(self
            .spend_bundle
            .coin_spends
            .iter()
            .filter_map(|cs| {
                if created_coin_ids.contains(&cs.coin.coin_id()) {
                    None
                } else {
                    Some(cs.clone())
                }
            })
            .collect())
    }

    /// The amount that the offer's spends don't assign to any coin, which goes to the farmer as a
    /// fee. Unlike [`OfferCoins::fee`], this doesn't rely on `RESERVE_FEE` conditions.
    ///
    /// This is negative if the spends create more than they spend, in which case the offer can only
    /// be taken by a spend bundle that makes up the difference.
    pub fn fee(&self) -> Result<i128, DriverError> {
        let mut allocator = Allocator::new();
        let mut budget = CostBudget::for_runs(1);
        let mut removals = 0;
        let mut additions = 0;

        for coin_spend in &self.spend_bundle.coin_spends {
            removals += i128::from(coin_spend.coin.amount);

            let puzzle = coin_spend.puzzle_reveal.to_clvm(&mut allocator)?;
            let solution = coin_spend.solution.to_clvm(&mut allocator)?;

            let conditions = budget.run_conditions(&mut allocator, puzzle, solution)?;

            for condition in conditions {
                if let Some(create_coin) = condition.into_create_coin() {
                    additions += i128::from(create_coin.amount);
                }
            }
        }

        Ok(removals - additions)
    }

    /// The maker's spend bundle, without the requested payments.
    pub fn spend_bundle(&self) -> &SpendBundle {
        &self.spend_bundle
    }

    /// The settlement coins offered by the maker.
    pub fn offered_coins(&self) -> &OfferCoins {
        &self.offered_coins
    }

    /// The payments that the maker requests in return.
    pub fn requested_payments(&self) -> &RequestedPayments {
        &self.requested_payments
    }

    /// The information needed to construct the puzzles of the offered and requested assets.
    pub fn asset_info(&self) -> &AssetInfo {
        &self.asset_info
    }

    /// Returns the royalty info for requested NFTs, since those are the royalties
    /// that need to be paid by the offered side.
    ///
    /// The maker pays these up front, as payments of the settlement coins (see
    /// [`Offer::offered_royalty_amounts`]), and the taker's NFT must reveal trade prices whose
    /// royalties match them (see [`Offer::requested_nft_trade_prices`]).
    ///
    /// Returns [`DriverError::MissingAssetInfo`] if a requested NFT has no asset info, since its
    /// royalty would otherwise be skipped.
    pub fn offered_royalties(&self) -> Result<Vec<RoyaltyInfo>, DriverError> {
        let mut royalties = Vec::new();

        for &launcher_id in self.requested_payments.nfts.keys() {
            let nft = self
                .asset_info
                .nft(launcher_id)
                .ok_or(DriverError::MissingAssetInfo)?;

            if nft.royalty_basis_points > 0 {
                royalties.push(RoyaltyInfo::new(
                    launcher_id,
                    nft.royalty_puzzle_hash,
                    nft.royalty_basis_points,
                ));
            }
        }

        Ok(royalties)
    }

    /// Returns the royalty info for offered NFTs, since those are the royalties
    /// that need to be paid by the requested side.
    ///
    /// The amounts owed depend on the trade prices that each NFT revealed when it was spent into
    /// settlement, so use [`Offer::requested_royalty_payments`] to calculate them.
    pub fn requested_royalties(&self) -> Vec<RoyaltyInfo> {
        self.offered_coins
            .nfts
            .values()
            .map(|nft| {
                RoyaltyInfo::new(
                    nft.info.launcher_id,
                    nft.info.royalty_puzzle_hash,
                    nft.info.royalty_basis_points,
                )
            })
            .filter(|royalty| royalty.basis_points > 0)
            .collect()
    }

    /// Returns the royalties already paid for requested NFTs, including NFTs that are also offered
    /// and only pass through settlement. Fails with [`DriverError::MissingAssetInfo`] if a
    /// requested NFT has no asset info.
    pub fn offered_royalty_amounts(&self) -> Result<OfferAmounts, DriverError> {
        let mut amounts = OfferAmounts::new();
        let mut royalty_puzzle_hashes = HashMap::new();

        for &launcher_id in self.requested_payments.nfts.keys() {
            let nft = self
                .asset_info
                .nft(launcher_id)
                .ok_or(DriverError::MissingAssetInfo)?;

            royalty_puzzle_hashes.insert(launcher_id, nft.royalty_puzzle_hash);
        }

        for royalty in self.prepaid_royalties() {
            if royalty_puzzle_hashes.get(&royalty.launcher_id) == Some(&royalty.puzzle_hash) {
                amounts.add_amount(royalty.asset_id, royalty.amount.into());
            }
        }

        Ok(amounts)
    }

    /// Returns the totals of [`Offer::requested_royalty_payments`], and fails in the same cases.
    pub fn requested_royalty_amounts(&self) -> Result<OfferAmounts, DriverError> {
        let mut amounts = OfferAmounts::new();

        for (asset_id, _, amount) in self.owed_royalties()? {
            amounts.add_amount(asset_id, amount.into());
        }

        Ok(amounts)
    }

    /// Returns the royalty payments owed for the trade prices offered NFTs revealed. Fails with
    /// [`DriverError::ZeroRoyaltyPayment`], [`DriverError::UnknownSettlementAsset`] or
    /// [`DriverError::AmountOverflow`] if a royalty can't be paid.
    pub fn requested_royalty_payments(
        &self,
        ctx: &mut SpendContext,
    ) -> Result<RequestedPayments, DriverError> {
        let mut payments = RequestedPayments::new();

        for (asset_id, royalty, amount) in self.owed_royalties()? {
            payments
                .fungible_mut(asset_id)
                .push(royalty.payment(ctx, amount)?);
        }

        Ok(payments)
    }

    /// Returns the trade prices a requested NFT should reveal so that it asserts exactly the
    /// royalties already paid for it. There are none for an NFT that's also offered.
    ///
    /// Each trade price is the one the bid most likely paid the royalty on, its offered amount
    /// split evenly across the NFTs it requests, if that produces the royalty. Otherwise it's the
    /// smallest trade price that does.
    pub fn requested_nft_trade_prices(&self, launcher_id: Bytes32) -> Vec<TradePrice> {
        if !self.requested_payments.nfts.contains_key(&launcher_id)
            || self.offered_coins.nfts.contains_key(&launcher_id)
        {
            return Vec::new();
        }

        let Some(nft) = self.asset_info.nft(launcher_id) else {
            return Vec::new();
        };

        let offered_amounts = self.offered_coins.amounts();

        let requested_nfts: Vec<_> = self
            .requested_payments
            .nfts
            .keys()
            .filter(|launcher_id| !self.offered_coins.nfts.contains_key(*launcher_id))
            .filter_map(|&launcher_id| self.asset_info.nft(launcher_id))
            .collect();

        // Wallets split a bid's price across either the requested NFTs with royalties, or all of
        // the requested NFTs
        let splits = [
            requested_nfts
                .iter()
                .filter(|nft| nft.royalty_basis_points > 0)
                .count(),
            requested_nfts.len(),
        ];

        self.prepaid_royalties()
            .filter(|royalty| {
                royalty.launcher_id == launcher_id && royalty.puzzle_hash == nft.royalty_puzzle_hash
            })
            .filter_map(|royalty| {
                let offered = match royalty.asset_id {
                    Some(asset_id) => offered_amounts.cats.get(&asset_id).copied().unwrap_or(0),
                    None => offered_amounts.xch,
                };

                let amount = splits
                    .into_iter()
                    .filter(|&split| split > 0)
                    .filter_map(|split| u64::try_from(offered / split as u128).ok())
                    .find(|&amount| {
                        calculate_nft_royalty(amount, nft.royalty_basis_points)
                            == u128::from(royalty.amount)
                    })
                    .or_else(|| {
                        calculate_min_trade_price(royalty.amount, nft.royalty_basis_points)
                    })?;

                Some(TradePrice::new(
                    amount,
                    self.asset_info
                        .settlement_puzzle_hash(royalty.asset_id)
                        .ok()?,
                ))
            })
            .collect()
    }

    /// The royalty each offered NFT asserts for each trade price it revealed, along with the asset
    /// it's paid in. Identical royalties are only included once, since a single payment satisfies
    /// every identical assertion, and royalties already prepaid in the offer are left out.
    fn owed_royalties(&self) -> Result<IndexSet<(Option<Bytes32>, RoyaltyInfo, u64)>, DriverError> {
        let mut owed = IndexSet::new();
        let asset_ids = self.asset_info.settlement_asset_ids()?;
        let prepaid_royalties: HashSet<_> = self.prepaid_royalties().collect();

        for (&launcher_id, nft) in &self.offered_coins.nfts {
            let royalty = RoyaltyInfo::new(
                launcher_id,
                nft.info.royalty_puzzle_hash,
                nft.info.royalty_basis_points,
            );

            let trade_prices = self.offered_coins.nft_trade_prices.get(&launcher_id);

            for trade_price in trade_prices.into_iter().flatten() {
                let &asset_id = asset_ids
                    .get(&trade_price.puzzle_hash)
                    .ok_or(DriverError::UnknownSettlementAsset(trade_price.puzzle_hash))?;

                let amount = calculate_nft_royalty(trade_price.amount, royalty.basis_points);

                if amount == 0 {
                    return Err(DriverError::ZeroRoyaltyPayment(launcher_id));
                }

                let amount = coin_amount(amount)?;

                if !prepaid_royalties.contains(&PrepaidRoyalty {
                    launcher_id,
                    puzzle_hash: royalty.puzzle_hash,
                    asset_id,
                    amount,
                }) {
                    owed.insert((asset_id, royalty, amount));
                }
            }
        }

        Ok(owed)
    }

    /// Every payment that could be a royalty which is already paid for an NFT.
    fn prepaid_royalties(&self) -> impl Iterator<Item = PrepaidRoyalty> {
        self.offered_coins
            .prepaid_royalties
            .fungible()
            .flat_map(|(asset_id, notarized_payment)| {
                notarized_payment
                    .payments
                    .iter()
                    .map(move |payment| PrepaidRoyalty {
                        launcher_id: notarized_payment.nonce,
                        puzzle_hash: payment.puzzle_hash,
                        asset_id,
                        amount: payment.amount,
                    })
            })
    }

    /// The difference between what the offer offers and requests, for each asset. See
    /// [`Arbitrage`].
    pub fn arbitrage(&self) -> Arbitrage {
        let offered = self.offered_coins.amounts();
        let requested = self.requested_payments.amounts();

        let mut arbitrage = Arbitrage::new();

        if requested.xch > offered.xch {
            arbitrage.offered.xch = requested.xch - offered.xch;
        } else {
            arbitrage.requested.xch = offered.xch - requested.xch;
        }

        for &asset_id in offered
            .cats
            .keys()
            .chain(requested.cats.keys())
            .collect::<IndexSet<_>>()
        {
            let &offered_amount = offered.cats.get(&asset_id).unwrap_or(&0);
            let &requested_amount = requested.cats.get(&asset_id).unwrap_or(&0);

            if requested_amount > offered_amount {
                let diff = requested_amount - offered_amount;
                arbitrage.offered.cats.insert(asset_id, diff);
            } else {
                let diff = offered_amount - requested_amount;
                arbitrage.requested.cats.insert(asset_id, diff);
            }
        }

        for &launcher_id in self
            .offered_coins
            .nfts
            .keys()
            .chain(self.requested_payments.nfts.keys())
            .collect::<IndexSet<_>>()
        {
            let is_offered = self.offered_coins.nfts.contains_key(&launcher_id);
            let is_requested = self.requested_payments.nfts.contains_key(&launcher_id);

            if is_offered && !is_requested {
                arbitrage.requested.nfts.push(launcher_id);
            } else if !is_offered && is_requested {
                arbitrage.offered.nfts.push(launcher_id);
            }
        }

        for &launcher_id in self
            .offered_coins
            .options
            .keys()
            .chain(self.requested_payments.options.keys())
            .collect::<IndexSet<_>>()
        {
            let is_offered = self.offered_coins.options.contains_key(&launcher_id);
            let is_requested = self.requested_payments.options.contains_key(&launcher_id);

            if is_offered && !is_requested {
                arbitrage.requested.options.push(launcher_id);
            } else if !is_offered && is_requested {
                arbitrage.offered.options.push(launcher_id);
            }
        }

        let offered = &self.offered_coins.metadata_singletons;
        let requested = &self.requested_payments.metadata_singletons;
        for &id in offered.keys() {
            if !requested.contains_key(&id) {
                arbitrage.requested.metadata_singletons.push(id);
            }
        }
        for &id in requested.keys() {
            if !offered.contains_key(&id) {
                arbitrage.offered.metadata_singletons.push(id);
            }
        }

        arbitrage
    }

    /// The nonce that requested payments are notarized with, which is the tree hash of the sorted
    /// ids of the coins being offered (ie, the coins spent by the maker which aren't created in the
    /// offer). Since each coin can only be spent once, no two offers that can both be taken share a
    /// nonce, so a taker can't combine offers and pay for both with the same payment.
    pub fn nonce(mut coin_ids: Vec<Bytes32>) -> Bytes32 {
        coin_ids.sort();
        coin_ids.tree_hash().into()
    }

    /// Creates an offer from the maker's own spends. Unlike [`Offer::from_spend_bundle`], the puzzle
    /// reveals aren't checked against the coins' puzzle hashes, since the spends are trusted and may
    /// still contain placeholders that are replaced when they're signed.
    pub fn from_input_spend_bundle(
        allocator: &mut Allocator,
        spend_bundle: SpendBundle,
        requested_payments: RequestedPayments,
        requested_asset_info: AssetInfo,
    ) -> Result<Self, DriverError> {
        let mut offered_coins = OfferCoins::new();
        let mut budget = OfferCoins::parse_budget();
        let mut asset_info = requested_asset_info;

        let spent_coin_ids: HashSet<Bytes32> = spend_bundle
            .coin_spends
            .iter()
            .map(|cs| cs.coin.coin_id())
            .collect();

        for coin_spend in &spend_bundle.coin_spends {
            let (puzzle, solution) = deserialize_coin_spend(allocator, coin_spend)?;

            offered_coins.parse_with_budget(
                allocator,
                &mut asset_info,
                &spent_coin_ids,
                coin_spend.coin,
                puzzle,
                solution,
                &mut budget,
            )?;
        }

        Ok(Self::new(
            spend_bundle,
            offered_coins,
            requested_payments,
            asset_info,
        ))
    }

    /// Parses an untrusted offer spend bundle. The spends of coins with a parent coin id of zero are
    /// the requested payments, and the rest are the maker's spends.
    ///
    /// Returns [`DriverError::WrongPuzzleHash`] if the puzzle reveal of a spend doesn't match the
    /// coin's puzzle hash, and an error from [`RequestedPayments::parse`] if a requested payment
    /// isn't supported.
    pub fn from_spend_bundle(
        allocator: &mut Allocator,
        spend_bundle: &SpendBundle,
    ) -> Result<Self, DriverError> {
        let mut input_spend_bundle =
            SpendBundle::new(Vec::new(), spend_bundle.aggregated_signature.clone());
        let mut offered_coins = OfferCoins::new();
        let mut budget = OfferCoins::parse_budget();
        let mut requested_payments = RequestedPayments::new();
        let mut requested_budget = CostBudget::for_runs(1);
        let mut asset_info = AssetInfo::new();

        let spent_coin_ids: HashSet<Bytes32> = spend_bundle
            .coin_spends
            .iter()
            .filter_map(|cs| {
                if cs.coin.parent_coin_info == Bytes32::default() {
                    None
                } else {
                    Some(cs.coin.coin_id())
                }
            })
            .collect();

        for coin_spend in &spend_bundle.coin_spends {
            let (puzzle, solution) = parse_coin_spend(allocator, coin_spend)?;

            if coin_spend.coin.parent_coin_info == Bytes32::default() {
                check_not_old_settlement_payment(allocator, puzzle)?;
                requested_payments.parse_with_budget(
                    allocator,
                    &mut asset_info,
                    puzzle,
                    solution,
                    &mut requested_budget,
                )?;
            } else {
                input_spend_bundle.coin_spends.push(coin_spend.clone());

                offered_coins.parse_with_budget(
                    allocator,
                    &mut asset_info,
                    &spent_coin_ids,
                    coin_spend.coin,
                    puzzle,
                    solution,
                    &mut budget,
                )?;
            }
        }

        Ok(Self::new(
            input_spend_bundle,
            offered_coins,
            requested_payments,
            asset_info,
        ))
    }

    /// The offer spend bundle, with a spend for each kind of requested payment. These come before
    /// the maker's spends, as in the reference wallet, so that an offer it made encodes the same
    /// after being parsed.
    pub fn to_spend_bundle(self, ctx: &mut SpendContext) -> Result<SpendBundle, DriverError> {
        let settlement = ctx.alloc_mod::<SettlementPayment>()?;
        let mut coin_spends = Vec::new();

        if !self.requested_payments.xch.is_empty() {
            let solution = SettlementPaymentsSolution::new(self.requested_payments.xch);

            coin_spends.push(CoinSpend::new(
                Coin::new(Bytes32::default(), SETTLEMENT_PAYMENT_HASH.into(), 0),
                ctx.serialize(&settlement)?,
                ctx.serialize(&solution)?,
            ));
        }

        for (asset_id, notarized_payments) in self.requested_payments.cats {
            let info = self
                .asset_info
                .cat(asset_id)
                .ok_or(DriverError::MissingAssetInfo)?;

            let cat_info = CatInfo::new(
                asset_id,
                info.hidden_puzzle_hash,
                SETTLEMENT_PAYMENT_HASH.into(),
            );

            let puzzle = cat_info.construct_puzzle(ctx, settlement)?;
            let solution = SettlementPaymentsSolution::new(notarized_payments);

            coin_spends.push(CoinSpend::new(
                Coin::new(Bytes32::default(), cat_info.puzzle_hash().into(), 0),
                ctx.serialize(&puzzle)?,
                ctx.serialize(&solution)?,
            ));
        }

        for (launcher_id, notarized_payments) in self.requested_payments.nfts {
            let info = self
                .asset_info
                .nft(launcher_id)
                .ok_or(DriverError::MissingAssetInfo)?;

            let nft_info = NftInfo::new(
                launcher_id,
                info.metadata,
                info.metadata_updater_puzzle_hash,
                None,
                info.royalty_puzzle_hash,
                info.royalty_basis_points,
                SETTLEMENT_PAYMENT_HASH.into(),
            );

            let puzzle = nft_info.into_layers(settlement).construct_puzzle(ctx)?;
            let solution = SettlementPaymentsSolution::new(notarized_payments);

            coin_spends.push(CoinSpend::new(
                Coin::new(Bytes32::default(), nft_info.puzzle_hash().into(), 0),
                ctx.serialize(&puzzle)?,
                ctx.serialize(&solution)?,
            ));
        }

        for (launcher_id, notarized_payments) in self.requested_payments.options {
            let info = self
                .asset_info
                .option(launcher_id)
                .ok_or(DriverError::MissingAssetInfo)?;

            let option_info = OptionInfo::new(
                launcher_id,
                info.underlying_coin_id,
                info.underlying_delegated_puzzle_hash,
                SETTLEMENT_PAYMENT_HASH.into(),
            );

            let puzzle = option_info.into_layers(settlement).construct_puzzle(ctx)?;
            let solution = SettlementPaymentsSolution::new(notarized_payments);

            coin_spends.push(CoinSpend::new(
                Coin::new(Bytes32::default(), option_info.puzzle_hash().into(), 0),
                ctx.serialize(&puzzle)?,
                ctx.serialize(&solution)?,
            ));
        }

        for (launcher_id, notarized_payments) in self.requested_payments.metadata_singletons {
            let info = self
                .asset_info
                .metadata_singleton(launcher_id)
                .ok_or(DriverError::MissingAssetInfo)?;

            let singleton_info = info.settlement_info(launcher_id);

            let puzzle = singleton_info
                .into_layers(settlement)
                .construct_puzzle(ctx)?;
            let solution = SettlementPaymentsSolution::new(notarized_payments);

            coin_spends.push(CoinSpend::new(
                Coin::new(Bytes32::default(), singleton_info.puzzle_hash().into(), 0),
                ctx.serialize(&puzzle)?,
                ctx.serialize(&solution)?,
            ));
        }

        coin_spends.extend(self.spend_bundle.coin_spends);

        Ok(SpendBundle::new(
            coin_spends,
            self.spend_bundle.aggregated_signature,
        ))
    }

    /// Combines another offer into this one, by concatenating the maker's spends, aggregating the
    /// signatures, and merging the offered coins, requested payments, and asset info.
    ///
    /// Returns [`DriverError::ConflictingOfferInputs`] if both offers offer the same coin, or
    /// [`DriverError::IncompatibleAssetInfo`] if they disagree on the info of an asset. The offer
    /// may be partially combined if an error is returned.
    pub fn extend(&mut self, other: Self) -> Result<(), DriverError> {
        self.spend_bundle
            .coin_spends
            .extend(other.spend_bundle.coin_spends);
        self.spend_bundle.aggregated_signature += &other.spend_bundle.aggregated_signature;
        self.offered_coins.extend(other.offered_coins)?;
        self.requested_payments.extend(other.requested_payments);
        self.asset_info.extend(other.asset_info)?;

        Ok(())
    }

    /// Completes the offer with the taker's spend bundle, which must make the requested payments.
    ///
    /// The result contains the maker's spends followed by the taker's spends, with the signatures
    /// aggregated. The requested payment placeholder spends aren't included, since the taker's
    /// spends of the settlement coins replace them.
    pub fn take(self, spend_bundle: SpendBundle) -> SpendBundle {
        SpendBundle::new(
            [self.spend_bundle.coin_spends, spend_bundle.coin_spends].concat(),
            self.spend_bundle.aggregated_signature + &spend_bundle.aggregated_signature,
        )
    }
}

/// Deserializes the puzzle and solution of an untrusted coin spend, and checks that the puzzle
/// reveal matches the coin's puzzle hash.
fn parse_coin_spend(
    allocator: &mut Allocator,
    coin_spend: &CoinSpend,
) -> Result<(Puzzle, NodePtr), DriverError> {
    let (puzzle, solution) = deserialize_coin_spend(allocator, coin_spend)?;

    if puzzle.curried_puzzle_hash() != coin_spend.coin.puzzle_hash.into() {
        return Err(DriverError::WrongPuzzleHash);
    }

    Ok((puzzle, solution))
}

/// Deserializes the puzzle and solution of a trusted coin spend.
fn deserialize_coin_spend(
    allocator: &mut Allocator,
    coin_spend: &CoinSpend,
) -> Result<(Puzzle, NodePtr), DriverError> {
    let puzzle = coin_spend.puzzle_reveal.to_clvm(allocator)?;
    let puzzle = Puzzle::parse(allocator, puzzle);
    let solution = coin_spend.solution.to_clvm(allocator)?;

    Ok((puzzle, solution))
}

/// Requested payments are made by settlement coins. Anything other than the settlement payments puzzle
/// is rejected when the requested payments are parsed, but offers made with the old settlement
/// payments puzzle get their own error so that wallets can explain why they can't be taken.
fn check_not_old_settlement_payment(
    allocator: &Allocator,
    puzzle: Puzzle,
) -> Result<(), DriverError> {
    let p2_puzzle_hash = if let Some((cat, _)) = CatInfo::parse(allocator, puzzle)? {
        cat.p2_puzzle_hash
    } else if let Some((nft, _)) = NftInfo::parse(allocator, puzzle)? {
        nft.p2_puzzle_hash
    } else if let Some((option, _)) = OptionInfo::parse(allocator, puzzle)? {
        option.p2_puzzle_hash
    } else if let Some((singleton, _)) = MetadataSingletonInfo::parse(allocator, puzzle)? {
        singleton.p2_puzzle_hash
    } else {
        puzzle.curried_puzzle_hash().into()
    };

    if p2_puzzle_hash == OLD_SETTLEMENT_PAYMENT_HASH.into() {
        return Err(DriverError::OldSettlementPayment);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::slice;

    use chia_bls::Signature;
    use chia_puzzle_types::{
        Memos,
        offer::{NotarizedPayment, Payment},
    };
    use chia_sdk_test::{Simulator, sign_transaction};
    use indexmap::indexmap;

    use crate::{Action, Id, NftAssetInfo, Relation, SpendContext, Spends};

    use super::*;

    #[cfg(feature = "offer-compression")]
    mod parsing {
        use chia_protocol::Program;
        use clvm_utils::tree_hash_from_bytes;

        use crate::{decode_offer, encode_offer};

        use super::*;

        const XCH_FOR_CAT: &str = include_str!("./test_data/xch_for_cat.offer");
        const CAT_FOR_XCH: &str = include_str!("./test_data/cat_for_xch.offer");
        const NFT_FOR_XCH: &str = include_str!("./test_data/nft_for_xch.offer");
        const REVOCABLE_CAT_FOR_XCH: &str = include_str!("./test_data/revocable_cat_for_xch.offer");

        // Made by the reference wallet's NFT0 and DataLayer offer tests
        const NFT0_FOR_XCH: &str = include_str!("./test_data/nft0_for_xch.offer");
        const XCH_FOR_NFT0: &str = include_str!("./test_data/xch_for_nft0.offer");
        const NFT0_FOR_NFT0: &str = include_str!("./test_data/nft0_for_nft0.offer");
        const NFT0_AND_XCH_FOR_CAT: &str = include_str!("./test_data/nft0_and_xch_for_cat.offer");
        const TWO_CATS_FOR_NFT0: &str = include_str!("./test_data/two_cats_for_nft0.offer");
        const DL_FOR_DL: &str = include_str!("./test_data/dl_for_dl.offer");
        const DL2_FOR_DL2: &str = include_str!("./test_data/dl2_for_dl2.offer");
        const DL_FOR_DL_TAKEN: &str = include_str!("./test_data/dl_for_dl_taken.offer");

        const METADATA_SINGLETON_OFFERS: [&str; 7] = [
            NFT0_FOR_XCH,
            XCH_FOR_NFT0,
            NFT0_FOR_NFT0,
            NFT0_AND_XCH_FOR_CAT,
            TWO_CATS_FOR_NFT0,
            DL_FOR_DL,
            DL2_FOR_DL2,
        ];

        const SBX: Bytes32 = Bytes32::new(hex!(
            "a628c1c2c6fcb74d53746157e438e108eab5c0bb3e5c80ff9b1910b3e4832913"
        ));
        const REVOCABLE_CAT: Bytes32 = Bytes32::new(hex!(
            "1a14caeec10ef11b071af9962d8ada0e00b61fa2d42ac4bdc646e70ef34e827e"
        ));
        const NFT: Bytes32 = Bytes32::new(hex!(
            "10abc84fc9fdc5bd917d84b26efb412daa6139a3cb119c192871aba2fa92b714"
        ));
        const NFT0: Bytes32 = Bytes32::new(hex!(
            "7f4ebb4bc798bad38da9fe663447920a5695e9718b1cc80ad41340d3478a583f"
        ));
        const OTHER_NFT0: Bytes32 = Bytes32::new(hex!(
            "5299578bfacbf001a92d847ddb5e2125b4b312e0b7286d3de73deaefcf757435"
        ));
        const CAT: Bytes32 = Bytes32::new(hex!(
            "2d3f476bad54e19fa762b8578d7a41e8b4914371a3b4ce11ed4ff442aa38e194"
        ));
        const OTHER_CAT: Bytes32 = Bytes32::new(hex!(
            "fa28e789baf1a0cbb46e4e84e4fcda42c2df607b783fba162841fbd139f7e96e"
        ));
        const STORE: Bytes32 = Bytes32::new(hex!(
            "7df7c527a4ef48a3fb1cb9913caf7dbabce75a9109cc2ae0dcb7a78f55699f60"
        ));
        const OTHER_STORE: Bytes32 = Bytes32::new(hex!(
            "ac57f419fbcf81016a4057bb12ccb44abe4b4480a7c8a0a02610ad72d6be5639"
        ));
        const ACS_MU_HASH: Bytes32 = Bytes32::new(hex!(
            "57bfd1cb0adda3d94315053fda723f2028320faa8338225d99f629e3d46d43a9"
        ));

        fn parse(offer: &str) -> anyhow::Result<Offer> {
            let mut allocator = Allocator::new();
            Ok(Offer::from_spend_bundle(
                &mut allocator,
                &decode_offer(offer.trim())?,
            )?)
        }

        fn replace(bytes: &[u8], from: &[u8; 32], to: &[u8; 32]) -> Vec<u8> {
            let mut result = bytes.to_vec();
            let mut index = 0;

            while index + 32 <= result.len() {
                if result[index..index + 32] == from[..] {
                    result[index..index + 32].copy_from_slice(to);
                    index += 32;
                } else {
                    index += 1;
                }
            }

            result
        }

        /// The offer as it would be with the old settlement payments puzzle, optionally without its
        /// requested payments.
        fn with_old_settlement(offer: &str, requested: bool) -> anyhow::Result<SpendBundle> {
            let spend_bundle = decode_offer(offer.trim())?;

            let coin_spends = spend_bundle
                .coin_spends
                .into_iter()
                .filter(|cs| requested || cs.coin.parent_coin_info != Bytes32::default())
                .map(|cs| {
                    let puzzle_reveal = replace(
                        cs.puzzle_reveal.as_ref(),
                        &SETTLEMENT_PAYMENT_HASH,
                        &OLD_SETTLEMENT_PAYMENT_HASH,
                    );

                    // The coin's puzzle hash has to match the new puzzle reveal
                    let coin = Coin::new(
                        cs.coin.parent_coin_info,
                        tree_hash_from_bytes(&puzzle_reveal)?.into(),
                        cs.coin.amount,
                    );

                    Ok(CoinSpend::new(
                        coin,
                        Program::from(puzzle_reveal),
                        Program::from(replace(
                            cs.solution.as_ref(),
                            &SETTLEMENT_PAYMENT_HASH,
                            &OLD_SETTLEMENT_PAYMENT_HASH,
                        )),
                    ))
                })
                .collect::<anyhow::Result<_>>()?;

            Ok(SpendBundle::new(
                coin_spends,
                spend_bundle.aggregated_signature,
            ))
        }

        #[test]
        fn test_round_trip() -> anyhow::Result<()> {
            for offer in [XCH_FOR_CAT, CAT_FOR_XCH, NFT_FOR_XCH, REVOCABLE_CAT_FOR_XCH]
                .into_iter()
                .chain(METADATA_SINGLETON_OFFERS)
            {
                let mut ctx = SpendContext::new();
                let spend_bundle = decode_offer(offer.trim())?;
                let offer = Offer::from_spend_bundle(&mut ctx, &spend_bundle)?;
                assert_eq!(offer.to_spend_bundle(&mut ctx)?, spend_bundle);
            }

            // The revocable CAT offer was compressed with an older dictionary, and the reference
            // wallet's zlib compresses the metadata singleton offers differently
            for offer in [XCH_FOR_CAT, CAT_FOR_XCH, NFT_FOR_XCH] {
                let mut ctx = SpendContext::new();
                let spend_bundle = decode_offer(offer.trim())?;
                let offer_spend_bundle =
                    Offer::from_spend_bundle(&mut ctx, &spend_bundle)?.to_spend_bundle(&mut ctx)?;
                assert_eq!(encode_offer(&offer_spend_bundle)?, offer.trim());
            }

            Ok(())
        }

        #[test]
        fn test_input_spend_bundle() -> anyhow::Result<()> {
            let offer = parse(XCH_FOR_CAT)?;

            assert_eq!(offer.spend_bundle().coin_spends.len(), 1);
            assert_eq!(
                offer.spend_bundle().coin_spends[0].coin.coin_id(),
                Bytes32::new(hex!(
                    "cbe9b5df17ebc0647a30cb91e2e3bb3f63342c34ada849526baa80212e023503"
                ))
            );
            assert_eq!(
                offer.cancellable_coin_spends()?,
                offer.spend_bundle().coin_spends
            );
            assert_eq!(offer.fee()?, 0);

            let requested = &offer.requested_payments().cats[&SBX];
            assert_eq!(requested.len(), 1);
            assert_eq!(requested[0].payments[0].amount, 35_500_000);

            Ok(())
        }

        #[test]
        fn test_arbitrage() -> anyhow::Result<()> {
            let arbitrage = parse(XCH_FOR_CAT)?.arbitrage();
            assert_eq!(arbitrage.requested.xch, 1_000_000_000_000);
            assert_eq!(arbitrage.offered.cats[&SBX], 35_500_000);

            let arbitrage = parse(CAT_FOR_XCH)?.arbitrage();
            assert_eq!(arbitrage.offered.xch, 2_000_000_000_000);
            assert_eq!(arbitrage.requested.cats[&SBX], 69_400_000);

            let arbitrage = parse(NFT_FOR_XCH)?.arbitrage();
            assert_eq!(arbitrage.offered.xch, 9_000_000_000_000);
            assert_eq!(arbitrage.requested.nfts, vec![NFT]);

            let arbitrage = parse(REVOCABLE_CAT_FOR_XCH)?.arbitrage();
            assert_eq!(arbitrage.offered.xch, 2);
            assert_eq!(arbitrage.requested.cats[&REVOCABLE_CAT], 5000);

            Ok(())
        }

        /// The offers made by the reference wallet for NFT0s and data layer stores are parsed the
        /// same way it parses them.
        #[test]
        fn test_metadata_singleton_arbitrage() -> anyhow::Result<()> {
            let offer = parse(NFT0_FOR_XCH)?;
            let arbitrage = offer.arbitrage();
            assert_eq!(arbitrage.offered.xch, 100);
            assert_eq!(arbitrage.requested.metadata_singletons, vec![NFT0]);
            assert_eq!(offer.fee()?, 10);
            assert_eq!(offer.offered_coins().fee, 10);
            assert!(offer.offered_coins().nfts.is_empty());

            let arbitrage = parse(XCH_FOR_NFT0)?.arbitrage();
            assert_eq!(arbitrage.requested.xch, 1000);
            assert_eq!(arbitrage.offered.metadata_singletons, vec![NFT0]);
            assert!(arbitrage.offered.nfts.is_empty());

            let mut matched = offer;
            matched.extend(parse(XCH_FOR_NFT0)?)?;
            let net = matched.arbitrage();
            assert!(net.offered.metadata_singletons.is_empty());
            assert!(net.requested.metadata_singletons.is_empty());

            let arbitrage = parse(NFT0_FOR_NFT0)?.arbitrage();
            assert_eq!(arbitrage.requested.metadata_singletons, vec![NFT0]);
            assert_eq!(arbitrage.offered.metadata_singletons, vec![OTHER_NFT0]);

            let arbitrage = parse(NFT0_AND_XCH_FOR_CAT)?.arbitrage();
            assert_eq!(arbitrage.requested.xch, 1000);
            assert_eq!(arbitrage.requested.metadata_singletons, vec![NFT0]);
            assert_eq!(arbitrage.offered.cats[&CAT], 2500);

            let arbitrage = parse(TWO_CATS_FOR_NFT0)?.arbitrage();
            assert_eq!(arbitrage.requested.cats[&CAT], 500);
            assert_eq!(arbitrage.requested.cats[&OTHER_CAT], 400);
            assert_eq!(arbitrage.offered.metadata_singletons, vec![NFT0]);

            Ok(())
        }

        /// The reference wallet's data layer offers update the maker's stores rather than offering
        /// them, and request the taker's stores with a placeholder payment.
        #[test]
        fn test_datalayer_offers() -> anyhow::Result<()> {
            for (offer, stores) in [
                (DL_FOR_DL, vec![STORE]),
                (DL2_FOR_DL2, vec![STORE, OTHER_STORE]),
            ] {
                let offer = parse(offer)?;

                let arbitrage = offer.arbitrage();
                assert_eq!(arbitrage.offered.metadata_singletons, stores);
                assert!(arbitrage.requested.metadata_singletons.is_empty());
                assert_eq!(arbitrage.requested.xch, 0);
                assert_eq!(offer.fee()?, 2_000_000_000_000);

                assert!(offer.offered_coins().metadata_singletons.is_empty());

                for launcher_id in stores {
                    let payments = &offer.requested_payments().metadata_singletons[&launcher_id];
                    assert_eq!(payments.len(), 1);
                    assert_eq!(payments[0].nonce, Bytes32::default());
                    assert_eq!(payments[0].payments.len(), 1);
                    assert_eq!(payments[0].payments[0].puzzle_hash, Bytes32::default());
                    assert_eq!(payments[0].payments[0].amount, 1);

                    let info = offer
                        .asset_info()
                        .metadata_singleton(launcher_id)
                        .expect("missing asset info");
                    assert_eq!(info.metadata_updater_puzzle_hash, ACS_MU_HASH);
                }
            }

            // Once taken, the stores have been updated and there's nothing left to request
            let offer = parse(DL_FOR_DL_TAKEN)?;
            let arbitrage = offer.arbitrage();
            assert!(arbitrage.offered.metadata_singletons.is_empty());
            assert!(arbitrage.requested.metadata_singletons.is_empty());
            assert_eq!(offer.fee()?, 4_000_000_000_000);

            Ok(())
        }

        #[test]
        fn test_old_settlement_payment() -> anyhow::Result<()> {
            for offer in [XCH_FOR_CAT, CAT_FOR_XCH, NFT_FOR_XCH, REVOCABLE_CAT_FOR_XCH]
                .into_iter()
                .chain([NFT0_FOR_XCH, XCH_FOR_NFT0, NFT0_FOR_NFT0])
            {
                for requested in [true, false] {
                    let mut allocator = Allocator::new();
                    let spend_bundle = with_old_settlement(offer, requested)?;

                    assert!(matches!(
                        Offer::from_spend_bundle(&mut allocator, &spend_bundle),
                        Err(DriverError::OldSettlementPayment)
                    ));
                }
            }

            Ok(())
        }
    }

    #[test]
    fn test_duplicate_offered_launchers() -> anyhow::Result<()> {
        use crate::{OptionType, SettlementLayer};

        let mut sim = Simulator::new();
        let mut ctx = SpendContext::new();
        let alice = sim.bls(3);
        let settlement = SETTLEMENT_PAYMENT_HASH.into();
        let mut spends = Spends::new(alice.puzzle_hash);
        spends.add(alice.coin);
        let deltas = spends.apply(
            &mut ctx,
            &[
                Action::mint_empty_royalty_nft(alice.puzzle_hash, 0),
                Action::mint_option(
                    alice.puzzle_hash,
                    100,
                    Id::Xch,
                    1,
                    OptionType::Xch { amount: 1 },
                    1,
                ),
                Action::send(Id::New(0), settlement, 1, Memos::None),
                Action::send(Id::New(1), settlement, 1, Memos::None),
            ],
        )?;
        let outputs = spends.finish_with_keys(
            &mut ctx,
            &deltas,
            Relation::AssertConcurrent,
            &indexmap! { alice.puzzle_hash => alice.pk },
        )?;
        sim.spend_coins(ctx.take(), &[alice.sk])?;

        let mut nft = outputs.nfts[&Id::New(0)];
        let mut option = outputs.options[&Id::New(1)];
        let payment = |ctx: &mut SpendContext, nonce| {
            SettlementLayer.construct_spend(
                ctx,
                SettlementPaymentsSolution::new(vec![NotarizedPayment::new(
                    Bytes32::new([nonce; 32]),
                    vec![Payment::new(settlement, 1, Memos::None)],
                )]),
            )
        };
        for nonce in 1..=3 {
            let spend = payment(&mut ctx, nonce)?;
            nft = nft.spend(&mut ctx, spend)?;
            option = option.spend(&mut ctx, spend)?.unwrap();
        }

        let bundle = SpendBundle::new(ctx.take(), Signature::default());
        sim.new_transaction(bundle.clone())?;
        let offer = Offer::from_spend_bundle(&mut ctx, &bundle)?;
        let coins = offer.offered_coins();
        assert_eq!(coins.nfts[&nft.info.launcher_id].coin, nft.coin);
        assert_eq!(coins.options[&option.info.launcher_id].coin, option.coin);

        // Removing either middle spend leaves two settlement coins for that launcher.
        for index in [2, 3] {
            let mut broken = bundle.clone();
            broken.coin_spends.remove(index);
            assert!(matches!(
                Offer::from_spend_bundle(&mut ctx, &broken),
                Err(DriverError::ConflictingOfferInputs)
            ));
            assert!(matches!(
                Offer::from_input_spend_bundle(
                    &mut ctx,
                    broken,
                    RequestedPayments::new(),
                    AssetInfo::new()
                ),
                Err(DriverError::ConflictingOfferInputs)
            ));
        }

        // Conflicting asset details still take precedence over the duplicate launcher.
        let spend = payment(&mut ctx, 4)?;
        nft.info.royalty_basis_points = 100;
        nft.coin.puzzle_hash = nft.info.puzzle_hash().into();
        let _ = nft.spend(&mut ctx, spend)?;
        option.info.underlying_coin_id = Bytes32::default();
        option.coin.puzzle_hash = option.info.puzzle_hash().into();
        let _ = option.spend(&mut ctx, spend)?;
        for extra in ctx.take() {
            let mut broken = bundle.clone();
            broken.coin_spends.push(extra);
            assert!(matches!(
                Offer::from_spend_bundle(&mut ctx, &broken),
                Err(DriverError::IncompatibleAssetInfo)
            ));
        }
        Ok(())
    }

    #[test]
    fn test_offer_nft_for_nft() -> anyhow::Result<()> {
        let mut sim = Simulator::new();
        let mut ctx = SpendContext::new();

        let alice = sim.bls(2);
        let bob = sim.bls(0);

        let alice_hint = ctx.hint(alice.puzzle_hash)?;
        let bob_hint = ctx.hint(bob.puzzle_hash)?;

        // Mint NFTs
        let mut spends = Spends::new(alice.puzzle_hash);
        spends.add(alice.coin);

        let deltas = spends.apply(
            &mut ctx,
            &[
                Action::mint_empty_royalty_nft(alice.puzzle_hash, 300),
                Action::mint_empty_royalty_nft(bob.puzzle_hash, 300),
                Action::send(Id::New(1), bob.puzzle_hash, 1, bob_hint),
            ],
        )?;

        let outputs = spends.finish_with_keys(
            &mut ctx,
            &deltas,
            Relation::AssertConcurrent,
            &indexmap! { alice.puzzle_hash => alice.pk },
        )?;

        let alice_nft = outputs.nfts[&Id::New(0)];
        let bob_nft = outputs.nfts[&Id::New(1)];

        sim.spend_coins(ctx.take(), slice::from_ref(&alice.sk))?;

        // Make offer
        let mut requested_payments = RequestedPayments::new();
        let mut requested_asset_info = AssetInfo::new();

        requested_payments.nfts.insert(
            bob_nft.info.launcher_id,
            vec![NotarizedPayment::new(
                Offer::nonce(vec![alice_nft.coin.coin_id()]),
                vec![Payment::new(alice.puzzle_hash, 1, alice_hint)],
            )],
        );
        requested_asset_info.insert_nft(
            bob_nft.info.launcher_id,
            NftAssetInfo::new(
                bob_nft.info.metadata,
                bob_nft.info.metadata_updater_puzzle_hash,
                bob_nft.info.royalty_puzzle_hash,
                bob_nft.info.royalty_basis_points,
            ),
        )?;

        let mut spends = Spends::new(alice.puzzle_hash);
        spends.add(alice_nft);

        let deltas = spends.apply(
            &mut ctx,
            &[Action::send(
                Id::Existing(alice_nft.info.launcher_id),
                SETTLEMENT_PAYMENT_HASH.into(),
                1,
                Memos::None,
            )],
        )?;

        spends.conditions.required = spends
            .conditions
            .required
            .extend(requested_payments.assertions(&mut ctx, &requested_asset_info)?);

        spends.finish_with_keys(
            &mut ctx,
            &deltas,
            Relation::AssertConcurrent,
            &indexmap! { alice.puzzle_hash => alice.pk },
        )?;

        let coin_spends = ctx.take();
        let signature = sign_transaction(&coin_spends, &[alice.sk])?;

        let offer = Offer::from_input_spend_bundle(
            &mut ctx,
            SpendBundle::new(coin_spends, signature),
            requested_payments,
            requested_asset_info,
        )?;

        // Take offer
        let mut spends = Spends::new(bob.puzzle_hash);
        spends.add(offer.offered_coins().clone());
        spends.add(bob_nft);

        let deltas = spends.apply(&mut ctx, &offer.requested_payments().actions())?;

        let outputs = spends.finish_with_keys(
            &mut ctx,
            &deltas,
            Relation::AssertConcurrent,
            &indexmap! { bob.puzzle_hash => bob.pk },
        )?;

        let coin_spends = ctx.take();
        let signature = sign_transaction(&coin_spends, &[bob.sk])?;

        let spend_bundle = offer.take(SpendBundle::new(coin_spends, signature));

        sim.new_transaction(spend_bundle)?;

        let final_bob_nft = outputs.nfts[&Id::Existing(alice_nft.info.launcher_id)];
        let final_alice_nft = outputs.nfts[&Id::Existing(bob_nft.info.launcher_id)];

        assert_eq!(final_bob_nft.info.p2_puzzle_hash, bob.puzzle_hash);
        assert_eq!(final_alice_nft.info.p2_puzzle_hash, alice.puzzle_hash);

        Ok(())
    }

    #[test]
    fn test_puzzle_reveal_must_match_puzzle_hash() -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();

        let puzzle = ctx.alloc(&1)?;
        let puzzle = ctx.serialize(&puzzle)?;
        let solution = ctx.serialize(&NodePtr::NIL)?;

        // Both the requested payments (with a parent coin id of zero) and the maker's spends are checked
        for parent_coin_id in [Bytes32::default(), Bytes32::new([1; 32])] {
            let coin = Coin::new(parent_coin_id, Bytes32::new([2; 32]), 1);
            let spend_bundle = SpendBundle::new(
                vec![CoinSpend::new(coin, puzzle.clone(), solution.clone())],
                Signature::default(),
            );

            assert!(matches!(
                Offer::from_spend_bundle(&mut ctx, &spend_bundle),
                Err(DriverError::WrongPuzzleHash)
            ));
        }

        // The maker's own spends are trusted, and may contain placeholders until they're signed
        let coin = Coin::new(Bytes32::new([1; 32]), Bytes32::new([2; 32]), 1);
        let spend_bundle = SpendBundle::new(
            vec![CoinSpend::new(coin, puzzle, solution)],
            Signature::default(),
        );

        Offer::from_input_spend_bundle(
            &mut ctx,
            spend_bundle,
            RequestedPayments::new(),
            AssetInfo::new(),
        )?;

        Ok(())
    }
}
