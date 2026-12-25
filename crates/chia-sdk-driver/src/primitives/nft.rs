use chia_protocol::{Bytes32, Coin};
use chia_puzzle_types::{
    LineageProof, Proof,
    nft::{NftOwnershipLayerSolution, NftStateLayerSolution},
    offer::{NotarizedPayment, SettlementPaymentsSolution},
    singleton::SingletonSolution,
};
use chia_puzzles::SETTLEMENT_PAYMENT_HASH;
use chia_sdk_types::{
    Conditions,
    conditions::{TradePrice, TransferNft},
    tree_hash_ptr,
};
use chia_sha2::Sha256;
use clvm_traits::{ToClvm, clvm_list};
use clvmr::{Allocator, NodePtr};

use crate::{
    CostBudget, DriverError, HashedPtr, Layer, Puzzle, SettlementLayer, Singleton, SingletonInfo,
    Spend, SpendContext, SpendWithConditions,
};

mod metadata_update;
mod nft_info;
mod nft_launcher;
mod nft_mint;

pub use metadata_update::*;
pub use nft_info::*;
pub use nft_mint::*;

/// Contains all information needed to spend the outer puzzles of NFT coins.
/// The [`NftInfo`] is used to construct the puzzle, but the [`Proof`] is needed for the solution.
///
/// The only thing missing to create a valid coin spend is the inner puzzle and solution.
/// However, this is handled separately to provide as much flexibility as possible.
///
/// This type should contain all of the information you need to store in a database for later.
/// As long as you can figure out what puzzle the p2 puzzle hash corresponds to and spend it,
/// you have enough information to spend the NFT coin.
///
/// # Example
///
/// Mint an NFT and transfer it to a new owner:
///
/// ```
/// use chia_protocol::Bytes32;
/// use chia_puzzle_types::nft::NftMetadata;
/// use chia_sdk_driver::{Launcher, NftMint, SpendContext, StandardLayer};
/// use chia_sdk_test::Simulator;
/// use chia_sdk_types::Conditions;
///
/// let mut sim = Simulator::new();
/// let ctx = &mut SpendContext::new();
///
/// let alice = sim.bls(1);
/// let alice_p2 = StandardLayer::new(alice.pk);
///
/// // Mint an NFT owned by Alice with a 3% royalty paid to her puzzle hash.
/// let metadata = ctx.alloc_hashed(&NftMetadata::default())?;
/// let mint = NftMint::new(metadata, alice.puzzle_hash, 300, None);
/// let (mint_nft, nft) = Launcher::new(alice.coin.coin_id(), 1).mint_nft(ctx, &mint)?;
/// alice_p2.spend(ctx, alice.coin, mint_nft)?;
/// sim.spend_coins(ctx.take(), &[alice.sk.clone()])?;
///
/// assert_eq!(nft.info.p2_puzzle_hash, alice.puzzle_hash);
/// assert_eq!(nft.info.royalty_basis_points, 300);
/// assert!(sim.coin_state(nft.coin.coin_id()).is_some());
///
/// // Transfer the NFT to Bob.
/// let bob_puzzle_hash = Bytes32::new([1; 32]);
/// let nft = nft.transfer(ctx, &alice_p2, bob_puzzle_hash, Conditions::new())?;
/// sim.spend_coins(ctx.take(), &[alice.sk])?;
///
/// assert_eq!(nft.info.p2_puzzle_hash, bob_puzzle_hash);
/// assert!(sim.coin_state(nft.coin.coin_id()).is_some());
/// # Ok::<(), anyhow::Error>(())
/// ```
pub type Nft = Singleton<NftInfo>;

impl Nft {
    /// Creates a new [`Nft`] that represents a child of this one.
    pub fn child(
        &self,
        p2_puzzle_hash: Bytes32,
        current_owner: Option<Bytes32>,
        metadata: HashedPtr,
        amount: u64,
    ) -> Nft {
        self.child_with(
            NftInfo {
                metadata,
                current_owner,
                p2_puzzle_hash,
                ..self.info
            },
            amount,
        )
    }

