use chia_protocol::Bytes32;
use chia_puzzle_types::offer::{NotarizedPayment, SettlementPaymentsSolution};
use chia_puzzles::SETTLEMENT_PAYMENT_HASH;
use chia_sdk_types::{
    conditions::AssertPuzzleAnnouncement, payment_assertion, tree_hash_notarized_payment,
};
use clvm_traits::FromClvm;
use clvmr::{Allocator, NodePtr};
use indexmap::IndexMap;

use crate::{
    Action, AssetInfo, CatAssetInfo, CatInfo, CostBudget, DriverError, Id, Layer,
    MetadataSingletonAssetInfo, MetadataSingletonInfo, NftAssetInfo, NftInfo, OfferAmounts,
    OptionAssetInfo, OptionInfo, Puzzle, SettlementLayer, SingletonInfo, SpendContext,
};

/// Extra settlement information needed to recognize assertions during clear signing.
pub(crate) enum SettlementReveal {
    Nft(Bytes32, Option<Bytes32>),
    MetadataSingleton,
    Other,
}

/// Whether a notarized payment of a singleton's settlement coin only pays the singleton itself.
///
/// A singleton always has exactly one child with an odd amount. Even amounts aren't the singleton: NFTs
/// and metadata singletons pay them in XCH, and option contracts wrap them in their own puzzle. An
/// empty notarized payment doesn't pay anything.
pub(crate) fn pays_singleton(notarized_payment: &NotarizedPayment) -> bool {
    matches!(notarized_payment.payments.as_slice(), [payment] if payment.amount % 2 == 1)
}

/// The payments that the maker of an offer requests in return.
///
/// Each payment is a [`NotarizedPayment`], which the taker makes by spending a settlement coin of
/// the asset. The maker's spends assert the puzzle announcements of these payments (see
/// [`RequestedPayments::assertions`]), so the offer can only be taken if they are made. The nonce
/// of a notarized payment is usually [`Offer::nonce`](crate::Offer::nonce) of the offered coins.
#[derive(Debug, Default, Clone)]
pub struct RequestedPayments {
    /// The requested XCH payments.
    pub xch: Vec<NotarizedPayment>,
    /// The requested CAT payments, keyed by asset id.
    pub cats: IndexMap<Bytes32, Vec<NotarizedPayment>>,
    /// The requested NFT payments, keyed by launcher id.
    pub nfts: IndexMap<Bytes32, Vec<NotarizedPayment>>,
    /// The requested option contract payments, keyed by launcher id.
    pub options: IndexMap<Bytes32, Vec<NotarizedPayment>>,
    /// The requested metadata singleton payments (such as for NFT0 NFTs and data layer stores),
    /// keyed by launcher id.
    pub metadata_singletons: IndexMap<Bytes32, Vec<NotarizedPayment>>,
}

impl RequestedPayments {
    /// Creates an empty [`RequestedPayments`].
    pub fn new() -> Self {
        Self::default()
    }

    /// The total requested amounts of XCH and each CAT.
    pub fn amounts(&self) -> OfferAmounts {
        fn total(nps: &[NotarizedPayment]) -> u128 {
            nps.iter()
                .flat_map(|np| np.payments.iter().map(|p| u128::from(p.amount)))
                .sum()
        }

        OfferAmounts {
            xch: total(&self.xch),
            cats: self
                .cats
                .iter()
                .map(|(&asset_id, nps)| (asset_id, total(nps)))
                .collect(),
        }
    }

    /// The payments of a CAT, or of XCH if `asset_id` is `None`.
    pub fn fungible_mut(&mut self, asset_id: Option<Bytes32>) -> &mut Vec<NotarizedPayment> {
        match asset_id {
            Some(asset_id) => self.cats.entry(asset_id).or_default(),
            None => &mut self.xch,
        }
    }

    /// Each XCH and CAT payment, along with its CAT asset id, which is `None` for XCH.
    pub fn fungible(&self) -> impl Iterator<Item = (Option<Bytes32>, &NotarizedPayment)> {
        let xch = self.xch.iter().map(|payment| (None, payment));

        let cats = self.cats.iter().flat_map(|(&asset_id, payments)| {
            payments
                .iter()
                .map(move |payment| (Some(asset_id), payment))
        });

        xch.chain(cats)
    }

    /// The `ASSERT_PUZZLE_ANNOUNCEMENT` conditions that the maker's spends must output, so that the
    /// offer can only be taken if the requested payments are made.
    ///
    /// Returns [`DriverError::MissingAssetInfo`] if a requested CAT or singleton has no asset info, since the puzzle hash of its settlement coin can't be calculated.
    pub fn assertions(
        &self,
        ctx: &mut SpendContext,
        asset_info: &AssetInfo,
    ) -> Result<Vec<AssertPuzzleAnnouncement>, DriverError> {
        let mut assertions = Vec::new();

        for notarized_payment in &self.xch {
            assertions.push(payment_assertion(
                SETTLEMENT_PAYMENT_HASH.into(),
                tree_hash_notarized_payment(ctx, notarized_payment),
            ));
        }

        for (&asset_id, notarized_payments) in &self.cats {
            let puzzle_hash = asset_info.settlement_puzzle_hash(Some(asset_id))?;

            for notarized_payment in notarized_payments {
                assertions.push(payment_assertion(
                    puzzle_hash,
                    tree_hash_notarized_payment(ctx, notarized_payment),
                ));
            }
        }

        for (&launcher_id, notarized_payments) in &self.nfts {
            let info = asset_info
                .nft(launcher_id)
                .ok_or(DriverError::MissingAssetInfo)?;

            let puzzle_hash = NftInfo::new(
                launcher_id,
                info.metadata,
                info.metadata_updater_puzzle_hash,
                None,
                info.royalty_puzzle_hash,
                info.royalty_basis_points,
                SETTLEMENT_PAYMENT_HASH.into(),
            )
            .puzzle_hash()
            .into();

            for notarized_payment in notarized_payments {
                assertions.push(payment_assertion(
                    puzzle_hash,
                    tree_hash_notarized_payment(ctx, notarized_payment),
                ));
            }
        }

        for (&launcher_id, notarized_payments) in &self.options {
            let info = asset_info
                .option(launcher_id)
                .ok_or(DriverError::MissingAssetInfo)?;

            let puzzle_hash = OptionInfo::new(
                launcher_id,
                info.underlying_coin_id,
                info.underlying_delegated_puzzle_hash,
                SETTLEMENT_PAYMENT_HASH.into(),
            )
            .puzzle_hash()
            .into();

            for notarized_payment in notarized_payments {
                assertions.push(payment_assertion(
                    puzzle_hash,
                    tree_hash_notarized_payment(ctx, notarized_payment),
                ));
            }
        }

        for (&launcher_id, notarized_payments) in &self.metadata_singletons {
            let info = asset_info
                .metadata_singleton(launcher_id)
                .ok_or(DriverError::MissingAssetInfo)?;

            let puzzle_hash = info.settlement_info(launcher_id).puzzle_hash().into();

            for notarized_payment in notarized_payments {
                assertions.push(payment_assertion(
                    puzzle_hash,
                    tree_hash_notarized_payment(ctx, notarized_payment),
                ));
            }
        }

        Ok(assertions)
    }

    /// The settle actions that make the requested payments, for the taker to apply with
    /// [`Spends::apply`](crate::Spends::apply).
    pub fn actions(&self) -> Vec<Action> {
        let mut actions = Vec::new();

        for notarized_payment in &self.xch {
            actions.push(Action::settle(Id::Xch, notarized_payment.clone()));
        }

        for (&asset_id, notarized_payments) in &self.cats {
            for notarized_payment in notarized_payments {
                actions.push(Action::settle(
                    Id::Existing(asset_id),
                    notarized_payment.clone(),
                ));
            }
        }

        for (&launcher_id, notarized_payments) in &self.nfts {
            for notarized_payment in notarized_payments {
                actions.push(Action::settle(
                    Id::Existing(launcher_id),
                    notarized_payment.clone(),
                ));
            }
        }

        for (&launcher_id, notarized_payments) in &self.options {
            for notarized_payment in notarized_payments {
                actions.push(Action::settle(
                    Id::Existing(launcher_id),
                    notarized_payment.clone(),
                ));
            }
        }

        for (&launcher_id, notarized_payments) in &self.metadata_singletons {
            for notarized_payment in notarized_payments {
                actions.push(Action::settle(
                    Id::Existing(launcher_id),
                    notarized_payment.clone(),
                ));
            }
        }

        actions
    }