    /// Spends this NFT coin with the provided inner spend.
    /// The spend is added to the [`SpendContext`] for convenience.
    ///
    /// Returns the child [`Nft`], which is inferred from the inner spend's conditions with
    /// [`NftInfo::child_from_p2_spend`]. Returns [`DriverError::MissingChild`] if the inner
    /// spend doesn't create an odd-amount coin.
    pub fn spend(&self, ctx: &mut SpendContext, inner_spend: Spend) -> Result<Self, DriverError> {
        let layers = self.info.into_layers(inner_spend.puzzle);

        let spend = layers.construct_spend(
            ctx,
            SingletonSolution {
                lineage_proof: self.proof,
                amount: self.coin.amount,
                inner_solution: NftStateLayerSolution {
                    inner_solution: NftOwnershipLayerSolution {
                        inner_solution: inner_spend.solution,
                    },
                },
            },
        )?;

        ctx.spend(self.coin, spend)?;

        let (info, create_coin) = self.info.child_from_p2_spend(ctx, inner_spend)?;

        Ok(self.child_with(info, create_coin.amount))
    }

    /// Spends this NFT coin with a [`Layer`] that supports [`SpendWithConditions`].
    /// This is a building block for built in spend methods, but can also be used to spend
    /// NFTs with conditions more easily.
    ///
    /// However, if you need full flexibility of the inner spend, you can use [`Nft::spend`] instead.
    pub fn spend_with<I>(
        &self,
        ctx: &mut SpendContext,
        inner: &I,
        conditions: Conditions,
    ) -> Result<Self, DriverError>
    where
        I: SpendWithConditions,
    {
        let inner_spend = inner.spend_with_conditions(ctx, conditions)?;
        self.spend(ctx, inner_spend)
    }

    /// Transfers this NFT coin to a new p2 puzzle hash and runs the metadata updater with the
    /// provided spend, such as one from [`MetadataUpdate::spend`].
    ///
    /// The child is hinted with the new p2 puzzle hash. The current owner is left unchanged.
    ///
    /// Returns [`DriverError::MetadataNotUpdated`] if the default metadata updater would ignore the
    /// update. See [`MetadataUpdate`].
    ///
    /// This spend requires a [`Layer`] that supports [`SpendWithConditions`]. If it doesn't, you can
    /// use [`Nft::spend_with`] instead.
    pub fn transfer_with_metadata<I>(
        self,
        ctx: &mut SpendContext,
        inner: &I,
        p2_puzzle_hash: Bytes32,
        metadata_update: Spend,
        extra_conditions: Conditions,
    ) -> Result<Nft, DriverError>
    where
        I: SpendWithConditions,
    {
        run_new_metadata_update(
            ctx,
            self.info.metadata,
            self.info.metadata_updater_puzzle_hash,
            metadata_update,
        )?;

        let memos = ctx.hint(p2_puzzle_hash)?;

        self.spend_with(
            ctx,
            inner,
            extra_conditions
                .create_coin(p2_puzzle_hash, self.coin.amount, memos)
                .update_nft_metadata(metadata_update.puzzle, metadata_update.solution),
        )
    }

    /// Transfers this NFT coin to a new p2 puzzle hash.
    ///
    /// The child is hinted with the new p2 puzzle hash. The current owner is left unchanged,
    /// so use [`Nft::assign_owner`] if you also need to unassign or change it.
    ///
    /// This spend requires a [`Layer`] that supports [`SpendWithConditions`]. If it doesn't, you can
    /// use [`Nft::spend_with`] instead.
    pub fn transfer<I>(
        self,
        ctx: &mut SpendContext,
        inner: &I,
        p2_puzzle_hash: Bytes32,
        extra_conditions: Conditions,
    ) -> Result<Nft, DriverError>
    where
        I: SpendWithConditions,
    {
        let memos = ctx.hint(p2_puzzle_hash)?;

        self.spend_with(
            ctx,
            inner,
            extra_conditions.create_coin(p2_puzzle_hash, self.coin.amount, memos),
        )
    }