    /// Adds the payments from another [`RequestedPayments`], for example when combining offers.
    pub fn extend(&mut self, other: Self) {
        for payment in other.xch {
            self.xch.push(payment);
        }

        for (asset_id, payments) in other.cats {
            self.cats.entry(asset_id).or_default().extend(payments);
        }

        for (launcher_id, payments) in other.nfts {
            self.nfts.entry(launcher_id).or_default().extend(payments);
        }

        for (launcher_id, payments) in other.options {
            self.options
                .entry(launcher_id)
                .or_default()
                .extend(payments);
        }

        for (launcher_id, payments) in other.metadata_singletons {
            self.metadata_singletons
                .entry(launcher_id)
                .or_default()
                .extend(payments);
        }
    }

    /// Parses the notarized payments of a settlement coin spend from an offer, and adds them.
    ///
    /// The asset info of requested CATs and singletons is added to the [`AssetInfo`]. Returns
    /// [`DriverError::UnsupportedRequestedAsset`] if the puzzle isn't the settlement payments
    /// puzzle, or a CAT, NFT, option contract, or metadata singleton with it as the p2 puzzle, and
    /// [`DriverError::UnsupportedSingletonPayment`] if a notarized payment of a singleton isn't a
    /// single payment with an odd amount, since even amounts don't pay the singleton. No payments are
    /// added if there's an error, but the asset info may have been.
    ///
    /// Returns [`DriverError::CostBudgetExceeded`] if the solution is too large to fit in a block.
    pub fn parse(
        &mut self,
        allocator: &Allocator,
        asset_info: &mut AssetInfo,
        puzzle: Puzzle,
        solution: NodePtr,
    ) -> Result<(), DriverError> {
        self.parse_with_budget(
            allocator,
            asset_info,
            puzzle,
            solution,
            &mut CostBudget::for_runs(1),
        )
    }

    /// Parses the notarized payments like [`parse`](Self::parse), and charges them to the budget. All of the payments
    /// that an offer requests are made in the same block.
    pub(crate) fn parse_with_budget(
        &mut self,
        allocator: &Allocator,
        asset_info: &mut AssetInfo,
        puzzle: Puzzle,
        solution: NodePtr,
        budget: &mut CostBudget,
    ) -> Result<(), DriverError> {
        budget.charge_copied(allocator, solution)?;

        // Each payment is a coin that the settlement payments puzzle creates.
        for (_nonce, payments) in Vec::<(NodePtr, Vec<NodePtr>)>::from_clvm(allocator, solution)? {
            budget.charge_created_coins(payments.len())?;
        }

        let mut parsed = Self::new();
        parsed.parse_settlement(allocator, asset_info, puzzle, solution)?;

        let pays_singletons = parsed
            .nfts
            .values()
            .chain(parsed.options.values())
            .chain(parsed.metadata_singletons.values())
            .all(|payments| !payments.is_empty() && payments.iter().all(pays_singleton));

        if !pays_singletons {
            return Err(DriverError::UnsupportedSingletonPayment);
        }

        self.extend(parsed);

        Ok(())
    }

    /// Parses requested payments and identifies settlements needing extra clear-signing data. The solution must already
    /// be limited, since many payments can share nodes.
    pub(crate) fn parse_settlement(
        &mut self,
        allocator: &Allocator,
        asset_info: &mut AssetInfo,
        puzzle: Puzzle,
        solution: NodePtr,
    ) -> Result<SettlementReveal, DriverError> {
        let mut reveal = SettlementReveal::Other;

        let notarized_payments =
            SettlementPaymentsSolution::from_clvm(allocator, solution)?.notarized_payments;

        if SettlementLayer::parse_puzzle(allocator, puzzle)?.is_some() {
            self.xch.extend(notarized_payments);
        } else if let Some((cat, _)) = CatInfo::parse(allocator, puzzle)?
            && cat.p2_puzzle_hash == SETTLEMENT_PAYMENT_HASH.into()
        {
            self.cats
                .entry(cat.asset_id)
                .or_default()
                .extend(notarized_payments);

            let info = CatAssetInfo::new(cat.hidden_puzzle_hash);
            asset_info.insert_cat(cat.asset_id, info)?;
        } else if let Some((nft, _)) = NftInfo::parse(allocator, puzzle)?
            && nft.p2_puzzle_hash == SETTLEMENT_PAYMENT_HASH.into()
        {
            self.nfts
                .entry(nft.launcher_id)
                .or_default()
                .extend(notarized_payments);

            let info = NftAssetInfo::new(
                nft.metadata,
                nft.metadata_updater_puzzle_hash,
                nft.royalty_puzzle_hash,
                nft.royalty_basis_points,
            );
            asset_info.insert_nft(nft.launcher_id, info)?;

            reveal = SettlementReveal::Nft(nft.launcher_id, nft.current_owner);
        } else if let Some((option, _)) = OptionInfo::parse(allocator, puzzle)?
            && option.p2_puzzle_hash == SETTLEMENT_PAYMENT_HASH.into()
        {
            self.options
                .entry(option.launcher_id)
                .or_default()
                .extend(notarized_payments);

            let info = OptionAssetInfo::new(
                option.underlying_coin_id,
                option.underlying_delegated_puzzle_hash,
            );
            asset_info.insert_option(option.launcher_id, info)?;
        } else if let Some((singleton, _)) = MetadataSingletonInfo::parse(allocator, puzzle)?
            && singleton.p2_puzzle_hash == SETTLEMENT_PAYMENT_HASH.into()
        {
            self.metadata_singletons
                .entry(singleton.launcher_id)
                .or_default()
                .extend(notarized_payments);

            let info = MetadataSingletonAssetInfo::new(
                singleton.metadata,
                singleton.metadata_updater_puzzle_hash,
            );
            asset_info.insert_metadata_singleton(singleton.launcher_id, info)?;
            reveal = SettlementReveal::MetadataSingleton;
        } else {
            return Err(DriverError::UnsupportedRequestedAsset);
        }

        Ok(reveal)
    }
}

#[cfg(test)]
mod tests {
    use chia_puzzle_types::{Memos, offer::Payment};
    use chia_puzzles::NFT_METADATA_UPDATER_DEFAULT_HASH;
    use chia_sdk_types::puzzles::SettlementPayment;
    use rstest::rstest;

    use crate::HashedPtr;

    use super::*;

    #[test]
    fn test_unsupported_requested_assets_are_rejected() -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();

        let solution = ctx.alloc(&SettlementPaymentsSolution::new(vec![]))?;
        let settlement = ctx.alloc_mod::<SettlementPayment>()?;
        let unknown = ctx.alloc(&1)?;
        let asset_id = Bytes32::new([1; 32]);

        // A CAT sent to the settlement puzzle is supported
        let cat = CatInfo::new(asset_id, None, SETTLEMENT_PAYMENT_HASH.into())
            .construct_puzzle(&mut ctx, settlement)?;

        // A CAT with any other inner puzzle isn't a requested payment
        let unknown_cat = CatInfo::new(asset_id, None, ctx.tree_hash(unknown).into())
            .construct_puzzle(&mut ctx, unknown)?;

        let mut requested_payments = RequestedPayments::new();
        let mut asset_info = AssetInfo::new();

        let puzzle = Puzzle::parse(&ctx, cat);
        requested_payments.parse(&ctx, &mut asset_info, puzzle, solution)?;
        assert!(requested_payments.cats.contains_key(&asset_id));

        for puzzle in [unknown, unknown_cat] {
            let puzzle = Puzzle::parse(&ctx, puzzle);

            assert!(matches!(
                requested_payments.parse(&ctx, &mut asset_info, puzzle, solution),
                Err(DriverError::UnsupportedRequestedAsset)
            ));
        }