    /// Transfers this NFT coin to the settlement puzzle hash and runs the transfer program to
    /// remove the assigned owner and reveal the trade prices for the offer.
    ///
    /// # Panics
    ///
    /// Panics if the assignment returns conditions, which can't happen because the owner is removed.
    ///
    /// This spend requires a [`Layer`] that supports [`SpendWithConditions`]. If it doesn't, you can
    /// use [`Nft::spend_with`] instead.
    pub fn lock_settlement<I>(
        self,
        ctx: &mut SpendContext,
        inner: &I,
        trade_prices: Vec<TradePrice>,
        extra_conditions: Conditions,
    ) -> Result<Nft, DriverError>
    where
        I: SpendWithConditions,
    {
        let transfer_condition = TransferNft::new(None, trade_prices, None);

        let (conditions, nft) = self.assign_owner(
            ctx,
            inner,
            SETTLEMENT_PAYMENT_HASH.into(),
            transfer_condition,
            extra_conditions,
        )?;

        assert_eq!(conditions.len(), 0);

        Ok(nft)
    }

    /// Spends this NFT with the settlement puzzle as its inner puzzle, with the provided notarized
    /// payments. This only works if the NFT has been locked in an offer already.
    pub fn unlock_settlement(
        self,
        ctx: &mut SpendContext,
        notarized_payments: Vec<NotarizedPayment>,
    ) -> Result<Nft, DriverError> {
        let inner_spend = SettlementLayer
            .construct_spend(ctx, SettlementPaymentsSolution { notarized_payments })?;

        self.spend(ctx, inner_spend)
    }

    /// Transfers this NFT coin to a new p2 puzzle hash and runs the transfer program.
    ///
    /// This will return the conditions that must be emitted by the singleton you're assigning the NFT to.
    /// The singleton must be spent in the same spend bundle as the NFT spend and emit these conditions.
    ///
    /// However, if the NFT is being unassigned, there is no singleton spend and the conditions are empty.
    ///
    /// This spend requires a [`Layer`] that supports [`SpendWithConditions`]. If it doesn't, you can
    /// use [`Nft::spend_with`] instead.
    pub fn assign_owner<I>(
        self,
        ctx: &mut SpendContext,
        inner: &I,
        p2_puzzle_hash: Bytes32,
        transfer_condition: TransferNft,
        extra_conditions: Conditions,
    ) -> Result<(Conditions, Nft), DriverError>
    where
        I: SpendWithConditions,
    {
        let launcher_id = transfer_condition.launcher_id;

        let assignment_conditions = if launcher_id.is_some() {
            Conditions::new()
                .assert_puzzle_announcement(assignment_puzzle_announcement_id(
                    self.coin.puzzle_hash,
                    &transfer_condition,
                ))
                .create_puzzle_announcement(self.info.launcher_id.into())
        } else {
            Conditions::new()
        };

        let memos = ctx.hint(p2_puzzle_hash)?;

        let child = self.spend_with(
            ctx,
            inner,
            extra_conditions
                .create_coin(p2_puzzle_hash, self.coin.amount, memos)
                .with(transfer_condition),
        )?;

        Ok((assignment_conditions, child))
    }

    /// Parses the child of an [`Nft`] from the parent coin spend.
    ///
    /// This can be used to construct a valid spendable [`Nft`] for a hinted coin.
    /// You simply need to look up the parent coin's spend, parse the child, and
    /// ensure it matches the hinted coin.
    ///
    /// This will automatically run the transfer program or metadata updater, if
    /// they are revealed in the p2 spend's output conditions. This way the returned
    /// [`Nft`] will have the correct owner (if present) and metadata.
    ///
    /// Returns [`None`] if the parent is not an NFT, and [`DriverError::MissingChild`]
    /// if the parent was spent without creating an odd-amount child.
    ///
    /// # Example
    ///
    /// ```
    /// use chia_puzzle_types::nft::NftMetadata;
    /// use chia_sdk_driver::{Launcher, Nft, NftMint, Puzzle, SpendContext, StandardLayer};
    /// use chia_sdk_test::Simulator;
    /// use chia_sdk_types::Conditions;
    ///
    /// let mut sim = Simulator::new();
    /// let ctx = &mut SpendContext::new();
    ///
    /// let alice = sim.bls(1);
    /// let alice_p2 = StandardLayer::new(alice.pk);
    ///
    /// let metadata = ctx.alloc_hashed(&NftMetadata::default())?;
    /// let mint = NftMint::new(metadata, alice.puzzle_hash, 300, None);
    /// let (mint_nft, nft) = Launcher::new(alice.coin.coin_id(), 1).mint_nft(ctx, &mint)?;
    /// alice_p2.spend(ctx, alice.coin, mint_nft)?;
    /// let child = nft.transfer(ctx, &alice_p2, alice.puzzle_hash, Conditions::new())?;
    /// sim.spend_coins(ctx.take(), &[alice.sk])?;
    ///
    /// // Look up the parent's spend and parse the child NFT from it.
    /// let parent_spend = sim.coin_spend(nft.coin.coin_id()).unwrap();
    /// let parent_puzzle = ctx.alloc(&parent_spend.puzzle_reveal)?;
    /// let parent_puzzle = Puzzle::parse(ctx, parent_puzzle);
    /// let parent_solution = ctx.alloc(&parent_spend.solution)?;
    ///
    /// let parsed = Nft::parse_child(ctx, nft.coin, parent_puzzle, parent_solution)?
    ///     .expect("the parent is an NFT");
    /// assert_eq!(parsed, child);
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    pub fn parse_child(
        allocator: &mut Allocator,
        parent_coin: Coin,
        parent_puzzle: Puzzle,
        parent_solution: NodePtr,
    ) -> Result<Option<Self>, DriverError> {
        Self::parse_child_with_transfer(
            allocator,
            parent_coin,
            parent_puzzle,
            parent_solution,
            &mut CostBudget::unmetered(),
        )
        .map(|parsed| parsed.map(|(nft, _)| nft))
    }

    pub(crate) fn parse_child_with_transfer(
        allocator: &mut Allocator,
        parent_coin: Coin,
        parent_puzzle: Puzzle,
        parent_solution: NodePtr,
        budget: &mut CostBudget,
    ) -> Result<Option<(Self, Option<TransferNft>)>, DriverError> {
        let Some((parent_info, p2_puzzle)) = NftInfo::parse(allocator, parent_puzzle)? else {
            return Ok(None);
        };

        let p2_solution =
            StandardNftLayers::<HashedPtr, Puzzle>::parse_solution(allocator, parent_solution)?
                .inner_solution
                .inner_solution
                .inner_solution;

        let (info, create_coin, transfer) = parent_info.child_and_transfer_from_p2_spend(
            allocator,
            Spend::new(p2_puzzle.ptr(), p2_solution),
            budget,
        )?;

        let nft = Self {
            coin: Coin::new(
                parent_coin.coin_id(),
                info.puzzle_hash().into(),
                create_coin.amount,
            ),
            proof: Proof::Lineage(LineageProof {
                parent_parent_coin_info: parent_coin.parent_coin_info,
                parent_inner_puzzle_hash: parent_info.inner_puzzle_hash().into(),
                parent_amount: parent_coin.amount,
            }),
            info,
        };

        Ok(Some((nft, transfer)))
    }