        Ok(())
    }

    /// Only an odd amount pays the singleton itself. Even amounts wouldn't, but they'd be listed as
    /// payments of the singleton and left out of [`RequestedPayments::amounts`]. The singleton would also be listed
    /// if there were no payments.
    #[rstest]
    fn test_singleton_payment_amounts(
        #[values(&[], &[1], &[3], &[0], &[2], &[1, 2], &[2, 1], &[1, 1])] amounts: &[u64],
    ) -> anyhow::Result<()> {
        let mut ctx = SpendContext::new();

        let launcher_id = Bytes32::new([1; 32]);
        let settlement = ctx.alloc_mod::<SettlementPayment>()?;

        let nft = NftInfo::new(
            launcher_id,
            HashedPtr::NIL,
            NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
            None,
            Bytes32::default(),
            300,
            SETTLEMENT_PAYMENT_HASH.into(),
        )
        .into_layers(settlement)
        .construct_puzzle(&mut ctx)?;

        let option = OptionInfo::new(
            launcher_id,
            Bytes32::new([2; 32]),
            Bytes32::new([3; 32]),
            SETTLEMENT_PAYMENT_HASH.into(),
        )
        .into_layers(settlement)
        .construct_puzzle(&mut ctx)?;

        let metadata_singleton = MetadataSingletonInfo::new(
            launcher_id,
            HashedPtr::NIL,
            NFT_METADATA_UPDATER_DEFAULT_HASH.into(),
            SETTLEMENT_PAYMENT_HASH.into(),
        )
        .into_layers(settlement)
        .construct_puzzle(&mut ctx)?;

        let cat = CatInfo::new(launcher_id, None, SETTLEMENT_PAYMENT_HASH.into())
            .construct_puzzle(&mut ctx, settlement)?;

        let payments = amounts
            .iter()
            .map(|&amount| Payment::new(Bytes32::new([4; 32]), amount, Memos::None))
            .collect();
        let solution = ctx.alloc(&SettlementPaymentsSolution::new(vec![
            NotarizedPayment::new(Bytes32::default(), payments),
        ]))?;
        let no_payments = ctx.alloc(&SettlementPaymentsSolution::new(vec![]))?;

        let notarized_payment = |amount| {
            let payment = Payment::new(Bytes32::new([4; 32]), amount, Memos::None);
            NotarizedPayment::new(Bytes32::default(), vec![payment])
        };
        let valid = ctx.alloc(&SettlementPaymentsSolution::new(vec![notarized_payment(1)]))?;
        let partly_valid = ctx.alloc(&SettlementPaymentsSolution::new(vec![
            notarized_payment(1),
            notarized_payment(2),
        ]))?;

        let parse = |puzzle, solution| {
            let puzzle = Puzzle::parse(&ctx, puzzle);
            let mut requested_payments = RequestedPayments::new();
            let result = requested_payments.parse(&ctx, &mut AssetInfo::new(), puzzle, solution);
            (requested_payments, result)
        };

        for puzzle in [nft, option, metadata_singleton] {
            let (requested_payments, result) = parse(puzzle, solution);
            let count = requested_payments.nfts.len()
                + requested_payments.options.len()
                + requested_payments.metadata_singletons.len();

            if matches!(amounts, [1 | 3]) {
                result?;
                assert_eq!(count, 1);
            } else {
                assert!(matches!(
                    result,
                    Err(DriverError::UnsupportedSingletonPayment)
                ));
                assert_eq!(count, 0);
            }

            assert!(matches!(
                parse(puzzle, no_payments).1,
                Err(DriverError::UnsupportedSingletonPayment)
            ));

            // Every notarized payment is checked, and the ones from before are kept if there's an error
            let (mut requested_payments, result) = parse(puzzle, valid);
            result?;
            assert!(matches!(
                requested_payments.parse(
                    &ctx,
                    &mut AssetInfo::new(),
                    Puzzle::parse(&ctx, puzzle),
                    partly_valid
                ),
                Err(DriverError::UnsupportedSingletonPayment)
            ));
            let count = requested_payments
                .nfts
                .values()
                .chain(requested_payments.options.values())
                .chain(requested_payments.metadata_singletons.values())
                .map(Vec::len)
                .sum::<usize>();
            assert_eq!(count, 1);
        }

        // Fungible assets can be paid in any amount
        for puzzle in [settlement, cat] {
            parse(puzzle, solution).1?;
            parse(puzzle, no_payments).1?;
        }

        Ok(())
    }
}