    /// Parses an [`Nft`] and its p2 spend from a coin spend.
    ///
    /// If the puzzle is not an NFT, this will return [`None`] instead of an error.
    /// However, if the puzzle should have been an NFT but had a parsing error, this will return an error.
    pub fn parse(
        allocator: &Allocator,
        coin: Coin,
        puzzle: Puzzle,
        solution: NodePtr,
    ) -> Result<Option<(Self, Puzzle, NodePtr)>, DriverError> {
        let Some((nft_info, p2_puzzle)) = NftInfo::parse(allocator, puzzle)? else {
            return Ok(None);
        };

        let solution = StandardNftLayers::<HashedPtr, Puzzle>::parse_solution(allocator, solution)?;

        let p2_solution = solution.inner_solution.inner_solution.inner_solution;

        Ok(Some((
            Self::new(coin, solution.lineage_proof, nft_info),
            p2_puzzle,
            p2_solution,
        )))
    }
}

/// Calculates the id of the puzzle announcement that an NFT creates when its ownership layer
/// processes the given [`TransferNft`] condition.
///
/// This is the hash of `nft_full_puzzle_hash`, the `0xad4c` prefix, and the tree hash of the
/// condition's launcher id, trade prices, and singleton inner puzzle hash. The new owner
/// singleton must assert this announcement, and must also create a puzzle announcement of the
/// NFT's launcher id for the NFT's transfer program to assert. See [`Nft::assign_owner`].
pub fn assignment_puzzle_announcement_id(
    nft_full_puzzle_hash: Bytes32,
    new_nft_owner: &TransferNft,
) -> Bytes32 {
    let mut allocator = Allocator::new();

    let new_nft_owner_args = clvm_list!(
        new_nft_owner.launcher_id,
        &new_nft_owner.trade_prices,
        new_nft_owner.singleton_inner_puzzle_hash
    )
    .to_clvm(&mut allocator)
    .unwrap();

    let mut hasher = Sha256::new();
    hasher.update(nft_full_puzzle_hash);
    hasher.update([0xad, 0x4c]);
    hasher.update(tree_hash_ptr(&allocator, new_nft_owner_args));

    Bytes32::new(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use std::slice;

    use crate::{IntermediateLauncher, Launcher, NftMint, SingletonInfo, StandardLayer};

    use super::*;

    use chia_puzzle_types::nft::NftMetadata;
    use chia_sdk_test::Simulator;
    use clvm_utils::ToTreeHash;

    #[test]
    fn test_nft_transfer() -> anyhow::Result<()> {
        let mut sim = Simulator::new();
        let ctx = &mut SpendContext::new();

        let alice = sim.bls(2);
        let alice_p2 = StandardLayer::new(alice.pk);

        let (create_did, did) =
            Launcher::new(alice.coin.coin_id(), 1).create_simple_did(ctx, &alice_p2)?;
        alice_p2.spend(ctx, alice.coin, create_did)?;

        let metadata = ctx.alloc_hashed(&NftMetadata::default())?;

        let mint = NftMint::new(
            metadata,
            alice.puzzle_hash,
            300,
            Some(TransferNft::new(
                Some(did.info.launcher_id),
                Vec::new(),
                Some(did.info.inner_puzzle_hash().into()),
            )),
        );

        let (mint_nft, nft) = IntermediateLauncher::new(did.coin.coin_id(), 0, 1)
            .create(ctx)?
            .mint_nft(ctx, &mint)?;
        let _did = did.update(ctx, &alice_p2, mint_nft)?;
        let _nft = nft.transfer(ctx, &alice_p2, alice.puzzle_hash, Conditions::new())?;

        sim.spend_coins(ctx.take(), &[alice.sk])?;

        Ok(())
    }

    #[test]
    fn test_nft_lineage() -> anyhow::Result<()> {
        let mut sim = Simulator::new();
        let ctx = &mut SpendContext::new();

        let alice = sim.bls(2);
        let alice_p2 = StandardLayer::new(alice.pk);

        let (create_did, did) =
            Launcher::new(alice.coin.coin_id(), 1).create_simple_did(ctx, &alice_p2)?;
        alice_p2.spend(ctx, alice.coin, create_did)?;

        let metadata = ctx.alloc_hashed(&NftMetadata::default())?;

        let mint = NftMint::new(
            metadata,
            alice.puzzle_hash,
            300,
            Some(TransferNft::new(
                Some(did.info.launcher_id),
                Vec::new(),
                Some(did.info.inner_puzzle_hash().into()),
            )),
        );

        let (mint_nft, mut nft) = IntermediateLauncher::new(did.coin.coin_id(), 0, 1)
            .create(ctx)?
            .mint_nft(ctx, &mint)?;

        let mut did = did.update(ctx, &alice_p2, mint_nft)?;

        sim.spend_coins(ctx.take(), slice::from_ref(&alice.sk))?;

        for i in 0..5 {
            let transfer_condition = TransferNft::new(
                Some(did.info.launcher_id),
                Vec::new(),
                Some(did.info.inner_puzzle_hash().into()),
            );

            let (spend_nft, new_nft) = nft.assign_owner(
                ctx,
                &alice_p2,
                alice.puzzle_hash,
                if i % 2 == 0 {
                    transfer_condition
                } else {
                    TransferNft::new(None, Vec::new(), None)
                },
                Conditions::new(),
            )?;

            nft = new_nft;
            did = did.update(ctx, &alice_p2, spend_nft)?;
        }

        sim.spend_coins(ctx.take(), &[alice.sk])?;

        Ok(())
    }

    #[test]
    fn test_nft_metadata_update() -> anyhow::Result<()> {
        let mut sim = Simulator::new();
        let ctx = &mut SpendContext::new();

        let alice = sim.bls(2);
        let alice_p2 = StandardLayer::new(alice.pk);

        let (create_did, did) =
            Launcher::new(alice.coin.coin_id(), 1).create_simple_did(ctx, &alice_p2)?;
        alice_p2.spend(ctx, alice.coin, create_did)?;

        let metadata = ctx.alloc_hashed(&NftMetadata {
            data_uris: vec!["example.com".to_string()],
            data_hash: Some(Bytes32::default()),
            ..Default::default()
        })?;

        let mint = NftMint::new(
            metadata,
            alice.puzzle_hash,
            300,
            Some(TransferNft::new(
                Some(did.info.launcher_id),
                Vec::new(),
                Some(did.info.inner_puzzle_hash().into()),
            )),
        );

        let (mint_nft, nft) = IntermediateLauncher::new(did.coin.coin_id(), 0, 1)
            .create(ctx)?
            .mint_nft(ctx, &mint)?;
        let _did = did.update(ctx, &alice_p2, mint_nft)?;

        let metadata_update = MetadataUpdate {
            kind: UriKind::Data,
            uri: "another.com".to_string(),
        }
        .spend(ctx)?;

        let mismatched_updater = ctx.alloc(&())?;
        let error = run_metadata_updater(
            ctx,
            &nft.info.metadata,
            nft.info.metadata_updater_puzzle_hash,
            mismatched_updater,
            metadata_update.solution,
        )
        .expect_err("metadata updater puzzle hash should not match");
        assert!(matches!(
            error,
            DriverError::MetadataUpdaterPuzzleHashMismatch
        ));

        // There's no list of license URIs in the metadata for the updater to prepend to.
        let ignored_update = MetadataUpdate {
            kind: UriKind::License,
            uri: "license.com".to_string(),
        }
        .spend(ctx)?;
        assert!(matches!(
            nft.transfer_with_metadata(
                ctx,
                &alice_p2,
                alice.puzzle_hash,
                ignored_update,
                Conditions::new(),
            ),
            Err(DriverError::MetadataNotUpdated)
        ));

        let parent_nft = nft;
        let nft = nft.transfer_with_metadata(
            ctx,
            &alice_p2,
            alice.puzzle_hash,
            metadata_update,
            Conditions::new(),
        )?;

        assert_eq!(
            nft.info.metadata.tree_hash(),
            NftMetadata {
                data_uris: vec!["another.com".to_string(), "example.com".to_string()],
                data_hash: Some(Bytes32::default()),
                ..Default::default()
            }
            .tree_hash()
        );

        let child_nft = nft;
        let _nft = nft.transfer(ctx, &alice_p2, alice.puzzle_hash, Conditions::new())?;

        sim.spend_coins(ctx.take(), &[alice.sk])?;

        // Ensure that the metadata update can be parsed.
        let parent_puzzle = sim
            .puzzle_reveal(parent_nft.coin.coin_id())
            .expect("missing puzzle");

        let parent_solution = sim
            .solution(parent_nft.coin.coin_id())
            .expect("missing solution");

        let parent_puzzle = parent_puzzle.to_clvm(ctx)?;
        let parent_puzzle = Puzzle::parse(ctx, parent_puzzle);
        let parent_solution = parent_solution.to_clvm(ctx)?;

        let new_child_nft = Nft::parse_child(ctx, parent_nft.coin, parent_puzzle, parent_solution)?
            .expect("child is not an NFT");

        assert_eq!(new_child_nft, child_nft);

        Ok(())
    }

    #[test]
    fn test_parse_nft() -> anyhow::Result<()> {
        let mut sim = Simulator::new();
        let ctx = &mut SpendContext::new();

        let alice = sim.bls(2);
        let alice_p2 = StandardLayer::new(alice.pk);

        let (create_did, did) =
            Launcher::new(alice.coin.coin_id(), 1).create_simple_did(ctx, &alice_p2)?;
        alice_p2.spend(ctx, alice.coin, create_did)?;

        let mut metadata = NftMetadata::default();
        metadata.data_uris.push("example.com".to_string());

        let metadata = ctx.alloc_hashed(&metadata)?;

        let (mint_nft, nft) = IntermediateLauncher::new(did.coin.coin_id(), 0, 1)
            .create(ctx)?
            .mint_nft(
                ctx,
                &NftMint::new(
                    metadata,
                    alice.puzzle_hash,
                    300,
                    Some(TransferNft::new(
                        Some(did.info.launcher_id),
                        Vec::new(),
                        Some(did.info.inner_puzzle_hash().into()),
                    )),
                ),
            )?;
        let _did = did.update(ctx, &alice_p2, mint_nft)?;

        let parent_coin = nft.coin;
        let expected_nft = nft.transfer(ctx, &alice_p2, alice.puzzle_hash, Conditions::new())?;

        sim.spend_coins(ctx.take(), &[alice.sk])?;

        let mut allocator = Allocator::new();

        let puzzle_reveal = sim
            .puzzle_reveal(parent_coin.coin_id())
            .expect("missing puzzle")
            .to_clvm(&mut allocator)?;

        let solution = sim
            .solution(parent_coin.coin_id())
            .expect("missing solution")
            .to_clvm(&mut allocator)?;

        let puzzle = Puzzle::parse(&allocator, puzzle_reveal);

        let nft = Nft::parse_child(&mut allocator, parent_coin, puzzle, solution)?
            .expect("could not parse nft");

        assert_eq!(nft, expected_nft);

        Ok(())
    }

    #[test]
    fn test_parse_nft_info_launcher_id_mismatch() -> anyhow::Result<()> {
        let ctx = &mut SpendContext::new();

        let info = NftInfo::new(
            Bytes32::new([1; 32]),
            HashedPtr::NIL,
            Bytes32::default(),
            None,
            Bytes32::default(),
            300,
            Bytes32::default(),
        );
        let mut layers = info.into_layers(HashedPtr::NIL);
        layers.inner_puzzle.inner_puzzle.transfer_layer.launcher_id = Bytes32::new([2; 32]);

        let puzzle = layers.construct_puzzle(ctx)?;
        let puzzle = Puzzle::parse(ctx, puzzle);

        assert!(matches!(
            NftInfo::parse(ctx, puzzle),
            Err(DriverError::InvalidSingletonStruct)
        ));

        Ok(())
    }
}
